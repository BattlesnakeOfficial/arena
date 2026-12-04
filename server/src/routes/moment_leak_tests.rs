//! DEV-2122 no-leak rule: unreleased moments must never appear on the
//! arena site — no name, rule, slug, or art in any HTML, API/JSON
//! response, OG image, sitemap, notification, email, bell drawer,
//! customization picker, profile, share page, or reachable asset URL.
//!
//! The prod registry now holds the real Season 1 moment defs (DEV-2742):
//! every wall-clock-dependent absence check moved to the pure
//! body/predicate level with injected `now`s (see `routes::customizations`
//! tests); these route sweeps keep only assertions valid at every wall
//! clock. Moment names render legitimately on the achievements page's
//! Moments section and the catalog after each release, so those pages
//! are out of the sweep.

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
/// is unreleased: every fixture name and slug the tests define, the new
/// table/event identifiers, and the admin-route markers (admin pages
/// legitimately reference them and are gated separately below).
const FORBIDDEN: [&str; 11] = [
    "Giant Slayer",
    "Double Kill",
    "Clean Sweep",
    "giant_slayer",
    "double_kill",
    "clean_sweep",
    "moment_attempts",
    "moment_clears",
    "moment_attempt",
    "href=\"/admin/moments\"",
    "Moment attempts",
];

fn assert_no_moment_content(body: &str, path: &str) {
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
async fn player_surfaces_carry_no_moment_content(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let session = create_user_session(&state.db, 9980001, false).await;

    // `/customizations` and `/customizations/achievements` are out
    // (DEV-2819's markers): post-release the catalog prints the 2027
    // Collection item display names and the achievements page's Moments
    // section prints the moment names and rules. Both surfaces'
    // pre-release absence is pinned at the pure level in
    // `routes::customizations` tests.
    let anonymous_paths = [
        "/",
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
        assert_no_moment_content(&body, path);
    }

    // /api/stats is admin-API-gated: an anonymous request gets 401 —
    // assert no moment content leaks in that body either.
    let response = request(&state, None, "GET", "/api/stats").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "/api/stats");
    let body = body_string(response).await;
    assert_no_moment_content(&body, "/api/stats");

    let signed_paths = [
        "/me",
        "/battlesnakes",
        "/notifications",
        "/notifications/drawer",
    ];
    for path in signed_paths {
        let body = get_ok(&state, Some(session), path).await;
        assert_no_moment_content(&body, path);
    }

    // The achievements page still renders every Getting Started
    // achievement name and only those at any wall clock; moment names
    // render there legitimately post-release, so the Moments-section
    // absence moved to the pure `achievements_body` level (injected
    // pre-release `now`) in `routes::customizations` tests.
    let html = get_ok(&state, None, "/customizations/achievements").await;
    for achievement in Achievement::GETTING_STARTED {
        assert!(
            html.contains(achievement.def().name),
            "missing achievement {}",
            achievement.def().name
        );
    }

    // OG cards: a non-Achievement slug never resolves — a moment slug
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

/// Admin routes legitimately reference moment content and are exempt
/// from the HTML sweep above; instead pin the gate itself: anonymous
/// (401) and signed-in non-admin (403) requests never reach the page.
#[sqlx::test(migrations = "../migrations")]
async fn admin_moment_routes_are_admin_gated(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let session = create_user_session(&state.db, 9980002, false).await;

    let response = request(&state, None, "GET", "/admin/moments").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "anonymous");
    let response = request(&state, Some(session), "GET", "/admin/moments").await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "non-admin");

    // The retry POST is gated the same way (the extractor runs before
    // the handler), so an unknown id never reaches the DB.
    let response = request(
        &state,
        Some(session),
        "POST",
        &format!("/admin/moments/attempts/{}/retry", Uuid::new_v4()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}
