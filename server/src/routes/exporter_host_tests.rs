const IDS: &[&str] = &[
    "avatar--accent1--png",
    "avatar--accent1--svg",
    "avatar--accent2--png",
    "avatar--accent2--svg",
    "avatar--bad-color",
    "avatar--bad-dimensions",
    "avatar--bad-ext",
    "avatar--bad-key",
    "avatar--default--png",
    "avatar--default--svg",
    "avatar--unknown-head",
    "custom--bad-color",
    "custom--bad-ext",
    "custom--bad-type",
    "custom--head--both",
    "custom--head--color",
    "custom--head--flipped",
    "custom--head--plain",
    "custom--tail--both",
    "custom--tail--color",
    "custom--tail--flipped",
    "custom--tail--plain",
    "custom--unknown",
    "system--alive",
    "system--ready",
    "system--robots",
    "system--root",
    "system--unknown",
    "system--version",
    "wide--accent1--png",
    "wide--accent1--svg",
    "wide--accent2--png",
    "wide--accent2--svg",
    "wide--default--png",
    "wide--default--svg",
];

use crate::{
    customizations::{release, season1},
    state::AppState,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode, header},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use std::{collections::BTreeSet, sync::Arc};
use tower::ServiceExt;
const HOST: &str = "exporter.battlesnake.com";
const SITE: &str = "localhost";
const BEFORE: DateTime<Utc> = release::utc(1_797_000_000);

fn app(state: AppState) -> Router {
    super::routes(state).expect("asset router").into_router()
}

fn request(host: &str, path: &str, method: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", host)
        .extension(BEFORE)
        .body(Body::empty())
        .unwrap()
}
type Reply = (StatusCode, HeaderMap, Vec<u8>);
async fn send(router: &Router, req: Request<Body>) -> Reply {
    let (parts, body) = router.clone().oneshot(req).await.unwrap().into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, usize::MAX).await.unwrap().to_vec(),
    )
}

async fn get(router: &Router, path: &str) -> Reply {
    send(router, request(HOST, path, "GET")).await
}

fn anonymous(headers: &HeaderMap) {
    assert!(!headers.contains_key(header::SET_COOKIE));
    assert!(
        !headers
            .keys()
            .any(|k| k.as_str().starts_with("access-control-"))
    );
}

fn assert_no_store(headers: &HeaderMap) {
    assert_eq!(headers.get_all("cache-control").iter().count(), 1);
    assert_eq!(headers["cache-control"], "no-store");
    assert!(!headers.contains_key("etag"));
}

fn assert_headers(row: &Value, status: StatusCode, headers: &HeaderMap) {
    anonymous(headers);
    let path = row["path"].as_str().unwrap().split('?').next().unwrap();
    let assert_matches_fixture = |name: &str| {
        let actual: Vec<_> = headers
            .get_all(name)
            .iter()
            .map(|h| h.to_str().unwrap())
            .collect();
        let expected = row["response_headers"]
            .get(name)
            .cloned()
            .unwrap_or_else(|| serde_json::json!([]));
        assert_eq!(serde_json::json!(actual), expected, "{}", row["id"]);
    };
    assert_matches_fixture("content-type");
    if !status.is_success()
        && (path.starts_with("/avatars/") || path.starts_with("/customizations/"))
    {
        assert_no_store(headers);
        return;
    }
    assert_matches_fixture("cache-control");
    if row["response_headers"]["etag"].is_null() {
        assert!(!headers.contains_key("etag"));
    } else {
        let digest = md5::compute(format!("{}/{path}", env!("VERGEN_GIT_SHA")));
        assert_eq!(headers.get_all("etag").iter().count(), 1);
        assert_eq!(headers["etag"], format!("\"{digest:x}\""));
    }
}

fn pixels(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .unwrap();
    let mut data = vec![0; decoder.output_buffer_size().unwrap()];
    let info = decoder.next_frame(&mut data).unwrap();
    assert_eq!(
        (info.width, info.height, info.color_type, info.bit_depth),
        (384, 128, png::ColorType::Rgba, png::BitDepth::Eight)
    );
    data
}

