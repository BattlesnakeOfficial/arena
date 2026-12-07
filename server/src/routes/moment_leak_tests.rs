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
//! are out of the sweep. DEV-2868 adds the moment clear share pages
//! (`/moments/{slug}/cleared/...`): their release gates and needle
//! sweeps are pinned here at injected instants.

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

// ---------------------------------------------------------------------------
// DEV-2868: moment clear share pages — release gates and needle sweeps
// (the twins of challenge_leak_tests' clear-share tests)
// ---------------------------------------------------------------------------

use crate::components::flash::Flash;
use crate::components::page_factory::PageFactory;

fn moment_page_factory() -> PageFactory {
    PageFactory {
        flash: Flash {
            message: None,
            flash_type: None,
        },
        user: None,
        path: "/challenges".to_string(),
        base_url: "http://localhost:3000".to_string(),
        unread_count: None,
    }
}

fn moment_clear_browser_headers() -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::USER_AGENT,
        axum::http::HeaderValue::from_static(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36",
        ),
    );
    headers
}

async fn moment_leak_user(db: &sqlx::PgPool, n: i64) -> Uuid {
    sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
        .bind(format!("moment-clear-leak-{n}"))
        .fetch_one(db)
        .await
        .unwrap()
}

async fn moment_leak_snake(db: &sqlx::PgPool, owner: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
    )
    .bind(owner)
    .bind(name)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn moment_leak_game(db: &sqlx::PgPool) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', 'finished', NOW()) RETURNING game_id",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

/// A base clear per moment def — rows seeded for scheduled defs,
/// impossible via awarding.
async fn moment_leak_base_clears(
    db: &sqlx::PgPool,
    owner: Uuid,
    snake: Uuid,
    game: Uuid,
) -> std::collections::HashMap<String, Uuid> {
    let mut clears = std::collections::HashMap::new();
    for def in crate::customizations::moments::production_registry() {
        let clear_id: Uuid = sqlx::query_scalar(
            "INSERT INTO moment_clears (user_id, moment, tier, battlesnake_id, game_id, turn_number, earned_at)
             VALUES ($1, $2, 'base', $3, $4, 30, TIMESTAMPTZ '2027-01-02 12:00:00+00')
             RETURNING moment_clear_id",
        )
        .bind(owner)
        .bind(def.slug)
        .bind(snake)
        .bind(game)
        .fetch_one(db)
        .await
        .unwrap();
        clears.insert(def.slug.to_string(), clear_id);
    }
    clears
}

async fn moment_leak_rendered_clip(state: &AppState, clear_id: Uuid) {
    sqlx::query(
        "INSERT INTO clips (source, moment_clear_id, status, byte_size, render_ms, rendered_at)
         VALUES ('moment', $1, 'rendered', 1000, 10, NOW())",
    )
    .bind(clear_id)
    .execute(&state.db)
    .await
    .unwrap();
    let path = format!("clips/moments/{clear_id}.gif");
    state
        .object_store
        .put(&path, b"GIF89a-moment-clear-leak".to_vec())
        .await
        .unwrap();
}

