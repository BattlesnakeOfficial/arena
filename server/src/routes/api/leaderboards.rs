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
    /// Live Weng-Lin display score (μ−3σ) — the matchmaking input. Kept by
    /// API contract; the ranking score is `smoothed_score`.
    pub display_score: f64,
    /// The public ranking score the response ranks by (rank field and
    /// array order).
    pub smoothed_score: f64,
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

#[derive(Debug, Serialize)]
pub struct EntryResponse {
    /// The active-season entry; `None` when the league is between seasons
    /// (the snake is registered and plays once the next season starts).
    pub leaderboard_entry_id: Option<Uuid>,
    pub battlesnake_id: Uuid,
    pub display_score: f64,
    pub games_played: i32,
    pub first_place_finishes: i32,
    pub non_first_finishes: i32,
    pub active: bool,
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

    // Fetch per-algorithm scores for only the relevant entries
    let mut algo_maps: Vec<(String, HashMap<Uuid, f64>)> = vec![];
    for algo in state.scoring.algorithms() {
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
                    display_score: e.display_score,
                    smoothed_score: e.smoothed_score,
                    games_played: e.games_played,
                    first_place_finishes: e.first_place_finishes,
                    non_first_finishes: e.non_first_finishes,
                    first_place_rate,
                    scores,
                }
            })
            .collect()
    }

    let ranked_entries = to_ranking_entries(ranked, 1, &algo_maps);
    let placement_entries = to_ranking_entries(placement, 0, &algo_maps);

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
            display_score: entry.as_ref().map_or(0.0, |e| e.display_score),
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

    #[sqlx::test(migrations = "../migrations")]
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

    #[sqlx::test(migrations = "../migrations")]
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

    /// The rankings API ranks by the smoothed score (DEV-3020): order, rank
    /// fields, and the per-algorithm `scores` map follow `smoothed_score`,
    /// while `display_score` keeps carrying the raw live value.
    #[sqlx::test(migrations = "../migrations")]
    async fn rankings_rank_by_smoothed_score(db: PgPool) {
        use crate::models::leaderboard;
        use crate::scoring::{ScoringRegistry, weng_lin::WengLinScoring};

        let mut state = AppState::test_from_pool(db.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        state.scoring = std::sync::Arc::new(scoring);
        let app = api_app(&state);

        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('smoothed-api') RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let user = create_user(&db, 30202, false).await;
        // A: raw 50 but smoothed 30; B: raw 40 but smoothed 35 — the ranked
        // order must follow smoothed (B first), not raw (A first).
        let a = make_snake(&db, user, "smoothed-api-a").await;
        let b = make_snake(&db, user, "smoothed-api-b").await;
        for (snake, display, smoothed) in [(a, 50.0_f64, 30.0_f64), (b, 40.0_f64, 35.0_f64)] {
            let entry = leaderboard::get_or_create_entry(&db, leaderboard_id, snake)
                .await
                .unwrap()
                .expect("live snake joins");
            sqlx::query(
                "UPDATE leaderboard_entries SET games_played = 10, display_score = $2, smoothed_score = $3
                 WHERE leaderboard_entry_id = $1",
            )
            .bind(entry.leaderboard_entry_id)
            .bind(display)
            .bind(smoothed)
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
        // Order and rank fields follow smoothed_score: B (35) above A (30).
        assert_eq!(ranked[0]["snake_name"], "smoothed-api-b");
        assert_eq!(ranked[0]["rank"], 1);
        assert_eq!(ranked[1]["snake_name"], "smoothed-api-a");
        assert_eq!(ranked[1]["rank"], 2);
        // Both numbers are present: smoothed is the ranking score, display
        // keeps the raw live value.
        assert_eq!(ranked[0]["smoothed_score"], 35.0);
        assert_eq!(ranked[0]["display_score"], 40.0);
        assert_eq!(ranked[1]["smoothed_score"], 30.0);
        assert_eq!(ranked[1]["display_score"], 50.0);
        // The per-algorithm scores map carries the smoothed score (it comes
        // from WengLinScoring::get_scores, now smoothed).
        assert_eq!(ranked[0]["scores"]["weng_lin"], 35.0);
        assert_eq!(ranked[1]["scores"]["weng_lin"], 30.0);
    }
}
