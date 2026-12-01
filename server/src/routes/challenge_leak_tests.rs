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
    let mut builder = Request::builder().method(method).uri(path);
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
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn get_ok(state: &AppState, session: Option<Uuid>, path: &str) -> String {
    let response = request(state, session, "GET", path).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[sqlx::test(migrations = "../migrations")]
async fn no_challenge_routes_exist(db: PgPool) {
    let state = AppState::test_from_pool(db);
    for path in ["/challenges", "/challenges/anything"] {
        let response = request(&state, None, "GET", path).await;
        // Assert on the status and the response body, not Content-Type:
        // prod fronting can label an empty 404 text/html without any
        // HTML leaking.
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        let body = String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_no_challenge_content(&body, path);
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn player_surfaces_carry_no_challenge_content(db: PgPool) {
    let state = AppState::test_from_pool(db);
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
