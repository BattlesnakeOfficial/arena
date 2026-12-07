//! DEV-2117 no-leak rule: unreleased challenges must never appear on the
//! arena site — no name, rule, slug, or art in any HTML, API/JSON
//! response, OG image, sitemap, notification, email, bell drawer,
//! customization picker, profile, share page, or reachable asset URL.
//!
//! The prod registry now holds the real Season 1 defs (DEV-2742): every
//! wall-clock-dependent absence check moved to the pure body/predicate
//! level with injected `now`s (see `routes::challenges` and
//! `routes::customizations` tests); these route sweeps keep only
//! assertions valid at every wall clock.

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

/// The strings no player-visible surface may contain at ANY wall clock:
/// the real Season 1 challenge names and slugs (DEV-2742 — they render
/// legitimately on `/challenges` and the catalog after each release, so
/// those pages are out of this sweep) plus the table/event identifiers.
/// A missing-slug 404 never renders any of them.
const FORBIDDEN: [&str; 15] = [
    "Survive the Box",
    "Maximum Snake",
    "Occupy 4 Corners",
    "Perfect Frame",
    "Avoid Walls",
    "Avoid Yourself",
    "Find Food",
    "survive_box",
    "max_snake",
    "corners_frame",
    "avoid_walls",
    "avoid_yourself",
    "find_food",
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
async fn missing_challenge_routes_404_forever(db: PgPool) {
    let state = AppState::test_from_pool(db);
    // A missing slug 404s with the branded page at every wall clock
    // (replaces `no_challenge_routes_exist`, which pinned the empty
    // registry and went red at 2027-01-01T17:00Z — DEV-2742). The
    // listing's pre-release 404 and post-release content are pinned at
    // the pure level: `routes::challenges` tests
    // `production_registry_listing_before_and_after_release` and
    // `challenges_listing_body`.
    let response = request(&state, None, "GET", "/challenges/not-a-slug").await;
    // Assert on the status and the response body, not Content-Type:
    // prod fronting can label an empty 404 text/html without any
    // HTML leaking.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_string(response).await;
    assert!(body.contains("404 — Page not found"), "body: {body}");
    assert_no_challenge_content(&body, "/challenges/not-a-slug");
}

#[sqlx::test(migrations = "../migrations")]
async fn player_surfaces_carry_no_challenge_content(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let session = create_user_session(&state.db, 9970001, false).await;

    // `/customizations` and `/customizations/achievements` are out:
    // post-release the catalog legitimately prints the 2027 Collection
    // item display names (which equal the drop names) and `code`-line
    // slugs, and the achievements page's Sets card (DEV-2126) prints the
    // member challenge names once each set is fully live (the Starter
    // Ladder's from 2027-01-01T17:00Z). Both surfaces' pre-release
    // absence is pinned at the pure level in `routes::customizations`
    // tests: the per-item release matrix and the sets-section release
    // gate (`season1_sets_section_follows_set_release`).
    let anonymous_paths = [
        "/",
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
    // achievement name. Challenge names render there legitimately once
    // their set is fully live (DEV-2126's Sets card member rows — the
    // Starter Ladder's from 2027-01-01T17:00Z; the Season One card is
    // visible from 2027-01-01T17:00Z with member names appearing only
    // as each member's own release passes (DEV-2864); released
    // challenges otherwise live on DEV-2118's `/challenges` surface and
    // the teaser carries no names), so the name/slug absence moved to
    // the pure `achievements_body` level with injected pre-release
    // `now`s in `routes::customizations` tests (the season1 teaser
    // countdown test's `forbidden_at` gate and the sets-section
    // release gate), as did the nav-link and Challenges-heading
    // absences (the body excludes the nav shell). What stays true at
    // every wall clock: the internal table/event identifiers never
    // render.
    let html = get_ok(&state, None, "/customizations/achievements").await;
    for achievement in Achievement::GETTING_STARTED {
        assert!(
            html.contains(achievement.def().name),
            "missing achievement {}",
            achievement.def().name
        );
    }
    assert!(
        !html.contains("challenge_clears") && !html.contains("challenge_attempt"),
        "/customizations/achievements leaks internal identifiers"
    );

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

// ---------------------------------------------------------------------------
// DEV-2868: clear share pages — release gates and needle sweeps
// ---------------------------------------------------------------------------

use crate::components::flash::Flash;
use crate::components::page_factory::PageFactory;

fn clear_page_factory() -> PageFactory {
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

fn clear_browser_headers() -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::USER_AGENT,
        axum::http::HeaderValue::from_static(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36",
        ),
    );
    headers
}

async fn clear_leak_user(db: &sqlx::PgPool, n: i64) -> Uuid {
    sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
        .bind(format!("clear-leak-{n}"))
        .fetch_one(db)
        .await
        .unwrap()
}

async fn clear_leak_snake(db: &sqlx::PgPool, owner: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
    )
    .bind(owner)
    .bind(name)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn clear_leak_game(db: &sqlx::PgPool) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', 'finished', NOW()) RETURNING game_id",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

/// A base clear per challenge def, all pointing at the game — clear rows
/// seeded for scheduled defs, impossible via awarding (that's the
/// defense-in-depth proof).
async fn clear_leak_base_clears(
    db: &sqlx::PgPool,
    owner: Uuid,
    snake: Uuid,
    game: Uuid,
) -> std::collections::HashMap<String, Uuid> {
    let mut clears = std::collections::HashMap::new();
    for def in crate::customizations::challenges::production_registry() {
        let clear_id: Uuid = sqlx::query_scalar(
            "INSERT INTO challenge_clears (user_id, challenge, tier, battlesnake_id, game_id, turn_number, earned_at)
             VALUES ($1, $2, 'base', $3, $4, 30, TIMESTAMPTZ '2027-01-02 12:00:00+00')
             RETURNING challenge_clear_id",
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

/// A rendered clip row + stored bytes: the clip route must still 404
/// pre-release (the def-live gate fires before the rendered check).
async fn clear_leak_rendered_clip(state: &AppState, clear_id: Uuid) {
    sqlx::query(
        "INSERT INTO clips (source, challenge_clear_id, status, byte_size, render_ms, rendered_at)
         VALUES ('challenge', $1, 'rendered', 1000, 10, NOW())",
    )
    .bind(clear_id)
    .execute(&state.db)
    .await
    .unwrap();
    let path = format!("clips/challenges/{clear_id}.gif");
    state
        .object_store
        .put(&path, b"GIF89a-clear-leak".to_vec())
        .await
        .unwrap();
}

/// DEV-2868 hard rule: with clear rows seeded for scheduled defs, every
/// share surface 404s before the def's release — byte-identical to a
/// made-up slug — and serves at release.
#[sqlx::test(migrations = "../migrations")]
async fn clear_share_routes_404_before_release_and_live_at_release(db: PgPool) {
    crate::test_capture::Capture::shared();
    let state = AppState::test_from_pool(db.clone());
    let registry = crate::customizations::challenges::production_registry();
    let owner = clear_leak_user(&db, 1).await;
    let snake = clear_leak_snake(&db, owner, "clear leak snake").await;
    let game = clear_leak_game(&db).await;
    sqlx::query(
        "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) VALUES ($1, $2, 1)",
    )
    .bind(game)
    .bind(snake)
    .execute(&db)
    .await
    .unwrap();
    let clears = clear_leak_base_clears(&db, owner, snake, game).await;
    clear_leak_rendered_clip(&state, clears["survive_box"]).await;

    for def in registry {
        // Every def here is scheduled; the wall-clock-independent loop
        // shape keeps this test green after the releases pass.
        let Some(schedule) = def.release.schedule() else {
            continue;
        };
        // Just inside the teaser window for some defs — a teaser is not
        // live, the page still 404s.
        let just_before = schedule.release_at - chrono::Duration::hours(1);

        // Page: 404, byte-equal to the not-a-slug case.
        let before = crate::routes::clear_share::challenge_clear_page_response(
            &state,
            None,
            registry,
            just_before,
            def.slug,
            "base",
            &owner.to_string(),
            &clear_browser_headers(),
            clear_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND, "{}", def.slug);
        let before_body = body_string(before).await;
        let probe = crate::routes::clear_share::challenge_clear_page_response(
            &state,
            None,
            registry,
            just_before,
            "not-a-slug",
            "base",
            &owner.to_string(),
            &clear_browser_headers(),
            clear_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(probe.status(), StatusCode::NOT_FOUND);
        let probe_body = body_string(probe).await;
        assert_eq!(before_body, probe_body, "{}", def.slug);

        // Clip: 404, the rendered row notwithstanding.
        let clip_status = crate::routes::test_support::resolved_response_status(
            crate::routes::clear_share::challenge_clear_clip_response(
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
            crate::routes::clear_share::challenge_clear_share_action_response(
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
            crate::routes::clear_share::challenge_clear_cta_click_response(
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
        let card = crate::routes::og::challenge_clear_card_response(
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
        let probe_card = crate::routes::og::challenge_clear_card_response(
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

    // At exactly release_at, survive_box serves everything.
    let release_at = registry
        .iter()
        .find(|def| def.slug == "survive_box")
        .and_then(|def| def.release.schedule())
        .expect("survive_box is scheduled")
        .release_at;
    let page = crate::routes::clear_share::challenge_clear_page_response(
        &state,
        None,
        registry,
        release_at,
        "survive_box",
        "base",
        &owner.to_string(),
        &clear_browser_headers(),
        clear_page_factory(),
    )
    .await
    .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let clip = crate::routes::clear_share::challenge_clear_clip_response(
        &state,
        registry,
        release_at,
        "survive_box",
        "base",
        &owner.to_string(),
    )
    .await
    .unwrap();
    assert_eq!(clip.status(), StatusCode::OK);
    assert_eq!(clip.headers()[header::CONTENT_TYPE], "image/gif");
    let clip_body = body_string(clip).await;
    assert_eq!(clip_body, "GIF89a-clear-leak");
    let action = crate::routes::clear_share::challenge_clear_share_action_response(
        &state,
        None,
        registry,
        release_at,
        "survive_box",
        "base",
        &owner.to_string(),
        "copy",
    )
    .await
    .unwrap();
    assert_eq!(action, StatusCode::NO_CONTENT);
    let card = crate::routes::og::challenge_clear_card_response(
        &state,
        registry,
        release_at,
        "survive_box",
        "base",
        owner,
    )
    .await
    .unwrap();
    assert!(card.is_some());
}

/// The registry needle sweep (from DEV-2864's tests, generalized): a
/// page rendered just after its def's release names nothing that is
/// still unreleased at that instant — across all three registries.
#[sqlx::test(migrations = "../migrations")]
async fn clear_share_needle_sweep_after_release(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let registry = crate::customizations::challenges::production_registry();
    let owner = clear_leak_user(&db, 2).await;
    let snake = clear_leak_snake(&db, owner, "sweep snake").await;
    let game = clear_leak_game(&db).await;
    clear_leak_base_clears(&db, owner, snake, game).await;

    for def in registry {
        let Some(schedule) = def.release.schedule() else {
            continue;
        };
        let just_after = schedule.release_at + chrono::Duration::hours(1);
        let page = crate::routes::clear_share::challenge_clear_page_response(
            &state,
            None,
            registry,
            just_after,
            def.slug,
            "base",
            &owner.to_string(),
            &clear_browser_headers(),
            clear_page_factory(),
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
