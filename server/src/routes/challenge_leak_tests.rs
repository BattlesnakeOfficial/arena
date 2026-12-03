//! DEV-2117 no-leak rule: unreleased challenges must never appear on the
//! arena site — no name, rule, slug, or art in any HTML, API/JSON
//! response, OG image, sitemap, notification, email, bell drawer,
//! customization picker, profile, share page, or reachable asset URL.
//!
//! The production registry is empty, so no challenge content can reach
//! any surface; these tests pin that no *new* surface (route, link,
//! section) appeared either.

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::customizations::achievements::Achievement;
use crate::models::api_token::{Permission, SnakeAccess, create_api_token};
use crate::models::session::SESSION_COOKIE_NAME;
use crate::routes::test_support::{create_user_session, signed_session_cookie};
use crate::state::AppState;

/// The strings no player-visible surface may contain while the registry
/// is unreleased: the challenge route, every fixture name and slug the
/// tests define, and the new table/event identifiers.
const FORBIDDEN: [&str; 11] = [
    "href=\"/challenges\"",
    "Survive the Box",
    "Maximum Snake",
    "Occupy 4 Corners",
    "Perfect Frame",
    "Avoid Walls",
    "survive_box",
    "max_snake",
    "corners_frame",
    "challenge_clears",
    "challenge_attempt",
];

fn assert_no_challenge_content(body: &str, path: &str) {
    for needle in FORBIDDEN {
        assert!(!body.contains(needle), "{path} leaks {needle:?}");
    }
}

async fn request(state: &AppState, session: Option<Uuid>, method: &str, path: &str) -> Response {
    request_with_body(state, session, method, path, "", Body::empty()).await
}

async fn request_with_body(
    state: &AppState,
    session: Option<Uuid>,
    method: &str,
    path: &str,
    content_type: &str,
    body: Body,
) -> Response {
    let mut builder = Request::builder().method(method).uri(path);
    if !content_type.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    if let Some(session) = session {
        builder = builder.header(
            header::COOKIE,
            format!(
                "{}={}",
                SESSION_COOKIE_NAME,
                signed_session_cookie(state, session)
            ),
        );
    }
    crate::routes::routes(state.clone())
        .expect("asset router")
        .into_router()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap()
}

async fn body_string(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

async fn get_ok(state: &AppState, session: Option<Uuid>, path: &str) -> String {
    let response = request(state, session, "GET", path).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    body_string(response).await
}

#[sqlx::test(migrations = "../migrations")]
async fn no_challenge_routes_exist(db: PgPool) {
    let state = AppState::test_from_pool(db);
    // valid only while PRODUCTION has nothing live; DEV-2742 must convert
    for path in ["/challenges", "/challenges/anything"] {
        let response = request(&state, None, "GET", path).await;
        // Assert on the status and the response body, not Content-Type:
        // prod fronting can label an empty 404 text/html without any
        // HTML leaking.
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        let body = body_string(response).await;
        assert_no_challenge_content(&body, path);
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn player_surfaces_carry_no_challenge_content(db: PgPool) {
    let state = AppState::test_from_pool(db);
    // valid only while PRODUCTION has nothing live; DEV-2742 must convert
    let session = create_user_session(&state.db, 9970001, false).await;

    let anonymous_paths = [
        "/",
        "/customizations",
        "/customizations/achievements",
        "/customizations/studio",
        "/leaderboards",
        "/players",
        "/rankings",
        "/snakes",
        "/tournaments",
        "/conduct",
        "/privacy",
        "/terms",
        "/robots.txt",
    ];
    for path in anonymous_paths {
        let body = get_ok(&state, None, path).await;
        assert_no_challenge_content(&body, path);
    }

    // /api/stats is admin-API-gated: an anonymous request gets 401 —
    // assert no challenge content leaks in that body either.
    let response = request(&state, None, "GET", "/api/stats").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "/api/stats");
    let body = String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert_no_challenge_content(&body, "/api/stats");

    let signed_paths = [
        "/me",
        "/battlesnakes",
        "/notifications",
        "/notifications/drawer",
    ];
    for path in signed_paths {
        let body = get_ok(&state, Some(session), path).await;
        assert_no_challenge_content(&body, path);
    }

    // The achievements page still renders every Getting Started
    // achievement name and only those: no Challenges tab or heading.
    // (The nav-link absence here relies on PRODUCTION being empty too.)
    // valid only while PRODUCTION has nothing live; DEV-2742 must convert
    let html = get_ok(&state, None, "/customizations/achievements").await;
    for achievement in Achievement::GETTING_STARTED {
        assert!(
            html.contains(achievement.def().name),
            "missing achievement {}",
            achievement.def().name
        );
    }
    assert!(!html.contains("Challenges"), "no Challenges tab/heading");

    // OG cards: a non-Achievement slug never resolves — a challenge slug
    // can never render a card.
    let response = request(
        &state,
        None,
        "GET",
        "/og/achievements/anything-at-all/x.png",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// DEV-2118: the start endpoints behave exactly like any unknown route
/// while nothing is released — status AND body. These assertions stay
/// valid forever (a missing slug is a missing slug even after DEV-2742).
#[sqlx::test(migrations = "../migrations")]
async fn challenge_start_routes_404_like_missing(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let session = create_user_session(&state.db, 9970002, false).await;
    let snake = Uuid::new_v4();

    // POST with a valid form body: the handler runs (and records a
    // rate-limit attempt first) but still answers the branded 404. The
    // content type matters — the Form extractor rejects before the
    // handler without it (415 for every slug alike).
    let response = request_with_body(
        &state,
        Some(session),
        "POST",
        "/challenges/missing-slug/start",
        "application/x-www-form-urlencoded",
        Body::from(format!("snake={snake}")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_string(response).await;
    assert!(body.contains("404 — Page not found"), "body: {body}");
    assert_no_challenge_content(&body, "/challenges/missing-slug/start");

    // GET on the start route is the branded 404 too (the
    // get(not_found_page) registration) — no bare 405 before launch, and
    // method probing learns nothing.
    let response = request(&state, None, "GET", "/challenges/missing-slug/start").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_string(response).await;
    assert!(body.contains("404 — Page not found"), "body: {body}");
    assert_no_challenge_content(&body, "GET /challenges/missing-slug/start");
}

/// DEV-2118: the API start returns the plain 404 body for a missing slug
/// — the same body an unreleased slug gets. Stays valid forever.
#[sqlx::test(migrations = "../migrations")]
async fn api_challenge_start_404s_before_release(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let session = create_user_session(&state.db, 9970003, false).await;
    let user_id = crate::routes::test_support::session_user_id(&state.db, session).await;

    let token = create_api_token(
        &state.db,
        user_id,
        "leak",
        &[Permission::GamesCreate],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();

    let app = crate::routes::test_support::api_app(&state);
    let (status, body) = crate::routes::test_support::send_api(
        &app,
        "POST",
        "/api/challenges/missing-slug/start",
        Some(&token.secret),
        Some(serde_json::json!({ "snake": Uuid::new_v4().to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, "Challenge not found");
}
