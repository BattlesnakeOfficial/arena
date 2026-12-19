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
use tower::ServiceExt as _;

use super::test_support::{api_app, create_user, send_with_host};
use crate::models::api_token::{Permission, SnakeAccess};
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
        assert!(
            response.headers().contains_key("content-length"),
            "identity PNG keeps Content-Length"
        );
    }

    let plain_len = plain
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let plain_bytes = body_bytes(plain).await;
    let gzip_bytes = body_bytes(gzipped).await;
    assert!(
        plain_bytes.starts_with(&[0x89, b'P', b'N', b'G']),
        "default card starts with the PNG signature"
    );
    assert_eq!(plain_bytes, gzip_bytes, "identical PNG bytes either way");
    assert_eq!(
        plain_len,
        Some(plain_bytes.len().to_string()),
        "Content-Length matches the PNG body"
    );
}

/// POST `/api/tokens` with a bearer and an explicit `Accept-Encoding`,
/// through the full app router — modeled on test_support's
/// `send_api_request` but returning the whole response so headers stay
/// inspectable.
async fn post_token(
    app: &axum::Router,
    bearer: &str,
    accept_encoding: &str,
) -> axum::response::Response {
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/tokens")
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {bearer}"),
        )
        .header(axum::http::header::ORIGIN, "https://example.com")
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::ACCEPT_ENCODING, accept_encoding)
        .body(axum::body::Body::from(
            r#"{"name": "compression-probe", "permissions": [], "snake_access": "all"}"#,
        ))
        .expect("building token create request");
    app.clone().oneshot(request).await.expect("token response")
}

#[sqlx::test(migrations = "../migrations")]
async fn created_token_secret_stays_identity(pool: PgPool) {
    let state = AppState::test_from_pool(pool.clone());
    let app = api_app(&state);

    let user = create_user(&pool, 2_384_010, true).await;
    let probe = crate::models::api_token::create_api_token(
        &pool,
        user,
        "probe",
        &[Permission::TokensManage],
        SnakeAccess::All,
        &[],
    )
    .await
    .expect("minting probe token")
    .secret;

    for encoding in ["gzip", "br"] {
        let response = post_token(&app, &probe, encoding).await;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "encoding {encoding}"
        );
        let content_type = content_type(&response);
        assert!(
            content_type.starts_with("application/json"),
            "token content type: {content_type}"
        );
        assert_eq!(
            cache_control(&response).as_deref(),
            Some("no-store"),
            "created-token response must stay no-store"
        );
        assert_eq!(
            content_encoding(&response),
            None,
            "created-token response must never be compressed ({encoding})"
        );
        let bytes = body_bytes(response).await;
        assert!(
            bytes.len() > 32,
            "token JSON is above the 32-byte compression floor ({} bytes)",
            bytes.len()
        );
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).expect("token body is plain JSON");
        let secret = json["secret"].as_str().expect("secret field is a string");
        assert!(!secret.is_empty(), "created token carries a real secret");
    }
}

fn compressible(headers: &axum::http::HeaderMap) -> bool {
    super::compressible_content_type(
        StatusCode::OK,
        axum::http::Version::HTTP_11,
        headers,
        &axum::http::Extensions::new(),
    )
}

fn cache_control_ok(headers: &axum::http::HeaderMap) -> bool {
    super::cache_control_allows_compression(
        StatusCode::OK,
        axum::http::Version::HTTP_11,
        headers,
        &axum::http::Extensions::new(),
    )
}

fn header_map(name: axum::http::HeaderName, values: &[&str]) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    for value in values {
        headers.append(
            name.clone(),
            axum::http::HeaderValue::from_str(value).expect("valid header value"),
        );
    }
    headers
}

#[test]
fn compressible_content_type_accepts_document_types() {
    for content_type in [
        "text/html; charset=utf-8",
        "application/json",
        "image/svg+xml",
    ] {
        let headers = header_map(axum::http::header::CONTENT_TYPE, &[content_type]);
        assert!(
            compressible(&headers),
            "{content_type} must be compressible"
        );
    }
}

