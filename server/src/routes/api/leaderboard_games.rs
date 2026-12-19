//! Public game discovery for a leaderboard: its recent and live games, and one
//! entry's games. No auth, like the rankings this sits beside — a private
//! (unlisted) leaderboard is readable by id here exactly as its rankings and
//! entry pages are. Only the leaderboard's own games are listed, so a snake's
//! custom or other-league games never surface through these routes.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    models::{
        leaderboard,
        leaderboard_season::{self, SeasonLookup},
    },
    state::AppState,
};

const DEFAULT_LIMIT: u32 = 20;
const MAX_LIMIT: u32 = 50;

type ApiError = (StatusCode, String);

fn internal(context: &str, e: impl std::fmt::Display) -> ApiError {
    tracing::error!("{context}: {e:#}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error".to_string(),
    )
}

/// Which games to list. `failed` games never ran to completion and are
/// never listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameStatusFilter {
    Waiting,
    Running,
    Finished,
}

impl GameStatusFilter {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Finished => "finished",
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct LeaderboardGamesQuery {
    pub status: Option<GameStatusFilter>,
    pub limit: Option<u32>,
    /// `?season=<season_id>`; absent = the same default season as rankings.
    pub season: Option<Uuid>,
}

impl LeaderboardGamesQuery {
    fn limit(&self) -> i64 {
        i64::from(self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT))
    }
}

