use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    jobs::GameRunnerJob,
    models::api_token::Permission,
    models::{
        game::{self, CreateGameWithSnakes, Game, GameBoardSize, GameStatus, GameType},
        game_battlesnake::{self, GameBattlesnakeWithDetails},
        rate_limit, turn,
    },
    routes::auth::ApiUser,
    state::AppState,
};

/// Request body for creating a game
#[derive(Debug, Deserialize)]
pub struct CreateGameRequest {
    /// Snake IDs to include in the game (1-4 required; Solo requires exactly 1)
    pub snakes: Vec<Uuid>,
    /// Board size: "7x7", "11x11", or "19x19" (default: "11x11")
    #[serde(default = "default_board")]
    pub board: String,
    /// Game type: "standard", "royale", "constrictor", "snail", or "solo" (default: "standard")
    #[serde(default = "default_game_type")]
    pub game_type: String,
}

fn default_board() -> String {
    "11x11".to_string()
}

fn default_game_type() -> String {
    "standard".to_string()
}

/// Parse game_type string case-insensitively
fn parse_game_type(s: &str) -> Result<GameType, &'static str> {
    match s.to_lowercase().as_str() {
        "standard" => Ok(GameType::Standard),
        "royale" => Ok(GameType::Royale),
        "constrictor" => Ok(GameType::Constrictor),
        "snail" | "snailmode" | "snail_mode" | "snail mode" => Ok(GameType::SnailMode),
        "solo" => Ok(GameType::Solo),
        _ => Err("Invalid game type. Use standard, royale, constrictor, snail, or solo"),
    }
}

/// Parse board size string
fn parse_board_size(s: &str) -> Result<GameBoardSize, &'static str> {
    match s.to_lowercase().as_str() {
        "7x7" => Ok(GameBoardSize::Small),
        "11x11" => Ok(GameBoardSize::Medium),
        "19x19" => Ok(GameBoardSize::Large),
        _ => Err("Invalid board size. Use 7x7, 11x11, or 19x19"),
    }
}

/// Response for a created game (minimal)
#[derive(Debug, Serialize)]
pub struct CreateGameResponse {
    pub id: Uuid,
    pub status: String,
}

/// Snake info in game responses
#[derive(Debug, Serialize)]
pub struct SnakeInfo {
    pub id: Uuid,
    pub name: String,
}

impl From<&GameBattlesnakeWithDetails> for SnakeInfo {
    fn from(snake: &GameBattlesnakeWithDetails) -> Self {
        Self {
            id: snake.battlesnake_id,
            name: snake.name.clone(),
        }
    }
}

