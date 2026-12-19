//! Legacy exporter surface. Never attach site session extractors here.
use crate::{
    customizations::catalog_art::live_svg,
    og::{board, canvas},
    state::AppState,
};
use arena::design_kit::{AssetKind, catalog_shapes};
use axum::{
    Router,
    body::{Body, HttpBody},
    extract::Request,
    http::{Method, StatusCode as Status, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
};
use chrono::{DateTime, Datelike, Utc};
use lazy_regex::{Lazy, Regex, lazy_regex};
use std::{
    io::Write,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::sync::Semaphore;

pub(super) mod game;
pub(crate) mod pool;
const VERSION: &str = env!("VERGEN_GIT_SHA");

pub(super) fn exporter_router(state: AppState) -> Router {
    Router::new()
        .route("/", any(system))
        .route("/version", any(system))
        .route("/healthz/alive", any(system))
        .route("/healthz/ready", any(system))
        .route("/robots.txt", any(system))
        .route("/avatars/", any(art))
        .route("/avatars/{*params}", any(art))
        .route("/customizations/{kind}/{file}", any(art))
        .route("/games/{id}/{file}", any(game::serve))
        .route("/games/{id}/frames/{file}", any(game::serve))
        .route("/games/{id}/frames/{turn}/{file}", any(game::serve))
        .fallback(exporter_miss)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::rate_limit::enforce,
        ))
        .layer(middleware::from_fn(strip_credentials))
        .layer(middleware::from_fn(head_aware))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            super::inject_trace_context,
        ))
        .with_state(state)
}

async fn strip_credentials(mut req: Request, next: Next) -> Response {
    // cja has already parsed cookies outside the branch. Clear both sources
    // before rate limiting so credentials can never select an account bucket.
    req.headers_mut().remove(header::COOKIE);
    req.headers_mut().remove(header::AUTHORIZATION);
    req.extensions_mut()
        .insert(tower_cookies::Cookies::default());
    // The limiter can reject an art request before the handler runs.
    let art_route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .is_some_and(|route| {
            route.as_str().starts_with("/avatars/")
                || route.as_str().starts_with("/customizations/")
        });
    let mut res = next.run(req).await;
    res.headers_mut()
        .remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    if art_route && res.status() == Status::TOO_MANY_REQUESTS {
        return no_store(res);
    }
    res
}

pub(super) async fn head_aware(mut req: Request, next: Next) -> Response {
    if req.method() != Method::HEAD {
        return next.run(req).await;
    }
    *req.method_mut() = Method::GET;
    let mut res = next.run(req).await;
    let Some(len) = res.body().size_hint().exact() else {
        return Status::INTERNAL_SERVER_ERROR.into_response();
    };
    res.headers_mut().insert(header::CONTENT_LENGTH, len.into());
    *res.body_mut() = Body::empty();
    res
}

async fn exporter_miss() -> Response {
    (Status::NOT_FOUND, "404 page not found\n").into_response()
}

async fn system(req: Request) -> Response {
    if req.method() != Method::GET {
        return exporter_miss().await;
    }
    match req.uri().path() {
        "/robots.txt" => "User-agent: *\nDisallow: /\n",
        "/healthz/alive" => "alive",
        "/healthz/ready" => "ready",
        _ => VERSION,
    }
    .into_response()
}

fn bad() -> Response {
    (Status::BAD_REQUEST, "bad request").into_response()
}

fn svg(body: String) -> Response {
    ([(header::CONTENT_TYPE, "image/svg+xml")], body).into_response()
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res.headers_mut().remove(header::ETAG);
    res
}

