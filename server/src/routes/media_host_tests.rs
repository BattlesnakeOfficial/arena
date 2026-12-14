use super::{FixedNow, media_host::build_media_router};
use crate::config::AppConfig;
use crate::{customizations::catalog_art, state::AppState};
use arena::design_kit::AssetKind;
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::Request,
    http::{HeaderMap, Method},
    response::Response,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::Semaphore,
    time::{self, Instant, timeout},
};
use tower::ServiceExt;

const MEDIA: &str = crate::config::DEFAULT_MEDIA_HOSTS[0];
const SITE: &str = "arena.battlesnake.com";
const ROOT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/legacy_hosts/media"
);
#[derive(Deserialize)]
struct Manifest {
    cases: Vec<Case>,
}
#[derive(Deserialize)]
struct Case {
    id: String,
    host: String,
    method: String,
    path: String,
    request_headers: HashMap<String, String>,
    status: u16,
    response_headers: HashMap<String, Vec<String>>,
    body_file: Option<String>,
}
impl Case {
    fn body(&self) -> Vec<u8> {
        self.body_file
            .as_ref()
            .map(|name| std::fs::read(format!("{ROOT}/{name}")).unwrap())
            .unwrap_or_default()
    }
    fn art(&self) -> Option<(AssetKind, &str)> {
        let path = self.path.strip_prefix("/snakes/")?.strip_suffix(".svg")?;
        let (dir, stem) = path.split_once('/')?;
        let kind = match dir {
            "heads" => AssetKind::Head,
            "tails" => AssetKind::Tail,
            _ => return None,
        };
        catalog_art::contains(kind, stem).then_some((kind, stem))
    }
}
fn cases() -> Vec<Case> {
    serde_json::from_slice::<Manifest>(&std::fs::read(format!("{ROOT}/manifest.json")).unwrap())
        .unwrap()
        .cases
}
#[test]
fn shared_visibility() {
    let data = cases();
    let now = Utc::now();
    let snakes: Vec<_> = data
        .iter()
        .filter(|c| c.id.starts_with("heads--") || c.id.starts_with("tails--"))
        .collect();
    let shared: Vec<_> = snakes
        .iter()
        .filter_map(|c| c.art().map(|(kind, stem)| (c, kind, stem)))
        .collect();
    let hidden: Vec<_> = shared
        .iter()
        .filter(|(_, kind, stem)| !catalog_art::file_live(*kind, stem, now))
        .map(|(c, _, _)| &c.path)
        .collect();
    let vendor = ["heads", "tails"]
        .iter()
        .map(|dir| {
            std::fs::read_dir(format!(
                "{}/src/customizations/catalog_art/{dir}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
            .filter(|f| {
                f.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|e| e == "svg")
            })
            .count()
        })
        .sum::<usize>();
    let counts = (
        shared.len(),
        snakes.len() - shared.len(),
        vendor - shared.len(),
    );
    let summary = format!(
        "DEV-3126 media audit {now} shared/bucket-only/vendor-only={counts:?} hidden={hidden:?}"
    );
    writeln!(std::io::stdout().lock(), "{summary}").unwrap();
    assert!(hidden.is_empty(), "{summary}");
    assert_eq!(counts, (184, 9, 14));
    for (c, kind, stem) in shared {
        assert_eq!(
            catalog_art::svg(kind, stem).unwrap().as_bytes(),
            c.body(),
            "{}",
            c.path
        );
    }
}

use super::test_support::send_with_host;
use axum::http::Request as HttpRequest;
use futures::StreamExt;

const SVG: &str = "/snakes/heads/all-seeing.svg";
const MISS: &str = "/snakes/heads/missing-dev3124.svg";
const MISSING_XML: &[u8] =
    include_bytes!("../../tests/fixtures/legacy_hosts/media/missing--svg.txt");
const GCS_MISS: &str = "/snakes/heads/zz-review-nonexistent-7731.svg";
const GCS_DENIED: &str = "/snakes/heads/denied.svg";

struct Seen {
    method: Method,
    uri: String,
    headers: HeaderMap,
}
#[derive(Clone)]
struct Bucket {
    log: Arc<Mutex<Vec<Seen>>>,
    data: Arc<Vec<Case>>,
    arrived: Arc<tokio::sync::Notify>,
    release: tokio::sync::watch::Sender<bool>,
}
impl Bucket {
    async fn respond(self, req: Request) -> Response {
        let path = req.uri().path().strip_prefix("/tf-media").unwrap();
        self.log.lock().unwrap().push(Seen {
            method: req.method().clone(),
            uri: req.uri().to_string(),
            headers: req.headers().clone(),
        });
        let mut builder = Response::builder()
            .header("set-cookie", "bad=1")
            .header("x-goog-secret", "bad")
            .header("vary", "Origin")
            .header("access-control-allow-origin", "bad");
        match path {
            GCS_MISS | GCS_DENIED => {
                let (status, xml) = if path == GCS_MISS {
                    let xml = format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                         <Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message>\
                         <Details>No such object: tf-media{path}</Details></Error>\n"
                    );
                    assert_eq!(xml.len(), 216);
                    (404, xml)
                } else {
                    (
                        403,
                        format!(
                            "<Error><Code>AccessDenied</Code><Details>{path}</Details></Error>"
                        ),
                    )
                };
                return builder
                    .status(status)
                    .header("content-type", "application/xml; charset=UTF-8")
                    .header("content-length", xml.len())
                    .header("cache-control", "no-store")
                    .header("etag", "\"upstream-only\"")
                    .body(Body::from(xml))
                    .unwrap();
            }
            "/no-headers" => {
                let mut release = self.release.subscribe();
                self.arrived.notify_one();
                release.wait_for(|ready| *ready).await.unwrap();
                return builder.body(Body::empty()).unwrap();
            }
            "/events/large.mp4" => {
                use axum::http::{HeaderValue, StatusCode};
                const FULL: usize = 33_554_433;
                const BLOCK: usize = 16 * 1024;
                let ranges: Vec<_> = req
                    .headers()
                    .get_all("range")
                    .iter()
                    .map(HeaderValue::as_bytes)
                    .collect();
                let count = match ranges.as_slice() {
                    [] | [b"bytes=0-"] => FULL,
                    [b"bytes=0-33554431"] => 33_554_432,
                    [b"bytes=0-99"] => 100,
                    _ => {
                        let value = ranges
                            .iter()
                            .map(|v| String::from_utf8_lossy(v))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let mut response =
                            Response::new(Body::from(format!("unexpected range: {value}")));
                        *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                        return response;
                    }
                };
                let mut response = Response::new(Body::empty());
                let headers = response.headers_mut();
                headers.insert("content-length", HeaderValue::from(count));
                headers.insert("accept-ranges", HeaderValue::from_static("bytes"));
                if !ranges.is_empty() {
                    let Ok(range) = HeaderValue::try_from(format!("bytes 0-{}/{FULL}", count - 1))
                    else {
                        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                        return response;
                    };
                    headers.insert("content-range", range);
                    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                }
                if req.method() == Method::GET {
                    let blocks = (0..count)
                        .step_by(BLOCK)
                        .enumerate()
                        .map(move |(i, offset)| {
                            let byte = if i.is_multiple_of(2) { 0x55 } else { 0xaa };
                            Ok::<_, std::convert::Infallible>(Bytes::from(vec![
                                byte;
                                BLOCK.min(
                                    count - offset
                                )
                            ]))
                        });
                    *response.body_mut() = Body::from_stream(futures::stream::iter(blocks));
                }
                return response;
            }
            "/events/many.mp4" => {
                let blocks = (0u8..64).map(|byte| {
                    Ok::<_, std::convert::Infallible>(Bytes::from(vec![byte; 16 * 1024]))
                });
                return builder
                    .body(Body::from_stream(futures::stream::iter(blocks)))
                    .unwrap();
            }
            "/events/a%20b.mp4" => {
                return builder
                    .status(206)
                    .header("content-range", "bytes 2-4/9")
                    .body(Body::from("234"))
                    .unwrap();
            }
            "/redirect" => {
                return builder
                    .status(302)
                    .header("location", "/other")
                    .body(Body::empty())
                    .unwrap();
            }
            "/cached" => {
                return builder
                    .status(304)
                    .header("etag", "\"a\"")
                    .header("cache-control", "public, \tmax-age=3600, no-cache=\"a, b\"")
                    .body(Body::empty())
                    .unwrap();
            }
            "/hold" => {
                let mut rx = self.release.subscribe();
                let stream = futures::stream::once(async { Ok::<_, std::io::Error>("first") })
                    .chain(futures::stream::once(async move {
                        rx.wait_for(|v| *v).await.unwrap();
                        Ok("last")
                    }));
                return builder.body(Body::from_stream(stream)).unwrap();
            }
            _ => {}
        }
        if let Some(c) = self
            .data
            .iter()
            .find(|c| c.path == path && c.method == req.method().as_str())
        {
            for (key, values) in &c.response_headers {
                for value in values {
                    builder = builder.header(key.as_str(), value.as_str());
                }
            }
            return builder.status(c.status).body(Body::from(c.body())).unwrap();
        }
        builder.status(404).body(Body::from("bucket")).unwrap()
    }
}

