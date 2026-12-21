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

/// Seats per arm in the first window, as a multiple of the page limit
/// (the `4 *` in `entry_games.sql`).
const SEAT_WINDOW: i64 = 4;
/// Seats per arm in one extension batch (the literal in `entry_games_extend.sql`).
const EXTEND_CAP: i64 = 500;
/// Hard stop for the extension loop: an error, never wrong data.
const MAX_EXTEND_BATCHES: u32 = 1000;

/// Below every real seat, inside PostgreSQL's timestamptz range (0001-01-01Z;
/// `DateTime::MIN_UTC` is outside it).
fn seat_sentinel_low() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(-62_135_596_800, 0).unwrap_or(chrono::DateTime::UNIX_EPOCH)
}

/// Which statements served one entry-games request — asserted by unit tests;
/// route handlers only log it.
#[derive(Debug, Default, PartialEq, Eq)]
struct EntryFetchTrace {
    live: bool,
    window: bool,
    extends: u32,
}

/// One row of `entry_games.sql` / `entry_games_extend.sql`: the page columns
/// (NULL when the page is empty) plus each arm's walk metadata.
struct EntryWindowRow {
    game_id: Option<Uuid>,
    status: Option<String>,
    board_size: Option<String>,
    game_type: Option<String>,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
    finished_at: Option<chrono::DateTime<chrono::Utc>>,
    linked_at: Option<chrono::DateTime<chrono::Utc>>,
    direct_rows: i64,
    direct_floor: Option<chrono::DateTime<chrono::Utc>>,
    direct_last_id: Option<Uuid>,
    entry_rows: i64,
    entry_floor: Option<chrono::DateTime<chrono::Utc>>,
    entry_last_id: Option<Uuid>,
}

type Seat = (chrono::DateTime<chrono::Utc>, Uuid);

/// Walk state of one seat arm.
#[derive(Clone, Copy)]
struct SeatArm {
    /// Exclusive keyset bound for the next batch; `None` once exhausted.
    cursor: Option<Seat>,
    floor: Option<chrono::DateTime<chrono::Utc>>,
    exhausted: bool,
}

impl SeatArm {
    fn after_walk(
        rows: i64,
        floor: Option<chrono::DateTime<chrono::Utc>>,
        last_id: Option<Uuid>,
        cap: i64,
    ) -> Self {
        match (rows < cap, floor, last_id) {
            (false, Some(floor), Some(id)) => Self {
                cursor: Some((floor, id)),
                floor: Some(floor),
                exhausted: false,
            },
            _ => Self {
                cursor: None,
                floor,
                exhausted: true,
            },
        }
    }

    /// Must the next batch walk this arm? A short page extends every live
    /// arm; a full page only those whose floor is not strictly below the
    /// limit-th game's `linked_at` (an equal floor could hide a tied game
    /// with a smaller game_id, a higher floor a newer qualifying game).
    fn needs_walk(&self, tail: Option<chrono::DateTime<chrono::Utc>>) -> bool {
        if self.exhausted {
            return false;
        }
        match tail {
            None => true,
            Some(tail) => self.floor.is_some_and(|floor| tail <= floor),
        }
    }
}

type LinkedGames = HashMap<Uuid, (GameRow, chrono::DateTime<chrono::Utc>)>;

/// Merge a statement's page rows, keeping the max `linked_at` per game.
fn merge_page(linked: &mut LinkedGames, rows: Vec<EntryWindowRow>) {
    for row in rows {
        let (
            Some(game_id),
            Some(status),
            Some(board_size),
            Some(game_type),
            Some(created_at),
            Some(updated_at),
            Some(linked_at),
        ) = (
            row.game_id,
            row.status,
            row.board_size,
            row.game_type,
            row.created_at,
            row.updated_at,
            row.linked_at,
        )
        else {
            continue;
        };
        linked
            .entry(game_id)
            .and_modify(|(_, seen)| *seen = (*seen).max(linked_at))
            .or_insert((
                GameRow {
                    game_id,
                    status,
                    board_size,
                    game_type,
                    created_at,
                    updated_at,
                    finished_at: row.finished_at,
                },
                linked_at,
            ));
    }
}

