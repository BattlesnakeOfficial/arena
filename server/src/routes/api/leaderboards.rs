use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::scoring::weng_lin::WENG_LIN_KEY;
use crate::{
    models::api_token::Permission,
    models::{
        battlesnake,
        leaderboard::{self, MIN_GAMES_FOR_RANKING},
        leaderboard_registration,
        leaderboard_season::{self, SeasonLookup},
        private_leaderboard,
    },
    routes::auth::ApiUser,
    state::AppState,
};

#[derive(Debug, Serialize)]
pub struct LeaderboardResponse {
    pub id: Uuid,
    pub name: String,
    pub game_type: String,
    pub board_size: String,
    pub match_size: i32,
    pub active: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
pub struct RankingEntry {
    pub rank: usize,
    pub battlesnake_id: Uuid,
    /// `null` when the snake is soft-deleted (tombstone on frozen standings).
    pub snake_name: Option<String>,
    /// Owner's GitHub login (stable identifier, the `/users/{login}` key).
    /// `null` when the snake is soft-deleted.
    pub owner: Option<String>,
    /// Owner's public name: display name when set, else the GitHub login.
    /// `null` when the snake is soft-deleted.
    pub owner_name: Option<String>,
    /// The snake is soft-deleted: identity fields above are null, but the
    /// row and its rank stay (ended-season standings only).
    pub deleted: bool,
    /// Kept by API contract: the same value as `public_score`.
    pub display_score: f64,
    /// Ranking score, μ−3σ used for ranking and matchmaking.
    pub public_score: f64,
    pub games_played: i32,
    pub first_place_finishes: i32,
    pub non_first_finishes: i32,
    pub first_place_rate: f64,
    pub scores: HashMap<String, f64>,
}

#[derive(Debug, Serialize)]
pub struct RankingsResponse {
    pub leaderboard_id: Uuid,
    pub leaderboard_name: String,
    pub min_games: i32,
    pub ranked: Vec<RankingEntry>,
    pub placement: Vec<RankingEntry>,
}

#[derive(Debug, Deserialize)]
pub struct OptInRequest {
    pub battlesnake_id: Uuid,
    /// Required to join a private leaderboard you aren't a member of yet.
    #[serde(default)]
    pub invite_code: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RankingsQuery {
    #[serde(default)]
    pub sort: leaderboard::LeaderboardSort,
    /// `?season=<season_id>`; absent = the same default season as the page.
    #[serde(default)]
    pub season: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
pub struct EntryRatingsQuery {
    /// `?season=<season_id>`; absent = the same default season as the page.
    #[serde(default)]
    pub season: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct EntryResponse {
    /// The active-season entry; `None` when the league is between seasons
    /// (the snake is registered and plays once the next season starts).
    pub leaderboard_entry_id: Option<Uuid>,
    pub battlesnake_id: Uuid,
    /// The entry's public score (μ−3σ used for ranking and matchmaking); 0
    /// without an entry.
    pub display_score: f64,
    pub games_played: i32,
    pub first_place_finishes: i32,
    pub non_first_finishes: i32,
    pub active: bool,
}

/// One point of an entry's rating trajectory (one rated game).
#[derive(Debug, Serialize)]
pub struct EntryRatingPoint {
    /// The linked leaderboard game's `created_at`, RFC 3339 UTC — the same
    /// serde format as `created_at` elsewhere in this API.
    pub game_created_at: chrono::DateTime<chrono::Utc>,
    /// Kept by API contract: the same value as `public_score`.
    pub display_score: f64,
    /// Public μ−3σ after this game. The latest matches rankings[].public_score.
    pub public_score: f64,
}

#[derive(Debug, Serialize)]
pub struct EntryRatingsResponse {
    pub leaderboard_id: Uuid,
    pub season_id: Uuid,
    pub battlesnake_id: Uuid,
    /// Rating application order — the same order as the entry page chart.
    pub points: Vec<EntryRatingPoint>,
}

/// GET /api/leaderboards
pub async fn list_leaderboards(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let leaderboards = leaderboard::get_public_leaderboards(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to list leaderboards: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;
    let active_season_ids = leaderboard_season::leaderboards_with_active_season(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch active seasons: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;

    let response: Vec<LeaderboardResponse> = leaderboards
        .into_iter()
        .map(|lb| LeaderboardResponse {
            id: lb.leaderboard_id,
            name: lb.name,
            game_type: lb.game_type,
            board_size: lb.board_size,
            match_size: lb.match_size,
            // Live = not admin-paused and inside a season.
            active: lb.disabled_at.is_none() && active_season_ids.contains(&lb.leaderboard_id),
            created_at: lb.created_at,
        })
        .collect();

    Ok(Json(response))
}

/// GET /api/leaderboards/:id/rankings
pub async fn get_rankings(
    State(state): State<AppState>,
    Path(leaderboard_id): Path<Uuid>,
    Query(query): Query<RankingsQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let lb = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch leaderboard: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?
        .ok_or((StatusCode::NOT_FOUND, "Leaderboard not found".to_string()))?;

    let lookup = leaderboard_season::select_season(&state.db, leaderboard_id, query.season)
        .await
        .map_err(|e| {
            tracing::error!("Failed to select leaderboard season: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;
    let SeasonLookup::Found(selection) = lookup else {
        return Err((StatusCode::NOT_FOUND, "Season not found".to_string()));
    };

    // Only future seasons: nothing to rank yet.
    let (ranked, placement) = if let Some(info) = selection.selected {
        let season_id = info.season.season_id;
        let ranked =
            leaderboard::get_ranked_entries(&state.db, leaderboard_id, season_id, query.sort)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to fetch ranked entries: {}", e);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Internal server error".to_string(),
                    )
                })?;

        let placement = leaderboard::get_placement_entries(&state.db, leaderboard_id, season_id)
            .await
            .map_err(|e| {
                tracing::error!("Failed to fetch placement entries: {}", e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_string(),
                )
            })?;
        (ranked, placement)
    } else {
        (vec![], vec![])
    };

    // Collect entry IDs from both ranked and placement entries for scoring lookups
    let entry_ids: Vec<Uuid> = ranked
        .iter()
        .chain(placement.iter())
        .map(|e| e.leaderboard_entry_id)
        .collect();

    // Fetch per-algorithm scores for only the relevant entries. Weng-Lin is
    // the public score already on each ranked/placement row — the row that
    // established the ordering — so it is never re-read: a rating commit
    // between two reads could otherwise give one response two public scores.
    let mut algo_maps: Vec<(String, HashMap<Uuid, f64>)> = vec![];
    let mut weng_lin = false;
    for algo in state.scoring.algorithms() {
        if algo.key() == WENG_LIN_KEY {
            weng_lin = true;
            continue;
        }
        let scores = algo.get_scores(&state.db, &entry_ids).await.map_err(|e| {
            tracing::error!("Failed to fetch {} scores: {}", algo.key(), e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;
        let map: HashMap<Uuid, f64> = scores
            .into_iter()
            .map(|s| (s.leaderboard_entry_id, s.score))
            .collect();
        algo_maps.push((algo.key().to_string(), map));
    }

    fn to_ranking_entries(
        entries: Vec<leaderboard::RankedEntry>,
        start_rank: usize,
        algo_maps: &[(String, HashMap<Uuid, f64>)],
        weng_lin: bool,
    ) -> Vec<RankingEntry> {
        entries
            .into_iter()
            .enumerate()
            .map(|(i, e)| {
                let first_place_rate = if e.games_played > 0 {
                    e.first_place_finishes as f64 / e.games_played as f64
                } else {
                    0.0
                };
                let mut scores = HashMap::new();
                if weng_lin {
                    scores.insert(WENG_LIN_KEY.to_string(), e.public_score);
                }
                for (key, map) in algo_maps {
                    if let Some(&score) = map.get(&e.leaderboard_entry_id) {
                        scores.insert(key.clone(), score);
                    }
                }
                RankingEntry {
                    rank: start_rank + i,
                    battlesnake_id: e.battlesnake_id,
                    snake_name: e.snake_name,
                    owner: e.owner_login,
                    owner_name: e.owner_name,
                    deleted: e.deleted,
                    display_score: e.public_score,
                    public_score: e.public_score,
                    games_played: e.games_played,
                    first_place_finishes: e.first_place_finishes,
                    non_first_finishes: e.non_first_finishes,
                    first_place_rate,
                    scores,
                }
            })
            .collect()
    }

    let ranked_entries = to_ranking_entries(ranked, 1, &algo_maps, weng_lin);
    let placement_entries = to_ranking_entries(placement, 0, &algo_maps, weng_lin);

    Ok(Json(RankingsResponse {
        leaderboard_id: lb.leaderboard_id,
        leaderboard_name: lb.name,
        min_games: MIN_GAMES_FOR_RANKING,
        ranked: ranked_entries,
        placement: placement_entries,
    }))
}

/// POST /api/leaderboards/:id/entries — opt-in a snake
pub async fn create_entry(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
    Path(leaderboard_id): Path<Uuid>,
    Json(request): Json<OptInRequest>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // Competition permission before any fetch: a permission failure must be
    // visible even against a random leaderboard id.
    auth.require_snake(request.battlesnake_id, Permission::SnakeCompete)?;

    // Native accounts must verify their email before joining a ladder
    // (DEV-2852): the API opt-in twin of the web gate.
    if crate::models::user::needs_email_verification(&state.db, auth.user_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check email-verification gate: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Verify your email address before joining a ladder.".to_string(),
        ));
    }

    // Verify leaderboard exists and is active
    let lb = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch leaderboard: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?
        .ok_or((StatusCode::NOT_FOUND, "Leaderboard not found".to_string()))?;

    if lb.disabled_at.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Leaderboard is not active".to_string(),
        ));
    }

    // Verify snake belongs to user
    let snake = battlesnake::get_battlesnake_by_id(&state.db, request.battlesnake_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch battlesnake: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?
        .ok_or((StatusCode::NOT_FOUND, "Battlesnake not found".to_string()))?;

    if snake.user_id != auth.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "You don't own this battlesnake".to_string(),
        ));
    }

    if snake.retired_at.is_some() {
        return Err((
            StatusCode::CONFLICT,
            "Battlesnake is retired; unretire it before joining.".to_string(),
        ));
    }

    let allowed = private_leaderboard::join_allowed(
        &state.db,
        &lb,
        auth.user_id,
        request.invite_code.as_deref(),
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to check invite code: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    })?;
    if !allowed {
        return Err((
            StatusCode::FORBIDDEN,
            "A valid invite_code is required to join this leaderboard".to_string(),
        ));
    }

