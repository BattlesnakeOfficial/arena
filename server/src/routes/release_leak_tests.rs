//! DEV-2119: the no-leak regression suite. All five achievement defs are
//! permanently live (DEV-2742 adds no `Achievement` variants), so the
//! "More achievements" grid stays empty — but the prod registry now
//! carries Season 1 challenge/moment/set defs (DEV-2742), so surfaces
//! that legitimately change at release (the achievements page's teaser
//! and Moments sections, the catalog) are out of these sweeps. What
//! stays: no scheduled-item markers on surfaces that never render them,
//! and the release gates on public routes 404 unknown inputs exactly as
//! before.
//!
//! The leak-proofing itself is pinned at the predicate level
//! (`customizations::release` tests), the earning-gate level
//! (`customizations::achievements` / `challenges` fixture tests), and the
//! render level (`routes::customizations` body tests, which also carry
//! the real-registry pre/post-release matrix).

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::models::session::SESSION_COOKIE_NAME;
use crate::routes::test_support::{create_user_session, session_user_id, signed_session_cookie};
use crate::state::AppState;

async fn request(state: &AppState, session: Option<Uuid>, path: &str) -> Response {
    let mut builder = Request::builder().method("GET").uri(path);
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

async fn body(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

/// The strings only a scheduled (teaser or released) item could produce.
/// None may appear on any player surface with the empty prod registry.
const NEW_CONTENT: [&str; 8] = [
    "Coming soon",
    "cz-coming",
    "More achievements",
    "data-countdown-until",
    "challenge_attempt",
    "challenge_clears",
    "Moments",
    "cz-moments",
];

fn assert_no_new_content(html: &str, path: &str) {
    for marker in NEW_CONTENT {
        assert!(!html.contains(marker), "{path} leaked {marker:?}");
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn player_surfaces_unchanged_and_clean(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());

    // `/customizations/achievements` is out: its "Coming soon" teaser
    // section legitimately renders from 2026-12-28T17:00Z (and the
    // Moments section from 2027-01-08T17:00Z). The trailing fetch below
    // pins what stays true at every wall clock (the five Getting
    // Started steps, no "More achievements" grid).
    let anonymous_paths = [
        "/",
        "/customizations",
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
        let response = request(&state, None, path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let html = body(response).await;
        assert_no_new_content(&html, path);
    }

    // `/api/stats` is an authed admin route: anonymous gets 401, and even
    // the error body must carry no new content.
    let response = request(&state, None, "/api/stats").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let html = body(response).await;
    assert_no_new_content(&html, "/api/stats");

    // The achievements page still renders exactly the five Getting Started
    // ladder steps, names and all.
    let achievements = body(request(&state, None, "/customizations/achievements").await).await;
    for achievement in crate::customizations::achievements::Achievement::GETTING_STARTED {
        assert!(achievements.contains(achievement.def().name));
    }
    assert_eq!(
        achievements.matches("<li class=\"cz-step").count(),
        5,
        "the ladder has exactly five steps"
    );

    let session = create_user_session(&db, 1677011, false).await;
    for path in [
        "/me",
        "/battlesnakes",
        "/notifications",
        "/notifications/drawer",
    ] {
        let response = request(&state, Some(session), path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let html = body(response).await;
        assert_no_new_content(&html, path);
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn asset_and_share_routes_404_for_unknown_and_unreleased(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let user_id = Uuid::new_v4();

    // A live, unrewarded item is served (pins no over-hiding).
    let response = request(&state, None, "/og/customizations/heads/antelope.png").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert!(
        response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("max-age=")
    );

    // Unknown items and slugs 404 on every gated route.
    for (path, status) in [
        (
            "/og/customizations/heads/not-a-slug.png",
            StatusCode::NOT_FOUND,
        ),
        // The Season 1 art route's unknown-file 404 (the unreleased-item
        // 404 is pinned at the predicate level — `routes::og` tests —
        // never at wall-clock routes).
        (
            "/media/customizations/heads/not-a-slug.svg",
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/achievements/not-a-slug/{user_id}"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/og/achievements/not-a-slug/{user_id}.png"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/achievements/not-a-slug/{user_id}/clip.gif"),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let response = request(&state, None, path).await;
        assert_eq!(response.status(), status, "{path}");
        let text = body(response).await;
        assert!(
            !text.contains("data-countdown-until") && !text.contains("cz-coming"),
            "{path} leaked teaser markup on a 404"
        );
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn drawer_and_profile_carry_no_new_content(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let session = create_user_session(&db, 1677012, false).await;
    let user_id = session_user_id(&db, session).await;

    // A live achievement earn + its notification: the drawer and the
    // profile render as before (badge present) and carry no teaser or
    // silhouette content. Notifications for unreleased items can't exist —
    // the scoring-level tests pin zero notification rows, which is the
    // drawer's only input.
    sqlx::query(
        "INSERT INTO achievement_earns (user_id, achievement, live) VALUES ($1, 'first_win', FALSE)",
    )
    .bind(user_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO notifications (user_id, kind, title, body, link, in_app_visible) \
         VALUES ($1, 'achievement_earned', 'Achievement unlocked: First Win', \
                 'First Win: head frog', '/customizations/achievements', TRUE) \
         RETURNING notification_id",
    )
    .bind(user_id)
    .fetch_one(&db)
    .await
    .unwrap();

    let drawer = body(request(&state, Some(session), "/notifications/drawer").await).await;
    assert!(drawer.contains("Achievement unlocked: First Win"));
    assert_no_new_content(&drawer, "/notifications/drawer");

    let profile = body(request(&state, None, "/users/test-user-1677012").await).await;
    assert!(profile.contains("First Win"), "the profile badge renders");
    assert_no_new_content(&profile, "/users/{login}");
}
