//! Isolated legacy media host. Catalog membership must be resolved before proxying.
use crate::{config::AppConfig, customizations::catalog_art};
use arena::design_kit::AssetKind;
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header as h},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use httpdate::fmt_http_date;
use reqwest::{Client, Url};
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::Semaphore;

#[derive(Clone)]
struct MediaState {
    client: Client,
    origin: Url,
    slots: Arc<Semaphore>,
    modified: SystemTime,
}

pub(super) fn media_router(config: &AppConfig) -> cja::Result<Router> {
    let origin = Url::parse(&config.media_bucket_origin)?;
    if !matches!(origin.scheme(), "http" | "https")
        || origin.host().is_none()
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.query().is_some()
        || origin.fragment().is_some()
    {
        return Err(cja::color_eyre::eyre::eyre!("invalid MEDIA_BUCKET_ORIGIN"));
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_secs(3))
        .read_timeout(Duration::from_secs(30))
        .build()?;
    Ok(Router::new().fallback(dispatch).with_state(MediaState {
        origin,
        client,
        slots: Arc::new(Semaphore::new(32)),
        modified: SystemTime::now(),
    }))
}

async fn dispatch(State(state): State<MediaState>, request: Request) -> Response {
    #[cfg(test)]
    let now = request
        .extensions()
        .get::<super::FixedNow>()
        .map_or_else(Utc::now, |fixed| fixed.0);
    #[cfg(not(test))]
    let now = Utc::now();
    let (parts, _) = request.into_parts();
    match parts.method {
        Method::OPTIONS => return preflight(now),
        Method::HEAD | Method::GET => {}
        _ => {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                [(h::ALLOW, "GET, HEAD, OPTIONS")],
            )
                .into_response();
        }
    }
    let path = parts.uri.path();
    let mut response = match classify(path) {
        Err(()) => missing(now),
        Ok(Some((kind, stem))) => {
            if catalog_art::file_live(kind, &stem, now)
                && let Some(svg) = catalog_art::svg(kind, &stem)
            {
                live(svg.as_bytes(), &parts.headers, state.modified, now)
            } else {
                missing(now)
            }
        }
        Ok(None) => proxy(state, &parts.method, path, &parts.headers, now).await,
    };
    if parts.method == Method::HEAD {
        *response.body_mut() = bodyless();
    }
    let headers = response.headers_mut();
    headers.insert(
        h::ACCESS_CONTROL_ALLOW_ORIGIN,
        h::HeaderValue::from_static("*"),
    );
    headers.insert(
        h::ACCESS_CONTROL_EXPOSE_HEADERS,
        h::HeaderValue::from_static("*"),
    );
    response
}

// Decode for validation and catalog lookup only. Keep the raw object key for GCS.
fn classify(path: &str) -> Result<Option<(AssetKind, String)>, ()> {
    let mut segments = Vec::new();
    for raw in path.strip_prefix('/').ok_or(())?.split('/') {
        let bytes = percent_encoding::percent_decode_str(raw).collect::<Vec<_>>();
        if matches!(bytes.as_slice(), b"." | b"..")
            || bytes.contains(&b'/')
            || bytes.contains(&b'\\')
        {
            return Err(());
        }
        segments.push(bytes);
    }
    let [prefix, dir, file] = segments.as_slice() else {
        return Ok(None);
    };
    if prefix != b"snakes" {
        return Ok(None);
    }
    let kind = match dir.as_slice() {
        b"heads" => AssetKind::Head,
        b"tails" => AssetKind::Tail,
        _ => return Ok(None),
    };
    let Some(stem) = std::str::from_utf8(file)
        .ok()
        .and_then(|s| s.strip_suffix(".svg"))
    else {
        return Ok(None);
    };
    Ok(catalog_art::contains(kind, stem).then(|| (kind, stem.to_owned())))
}