    let internal = |context: &'static str| {
        move |e: cja::color_eyre::Report| {
            tracing::error!("{context}: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        }
    };
    let registration = leaderboard_registration::get_or_create_registration(
        &state.db,
        leaderboard_id,
        request.battlesnake_id,
    )
    .await
    .map_err(internal("Failed to create registration"))?;
    let Some(registration) = registration else {
        let retired = battlesnake::get_battlesnake_by_id(&state.db, request.battlesnake_id)
            .await
            .map_err(internal("Failed to recheck battlesnake"))?
            .is_some_and(|snake| snake.user_id == auth.user_id && snake.retired_at.is_some());
        return Err(if retired {
            (
                StatusCode::CONFLICT,
                "Battlesnake is retired; unretire it before joining.".to_string(),
            )
        } else {
            (StatusCode::NOT_FOUND, "Battlesnake not found".to_string())
        });
    };

    // The active season's entry, created lazily (with its scoring rows).
    // `None` during a gap between seasons: the join still succeeded.
    let entry = leaderboard::ensure_snake_season_entry(
        &state.db,
        &state.scoring,
        leaderboard_id,
        request.battlesnake_id,
    )
    .await
    .map_err(internal("Failed to create season entry"))?;

    Ok((
        StatusCode::CREATED,
        Json(EntryResponse {
            leaderboard_entry_id: entry.as_ref().map(|e| e.leaderboard_entry_id),
            battlesnake_id: registration.battlesnake_id,
            display_score: entry.as_ref().map_or(0.0, |e| e.public_score),
            games_played: entry.as_ref().map_or(0, |e| e.games_played),
            first_place_finishes: entry.as_ref().map_or(0, |e| e.first_place_finishes),
            non_first_finishes: entry.as_ref().map_or(0, |e| e.non_first_finishes),
            active: registration.disabled_at.is_none(),
        }),
    ))
}

/// DELETE /api/leaderboards/:id/entries/:battlesnake_id — opt-out (pause)
pub async fn delete_entry(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
    Path((leaderboard_id, battlesnake_id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // Competition permission before the snake fetch.
    auth.require_snake(battlesnake_id, Permission::SnakeCompete)?;

    // Verify snake belongs to user
    let snake = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch battlesnake: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?
        .ok_or((StatusCode::NOT_FOUND, "Battlesnake not found".to_string()))?;

    if snake.user_id != auth.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "You don't own this battlesnake".to_string(),
        ));
    }