struct Stub {
    bucket: Bucket,
    origin: String,
    server: tokio::task::JoinHandle<()>,
}
impl Stub {
    async fn new() -> Self {
        Self::from_cases(cases()).await
    }
    async fn from_cases(data: Vec<Case>) -> Self {
        let bucket = Bucket {
            log: Arc::default(),
            data: Arc::new(data),
            arrived: Arc::default(),
            release: tokio::sync::watch::channel(false).0,
        };
        let handler = bucket.clone();
        let app = Router::new().fallback(move |req: Request| handler.clone().respond(req));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/tf-media/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            bucket,
            origin,
            server,
        }
    }
    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.bucket.log.lock().unwrap())
    }
    fn app(&self, pool: &PgPool, hosts: &[&str]) -> Router {
        let mut state = AppState::test_from_pool(pool.clone());
        let cfg = Arc::make_mut(&mut state.config);
        cfg.media_hosts = hosts.iter().map(|s| (*s).to_owned()).collect();
        cfg.media_bucket_origin = self.origin.clone();
        cfg.base_url = format!("https://{SITE}");
        super::routes(state).expect("asset router").into_router()
    }
    async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
    }
}
async fn bytes(response: Response) -> Bytes {
    to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap()
}
fn before() -> DateTime<Utc> {
    DateTime::from_timestamp(1_797_000_000, 0).unwrap()
}
async fn send(app: &Router, builder: axum::http::request::Builder) -> Response {
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn check_headers(c: &Case, h: &HeaderMap, proxied: bool) {
    let label = format!("{} {}", c.id, c.path);
    for name in [
        "vary",
        "content-encoding",
        "set-cookie",
        "server",
        "age",
        "alt-svc",
        "x-cache-hit",
    ] {
        assert!(!h.contains_key(name), "{label} {name}");
    }
    assert!(
        !h.keys().any(|k| k.as_str().starts_with("x-goog-")),
        "{label}"
    );
    for key in [
        "content-type",
        "cache-control",
        "content-length",
        "content-range",
        "accept-ranges",
        "etag",
        "access-control-allow-origin",
        "access-control-expose-headers",
        "access-control-allow-methods",
        "access-control-allow-headers",
        "access-control-max-age",
    ] {
        let mut expected = c.response_headers.get(key).map(|v| v[0].as_str());
        // Two CDN captures additionally enumerate Google diagnostics after the wildcard.
        if key == "access-control-expose-headers"
            && matches!(c.id.as_str(), "heads--queen" | "tails--queen")
        {
            assert!(expected.unwrap().starts_with("*, "));
            expected = Some("*");
        }
        assert_eq!(
            h.get(key).map(|v| v.to_str().unwrap()),
            expected,
            "{label} {key}"
        );
    }
    if c.status == 404 {
        assert!(!h.contains_key("last-modified"), "{label}");
        assert_eq!(
            h["expires"],
            httpdate::fmt_http_date(before().into()),
            "{label}"
        );
    } else if proxied {
        for key in ["last-modified", "expires"] {
            assert_eq!(
                h.get(key).map(|v| v.to_str().unwrap()),
                c.response_headers.get(key).map(|v| v[0].as_str()),
                "{label} {key}"
            );
        }
    } else if c.method == "OPTIONS" {
        let date = httpdate::fmt_http_date(before().into());
        assert_eq!(h["date"], date);
        assert_eq!(h["expires"], date);
    } else {
        httpdate::parse_http_date(h["last-modified"].to_str().unwrap()).unwrap();
        assert_eq!(
            h["expires"],
            httpdate::fmt_http_date((before() + chrono::Duration::hours(1)).into())
        );
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn replay(pool: PgPool) {
    let stub = Stub::new().await;
    let app = stub.app(&pool, &[MEDIA]);
    let data = cases();
    assert_eq!(data.len(), 219);
    let mut count = 0;
    for c in &data {
        assert_eq!(c.host, MEDIA);
        let mut builder = HttpRequest::builder()
            .method(c.method.as_str())
            .uri(c.path.as_str())
            .extension(FixedNow(before()));
        for (k, v) in &c.request_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        let response = send(&app, builder).await;
        let label = format!("{} {}", c.id, c.path);
        assert_eq!(response.status().as_u16(), c.status, "{label}");
        let proxied = c.id.starts_with("prefix--")
            || c.id.starts_with("root--")
            || matches!(
                c.id.as_str(),
                "missing--svg"
                    | "head--missing"
                    | "heads--empty"
                    | "heads--pruzze-special"
                    | "heads--test-mlh-giraffe"
                    | "heads--test-mlh-giraffe-head"
                    | "heads--viper"
                    | "tails--empty"
                    | "tails--pruzze-special"
                    | "tails--test-mlh-giraffe"
                    | "tails--test-mlh-giraffe-tail"
            );
        check_headers(c, response.headers(), proxied);
        if !proxied && c.method != "OPTIONS" {
            let get = data
                .iter()
                .find(|row| row.path == c.path && row.method == "GET")
                .unwrap();
            assert_eq!(
                response.headers()["etag"],
                format!("\"{:x}\"", md5::compute(get.body())),
                "{label}"
            );
        }
        assert_eq!(bytes(response).await.as_ref(), c.body(), "{label}");
        let log = stub.take();
        assert_eq!(log.len(), usize::from(proxied), "{label}");
        if let Some(seen) = log.first() {
            count += 1;
            assert_eq!(seen.uri, format!("/tf-media{}", c.path));
            assert_eq!(seen.method.as_str(), c.method);
            for name in [
                "user-agent",
                "cookie",
                "authorization",
                "origin",
                "accept-encoding",
            ] {
                assert!(!seen.headers.contains_key(name), "{label} {name}");
            }
        }
    }
    assert_eq!(count, 31);
    stub.stop().await;
}

#[sqlx::test(migrations = "../migrations")]
async fn direct_origin_misses(pool: PgPool) {
    let stub = Stub::new().await;
    let app = stub.app(&pool, &[MEDIA]);
    assert!(!catalog_art::file_live(
        AssetKind::Head,
        "survive-box",
        before()
    ));
    assert_eq!(MISSING_XML.len(), 129);
    for method in ["GET", "HEAD"] {
        let request = |path: &str| {
            HttpRequest::builder()
                .method(method)
                .uri(path)
                .header("host", MEDIA)
                .extension(FixedNow(before()))
        };
        let hidden = send(&app, request("/snakes/heads/survive-box.svg")).await;
        assert!(stub.take().is_empty());
        assert_eq!(hidden.status(), 404);
        let headers = hidden.headers().clone();
        assert_eq!(headers["content-length"], "129");
        let expected = if method == "GET" { MISSING_XML } else { &[] };
        assert_eq!(bytes(hidden).await.as_ref(), expected);
        for path in [GCS_MISS, GCS_DENIED] {
            let response = send(&app, request(path)).await;
            let log = stub.take();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0].method.as_str(), method);
            assert_eq!(log[0].uri, format!("/tf-media{path}"));
            assert_eq!(response.status(), 404, "{method} {path}");
            assert_eq!(response.headers(), &headers, "{method} {path}");
            assert_eq!(bytes(response).await.as_ref(), expected, "{method} {path}");
        }
    }
    stub.stop().await;
}

#[sqlx::test(migrations = "../migrations")]
async fn direct_origin_cache_control(pool: PgPool) {
    let mut data = cases();
    data.retain(|c| {
        (c.id.starts_with("heads--") || c.id.starts_with("tails--")) && c.art().is_none()
    });
    assert_eq!(data.len(), 9);
    for c in &mut data {
        let cache = &mut c.response_headers.get_mut("cache-control").unwrap()[0];
        assert_eq!(cache.as_str(), "public,max-age=3600");
        *cache = "public, max-age=3600".to_owned();
    }
    let stub = Stub::from_cases(data).await;
    let app = stub.app(&pool, &[MEDIA]);
    for c in stub.bucket.data.iter() {
        let response = send_with_host(&app, "GET", &c.path, MEDIA, &[]).await;
        assert_eq!(response.status(), 200, "{}", c.path);
        assert_eq!(
            response.headers()["cache-control"],
            "public,max-age=3600",
            "{}",
            c.path
        );
        assert_eq!(bytes(response).await.as_ref(), c.body(), "{}", c.path);
    }
    assert_eq!(stub.take().len(), 9);
    stub.stop().await;
}

#[sqlx::test(migrations = "../migrations")]
async fn release_gate(pool: PgPool) {
    let stub = Stub::new().await;
    let app = stub.app(&pool, &[MEDIA]);
    let after = "2027-03-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let kind = AssetKind::Head;
    let stem = "survive-box";
    assert!(!catalog_art::file_live(kind, stem, before()));
    assert!(catalog_art::file_live(kind, stem, after));
    let path = "/snakes/heads/survive-box.svg";
    for method in ["GET", "HEAD"] {
        let unknown = send_with_host(&app, method, MISS, MEDIA, &[]).await;
        assert_eq!(unknown.status(), 404);
        let mut headers = unknown.headers().clone();
        headers.remove("expires").unwrap();
        let body = bytes(unknown).await;
        assert_eq!(stub.take().len(), 1);
        for uri in [path, "/sn%61kes/h%65ads/%73urvive-box%2Esvg"] {
            let mut r = send(
                &app,
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header("host", MEDIA)
                    .extension(FixedNow(before()))
                    .header("range", "bytes=1-2")
                    .header("if-none-match", "*"),
            )
            .await;
            assert_eq!(r.status(), 404);
            assert_eq!(
                r.headers_mut().remove("expires").unwrap(),
                httpdate::fmt_http_date(before().into())
            );
            assert_eq!(r.headers(), &headers);
            assert_eq!(bytes(r).await, body);
        }
    }
    let r = send(
        &app,
        HttpRequest::builder()
            .uri(path)
            .header("host", MEDIA)
            .extension(FixedNow(after)),
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        bytes(r).await.as_ref(),
        catalog_art::svg(kind, stem).unwrap().as_bytes()
    );
    assert!(stub.take().is_empty());
    stub.stop().await;
}

#[sqlx::test(migrations = "../migrations")]
async fn validators_and_ranges(pool: PgPool) {
    let stub = Stub::new().await;
    let app = stub.app(&pool, &[MEDIA]);
    let full = send_with_host(&app, "GET", SVG, MEDIA, &[]).await;
    let tag = full.headers()["etag"].to_str().unwrap().to_owned();
    let modified = full.headers()["last-modified"].clone();
    let data = bytes(full).await;
    let quoted = send_with_host(&app, "GET", SVG, MEDIA, &[("if-none-match", r#""a,*,b""#)]).await;
    assert_eq!(quoted.status(), 200);
    assert_eq!(bytes(quoted).await, data);
    let n = data.len();
    for method in ["GET", "HEAD"] {
        for value in ["*", &tag, &format!("\"miss\", W/{tag}")] {
            let r = send_with_host(
                &app,
                method,
                SVG,
                MEDIA,
                &[("range", "bytes=1-2"), ("if-none-match", value)],
            )
            .await;
            assert_eq!(r.status(), 304);
            assert_eq!(r.headers()["etag"], tag);
            assert_eq!(r.headers()["last-modified"], modified);
            assert!(!r.headers().contains_key("content-length"));
            assert!(bytes(r).await.is_empty());
        }
        for (range, status, start, end) in [
            ("bytes=0-0", 206, 0, 1),
            ("bytes=2-", 206, 2, n),
            ("bytes=-2", 206, n - 2, n),
            ("bytes=-99999", 206, 0, n),
            ("bytes=3-99999", 206, 3, n),
            ("bytes=-0", 416, 0, 0),
            ("bytes=5-2", 416, 0, 0),
            (&format!("bytes={n}-"), 416, 0, 0),
            ("bytes=1-2,4-5", 200, 0, n),
            ("items=2-4", 200, 0, n),
            ("bytes=184467440737095516160-", 200, 0, n),
            ("bytes=1-x", 200, 0, n),
        ] {
            let r = send_with_host(
                &app,
                method,
                SVG,
                MEDIA,
                &[("range", range), ("if-none-match", "\"other\"")],
            )
            .await;
            assert_eq!(r.status().as_u16(), status, "{range}");
            assert_eq!(r.headers()["content-length"], (end - start).to_string());
            match status {
                206 => assert_eq!(
                    r.headers()["content-range"],
                    format!("bytes {start}-{}/{n}", end - 1)
                ),
                416 => assert_eq!(r.headers()["content-range"], format!("bytes */{n}")),
                _ => assert!(!r.headers().contains_key("content-range")),
            }
            assert_eq!(
                bytes(r).await.as_ref(),
                if method == "HEAD" {
                    &[][..]
                } else {
                    &data[start..end]
                }
            );
        }
    }
    assert!(stub.take().is_empty());
    stub.stop().await;
}

#[sqlx::test(migrations = "../migrations")]
async fn forwarding(pool: PgPool) {
    let stub = Stub::new().await;
    let app = stub.app(&pool, &[MEDIA, "alias.invalid"]);
    for path in [
        "/../a",
        "/a/%2e./b",
        "/a/./b",
        "/a%2fb",
        "/a%2Fb",
        "/a%5Cb",
        "/a%5cb",
        "/a\\b",
        "/raw{key",
        "/raw}key",
    ] {
        let r = send_with_host(&app, "GET", path, MEDIA, &[]).await;
        assert_eq!(r.status(), 404);
        assert_eq!(bytes(r).await.as_ref(), MISSING_XML);
    }
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let r = send_with_host(&app, method, "/", MEDIA, &[]).await;
        assert_eq!(r.status(), 405);
        assert_eq!(r.headers()["allow"], "GET, HEAD, OPTIONS");
    }
    let r = send_with_host(&app, "OPTIONS", "/other", MEDIA, &[]).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["access-control-allow-methods"], "GET,HEAD");
    assert!(stub.take().is_empty());
    let allowed = [
        ("range", "bytes=2-4"),
        ("if-none-match", "\"old\""),
        ("if-modified-since", "Sun, 09 Apr 2023 19:51:14 GMT"),
    ];
    let mut headers = allowed.to_vec();
    headers.extend([
        ("cookie", "secret=value"),
        ("authorization", "Bearer bad"),
        ("origin", "https://example.com"),
        ("x-extra", "bad"),
        ("x-forwarded-for", "bad"),
    ]);
    let r = send_with_host(
        &app,
        "GET",
        "/events/a%20b.mp4?alt=media&generation=42",
        "ALias.invalid.:443",
        &headers,
    )
    .await;
    assert_eq!(r.status(), 206);
    assert_eq!(r.headers()["content-range"], "bytes 2-4/9");
    assert_eq!(bytes(r).await, "234");
    let log = stub.take();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].uri, "/tf-media/events/a%20b.mp4");
    let h = &log[0].headers;
    for (key, value) in allowed {
        assert_eq!(h[key], value);
    }
    for (key, _) in &headers[3..] {
        assert!(!h.contains_key(*key));
    }
    assert!(h["host"].to_str().unwrap().starts_with("127.0.0.1:"));
    let r = send(
        &app,
        HttpRequest::builder().uri(format!("https://{MEDIA}/redirect")),
    )
    .await;
    assert_eq!(r.status(), 302);
    assert!(!r.headers().contains_key("location"));
    let r = send_with_host(&app, "GET", "/cached", MEDIA, &[]).await;
    assert_eq!(r.status(), 304);
    assert_eq!(r.headers()["etag"], "\"a\"");
    assert_eq!(
        r.headers()["cache-control"],
        "public,max-age=3600,no-cache=\"a, b\""
    );
    let r = send_with_host(&app, "GET", "/Snakes//heads/all-seeing.svg", MEDIA, &[]).await;
    assert_eq!(r.status(), 404);
    assert_eq!(bytes(r).await.as_ref(), MISSING_XML);
    let r = send_with_host(&app, "GET", "/raw|key", MEDIA, &[]).await;
    assert_eq!(r.status(), 404);
    let log = stub.take();
    assert_eq!(log.len(), 4);
    assert_eq!(log[2].uri, "/tf-media/Snakes//heads/all-seeing.svg");
    assert_eq!(log[3].uri, "/tf-media/raw|key");
    stub.stop().await;
    let r = send_with_host(&app, "GET", "/gone", MEDIA, &[]).await;
    assert_eq!(r.status(), 502);
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
}

