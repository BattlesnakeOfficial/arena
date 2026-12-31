//! `POST /api/challenges/{slug}/start` — start a solo Challenge run with a
//! scoped token (DEV-2118). Same shared game-creation budget as
//! `POST /api/games`; same own-snakes-only rule as the web surface. The
//! challenge's configured setup is used — board and game type cannot be
//! altered by the request. Unknown and unreleased slugs return the same
//! 404 ("Challenge not found").

use axum::{
    Json,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    customizations::challenges::{ChallengeDef, production_registry},
    models::api_token::Permission,
    routes::auth::{ApiAuth, ApiUser},
    routes::challenges::{StartOutcome, start_challenge_run},
    state::AppState,
};

/// Request body for POST /api/challenges/{slug}/start. Only the snake and
/// (optionally) the tier: the challenge's configured setup is used; board
/// and game type cannot be altered. Unknown JSON fields are ignored.
#[derive(Debug, Deserialize)]
pub struct ChallengeStartRequest {
    /// One of the user's own battlesnakes (ownership is enforced —
    /// another player's public snake is rejected, unlike POST /api/games).
    pub snake: Uuid,
    /// "base" (default when omitted) or "hard".
    #[serde(default)]
    pub tier: Option<String>,
}

/// Response for a started challenge run.
#[derive(Debug, Serialize)]
pub struct ChallengeStartResponse {
    pub id: Uuid,
    pub status: String,
    pub challenge: String,
    pub tier: String,
}