pub(super) async fn art(req: Request) -> Response {
    if req.method() != Method::GET {
        return exporter_miss().await;
    }
    let uri = req.uri();
    #[cfg(not(test))]
    let now = Utc::now();
    #[cfg(test)]
    let now = req
        .extensions()
        .get::<DateTime<Utc>>()
        .copied()
        .unwrap_or_else(Utc::now);
    let pool = &*RASTERS;
    #[cfg(test)]
    let pool = req.extensions().get::<RasterPool>().unwrap_or(pool);
    let decoded = urlencoding::decode(uri.path());
    let path = decoded.as_deref().unwrap_or(uri.path());
    let res = if decoded.is_err() {
        bad()
    } else if let Some(rest) = path.strip_prefix("/customizations/") {
        let Some((kind, file)) = rest.split_once('/') else {
            return exporter_miss().await;
        };
        let Some((name, ext)) = file.rsplit_once('.') else {
            return exporter_miss().await;
        };
        customization(kind, name, ext, uri.query().unwrap_or_default(), now)
    } else {
        let suffix = path
            .strip_prefix("/media")
            .unwrap_or(path)
            .strip_prefix("/avatars")
            .unwrap_or_default();
        match Avatar::parse(suffix, now) {
            Some((a, true)) => a.png(pool).await,
            Some((a, false)) => svg(a.svg(now.year())),
            None => bad(),
        }
    };
    // A release can turn an unknown-looking slug into live art at any time.
    if !res.status().is_success() {
        return no_store(res);
    }
    public(res, path)
}
fn public(mut res: Response, path: &str) -> Response {
    // Legacy validators ignore the query, even for recolored art.
    let tag = format!("\"{:x}\"", md5::compute(format!("{VERSION}/{path}")));
    let Ok(tag) = header::HeaderValue::from_str(&tag) else {
        return no_store(Status::INTERNAL_SERVER_ERROR.into_response());
    };
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("public, max-age=604800"),
    );
    res.headers_mut().insert(header::ETAG, tag);
    res
}
// The unescaped dot before the extension is intentional in the Go grammar.
static PARAMS: Lazy<Regex> =
    lazy_regex!(r"^/(?:[a-z-]{1,32}:[A-Za-z0-9#-]{0,32}/)*([0-9]{2,4})x([0-9]{2,4}).([a-z]{3,4})$");