#[sqlx::test(migrations = "../migrations")]
async fn stream_capacity(pool: PgPool) {
    let stub = Stub::new().await;
    let app = stub.app(&pool, &[MEDIA, "alias.invalid"]);
    let mut streams = Vec::new();
    for _ in 0..32 {
        let first = async {
            let r = send_with_host(&app, "GET", "/hold", MEDIA, &[]).await;
            assert_eq!(r.status(), 200);
            let mut stream = r.into_body().into_data_stream();
            assert_eq!(stream.next().await.unwrap().unwrap(), "first");
            stream
        };
        streams.push(
            tokio::time::timeout(Duration::from_secs(5), first)
                .await
                .unwrap(),
        );
    }
    let r = send_with_host(&app, "GET", "/hold", "alias.invalid", &[]).await;
    assert_eq!(r.status(), 503);
    for name in ["cache-control", "etag", "expires", "last-modified"] {
        assert!(!r.headers().contains_key(name));
    }
    for name in [
        "access-control-allow-origin",
        "access-control-expose-headers",
    ] {
        assert_eq!(r.headers()[name], "*");
    }
    let local = send_with_host(&app, "GET", SVG, MEDIA, &[]).await;
    assert_eq!(local.status(), 200);
    assert_eq!(local.headers()["content-type"], "image/svg+xml");
    assert_eq!(stub.take().len(), 32);
    drop(streams.pop().unwrap());
    let r = timeout(Duration::from_secs(5), async {
        loop {
            let r = send_with_host(&app, "GET", "/hold", MEDIA, &[]).await;
            if r.status() != 503 {
                break r;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(stub.take().len(), 1);
    stub.bucket.release.send(true).unwrap();
    assert_eq!(bytes(r).await, "firstlast");
    for mut stream in streams {
        assert_eq!(stream.next().await.unwrap().unwrap(), "last");
        assert!(stream.next().await.is_none());
    }
    stub.stop().await;
}

async fn sessions(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sessions")
        .fetch_one(pool)
        .await
        .unwrap()
}
fn same_route(a: &Response, b: &Response) {
    assert_eq!(a.status(), b.status());
    for key in ["location", "content-type"] {
        assert_eq!(a.headers().get(key), b.headers().get(key));
    }
}
#[sqlx::test(migrations = "../migrations")]
async fn isolation(pool: PgPool) {
    let stub = Stub::new().await;
    let app = stub.app(&pool, &[MEDIA]);
    let initial = sessions(&pool).await;
    for path in ["/", "/api/me", "/login", "/oauth/authorize"] {
        let r = send_with_host(&app, "GET", path, MEDIA, &[]).await;
        assert_eq!(r.status(), 404);
        assert!(!r.headers().contains_key("set-cookie"));
        assert_eq!(bytes(r).await.as_ref(), MISSING_XML);
    }
    assert_eq!(sessions(&pool).await, initial);
    assert_eq!(stub.take().len(), 4);
    let site = send_with_host(&app, "GET", "/", SITE, &[]).await;
    let cookie = site.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    assert!(sessions(&pool).await > initial);
    let r = send_with_host(&app, "GET", "/", MEDIA, &[("cookie", cookie)]).await;
    assert!(!r.headers().contains_key("set-cookie"));
    assert_eq!(r.status(), 404);
    assert_eq!(bytes(r).await.as_ref(), MISSING_XML);
    assert!(!stub.take()[0].headers.contains_key("cookie"));
    let disabled = stub.app(&pool, &[]);
    let replacement = stub.app(&pool, &["disabled.invalid"]);
    for host in [SITE, "engine.battlesnake.com", "play.battlesnake.com"] {
        let normal = send_with_host(&disabled, "GET", SVG, host, &[]).await;
        let active = send_with_host(&app, "GET", SVG, host, &[]).await;
        same_route(&normal, &active);
    }
    for router in [&disabled, &replacement] {
        same_route(&site, &send_with_host(router, "GET", "/", MEDIA, &[]).await);
    }
    same_route(
        &site,
        &send_with_host(&disabled, "GET", "/", "disabled.invalid", &[]).await,
    );
    assert!(stub.take().is_empty());
    let r = send_with_host(&replacement, "GET", "/", "disabled.invalid", &[]).await;
    assert_eq!(r.status(), 404);
    assert_eq!(bytes(r).await.as_ref(), MISSING_XML);
    assert_eq!(stub.take().len(), 1);
    stub.stop().await;
}

#[test]
fn invalid_origins() {
    let mut cfg = crate::config::AppConfig::test_default();
    for origin in [
        "relative",
        "file:///tmp",
        "https://u:p@bucket",
        "http://bucket?q",
        "http://bucket#fragment",
    ] {
        cfg.media_bucket_origin = origin.to_owned();
        assert!(super::media_host::media_router(&cfg).is_err());
    }
}

#[test]
fn rejects_zero_send_idle() {
    let mut config = AppConfig::test_default();
    config.media_send_idle_secs = 0;
    let error = super::media_host::media_router(&config).unwrap_err();
    assert!(error.to_string().contains("MEDIA_SEND_IDLE_SECS"));
}

fn single_slot(stub: &Stub) -> (Router, Arc<Semaphore>) {
    let mut config = AppConfig::test_default();
    config.media_bucket_origin.clone_from(&stub.origin);
    config.media_send_idle_secs = 2;
    let slots = Arc::new(Semaphore::new(1));
    (build_media_router(&config, slots.clone()).unwrap(), slots)
}

fn expected_video() -> Vec<u8> {
    (0u8..64)
        .flat_map(|byte| std::iter::repeat_n(byte, 16 * 1024))
        .collect()
}

#[tokio::test]
async fn stalled_reader_releases_slot_before_body_drop() {
    let stub = Stub::new().await;
    let (app, slots) = single_slot(&stub);
    timeout(Duration::from_secs(15), async {
        let start = Instant::now();
        let response = send(&app, HttpRequest::get("/events/many.mp4")).await;
        assert_eq!(response.status(), 200);
        let mut stream = response.into_body().into_data_stream();
        let mut received = stream.next().await.unwrap().unwrap().to_vec();
        let first = received.len();
        assert!(first > 0);
        assert_eq!(slots.available_permits(), 0);
        let path = "/events/a%20b.mp4";
        let busy = send(&app, HttpRequest::get(path)).await;
        assert_eq!(busy.status(), 503);
        assert!(bytes(busy).await.is_empty());

        let permit = time::timeout_at(start + Duration::from_secs(10), slots.acquire())
            .await
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= Duration::from_secs(2));
        drop(permit);
        let next = send(&app, HttpRequest::get(path)).await;
        assert_eq!(next.status(), 206);
        assert_eq!(bytes(next).await, "234");

        while let Ok(chunk) = stream.next().await.expect("truncated stream ended cleanly") {
            received.extend_from_slice(&chunk);
        }
        assert!(received.len() > first);
        assert_eq!(received, &expected_video()[..received.len()]);
    })
    .await
    .unwrap();
    stub.stop().await;
}

#[tokio::test]
async fn slow_reader_completes_across_idle_windows() {
    let stub = Stub::new().await;
    let (app, slots) = single_slot(&stub);
    timeout(Duration::from_secs(60), async {
        let response = send(&app, HttpRequest::get("/events/many.mp4")).await;
        assert_eq!(response.status(), 200);
        let mut stream = response.into_body().into_data_stream();
        let mut received = Vec::new();
        let mut count = 0;
        let start = Instant::now();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.unwrap();
            assert!(chunk.len() <= 16 * 1024);
            received.extend_from_slice(&chunk);
            count += 1;
            time::sleep(Duration::from_millis(40)).await;
        }
        assert!(count >= 64);
        assert!(start.elapsed() > Duration::from_secs(2));
        assert_eq!(received, expected_video());
        assert_eq!(slots.available_permits(), 1);
    })
    .await
    .unwrap();
    stub.stop().await;
}

#[tokio::test]
async fn stalled_origin_returns_gateway_timeout() {
    let stub = Stub::new().await;
    let (app, slots) = single_slot(&stub);
    let router = app.clone();
    let request = tokio::spawn(async move { send(&router, HttpRequest::get("/no-headers")).await });
    timeout(Duration::from_secs(5), stub.bucket.arrived.notified())
        .await
        .unwrap();
    time::pause();
    time::advance(Duration::from_secs(31)).await;
    let response = timeout(Duration::from_secs(5), request)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 504);
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
    assert_eq!(response.headers()["access-control-expose-headers"], "*");
    assert!(bytes(response).await.is_empty());
    assert_eq!(slots.available_permits(), 1);
    time::resume();
    stub.bucket.release.send_replace(true);
    stub.stop().await;
}

async fn assert_bucket_body(response: Response, expected_len: usize) {
    let mut stream = response.into_body().into_data_stream();
    let mut offset: usize = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        for &byte in &chunk {
            let expected = if (offset / (16 * 1024)).is_multiple_of(2) {
                0x55
            } else {
                0xaa
            };
            assert_eq!(byte, expected, "byte {offset}");
            offset += 1;
        }
    }
    assert_eq!(offset, expected_len);
}