#[test]
fn compressible_content_type_rejects_missing_and_binary_types() {
    // Missing content type: never compressible.
    let headers = axum::http::HeaderMap::new();
    assert!(
        !compressible(&headers),
        "missing content type stays identity"
    );

    for content_type in [
        "text/event-stream; charset=utf-8",
        "application/zip",
        "application/gzip",
        "application/zstd",
        "application/octet-stream",
        "image/png",
    ] {
        let headers = header_map(axum::http::header::CONTENT_TYPE, &[content_type]);
        assert!(!compressible(&headers), "{content_type} must stay identity");
    }
}

#[test]
fn cache_control_allows_compression_without_no_store() {
    // No Cache-Control header at all.
    let headers = axum::http::HeaderMap::new();
    assert!(
        cache_control_ok(&headers),
        "absent Cache-Control allows compression"
    );

    for value in ["private", "no-cache", "max-age=0"] {
        let headers = header_map(axum::http::header::CACHE_CONTROL, &[value]);
        assert!(cache_control_ok(&headers), "{value} allows compression");
    }
}

#[test]
fn cache_control_blocks_compression_on_no_store() {
    for value in [
        "no-store",
        "NO-STORE",
        "No-Store",
        "private, no-store",
        "no-store, max-age=0",
        " , no-store ",
    ] {
        let headers = header_map(axum::http::header::CACHE_CONTROL, &[value]);
        assert!(
            !cache_control_ok(&headers),
            "{value} must block compression"
        );
    }

    // `no-store` in the second of several Cache-Control header values.
    let headers = header_map(axum::http::header::CACHE_CONTROL, &["public", "no-store"]);
    assert!(
        !cache_control_ok(&headers),
        "multi-value no-store must block compression"
    );
}

fn big_html() -> String {
    format!("<html><body>{}</body></html>", "arena".repeat(16 * 1024))
}

async fn plain_page() -> impl axum::response::IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        big_html(),
    )
}

async fn sensitive_page() -> impl axum::response::IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        ],
        big_html(),
    )
}

/// The synthetic no-store regression: the exact production
/// `site_compression_predicate()` construction on a private router, so the
/// guard cannot drift from what the site applies.
#[tokio::test]
async fn no_store_responses_are_never_compressed() {
    let app = axum::Router::new()
        .route("/plain", axum::routing::get(plain_page))
        .route("/sensitive", axum::routing::get(sensitive_page))
        .layer(
            tower_http::compression::CompressionLayer::new()
                .compress_when(super::site_compression_predicate()),
        );

    // /plain compresses: the layer round-trips the body at well under half.
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/plain")
                .header("accept-encoding", "gzip")
                .body(axum::body::Body::empty())
                .expect("plain request"),
        )
        .await
        .expect("plain response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_encoding(&response).as_deref(), Some("gzip"));
    let bytes = body_bytes(response).await;
    let decoded = gzip_decode(&bytes);
    assert_eq!(decoded, big_html(), "gzip round-trips the full body");
    assert!(
        bytes.len() * 2 < decoded.len(),
        "encoded {} bytes must be well under half of {} decoded bytes",
        bytes.len(),
        decoded.len()
    );

    // /sensitive stays byte-identical for every negotiation shape.
    for encoding in ["gzip", "br", "gzip, br"] {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/sensitive")
                    .header("accept-encoding", encoding)
                    .body(axum::body::Body::empty())
                    .expect("sensitive request"),
            )
            .await
            .expect("sensitive response");
        assert_eq!(response.status(), StatusCode::OK, "encoding {encoding}");
        assert_eq!(
            cache_control(&response).as_deref(),
            Some("no-store"),
            "sensitive response keeps its no-store"
        );
        assert_eq!(
            content_encoding(&response),
            None,
            "no-store response must never be compressed ({encoding})"
        );
        let bytes = body_bytes(response).await;
        assert_eq!(
            bytes.as_ref(),
            big_html().as_bytes(),
            "no-store body stays byte-identical"
        );
    }
}