fn compare_pixels(id: &str, data: &[u8], expected: &[u8], max_large: usize) {
    assert_eq!(data.len(), expected.len(), "{id}");
    let mut sum = 0;
    let mut large = 0;
    let actual_pixels = data.as_chunks::<4>().0;
    for (a, b) in actual_pixels.iter().zip(expected.as_chunks::<4>().0) {
        let premul = |p: &[u8; 4], i: usize| {
            if i == 3 {
                u32::from(p[3])
            } else {
                (u32::from(p[i]) * u32::from(p[3]) + 127) / 255
            }
        };
        let mut peak = 0;
        for i in 0..4 {
            let delta = premul(a, i).abs_diff(premul(b, i));
            sum += delta;
            peak = peak.max(delta);
        }
        large += usize::from(peak > 32);
    }
    assert!(
        sum <= 384 * 128 * 4 * 2 && large <= max_large,
        "{id}: {sum} {large}"
    );
}

fn compare_png(id: &str, actual: &[u8], expected: &[u8]) {
    let data = pixels(actual);
    compare_pixels(id, &data, &pixels(expected), 384 * 128 / 50);
    let actual_pixels = data.as_chunks::<4>().0;
    let accent = match id {
        "wide--accent1--png" => [232, 70, 0, 255],
        "wide--accent2--png" => [255, 121, 0, 255],
        _ => {
            assert!(data.iter().all(|v| *v == 0));
            return;
        }
    };
    assert!(actual_pixels.contains(&accent));
}

