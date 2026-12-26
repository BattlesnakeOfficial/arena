const IDS: &[&str] = &[
    "ascii--bad-frame",
    "ascii--missing-game",
    "gif--bad-size",
    "gif--missing-game",
    "native--ascii",
    "native--frame--replacement",
    "native--frame-sized--replacement",
    "native--txt",
    "native--whole",
    "native--whole-sized",
    "play--ascii",
    "play--frame",
    "play--frame-sized",
    "play--txt",
    "play--whole",
    "play--whole-sized",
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
const HOST: &str = crate::config::DEFAULT_EXPORTER_HOSTS[0];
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

#[sqlx::test(migrator = "arena::MIGRATOR")]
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

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn replay(pool: PgPool) {
    let router = app(seed(&pool).await);
    let mut incomplete = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/legacy_hosts/exporter");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let mut seen = BTreeSet::new();
    for row in manifest["cases"].as_array().unwrap() {
        let id = row["id"].as_str().unwrap();
        if !row["incomplete"].is_null() {
            assert!(incomplete.insert(id));
            continue;
        }
        if let Some(slot) = row["slot"].as_str() {
            assert!(slots.insert(slot));
        }
        assert!(seen.insert(id));
        assert_eq!(row["host"], HOST);
        let expected = row["body_file"]
            .as_str()
            .map(|file| std::fs::read(dir.join(file)).unwrap());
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
                    if let Some(expected) = &expected {
                        compare_body(&router, row, expected, &body).await;
                    } else {
                        assert_eq!(metadata(&body), row["gif"], "{id}");
                    }
                } else {
                    assert_eq!(headers["content-length"], length.as_ref().unwrap().as_str());
                    assert!(body.is_empty());
                }
            }
        }
    }
    assert_eq!(
        incomplete,
        BTreeSet::from(["native--frame", "native--frame-sized"])
    );
    assert_eq!(slots.len(), 10);
    assert_eq!(seen.len(), IDS.len());
    assert_eq!(seen, IDS.iter().copied().collect());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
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
        "/games/a/gifs",
        "/games/a/frames/0.txtx",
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

#[sqlx::test(migrator = "arena::MIGRATOR")]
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

#[sqlx::test(migrator = "arena::MIGRATOR")]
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

#[sqlx::test(migrator = "arena::MIGRATOR")]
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

const NATIVE: &str = "04e473b4-a40b-4c59-9c90-3557bc889db1";
const PLAY: &str = "addedb91-93ef-4889-a936-d0caef728a8c";
async fn seed(pool: &PgPool) -> AppState {
    let (state, id) = super::game::api::fixtures::capture_fixture(pool)
        .await
        .unwrap();
    assert_ne!(id.to_string(), PLAY);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM turns WHERE game_id=$1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap(),
        0
    );
    // Public engine GET /games/04e473b4-a40b-4c59-9c90-3557bc889db1/frames?offset=0&limit=100
    // Board inputs only, with anonymized names.
    let data: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/exporter-native-04e473b4.json"
    ))
    .unwrap();
    let id = uuid::Uuid::parse_str(NATIVE).unwrap();
    sqlx::query(
        "INSERT INTO games (game_id,board_size,game_type,status) VALUES ($1,'11x11',$2,'finished')",
    )
    .bind(id)
    .bind(crate::models::game::GameType::Standard.as_str())
    .execute(pool)
    .await
    .unwrap();
    let frames = data["Frames"].as_array().unwrap();
    assert_eq!(data["Count"], 23);
    assert_eq!(frames.len(), 23);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f["Turn"], i);
        sqlx::query("INSERT INTO turns (game_id,turn_number,frame_data) VALUES ($1,$2,$3)")
            .bind(id)
            .bind(i32::try_from(i).unwrap())
            .bind(f)
            .execute(pool)
            .await
            .unwrap();
    }
    state
}
fn metadata(bytes: &[u8]) -> Value {
    let mut reader = gif::DecodeOptions::new().read_info(bytes).unwrap();
    let mut delays = vec![];
    while let Some(f) = reader.read_next_frame().unwrap() {
        delays.push(f.delay);
    }
    let repeat = match reader.repeat() {
        gif::Repeat::Infinite => Some(0),
        gif::Repeat::Finite(0) => None,
        gif::Repeat::Finite(n) => Some(n),
    };
    serde_json::json!({"width":reader.width(),"height":reader.height(),"frames":delays.len(),"delays_cs":delays,"loop":repeat})
}