/// One snake in a listed game. Name and owner are `null` for a deleted
/// snake, matching the rankings. The customizations below always project
/// the snake's current saved row, even for past games — per-game appearance
/// is not stored outside frames, so an old game shows the latest
/// successfully saved values.
#[derive(Debug, Serialize)]
pub struct LeaderboardGameSnake {
    pub id: Uuid,
    pub name: Option<String>,
    /// Owner's username (the `/users/{login}` key).
    pub owner: Option<String>,
    /// Owner's public display name.
    pub owner_name: Option<String>,
    pub deleted: bool,
    /// Final placement (1 = first); `null` until the game finishes.
    pub placement: Option<i32>,
    /// The snake's color as `#rrggbb`: the current saved customization, or —
    /// when none is saved — the stable per-seat color the engine generates
    /// for that game's frames (seeded by the seat, so the same snake can
    /// carry different generated colors across games). `null` for a deleted
    /// snake.
    pub color: Option<String>,
    /// Current saved head art slug, or `"default"` when none is saved — the
    /// same fallback frames apply. `null` for a deleted snake.
    pub head: Option<String>,
    /// Current saved tail art slug, or `"default"` when none is saved — the
    /// same fallback frames apply. `null` for a deleted snake.
    pub tail: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct LeaderboardGameItem {
    pub id: Uuid,
    /// `waiting`, `running`, or `finished`.
    pub status: String,
    /// The snake that won outright. `None` until the game finishes, and for a
    /// draw (first place shared).
    pub winner: Option<Uuid>,
    pub snakes: Vec<LeaderboardGameSnake>,
    pub board: String,
    pub game_type: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

struct GameRow {
    game_id: Uuid,
    status: String,
    board_size: String,
    game_type: String,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

struct SnakeRow {
    game_id: Uuid,
    battlesnake_id: Uuid,
    /// The snake's seat in this game; seeds the generated fallback color
    /// exactly as the engine does for frames.
    game_battlesnake_id: Uuid,
    deleted: bool,
    name: Option<String>,
    owner: Option<String>,
    owner_name: Option<String>,
    placement: Option<i32>,
    color: Option<String>,
    head: Option<String>,
    tail: Option<String>,
}

/// Resolve the leaderboard and its selected season (404s mirror rankings).
/// `Ok(None)` = the league only has future seasons: nothing to list yet.
async fn selected_season(
    state: &AppState,
    leaderboard_id: Uuid,
    season: Option<Uuid>,
) -> Result<Option<Uuid>, ApiError> {
    leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .map_err(|e| internal("Failed to fetch leaderboard", e))?
        .ok_or((StatusCode::NOT_FOUND, "Leaderboard not found".to_string()))?;

    let lookup = leaderboard_season::select_season(&state.db, leaderboard_id, season)
        .await
        .map_err(|e| internal("Failed to select leaderboard season", e))?;
    let SeasonLookup::Found(selection) = lookup else {
        return Err((StatusCode::NOT_FOUND, "Season not found".to_string()));
    };
    Ok(selection.selected.map(|info| info.season.season_id))
}

/// The leaderboard's games in one season, newest first. `battlesnake_id`
/// narrows to games that snake played.
async fn fetch_games(
    state: &AppState,
    leaderboard_id: Uuid,
    season_id: Uuid,
    battlesnake_id: Option<Uuid>,
    status: Option<GameStatusFilter>,
    limit: i64,
) -> Result<Vec<LeaderboardGameItem>, ApiError> {
    // Two queries rather than one `$4 IS NULL OR EXISTS (…)`: the entry
    // filter has to start from the snake's own (indexed) game_battlesnakes
    // rows. Filtering the whole league's season newest-first and probing
    // each game for the snake took ~15s for a snake with ~7k games.
    let games = match battlesnake_id {
        None => {
            sqlx::query_as!(
                GameRow,
                r#"SELECT g.game_id, g.status, g.board_size, g.game_type,
                    g.created_at, g.updated_at, g.finished_at
             FROM leaderboard_games lg
             JOIN games g ON g.game_id = lg.game_id
             WHERE lg.leaderboard_id = $1
               AND lg.season_id = $2
               AND g.status <> 'failed'
               AND ($3::text IS NULL OR g.status = $3)
             ORDER BY g.created_at DESC, g.game_id
             LIMIT $4"#,
                leaderboard_id,
                season_id,
                status.map(GameStatusFilter::as_str),
                limit
            )
            .fetch_all(&state.db)
            .await
        }
        Some(battlesnake_id) => {
            sqlx::query_as!(
                GameRow,
                r#"SELECT g.game_id, g.status, g.board_size, g.game_type,
                    g.created_at, g.updated_at, g.finished_at
             FROM leaderboard_games lg
             JOIN games g ON g.game_id = lg.game_id
             WHERE lg.leaderboard_id = $1
               AND lg.season_id = $2
               AND g.status <> 'failed'
               AND ($3::text IS NULL OR g.status = $3)
               AND lg.game_id IN (
                   SELECT gb.game_id
                   FROM game_battlesnakes gb
                   JOIN leaderboard_entries le
                     ON le.leaderboard_entry_id = gb.leaderboard_entry_id
                   WHERE le.leaderboard_id = $1
                     AND le.season_id = $2
                     AND le.battlesnake_id = $4
                   UNION ALL
                   SELECT gb.game_id
                   FROM game_battlesnakes gb
                   WHERE gb.battlesnake_id = $4
               )
             ORDER BY g.created_at DESC, g.game_id
             LIMIT $5"#,
                leaderboard_id,
                season_id,
                status.map(GameStatusFilter::as_str),
                battlesnake_id,
                limit
            )
            .fetch_all(&state.db)
            .await
        }
    }
    .map_err(|e| internal("Failed to list leaderboard games", e))?;

    if games.is_empty() {
        return Ok(vec![]);
    }

    let game_ids: Vec<Uuid> = games.iter().map(|g| g.game_id).collect();
    let snake_rows = sqlx::query_as!(
        SnakeRow,
        r#"SELECT gb.game_id,
                b.battlesnake_id,
                (b.deleted_at IS NOT NULL) AS "deleted!",
                CASE WHEN b.deleted_at IS NULL THEN b.name END AS "name?",
                CASE WHEN b.deleted_at IS NULL THEN u.username END AS "owner?",
                CASE WHEN b.deleted_at IS NULL
                     THEN COALESCE(NULLIF(u.display_name, ''), u.username) END AS "owner_name?",
                gb.game_battlesnake_id,
                CASE WHEN b.deleted_at IS NULL THEN b.color END AS "color?",
                CASE WHEN b.deleted_at IS NULL THEN b.head END AS "head?",
                CASE WHEN b.deleted_at IS NULL THEN b.tail END AS "tail?",
                gb.placement
         FROM game_battlesnakes gb
         LEFT JOIN leaderboard_entries le
           ON le.leaderboard_entry_id = gb.leaderboard_entry_id
         JOIN battlesnakes b
           ON b.battlesnake_id = COALESCE(gb.battlesnake_id, le.battlesnake_id)
         JOIN users u ON u.user_id = b.user_id
         WHERE gb.game_id = ANY($1)
         ORDER BY gb.game_id, gb.created_at, gb.game_battlesnake_id"#,
        &game_ids
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| internal("Failed to fetch leaderboard game snakes", e))?;

    let mut snakes_by_game: HashMap<Uuid, Vec<LeaderboardGameSnake>> = HashMap::new();
    for row in snake_rows {
        // Present values carry the current saved customization with the same
        // fallbacks frames apply; a deleted snake keeps SQL's NULLs so the
        // fields redact exactly like name and owner.
        let color = row.color.map(|stored| {
            let normalized = crate::customizations::normalize_color(&stored);
            if normalized.is_empty() {
                crate::engine::frame::generate_snake_color(&row.game_battlesnake_id.to_string())
            } else {
                normalized
            }
        });
        snakes_by_game
            .entry(row.game_id)
            .or_default()
            .push(LeaderboardGameSnake {
                id: row.battlesnake_id,
                name: row.name,
                owner: row.owner,
                owner_name: row.owner_name,
                deleted: row.deleted,
                placement: row.placement,
                color,
                head: row.head.map(|head| {
                    if head.is_empty() {
                        "default".to_string()
                    } else {
                        head
                    }
                }),
                tail: row.tail.map(|tail| {
                    if tail.is_empty() {
                        "default".to_string()
                    } else {
                        tail
                    }
                }),
            });
    }

    Ok(games
        .into_iter()
        .map(|g| {
            let snakes = snakes_by_game.remove(&g.game_id).unwrap_or_default();
            let winner = crate::placement::outright_winner(&snakes, |s| s.placement).map(|s| s.id);
            LeaderboardGameItem {
                id: g.game_id,
                status: g.status,
                winner,
                snakes,
                board: g.board_size,
                game_type: g.game_type,
                created_at: g.created_at,
                updated_at: g.updated_at,
                finished_at: g.finished_at,
            }
        })
        .collect())
}

/// GET /api/leaderboards/{id}/games — the leaderboard's recent and live games.
pub async fn list_leaderboard_games(
    State(state): State<AppState>,
    Path(leaderboard_id): Path<Uuid>,
    Query(query): Query<LeaderboardGamesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let Some(season_id) = selected_season(&state, leaderboard_id, query.season).await? else {
        return Ok(Json(Vec::new()));
    };
    let games = fetch_games(
        &state,
        leaderboard_id,
        season_id,
        None,
        query.status,
        query.limit(),
    )
    .await?;
    Ok(Json(games))
}

/// GET /api/leaderboards/{id}/entries/{battlesnake_id}/games — one entry's
/// recent and live games on this leaderboard.
pub async fn list_entry_games(
    State(state): State<AppState>,
    Path((leaderboard_id, battlesnake_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<LeaderboardGamesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let not_found = || (StatusCode::NOT_FOUND, "Entry not found".to_string());
    let Some(season_id) = selected_season(&state, leaderboard_id, query.season).await? else {
        return Err(not_found());
    };

    let has_entry = sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM leaderboard_entries
             WHERE leaderboard_id = $1 AND season_id = $2 AND battlesnake_id = $3
         ) AS "exists!""#,
        leaderboard_id,
        season_id,
        battlesnake_id
    )
    .fetch_one(&state.db)
    .await
    .map_err(|e| internal("Failed to fetch leaderboard entry", e))?;
    if !has_entry {
        return Err(not_found());
    }

    let games = fetch_games(
        &state,
        leaderboard_id,
        season_id,
        Some(battlesnake_id),
        query.status,
        query.limit(),
    )
    .await?;
    Ok(Json(games))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use sqlx::{PgPool, Row};
    use uuid::Uuid;

    use crate::engine::frame::generate_snake_color;
    use crate::models::game::{CreateGame, GameBoardSize, GameType, create_game};
    use crate::models::leaderboard;
    use crate::routes::test_support::{api_app, send_api};
    use crate::state::AppState;

    async fn owner(pool: &PgPool, login: &str) -> Uuid {
        sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(login)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn snake(pool: &PgPool, user_id: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'http://snake') RETURNING battlesnake_id",
        )
        .bind(user_id)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn join(pool: &PgPool, leaderboard_id: Uuid, battlesnake_id: Uuid) -> Uuid {
        leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id
    }

    async fn bare_game(pool: &PgPool, status: &str) -> Uuid {
        let game = create_game(
            pool,
            CreateGame {
                board_size: GameBoardSize::Medium,
                game_type: GameType::Standard,
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE games SET status = $2 WHERE game_id = $1")
            .bind(game.game_id)
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
        game.game_id
    }

    /// A leaderboard game between the given entries, `(entry_id, placement)`.
    async fn league_game(
        pool: &PgPool,
        leaderboard_id: Uuid,
        status: &str,
        seats: &[(Uuid, Option<i32>)],
    ) -> Uuid {
        let game_id = bare_game(pool, status).await;
        leaderboard::create_leaderboard_game(pool, leaderboard_id, game_id)
            .await
            .unwrap();
        for (entry_id, placement) in seats {
            sqlx::query(
                "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id, placement)
                 VALUES ($1, $2, $3)",
            )
            .bind(game_id)
            .bind(entry_id)
            .bind(placement)
            .execute(pool)
            .await
            .unwrap();
        }
        game_id
    }

    async fn get_json(pool: &PgPool, path: &str) -> (StatusCode, serde_json::Value) {
        let app = api_app(&AppState::test_from_pool(pool.clone()));
        let (status, body) = send_api(&app, "GET", path, None, None).await;
        let json = serde_json::from_str(&body).unwrap_or(serde_json::Value::String(body));
        (status, json)
    }

    fn ids(json: &serde_json::Value) -> Vec<Uuid> {
        json.as_array()
            .expect("array response")
            .iter()
            .map(|g| g["id"].as_str().unwrap().parse().unwrap())
            .collect()
    }

    /// The seat for a public snake id, wherever it sits in the array.
    fn seat(snakes: &serde_json::Value, id: Uuid) -> &serde_json::Value {
        let wanted = id.to_string();
        snakes
            .as_array()
            .expect("snakes array")
            .iter()
            .find(|s| s["id"].as_str() == Some(wanted.as_str()))
            .unwrap_or_else(|| panic!("snake {id} missing from {snakes}"))
    }

    async fn two_leaderboards(pool: &PgPool) -> (Uuid, Uuid) {
        let active = leaderboard::get_active_leaderboards(pool).await.unwrap();
        (
            active.first().expect("seeded leaderboard").leaderboard_id,
            active
                .get(1)
                .expect("second seeded leaderboard")
                .leaderboard_id,
        )
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn lists_leaderboard_games_newest_first_with_snakes_and_winner(pool: PgPool) {
        let (lb, _) = two_leaderboards(&pool).await;
        let user = owner(&pool, "gh-lister").await;
        let alpha_snake = snake(&pool, user, "Alpha").await;
        let beta_snake = snake(&pool, user, "Beta").await;
        let alpha = join(&pool, lb, alpha_snake).await;
        let beta = join(&pool, lb, beta_snake).await;

        let finished =
            league_game(&pool, lb, "finished", &[(alpha, Some(1)), (beta, Some(2))]).await;
        let running = league_game(&pool, lb, "running", &[(alpha, None), (beta, None)]).await;

        let (status, json) = get_json(&pool, &format!("/api/leaderboards/{lb}/games")).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(ids(&json), vec![running, finished]);

        let done = &json[1];
        assert_eq!(done["status"], "finished");
        assert_eq!(done["winner"], alpha_snake.to_string());
        assert_eq!(done["snakes"].as_array().unwrap().len(), 2);
        assert_eq!(done["snakes"][0]["id"], alpha_snake.to_string());
        assert_eq!(done["snakes"][0]["name"], "Alpha");
        assert_eq!(done["snakes"][0]["owner"], "gh-lister");
        assert_eq!(done["snakes"][0]["placement"], 1);
        assert_eq!(json[0]["winner"], serde_json::Value::Null);

        let (_, live) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/games?status=running"),
        )
        .await;
        assert_eq!(ids(&live), vec![running]);

        let (_, limited) = get_json(&pool, &format!("/api/leaderboards/{lb}/games?limit=1")).await;
        assert_eq!(ids(&limited), vec![running]);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn entry_games_only_list_that_snakes_games_on_that_leaderboard(pool: PgPool) {
        let (lb, other_lb) = two_leaderboards(&pool).await;
        let user = owner(&pool, "gh-visibility").await;
        let mine = snake(&pool, user, "Mine").await;
        let rival_snake = snake(&pool, user, "Rival").await;
        let my_entry = join(&pool, lb, mine).await;
        let rival = join(&pool, lb, rival_snake).await;
        let my_other_entry = join(&pool, other_lb, mine).await;

        let on_board = league_game(&pool, lb, "running", &[(my_entry, None), (rival, None)]).await;
        // Same leaderboard, without my snake.
        league_game(&pool, lb, "finished", &[(rival, Some(1))]).await;
        // My snake on a different leaderboard.
        league_game(&pool, other_lb, "finished", &[(my_other_entry, Some(1))]).await;
        // My snake in a custom (non-leaderboard) game.
        let custom = bare_game(&pool, "finished").await;
        sqlx::query("INSERT INTO game_battlesnakes (game_id, battlesnake_id) VALUES ($1, $2)")
            .bind(custom)
            .bind(mine)
            .execute(&pool)
            .await
            .unwrap();
        // A failed leaderboard game is never listed.
        league_game(&pool, lb, "failed", &[(my_entry, None)]).await;

        let (status, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{mine}/games"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(ids(&json), vec![on_board]);

        // The leaderboard-wide list never includes custom, other-league or failed games either.
        let (_, all) = get_json(&pool, &format!("/api/leaderboards/{lb}/games")).await;
        let all = ids(&all);
        assert_eq!(all.len(), 2);
        assert!(!all.contains(&custom));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn deleted_snakes_are_anonymized(pool: PgPool) {
        let (lb, _) = two_leaderboards(&pool).await;
        let user = owner(&pool, "gh-deleter").await;
        let gone = snake(&pool, user, "Gone").await;
        let entry = join(&pool, lb, gone).await;
        league_game(&pool, lb, "finished", &[(entry, Some(1))]).await;
        sqlx::query("UPDATE battlesnakes SET deleted_at = now() WHERE battlesnake_id = $1")
            .bind(gone)
            .execute(&pool)
            .await
            .unwrap();

        let (_, json) = get_json(&pool, &format!("/api/leaderboards/{lb}/games")).await;
        let seat = &json[0]["snakes"][0];
        assert_eq!(seat["id"], gone.to_string());
        assert_eq!(seat["deleted"], true);
        assert_eq!(seat["name"], serde_json::Value::Null);
        assert_eq!(seat["owner"], serde_json::Value::Null);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unknown_leaderboard_entry_and_status_are_rejected(pool: PgPool) {
        let (lb, _) = two_leaderboards(&pool).await;
        let missing = Uuid::new_v4();

        let (status, _) = get_json(&pool, &format!("/api/leaderboards/{missing}/games")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{missing}/games"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/games?status=failed"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn game_lists_return_current_customizations_and_frame_defaults(pool: PgPool) {
        let (lb, _) = two_leaderboards(&pool).await;
        let user = owner(&pool, "gh-artist").await;
        let artist = snake(&pool, user, "Artist").await;
        let plain = snake(&pool, user, "Plain").await;
        let artist_entry = join(&pool, lb, artist).await;
        let plain_entry = join(&pool, lb, plain).await;

        let game = league_game(
            &pool,
            lb,
            "finished",
            &[(artist_entry, Some(1)), (plain_entry, Some(2))],
        )
        .await;

        // Saved after the game was recorded: both routes project the snake's
        // current row, not the appearance at game time.
        sqlx::query(
            "UPDATE battlesnakes SET color = $2, head = $3, tail = $4 WHERE battlesnake_id = $1",
        )
        .bind(artist)
        .bind("#12abef")
        .bind("beluga")
        .bind("bolt")
        .execute(&pool)
        .await
        .unwrap();

        // The untouched snake's fallback color is generated from its seat,
        // exactly as that game's frames do.
        let plain_seat_id: Uuid = sqlx::query_scalar(
            "SELECT game_battlesnake_id FROM game_battlesnakes
             WHERE game_id = $1 AND leaderboard_entry_id = $2",
        )
        .bind(game)
        .bind(plain_entry)
        .fetch_one(&pool)
        .await
        .unwrap();

        for path in [
            format!("/api/leaderboards/{lb}/games"),
            format!("/api/leaderboards/{lb}/entries/{artist}/games"),
        ] {
            let (status, json) = get_json(&pool, &path).await;
            assert_eq!(status, StatusCode::OK, "{json}");
            assert_eq!(ids(&json), vec![game]);

            let artist_seat = seat(&json[0]["snakes"], artist);
            assert_eq!(artist_seat["color"], "#12abef", "{path}");
            assert_eq!(artist_seat["head"], "beluga", "{path}");
            assert_eq!(artist_seat["tail"], "bolt", "{path}");

            // No customization saved: the frame helper's per-seat color and
            // the same default art frames apply.
            let plain_seat = seat(&json[0]["snakes"], plain);
            assert_eq!(
                plain_seat["color"],
                generate_snake_color(&plain_seat_id.to_string()),
                "{path}"
            );
            assert_eq!(plain_seat["head"], "default", "{path}");
            assert_eq!(plain_seat["tail"], "default", "{path}");
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn game_lists_redact_deleted_customizations(pool: PgPool) {
        let (lb, _) = two_leaderboards(&pool).await;
        let user = owner(&pool, "gh-redactor").await;
        let live = snake(&pool, user, "Live").await;
        let rival = snake(&pool, user, "Rival").await;
        let live_entry = join(&pool, lb, live).await;
        let rival_entry = join(&pool, lb, rival).await;

        league_game(
            &pool,
            lb,
            "finished",
            &[(live_entry, Some(1)), (rival_entry, Some(2))],
        )
        .await;

        // The deleted snake still carries valid customizations: they must be
        // null alongside name and owner, never defaulted or leaked.
        sqlx::query(
            "UPDATE battlesnakes
             SET color = $2, head = $3, tail = $4, deleted_at = now()
             WHERE battlesnake_id = $1",
        )
        .bind(rival)
        .bind("#ff00ff")
        .bind("shades")
        .bind("round-bum")
        .execute(&pool)
        .await
        .unwrap();

        for path in [
            format!("/api/leaderboards/{lb}/entries/{live}/games"),
            format!("/api/leaderboards/{lb}/games"),
        ] {
            let (status, json) = get_json(&pool, &path).await;
            assert_eq!(status, StatusCode::OK, "{json}");

            let rival_seat = seat(&json[0]["snakes"], rival);
            assert_eq!(rival_seat["id"], rival.to_string(), "{path}");
            assert_eq!(rival_seat["placement"], 2, "{path}");
            assert_eq!(rival_seat["deleted"], true, "{path}");
            for key in ["color", "head", "tail", "name", "owner", "owner_name"] {
                assert_eq!(
                    rival_seat.get(key),
                    Some(&serde_json::Value::Null),
                    "{path}: {key}"
                );
            }

            let live_seat = seat(&json[0]["snakes"], live);
            assert_eq!(live_seat["deleted"], false, "{path}");
            assert!(live_seat["color"].is_string(), "{path}");
            assert!(live_seat["head"].is_string(), "{path}");
            assert!(live_seat["tail"].is_string(), "{path}");
        }
    }

    // Membership checks and game lookups have separate bounds. An incremental
    // sort can read ahead one membership row beyond the window.
    fn assert_games_plan_bounded(plan: &serde_json::Value, bound: f64) {
        let mut nodes = vec![&plan[0]["Plan"]];
        let mut saw_games = false;
        let mut saw_membership = false;
        while let Some(node) = nodes.pop() {
            if let Some(children) = node["Plans"].as_array() {
                nodes.extend(children);
            }
            match node["Relation Name"].as_str() {
                Some("games") => saw_games = true,
                Some("leaderboard_games") => saw_membership = true,
                _ => continue,
            }
            let rows = node["Actual Rows"].as_f64().unwrap();
            let removed = node["Rows Removed by Filter"].as_f64().unwrap_or(0.0);
            let loops = node["Actual Loops"].as_f64().unwrap();
            let work = (rows + removed) * loops;
            assert!(
                work <= bound,
                "{} work {work} exceeds {bound} rows; plan: {plan}",
                node["Relation Name"]
            );
        }
        assert!(
            saw_games && saw_membership,
            "missing games or leaderboard_games scan; plan: {plan}"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn entry_games_plan_work_is_bounded_by_the_seat_window(pool: PgPool) {
        let (lb, _) = two_leaderboards(&pool).await;
        let user = owner(&pool, "gh-planner").await;
        let mine = snake(&pool, user, "Mine").await;
        let rival_snake = snake(&pool, user, "Rival").await;
        let my_entry = join(&pool, lb, mine).await;
        let rival = join(&pool, lb, rival_snake).await;
        let season_id: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(my_entry)
        .fetch_one(&pool)
        .await
        .unwrap();

        let mut mine_ids = Vec::new();
        for _ in 0..300 {
            mine_ids.push(league_game(&pool, lb, "finished", &[(my_entry, Some(1))]).await);
        }
        let mut rival_ids = Vec::new();
        for _ in 0..300 {
            rival_ids.push(league_game(&pool, lb, "finished", &[(rival, Some(1))]).await);
        }
        // Stagger deterministically: one shared created_at would make the
        // incremental sort consume the whole tie group.
        sqlx::query(
            "UPDATE games SET created_at = now() - (100 + 10 * rn) * interval '1 second'
             FROM (SELECT game_id, row_number() OVER (ORDER BY game_id) AS rn
                   FROM games WHERE game_id = ANY($1)) t
             WHERE games.game_id = t.game_id",
        )
        .bind(&mine_ids)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE games SET created_at = now() - rn * interval '1 second'
             FROM (SELECT game_id, row_number() OVER (ORDER BY game_id) AS rn
                   FROM games WHERE game_id = ANY($1)) t
             WHERE games.game_id = t.game_id",
        )
        .bind(&rival_ids)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE game_battlesnakes gb SET created_at = g.created_at
             FROM games g WHERE g.game_id = gb.game_id AND gb.game_id = ANY($1)",
        )
        .bind(&mine_ids)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("ANALYZE games, leaderboard_games, game_battlesnakes, leaderboard_entries")
            .execute(&pool)
            .await
            .unwrap();

        let mut tx = pool.begin().await.unwrap();
        for setting in [
            "SET LOCAL enable_seqscan = off",
            "SET LOCAL enable_hashjoin = off",
            "SET LOCAL enable_mergejoin = off",
        ] {
            sqlx::query(setting).execute(&mut *tx).await.unwrap();
        }
        let row = sqlx::query(concat!(
            "EXPLAIN (ANALYZE, FORMAT JSON) ",
            include_str!("entry_games.sql")
        ))
        .bind(lb)
        .bind(season_id)
        .bind(None::<String>)
        .bind(mine)
        .bind(20_i64)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let raw: String = row.try_get_unchecked(0).unwrap();
        let plan: serde_json::Value = serde_json::from_str(&raw).unwrap();
        tx.rollback().await.unwrap();

        assert_games_plan_bounded(&plan, 2.0 * (4.0 * 20.0));
    }
}