/// Response for game list items (without frames)
#[derive(Debug, Serialize)]
pub struct GameListItem {
    pub id: Uuid,
    pub status: String,
    /// The snake that won outright. `None` until the game finishes, and for a
    /// draw (first place shared by snakes eliminated on the same turn).
    pub winner: Option<Uuid>,
    pub snakes: Vec<SnakeInfo>,
    pub board: String,
    pub game_type: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub enqueued_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Response for full game details (with frames)
#[derive(Debug, Serialize)]
pub struct GameResponse {
    pub id: Uuid,
    pub status: String,
    /// The snake that won outright. `None` until the game finishes, and for a
    /// draw (first place shared by snakes eliminated on the same turn).
    pub winner: Option<Uuid>,
    pub snakes: Vec<SnakeInfo>,
    pub frames: Vec<serde_json::Value>,
    pub board: String,
    pub game_type: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Query parameters for listing games
#[derive(Debug, Deserialize)]
pub struct ListGamesQuery {
    pub snake_id: Option<Uuid>,
    #[serde(default = "default_limit")]
    pub limit: u32,
}

fn default_limit() -> u32 {
    20
}

/// Build a GameListItem from game and battlesnakes
fn build_game_list_item(game: &Game, battlesnakes: &[GameBattlesnakeWithDetails]) -> GameListItem {
    let winner =
        crate::placement::outright_winner(battlesnakes, |b| b.placement).map(|b| b.battlesnake_id);

    let snakes: Vec<SnakeInfo> = battlesnakes.iter().map(SnakeInfo::from).collect();

    GameListItem {
        id: game.game_id,
        status: game.status.as_str().to_string(),
        winner,
        snakes,
        board: game.board_size.as_str().to_string(),
        game_type: game.game_type.as_str().to_string(),
        created_at: game.created_at,
        updated_at: game.updated_at,
        enqueued_at: game.enqueued_at,
    }
}

/// POST /api/games - Create a new game
pub async fn create_game(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
    Json(request): Json<CreateGameRequest>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // Account-wide permission first: unauthorized 403s must not burn the
    // account's game-creation budget. Snake selection is account-wide —
    // any of the user's snakes, whatever the token's access.
    // r[impl oauth.access.account-wide]
    auth.require(Permission::GamesCreate)?;
    if crate::models::user::needs_email_verification(&state.db, auth.user_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check email-verification gate: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create game".to_string(),
            )
        })?
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Verify your email address before creating games.".to_string(),
        ));
    }

    // Rate limit game creation per account (shared with the web flow).
    // The attempt is recorded before the check so concurrent requests see
    // each other, and the returned count includes this attempt — reject
    // when it exceeds the limit.
    let limit = state.config.game_creation_rate_limit;
    let window_minutes = state.config.game_creation_rate_limit_window_minutes;
    let attempts = rate_limit::record_and_count_game_creation_attempts(
        &state.db,
        auth.user_id,
        "api",
        window_minutes,
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to record game creation attempt: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    })?;
    if attempts > limit {
        tracing::warn!(
            event_type = "game_creation_rate_limited",
            user_id = %auth.user_id,
            attempts = attempts,
            limit = limit,
            source = "api",
            "game creation rate limited"
        );
        let window_seconds = i64::from(window_minutes) * 60;
        return Ok((
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, window_seconds.to_string())],
            format!(
                "Rate limit exceeded: max {limit} games per {window_minutes} minutes. Try again later."
            ),
        )
            .into_response());
    }

    // Parse board size
    let board_size =
        parse_board_size(&request.board).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    // Parse game type
    let game_type = parse_game_type(&request.game_type)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    // Validate snake count for this game type (shared with the web flow)
    game::validate_battlesnake_count(&game_type, request.snakes.len())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let snake_count = request.snakes.len();

    // Create the game
    let create_request = CreateGameWithSnakes {
        board_size,
        game_type,
        battlesnake_ids: request.snakes,
    };

    let game = game::create_game_with_snakes_for_user(&state.db, create_request, auth.user_id)
        .await
        .map_err(|e| {
            if e.downcast_ref::<game::EmailVerificationRequired>()
                .is_some()
            {
                return (
                    StatusCode::FORBIDDEN,
                    "Verify your email address before creating games.".to_string(),
                );
            }
            if e.downcast_ref::<game::InaccessibleBattlesnake>().is_some() {
                return (
                    StatusCode::BAD_REQUEST,
                    "Snake not found or not accessible".to_string(),
                );
            }
            tracing::error!("Failed to create game: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create game".to_string(),
            )
        })?;

    // Set enqueued_at timestamp before enqueueing the job
    game::set_game_enqueued_at(&state.db, game.game_id, chrono::Utc::now())
        .await
        .map_err(|e| {
            tracing::error!("Failed to set enqueued_at: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to prepare game".to_string(),
            )
        })?;

    // Enqueue the game runner job
    let job = GameRunnerJob {
        game_id: game.game_id,
    };
    cja::jobs::Job::enqueue(
        job,
        state,
        format!("Game {} created via API", game.game_id),
        None,
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to enqueue game runner job: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to start game".to_string(),
        )
    })?;

    tracing::info!(
        event_type = "game_created",
        game_id = %game.game_id,
        board_size = game.board_size.as_str(),
        game_type = game.game_type.as_str(),
        snake_count = snake_count,
        user_id = %auth.user_id,
        source = "api",
        "game created via API"
    );

    Ok((
        StatusCode::CREATED,
        Json(CreateGameResponse {
            id: game.game_id,
            status: game.status.as_str().to_string(),
        }),
    )
        .into_response())
}