fn check_source(path: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let file = entry?.path();
        if file.is_dir() {
            check_source(&file)?;
        } else if file.extension().is_some_and(|x| x == "rs") {
            let source = std::fs::read_to_string(&file)?;
            for (i, line) in source.lines().enumerate() {
                for host in ["media", "exporter"] {
                    let domain = format!("{host}.battlesnake.com");
                    if !line.contains(&domain) {
                        continue;
                    }
                    let name = host.to_ascii_uppercase();
                    if file
                        == std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/config.rs")
                        && line
                            == format!("pub const DEFAULT_{name}_HOSTS: &[&str] = &[\"{domain}\"];")
                    {
                        continue;
                    }
                    let prefix = source.lines().take(i + 1).collect::<Vec<_>>().join("\n");
                    assert!(negative(&prefix, &domain), "{}:{}", file.display(), i + 1);
                }
            }
        }
    }
    Ok(())
}

/// Track the outermost test body, ignoring comments and string contents.
/// Apostrophes are left alone for lifetimes like &'static str, so character
/// literals containing braces or double quotes can confuse this scanner.
fn in_test_scope(context: &str) -> bool {
    // Keep punctuation and identifiers intact for attribute and item matching.
    let mut code = String::new();
    let mut chars = context.chars().peekable();
    let mut comments = 0;
    while let Some(c) = chars.next() {
        if c == '/' && chars.next_if_eq(&'*').is_some() {
            comments += 1;
            code.push(' ');
        } else if comments > 0 {
            if c == '*' && chars.next_if_eq(&'/').is_some() {
                comments -= 1;
            }
        } else if c == '/' && chars.next_if_eq(&'/').is_some() {
            chars.by_ref().take_while(|&ch| ch != '\n').count();
            code.push(' ');
        } else if c == '"' {
            let prefix = code.trim_end_matches('#');
            if prefix.ends_with('r') {
                let hashes = &code[prefix.len()..];
                while let Some(ch) = chars.next() {
                    if ch == '"' && hashes.chars().all(|h| chars.next_if_eq(&h).is_some()) {
                        break;
                    }
                }
            } else {
                while let Some(ch) = chars.next() {
                    match ch {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
            }
            code.push(' ');
        } else {
            code.push(c);
        }
    }

    #[derive(Clone, Copy)]
    enum Marker {
        None,
        Config,
        Test,
        Item,
    }
    let mut marker = Marker::None;
    let mut depth = 0;
    let mut rest = code.trim_start();
    while !rest.is_empty() {
        if depth == 0 && rest.starts_with("#[") {
            let attr = &rest[2..];
            let Some((name, tail)) = attr.split_once(']') else {
                return false;
            };
            let name = name.trim();
            if name == "cfg(test)" {
                marker = Marker::Config;
            } else if name == "test" || name == "sqlx::test" || name.starts_with("sqlx::test(") {
                marker = Marker::Test;
            }
            rest = tail.trim_start();
            continue;
        }

        let len = rest
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        let (token, tail) = rest.split_at(if len == 0 {
            rest.chars().next().unwrap().len_utf8()
        } else {
            len
        });
        rest = tail.trim_start();
        if depth > 0 {
            match token {
                "{" => depth += 1,
                "}" => depth -= 1,
                _ => {}
            }
            continue;
        }
        marker = match (marker, token) {
            (_, ";" | "}") => Marker::None,
            (Marker::Item, "{") => {
                depth = 1;
                Marker::None
            }
            (Marker::Item, _) => Marker::Item,
            (Marker::Config, "mod" | "fn") | (Marker::Test, "fn") => Marker::Item,
            (_, "pub") => {
                if rest.starts_with('(') {
                    let Some((_, tail)) = rest.split_once(')') else {
                        return false;
                    };
                    rest = tail.trim_start();
                }
                marker
            }
            (_, "async" | "const" | "unsafe" | "extern") => marker,
            _ => Marker::None,
        };
    }
    depth > 0
}

fn negative(prefix: &str, domain: &str) -> bool {
    let Some((context, body)) = prefix.rsplit_once("assert!(") else {
        return false;
    };
    in_test_scope(context)
        && !body.trim_end_matches(';').contains(';')
        && body.split("&&").any(|part| {
            part.trim().starts_with('!') && part.contains(&format!(".contains(\"{domain}\")"))
        })
}
#[test]
fn no_legacy_links() {
    let module = "#[cfg(test)] mod tests { fn check() {";
    assert!(negative(
        &format!("{module} assert!(\n !x.contains(\"example\"))"),
        "example"
    ));
    assert!(!negative(
        &format!("{module} assert!(\n x.contains(\"example\"))"),
        "example"
    ));
    assert!(!negative("let url=\"example\";", "example"));

    let assertion = r#"assert!(!x.contains("example"));"#;
    for closed in [
        "#[cfg(test)] mod tests { #[test] fn check() {} }",
        r#"#[cfg(test)] mod tests { #[test] fn check() { let s = "{"; } }"#,
    ] {
        assert!(!negative(
            &format!("{closed} fn prod() {{ {assertion}"),
            "example"
        ));
    }
    assert!(negative(
        &format!("#[cfg(test)] pub(crate) mod t {{ fn check() {{ {assertion}"),
        "example"
    ));
    let standalone = r#"#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn check(pool: PgPool) { if ready() {"#;
    assert!(negative(&format!("{standalone} {assertion}"), "example"));
    assert!(!negative(
        &format!("{standalone} }} }} fn prod() {{ {assertion}"),
        "example"
    ));
    check_source(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")).unwrap();
}

use std::sync::atomic::Ordering::SeqCst;
fn count(state: &AppState) -> usize {
    state.exports.probe.renders.load(SeqCst)
}
fn rgba(data: &[u8]) -> Vec<Vec<u8>> {
    let (w, h, frames) = crate::clips::gif_checks::decode_gif(data);
    assert_eq!((w, h), (224, 224));
    frames.into_iter().map(|(_, p)| p).collect()
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn variants(pool: PgPool) {
    let mut state = seed(&pool).await;
    let path = format!("/games/{NATIVE}/gif");
    for reverse in [false, true] {
        state.object_store = Arc::new(crate::object_store::InMemoryObjectStore::default());
        let router = app(state.clone());
        let start = count(&state);
        for invalid in [
            "frames=bad-1",
            "frames=2-1",
            "loopDelay=65536",
            "frameDelay=-1",
        ] {
            let (status, h, b) = get(&router, &format!("{path}?{invalid}")).await;
            assert_eq!(status, 400);
            assert_no_store(&h);
            assert!(!b.is_empty());
        }
        assert_eq!(count(&state), start);
        let range = format!("{path}?frames=2-4&loopDelay=12&frameDelay=3");
        let mut paths = [&path, &range];
        if reverse {
            paths.reverse();
        }
        for url in paths {
            assert_eq!(get(&router, url).await.0, 200);
        }
        let whole = get(&router, &format!("{path}?frames=1-2-3&engine_url=unused"))
            .await
            .2;
        let slice = get(
            &router,
            &format!("{path}?frameDelay=3&frames=2-4&loopDelay=12"),
        )
        .await
        .2;
        assert_eq!(count(&state), start + 2);
        assert_eq!(metadata(&slice)["delays_cs"], serde_json::json!([3, 3, 12]));
        let all = rgba(&whole);
        let chosen = rgba(&slice);
        assert_eq!(all.len(), 23);
        assert_eq!(chosen.len(), 3);
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/exporter-native-04e473b4.json"
        ))
        .unwrap();
        let references: Vec<_> = fixture["Frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                let input = serde_json::from_value(v.clone()).unwrap();
                let art = super::og::board(11, 11, Some(&input), true);
                rgba(&crate::clips::encode_gif(&[art], 224, 224, None).unwrap()).remove(0)
            })
            .collect();
        assert_eq!(references.len(), 23);
        for (i, frame) in all.iter().enumerate() {
            crate::clips::gif_checks::matches_turn(frame, &references, i);
        }
        for (i, frame) in chosen.iter().enumerate() {
            crate::clips::gif_checks::matches_turn(frame, &references, i + 2);
            crate::clips::gif_checks::matches_turn(frame, &all, i + 2);
        }
        for (i, frame) in references.iter().enumerate().take(6).skip(1) {
            let still = get(&router, &format!("/games/{NATIVE}/frames/{i}/gif")).await;
            assert_eq!(frame, &rgba(&still.2)[0]);
        }
        assert_ne!(chosen[0], chosen[1]);
        assert_ne!(chosen[1], chosen[2]);
        for (q, delays) in [
            ("frames=2-4&loopDelay=12", [8, 8, 12]),
            ("frames=2-4&frameDelay=3", [3, 3, 200]),
        ] {
            assert_eq!(
                metadata(&get(&router, &format!("{path}?{q}")).await.2)["delays_cs"],
                serde_json::json!(delays)
            );
        }
        assert_eq!(count(&state), start + 9);
    }

    let router = app(state);
    let (status, _, body) = get(
        &router,
        &format!("{path}?frames=2-3&frameDelay=0&loopDelay=65535"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(metadata(&body)["delays_cs"], serde_json::json!([0, 65535]));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn storage_and_status(pool: PgPool) {
    let mut state = seed(&pool).await;
    let store = Arc::new(crate::object_store::InMemoryObjectStore::default());
    state.object_store = store.clone();
    let router = app(state.clone());
    let path = format!("/games/{NATIVE}/gif?frames=0-0");
    for status in ["running", "finished"] {
        sqlx::query("UPDATE games SET status=$1 WHERE game_id=$2")
            .bind(status)
            .bind(uuid::Uuid::parse_str(NATIVE).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        if status == "finished" {
            store.fail_next_get();
            store.fail_next_put();
        }
        for _ in 0..2 {
            let (code, h, data) = get(&router, &path).await;
            assert_eq!(code, 200);
            assert_eq!(metadata(&data)["delays_cs"], serde_json::json!([200]));
            if status == "running" {
                assert_no_store(&h);
                assert_eq!((store.get_count(), store.put_count()), (0, 0));
            }
        }
    }
    assert_eq!(count(&state), 4);
    state.exports = Arc::new(super::ExportPool::new(1, 0));
    let router = app(state.clone());
    let (code, _, gif) = send(&router, request(SITE, &path, "GET")).await;
    assert_eq!(code, 200);
    assert_eq!(metadata(&gif)["frames"], 1);
    assert_eq!(count(&state), 0);
}

async fn wait_for(condition: impl Fn() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn admission(pool: PgPool) {
    let mut state = seed(&pool).await;
    for queue in [0, 1] {
        state.exports = Arc::new(super::ExportPool::new(1, queue));
        let router = app(state.clone());
        let path = |i| format!("/games/{NATIVE}/frames/{i}/gif");
        let warm = get(&router, &path(10)).await.2;
        let (tx, rx) = std::sync::mpsc::channel();
        *state.exports.probe.barrier.lock().unwrap() = Some(rx);
        let spawn = |i| {
            let r = router.clone();
            let p = path(i);
            tokio::spawn(async move { get(&r, &p).await })
        };
        let leader = spawn(queue * 3);
        wait_for(|| state.exports.probe.barrier.try_lock().is_err()).await;
        let follower = spawn(queue * 3);
        wait_for(|| state.exports.occupancy().2 == 2).await;
        leader.abort();
        let queued = if queue == 1 {
            Some(spawn(4))
        } else {
            follower.abort();
            None
        };
        wait_for(|| state.exports.occupancy() == (0, 1 + queue, 2 * queue)).await;
        let (status, h, b) = get(&router, &path(6)).await;
        assert_eq!(status, 429);
        assert_no_store(&h);
        assert!(b.is_empty() && !h.contains_key("content-type"));
        assert_eq!(get(&router, &path(10)).await.2, warm);
        tx.send(()).unwrap();
        if let Some(q) = queued {
            assert_eq!(q.await.unwrap().0, 200);
            assert_eq!(follower.await.unwrap().0, 200);
        }
        wait_for(|| state.exports.occupancy() == (1 + queue, 0, 0)).await;
        assert_eq!(count(&state), 2 + queue);
        assert_eq!(get(&router, &path(6)).await.0, 200);
        state.object_store = Arc::new(crate::object_store::InMemoryObjectStore::default());
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn hidden_and_redirect(pool: PgPool) {
    let mut state = seed(&pool).await;
    let resolved =
        crate::models::game::get_game_row_by_any_id(&pool, uuid::Uuid::parse_str(PLAY).unwrap())
            .await
            .unwrap()
            .unwrap()
            .game
            .game_id;
    let store = Arc::new(crate::object_store::InMemoryObjectStore::default());
    state.object_store = store.clone();
    let router = app(state.clone());
    let path = format!("/games/{PLAY}/gif?frames=1-2");
    let redirect = send(
        &router,
        request(
            "play.battlesnake.com",
            &format!("/g/{PLAY}/gif?frames=1-2"),
            "GET",
        ),
    )
    .await;
    assert_eq!(redirect.0, 307);
    assert_eq!(
        redirect.1["location"],
        format!("{}{path}", state.config.base_url.trim_end_matches('/'))
    );
    // The site only renders on POST (the game page's Download GIF form).
    let (code, h, b) = send(&router, request(SITE, &path, "POST")).await;
    assert_eq!(code, 200);
    assert!(!h.contains_key("location"));
    assert_eq!(metadata(&b)["frames"], 2);
    let lb = crate::models::private_leaderboard::create(
        &pool,
        &crate::models::private_leaderboard::CreatePrivateLeaderboard {
            name: "Hidden replay".into(),
            game_type: crate::models::game::GameType::Standard.as_str().into(),
            board_size: "11x11".into(),
            match_size: 2,
        },
    )
    .await
    .unwrap();
    crate::models::leaderboard::create_leaderboard_game(&pool, lb, resolved)
        .await
        .unwrap();
    let reads = store.get_count();
    for host in [SITE, HOST] {
        let missing = send(&router, request(host, "/games/missing/gif", "GET")).await;
        assert_eq!(missing.0, 404);
        assert_eq!(missing.2, b"resource not found");
        assert!(missing.1.contains_key("etag"));
        for p in [&path, &path.replace(PLAY, &resolved.to_string())] {
            for method in ["GET", "HEAD"] {
                let (code, h, b) = send(&router, request(host, p, method)).await;
                assert_eq!(code, 404);
                assert_no_store(&h);
                if method == "GET" {
                    assert_eq!(b, missing.2);
                } else {
                    assert!(b.is_empty());
                }
            }
        }
    }
    assert_eq!(store.get_count(), reads);
    assert_eq!(count(&state), 1);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn site_get_serves_cache_only_and_post_renders(pool: PgPool) {
    let mut state = seed(&pool).await;
    let store = Arc::new(crate::object_store::InMemoryObjectStore::default());
    state.object_store = store.clone();
    let router = app(state.clone());
    let path = format!("/games/{NATIVE}/gif");

    // Cache miss: GET and HEAD answer 404 without rendering.
    for method in ["GET", "HEAD"] {
        let (code, h, body) = send(&router, request(SITE, &path, method)).await;
        assert_eq!(code, 404, "{method}");
        assert_no_store(&h);
        if method == "GET" {
            let body = String::from_utf8(body).unwrap();
            assert!(body.contains(&format!("/games/{NATIVE}")), "{body}");
            assert!(body.contains("Download GIF"), "{body}");
        }
    }
    assert_eq!(count(&state), 0);
    assert_eq!(store.put_count(), 0);

    // POST renders, persists, and downloads as an attachment.
    let (code, h, posted) = send(&router, request(SITE, &path, "POST")).await;
    assert_eq!(code, 200);
    assert_eq!(h[header::CONTENT_TYPE], "image/gif");
    assert_eq!(
        h[header::CONTENT_DISPOSITION],
        format!("attachment; filename=\"battlesnake-{NATIVE}.gif\"")
    );
    assert_no_store(&h);
    assert_eq!(metadata(&posted)["frames"], 23);
    assert_eq!(count(&state), 1);
    assert_eq!(store.put_count(), 1);

    // Cache hit: GET serves the same bytes, inline and publicly cacheable,
    // with no new render.
    let (code, h, cached) = send(&router, request(SITE, &path, "GET")).await;
    assert_eq!(code, 200);
    assert_eq!(h[header::CONTENT_TYPE], "image/gif");
    assert!(!h.contains_key(header::CONTENT_DISPOSITION));
    assert_eq!(h[header::CACHE_CONTROL], "public, max-age=604800");
    assert_eq!(cached, posted);
    assert_eq!(count(&state), 1);

    // A different variant is a separate cache entry: still a miss on GET.
    let variant = format!("{path}?frames=0-1");
    assert_eq!(send(&router, request(SITE, &variant, "GET")).await.0, 404);
    assert_eq!(count(&state), 1);

    // Unfinished games are never persisted, so GET never renders them.
    sqlx::query("UPDATE games SET status='running' WHERE game_id=$1")
        .bind(uuid::Uuid::parse_str(NATIVE).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let (code, h, _) = send(&router, request(SITE, &variant, "GET")).await;
    assert_eq!(code, 404);
    assert_no_store(&h);
    assert_eq!(count(&state), 1);

    // The legacy exporter host keeps Go parity: GET still renders.
    let (code, _, _) = get(&router, &variant).await;
    assert_eq!(code, 200);
    assert_eq!(count(&state), 2);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn game_page_has_no_crawlable_gif_link(pool: PgPool) {
    let state = seed(&pool).await;
    let router = app(state);
    let (code, _, body) = send(&router, request(SITE, &format!("/games/{NATIVE}"), "GET")).await;
    assert_eq!(code, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains(&format!("action=\"/games/{NATIVE}/gif\" method=\"post\"")),
        "missing Download GIF form"
    );
    assert!(body.contains("Download GIF"));
    assert!(!body.contains(&format!("href=\"/games/{NATIVE}/gif")));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn limits_and_recovery(pool: PgPool) {
    let mut state = seed(&pool).await;
    let router = app(state.clone());
    let id = uuid::Uuid::parse_str(NATIVE).unwrap();
    sqlx::query("UPDATE games SET board_size='25x25' WHERE game_id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    for n in [754, 1004, 1005] {
        let (status, _, b) = get(&router, &format!("/games/{NATIVE}/frames/1/{n}x{n}.gif")).await;
        if n == 1005 {
            assert_eq!(status, 400);
            assert_eq!(b,b"Dimensions 1005x1005 invalid - valid options are: 254x254, 504x504, 754x754, 1004x1004");
        } else {
            assert_eq!(status, 200);
            assert_eq!(metadata(&b)["width"], n);
        }
    }
    for stem in ["bad", "18446744073709551616x1"] {
        let (status, _, b) = get(&router, &format!("/games/missing/{stem}.gif")).await;
        assert_eq!(status, 400);
        assert_eq!(
            b,
            format!("Invalid dimensions: {stem:?} not of the format <WIDTH>x<HEIGHT>.").as_bytes()
        );
    }
    for turn in ["99999999999", "-2147483649"] {
        let (status, _, body) = get(&router, &format!("/games/missing/frames/{turn}/gif")).await;
        assert_eq!(status, 400);
        assert_eq!(
            body,
            format!("strconv.Atoi: parsing {turn:?}: value out of range").as_bytes()
        );
    }
    let path = format!("/games/{NATIVE}/gif?frames=0-2");
    let frame = sqlx::query_scalar::<_, Value>(
        "DELETE FROM turns WHERE game_id=$1 AND turn_number=1 RETURNING frame_data",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let (status, h, _) = get(&router, &path).await;
    assert_eq!(status, 503);
    assert_no_store(&h);
    sqlx::query("INSERT INTO turns (game_id,turn_number,frame_data) VALUES ($1,1,$2)")
        .bind(id)
        .bind(frame)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(metadata(&get(&router, &path).await.2)["frames"], 3);
    assert_eq!(send(&router, request(HOST, &path, "POST")).await.0, 404);
    Arc::make_mut(&mut state.config).exporter_hosts.clear();
    let disabled = app(state);
    assert_eq!(
        get(&disabled, &format!("/games/{NATIVE}/frames/0/ascii"))
            .await
            .0,
        404
    );
}

async fn measure(pool: PgPool, id: &str, expected: usize) {
    let state = seed(&pool).await;
    let router = app(state.clone());
    if std::env::var_os("EXPORT_SEED_ONLY").is_some() {
        assert_eq!(count(&state), 0);
        println!("measurement renders=0");
        return;
    }
    let start = std::time::Instant::now();
    let (status, _, body) = get(&router, &format!("/games/{id}/gif")).await;
    let elapsed = start.elapsed().as_secs_f64();
    assert_eq!(status, 200);
    assert_eq!(count(&state), 1);
    assert_eq!(metadata(&body)["frames"], expected);
    println!(
        "measurement renders=1 frames={expected} bytes={} render_us={} elapsed_s={elapsed}",
        body.len(),
        state.exports.probe.micros.load(SeqCst)
    );
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
#[ignore]
async fn measure_export_native(pool: PgPool) {
    measure(pool, NATIVE, 23).await;
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
#[ignore]
async fn measure_export_play(pool: PgPool) {
    measure(pool, PLAY, 78).await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn release_filter(pool: PgPool) {
    let state = seed(&pool).await;
    let id = uuid::Uuid::parse_str(NATIVE).unwrap();
    let router = app(state);
    let mut images = vec![];

    sqlx::query("UPDATE games SET status='running' WHERE game_id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    for slug in ["default", "survive-box", "viper"] {
        sqlx::query("UPDATE turns SET frame_data=jsonb_set(frame_data::jsonb,'{Snakes,0,HeadType}',to_jsonb($2::text)) WHERE game_id=$1 AND turn_number=1").bind(id).bind(slug).execute(&pool).await.unwrap();
        let (status, _, bytes) = get(&router, &format!("/games/{NATIVE}/frames/1/gif")).await;
        assert_eq!(status, 200);
        images.push(rgba(&bytes));
    }
    assert_eq!(images[0], images[1]);
    assert_ne!(images[0], images[2]);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn cold_play_reads_archive_once(pool: PgPool) {
    use crate::object_store::{InMemoryObjectStore, ObjectStore};
    let mut state = seed(&pool).await;
    let path =
        sqlx::query_scalar::<_, String>("SELECT gcs_path FROM games WHERE engine_game_id=$1")
            .bind(PLAY)
            .fetch_one(&pool)
            .await
            .unwrap();
    let archive = Arc::new(InMemoryObjectStore::default());
    archive
        .put(&path, state.object_store.get(&path).await.unwrap().unwrap())
        .await
        .unwrap();
    state.archive = crate::archive::ArchiveReader::new(archive.clone(), 0);
    let router = app(state);
    let (status, _, bytes) = get(&router, &format!("/games/{PLAY}/gif")).await;
    assert_eq!(status, 200);
    assert_eq!(metadata(&bytes)["frames"], 78);
    assert_eq!(archive.get_count(), 1);
}

use super::legacy_usage::capture::UsageCapture;

/// The response event an exporter GIF request without a User-Agent records.
fn gif_response(status: &str) -> (String, String, String, Option<String>) {
    (
        "exporter".into(),
        "gif".into(),
        status.into(),
        Some("yes".into()),
    )
}
/// Send one request with its own capture. The router is owned so the future
/// can also be spawned.
async fn observe(router: Router, req: Request<Body>) -> (Reply, UsageCapture) {
    let usage = UsageCapture::default();
    let reply = usage.attach(send(&router, req)).await;
    (reply, usage)
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn usage_records_all_five_gif_results(pool: PgPool) {
    let _ = crate::test_capture::Capture::shared();
    let mut state = seed(&pool).await;
    state.exports = Arc::new(super::ExportPool::new(1, 0));
    let router = app(state.clone());
    let gif = |turn: i32| {
        let path = format!("/games/{NATIVE}/frames/{turn}/gif");
        observe(router.clone(), request(HOST, &path, "GET"))
    };
    let (release, barrier) = std::sync::mpsc::channel();
    *state.exports.probe.barrier.lock().unwrap() = Some(barrier);

    let leader = tokio::spawn(gif(1));
    wait_for(|| state.exports.probe.barrier.try_lock().is_err()).await;
    let follower = tokio::spawn(gif(1));
    wait_for(|| state.exports.occupancy().2 == 2).await;

    let (reply, usage) = gif(2).await;
    assert_eq!(reply.0, 429);
    assert_eq!(usage.response(), gif_response("429"));
    assert_eq!(usage.results(), ["busy"]);

    release.send(()).unwrap();
    let (rendered, usage) = leader.await.unwrap();
    assert_eq!(rendered.0, 200);
    assert_eq!(usage.response(), gif_response("200"));
    assert_eq!(usage.results(), ["rendered"]);
    let (shared, usage) = follower.await.unwrap();
    assert_eq!(shared.0, 200);
    assert_eq!(usage.response(), gif_response("200"));
    assert_eq!(usage.results(), ["shared"]);
    assert_eq!(shared.2, rendered.2);
    assert_eq!(count(&state), 1);

    let (cached, usage) = gif(1).await;
    assert_eq!(cached.0, 200);
    assert_eq!(usage.response(), gif_response("200"));
    assert_eq!(usage.results(), ["cached"]);
    assert_eq!(cached.2, rendered.2);
    assert_eq!(count(&state), 1);

    let path = format!("/games/{NATIVE}/frames/1/gif");
    let (head, usage) = observe(router.clone(), request(HOST, &path, "HEAD")).await;
    assert_eq!(head.0, 200);
    assert_eq!(usage.response(), gif_response("200"));
    assert_eq!(usage.results(), ["cached"]);

    wait_for(|| state.exports.occupancy() == (1, 0, 0)).await;
    let (missing, usage) = gif(i32::MAX).await;
    assert_eq!(missing.0, 404);
    assert_eq!(usage.response(), gif_response("404"));
    assert_eq!(usage.results(), ["failed"]);
    assert_eq!(count(&state), 1);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn usage_counts_a_dropped_waiter_once(pool: PgPool) {
    let _ = crate::test_capture::Capture::shared();
    let mut state = seed(&pool).await;
    state.exports = Arc::new(super::ExportPool::new(1, 0));
    let router = app(state.clone());
    let path = format!("/games/{NATIVE}/frames/1/gif");
    let (release, barrier) = std::sync::mpsc::channel();
    *state.exports.probe.barrier.lock().unwrap() = Some(barrier);

    // Cancel inside the scope. Aborting the task would drop the request while
    // the scoped subscriber is not current.
    let usage = UsageCapture::default();
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let waiting = {
        let router = router.clone();
        let req = request(HOST, &path, "GET");
        async move {
            tokio::select! {
                _ = send(&router, req) => panic!("the render is still held"),
                result = cancelled => result.unwrap(),
            }
        }
    };
    let waiter = tokio::spawn(usage.attach(waiting));
    wait_for(|| state.exports.probe.barrier.try_lock().is_err()).await;
    assert!(usage.results().is_empty());
    cancel.send(()).unwrap();
    waiter.await.unwrap();
    assert_eq!(usage.results(), ["failed"]);

    // The detached render still finishes and saves, without a second result.
    release.send(()).unwrap();
    wait_for(|| state.exports.occupancy() == (1, 0, 0)).await;
    assert_eq!(count(&state), 1);
    assert_eq!(usage.results(), ["failed"]);
    assert_eq!(usage.response_count(), 0);
    let (_, usage) = observe(router, request(HOST, &path, "GET")).await;
    assert_eq!(usage.results(), ["cached"]);

    // The producer runs outside any scoped capture, so check the source too.
    let message = arena::observability_declarations::LEGACY_GIF_RESULT;
    assert!(!include_str!("exporter_host/pool.rs").contains(message));
    let handler = include_str!("exporter_host/game.rs");
    assert_eq!(handler.matches(message).count(), 1);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn usage_ignores_the_site_even_on_a_shared_render(pool: PgPool) {
    let _ = crate::test_capture::Capture::shared();
    let mut state = seed(&pool).await;
    state.exports = Arc::new(super::ExportPool::new(1, 0));
    let router = app(state.clone());
    let path = format!("/games/{NATIVE}/gif?frames=0-1");
    let (release, barrier) = std::sync::mpsc::channel();
    *state.exports.probe.barrier.lock().unwrap() = Some(barrier);

    let site = tokio::spawn(observe(router.clone(), request(SITE, &path, "POST")));
    wait_for(|| state.exports.probe.barrier.try_lock().is_err()).await;
    let legacy = tokio::spawn(observe(router.clone(), request(HOST, &path, "GET")));
    wait_for(|| state.exports.occupancy().2 == 2).await;
    release.send(()).unwrap();

    let (reply, usage) = site.await.unwrap();
    assert_eq!(reply.0, 200);
    assert_eq!((usage.response_count(), usage.results().len()), (0, 0));
    let (reply, usage) = legacy.await.unwrap();
    assert_eq!(reply.0, 200);
    assert_eq!(usage.response(), gif_response("200"));
    assert_eq!(usage.results(), ["shared"]);
    assert_eq!(count(&state), 1);

    let (reply, usage) = observe(router, request(SITE, &path, "GET")).await;
    assert_eq!(reply.0, 200);
    assert_eq!((usage.response_count(), usage.results().len()), (0, 0));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn usage_has_no_result_before_the_pool_or_for_other_kinds(pool: PgPool) {
    let _ = crate::test_capture::Capture::shared();
    let state = seed(&pool).await;
    let router = app(state.clone());
    for (path, status) in [
        (format!("/games/{NATIVE}/1005x1005.gif"), "400"),
        (format!("/games/{NATIVE}/gif?frames=2-1"), "400"),
        (format!("/games/{}/gif", uuid::Uuid::nil()), "404"),
    ] {
        let (reply, usage) = observe(router.clone(), request(HOST, &path, "GET")).await;
        assert_eq!(reply.0.as_str(), status, "{path}");
        assert_eq!(usage.response(), gif_response(status), "{path}");
        assert!(usage.results().is_empty(), "{path}");
    }
    for (path, kind) in [
        (format!("/games/{NATIVE}/frames/1/ascii"), "ascii"),
        ("/avatars/384x128.png".to_owned(), "avatar"),
        (
            "/customizations/tail/default.svg".to_owned(),
            "customization",
        ),
    ] {
        let (reply, usage) = observe(router.clone(), request(HOST, &path, "GET")).await;
        assert_eq!(reply.0, 200, "{path}");
        assert_eq!(
            usage.response(),
            ("exporter".into(), kind.into(), "200".into(), None),
            "{path}"
        );
        assert!(usage.results().is_empty(), "{path}");
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn usage_counts_limiter_rejections_without_a_result(pool: PgPool) {
    let _ = crate::test_capture::Capture::shared();
    let mut state = seed(&pool).await;
    Arc::make_mut(&mut state.config).rate_limits_enabled = true;
    let router = app(state.clone());
    let from = |ip: &str, path: &str| {
        let mut req = request(HOST, path, "GET");
        req.headers_mut()
            .insert("x-forwarded-for", ip.parse().unwrap());
        req
    };
    let (limited, fresh) = ("192.0.2.10", "192.0.2.11");
    for _ in 0..crate::rate_limit::POLICY.general_per_minute {
        assert_eq!(send(&router, from(limited, "/version")).await.0, 200);
    }
    assert_eq!(send(&router, from(limited, "/version")).await.0, 429);

    let path = format!("/games/{NATIVE}/frames/1/gif");
    let (reply, usage) = observe(router.clone(), from(limited, &path)).await;
    assert_eq!(reply.0, 429);
    assert_eq!(usage.response(), gif_response("429"));
    assert!(usage.results().is_empty());
    assert_eq!(count(&state), 0);

    let (reply, usage) = observe(router, from(fresh, &path)).await;
    assert_eq!(reply.0, 200);
    assert_eq!(usage.response(), gif_response("200"));
    assert_eq!(usage.results(), ["rendered"]);
    assert_eq!(count(&state), 1);
}
