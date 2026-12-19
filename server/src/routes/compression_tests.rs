//! Response compression over the real site router (DEV-2384).
//!
//! These tests pin what every site visitor negotiates: HTML pages compress
//! with gzip and brotli and stay identity without them, `/health` JSON stays
//! identity behind its `Cache-Control: no-store`, and the OG card PNG never
//! gains an encoding.

use std::io::Read as _;

use axum::http::{StatusCode, header};
use flate2::read::GzDecoder;
use sqlx::PgPool;

use super::test_support::{api_app, send_with_host};
use crate::state::AppState;

/// Reading limit for response bodies: site pages are tens of KiB and OG
/// cards hundreds of KiB, so 8 MiB is far above anything these routes serve.
const BODY_LIMIT: usize = 8 * 1024 * 1024;

/// The site host: not an engine/exporter/play/media host, so the cja host
/// dispatch routes these requests to the site router under test.
const SITE_HOST: &str = "arena.battlesnake.com";

fn content_type(response: &axum::response::Response) -> String {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn content_encoding(response: &axum::response::Response) -> Option<String> {
    response
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn cache_control(response: &axum::response::Response) -> Option<String> {
    response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Some `Vary` value carries an `accept-encoding` token (values are
/// comma-separated, tokens compared case-insensitively).
fn vary_lists_accept_encoding(response: &axum::response::Response) -> bool {
    response
        .headers()
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("accept-encoding"))
        })
}

async fn body_bytes(response: axum::response::Response) -> axum::body::Bytes {
    axum::body::to_bytes(response.into_body(), BODY_LIMIT)
        .await
        .expect("reading response body")
}

fn gzip_decode(bytes: &[u8]) -> String {
    let mut decoded = String::new();
    GzDecoder::new(bytes)
        .read_to_string(&mut decoded)
        .expect("decoding gzip response body");
    decoded
}

#[sqlx::test(migrations = "../migrations")]
async fn home_page_gzip_round_trip(pool: PgPool) {
    let state = AppState::test_from_pool(pool);
    let app = api_app(&state);

    // gzip: encoded, decodable, smaller on the wire, Vary carries the token.
    let response =
        send_with_host(&app, "GET", "/", SITE_HOST, &[("accept-encoding", "gzip")]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = content_type(&response);
    assert!(
        content_type.starts_with("text/html"),
        "home page content type: {content_type}"
    );
    assert_eq!(content_encoding(&response).as_deref(), Some("gzip"));
    assert!(
        vary_lists_accept_encoding(&response),
        "compressed home page must list accept-encoding in Vary"
    );
    let bytes = body_bytes(response).await;
    assert!(!bytes.is_empty());
    let decoded = gzip_decode(&bytes);
    assert!(decoded.contains("<html"), "decoded home page is HTML");
    assert!(
        bytes.len() < decoded.len(),
        "gzip must shrink the home page ({} encoded vs {} decoded bytes)",
        bytes.len(),
        decoded.len()
    );

    // No Accept-Encoding header: identity, still Vary-tagged for caches.
    let response = send_with_host(&app, "GET", "/", SITE_HOST, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_encoding(&response), None);
    assert!(
        vary_lists_accept_encoding(&response),
        "identity home page must still list accept-encoding in Vary"
    );
    let bytes = body_bytes(response).await;
    let decoded = String::from_utf8(bytes.to_vec()).expect("identity home page is UTF-8");
    assert!(
        decoded.contains("<html"),
        "identity home page is readable HTML"
    );

    // gzip explicitly unacceptable (q=0): identity as well.
    let response = send_with_host(
        &app,
        "GET",
        "/",
        SITE_HOST,
        &[("accept-encoding", "gzip;q=0")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_encoding(&response), None);
    let bytes = body_bytes(response).await;
    let decoded = String::from_utf8(bytes.to_vec()).expect("q=0 home page is UTF-8");
    assert!(decoded.contains("<html"), "q=0 home page is readable HTML");
}

#[sqlx::test(migrations = "../migrations")]
async fn home_page_negotiates_brotli(pool: PgPool) {
    let state = AppState::test_from_pool(pool);
    let app = api_app(&state);

    let response = send_with_host(&app, "GET", "/", SITE_HOST, &[("accept-encoding", "br")]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = content_type(&response);
    assert!(
        content_type.starts_with("text/html"),
        "home page content type: {content_type}"
    );
    assert_eq!(content_encoding(&response).as_deref(), Some("br"));
    let bytes = body_bytes(response).await;
    assert!(!bytes.is_empty(), "brotli body must not be empty");
}

#[sqlx::test(migrations = "../migrations")]
async fn leaderboards_page_compresses_with_gzip(pool: PgPool) {
    let state = AppState::test_from_pool(pool);
    let app = api_app(&state);

    let response = send_with_host(
        &app,
        "GET",
        "/leaderboards",
        SITE_HOST,
        &[("accept-encoding", "gzip")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = content_type(&response);
    assert!(
        content_type.starts_with("text/html"),
        "leaderboards content type: {content_type}"
    );
    assert_eq!(content_encoding(&response).as_deref(), Some("gzip"));
}

#[sqlx::test(migrations = "../migrations")]
async fn health_json_stays_identity(pool: PgPool) {
    let state = AppState::test_from_pool(pool);
    let app = api_app(&state);

    for encoding in ["gzip", "br"] {
        let response = send_with_host(
            &app,
            "GET",
            "/health",
            SITE_HOST,
            &[("accept-encoding", encoding)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "encoding {encoding}");
        let content_type = content_type(&response);
        assert!(
            content_type.starts_with("application/json"),
            "health content type: {content_type}"
        );
        assert_eq!(
            cache_control(&response).as_deref(),
            Some("no-store"),
            "health must stay no-store"
        );
        assert_eq!(
            content_encoding(&response),
            None,
            "health must never be compressed ({encoding})"
        );
        let bytes = body_bytes(response).await;
        assert!(
            bytes.len() > 32,
            "health JSON is above the 32-byte compression floor ({} bytes)",
            bytes.len()
        );
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).expect("health body is plain JSON");
        assert!(json["git_sha"].is_string(), "health JSON names git_sha");
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn og_default_card_png_stays_identity(pool: PgPool) {
    let state = AppState::test_from_pool(pool);
    let app = api_app(&state);

    let plain = send_with_host(&app, "GET", super::og::DEFAULT_CARD_PATH, SITE_HOST, &[]).await;
    let gzipped = send_with_host(
        &app,
        "GET",
        super::og::DEFAULT_CARD_PATH,
        SITE_HOST,
        &[("accept-encoding", "gzip")],
    )
    .await;

    for response in [&plain, &gzipped] {
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = content_type(response);
        assert!(
            content_type.starts_with("image/png"),
            "card content type: {content_type}"
        );
        assert_eq!(
            content_encoding(response),
            None,
            "PNG responses must never be compressed"
        );
    }

    let plain_bytes = body_bytes(plain).await;
    let gzip_bytes = body_bytes(gzipped).await;
    assert!(
        plain_bytes.starts_with(&[0x89, b'P', b'N', b'G']),
        "default card starts with the PNG signature"
    );
    assert_eq!(plain_bytes, gzip_bytes, "identical PNG bytes either way");
}