/// POST /api/challenges/{slug}/start — start a solo Challenge run with a
/// scoped token (`games.create`). Rate limited by the shared game-creation
/// budget. Unknown and unreleased slugs return the same 404.
///
/// The handler takes only `State`/`ApiUser`/`Path`/`Json` — never
/// `PageFactory`, `OptionalUser`, or `CurrentUser`: those run
/// `CurrentSession`, which inserts a `sessions` row and sets a session
/// cookie for every cookieless visitor (fine for GET pages, wrong for an
/// API route).
pub async fn start_challenge(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
    Path(slug): Path<String>,
    Json(request): Json<ChallengeStartRequest>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // `now` from the DB clock (see the web handler note in
    // routes/challenges.rs): created_at >= now >= release_at by
    // construction.
    let now = sqlx::query_scalar::<_, DateTime<Utc>>("SELECT NOW()")
        .fetch_one(&state.db)
        .await
        .map_err(|e| {
            tracing::error!(?e, "Failed to read database clock");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;
    start_challenge_response(&state, &auth, production_registry(), now, &slug, request).await
}

/// The API start's full logic, registry + now injectable so tests can
/// pass fixture registries. Takes `&ApiAuth`, not `&ApiUser`: `require`
/// and the `User` deref live on `ApiAuth` (`ApiUser` is a bare tuple
/// newtype with no `Deref`).
pub(crate) async fn start_challenge_response(
    state: &AppState,
    auth: &ApiAuth,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    request: ChallengeStartRequest,
) -> Result<Response, (StatusCode, String)> {
    // Account-wide permission first: unauthorized 403s must not burn the
    // account's game-creation budget. Token `snake_access`/`snake_ids`
    // are not consulted — snake selection is account-wide within the
    // account's own snakes (consistent with POST /api/games); the
    // ownership gate inside the engine is what constrains the snake.
    auth.require(Permission::GamesCreate)?;

    let outcome = start_challenge_run(
        state,
        auth.user_id,
        registry,
        now,
        slug,
        request.tier.as_deref(),
        request.snake,
        "api",
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to start challenge: {e:#}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    })?;

    match outcome {
        // Identical for unreleased and nonexistent slugs.
        StartOutcome::NotFound => Err((StatusCode::NOT_FOUND, "Challenge not found".to_string())),
        StartOutcome::InvalidTier => Err((
            StatusCode::BAD_REQUEST,
            "Invalid tier for this challenge".to_string(),
        )),
        StartOutcome::EmailVerificationRequired => Err((
            StatusCode::FORBIDDEN,
            "Verify your email address before creating games.".to_string(),
        )),
        StartOutcome::SnakeUnavailable => Err((
            StatusCode::BAD_REQUEST,
            "Snake not found or not accessible".to_string(),
        )),
        StartOutcome::RateLimited {
            limit,
            window_minutes,
            ..
        } => {
            // Byte-identical contract to POST /api/games.
            let window_seconds = i64::from(window_minutes) * 60;
            Ok((
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, window_seconds.to_string())],
                format!(
                    "Rate limit exceeded: max {limit} games per {window_minutes} minutes. Try again later."
                ),
            )
                .into_response())
        }
        StartOutcome::Created { game, tier } => {
            tracing::info!(
                event_type = "game_created",
                game_id = %game.game_id,
                board_size = game.board_size.as_str(),
                game_type = game.game_type.as_str(),
                user_id = %auth.user_id,
                source = "api",
                challenge = slug,
                challenge_tier = tier.key(),
                "challenge run created via API"
            );
            Ok((
                StatusCode::CREATED,
                Json(ChallengeStartResponse {
                    id: game.game_id,
                    status: game.status.as_str().to_string(),
                    challenge: slug.to_string(),
                    tier: tier.key().to_string(),
                }),
            )
                .into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::{BTreeSet, HashSet};

    use crate::customizations::challenges::{
        ChallengeCheck, ChallengeReward, ChallengeTierDef, SoloSetup,
    };
    use crate::customizations::release::Release;
    use crate::customizations::{Head, Tail};
    use crate::models::api_token::{SnakeAccess, TokenAuth, create_api_token};
    use crate::models::battlesnake::{CreateBattlesnake, Visibility, create_battlesnake};
    use crate::models::game::GameType;
    use crate::routes::test_support::{api_app, create_user, send_api};

    fn survive_box(release: Release) -> ChallengeDef {
        ChallengeDef {
            slug: "survive_box",
            name: "Survive the Box",
            description: "Survive 500 turns (base) or 2,000 turns (hard) of a 7x7 solo game.",
            reward: Some(ChallengeReward {
                head: Head::Antelope,
                tail: Some(Tail::Antelope),
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Survive 500",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 500 },
            },
            hard: Some(ChallengeTierDef {
                name: "Survive 2,000",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 2000 },
            }),
            release,
        }
    }

    fn starter(release: Release) -> ChallengeDef {
        ChallengeDef {
            slug: "starter_avoid_walls",
            name: "Avoid Walls",
            description: "Survive 100 turns of a 7x7 solo game.",
            reward: None,
            set: Some("starter_ladder"),
            base: ChallengeTierDef {
                name: "Avoid Walls",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 100 },
            },
            hard: None,
            release,
        }
    }

    async fn owned_snake(db: &sqlx::PgPool, owner: Uuid, name: &str) -> Uuid {
        create_battlesnake(
            db,
            owner,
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

    /// Construct an `ApiAuth` token scope for `user_id` with exactly these
    /// permissions — the public constructor (the struct's fields are
    /// private), mirroring what a real Bearer token loads.
    async fn api_auth(db: &sqlx::PgPool, user_id: Uuid, permissions: &[Permission]) -> ApiAuth {
        let user = crate::models::user::get_user_by_id(db, user_id)
            .await
            .unwrap()
            .expect("user");
        ApiAuth::token(
            user,
            TokenAuth {
                token_id: Uuid::new_v4(),
                user_id,
                permissions: permissions.iter().copied().collect::<BTreeSet<_>>(),
                snake_access: SnakeAccess::All,
                snake_ids: HashSet::new(),
                oauth_client_id: None,
                public_grant: None,
            },
        )
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn scoped_token_starts_challenge_and_reads_back(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9922001, false).await;
        let snake = owned_snake(&db, user, "api-challenge").await;
        let registry = [survive_box(Release::LIVE)];
        let auth = api_auth(&db, user, &[Permission::GamesCreate, Permission::GamesRead]).await;

        let response = start_challenge_response(
            &state,
            &auth,
            &registry,
            Utc::now(),
            "survive_box",
            ChallengeStartRequest { snake, tier: None },
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id: Uuid = json["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(json["status"], "waiting");
        assert_eq!(json["challenge"], "survive_box");
        assert_eq!(json["tier"], "base");

        // The game row exists with the 7x7/Solo setup.
        let (board_size, game_type): (String, String) = sqlx::query_as::<_, (String, String)>(
            "SELECT board_size, game_type FROM games WHERE game_id = $1",
        )
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(board_size, "7x7");
        assert_eq!(game_type, GameType::Solo.as_str());

        // Read back through the real router with a games.read token.
        let token = create_api_token(
            &db,
            user,
            "read-back",
            &[Permission::GamesRead],
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap();
        let app = api_app(&state);
        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/games/{id}/details"),
            Some(&token.secret),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let details: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(details["status"], "waiting");
        assert_eq!(details["board"], "7x7");
        assert_eq!(details["game_type"], GameType::Solo.as_str());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn api_start_requires_games_create_before_anything(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9922002, false).await;
        let registry = [survive_box(Release::LIVE)];
        let auth = api_auth(&db, user, &[Permission::GamesRead]).await;

        let response = start_challenge_response(
            &state,
            &auth,
            &registry,
            Utc::now(),
            "survive_box",
            ChallengeStartRequest {
                snake: Uuid::new_v4(),
                tier: None,
            },
        )
        .await;
        let (status, body) = match response {
            Err(rejection) => rejection,
            Ok(response) => panic!("expected 403, got {}", response.status()),
        };
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, "missing permission: games.create");
        // The unauthorized attempt must not burn the game-creation budget.
        let attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM game_creation_attempts WHERE user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(attempts, 0);

        // Route level: a zero-permission token on the real router.
        let app = api_app(&state);
        let zero = create_api_token(&db, user, "zero", &[], SnakeAccess::All, &[])
            .await
            .unwrap();
        let (status, body) = send_api(
            &app,
            "POST",
            "/api/challenges/missing-slug/start",
            Some(&zero.secret),
            Some(serde_json::json!({ "snake": Uuid::new_v4().to_string() })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
        assert!(body.contains("missing permission"), "body: {body}");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn api_start_unreleased_indistinguishable(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9922003, false).await;
        let snake = owned_snake(&db, user, "api-unreleased").await;
        let now = Utc::now();
        let registry = [survive_box(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];
        let auth = api_auth(&db, user, &[Permission::GamesCreate]).await;

        let unreleased = start_challenge_response(
            &state,
            &auth,
            &registry,
            now,
            "survive_box",
            ChallengeStartRequest { snake, tier: None },
        )
        .await;
        let (status, body) = match unreleased {
            Err(rejection) => rejection,
            Ok(response) => panic!("expected 404, got {}", response.status()),
        };
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Challenge not found");

        let unknown = start_challenge_response(
            &state,
            &auth,
            &registry,
            now,
            "not-a-slug",
            ChallengeStartRequest { snake, tier: None },
        )
        .await;
        let (unknown_status, unknown_body) = match unknown {
            Err(rejection) => rejection,
            Ok(response) => panic!("expected 404, got {}", response.status()),
        };
        assert_eq!(unknown_status, StatusCode::NOT_FOUND);
        // Byte-identical body for both.
        assert_eq!(body, unknown_body);

        // With the release past: 201.
        let released = [survive_box(Release::LIVE)];
        let response = start_challenge_response(
            &state,
            &auth,
            &released,
            now + chrono::Duration::hours(2),
            "survive_box",
            ChallengeStartRequest { snake, tier: None },
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn api_start_invalid_tier_and_unavailable_snake(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9922004, false).await;
        let other = create_user(&db, 9922005, false).await;
        let foreign = owned_snake(&db, other, "api-foreign").await;
        let registry = [starter(Release::LIVE)];
        let auth = api_auth(&db, user, &[Permission::GamesCreate]).await;

        // "hard" on a single-tier challenge: 400.
        let response = start_challenge_response(
            &state,
            &auth,
            &registry,
            Utc::now(),
            "starter_avoid_walls",
            ChallengeStartRequest {
                snake: Uuid::new_v4(),
                tier: Some("hard".to_string()),
            },
        )
        .await;
        let (status, body) = match response {
            Err(rejection) => rejection,
            Ok(response) => panic!("expected 400, got {}", response.status()),
        };
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "Invalid tier for this challenge");

        // A foreign PUBLIC snake: 400 (the ownership gate, not the
        // eligibility lock).
        let response = start_challenge_response(
            &state,
            &auth,
            &registry,
            Utc::now(),
            "starter_avoid_walls",
            ChallengeStartRequest {
                snake: foreign,
                tier: None,
            },
        )
        .await;
        let (status, body) = match response {
            Err(rejection) => rejection,
            Ok(response) => panic!("expected 400, got {}", response.status()),
        };
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "Snake not found or not accessible");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn api_start_rate_limited_mirrors_games_contract(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9922006, false).await;
        let snake = owned_snake(&db, user, "api-limited").await;
        let registry = [survive_box(Release::LIVE)];
        let auth = api_auth(&db, user, &[Permission::GamesCreate]).await;

        // Seed 40 attempts (one at -8 min, 39 at -2 min, mixed sources);
        // the engine's own record makes 41.
        sqlx::query(
            "INSERT INTO game_creation_attempts (user_id, source, attempted_at) \
             VALUES ($1, 'api', NOW() - INTERVAL '8 minutes')",
        )
        .bind(user)
        .execute(&db)
        .await
        .unwrap();
        for index in 0..39 {
            sqlx::query(
                "INSERT INTO game_creation_attempts (user_id, source, attempted_at) \
                 VALUES ($1, $2, NOW() - INTERVAL '2 minutes')",
            )
            .bind(user)
            .bind(if index % 2 == 0 { "web" } else { "api" })
            .execute(&db)
            .await
            .unwrap();
        }

        let response = start_challenge_response(
            &state,
            &auth,
            &registry,
            Utc::now(),
            "survive_box",
            ChallengeStartRequest { snake, tier: None },
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "600");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(
            body,
            "Rate limit exceeded: max 40 games per 10 minutes. Try again later."
        );

        // No game was created.
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 0);
    }
}