fn assert_bucket_range(stub: &Stub, range: &str) {
    let seen = stub.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, Method::GET);
    assert_eq!(seen[0].headers["range"], range);
}

#[tokio::test]
async fn large_bucket_get_streams_full_object() {
    timeout(Duration::from_secs(60), async {
        let stub = Stub::from_cases(Vec::new()).await;
        let (app, _slots) = single_slot(&stub);

        let response = send(&app, HttpRequest::builder().uri("/events/large.mp4")).await;
        assert_eq!(response.status(), 200);
        assert!(!response.headers().contains_key("content-length"));
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_bucket_body(response, 33_554_433).await;
        stub.stop().await;
    })
    .await
    .expect("large bucket test timed out");
}

#[tokio::test]
async fn large_bucket_open_range_streams_full_object() {
    timeout(Duration::from_secs(60), async {
        let stub = Stub::from_cases(Vec::new()).await;
        let (app, _slots) = single_slot(&stub);

        let response = send(
            &app,
            HttpRequest::builder()
                .uri("/events/large.mp4")
                .header("range", "bytes=0-"),
        )
        .await;
        assert_eq!(response.status(), 206);
        assert_eq!(
            response.headers()["content-range"],
            "bytes 0-33554432/33554433"
        );
        assert!(!response.headers().contains_key("content-length"));
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_bucket_body(response, 33_554_433).await;
        assert_bucket_range(&stub, "bytes=0-");
        stub.stop().await;
    })
    .await
    .expect("large bucket test timed out");
}