/// DEV-2868 hard rule: with clear rows seeded for scheduled defs, every
/// moment share surface 404s before the def's release —
/// byte-identically to a made-up slug — and serves at release.
#[sqlx::test(migrations = "../migrations")]
async fn moment_clear_share_routes_404_before_release_and_live_at_release(db: PgPool) {
    crate::test_capture::Capture::shared();
    let state = AppState::test_from_pool(db.clone());
    let registry = crate::customizations::moments::production_registry();
    let owner = moment_leak_user(&db, 1).await;
    let snake = moment_leak_snake(&db, owner, "moment clear leak snake").await;
    let game = moment_leak_game(&db).await;
    sqlx::query(
        "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) VALUES ($1, $2, 1)",
    )
    .bind(game)
    .bind(snake)
    .execute(&db)
    .await
    .unwrap();
    let clears = moment_leak_base_clears(&db, owner, snake, game).await;
    moment_leak_rendered_clip(&state, clears["giant_slayer"]).await;

    for def in registry {
        let Some(schedule) = def.release.schedule() else {
            continue;
        };
        let just_before = schedule.release_at - chrono::Duration::hours(1);

        // Page: 404, byte-equal to the not-a-slug case.
        let before = crate::routes::clear_share::moment_clear_page_response(
            &state,
            None,
            registry,
            just_before,
            def.slug,
            "base",
            &owner.to_string(),
            &moment_clear_browser_headers(),
            moment_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND, "{}", def.slug);
        let before_body = body_string(before).await;
        let probe = crate::routes::clear_share::moment_clear_page_response(
            &state,
            None,
            registry,
            just_before,
            "not-a-slug",
            "base",
            &owner.to_string(),
            &moment_clear_browser_headers(),
            moment_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(probe.status(), StatusCode::NOT_FOUND);
        let probe_body = body_string(probe).await;
        assert_eq!(before_body, probe_body, "{}", def.slug);

        // Clip: 404, the rendered row notwithstanding.
        let clip_status = crate::routes::test_support::resolved_response_status(
            crate::routes::clear_share::moment_clear_clip_response(
                &state,
                registry,
                just_before,
                def.slug,
                "base",
                &owner.to_string(),
            )
            .await,
        );
        assert_eq!(clip_status, StatusCode::NOT_FOUND, "{}", def.slug);

        // Share-action and cta-click: 404.
        let action = crate::routes::test_support::resolved_post_status(
            crate::routes::clear_share::moment_clear_share_action_response(
                &state,
                None,
                registry,
                just_before,
                def.slug,
                "base",
                &owner.to_string(),
                "copy",
            )
            .await,
        );
        assert_eq!(action, StatusCode::NOT_FOUND, "{}", def.slug);
        let cta = crate::routes::test_support::resolved_post_status(
            crate::routes::clear_share::moment_clear_cta_click_response(
                &state,
                registry,
                just_before,
                def.slug,
                "base",
                &owner.to_string(),
                "challenge",
            )
            .await,
        );
        assert_eq!(cta, StatusCode::NOT_FOUND, "{}", def.slug);

        // OG card: Ok(None), same as a made-up slug.
        let card = crate::routes::og::moment_clear_card_response(
            &state,
            registry,
            just_before,
            def.slug,
            "base",
            owner,
        )
        .await
        .unwrap();
        assert!(card.is_none(), "{}", def.slug);
        let probe_card = crate::routes::og::moment_clear_card_response(
            &state,
            registry,
            just_before,
            "not-a-slug",
            "base",
            owner,
        )
        .await
        .unwrap();
        assert!(probe_card.is_none());
    }

    // At exactly release_at, giant_slayer serves everything.
    let release_at = registry
        .iter()
        .find(|def| def.slug == "giant_slayer")
        .and_then(|def| def.release.schedule())
        .expect("giant_slayer is scheduled")
        .release_at;
    let page = crate::routes::clear_share::moment_clear_page_response(
        &state,
        None,
        registry,
        release_at,
        "giant_slayer",
        "base",
        &owner.to_string(),
        &moment_clear_browser_headers(),
        moment_page_factory(),
    )
    .await
    .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let clip = crate::routes::clear_share::moment_clear_clip_response(
        &state,
        registry,
        release_at,
        "giant_slayer",
        "base",
        &owner.to_string(),
    )
    .await
    .unwrap();
    assert_eq!(clip.status(), StatusCode::OK);
    assert_eq!(clip.headers()[header::CONTENT_TYPE], "image/gif");
    let clip_body = body_string(clip).await;
    assert_eq!(clip_body, "GIF89a-moment-clear-leak");
    let action = crate::routes::clear_share::moment_clear_share_action_response(
        &state,
        None,
        registry,
        release_at,
        "giant_slayer",
        "base",
        &owner.to_string(),
        "copy",
    )
    .await
    .unwrap();
    assert_eq!(action, StatusCode::NO_CONTENT);
    let card = crate::routes::og::moment_clear_card_response(
        &state,
        registry,
        release_at,
        "giant_slayer",
        "base",
        owner,
    )
    .await
    .unwrap();
    assert!(card.is_some());
}

/// The registry needle sweep: a moment page rendered just after its
/// def's release names nothing that is still unreleased at that
/// instant, across all three registries.
#[sqlx::test(migrations = "../migrations")]
async fn moment_clear_share_needle_sweep_after_release(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let registry = crate::customizations::moments::production_registry();
    let owner = moment_leak_user(&db, 2).await;
    let snake = moment_leak_snake(&db, owner, "moment sweep snake").await;
    let game = moment_leak_game(&db).await;
    moment_leak_base_clears(&db, owner, snake, game).await;

    for def in registry {
        let Some(schedule) = def.release.schedule() else {
            continue;
        };
        let just_after = schedule.release_at + chrono::Duration::hours(1);
        let page = crate::routes::clear_share::moment_clear_page_response(
            &state,
            None,
            registry,
            just_after,
            def.slug,
            "base",
            &owner.to_string(),
            &moment_clear_browser_headers(),
            moment_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(page.status(), StatusCode::OK, "{}", def.slug);
        let page_body = body_string(page).await;
        for needle in crate::routes::test_support::unreleased_needles(just_after) {
            assert!(
                !page_body.contains(&needle),
                "{} page at {just_after} leaks {needle:?}",
                def.slug
            );
        }
        // The sweep isn't vacuous: the page names its own def.
        assert!(page_body.contains(def.name), "{}", def.slug);
    }
}