fn preflight(now: DateTime<Utc>) -> Response {
    let date = fmt_http_date(now.into());
    Response::builder()
        .header(h::CONTENT_LENGTH, 0)
        .header(h::CONTENT_TYPE, "text/html; charset=UTF-8")
        .header(h::CACHE_CONTROL, "private, max-age=0")
        .header(h::DATE, &date)
        .header(h::EXPIRES, date)
        .header(h::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(h::ACCESS_CONTROL_ALLOW_METHODS, "GET,HEAD")
        .header(h::ACCESS_CONTROL_ALLOW_HEADERS, "")
        .header(h::ACCESS_CONTROL_MAX_AGE, "3600")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn missing(now: DateTime<Utc>) -> Response {
    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>
"#;
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(h::CONTENT_TYPE, "application/xml; charset=UTF-8")
        .header(h::CACHE_CONTROL, "private, max-age=0")
        .header(h::EXPIRES, fmt_http_date(now.into()))
        .header(h::CONTENT_LENGTH, XML.len())
        .body(Body::from(XML))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

enum Selection {
    Full,
    Partial(usize, usize),
    Unsatisfiable,
}

fn selection(headers: &HeaderMap, len: usize) -> Selection {
    let mut values = headers.get_all(h::RANGE).iter();
    let Some((first, last)) = values
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("bytes="))
        .and_then(|s| s.split_once('-'))
    else {
        return Selection::Full;
    };
    if values.next().is_some()
        || !first
            .bytes()
            .chain(last.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Selection::Full;
    }
    let Some(max) = len.checked_sub(1) else {
        return Selection::Unsatisfiable;
    };
    if first.is_empty() {
        return match last.parse::<usize>() {
            Ok(0) => Selection::Unsatisfiable,
            Ok(n) => Selection::Partial(len.saturating_sub(n), max),
            Err(_) => Selection::Full,
        };
    }
    let Ok(start) = first.parse::<usize>() else {
        return Selection::Full;
    };
    let end = if last.is_empty() {
        max
    } else if let Ok(n) = last.parse::<usize>() {
        n.min(max)
    } else {
        return Selection::Full;
    };
    if start > end {
        Selection::Unsatisfiable
    } else {
        Selection::Partial(start, end)
    }
}

fn live(
    bytes: &'static [u8],
    headers: &HeaderMap,
    modified: SystemTime,
    now: DateTime<Utc>,
) -> Response {
    let tag = format!("\"{:x}\"", md5::compute(bytes));
    let mut builder = Response::builder()
        .header(h::CONTENT_TYPE, "image/svg+xml")
        .header(h::ACCEPT_RANGES, "bytes")
        .header(h::CACHE_CONTROL, "public,max-age=3600")
        .header(h::ETAG, &tag)
        .header(h::LAST_MODIFIED, fmt_http_date(modified))
        .header(
            h::EXPIRES,
            fmt_http_date(SystemTime::from(now) + Duration::from_secs(3600)),
        );
    if headers
        .get_all(h::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == tag)
    {
        return builder
            .status(StatusCode::NOT_MODIFIED)
            .body(bodyless())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let total = bytes.len();
    let data = match selection(headers, total) {
        Selection::Full => bytes,
        Selection::Partial(start, end) => {
            builder = builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(h::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
            &bytes[start..=end]
        }
        Selection::Unsatisfiable => {
            builder = builder
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(h::CONTENT_RANGE, format!("bytes */{total}"));
            &[]
        }
    };
    builder
        .header(h::CONTENT_LENGTH, data.len())
        .body(Body::from(data))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// Avoid an inferred Content-Length: 0 on a 304.
fn bodyless() -> Body {
    Body::from_stream(futures::stream::empty::<
        Result<axum::body::Bytes, std::io::Error>,
    >())
}

// Match the CDN's directive separators without changing quoted directive values.
fn legacy_cache_control(value: &h::HeaderValue) -> h::HeaderValue {
    let mut bytes = Vec::with_capacity(value.len());
    let mut quoted = false;
    let mut escaped = false;
    for &byte in value.as_bytes() {
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if !quoted && bytes.last() == Some(&b',') && matches!(byte, b' ' | b'\t') {
            continue;
        }
        bytes.push(byte);
    }
    h::HeaderValue::try_from(bytes).unwrap_or_else(|_| value.clone())
}

async fn proxy(
    state: MediaState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    now: DateTime<Utc>,
) -> Response {
    let base = state.origin.as_str().trim_end_matches('/');
    let Ok(url) = Url::parse(&format!("{base}{path}")) else {
        return missing(now);
    };
    if url.path() != format!("{}{path}", state.origin.path().trim_end_matches('/'))
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return missing(now);
    }
    let Ok(permit) = state.slots.try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut request = state.client.request(method.clone(), url);
    for name in [h::RANGE, h::IF_NONE_MATCH, h::IF_MODIFIED_SINCE] {
        for value in headers.get_all(&name) {
            request = request.header(&name, value);
        }
    }
    let upstream = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => return StatusCode::GATEWAY_TIMEOUT.into_response(),
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let status = upstream.status();
    // Direct GCS errors can name the key. Discard them before copying any
    // headers so a bucket miss and an unreleased catalog file look identical.
    if matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
        return missing(now);
    }
    let mut response = Response::new(bodyless());
    *response.status_mut() = status;
    for name in [
        h::CONTENT_TYPE,
        h::CONTENT_LENGTH,
        h::CONTENT_RANGE,
        h::ACCEPT_RANGES,
        h::ETAG,
        h::LAST_MODIFIED,
        h::EXPIRES,
    ] {
        for value in upstream.headers().get_all(&name) {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }
    for value in upstream.headers().get_all(h::CACHE_CONTROL) {
        response
            .headers_mut()
            .append(h::CACHE_CONTROL, legacy_cache_control(value));
    }
    if method == Method::GET
        && !matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::RESET_CONTENT
        )
        && !status.is_informational()
    {
        *response.body_mut() = Body::from_stream(futures::stream::try_unfold(
            (upstream, permit),
            |(mut upstream, permit)| async move {
                upstream
                    .chunk()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .map(|chunk| chunk.map(|bytes| (bytes, (upstream, permit))))
            },
        ));
    }
    response
}