#[tokio::test]
async fn large_bucket_bounded_ranges_keep_lengths() {
    timeout(Duration::from_secs(60), async {
        let stub = Stub::from_cases(Vec::new()).await;
        let (app, _slots) = single_slot(&stub);

        for (range, content_range, length, count) in [
            ("bytes=0-99", "bytes 0-99/33554433", "100", 100),
            (
                "bytes=0-33554431",
                "bytes 0-33554431/33554433",
                "33554432",
                33_554_432,
            ),
        ] {
            let response = send(
                &app,
                HttpRequest::builder()
                    .uri("/events/large.mp4")
                    .header("range", range),
            )
            .await;
            assert_eq!(response.status(), 206);
            assert_eq!(response.headers()["content-length"], length);
            assert_eq!(response.headers()["content-range"], content_range);
            assert_eq!(response.headers()["accept-ranges"], "bytes");
            assert_bucket_body(response, count).await;
            assert_bucket_range(&stub, range);
        }
        stub.stop().await;
    })
    .await
    .expect("large bucket test timed out");
}

#[tokio::test]
async fn large_bucket_head_keeps_length() {
    timeout(Duration::from_secs(60), async {
        let stub = Stub::from_cases(Vec::new()).await;
        let (app, _slots) = single_slot(&stub);

        let _ = stub.take();
        let response = send(
            &app,
            HttpRequest::builder()
                .method(Method::HEAD)
                .uri("/events/large.mp4"),
        )
        .await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-length"], "33554433");
        assert_bucket_body(response, 0).await;
        let seen = stub.take();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, Method::HEAD);
        stub.stop().await;
    })
    .await
    .expect("large bucket test timed out");
}
