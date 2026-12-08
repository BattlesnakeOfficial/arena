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

/// POST with a form body: the Form extractor 415s a bodyless POST
/// before any handler runs, so the made-up-slug POST sweep must
/// carry the content type (challenge_leak_tests.rs notes the same).
async fn post_form(state: &AppState, path: &str, body: &str) -> Response {
    crate::routes::routes(state.clone())
        .expect("asset router")
        .into_router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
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
        // DEV-2868 clear-share routes: made-up-slug forms…
        (
            &format!("/challenges/not-a-slug/cleared/base/{user_id}"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/challenges/not-a-slug/cleared/base/{user_id}/clip.gif"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/not-a-slug/cleared/base/{user_id}"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/not-a-slug/cleared/base/{user_id}/clip.gif"),
            StatusCode::NOT_FOUND,
        ),
        // DEV-2870 clear video routes: made-up-slug forms.
        (
            &format!("/challenges/not-a-slug/cleared/base/{user_id}/video.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/challenges/not-a-slug/cleared/base/{user_id}/video-9x16.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/not-a-slug/cleared/base/{user_id}/video.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/not-a-slug/cleared/base/{user_id}/video-9x16.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/sets/not-a-slug/completed/{user_id}"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/og/challenges/not-a-slug/base/{user_id}.png"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/og/moments/not-a-slug/base/{user_id}.png"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/og/sets/not-a-slug/{user_id}.png"),
            StatusCode::NOT_FOUND,
        ),
        // …and real-slug/no-clear-row forms (a random uuid has no clear
        // row at every wall clock).
        (
            &format!("/challenges/survive_box/cleared/base/{user_id}"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/challenges/survive_box/cleared/base/{user_id}/clip.gif"),
            StatusCode::NOT_FOUND,
        ),
        // …real-slug/no-clear-row forms for the video routes too.
        (
            &format!("/challenges/survive_box/cleared/base/{user_id}/video.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/challenges/survive_box/cleared/base/{user_id}/video-9x16.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/giant_slayer/cleared/base/{user_id}"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/giant_slayer/cleared/base/{user_id}/clip.gif"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/giant_slayer/cleared/base/{user_id}/video.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/moments/giant_slayer/cleared/base/{user_id}/video-9x16.mp4"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/sets/season_1/completed/{user_id}"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/og/challenges/survive_box/base/{user_id}.png"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/og/moments/giant_slayer/base/{user_id}.png"),
            StatusCode::NOT_FOUND,
        ),
        (
            &format!("/og/sets/season_1/{user_id}.png"),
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

    // POST arms (DEV-2868): the share-action and cta-click routes 404
    // for made-up slugs through the real router, with a form body (a
    // bodyless POST would 415 before any handler runs, for every slug
    // alike). Status-only: the POST 404 body is ServerError's bodyless
    // response — no teaser markup by construction.
    for path in [
        format!("/challenges/not-a-slug/cleared/base/{user_id}/share-action"),
        format!("/moments/not-a-slug/cleared/base/{user_id}/share-action"),
        format!("/sets/not-a-slug/completed/{user_id}/share-action"),
    ] {
        let response = post_form(&state, &path, "channel=copy").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    for (path, form) in [
        (
            format!("/challenges/not-a-slug/cleared/base/{user_id}/cta-click"),
            "cta=challenge",
        ),
        (
            format!("/moments/not-a-slug/cleared/base/{user_id}/cta-click"),
            "cta=challenge",
        ),
        (
            format!("/sets/not-a-slug/completed/{user_id}/cta-click"),
            "cta=achievements",
        ),
    ] {
        let response = post_form(&state, &path, form).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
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

// ---------------------------------------------------------------------------
// DEV-2868: set completion share pages — release gates and needle sweep
// ---------------------------------------------------------------------------

use crate::components::flash::Flash;
use crate::components::page_factory::PageFactory;

fn set_page_factory() -> PageFactory {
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

fn set_browser_headers() -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::USER_AGENT,
        axum::http::HeaderValue::from_static(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36",
        ),
    );
    headers
}

async fn set_leak_user(db: &sqlx::PgPool, n: i64) -> Uuid {
    sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
        .bind(format!("set-clear-leak-{n}"))
        .fetch_one(db)
        .await
        .unwrap()
}

async fn set_leak_clear(db: &sqlx::PgPool, owner: Uuid, set_slug: &str) {
    sqlx::query(
        "INSERT INTO set_clears (user_id, set_slug, completed_at)
         VALUES ($1, $2, TIMESTAMPTZ '2027-02-06 12:00:00+00')",
    )
    .bind(owner)
    .bind(set_slug)
    .execute(db)
    .await
    .unwrap();
}

/// DEV-2868 hard rule: the set page's gate is the set's OWN release
/// (the award gate), not the DEV-2864 `reveal` — a seeded set_clears
/// row pre-release still 404s, byte-identically to a made-up slug,
/// even when the set card has long since been revealed.
#[sqlx::test(migrations = "../migrations")]
async fn set_share_page_404s_before_set_release_even_when_cleared(db: PgPool) {
    crate::test_capture::Capture::shared();
    let state = AppState::test_from_pool(db.clone());
    let sets = crate::customizations::sets::production_registry();
    let challenges = crate::customizations::challenges::production_registry();
    let moments = crate::customizations::moments::production_registry();
    let owner = set_leak_user(&db, 1).await;
    set_leak_clear(&db, owner, "season_1").await;
    set_leak_clear(&db, owner, "starter_ladder").await;

    use crate::customizations::season1;

    // Before the season_1 award gate (Feb 5): the set card has been
    // revealed since Jan 1 (DEV-2864), but the share page still 404s —
    // and byte-identically to a made-up slug.
    let before_feb = season1::RELEASE_FEB_05 - chrono::Duration::hours(1);
    let page = crate::routes::clear_share::set_completion_page_response(
        &state,
        None,
        sets,
        challenges,
        moments,
        before_feb,
        "season_1",
        &owner.to_string(),
        &set_browser_headers(),
        set_page_factory(),
    )
    .await
    .unwrap();
    assert_eq!(page.status(), StatusCode::NOT_FOUND);
    let before_body = body(page).await;
    let probe = crate::routes::clear_share::set_completion_page_response(
        &state,
        None,
        sets,
        challenges,
        moments,
        before_feb,
        "not-a-slug",
        &owner.to_string(),
        &set_browser_headers(),
        set_page_factory(),
    )
    .await
    .unwrap();
    assert_eq!(probe.status(), StatusCode::NOT_FOUND);
    let probe_body = body(probe).await;
    assert_eq!(before_body, probe_body);

    // Share-action and cta-click: 404. OG card: Ok(None).
    let action = crate::routes::test_support::resolved_post_status(
        crate::routes::clear_share::set_share_action_response(
            &state,
            None,
            sets,
            before_feb,
            "season_1",
            &owner.to_string(),
            "copy",
        )
        .await,
    );
    assert_eq!(action, StatusCode::NOT_FOUND);
    let cta = crate::routes::test_support::resolved_post_status(
        crate::routes::clear_share::set_cta_click_response(
            &state,
            sets,
            before_feb,
            "season_1",
            &owner.to_string(),
            "achievements",
        )
        .await,
    );
    assert_eq!(cta, StatusCode::NOT_FOUND);
    let card = crate::routes::og::set_completion_card_response(
        &state, sets, challenges, moments, before_feb, "season_1", owner,
    )
    .await
    .unwrap();
    assert!(card.is_none());

    // starter_ladder before its release (Jan 1): its reveal IS its own
    // release, so both gates coincide — same 404s.
    let before_jan = season1::RELEASE_JAN_01 - chrono::Duration::hours(1);
    let page = crate::routes::clear_share::set_completion_page_response(
        &state,
        None,
        sets,
        challenges,
        moments,
        before_jan,
        "starter_ladder",
        &owner.to_string(),
        &set_browser_headers(),
        set_page_factory(),
    )
    .await
    .unwrap();
    assert_eq!(page.status(), StatusCode::NOT_FOUND);
    let before_body = body(page).await;
    let probe = crate::routes::clear_share::set_completion_page_response(
        &state,
        None,
        sets,
        challenges,
        moments,
        before_jan,
        "not-a-slug",
        &owner.to_string(),
        &set_browser_headers(),
        set_page_factory(),
    )
    .await
    .unwrap();
    let probe_body = body(probe).await;
    assert_eq!(before_body, probe_body);
    let card = crate::routes::og::set_completion_card_response(
        &state,
        sets,
        challenges,
        moments,
        before_jan,
        "starter_ladder",
        owner,
    )
    .await
    .unwrap();
    assert!(card.is_none());

    // At the respective release_ats: 200.
    for (slug, at) in [
        ("starter_ladder", season1::RELEASE_JAN_01),
        ("season_1", season1::RELEASE_FEB_05),
    ] {
        let page = crate::routes::clear_share::set_completion_page_response(
            &state,
            None,
            sets,
            challenges,
            moments,
            at,
            slug,
            &owner.to_string(),
            &set_browser_headers(),
            set_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(page.status(), StatusCode::OK, "{slug}");
        let card = crate::routes::og::set_completion_card_response(
            &state, sets, challenges, moments, at, slug, owner,
        )
        .await
        .unwrap();
        assert!(card.is_some(), "{slug}");
    }

    // The set needle sweep: the starter_ladder page at Jan 1 + 1h
    // (seeded clear) contains no unreleased needle from any registry
    // and does contain its three member names.
    let just_after = season1::RELEASE_JAN_01 + chrono::Duration::hours(1);
    let page = crate::routes::clear_share::set_completion_page_response(
        &state,
        None,
        sets,
        challenges,
        moments,
        just_after,
        "starter_ladder",
        &owner.to_string(),
        &set_browser_headers(),
        set_page_factory(),
    )
    .await
    .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let page_body = body(page).await;
    for needle in crate::routes::test_support::unreleased_needles(just_after) {
        assert!(
            !page_body.contains(&needle),
            "starter_ladder page at {just_after} leaks {needle:?}"
        );
    }
    for name in ["Avoid Walls", "Avoid Yourself", "Find Food"] {
        assert!(page_body.contains(name), "member {name} missing");
    }
}