/// Game ids ordered by the page contract: `linked_at` DESC, `game_id` ASC.
fn ordered_keys(linked: &LinkedGames) -> Vec<(chrono::DateTime<chrono::Utc>, Uuid)> {
    let mut keys: Vec<_> = linked.iter().map(|(id, (_, at))| (*at, *id)).collect();
    keys.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    keys
}

type WalkMeta = [(i64, Option<chrono::DateTime<chrono::Utc>>, Option<Uuid>); 2];

fn walk_meta(rows: &[EntryWindowRow]) -> WalkMeta {
    rows.first().map_or([(0, None, None); 2], |r| {
        [
            (r.direct_rows, r.direct_floor, r.direct_last_id),
            (r.entry_rows, r.entry_floor, r.entry_last_id),
        ]
    })
}

/// Games for one entry on one leaderboard season, newest seat first.
async fn collect_entry_games(
    state: &AppState,
    leaderboard_id: Uuid,
    season_id: Uuid,
    battlesnake_id: Uuid,
    status: Option<GameStatusFilter>,
    limit: i64,
) -> Result<(Vec<GameRow>, EntryFetchTrace), ApiError> {
    let mut trace = EntryFetchTrace::default();
    let db_err = |e: sqlx::Error| internal("Failed to list leaderboard games", e);

    // Sparse live statuses are served from the small live-game set.
    match status {
        Some(GameStatusFilter::Running) => {
            trace.live = true;
            let rows = sqlx::query_as!(
                GameRow,
                r#"SELECT g.game_id, g.status, g.board_size, g.game_type,
                    g.created_at, g.updated_at, g.finished_at
             FROM games g
             JOIN leaderboard_games lg
               ON lg.game_id = g.game_id
              AND lg.leaderboard_id = $1
              AND lg.season_id = $2
             WHERE g.status = 'running'
               AND EXISTS (
                   SELECT 1
                   FROM game_battlesnakes gb
                   WHERE gb.game_id = g.game_id
                     AND (gb.battlesnake_id = $3
                          OR gb.leaderboard_entry_id IN (
                              SELECT le.leaderboard_entry_id
                              FROM leaderboard_entries le
                              WHERE le.leaderboard_id = $1
                                AND le.season_id = $2
                                AND le.battlesnake_id = $3)))
             ORDER BY g.created_at DESC, g.game_id
             LIMIT $4"#,
                leaderboard_id,
                season_id,
                battlesnake_id,
                limit
            )
            .fetch_all(&state.db)
            .await
            .map_err(db_err)?;
            return Ok((rows, trace));
        }
        Some(GameStatusFilter::Waiting) => {
            trace.live = true;
            let rows = sqlx::query_as!(
                GameRow,
                r#"SELECT g.game_id, g.status, g.board_size, g.game_type,
                    g.created_at, g.updated_at, g.finished_at
             FROM games g
             JOIN leaderboard_games lg
               ON lg.game_id = g.game_id
              AND lg.leaderboard_id = $1
              AND lg.season_id = $2
             WHERE g.status = 'waiting'
               AND EXISTS (
                   SELECT 1
                   FROM game_battlesnakes gb
                   WHERE gb.game_id = g.game_id
                     AND (gb.battlesnake_id = $3
                          OR gb.leaderboard_entry_id IN (
                              SELECT le.leaderboard_entry_id
                              FROM leaderboard_entries le
                              WHERE le.leaderboard_id = $1
                                AND le.season_id = $2
                                AND le.battlesnake_id = $3)))
             ORDER BY g.created_at DESC, g.game_id
             LIMIT $4"#,
                leaderboard_id,
                season_id,
                battlesnake_id,
                limit
            )
            .fetch_all(&state.db)
            .await
            .map_err(db_err)?;
            return Ok((rows, trace));
        }
        Some(GameStatusFilter::Finished) | None => {}
    }

    let status_str = status.map(GameStatusFilter::as_str);
    trace.window = true;
    let rows = sqlx::query_file_as!(
        EntryWindowRow,
        "src/routes/api/entry_games.sql",
        leaderboard_id,
        season_id,
        status_str,
        battlesnake_id,
        limit
    )
    .fetch_all(&state.db)
    .await
    .map_err(db_err)?;

    let window_cap = SEAT_WINDOW * limit;
    let meta = walk_meta(&rows);
    let mut arms = [
        SeatArm::after_walk(meta[0].0, meta[0].1, meta[0].2, window_cap),
        SeatArm::after_walk(meta[1].0, meta[1].1, meta[1].2, window_cap),
    ];
    let mut linked = LinkedGames::new();
    merge_page(&mut linked, rows);

    let page_len = usize::try_from(limit).unwrap_or(usize::MAX);
    loop {
        // Final only when the page is full AND every live arm's floor is
        // strictly below the limit-th game's linked_at; a short page extends
        // every live arm.
        let keys = ordered_keys(&linked);
        let tail = (keys.len() >= page_len)
            .then(|| keys.get(page_len.saturating_sub(1)).map(|k| k.0))
            .flatten();
        let walk = [arms[0].needs_walk(tail), arms[1].needs_walk(tail)];
        if !walk.iter().any(|w| *w) {
            break;
        }
        if trace.extends >= MAX_EXTEND_BATCHES {
            tracing::warn!(
                battlesnake_id = %battlesnake_id,
                extends = trace.extends,
                "entry games extension cap hit; aborting"
            );
            return Err(internal(
                "entry games extension cap",
                cja::color_eyre::eyre::eyre!("too many extension batches"),
            ));
        }
        // Arms not walked bind a cursor below every seat: they return nothing
        // and keep their state.
        let bound = |i: usize| {
            if walk[i] { arms[i].cursor } else { None }
                .unwrap_or((seat_sentinel_low(), Uuid::nil()))
        };
        let (direct, entry) = (bound(0), bound(1));
        let rows = sqlx::query_file_as!(
            EntryWindowRow,
            "src/routes/api/entry_games_extend.sql",
            leaderboard_id,
            season_id,
            status_str,
            battlesnake_id,
            limit,
            direct.0,
            direct.1,
            entry.0,
            entry.1
        )
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;
        trace.extends += 1;
        if trace.extends > 4 {
            tracing::warn!(
                battlesnake_id = %battlesnake_id,
                extends = trace.extends,
                page_len = keys.len(),
                "entry games window needed many extension batches"
            );
        }
        let meta = walk_meta(&rows);
        for i in 0..2 {
            if walk[i] {
                arms[i] = SeatArm::after_walk(meta[i].0, meta[i].1, meta[i].2, EXTEND_CAP);
            }
        }
        merge_page(&mut linked, rows);
    }

    let mut games = Vec::new();
    for (_, id) in ordered_keys(&linked).into_iter().take(page_len) {
        if let Some((game, _)) = linked.remove(&id) {
            games.push(game);
        }
    }
    Ok((games, trace))
}