/// GET /api/games - List games
pub async fn list_games(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
    Query(query): Query<ListGamesQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    auth.require(Permission::GamesRead)?;

    let limit = query.limit.min(100) as i64;

    // If filtering by snake_id, validate access first
    if let Some(snake_id) = query.snake_id {
        let accessible = sqlx::query!(
            r#"
            SELECT battlesnake_id
            FROM battlesnakes
            WHERE battlesnake_id = $1
              AND (user_id = $2 OR visibility = 'public')
              AND deleted_at IS NULL
            "#,
            snake_id,
            auth.user_id
        )
        .fetch_optional(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to validate snake: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;

        if accessible.is_none() {
            return Err((
                StatusCode::BAD_REQUEST,
                "Snake not found or not accessible".to_string(),
            ));
        }
    }

    // Build query based on whether we're filtering by snake
    let games: Vec<Game> = if let Some(snake_id) = query.snake_id {
        // Filter by specific snake
        let rows = sqlx::query!(
            r#"
            SELECT DISTINCT g.game_id, g.board_size, g.game_type, g.status, g.enqueued_at, g.created_at, g.updated_at
            FROM games g
            JOIN game_battlesnakes gb ON g.game_id = gb.game_id
            WHERE gb.battlesnake_id = $1
            ORDER BY g.created_at DESC
            LIMIT $2
            "#,
            snake_id,
            limit
        )
        .fetch_all(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to list games: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error".to_string())
        })?;

        rows.into_iter()
            .filter_map(|row| {
                let board_size = GameBoardSize::from_str(&row.board_size).ok()?;
                let game_type = GameType::from_str(&row.game_type).ok()?;
                let status = GameStatus::from_str(&row.status).ok()?;
                Some(Game {
                    game_id: row.game_id,
                    board_size,
                    game_type,
                    status,
                    enqueued_at: row.enqueued_at,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                })
            })
            .collect()
    } else {
        // List games where user has a snake participating
        let rows = sqlx::query!(
            r#"
            SELECT DISTINCT g.game_id, g.board_size, g.game_type, g.status, g.enqueued_at, g.created_at, g.updated_at
            FROM games g
            JOIN game_battlesnakes gb ON g.game_id = gb.game_id
            JOIN battlesnakes b ON gb.battlesnake_id = b.battlesnake_id
            WHERE b.user_id = $1
            ORDER BY g.created_at DESC
            LIMIT $2
            "#,
            auth.user_id,
            limit
        )
        .fetch_all(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to list games: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error".to_string())
        })?;

        rows.into_iter()
            .filter_map(|row| {
                let board_size = GameBoardSize::from_str(&row.board_size).ok()?;
                let game_type = GameType::from_str(&row.game_type).ok()?;
                let status = GameStatus::from_str(&row.status).ok()?;
                Some(Game {
                    game_id: row.game_id,
                    board_size,
                    game_type,
                    status,
                    enqueued_at: row.enqueued_at,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                })
            })
            .collect()
    };

    // Fetch battlesnakes for each game
    let mut response: Vec<GameListItem> = Vec::with_capacity(games.len());
    for game in &games {
        let battlesnakes = game_battlesnake::get_battlesnakes_by_game_id(&state.db, game.game_id)
            .await
            .map_err(|e| {
                tracing::error!(
                    "Failed to get battlesnakes for game {}: {}",
                    game.game_id,
                    e
                );
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_string(),
                )
            })?;
        response.push(build_game_list_item(game, &battlesnakes));
    }

    Ok(Json(response))
}