    leaderboard_registration::get_registration(&state.db, leaderboard_id, battlesnake_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch registration: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?
        .ok_or((
            StatusCode::NOT_FOUND,
            "Snake is not in this leaderboard".to_string(),
        ))?;

    leaderboard_registration::set_registration_disabled(
        &state.db,
        leaderboard_id,
        battlesnake_id,
        Some(chrono::Utc::now()),
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to pause registration: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    })?;

    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/leaderboards/:id/entries/:battlesnake_id/ratings — an entry's
/// rating trajectory: the same data the web entry page charts. Unauthenticated;
/// `?season=` defaults to the same season as the rankings. A soft-deleted
/// snake's entry is 410 Gone here, matching the entry page.
pub async fn get_entry_ratings(
    State(state): State<AppState>,
    Path((leaderboard_id, battlesnake_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<EntryRatingsQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let internal = |context: &'static str| {
        move |e: cja::color_eyre::Report| {
            tracing::error!("{context}: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        }
    };

    let lb = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .map_err(internal("Failed to fetch leaderboard"))?
        .ok_or((StatusCode::NOT_FOUND, "Leaderboard not found".to_string()))?;

    let lookup = leaderboard_season::select_season(&state.db, leaderboard_id, query.season)
        .await
        .map_err(internal("Failed to select leaderboard season"))?;
    let SeasonLookup::Found(selection) = lookup else {
        return Err((StatusCode::NOT_FOUND, "Season not found".to_string()));
    };

    // Only future seasons: no entry can exist yet.
    let Some(info) = selection.selected else {
        return Err((StatusCode::NOT_FOUND, "Entry not found".to_string()));
    };
    let season_id = info.season.season_id;

    // Non-locking lookup: a FOR UPDATE here would write a tuple lock (WAL on
    // Neon) per unauthenticated request and could wait behind an in-flight
    // rating transaction on this entry. `select_season` guarantees the season
    // belongs to this leaderboard, and the
    // `leaderboard_entries_season_league_fk` FK guarantees the entry does too.
    let entry = leaderboard::get_entry_by_season_snake(&state.db, season_id, battlesnake_id)
        .await
        .map_err(internal("Failed to fetch season leaderboard entry"))?
        .ok_or((StatusCode::NOT_FOUND, "Entry not found".to_string()))?;

    // The entry's FK guarantees the snake row exists; `get_battlesnake_by_id`
    // filtering `deleted_at IS NULL` returning None means it is soft-deleted.
    // The web entry page renders that as 410 Gone with no chart — match it.
    battlesnake::get_battlesnake_by_id(&state.db, entry.battlesnake_id)
        .await
        .map_err(internal("Failed to fetch battlesnake"))?
        .ok_or((StatusCode::GONE, "Battlesnake deleted".to_string()))?;

    let rating_points =
        leaderboard::get_rating_history_for_entry(&state.db, entry.leaderboard_entry_id)
            .await
            .map_err(internal("Failed to fetch rating history"))?;

    let points = rating_points
        .into_iter()
        .map(|p| EntryRatingPoint {
            game_created_at: p.game_created_at,
            display_score: p.public_score_after,
            public_score: p.public_score_after,
        })
        .collect();

    Ok(Json(EntryRatingsResponse {
        leaderboard_id: lb.leaderboard_id,
        season_id,
        battlesnake_id,
        points,
    }))
}

#[cfg(test)]
mod scoped_token_tests {
    use crate::models::api_token::{Permission, SnakeAccess, create_api_token};
    use crate::models::battlesnake::{CreateBattlesnake, Visibility, create_battlesnake};
    use crate::routes::test_support::{api_app, create_user, send_api};
    use crate::state::AppState;
    use axum::http::StatusCode;
    use sqlx::PgPool;
    use uuid::Uuid;

    async fn make_snake(db: &PgPool, user: Uuid, name: &str) -> Uuid {
        create_battlesnake(
            db,
            user,
            CreateBattlesnake {
                name: name.to_string(),
                url: format!("https://{name}.example"),
                visibility: Visibility::Public,
                engine_region: Default::default(),
            },
        )
        .await
        .unwrap()
        .battlesnake_id
    }

    use crate::models::leaderboard::{MIN_GAMES_FOR_RANKING as MIN, get_or_create_entry};
    use serde_json::{Value, json};

    async fn board(db: &PgPool) -> Uuid {
        sqlx::query_scalar("INSERT INTO leaderboards(name) VALUES ($1) RETURNING leaderboard_id")
            .bind(Uuid::new_v4().to_string())
            .fetch_one(db)
            .await
            .unwrap()
    }

    async fn enroll(db: &PgPool, board: Uuid, snake: Uuid, games: i32, score: f64) {
        let entry = get_or_create_entry(db, board, snake)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE leaderboard_entries SET games_played=$2, public_sigma=0, public_mu=$3, display_score=200-$3::float8 WHERE leaderboard_entry_id=$1")
        .bind(entry.leaderboard_entry_id).bind(games).bind(score).execute(db).await.unwrap();
    }

    async fn get_json(app: &axum::Router, path: &str, token: Option<&str>) -> Value {
        let (status, body) = send_api(app, "GET", path, token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn standings(app: &axum::Router, token: &str) -> Value {
        let groups = get_json(app, "/api/snakes/standings", Some(token)).await;
        for group in groups.as_array().unwrap() {
            for item in group["standings"].as_array().unwrap() {
                assert!(item.get("score").is_some());
                assert!(item.get("leaderboard_entry_id").is_some());
                assert!(item.get("smoothed_score").is_none() && item.get("public_score").is_none());
                assert!(item["leaderboard"].get("invite_code").is_none());
            }
        }
        groups
    }

    async fn entry_id(db: &PgPool, board: Uuid, snake: Uuid) -> Uuid {
        sqlx::query_scalar(
            "SELECT leaderboard_entry_id FROM leaderboard_entries
             WHERE leaderboard_id=$1 AND battlesnake_id=$2",
        )
        .bind(board)
        .bind(snake)
        .fetch_one(db)
        .await
        .unwrap()
    }

    fn standing(groups: &Value, snake: Uuid, board: Uuid) -> &Value {
        let group = groups
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["battlesnake_id"] == json!(snake))
            .unwrap();
        group["standings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["leaderboard"]["id"] == json!(board))
            .unwrap()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn standings_full_population_and_cutoff(db: PgPool) {
        use crate::scoring::{ScoringRegistry, weng_lin::WengLinScoring};
        let mut state = AppState::test_from_pool(db.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        state.scoring = std::sync::Arc::new(scoring);
        let app = api_app(&state);
        let owner = create_user(&db, 30203, false).await;
        let other = create_user(&db, 30204, false).await;
        let target = make_snake(&db, owner, "target").await;
        let empty = make_snake(&db, owner, "empty").await;
        let token = create_api_token(
            &db,
            owner,
            "owner",
            &[Permission::SnakesRead],
            SnakeAccess::Selected,
            &[empty],
        )
        .await
        .unwrap();
        let ladder = board(&db).await;
        let placements = board(&db).await;
        enroll(&db, ladder, target, MIN, 3.5).await;
        enroll(&db, placements, target, 1, 7.5).await;
        let mut peers = Vec::new();
        for i in 0..150 {
            let id = make_snake(&db, other, &format!("peer-{i}")).await;
            enroll(&db, ladder, id, MIN, 180.0 - f64::from(i)).await;
            if i < 101 {
                enroll(&db, placements, id, MIN - 1, 8.0).await;
            }
            peers.push(id);
        }
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at=now() WHERE battlesnake_id=$1",
        )
        .bind(peers[149])
        .execute(&db)
        .await
        .unwrap();
        let groups = standings(&app, &token.secret).await;
        assert_eq!(groups.as_array().unwrap().len(), 2);
        assert!(
            groups
                .as_array()
                .unwrap()
                .contains(&json!({"battlesnake_id":empty,"standings":[]}))
        );
        let ranked = standing(&groups, target, ladder);
        assert_eq!(ranked["status"], "ranked");
        assert_eq!(ranked["rank"], 150);
        assert_eq!(ranked["games_played"], MIN);
        assert_eq!(ranked["score"], 3.5);
        assert!(ranked.get("min_games").is_none());
        let placement = standing(&groups, target, placements);
        assert_eq!(placement["status"], "placement");
        assert_eq!(placement["score"], 7.5);
        assert_eq!(placement["games_played"], 1);
        assert_eq!(placement["min_games"], MIN);
        assert!(placement.get("rank").is_none());
        let ranked_entry = entry_id(&db, ladder, target).await;
        let placement_entry = entry_id(&db, placements, target).await;
        assert_eq!(ranked["leaderboard_entry_id"], json!(ranked_entry));
        assert_eq!(placement["leaderboard_entry_id"], json!(placement_entry));
        assert_ne!(ranked_entry, placement_entry);
        let capped = get_json(
            &app,
            &format!("/api/leaderboards/{placements}/rankings"),
            None,
        )
        .await;
        let list = capped["placement"].as_array().unwrap();
        assert_eq!(list.len(), 100);
        assert!(list.iter().all(|s| s["battlesnake_id"] != json!(target)));

        let token = create_api_token(
            &db,
            other,
            "other",
            &[Permission::SnakesRead],
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap();
        let path = format!("/api/leaderboards/{ladder}/rankings");
        let public = get_json(&app, &path, None).await;
        let list = public["ranked"].as_array().unwrap();
        assert_eq!(list.len(), 100);
        let groups = standings(&app, &token.secret).await;
        let peer = list
            .iter()
            .find(|s| s["battlesnake_id"] == json!(peers[50]))
            .unwrap();
        assert_eq!(peer["rank"], 51);
        assert_eq!(standing(&groups, peers[50], ladder)["rank"], peer["rank"]);

        enroll(&db, ladder, peers[100], MIN, 81.0).await;
        let tied = standings(&app, &token.secret).await;
        // Equal public scores break ties by ascending entry UUID everywhere.
        let by_entry: Vec<Uuid> = sqlx::query_scalar(
            "SELECT battlesnake_id FROM leaderboard_entries
             WHERE leaderboard_id=$1 AND battlesnake_id=ANY($2) ORDER BY leaderboard_entry_id",
        )
        .bind(ladder)
        .bind(vec![peers[99], peers[100]])
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(standing(&tied, by_entry[0], ladder)["rank"], 100);
        assert_eq!(standing(&tied, by_entry[1], ladder)["rank"], 101);
        let public = get_json(&app, &path, None).await;
        let list = public["ranked"].as_array().unwrap();
        assert_eq!(list.len(), 100);
        let ties: Vec<_> = list.iter().filter(|s| s["public_score"] == 81.0).collect();
        assert_eq!(ties.len(), 1);
        assert_eq!(ties[0]["rank"], 100);
        assert_eq!(ties[0]["battlesnake_id"], json!(by_entry[0]));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn standings_pauses_and_missing_measurements(db: PgPool) {
        let app = api_app(&AppState::test_from_pool(db.clone()));
        let owner = create_user(&db, 30205, false).await;
        let token = create_api_token(
            &db,
            owner,
            "owner",
            &[Permission::SnakesRead],
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(standings(&app, &token.secret).await, json!([]));
        let retired = make_snake(&db, owner, "retired").await;
        let low = make_snake(&db, owner, "low").await;
        let deleted = make_snake(&db, owner, "deleted").await;
        let ladder = board(&db).await;
        enroll(&db, ladder, retired, MIN, 19.5).await;
        enroll(&db, ladder, low, MIN - 1, 15.5).await;
        enroll(&db, ladder, deleted, MIN, 23.0).await;
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at=now() WHERE leaderboard_id=$1",
        )
        .bind(ladder)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE battlesnakes SET retired_at=now() WHERE battlesnake_id=$1")
            .bind(retired)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE battlesnakes SET deleted_at=now() WHERE battlesnake_id=$1")
            .bind(deleted)
            .execute(&db)
            .await
            .unwrap();

        let live = standings(&app, &token.secret).await;
        for id in [retired, low] {
            let item = standing(&live, id, ladder);
            assert_eq!(item["leaderboard"]["active"], true);
            assert_eq!(item["status"], "paused");
            assert_eq!(
                item["leaderboard_entry_id"],
                json!(entry_id(&db, ladder, id).await)
            );
            assert!(item.get("rank").is_none());
            assert!(item.get("min_games").is_none());
        }

        sqlx::query("UPDATE leaderboards SET disabled_at=now() WHERE leaderboard_id=$1")
            .bind(ladder)
            .execute(&db)
            .await
            .unwrap();
        let before = standings(&app, &token.secret).await;
        assert_eq!(before.as_array().unwrap().len(), 2);
        let boards = get_json(&app, "/api/leaderboards", None).await;
        let listed = boards
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == json!(ladder))
            .unwrap();
        assert_eq!(listed["active"], false);
        for id in [retired, low] {
            let item = standing(&before, id, ladder);
            assert_eq!(item["status"], "paused");
            assert!(item.get("rank").is_none() && item.get("min_games").is_none());
            assert_eq!(item["leaderboard"]["active"], listed["active"]);
            assert_eq!(item["leaderboard"]["is_public"], true);
        }
        let prior = standing(&before, retired, ladder);
        assert_eq!(prior["score"], 19.5);
        assert_eq!(prior["games_played"], MIN);
        assert!(prior["season_id"].is_string());
        sqlx::query("UPDATE leaderboard_seasons SET starts_at=now()-interval '2 days',ends_at=now()-interval '1 day' WHERE leaderboard_id=$1").bind(ladder).execute(&db).await.unwrap();
        sqlx::query("UPDATE leaderboards SET disabled_at=NULL WHERE leaderboard_id=$1")
            .bind(ladder)
            .execute(&db)
            .await
            .unwrap();
        let future = board(&db).await;
        let missing = board(&db).await;
        for id in [future, missing] {
            sqlx::query("INSERT INTO leaderboard_registrations(leaderboard_id,battlesnake_id) VALUES($1,$2)").bind(id).bind(low).execute(&db).await.unwrap();
        }
        sqlx::query("UPDATE leaderboard_seasons SET starts_at=now()+interval '1 day' WHERE leaderboard_id=$1").bind(future).execute(&db).await.unwrap();
        sqlx::query("UPDATE leaderboards SET visibility='private', invite_code='secret' WHERE leaderboard_id=$1").bind(missing).execute(&db).await.unwrap();
        let after = standings(&app, &token.secret).await;
        let frozen = standing(&after, retired, ladder);
        assert_eq!(frozen["season_id"], prior["season_id"]);
        assert_eq!(frozen["rank"], 2);
        assert_eq!(frozen["score"], 19.5);
        assert_eq!(frozen["leaderboard"]["active"], false);
        assert_eq!(standing(&after, low, ladder)["status"], "placement");
        for id in [future, missing] {
            let item = standing(&after, low, id);
            assert_eq!(item["status"], "placement");
            assert_eq!(item["games_played"], 0);
            assert!(item["score"].is_null());
            assert!(item["leaderboard_entry_id"].is_null());
            assert_eq!(item["season_id"].is_string(), id == missing);
            assert_eq!(item["leaderboard"]["is_public"], id == future);
            assert_eq!(item["leaderboard"]["active"], id == missing);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn compete_permission_gates_join_and_leave(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let user = create_user(&db, 9922100, false).await;
        let inside = make_snake(&db, user, "compete-in").await;
        let outside = make_snake(&db, user, "compete-out").await;
        let random_lb = Uuid::new_v4();

        // Zero-permission: 403 naming snake.compete, even against a random
        // leaderboard id (permission check precedes the leaderboard fetch).
        let zero = create_api_token(&db, user, "zero", &[], SnakeAccess::All, &[])
            .await
            .unwrap();
        let (status, body) = send_api(
            &app,
            "POST",
            &format!("/api/leaderboards/{random_lb}/entries"),
            Some(&zero.secret),
            Some(serde_json::json!({"battlesnake_id": inside.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, "missing permission: snake.compete");

        // Selected token, snake outside its selection: not-in-access 403.
        let token = create_api_token(
            &db,
            user,
            "selected-compete",
            &[Permission::SnakeCompete],
            SnakeAccess::Selected,
            &[inside],
        )
        .await
        .unwrap();
        let (status, body) = send_api(
            &app,
            "POST",
            &format!("/api/leaderboards/{random_lb}/entries"),
            Some(&token.secret),
            Some(serde_json::json!({"battlesnake_id": outside.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            format!("battlesnake {outside} is not in this token's access")
        );

        // In selection with the permission: passes auth (random leaderboard
        // → 404 from the fetch, which is a pass for the auth gate).
        let (status, _body) = send_api(
            &app,
            "POST",
            &format!("/api/leaderboards/{random_lb}/entries"),
            Some(&token.secret),
            Some(serde_json::json!({"battlesnake_id": inside.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // DELETE with the same shape.
        let (status, body) = send_api(
            &app,
            "DELETE",
            &format!("/api/leaderboards/{random_lb}/entries/{outside}"),
            Some(&token.secret),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            format!("battlesnake {outside} is not in this token's access")
        );
        let (status, _body) = send_api(
            &app,
            "DELETE",
            &format!("/api/leaderboards/{random_lb}/entries/{inside}"),
            Some(&token.secret),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retired_snake_join_returns_conflict_and_unretired_join_succeeds(db: PgPool) {
        use crate::models::battlesnake;
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let user = create_user(&db, 262030, false).await;
        let snake = make_snake(&db, user, "api-retired").await;
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let token = create_api_token(
            &db,
            user,
            "retirement",
            &[Permission::SnakeCompete],
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap();
        battlesnake::retire_battlesnake(&db, snake, user)
            .await
            .unwrap();
        let path = format!("/api/leaderboards/{leaderboard_id}/entries");
        let body = Some(serde_json::json!({ "battlesnake_id": snake }));
        let (status, message) =
            send_api(&app, "POST", &path, Some(&token.secret), body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            message,
            "Battlesnake is retired; unretire it before joining."
        );
        let missing = Uuid::new_v4();
        let (status, message) = send_api(
            &app,
            "POST",
            &path,
            Some(&token.secret),
            Some(serde_json::json!({ "battlesnake_id": missing })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(message, "Battlesnake not found");
        battlesnake::unretire_battlesnake(&db, snake, user)
            .await
            .unwrap();
        let (status, _) = send_api(&app, "POST", &path, Some(&token.secret), body).await;
        assert_eq!(status, StatusCode::CREATED);
    }

    /// A Weng-Lin algorithm that disagrees with the public columns on every
    /// read, so a response that reads it shows 777.7.
    struct DisagreeingWengLin;

    #[async_trait::async_trait]
    impl crate::scoring::ScoringAlgorithm for DisagreeingWengLin {
        fn key(&self) -> &'static str {
            crate::scoring::weng_lin::WENG_LIN_KEY
        }
        fn display_name(&self) -> &'static str {
            "Weng-Lin"
        }
        fn score_column_name(&self) -> &'static str {
            "Rating"
        }
        async fn initialize_entry(&self, _pool: &PgPool, _id: Uuid) -> cja::Result<()> {
            Ok(())
        }
        async fn process_game_result(
            &self,
            _conn: &mut sqlx::PgConnection,
            _event: &crate::scoring::GameResultEvent,
        ) -> cja::Result<bool> {
            Ok(true)
        }
        async fn get_scores(
            &self,
            _pool: &PgPool,
            ids: &[Uuid],
        ) -> cja::Result<Vec<crate::scoring::EntryScore>> {
            Ok(ids
                .iter()
                .map(|&id| crate::scoring::EntryScore {
                    leaderboard_entry_id: id,
                    score: 777.7,
                    details: vec![],
                })
                .collect())
        }
        async fn get_entry_score(
            &self,
            pool: &PgPool,
            id: Uuid,
        ) -> cja::Result<Option<crate::scoring::EntryScore>> {
            Ok(self.get_scores(pool, &[id]).await?.pop())
        }
    }

    /// The rankings API ranks by the public score: order, rank fields,
    /// `display_score` and the `scores.weng_lin` entry all repeat the
    /// ordering row's `public_score` — one public score per response, even
    /// when the registered Weng-Lin algorithm reports something else and
    /// the legacy live column disagrees.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rankings_rank_by_public_score(db: PgPool) {
        use crate::models::leaderboard;
        use crate::scoring::ScoringRegistry;

        let mut state = AppState::test_from_pool(db.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(DisagreeingWengLin));
        state.scoring = std::sync::Arc::new(scoring);
        let app = api_app(&state);

        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('public-api') RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let user = create_user(&db, 30202, false).await;
        // A: raw 50 but public 30; B: raw 40 but public 35 — the ranked
        // order must follow public (B first), not raw (A first).
        let a = make_snake(&db, user, "public-api-a").await;
        let b = make_snake(&db, user, "public-api-b").await;
        for (snake, display, public) in [(a, 50.0_f64, 30.0_f64), (b, 40.0_f64, 35.0_f64)] {
            let entry = leaderboard::get_or_create_entry(&db, leaderboard_id, snake)
                .await
                .unwrap()
                .expect("live snake joins");
            sqlx::query(
                "UPDATE leaderboard_entries SET games_played = 10, display_score = $2, public_sigma = 0, public_mu = $3
                 WHERE leaderboard_entry_id = $1",
            )
            .bind(entry.leaderboard_entry_id)
            .bind(display)
            .bind(public)
            .execute(&db)
            .await
            .unwrap();
        }

        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/leaderboards/{leaderboard_id}/rankings"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ranked = json["ranked"].as_array().unwrap();
        assert_eq!(ranked.len(), 2);
        // Order and rank fields follow public_score: B (35) above A (30).
        assert_eq!(ranked[0]["snake_name"], "public-api-b");
        assert_eq!(ranked[0]["rank"], 1);
        assert_eq!(ranked[1]["snake_name"], "public-api-a");
        assert_eq!(ranked[1]["rank"], 2);
        // Every number is the public score, never the live 40/50 column
        // or the algorithm's 777.7.
        assert_eq!(ranked[0]["public_score"], 35.0);
        assert_eq!(ranked[1]["public_score"], 30.0);
        assert!(!body.contains("777.7"), "{body}");
        for row in ranked {
            assert_eq!(row["display_score"], row["public_score"]);
            assert_eq!(row["scores"]["weng_lin"], row["public_score"]);
            assert!(row.get("smoothed_score").is_none());
        }
    }
}

#[cfg(test)]
mod entry_ratings_tests {
    use crate::models::battlesnake::{
        CreateBattlesnake, DeleteBattlesnakeOutcome, Visibility, create_battlesnake,
        delete_battlesnake,
    };
    use crate::models::leaderboard;
    use crate::routes::test_support::{api_app, create_user, send_api};
    use crate::state::AppState;
    use axum::http::StatusCode;
    use sqlx::PgPool;
    use uuid::Uuid;

    async fn make_snake(db: &PgPool, user: Uuid, name: &str) -> Uuid {
        create_battlesnake(
            db,
            user,
            CreateBattlesnake {
                name: name.to_string(),
                url: format!("https://{name}.example"),
                visibility: Visibility::Public,
                engine_region: Default::default(),
            },
        )
        .await
        .unwrap()
        .battlesnake_id
    }

    async fn season_id_of(db: &PgPool, entry_id: Uuid) -> Uuid {
        sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .fetch_one(db)
        .await
        .unwrap()
    }

    /// One finished game + linked result for `entry_id` at `created_at` with
    /// public score `mu − 1` after it (public σ 0, a complete public pair).
    async fn seed_game_result(
        db: &PgPool,
        leaderboard_id: Uuid,
        season_id: Uuid,
        entry_id: Uuid,
        created_at: &str,
        mu: f64,
    ) {
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'Standard', 'finished') RETURNING game_id",
        )
        .fetch_one(db)
        .await
        .unwrap();
        let leaderboard_game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
             VALUES ($1, $2, $3, $4::timestamptz) RETURNING leaderboard_game_id",
        )
        .bind(leaderboard_id)
        .bind(game_id)
        .bind(season_id)
        .bind(created_at)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO leaderboard_game_results
                 (leaderboard_game_id, leaderboard_entry_id, placement,
                  mu_before, mu_after, sigma_before, sigma_after, display_score_change,
                  created_at, public_sequence, public_score_after,
                  public_mu_before, public_sigma_before, public_mu_after, public_sigma_after)
             VALUES ($1, $2, 1, $3, $3, 0.0, 0.0, 0.0, $4::timestamptz, (SELECT count(*) + 1 FROM leaderboard_game_results WHERE leaderboard_entry_id = $2), $3 - 1.0,
                     $3 - 1.0, 0.0, $3 - 1.0, 0.0)",
        )
        .bind(leaderboard_game_id)
        .bind(entry_id)
        .bind(mu)
        .bind(created_at)
        .execute(db)
        .await
        .unwrap();
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_ratings_returns_trajectory_in_application_order(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let user = create_user(&db, 9922110, false).await;
        let snake = make_snake(&db, user, "ratings-traj").await;
        let entry = leaderboard::get_or_create_entry(&db, leaderboard_id, snake)
            .await
            .unwrap()
            .expect("live snake joins");
        let season_id = season_id_of(&db, entry.leaderboard_entry_id).await;
        for (created_at, mu) in [
            ("2026-12-01 00:00:00+00", 10.0),
            ("2026-12-12 00:00:00+00", 20.0),
            ("2026-12-11 00:00:00+00", 30.0),
        ] {
            seed_game_result(
                &db,
                leaderboard_id,
                season_id,
                entry.leaderboard_entry_id,
                created_at,
                mu,
            )
            .await;
        }

        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/leaderboards/{leaderboard_id}/entries/{snake}/ratings"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            json["leaderboard_id"].as_str().unwrap(),
            leaderboard_id.to_string()
        );
        assert_eq!(json["season_id"].as_str().unwrap(), season_id.to_string());
        assert_eq!(json["battlesnake_id"].as_str().unwrap(), snake.to_string());
        assert!(json.get("smoothed_window_days").is_none());
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 3);
        let expected = [
            ("2026-12-01T00:00:00Z", 9.0),
            ("2026-12-12T00:00:00Z", 19.0),
            ("2026-12-11T00:00:00Z", 29.0),
        ];
        for (point, (game_created_at, public_score)) in points.iter().zip(expected) {
            assert_eq!(point["game_created_at"].as_str().unwrap(), game_created_at);
            assert_eq!(point["public_score"], public_score);
            // The alias repeats the public score, never the live column.
            assert_eq!(point["display_score"], point["public_score"]);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_ratings_selects_past_season_via_query_param(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('ratings-past') RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let user = create_user(&db, 9922111, false).await;
        let snake = make_snake(&db, user, "ratings-past").await;
        let entry = leaderboard::get_or_create_entry(&db, leaderboard_id, snake)
            .await
            .unwrap()
            .expect("live snake joins");
        let season_id = season_id_of(&db, entry.leaderboard_entry_id).await;
        // Explicit past created_at values: the season is about to be
        // backdated past the games.
        seed_game_result(
            &db,
            leaderboard_id,
            season_id,
            entry.leaderboard_entry_id,
            "2026-12-01 00:00:00+00",
            10.0,
        )
        .await;
        seed_game_result(
            &db,
            leaderboard_id,
            season_id,
            entry.leaderboard_entry_id,
            "2026-12-02 00:00:00+00",
            20.0,
        )
        .await;
        // The Preseason ends (backdate starts_at too, or the ends_at >
        // starts_at CHECK rejects it) and a new season starts: the default
        // selection becomes the new season, where this snake has no entry.
        sqlx::query(
            "UPDATE leaderboard_seasons
             SET starts_at = clock_timestamp() - interval '30 days',
                 ends_at = clock_timestamp() - interval '1 day'
             WHERE leaderboard_id = $1",
        )
        .bind(leaderboard_id)
        .execute(&db)
        .await
        .unwrap();
        // The new season's id is unused; `query` + `execute` avoids the
        // type-inference dead end an unbound `query_scalar` hits (E0283).
        sqlx::query(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at)
             VALUES ($1, 'Season 1', clock_timestamp())",
        )
        .bind(leaderboard_id)
        .execute(&db)
        .await
        .unwrap();

        let (status, body) = send_api(
            &app,
            "GET",
            &format!(
                "/api/leaderboards/{leaderboard_id}/entries/{snake}/ratings?season={season_id}"
            ),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["season_id"].as_str().unwrap(), season_id.to_string());
        assert_eq!(json["points"].as_array().unwrap().len(), 2);

        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/leaderboards/{leaderboard_id}/entries/{snake}/ratings"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Entry not found");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_ratings_404s_for_unknown_leaderboard_season_and_entry(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let user = create_user(&db, 9922112, false).await;
        let never_joined = make_snake(&db, user, "ratings-never-joined").await;
        // Two fresh ladders: A's season requested on B is "foreign".
        let ladder_a: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('ratings-404-a') RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let ladder_b: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('ratings-404-b') RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let season_a: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1",
        )
        .bind(ladder_a)
        .fetch_one(&db)
        .await
        .unwrap();

        let (status, body) = send_api(
            &app,
            "GET",
            &format!(
                "/api/leaderboards/{}/entries/{never_joined}/ratings",
                Uuid::new_v4()
            ),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Leaderboard not found");

        let (status, body) = send_api(
            &app,
            "GET",
            &format!(
                "/api/leaderboards/{leaderboard_id}/entries/{never_joined}/ratings?season={}",
                Uuid::new_v4()
            ),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Season not found");

        let (status, body) = send_api(
            &app,
            "GET",
            &format!(
                "/api/leaderboards/{ladder_b}/entries/{never_joined}/ratings?season={season_a}"
            ),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Season not found");

        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/leaderboards/{leaderboard_id}/entries/{never_joined}/ratings"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Entry not found");
        let (status, body) = send_api(
            &app,
            "GET",
            &format!(
                "/api/leaderboards/{leaderboard_id}/entries/{}/ratings",
                Uuid::new_v4()
            ),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Entry not found");
        // A malformed ?season= is an axum Query rejection: 400, the same
        // treatment get_rankings gives a bad sort value. The body is the
        // framework's rejection text, so only the status is asserted.
        let (status, _body) = send_api(
            &app,
            "GET",
            &format!(
                "/api/leaderboards/{leaderboard_id}/entries/{never_joined}/ratings?season=not-a-uuid"
            ),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_ratings_empty_points_for_zero_game_entry(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let user = create_user(&db, 9922113, false).await;
        let snake = make_snake(&db, user, "ratings-empty").await;
        let entry = leaderboard::get_or_create_entry(&db, leaderboard_id, snake)
            .await
            .unwrap()
            .expect("live snake joins");
        let season_id = season_id_of(&db, entry.leaderboard_entry_id).await;

        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/leaderboards/{leaderboard_id}/entries/{snake}/ratings"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(json["points"].as_array().unwrap().is_empty());
        assert_eq!(
            json["leaderboard_id"].as_str().unwrap(),
            leaderboard_id.to_string()
        );
        assert_eq!(json["season_id"].as_str().unwrap(), season_id.to_string());
        assert_eq!(json["battlesnake_id"].as_str().unwrap(), snake.to_string());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_ratings_410s_for_deleted_snakes_entry(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('ratings-gone') RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let user = create_user(&db, 9922114, false).await;
        let snake = make_snake(&db, user, "ratings-gone").await;
        let entry = leaderboard::get_or_create_entry(&db, leaderboard_id, snake)
            .await
            .unwrap()
            .expect("live snake joins");
        let season_id = season_id_of(&db, entry.leaderboard_entry_id).await;
        // History exists, but must be withheld once the snake is deleted.
        seed_game_result(
            &db,
            leaderboard_id,
            season_id,
            entry.leaderboard_entry_id,
            "2026-12-01 00:00:00+00",
            10.0,
        )
        .await;
        // The Preseason ends (backdated) with no successor: the default
        // selection becomes the ended Preseason — the entry's own season.
        sqlx::query(
            "UPDATE leaderboard_seasons
             SET starts_at = clock_timestamp() - interval '30 days',
                 ends_at = clock_timestamp() - interval '1 day'
             WHERE leaderboard_id = $1",
        )
        .bind(leaderboard_id)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(
            delete_battlesnake(&db, snake, user).await.unwrap(),
            DeleteBattlesnakeOutcome::Deleted
        );

        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/leaderboards/{leaderboard_id}/entries/{snake}/ratings"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body, "Battlesnake deleted");
    }
}