static COLOR: Lazy<Regex> = lazy_regex!("^#?[A-Fa-f0-9]{6}$");
type Tile<'a> = (&'a str, &'static str);
struct Avatar<'a> {
    w: u32,
    h: u32,
    color: &'a str,
    head: Option<Tile<'a>>,
    tail: Option<Tile<'a>>,
}
impl<'a> Avatar<'a> {
    fn parse(path: &'a str, now: DateTime<Utc>) -> Option<(Self, bool)> {
        let caps = PARAMS.captures(path)?;
        let mut a = Self {
            w: caps[1].parse().ok()?,
            h: caps[2].parse().ok()?,
            color: "",
            head: None,
            tail: None,
        };
        let png = match &caps[3] {
            "png" => true,
            "svg" => false,
            _ => return None,
        };
        if a.w < 2 * a.h {
            return None;
        }
        for pair in path[..caps.get(1)?.start()]
            .split('/')
            .filter(|s| !s.is_empty())
        {
            let (key, v) = pair.split_once(':')?;
            if v.is_empty() {
                continue;
            }
            match key {
                "head" => a.head = Some(live_svg(AssetKind::Head, v, now)?),
                "tail" => a.tail = Some(live_svg(AssetKind::Tail, v, now)?),
                "color" if COLOR.is_match(v) => a.color = v,
                _ => return None,
            }
        }
        Some((a, png))
    }
    fn svg(&self, year: i32) -> String {
        fn inner(tile: Option<Tile<'_>>) -> &'static str {
            tile.and_then(|(_, xml)| xml.split_once('>')?.1.rsplit_once("</svg>"))
                .map_or("", |(body, _)| body.trim())
        }
        let (w, h, color) = (self.w, self.h, self.color);
        let (body, offset, head, tail) = (w - 2 * h, w - h, inner(self.head), inner(self.tail));
        format!(
            "<svg id=\"root\" xmlns=\"http://www.w3.org/2000/svg\" fill=\"{color}\" width=\"{w}\" height=\"{h}\">\n\
                \t<!-- Copyright (c) {year} Battlesnake Inc. -->\n\
                \t<g transform=\"scale(-1, 1) translate(-{h}, 0)\">\n\
                \t\t<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\" width=\"{h}\" height=\"{h}\">\n\
                \t\t\t{tail}\n\
                \t\t</svg>\n\
                \t</g>\n\
                \t<g transform=\"translate({h}, 0)\">\n\
                \t\t<rect width=\"{body}\" height=\"{h}\" />\n\
                \t</g>\n\
                \t<g transform=\"translate({offset}, 0)\">\n\
                \t\t<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\" width=\"{h}\" height=\"{h}\">\n\
                \t\t\t{head}\n\
                \t\t</svg>\n\
                \t</g>\n\
                </svg>"
        )
    }
    async fn png(&self, pool: &RasterPool) -> Response {
        let (w, h) = (self.w, self.h);
        let Some((row, weight)) = layout(w, h) else {
            return bad();
        };
        let color = canvas::parse_hex(self.color);
        let head = self.head.map(|t| t.0.to_owned());
        let tail = self.tail.map(|t| t.0.to_owned());
        match pool
            .run(weight, move || {
                let mut image = tiny_skia::Pixmap::new(w, h)?;
                let height = h as f32;
                let scale = height / 100.;
                if let Some(stem) = tail {
                    paint(
                        &mut image,
                        AssetKind::Tail,
                        &stem,
                        color,
                        tiny_skia::Transform::from_row(-scale, 0., 0., scale, height, 0.),
                    )?;
                }
                if let Some(c) = color
                    && w > 2 * h
                {
                    image.fill_rect(
                        tiny_skia::Rect::from_xywh(height, 0., (w - 2 * h) as f32, height)?,
                        &canvas::solid(c),
                        Default::default(),
                        None,
                    );
                }
                if let Some(stem) = head {
                    paint(
                        &mut image,
                        AssetKind::Head,
                        &stem,
                        color,
                        tiny_skia::Transform::from_row(scale, 0., 0., scale, (w - h) as f32, 0.),
                    )?;
                }
                encode(image, row).ok()
            })
            .await
        {
            Ok(Some(bytes)) => ([(header::CONTENT_TYPE, "image/png")], bytes).into_response(),
            Ok(None) => Status::INTERNAL_SERVER_ERROR.into_response(),
            // The fixed 19-byte body states its own length: the site
            // branch's compression layer (DEV-2384) hides body size hints,
            // so axum's automatic Content-Length insertion can't fire for
            // responses that pass through it.
            Err(()) => (
                [(
                    header::CONTENT_LENGTH,
                    header::HeaderValue::from_static("19"),
                )],
                (Status::SERVICE_UNAVAILABLE, "service unavailable"),
            )
                .into_response(),
        }
    }
}

// Board layers have already subtracted regions covered by inherited paint
// (e.g. pupils). With no inherited fill those regions must stay visible.
// Resolve the embedded SVG's fixed fills in source order in this case only.
fn fixed_fills(
    image: &mut tiny_skia::Pixmap,
    group: &usvg::Group,
    transform: tiny_skia::Transform,
) -> Option<()> {
    for node in group.children() {
        match node {
            usvg::Node::Group(g) if g.should_isolate() => composite_group(image, g, transform)?,
            usvg::Node::Group(g) => fixed_fills(image, g, transform)?,
            usvg::Node::Path(path) if path.is_visible() => {
                let Some(fill) = path.fill() else { continue };
                let usvg::Paint::Color(c) = fill.paint() else {
                    return None;
                };
                let color =
                    tiny_skia::Color::from_rgba8(c.red, c.green, c.blue, fill.opacity().to_u8());
                let rule = match fill.rule() {
                    usvg::FillRule::EvenOdd => tiny_skia::FillRule::EvenOdd,
                    usvg::FillRule::NonZero => tiny_skia::FillRule::Winding,
                };
                image.fill_path(
                    path.data(),
                    &canvas::solid(color),
                    rule,
                    transform.pre_concat(path.abs_transform()),
                    None,
                );
            }
            _ => {}
        }
    }
    Some(())
}

// Clip and fade the combined children once, so overlapping paths don't
// accumulate opacity. Work in bands to avoid another avatar-sized allocation.
fn composite_group(
    image: &mut tiny_skia::Pixmap,
    group: &usvg::Group,
    transform: tiny_skia::Transform,
) -> Option<()> {
    let canvas = tiny_skia::IntRect::from_xywh(0, 0, image.width(), image.height())?;
    let bounds = group
        .abs_layer_bounding_box()
        .transform(transform)?
        .to_rect()
        .round_out()?;
    let Some(bounds) = bounds.intersect(&canvas) else {
        return Some(());
    };
    let paint = tiny_skia::PixmapPaint {
        opacity: group.opacity().get(),
        ..Default::default()
    };
    // At most 64 KiB each for the layer and clip, plus 16 KiB of alpha.
    let rows = (16_384 / bounds.width()).max(1);
    for offset in (0..bounds.height()).step_by(rows as usize) {
        let x = bounds.x();
        let y = bounds.y() + i32::try_from(offset).ok()?;
        let local = transform.post_translate(-x as f32, -y as f32);
        let mut layer = tiny_skia::Pixmap::new(bounds.width(), rows.min(bounds.height() - offset))?;
        fixed_fills(&mut layer, group, local)?;
        if let Some(clip) = group.clip_path() {
            // usvg resolves clip geometry to opaque fills using the clip rule.
            let mut coverage = tiny_skia::Pixmap::new(layer.width(), layer.height())?;
            let clip_transform = local
                .pre_concat(group.abs_transform())
                .pre_concat(clip.transform());
            fixed_fills(&mut coverage, clip.root(), clip_transform)?;
            layer.apply_mask(&tiny_skia::Mask::from_pixmap(
                coverage.as_ref(),
                tiny_skia::MaskType::Alpha,
            ));
        }
        image.draw_pixmap(
            x,
            y,
            layer.as_ref(),
            &paint,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    Some(())
}

fn paint(
    image: &mut tiny_skia::Pixmap,
    kind: AssetKind,
    stem: &str,
    color: Option<tiny_skia::Color>,
    transform: tiny_skia::Transform,
) -> Option<()> {
    let shape = catalog_shapes::find(kind, stem)?;
    if let Some(c) = color {
        image.fill_path(
            &board::shape_path(shape)?,
            &canvas::solid(c),
            board::fill_rule(shape.fill_rule),
            transform,
            None,
        );
    } else {
        let xml = crate::customizations::catalog_art::svg(kind, stem)?.replacen(
            "<svg ",
            "<svg fill=\"none\" ",
            1,
        );
        let tree = usvg::Tree::from_str(&xml, &usvg::Options::default()).ok()?;
        return fixed_fills(image, tree.root(), transform);
    }
    for layer in board::layers(shape) {
        image.fill_path(
            &board::path_from_d(layer.d)?,
            &canvas::solid(canvas::parse_hex(layer.fill)?),
            board::fill_rule(layer.fill_rule),
            transform,
            None,
        );
    }
    Some(())
}

fn encode(image: tiny_skia::Pixmap, row: usize) -> Result<Vec<u8>, png::EncodingError> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let mut stream = writer.stream_writer()?;
    for line in image.take_demultiplied().chunks_exact(row) {
        stream.write_all(line)?;
    }
    stream.finish()?;
    writer.finish()?;
    Ok(bytes)
}

fn weight(bytes: usize) -> Option<u32> {
    bytes.div_ceil(1 << 20).try_into().ok()
}

fn layout(w: u32, h: u32) -> Option<(usize, u32)> {
    if w > 9999 || h == 0 || w < 2_u32.checked_mul(h)? {
        return None;
    }
    let row = usize::try_from(w).ok()?.checked_mul(4)?;
    Some((row, weight(row.checked_mul(h as usize)?)?))
}

// Bounds active pixel buffers. Encoder scratch and in-flight responses are extra.
#[derive(Clone)]
struct RasterPool {
    capacity: Arc<Semaphore>,
    waiters: Arc<Semaphore>,
    deadline: Duration,
}

static RASTERS: LazyLock<RasterPool> = LazyLock::new(RasterPool::production);
impl RasterPool {
    fn production() -> Self {
        Self::new(191, 8, Duration::from_secs(10))
    }
    fn new(capacity: usize, waiters: usize, deadline: Duration) -> Self {
        Self {
            capacity: Arc::new(Semaphore::new(capacity)),
            waiters: Arc::new(Semaphore::new(waiters)),
            deadline,
        }
    }
    async fn run<T: Send + 'static>(
        &self,
        weight: u32,
        job: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, ()> {
        let permit = match self.capacity.clone().try_acquire_many_owned(weight) {
            Ok(p) => p,
            Err(_) => {
                let _slot = self.waiters.clone().try_acquire_owned().map_err(|_| ())?;
                tokio::time::timeout(
                    self.deadline,
                    self.capacity.clone().acquire_many_owned(weight),
                )
                .await
                .map_err(|_| ())?
                .map_err(|_| ())?
            }
        };
        Ok(tokio::task::spawn_blocking(move || {
            // A disconnected client cannot cancel a running blocking task.
            let _permit = permit;
            job()
        })
        .await
        .unwrap_or_default())
    }
}

fn customization(kind: &str, name: &str, ext: &str, query: &str, now: DateTime<Utc>) -> Response {
    static NAME: Lazy<Regex> = lazy_regex!("^[A-Za-z0-9#-]{1,32}$");
    let kind = match kind {
        "head" => AssetKind::Head,
        "tail" => AssetKind::Tail,
        _ => return bad(),
    };
    if ext != "svg" || !NAME.is_match(name) {
        return bad();
    }
    let param = |key: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
            .unwrap_or_default()
    };
    let color = param("color");
    let color = if color.is_empty() {
        "000000"
    } else if COLOR.is_match(&color) {
        color.trim_start_matches('#')
    } else {
        return (
            Status::BAD_REQUEST,
            "color parameter should have the format #FFFFFF",
        )
            .into_response();
    };
    let Some((_, source)) = live_svg(kind, name, now) else {
        return (Status::NOT_FOUND, "resource not found").into_response();
    };
    let flip = param("flipped").is_empty() == (kind == AssetKind::Tail);
    match customize(source, color, flip) {
        Some(xml) => svg(xml),
        None => Status::INTERNAL_SERVER_ERROR.into_response(),
    }
}

// Retain catalog spelling and whitespace while expanding Go XML's empty elements.
fn customize(source: &str, color: &str, flip: bool) -> Option<String> {
    let doc = roxmltree::Document::parse(source).ok()?;
    let root = doc.root_element();
    let mut out = String::new();
    let mut start = 0;
    for node in root.descendants().filter(|n| n.is_element()) {
        let range = node.range();
        let end = range.start + source[range.clone()].find('>')?;
        let empty = source[..end].ends_with('/');
        if node != root && !empty {
            continue;
        }
        out.push_str(source[start..end - usize::from(empty)].trim_end());
        if node == root {
            out.push_str(&format!(" fill=\"#{}\"", color.to_ascii_lowercase()));
            if flip {
                out.push_str(" transform=\"scale(-1, 1) translate(-100, 0)\"");
            }
        }
        out.push('>');
        if empty {
            out.push_str(&format!("</{}>", node.tag_name().name()));
        }
        start = end + 1;
    }
    out.push_str(&source[start..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raster_limits() {
        assert_eq!(layout(9999, 4999), Some((39996, 191)));
        assert_eq!(layout(9999, 4999).unwrap().0 * 4999, 199_940_004);
        assert_eq!(layout(9999, 5000), None);
        assert_eq!(layout(384, 128), Some((1536, 1)));
        assert_eq!(weight(1 << 20), Some(1));
        assert_eq!(weight((1 << 20) + 1), Some(2));
        let pool = RasterPool::production();
        assert_eq!(pool.capacity.available_permits(), 191);
        assert_eq!(pool.waiters.available_permits(), 8);
        assert_eq!(pool.deadline, Duration::from_secs(10));
        for (stem, accent) in [
            ("beach-puffin-special", "#e84600"),
            ("cosmic-horror-special", "#ff7900"),
        ] {
            let shape = catalog_shapes::find(AssetKind::Head, stem).unwrap();
            assert!(
                board::layers(shape)
                    .iter()
                    .any(|layer| layer.fill == accent)
            );
        }
    }

    #[test]
    fn transparent_odd_rows() {
        let mut image = tiny_skia::Pixmap::new(3, 2).unwrap();
        image.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 128));
        image.data_mut()[20..].copy_from_slice(&[0, 64, 0, 64]);
        let bytes = encode(image, 12).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut rgba = [0; 24];
        let info = reader.next_frame(&mut rgba).unwrap();
        assert_eq!((info.width, info.height), (3, 2));
        assert_eq!(&rgba[..20], &[255, 0, 0, 128].repeat(5));
        assert_eq!(rgba[20..], [0, 255, 0, 64]);
    }

    #[tokio::test]
    async fn worker_owns_capacity_after_disconnect() {
        let pool = RasterPool::new(3, 1, Duration::from_secs(1));
        let held = pool.capacity.try_acquire_many(2).unwrap();
        assert_eq!(pool.run(1, || Some(7)).await, Ok(Some(7)));
        drop(held);
        let pool = RasterPool::new(1, 1, Duration::from_secs(1));
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, finish) = std::sync::mpsc::channel();
        let mut task = Box::pin(pool.run(1, move || {
            entered.send(()).unwrap();
            finish.recv().unwrap();
            Some(())
        }));
        tokio::select! {_=&mut task=>panic!("worker finished early"),r=started=>r.unwrap()}
        drop(task);
        assert!(pool.capacity.try_acquire().is_err());
        release.send(()).unwrap();
        let _restored = tokio::time::timeout(Duration::from_secs(2), pool.capacity.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn overload(db: sqlx::PgPool) {
        use tower::ServiceExt;
        let router = super::super::routes(AppState::test_from_pool(db))
            .unwrap()
            .into_router();
        for overflow in [true, false] {
            let pool = RasterPool::new(
                1,
                8,
                if overflow {
                    Duration::from_secs(60)
                } else {
                    Duration::from_millis(5)
                },
            );
            let held = pool.capacity.try_acquire().unwrap();
            let call = |site: bool, method: &str, suffix: &str| {
                let (host, prefix) = if site {
                    ("localhost", "/media")
                } else {
                    (crate::config::DEFAULT_EXPORTER_HOSTS[0], "")
                };
                router.clone().oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(format!("{prefix}/avatars/{suffix}"))
                        .header("host", host)
                        .extension(pool.clone())
                        .extension(crate::customizations::release::utc(1_797_000_000))
                        .body(Body::empty())
                        .unwrap(),
                )
            };
            let mut pending = Vec::new();
            if overflow {
                for i in 0..8 {
                    let mut future = Box::pin(call(i % 2 == 0, "GET", "384x128.png"));
                    std::future::poll_fn(|cx| {
                        assert!(future.as_mut().poll(cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                    pending.push(future);
                }
                assert_eq!(pool.waiters.available_permits(), 0);
            }
            for site in [false, true] {
                let hidden = call(site, "GET", "head:survive-box/9999x4999.png")
                    .await
                    .unwrap();
                assert_eq!(hidden.status(), 400);
                for method in ["GET", "HEAD"] {
                    let res = tokio::time::timeout(
                        Duration::from_secs(1),
                        call(site, method, "384x128.png"),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    assert_eq!(res.status(), 503);
                    assert_eq!(res.headers()["content-type"], "text/plain; charset=utf-8");
                    assert_eq!(res.headers()["content-length"], "19");
                    assert_eq!(res.headers()["cache-control"], "no-store");
                    assert!(!res.headers().contains_key("etag"));
                    let body = axum::body::to_bytes(res.into_body(), 100).await.unwrap();
                    assert_eq!(
                        body.as_ref(),
                        if method == "GET" {
                            &b"service unavailable"[..]
                        } else {
                            &[]
                        }
                    );
                }
            }
            drop(pending);
            assert_eq!(pool.waiters.available_permits(), 8);
            drop(held);
            for site in [false, true] {
                let ok = call(site, "GET", "384x128.png").await.unwrap();
                assert_eq!(ok.status(), 200);
                assert_eq!(ok.headers()["content-type"], "image/png");
                assert!(ok.headers().contains_key("etag"));
            }
            assert_eq!(pool.capacity.available_permits(), 1);
        }
    }
}