/// GET /api/games/{id}/details - Show game details with frames
pub async fn show_game(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
    Path(game_id): Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    auth.require(Permission::GamesRead)?;

    // Fetch the game
    let game = game::get_game_by_id(&state.db, game_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to get game: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?
        .ok_or((StatusCode::NOT_FOUND, "Game not found".to_string()))?;

    // Fetch battlesnakes
    let battlesnakes = game_battlesnake::get_battlesnakes_by_game_id(&state.db, game_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to get battlesnakes: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;

    // Fetch all turns
    let turns = turn::get_turns_by_game_id(&state.db, game_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to get turns: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;

    // Extract frames from turns
    let mut frames: Vec<serde_json::Value> =
        turns.into_iter().filter_map(|t| t.frame_data).collect();
    let suppressed =
        crate::moderation::shouts::load_suppressed_set(&state.db, game_id, &game.status).await;
    for frame in &mut frames {
        crate::moderation::shouts::strip_suppressed_shouts(frame, &suppressed);
    }

    let winner =
        crate::placement::outright_winner(&battlesnakes, |b| b.placement).map(|b| b.battlesnake_id);

    let snakes: Vec<SnakeInfo> = battlesnakes.iter().map(SnakeInfo::from).collect();

    Ok(Json(GameResponse {
        id: game.game_id,
        status: game.status.as_str().to_string(),
        winner,
        snakes,
        frames,
        board: game.board_size.as_str().to_string(),
        game_type: game.game_type.as_str().to_string(),
        created_at: game.created_at,
    }))
}

/// Request body for batch game status lookup
#[derive(Debug, Deserialize)]
pub struct BatchGameStatusRequest {
    pub game_ids: Vec<Uuid>,
}

/// Response item for batch game status
#[derive(Debug, Serialize)]
pub struct GameStatusItem {
    pub id: Uuid,
    pub status: String,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub enqueued_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// POST /api/games/status - Batch lookup game statuses
pub async fn batch_game_status(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
    Json(request): Json<BatchGameStatusRequest>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    auth.require(Permission::GamesRead)?;

    if request.game_ids.len() > 500 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Maximum of 500 game IDs allowed per request".to_string(),
        ));
    }

    if request.game_ids.is_empty() {
        return Ok(Json(Vec::<GameStatusItem>::new()));
    }

    let rows = sqlx::query!(
        r#"
        SELECT g.game_id, g.status, g.updated_at, g.enqueued_at, g.created_at
        FROM games g
        WHERE g.game_id = ANY($1)
          AND g.game_id IN (
            SELECT gb.game_id FROM game_battlesnakes gb
            JOIN battlesnakes b ON gb.battlesnake_id = b.battlesnake_id
            WHERE b.user_id = $2
          )
        "#,
        &request.game_ids as &[Uuid],
        auth.user_id
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| {
        tracing::error!("Failed to fetch game statuses: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    })?;

    let items: Vec<GameStatusItem> = rows
        .into_iter()
        .map(|row| GameStatusItem {
            id: row.game_id,
            status: row.status,
            updated_at: row.updated_at,
            enqueued_at: row.enqueued_at,
            created_at: row.created_at,
        })
        .collect();

    Ok(Json(items))
}

// Import FromStr for parsing enums
use std::str::FromStr;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_game_type() {
        // Standard cases
        assert!(matches!(
            parse_game_type("standard"),
            Ok(GameType::Standard)
        ));
        assert!(matches!(
            parse_game_type("Standard"),
            Ok(GameType::Standard)
        ));
        assert!(matches!(
            parse_game_type("STANDARD"),
            Ok(GameType::Standard)
        ));

        // Royale
        assert!(matches!(parse_game_type("royale"), Ok(GameType::Royale)));
        assert!(matches!(parse_game_type("Royale"), Ok(GameType::Royale)));

        // Constrictor
        assert!(matches!(
            parse_game_type("constrictor"),
            Ok(GameType::Constrictor)
        ));

        // Snail mode variants
        assert!(matches!(parse_game_type("snail"), Ok(GameType::SnailMode)));
        assert!(matches!(
            parse_game_type("snailmode"),
            Ok(GameType::SnailMode)
        ));
        assert!(matches!(
            parse_game_type("snail_mode"),
            Ok(GameType::SnailMode)
        ));
        assert!(matches!(
            parse_game_type("Snail Mode"),
            Ok(GameType::SnailMode)
        ));

        // Solo
        assert!(matches!(parse_game_type("solo"), Ok(GameType::Solo)));
        assert!(matches!(parse_game_type("Solo"), Ok(GameType::Solo)));
        assert!(matches!(parse_game_type("SOLO"), Ok(GameType::Solo)));

        // Invalid
        assert!(parse_game_type("invalid").is_err());
    }

    #[test]
    fn test_parse_board_size() {
        assert!(matches!(parse_board_size("7x7"), Ok(GameBoardSize::Small)));
        assert!(matches!(
            parse_board_size("11x11"),
            Ok(GameBoardSize::Medium)
        ));
        assert!(matches!(
            parse_board_size("19x19"),
            Ok(GameBoardSize::Large)
        ));

        // Invalid
        assert!(parse_board_size("10x10").is_err());
        assert!(parse_board_size("invalid").is_err());
    }

    #[test]
    fn test_create_game_request_defaults() {
        let json = r#"{"snakes": ["550e8400-e29b-41d4-a716-446655440000"]}"#;
        let request: CreateGameRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.board, "11x11");
        assert_eq!(request.game_type, "standard");
    }

    #[test]
    fn test_snake_info_serialization() {
        let snake = SnakeInfo {
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            name: "Test Snake".to_string(),
        };

        let json = serde_json::to_string(&snake).unwrap();
        assert!(json.contains("\"id\":"));
        assert!(json.contains("\"name\":\"Test Snake\""));
        assert!(!json.contains("\"url\":"));
    }

    #[test]
    fn test_game_response_serialization() {
        let response = GameResponse {
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            status: "waiting".to_string(),
            winner: None,
            snakes: vec![],
            frames: vec![],
            board: "11x11".to_string(),
            game_type: "Standard".to_string(),
            created_at: chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"status\":\"waiting\""));
        assert!(json.contains("\"board\":\"11x11\""));
        assert!(json.contains("\"game_type\":\"Standard\""));
    }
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    // r[verify oauth.access.account-wide]
    async fn selected_token_creates_game_with_outside_snake(db: PgPool) {
        // games.create is account-wide: a `selected` token may use any of the
        // user's snakes, whatever the selection.
        let state = AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let user = create_user(&db, 9922000, false).await;
        let snake_a = make_snake(&db, user, "game-a").await;
        let snake_b = make_snake(&db, user, "game-b").await;

        let token = create_api_token(
            &db,
            user,
            "selected-games",
            &[Permission::GamesCreate],
            SnakeAccess::Selected,
            &[snake_a],
        )
        .await
        .unwrap();

        let (status, body) = send_api(
            &app,
            "POST",
            "/api/games",
            Some(&token.secret),
            Some(serde_json::json!({ "snakes": [snake_b.to_string()] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {body}");

        // Zero-permission token: 403 before rate limiting.
        let zero = create_api_token(&db, user, "zero", &[], SnakeAccess::All, &[])
            .await
            .unwrap();
        let (status, body) = send_api(
            &app,
            "POST",
            "/api/games",
            Some(&zero.secret),
            Some(serde_json::json!({ "snakes": [snake_b.to_string()] })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, "missing permission: games.create");
        // The unauthorized attempts must not burn the game-creation budget.
        let attempts: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM game_creation_attempts WHERE user_id = $1"#,
            user
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(attempts, 1, "only the authorized create records an attempt");
    }
}