#[sqlx::test(migrations = "../migrations")]
async fn hashless_png_preserves_group_clips_and_opacity(pool: PgPool) {
    let router = app(AppState::test_from_pool(pool));
    for tile in [
        "tail:pirate-special",
        "head:crystal-power",
        "tail:crystal-power",
    ] {
        for (param, fill) in [("", ""), ("color:12ABEF/", "12ABEF")] {
            let path = format!("/avatars/{tile}/{param}384x128");
            let (status, _, svg) = get(&router, &format!("{path}.svg")).await;
            assert_eq!(status, 200, "{path}.svg");
            // The legacy rasterizer treats an empty or hashless inherited fill
            // as transparent. Make that explicit for resvg's full-strip render.
            let svg = String::from_utf8(svg).unwrap().replacen(
                &format!(r#"fill="{fill}""#),
                r#"fill="none""#,
                1,
            );
            let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
            let mut expected = tiny_skia::Pixmap::new(384, 128).unwrap();
            resvg::render(
                &tree,
                tiny_skia::Transform::identity(),
                &mut expected.as_mut(),
            );
            assert!(expected.pixels().iter().any(|p| p.alpha() > 0), "{path}");

            let (status, _, png) = get(&router, &format!("{path}.png")).await;
            assert_eq!(status, 200, "{path}.png");
            // The pirate clip affects fewer pixels than the golden's 2% allowance.
            // Both renderers use tiny-skia, so allow only a few edge differences.
            compare_pixels(&path, &pixels(&png), &expected.take_demultiplied(), 32);
        }
    }
}

async fn compare_body(router: &Router, row: &Value, expected: &[u8], body: &[u8]) {
    let id = row["id"].as_str().unwrap();
    match id {
        "system--root" | "system--version" => {
            assert_eq!(body, env!("VERGEN_GIT_SHA").as_bytes());
            assert!(!body.is_empty() && !body.contains(&b'\n'));
        }
        _ if id.starts_with("wide--") && id.ends_with("--png") => compare_png(id, body, expected),
        _ => {
            assert_eq!(body, expected, "{id}");
            if id.starts_with("wide--") {
                let xml = std::str::from_utf8(expected).unwrap();
                roxmltree::Document::parse(xml).unwrap();
                let mut req = request(HOST, row["path"].as_str().unwrap(), "GET");
                req.extensions_mut().insert(release::utc(1_798_761_600));
                assert_eq!(
                    send(router, req).await.2,
                    xml.replace(
                        "Copyright (c) 2026 Battlesnake Inc.",
                        "Copyright (c) 2027 Battlesnake Inc."
                    )
                    .as_bytes()
                );
            }
        }
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn replay(pool: PgPool) {
    let router = app(AppState::test_from_pool(pool));
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/legacy_hosts/exporter");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let mut seen = BTreeSet::new();
    for row in manifest["cases"].as_array().unwrap() {
        let id = row["id"].as_str().unwrap();
        if !row["slot"].is_null()
            || matches!(
                id,
                "ascii--bad-frame"
                    | "ascii--missing-game"
                    | "native--ascii"
                    | "native--txt"
                    | "play--ascii"
                    | "play--txt"
            )
        {
            continue;
        }
        assert!(seen.insert(id) && row["incomplete"].is_null());
        assert_eq!(row["host"], HOST);
        let expected = std::fs::read(dir.join(row["body_file"].as_str().unwrap())).unwrap();
        for origin in [false, true] {
            let mut length = None;
            for method in ["GET", "HEAD"] {
                let mut req = request(HOST, row["path"].as_str().unwrap(), method);
                req.extensions_mut().insert(release::utc(1_797_120_000));
                for (k, v) in row["request_headers"].as_object().unwrap() {
                    req.headers_mut().insert(
                        k.parse::<header::HeaderName>().unwrap(),
                        v.as_str().unwrap().parse().unwrap(),
                    );
                }
                if origin {
                    req.headers_mut()
                        .insert(header::ORIGIN, "https://example.org".parse().unwrap());
                }
                let (status, headers, body) = send(&router, req).await;
                assert_eq!(row["status"], status.as_u16(), "{id}");
                assert_headers(row, status, &headers);
                if method == "GET" {
                    length = Some(body.len().to_string());
                    compare_body(&router, row, &expected, &body).await;
                } else {
                    assert_eq!(headers["content-length"], length.as_ref().unwrap().as_str());
                    assert!(body.is_empty());
                }
            }
        }
    }
    assert_eq!(seen, IDS.iter().copied().collect());
}

#[sqlx::test(migrations = "../migrations")]
async fn isolation(pool: PgPool) {
    let state = AppState::test_from_pool(pool.clone());
    let router = app(state.clone());
    for path in [
        "/health",
        "/battlesnakes",
        "/api",
        "/api/me",
        "/auth",
        "/auth/github",
        "/login",
        "/media/avatars/384x128.svg",
        "/games/a/gif",
        "/games/a/frames/0.txt",
        "/customizations/head/default",
    ] {
        for method in ["GET", "HEAD"] {
            let (status, h, body) = send(&router, request(HOST, path, method)).await;
            assert_eq!(status, 404);
            anonymous(&h);
            for name in ["cache-control", "etag", "location", "allow"] {
                assert!(!h.contains_key(name));
            }
            assert_eq!(h["content-length"], "19");
            if method == "GET" {
                assert_eq!(body, b"404 page not found\n")
            } else {
                assert!(body.is_empty())
            }
        }
    }
    for (method, path) in [("POST", "/avatars/384x128.svg"), ("OPTIONS", "/version")] {
        let (status, h, body) = send(&router, request(HOST, path, method)).await;
        assert_eq!(status, 404);
        assert_eq!(body, b"404 page not found\n");
        anonymous(&h);
        assert!(
            !h.contains_key("allow") && !h.contains_key("etag") && !h.contains_key("cache-control")
        );
    }
    let play = send(&router, request("play.battlesnake.com", "/login", "GET")).await;
    assert!(play.0.is_redirection() && play.1.contains_key("location"));
    assert_eq!(
        send(
            &router,
            request("engine.battlesnake.com", "/version", "GET")
        )
        .await
        .2,
        env!("VERGEN_GIT_SHA").as_bytes()
    );
    for hosts in [vec![], vec!["disabled.invalid".to_owned()]] {
        let mut changed = state.clone();
        Arc::make_mut(&mut changed.config).exporter_hosts = hosts.clone();
        let other = app(changed);
        for host in [SITE, HOST] {
            let health = send(&other, request(host, "/health", "GET")).await;
            assert_eq!(health.0, 200);
            assert_eq!(
                serde_json::from_slice::<Value>(&health.2).unwrap()["liveness"],
                "alive"
            );
        }
        let replacement = send(&other, request("disabled.invalid", "/health", "GET")).await;
        assert_eq!(replacement.0, if hosts.is_empty() { 200 } else { 404 });
    }
}

async fn sessions(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM sessions")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../migrations")]
async fn gates_and_profile(pool: PgPool) {
    let router = app(AppState::test_from_pool(pool.clone()));
    let before = sessions(&pool).await;
    let path = "/avatars/head:viper/tail:default/color:%2312ABEF/320x100.svg";
    let preview = get(&router, path).await;
    assert_eq!(preview.0, 200);
    assert_eq!(
        preview.2,
        get(&router, &path.replace("viper", "rattler")).await.2
    );
    let site = format!("/media{path}");
    let local = send(&router, request(SITE, &site, "GET")).await;
    anonymous(&local.1);
    assert_eq!(local.2, preview.2);
    let head = send(&router, request(SITE, &site, "HEAD")).await;
    assert!(head.2.is_empty());
    assert_eq!(head.1["content-length"], preview.2.len().to_string());
    for kind in ["head", "tail"] {
        for (host, path) in [
            (HOST, format!("/customizations/{kind}/survive-box.svg")),
            (HOST, format!("/avatars/{kind}:survive-box/384x128.svg")),
            (HOST, format!("/avatars/{kind}:survive-box/384x128.png")),
            (
                SITE,
                format!("/media/avatars/{kind}:survive-box/384x128.png"),
            ),
            (
                SITE,
                format!("/media/avatars/{kind}:survive-box/384x128.svg"),
            ),
        ] {
            let unknown = send(
                &router,
                request(host, &path.replace("survive-box", "missing-dev3127"), "GET"),
            )
            .await;
            let hidden = send(&router, request(host, &path, "GET")).await;
            anonymous(&hidden.1);
            assert_eq!((hidden.0, &hidden.2), (unknown.0, &unknown.2));
            assert_no_store(&unknown.1);
            assert_no_store(&hidden.1);
            if path.starts_with("/customizations") {
                assert_eq!(hidden.0, 404);
                assert_eq!(hidden.2, b"resource not found");
            } else {
                assert_eq!(hidden.0, 400);
                assert_eq!(hidden.2, b"bad request");
            }
            let mut req = request(host, &path, "GET");
            req.extensions_mut()
                .insert(season1::RELEASE_JAN_01 + chrono::Duration::hours(1));
            let live = send(&router, req).await;
            assert_eq!(live.0, 200, "{path}");
            assert_eq!(live.1["cache-control"], "public, max-age=604800");
            assert!(live.1.contains_key("etag"));
            assert!(!live.2.is_empty());
        }
    }
    assert_eq!(before, sessions(&pool).await);
}

#[sqlx::test(migrations = "../migrations")]
async fn parsing_and_query_variants(pool: PgPool) {
    let router = app(AppState::test_from_pool(pool));
    for suffix in [
        "",
        "oops:x/384x128.svg",
        "color:ZZZZZZ/384x128.svg",
        "head:missing/384x128.svg",
        "head:missing/head:viper/384x128.svg",
        "255x128.svg",
        "10000x128.svg",
        "00x00.png",
        "384x1.svg",
        "384x128.SVG",
        "384x128.xyz",
    ] {
        let (status, headers, body) = get(&router, &format!("/avatars/{suffix}")).await;
        assert_eq!(status, 400, "{suffix}");
        assert_no_store(&headers);
        assert_eq!(body, b"bad request");
    }
    let valid = get(
        &router,
        "/avatars/oops:/color:ffffff/color:12ABEF/256x128!svg",
    )
    .await;
    assert_eq!(valid.0, 200);
    assert!(
        String::from_utf8(valid.2)
            .unwrap()
            .contains("fill=\"12ABEF\"")
    );
    let painted = get(
        &router,
        "/avatars/head:beach-puffin-special/color:%2312ABEF/384x128.png",
    )
    .await;
    let rgba = pixels(&painted.2);
    for y in 60..68 {
        for x in 180..188 {
            let i = (384 * y + x) * 4;
            assert_eq!(rgba[i..i + 4], [18, 171, 239, 255]);
        }
    }
    assert!(rgba.as_chunks::<4>().0.contains(&[232, 70, 0, 255]));
    let path = "/customizations/head/viper.svg";
    let plain = get(&router, path).await;
    assert_eq!(plain.0, 200);
    assert_eq!(
        plain.2,
        get(&router, "/customizations/head/rattler.svg").await.2
    );
    let colored = get(
        &router,
        &format!("{path}?color=%2312ABEF&color=bad&flipped=0"),
    )
    .await;
    assert_eq!(colored.0, 200);
    let xml = String::from_utf8(colored.2).unwrap();
    assert!(xml.contains("fill=\"#12abef\" transform=\"scale(-1, 1) translate(-100, 0)\""));
    assert_ne!(plain.2, xml.as_bytes());
    let bad = get(&router, &format!("{path}?color=bad")).await;
    assert_eq!(bad.0, 400);
    assert_no_store(&bad.1);
    assert_eq!(bad.2, b"color parameter should have the format #FFFFFF");
    let repeat = get(&router, path).await;
    for h in [&plain.1, &colored.1, &repeat.1] {
        assert_eq!(h["cache-control"], "public, max-age=604800");
        assert_eq!(h["etag"], plain.1["etag"]);
    }
    assert_eq!(plain.2, repeat.2);
}

#[sqlx::test(migrations = "../migrations")]
async fn credentials_never_bypass_ip_limits(pool: PgPool) {
    use super::test_support::{create_user, create_user_session, signed_session_cookie};
    use crate::models::{
        api_token::{Permission, SnakeAccess, create_api_token},
        session::SESSION_COOKIE_NAME,
    };
    let mut state = AppState::test_from_pool(pool.clone());
    Arc::make_mut(&mut state.config).rate_limits_enabled = true;
    let session = create_user_session(&pool, 31271, false).await;
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={}",
        signed_session_cookie(&state, session)
    );
    let user = create_user(&pool, 31272, false).await;
    let token = create_api_token(
        &pool,
        user,
        "exporter",
        &[Permission::ProfileRead],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();
    let router = app(state);
    for (name, value, site, ip, fresh) in [
        (header::COOKIE, cookie, "/me", "192.0.2.1", "192.0.2.2"),
        (
            header::AUTHORIZATION,
            format!("Bearer {}", token.secret),
            "/api/me",
            "192.0.2.3",
            "192.0.2.4",
        ),
    ] {
        let credential = |mut req: Request<Body>| {
            req.headers_mut()
                .insert(name.clone(), value.parse().unwrap());
            req
        };
        let forwarded = |path: &str, method: &str, ip: &str| {
            let mut req = request(HOST, path, method);
            req.headers_mut()
                .insert("x-forwarded-for", ip.parse().unwrap());
            req
        };
        assert_eq!(
            send(&router, credential(request(SITE, site, "GET")))
                .await
                .0,
            200
        );
        for path in ["/version", "/avatars/384x128.svg"] {
            for method in ["GET", "HEAD"] {
                let anon = send(&router, request(HOST, path, method)).await;
                let auth = send(&router, credential(request(HOST, path, method))).await;
                anonymous(&auth.1);
                assert_eq!((anon.0, anon.2), (auth.0, auth.2));
                for key in ["etag", "cache-control", "content-type", "content-length"] {
                    assert_eq!(anon.1.get(key), auth.1.get(key));
                }
            }
        }
        for _ in 0..crate::rate_limit::POLICY.general_per_minute {
            assert_eq!(send(&router, forwarded("/version", "GET", ip)).await.0, 200);
        }
        let throttled = send(&router, forwarded("/version", "GET", ip)).await;
        assert_eq!(throttled.0, 429);
        for path in [
            "/version",
            "/avatars/384x128.png",
            "/customizations/head/viper.svg",
            "/api/unknown",
        ] {
            for method in ["GET", "HEAD"] {
                let denied = send(&router, credential(forwarded(path, method, ip))).await;
                assert_eq!(denied.0, 429);
                anonymous(&denied.1);
                if path.starts_with("/avatars/") || path.starts_with("/customizations/") {
                    assert_no_store(&denied.1);
                }
                if method == "HEAD" {
                    assert!(denied.2.is_empty());
                    assert_eq!(denied.1["content-length"], throttled.2.len().to_string());
                }
                assert_eq!(send(&router, forwarded("/version", "GET", ip)).await.0, 429);
            }
        }
        assert_eq!(
            send(&router, forwarded("/healthz/alive", "GET", ip))
                .await
                .2,
            b"alive"
        );
        for path in ["/version", "/avatars/384x128.png"] {
            assert_eq!(
                send(&router, credential(forwarded(path, "GET", fresh)))
                    .await
                    .0,
                200
            );
        }
    }
}
