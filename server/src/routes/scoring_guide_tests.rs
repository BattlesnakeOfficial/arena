//! Route-level tests for the scoring guide page: the static
//! `/leaderboards/scoring` route resolves as itself (never shadowed by
//! `/leaderboards/{id}`), and the guide link is one click from every
//! leaderboard page and the global rankings (DEV-3021's acceptance
//! criterion).

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::state::AppState;

async fn get(pool: &PgPool, path: &str) -> (StatusCode, String) {
    let app = crate::routes::routes(AppState::test_from_pool(pool.clone()))
        .expect("asset router")
        .into_router();
    let mut builder = Request::builder().uri(path);
    if path.starts_with("/api/") {
        builder = builder.header(header::ORIGIN, "https://example.com");
    }
    let response = app
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// The `owner` helper from `owner_name_route_tests`, INSERT SQL copied
/// byte-identically so the offline `.sqlx` cache entry is shared.
async fn owner(pool: &PgPool, login: &str, display_name: Option<&str>) -> Uuid {
    sqlx::query_scalar!(
        "INSERT INTO users (username, display_name)
             VALUES ($1, $2) RETURNING user_id",
        login,
        display_name
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A fresh entry for a new snake: the `owner_name_route_tests` entry
/// helper's INSERT, copied byte-identically for the same reason, then
/// `get_or_create_entry` (which initializes every algorithm's row).
async fn entry(pool: &PgPool, leaderboard_id: Uuid, user_id: Uuid, name: &str) -> Uuid {
    let battlesnake_id = sqlx::query_scalar!(
        "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'http://snake') RETURNING battlesnake_id",
        user_id,
        name
    )
    .fetch_one(pool)
    .await
    .unwrap();
    crate::models::leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
        .await
        .unwrap()
        .expect("live snake joins")
        .leaderboard_entry_id
}

/// Every leaderboard page (list, detail, entry) and the global rankings
/// carry the guide link.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn scoring_guide_is_one_click_from_leaderboards_and_rankings(pool: PgPool) {
    const GUIDE_LINK: &str = r#"href="/leaderboards/scoring""#;

    let (status, body) = get(&pool, "/leaderboards").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(GUIDE_LINK), "list page links the guide");

    let leaderboard_id = crate::models::leaderboard::get_active_leaderboards(&pool)
        .await
        .unwrap()
        .first()
        .expect("migrations seed an active leaderboard")
        .leaderboard_id;

    let (status, body) = get(&pool, &format!("/leaderboards/{leaderboard_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(GUIDE_LINK), "detail page links the guide");

    let user_id = owner(&pool, "guide-owner", Some("Guide Owner")).await;
    let entry_id = entry(&pool, leaderboard_id, user_id, "guide-snake").await;

    let entry_path = format!("/leaderboards/{leaderboard_id}/entries/{entry_id}");
    let (status, body) = get(&pool, &entry_path).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(GUIDE_LINK), "entry page links the guide");

    // An empty test DB renders the zero-player state, sub-header included.
    let (status, body) = get(&pool, "/rankings").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(GUIDE_LINK), "rankings page links the guide");
}

/// The static route resolves as the guide, and a non-UUID `{id}` still
/// 404s — the static segment must not shadow the param route's behavior.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn scoring_guide_route_resolves_as_itself(pool: PgPool) {
    let (status, body) = get(&pool, "/leaderboards/scoring").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("How scoring works"));
    assert!(body.contains("href=\"#rating-boosts\""));
    assert!(!body.contains("live-and-public"));
    assert!(!body.contains("Both ratings"));
    assert!(body.contains("μ - 3σ"));

    let (status, _body) = get(&pool, "/leaderboards/not-a-uuid").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn guide_curves_and_leader(pool: PgPool) {
    let path = "/leaderboards/scoring";
    let (_, empty) = get(&pool, path).await;
    assert_eq!(empty.matches("No ranked players yet").count(), 4);
    assert!(!empty.contains("grade-bar"));
    let boards = crate::models::leaderboard::get_active_leaderboards(&pool)
        .await
        .unwrap();
    for (i, pair) in [[10., 0.], [20., 50.], [30., 60.], [40., 70.], [100., 80.]]
        .into_iter()
        .enumerate()
    {
        let id = owner(&pool, &format!("curve-{i}"), None).await;
        for (j, s) in pair.into_iter().enumerate() {
            let e = entry(
                &pool,
                boards[j].leaderboard_id,
                id,
                &format!("snake-{i}-{j}"),
            )
            .await;
            sqlx::query("UPDATE leaderboard_entries SET games_played=10,public_sigma=0,public_mu=$1 WHERE leaderboard_entry_id=$2").bind(s).bind(e).execute(&pool).await.unwrap();
        }
        if i == 0 {
            let (_, solo) = get(&pool, path).await;
            assert_eq!(solo.matches("Everyone on this board gets 50").count(), 2);
            assert!(!solo.contains("top 10% = 90"));
        }
    }
    let (status, html) = get(&pool, path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(html.matches("5 ranked players; median score").count(), 2);
    let stats: Vec<(f64, f64)> =
        sqlx::query_as("SELECT DISTINCT med,p90 FROM global_board_field(10) ORDER BY med")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(stats.len(), 2);
    for ((med, p90), expected) in stats.into_iter().zip([30., 60.]) {
        assert!((med - expected).abs() < 1e-9 && (p90 - 76.).abs() < 1e-9);
        let m = format!("{med:.1}");
        assert!(html.contains(&format!(
            "median score {m} = grade 50; top-10% line 76.0 = grade 90"
        )));
    }
    assert!(!html.contains("Everyone on this board"));
    assert!(html.contains("grade-bar") && html.contains("<strong>210.9</strong>"));
    let bar = html
        .split_once("class=\"grade-bar\"")
        .unwrap()
        .1
        .split_once("</svg>")
        .unwrap()
        .0;
    assert_eq!(bar.matches("<rect").count(), 2);
    assert_eq!(bar.matches("Unranked").count(), 2);
    let (_, rankings) = get(&pool, "/rankings").await;
    let row = rankings
        .split_once("<tbody>")
        .unwrap()
        .1
        .split_once("</tr>")
        .unwrap()
        .0;
    let href = row
        .split_once(r#"class="name" href=""#)
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    assert!(href.starts_with("/users/curve-4/"));
    assert!(html.contains(&format!(r#"class="grade-leader">#1 <a href="{href}""#)));
    let displayed = row
        .split_once(r#"class="total">"#)
        .unwrap()
        .1
        .split_once("</span>")
        .unwrap()
        .0;
    assert_eq!(displayed, "210.9");
    let legend = html
        .split_once("class=\"grade-bar\"")
        .unwrap()
        .1
        .split_once("</svg>")
        .unwrap()
        .1;
    assert!(legend.contains(&format!("<strong>{displayed}</strong>")));

    let (grades,total): (Vec<f64>,f64) = sqlx::query_as(
        "SELECT best_scores,total_score FROM global_player_scores(10) JOIN users USING(user_id) WHERE username='curve-4'"
    ).fetch_one(&pool).await.unwrap();
    assert_eq!(grades.len(), 2);
    assert_ne!(grades[0], grades[1]);
    let width: f64 = bar
        .split_once(r#"viewBox="0 0 "#)
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!((width - total).abs() < 1e-9);
    let mut end = 0.0_f64;
    for (rect, grade) in bar.split("<rect ").skip(1).zip(grades) {
        let attr = |name: &str| {
            rect.split_once(name)
                .unwrap()
                .1
                .split_once('"')
                .unwrap()
                .0
                .parse::<f64>()
                .unwrap()
        };
        let start = attr("x=\"");
        let segment = attr("width=\"");
        assert!((start - end).abs() < 1e-9);
        assert!((segment - grade).abs() < 1e-9);
        end = start + segment;
    }
    assert!((end - width).abs() < 1e-9);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn chart_failure_keeps_guide(pool: PgPool) {
    sqlx::query("ALTER FUNCTION global_board_field(integer) RENAME TO unavailable_field")
        .execute(&pool)
        .await
        .unwrap();
    let (status, html) = get(&pool, "/leaderboards/scoring").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Grades never go below 0."));
    assert!(!html.contains("grade-charts"));
}

/// The `#seasons` section slice of a rendered guide page: bounded by the
/// section and its successor, so season-copy needles cannot match copy
/// elsewhere on the page.
fn seasons_section(html: &str) -> &str {
    html.split_once(r#"id="seasons""#)
        .expect("seasons section")
        .1
        .split_once(r#"id="global-rankings""#)
        .expect("seasons section ends before global rankings")
        .0
}

/// The DEV-3051 flow's per-board seeding: close the seeded open Preseason
/// at `t` via `update_season`, then `create_season` a successor named
/// `name` starting exactly at `t`, returning its id. Ends are exclusive,
/// so a successor starting exactly at `t` does not overlap the row closed
/// at `t`.
async fn schedule_successor(
    pool: &PgPool,
    leaderboard_id: Uuid,
    t: chrono::DateTime<chrono::Utc>,
    name: &str,
) -> Uuid {
    let active = crate::models::leaderboard_season::get_active_season(pool, leaderboard_id)
        .await
        .unwrap()
        .expect("migrations seed an active Preseason");
    crate::models::leaderboard_season::update_season(
        pool,
        leaderboard_id,
        active.season_id,
        crate::models::leaderboard_season::SeasonEdit {
            name: active.name,
            starts_at: None,
            ends_at: Some(Some(t)),
        },
    )
    .await
    .unwrap()
    .expect("closing the seeded season");
    crate::models::leaderboard_season::create_season(
        pool,
        leaderboard_id,
        crate::models::leaderboard_season::NewSeason {
            name: name.to_string(),
            starts_at: t,
            ends_at: None,
        },
    )
    .await
    .unwrap()
    .expect("a future start is accepted")
    .season_id
}

/// DEV-3051: the guide's Seasons section reads the schedule from
/// `leaderboard_seasons` at request time, so a database edit reaches the
/// served copy on the next GET. Closing every public board's seeded
/// Preseason at a shared instant and scheduling a same-named successor
/// makes the successor's name appear (the boards share name and `ends_at`;
/// their backfilled `starts_at` may differ); renaming the successors swaps
/// the name without ever tripping the "Season schedules vary" line.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn scoring_guide_renders_seasons_from_the_database(pool: PgPool) {
    let boards = crate::models::leaderboard::get_active_public_leaderboards(&pool)
        .await
        .unwrap();
    assert!(!boards.is_empty(), "migrations seed public boards");

    // 30 days out, far from the DB clock: phase classification compares
    // against `statement_timestamp()`, so a boundary within clock skew of
    // database `now()` would race.
    let t = chrono::Utc::now() + chrono::Duration::days(30);
    let name = "Guide Successor Season";
    let mut ids = Vec::new();
    for board in &boards {
        ids.push(schedule_successor(&pool, board.leaderboard_id, t, name).await);
    }

    let (status, html) = get(&pool, "/leaderboards/scoring").await;
    assert_eq!(status, StatusCode::OK);
    let seasons = seasons_section(&html);
    assert!(
        seasons.contains(name),
        "successor name renders in the Seasons section"
    );
    assert!(!html.contains("Season schedules vary"));

    // A rename with both time fields unset (`None` = not submitted) must
    // reach the page on the next request.
    let renamed = "Guide Renamed Season";
    for (board, id) in boards.iter().zip(ids) {
        crate::models::leaderboard_season::update_season(
            &pool,
            board.leaderboard_id,
            id,
            crate::models::leaderboard_season::SeasonEdit {
                name: renamed.to_string(),
                starts_at: None,
                ends_at: None,
            },
        )
        .await
        .unwrap()
        .expect("renaming the successor");
    }
    let (status, html) = get(&pool, "/leaderboards/scoring").await;
    assert_eq!(status, StatusCode::OK);
    let seasons = seasons_section(&html);
    assert!(seasons.contains(renamed));
    assert!(!seasons.contains(name));
    assert!(!html.contains("Season schedules vary"));
}