/// The leaderboard's games in one season, newest first. `battlesnake_id`
/// narrows to games that snake played.
///
/// The per-snake lookup walks the snake's own newest `game_battlesnakes`
/// seats (`collect_entry_games`, `entry_games.sql`): a direct arm
/// (`battlesnake_id`) and an entry arm (`leaderboard_entry_id`, via
/// `leaderboard_entries`), each capped at `4 * limit` league-member seats
/// before any `games` access. #456 replaced the season-wide search with
/// indexed seat lookups, but still probed `games` for every candidate in
/// the snake's history before sorting and limiting the page.
///
/// Keep the arm limits in scalar subqueries. With known limits of 200
/// or 500, PostgreSQL underestimated membership and sorted the entire
/// entry history after probing membership for every seat. Planning the
/// limit as a runtime value favored the ordered seat indexes instead.
///
/// Ordering: each arm walks `(created_at, game_battlesnake_id) DESC`; after
/// `DISTINCT` per game the page is ordered by the game's newest seat time
/// (max across arms) DESC, then `game_id` ASC. Prod seats share their game's
/// transaction `NOW()` (both `created_at` columns default to it and are
/// written in one transaction), so this equals game-time order; fixtures that
/// set seat times independently order by seat time. Known accepted edge: a
/// game holding different seats of the same snake in both arms is ordered by
/// the highest seat the walk observed.
///
/// The status filter runs after the capped walk, so a full page is not final
/// on its own: keyset batches (strictly below each arm's cursor) run until
/// the page is full and every live arm's floor is strictly below the
/// limit-th game's seat time, or both arms are exhausted. `running` and
/// `waiting` are served from the small live-game set by literal-status
/// statements; the league-wide list uses the plain query (`finished`/none) or
/// the same live shape.
async fn fetch_games(
    state: &AppState,
    leaderboard_id: Uuid,
    season_id: Uuid,
    battlesnake_id: Option<Uuid>,
    status: Option<GameStatusFilter>,
    limit: i64,
) -> Result<Vec<LeaderboardGameItem>, ApiError> {
    let games = match (battlesnake_id, status) {
        (None, None | Some(GameStatusFilter::Finished)) => sqlx::query_as!(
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
        .map_err(|e| internal("Failed to list leaderboard games", e))?,
        (None, Some(GameStatusFilter::Running)) => sqlx::query_as!(
            GameRow,
            r#"SELECT g.game_id, g.status, g.board_size, g.game_type,
                    g.created_at, g.updated_at, g.finished_at
             FROM games g
             JOIN leaderboard_games lg
               ON lg.game_id = g.game_id
              AND lg.leaderboard_id = $1
              AND lg.season_id = $2
             WHERE g.status = 'running'
             ORDER BY g.created_at DESC, g.game_id
             LIMIT $3"#,
            leaderboard_id,
            season_id,
            limit
        )
        .fetch_all(&state.db)
        .await
        .map_err(|e| internal("Failed to list leaderboard games", e))?,
        (None, Some(GameStatusFilter::Waiting)) => sqlx::query_as!(
            GameRow,
            r#"SELECT g.game_id, g.status, g.board_size, g.game_type,
                    g.created_at, g.updated_at, g.finished_at
             FROM games g
             JOIN leaderboard_games lg
               ON lg.game_id = g.game_id
              AND lg.leaderboard_id = $1
              AND lg.season_id = $2
             WHERE g.status = 'waiting'
             ORDER BY g.created_at DESC, g.game_id
             LIMIT $3"#,
            leaderboard_id,
            season_id,
            limit
        )
        .fetch_all(&state.db)
        .await
        .map_err(|e| internal("Failed to list leaderboard games", e))?,
        (Some(battlesnake_id), status) => {
            let (games, trace) = collect_entry_games(
                state,
                leaderboard_id,
                season_id,
                battlesnake_id,
                status,
                limit,
            )
            .await?;
            tracing::debug!(
                live = trace.live,
                window = trace.window,
                extends = trace.extends,
                "entry games served"
            );
            games
        }
    };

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

    use super::{EntryFetchTrace, GameStatusFilter, collect_entry_games};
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    /// Place `ids` newest-first: `ids[i]` is created `start + i + 1` seconds
    /// before `base`, and every seat of those games takes the game's time.
    async fn place(pool: &PgPool, ids: &[Uuid], base: chrono::DateTime<chrono::Utc>, start: i64) {
        sqlx::query(
            "UPDATE games SET created_at = $2::timestamptz - (($3::bigint + t.ord) * interval '1 second')
             FROM unnest($1::uuid[]) WITH ORDINALITY AS t(game_id, ord)
             WHERE games.game_id = t.game_id",
        )
        .bind(ids)
        .bind(base)
        .bind(start)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE game_battlesnakes gb SET created_at = g.created_at
             FROM games g WHERE g.game_id = gb.game_id AND gb.game_id = ANY($1)",
        )
        .bind(ids)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn direct_seat(pool: &PgPool, game_id: Uuid, battlesnake_id: Uuid) {
        sqlx::query("INSERT INTO game_battlesnakes (game_id, battlesnake_id) VALUES ($1, $2)")
            .bind(game_id)
            .bind(battlesnake_id)
            .execute(pool)
            .await
            .unwrap();
    }

    struct Fixture {
        lb: Uuid,
        season: Uuid,
        mine: Uuid,
        entry: Uuid,
        rival: Uuid,
    }

    async fn fixture(pool: &PgPool, login: &str) -> Fixture {
        let (lb, _) = two_leaderboards(pool).await;
        let user = owner(pool, login).await;
        let mine = snake(pool, user, "Mine").await;
        let rival_snake = snake(pool, user, "Rival").await;
        let entry = join(pool, lb, mine).await;
        let rival = join(pool, lb, rival_snake).await;
        let season: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(entry)
        .fetch_one(pool)
        .await
        .unwrap();
        Fixture {
            lb,
            season,
            mine,
            entry,
            rival,
        }
    }

    async fn collect(
        pool: &PgPool,
        f: &Fixture,
        status: Option<GameStatusFilter>,
        limit: i64,
    ) -> (Vec<Uuid>, EntryFetchTrace) {
        let state = AppState::test_from_pool(pool.clone());
        let (games, trace) = collect_entry_games(&state, f.lb, f.season, f.mine, status, limit)
            .await
            .unwrap();
        (games.into_iter().map(|g| g.game_id).collect(), trace)
    }

    async fn entry_games_with(pool: &PgPool, f: &Fixture, status: &str, n: usize) -> Vec<Uuid> {
        let mut ids = Vec::new();
        for _ in 0..n {
            ids.push(league_game(pool, f.lb, status, &[(f.entry, Some(1))]).await);
        }
        ids
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_proven_window_serves_the_page_in_one_statement(pool: PgPool) {
        let f = fixture(&pool, "gh-window").await;
        // The entry arm reaches its 80-seat cap with an older seat left.
        let ids = entry_games_with(&pool, &f, "finished", 81).await;
        place(&pool, &ids, chrono::Utc::now(), 0).await;

        let (got, trace) = collect(&pool, &f, None, 20).await;
        assert_eq!(got, ids[..20].to_vec());
        assert_eq!(
            trace,
            EntryFetchTrace {
                live: false,
                window: true,
                extends: 0
            }
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_extends_past_a_tie_at_the_window_floor(pool: PgPool) {
        let f = fixture(&pool, "gh-tied-floor").await;
        let mut ids = entry_games_with(&pool, &f, "finished", 81).await;
        // One seat per game. Matching the IDs makes the descending seat walk
        // leave the smallest game ID (first in page order) for the next batch.
        sqlx::query(
            "UPDATE game_battlesnakes SET created_at = now(), game_battlesnake_id = game_id
             WHERE leaderboard_entry_id = $1",
        )
        .bind(f.entry)
        .execute(&pool)
        .await
        .unwrap();

        let (got, trace) = collect(&pool, &f, None, 20).await;
        ids.sort_unstable();
        assert_eq!(got, ids[..20]);
        assert_eq!(trace.extends, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_status_filter_extends_to_fill_short_page(pool: PgPool) {
        let f = fixture(&pool, "gh-filter").await;
        let mut newest = entry_games_with(&pool, &f, "failed", 45).await;
        newest.extend(entry_games_with(&pool, &f, "waiting", 40).await);
        let finished = entry_games_with(&pool, &f, "finished", 25).await;
        let mut all = newest;
        all.extend(finished.clone());
        place(&pool, &all, chrono::Utc::now(), 0).await;

        let (got, trace) = collect(&pool, &f, Some(GameStatusFilter::Finished), 20).await;
        assert_eq!(got, finished[..20].to_vec());
        assert!(trace.window && !trace.live);
        assert_eq!(trace.extends, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_full_page_extends_when_a_capped_arm_hides_a_newer_game(pool: PgPool) {
        let f = fixture(&pool, "gh-hidden").await;
        let base = chrono::Utc::now();
        let mut failed_direct = Vec::new();
        for _ in 0..85 {
            let g = league_game(&pool, f.lb, "failed", &[]).await;
            direct_seat(&pool, g, f.mine).await;
            failed_direct.push(g);
        }
        let hidden = league_game(&pool, f.lb, "finished", &[]).await;
        direct_seat(&pool, hidden, f.mine).await;
        let entry_games = entry_games_with(&pool, &f, "finished", 25).await;

        place(&pool, &failed_direct, base, 0).await;
        place(&pool, &[hidden], base, 85).await;
        place(&pool, &entry_games, base, 100).await;

        let (got, trace) = collect(&pool, &f, Some(GameStatusFilter::Finished), 20).await;
        let mut expected = vec![hidden];
        expected.extend_from_slice(&entry_games[..19]);
        assert_eq!(got, expected);
        assert_eq!(trace.extends, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_orders_by_seat_time(pool: PgPool) {
        let f = fixture(&pool, "gh-seat-order").await;
        let ids = entry_games_with(&pool, &f, "finished", 4).await;
        let (old_game_new_seat, tie_a, tie_b, new_game_old_seat) = (ids[0], ids[1], ids[2], ids[3]);
        let base = chrono::Utc::now();
        for (game, game_age, seat_age) in [
            (old_game_new_seat, 1000, 10),
            (tie_a, 200, 300),
            (tie_b, 400, 300),
            (new_game_old_seat, 5, 500),
        ] {
            sqlx::query("UPDATE games SET created_at = $2 WHERE game_id = $1")
                .bind(game)
                .bind(base - chrono::Duration::seconds(game_age))
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE game_battlesnakes SET created_at = $2 WHERE game_id = $1")
                .bind(game)
                .bind(base - chrono::Duration::seconds(seat_age))
                .execute(&pool)
                .await
                .unwrap();
        }

        let mut ties = vec![tie_a, tie_b];
        ties.sort();
        let mut expected = vec![old_game_new_seat];
        expected.extend(ties);
        expected.push(new_game_old_seat);
        let (got, _) = collect(&pool, &f, None, 10).await;
        assert_eq!(got, expected);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_empty_page_is_decided_not_retried(pool: PgPool) {
        let f = fixture(&pool, "gh-empty").await;
        let (got, trace) = collect(&pool, &f, None, 20).await;
        assert!(got.is_empty());
        assert_eq!(
            trace,
            EntryFetchTrace {
                live: false,
                window: true,
                extends: 0
            }
        );

        let failed = entry_games_with(&pool, &f, "failed", 85).await;
        place(&pool, &failed, chrono::Utc::now(), 0).await;
        let (got, trace) = collect(&pool, &f, None, 20).await;
        assert!(got.is_empty());
        assert_eq!(trace.extends, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_live_statuses_skip_the_window(pool: PgPool) {
        let f = fixture(&pool, "gh-live-skip").await;
        let running = league_game(&pool, f.lb, "running", &[(f.entry, None)]).await;
        let finished = entry_games_with(&pool, &f, "finished", 85).await;
        let mut all = vec![];
        all.extend(finished);
        all.push(running);
        place(&pool, &all, chrono::Utc::now(), 0).await;

        let (got, trace) = collect(&pool, &f, Some(GameStatusFilter::Running), 20).await;
        assert_eq!(got, vec![running]);
        assert_eq!(
            trace,
            EntryFetchTrace {
                live: true,
                window: false,
                extends: 0
            }
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_statuses_ties_and_membership_are_exact(pool: PgPool) {
        let f = fixture(&pool, "gh-exact").await;
        let (_, other_lb) = two_leaderboards(&pool).await;
        let base = chrono::Utc::now();

        // Two newest eligible games tie on seat time; a duplicated direct seat
        // and a game holding both seat kinds still list once.
        let tie_x = league_game(&pool, f.lb, "finished", &[(f.entry, Some(1))]).await;
        let tie_y = league_game(&pool, f.lb, "finished", &[]).await;
        direct_seat(&pool, tie_y, f.mine).await;
        direct_seat(&pool, tie_y, f.mine).await;
        let both = league_game(&pool, f.lb, "finished", &[(f.entry, Some(2))]).await;
        direct_seat(&pool, both, f.mine).await;
        let older = league_game(&pool, f.lb, "finished", &[(f.entry, Some(1))]).await;
        let running = league_game(&pool, f.lb, "running", &[(f.entry, None)]).await;
        let waiting = league_game(&pool, f.lb, "waiting", &[(f.entry, None)]).await;
        let failed = league_game(&pool, f.lb, "failed", &[(f.entry, None)]).await;
        let foreign_waiting = league_game(&pool, f.lb, "waiting", &[(f.rival, None)]).await;
        let rival_entry_other = {
            let user = owner(&pool, "gh-exact-rival").await;
            let s = snake(&pool, user, "Other").await;
            join(&pool, other_lb, s).await
        };
        let foreign =
            league_game(&pool, other_lb, "finished", &[(rival_entry_other, Some(1))]).await;
        direct_seat(&pool, foreign, f.mine).await;
        let custom = bare_game(&pool, "finished").await;
        direct_seat(&pool, custom, f.mine).await;
        // Same league, a different season.
        sqlx::query(
            "UPDATE leaderboard_seasons SET ends_at = clock_timestamp() + interval '1 day'
             WHERE season_id = $1",
        )
        .bind(f.season)
        .execute(&pool)
        .await
        .unwrap();
        let other_season: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at, ends_at)
             VALUES ($1, 'Later', clock_timestamp() + interval '2 days', NULL)
             RETURNING season_id",
        )
        .bind(f.lb)
        .fetch_one(&pool)
        .await
        .unwrap();
        let mismatched = bare_game(&pool, "finished").await;
        sqlx::query(
            "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id)
             VALUES ($1, $2, $3)",
        )
        .bind(f.lb)
        .bind(mismatched)
        .bind(other_season)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id) VALUES ($1, $2)",
        )
        .bind(mismatched)
        .bind(f.entry)
        .execute(&pool)
        .await
        .unwrap();

        // Newest first: failed/running/waiting/foreign compete above the tie.
        let ordered = [
            failed, running, waiting, foreign, custom, mismatched, tie_x, both, older,
        ];
        place(&pool, &ordered[..6], base, 0).await;
        // tie_x, tie_y and `both` share one seat time.
        for g in [tie_x, tie_y, both] {
            sqlx::query("UPDATE games SET created_at = $2 WHERE game_id = $1")
                .bind(g)
                .bind(base - chrono::Duration::seconds(100))
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE game_battlesnakes SET created_at = $2 WHERE game_id = $1")
                .bind(g)
                .bind(base - chrono::Duration::seconds(100))
                .execute(&pool)
                .await
                .unwrap();
        }
        place(&pool, &[older], base, 200).await;
        place(&pool, &[foreign_waiting], base, 0).await;

        let lb = f.lb;
        let mine = f.mine;
        let mut tied = vec![tie_x, tie_y, both];
        tied.sort();

        let (status, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{mine}/games?status=finished&limit=2"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(ids(&json), tied[..2].to_vec());

        let (_, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{mine}/games?status=finished&limit=10"),
        )
        .await;
        let mut expected = tied.clone();
        expected.push(older);
        assert_eq!(ids(&json), expected);

        let (_, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{mine}/games?status=running"),
        )
        .await;
        assert_eq!(ids(&json), vec![running]);

        let (_, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{mine}/games?status=waiting"),
        )
        .await;
        assert_eq!(ids(&json), vec![waiting]);
        assert!(!ids(&json).contains(&foreign_waiting));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_live_statuses_find_games_buried_under_newer_finished_games(pool: PgPool) {
        let f = fixture(&pool, "gh-buried").await;
        let running = league_game(&pool, f.lb, "running", &[(f.entry, None)]).await;
        let finished = entry_games_with(&pool, &f, "finished", 85).await;
        let base = chrono::Utc::now();
        place(&pool, &finished, base, 0).await;
        place(&pool, &[running], base, 1000).await;

        let (lb, mine) = (f.lb, f.mine);
        let (status, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{mine}/games?status=running&limit=20"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(ids(&json), vec![running]);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn league_games_live_statuses_list_only_this_leagues_live_games(pool: PgPool) {
        let f = fixture(&pool, "gh-league-live").await;
        let (_, other_lb) = two_leaderboards(&pool).await;
        let running = league_game(&pool, f.lb, "running", &[(f.entry, None)]).await;
        let waiting = league_game(&pool, f.lb, "waiting", &[(f.entry, None)]).await;
        let other_user = owner(&pool, "gh-league-live-other").await;
        let other_snake = snake(&pool, other_user, "Other").await;
        let other_entry = join(&pool, other_lb, other_snake).await;
        league_game(&pool, other_lb, "running", &[(other_entry, None)]).await;
        let custom = bare_game(&pool, "running").await;
        direct_seat(&pool, custom, f.mine).await;
        league_game(&pool, f.lb, "finished", &[(f.entry, Some(1))]).await;

        let lb = f.lb;
        let (_, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/games?status=running"),
        )
        .await;
        assert_eq!(ids(&json), vec![running]);
        let (_, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/games?status=waiting"),
        )
        .await;
        assert_eq!(ids(&json), vec![waiting]);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_games_waiting_via_direct_seat_is_listed(pool: PgPool) {
        let f = fixture(&pool, "gh-direct-wait").await;
        let direct = league_game(&pool, f.lb, "waiting", &[]).await;
        direct_seat(&pool, direct, f.mine).await;
        league_game(&pool, f.lb, "waiting", &[(f.rival, None)]).await;

        let (lb, mine) = (f.lb, f.mine);
        let (_, json) = get_json(
            &pool,
            &format!("/api/leaderboards/{lb}/entries/{mine}/games?status=waiting"),
        )
        .await;
        assert_eq!(ids(&json), vec![direct]);
    }
}
