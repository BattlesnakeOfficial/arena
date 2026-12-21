//! Admin-only on-demand game clips (DEV-2886): request an MP4 of a
//! public finished game's turn window, poll its render, download the
//! file. Driven by the `battlesnake games clip` subcommand (and curl).
//!
//! The render can only run in the server process (DB + object store +
//! archive access, job enqueue), so the endpoint is the trigger; the
//! render is async — POST enqueues a job and returns a status / result
//! location. All three routes are gated by [`AdminApiUser`] (an open
//! trigger would be a free minutes-of-CPU DoS). Token auth, not
//! cookies — no CSRF surface, the same posture as `POST /api/tokens`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::game_clips::{self, GameClipRow, WindowRequest};
use crate::routes::auth::AdminApiUser;
use crate::state::AppState;
use crate::video::VideoVariant;

#[derive(Deserialize)]
pub struct CreateGameClipBody {
    /// Arena game id OR legacy Play id (engine_game_id) — resolved by
    /// get_game_row_by_any_id; the response carries the canonical arena id.
    pub game_id: Uuid,
    pub from: Option<i32>,
    pub to: Option<i32>,
    /// Window length in turns; exclusive with `from`.
    pub turns: Option<i32>,
    /// "square" (default) | "vertical".
    pub variant: Option<String>,
    /// Reset a failed row and re-render. A repeat POST on a failed row
    /// WITHOUT this returns the failed status and enqueues nothing.
    #[serde(default)]
    pub retry: bool,
}

/// The status JSON every endpoint returns (snake_case field names, the
/// row's columns; game_id is the canonical arena id).
#[derive(Serialize)]
pub struct GameClipStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    timeline: Option<crate::video::GameClipTimeline>,
    pub game_clip_id: Uuid,
    pub game_id: Uuid,
    pub from_turn: i32,
    pub to_turn: i32,
    pub variant: String,
    pub status: String,
    pub attempts: i32,
    pub byte_size: Option<i32>,
    pub render_ms: Option<i32>,
    pub last_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
    pub rendered_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<GameClipRow> for GameClipStatus {
    fn from(row: GameClipRow) -> Self {
        Self {
            game_clip_id: row.game_clip_id,
            game_id: row.game_id,
            from_turn: row.from_turn,
            to_turn: row.to_turn,
            variant: row.variant,
            status: row.status,
            attempts: row.attempts,
            byte_size: row.byte_size,
            render_ms: row.render_ms,
            last_attempt_at: row.last_attempt_at,
            rendered_at: row.rendered_at,
            timeline: None,
        }
    }
}

async fn status_json(state: &AppState, row: GameClipRow) -> GameClipStatus {
    let timeline=game_clips::timeline_for_clip(state,&row).await.unwrap_or_else(|report|{
        tracing::warn!(game_clip_id=%row.game_clip_id,"Could not reconstruct clip timeline: {report:#}");
        None
    });
    GameClipStatus {
        timeline,
        ..row.into()
    }
}

fn json_status(status: StatusCode, body: serde_json::Value) -> Response {
    (status, Json(body)).into_response()
}

fn error_status(status: StatusCode, message: &str) -> Response {
    json_status(status, serde_json::json!({ "error": message }))
}

/// POST /api/admin/game-clips — the trigger. Idempotent
/// get-or-create: a repeat POST on a pending row re-fetches the status,
/// on a rendered row returns the cache hit, on a failed row returns the
/// failure (unless `retry`). DB errors are 500s; only explicit gates
/// carry 4xx (the arena admin-JSON convention).
pub async fn create(
    State(state): State<AppState>,
    AdminApiUser(_admin): AdminApiUser,
    Json(body): Json<CreateGameClipBody>,
) -> Response {
    let variant = match body.variant.as_deref() {
        None => VideoVariant::Square,
        Some(key) => match VideoVariant::from_key(key) {
            Ok(variant) => variant,
            Err(_) => {
                return error_status(
                    StatusCode::BAD_REQUEST,
                    "variant must be \"square\" or \"vertical\"",
                );
            }
        },
    };
    let window = WindowRequest {
        from: body.from,
        to: body.to,
        turns: body.turns,
    };
    match game_clips::request_game_clip(&state, body.game_id, &window, variant, body.retry).await {
        Ok(game_clips::GameClipRequestOutcome::Row { row, enqueued: _ }) => {
            (StatusCode::OK, Json(status_json(&state, row).await)).into_response()
        }
        Ok(game_clips::GameClipRequestOutcome::UnknownGame) => {
            error_status(StatusCode::NOT_FOUND, "unknown game")
        }
        Ok(game_clips::GameClipRequestOutcome::Unfinished) => {
            error_status(StatusCode::CONFLICT, "game is not finished")
        }
        Ok(game_clips::GameClipRequestOutcome::Hidden) => {
            error_status(StatusCode::FORBIDDEN, "game is not public")
        }
        Ok(game_clips::GameClipRequestOutcome::Frameless) => {
            error_status(StatusCode::CONFLICT, "game has no turns to clip")
        }
        Ok(game_clips::GameClipRequestOutcome::BadWindow(reason)) => {
            error_status(StatusCode::BAD_REQUEST, reason)
        }
        Err(report) => {
            tracing::error!("Failed to request game clip: {report:#}");
            error_status(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// GET /api/admin/game-clips/{id} — the poll.
pub async fn show(
    State(state): State<AppState>,
    AdminApiUser(_admin): AdminApiUser,
    Path(id): Path<Uuid>,
) -> Response {
    match game_clips::get_game_clip_row(&state, id).await {
        Ok(Some(row)) => (StatusCode::OK, Json(status_json(&state, row).await)).into_response(),
        Ok(None) => error_status(StatusCode::NOT_FOUND, "unknown game clip"),
        Err(report) => {
            tracing::error!("Failed to read game clip: {report:#}");
            error_status(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// GET /api/admin/game-clips/{id}/file — the download. Refuses a
/// now-hidden game's cached bytes (the serve-time privacy re-check);
/// a rendered row whose object is missing is a loud 404, not empty 200.
/// A fetch-to-disk path for upload, not browser playback — no Range
/// support (DEV-2870's share-page routes own Safari Range semantics).
pub async fn file(
    State(state): State<AppState>,
    AdminApiUser(_admin): AdminApiUser,
    Path(id): Path<Uuid>,
) -> Response {
    let row = match game_clips::get_game_clip_row(&state, id).await {
        Ok(Some(row)) => row,
        Ok(None) => return error_status(StatusCode::NOT_FOUND, "unknown game clip"),
        Err(report) => {
            tracing::error!("Failed to read game clip: {report:#}");
            return error_status(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    if row.status != "rendered" {
        return json_status(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "clip is not rendered", "status": row.status }),
        );
    }
    let hidden = match crate::routes::achievements::game_is_hidden(&state.db, row.game_id).await {
        Ok(hidden) => hidden,
        Err(report) => {
            // A DB error is a logged 500, not a silent 403 — failing
            // closed on the ANSWER, not on the question failing.
            tracing::error!("Failed to check game visibility for clip file: {report:#}");
            return error_status(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    if hidden {
        return error_status(StatusCode::FORBIDDEN, "game is not public");
    }
    let variant = match VideoVariant::from_key(&row.variant) {
        Ok(variant) => variant,
        Err(_) => return error_status(StatusCode::INTERNAL_SERVER_ERROR, "invalid clip variant"),
    };
    let path = game_clips::game_clip_object_path(
        row.game_id,
        row.from_turn,
        row.to_turn,
        variant,
        row.render_version,
    );
    let fetched = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        state.object_store.get(&path),
    )
    .await;
    let bytes = match fetched {
        Ok(Ok(Some(bytes))) => bytes,
        Ok(Ok(None)) => {
            tracing::error!(%path, "Rendered game clip object missing from bucket");
            return error_status(StatusCode::NOT_FOUND, "clip object is missing");
        }
        Ok(Err(report)) => {
            tracing::error!("Failed to fetch game clip object: {report:#}");
            return error_status(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
        Err(_) => {
            tracing::error!(%path, "Timed out fetching game clip object");
            return error_status(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "video/mp4"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        bytes,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::ObjectStore as _;
    use crate::routes::test_support::{api_app, send_api};
    use sqlx::PgPool;

    use crate::models::api_token::{self, Permission, SnakeAccess};

    /// Server test users: github_id 2134001+ (this module's convention,
    /// clearing clips' 2122403-and-below and DEV-2868/2870's ranges).
    const ADMIN_GH: i64 = 2_134_101;
    const REGULAR_GH: i64 = 2_134_102;

    async fn admin_token(db: &PgPool, user: Uuid) -> String {
        api_token::create_api_token(
            db,
            user,
            "game-clips",
            &[Permission::Admin],
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap()
        .secret
    }

    async fn regular_token(db: &PgPool, user: Uuid) -> String {
        api_token::create_api_token(db, user, "game-clips", &[], SnakeAccess::All, &[])
            .await
            .unwrap()
            .secret
    }

    /// A state whose object store is the given in-memory store (the clips
    /// `clip_state` shape) — the file tests seed objects into it.
    fn state_with_store(
        state: crate::state::AppState,
        store: std::sync::Arc<crate::object_store::InMemoryObjectStore>,
    ) -> crate::state::AppState {
        let mut state = state;
        state.object_store = store;
        state
    }

    async fn game(db: &PgPool, status: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', $1, CASE WHEN $1 = 'finished' THEN NOW() ELSE NULL END) RETURNING game_id",
        )
        .bind(status)
        .fetch_one(db)
        .await
        .unwrap()
    }

    async fn seed_turn(db: &PgPool, game_id: Uuid, turn: i32) {
        sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
            .bind(game_id)
            .bind(turn)
            .bind(serde_json::json!({
                "Turn": turn,
                "Snakes": [{
                    "ID": "s", "Name": "S", "URL": "", "Body": [{"X": 5, "Y": 5}],
                    "Health": 100, "Death": null,
                }],
                "Food": [], "Hazards": [],
            }))
            .execute(db)
            .await
            .unwrap();
    }

    async fn seeded_game(db: &PgPool, turns: i32) -> Uuid {
        let game_id = game(db, "finished").await;
        for turn in 0..turns {
            seed_turn(db, game_id, turn).await;
        }
        game_id
    }

    async fn hide_game(db: &PgPool, game_id: Uuid) {
        let private_lb = crate::models::private_leaderboard::create(
            db,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: format!("Hidden {game_id}"),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        crate::models::leaderboard::create_leaderboard_game(db, private_lb, game_id)
            .await
            .unwrap();
    }

    async fn create(
        app: &axum::Router,
        bearer: &str,
        body: serde_json::Value,
    ) -> (StatusCode, String) {
        send_api(
            app,
            "POST",
            "/api/admin/game-clips",
            Some(bearer),
            Some(body),
        )
        .await
    }

    // ---- C1: the status JSON ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn create_returns_status_json(db: PgPool) {
        let state = crate::state::AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let admin = crate::routes::test_support::create_user(&db, ADMIN_GH, true).await;
        let token = admin_token(&db, admin).await;
        let game_id = seeded_game(&db, 30).await;

        let (status, body) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["status"], "pending");
        assert_eq!(json["variant"], "square");
        assert_eq!(json["game_id"], game_id.to_string());
        assert_eq!(json["from_turn"], 0);
        assert_eq!(json["to_turn"], 29);
        assert!(json["game_clip_id"].is_string());

        // The vertical variant is honored; `retry` is accepted.
        let (status, body) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string(), "variant": "vertical", "retry": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["variant"], "vertical");
    }

    // ---- C1b (PR review round 2): the `turns` limit at its boundary,
    // through the admin POST — the JSON body's `turns` mapping plus the
    // clamp. 150 resolves unchanged; 151 clamps to exactly 150 and hits
    // the same cache-key row. ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn create_turns_limit_is_150_at_the_boundary(db: PgPool) {
        let state = crate::state::AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let admin = crate::routes::test_support::create_user(&db, ADMIN_GH, true).await;
        let token = admin_token(&db, admin).await;
        // 200 turns (0..199): the width, not the game, binds.
        let game_id = seeded_game(&db, 200).await;

        let (status, body) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string(), "turns": 150 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["from_turn"], 50);
        assert_eq!(json["to_turn"], 199);

        // 151 clamps onto the same resolved window — the same row.
        let (status, body) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string(), "turns": 151 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json_151: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json_151["from_turn"], 50);
        assert_eq!(json_151["to_turn"], 199);
        assert_eq!(json_151["game_clip_id"], json["game_clip_id"]);
    }

    // ---- C2: refusals map to status codes ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn create_refusals_map_to_status_codes(db: PgPool) {
        let state = crate::state::AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let admin = crate::routes::test_support::create_user(&db, ADMIN_GH, true).await;
        let token = admin_token(&db, admin).await;

        // Unknown game → 404.
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": Uuid::new_v4().to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Running game → 409.
        let running = game(&db, "running").await;
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": running.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Hidden → 403.
        let hidden = seeded_game(&db, 30).await;
        hide_game(&db, hidden).await;
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": hidden.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Hidden requested by its Play id → 403 (the canonical-id guard
        // at the HTTP boundary).
        let play_id = Uuid::parse_str("00000000-0000-4000-8000-000000000003").unwrap();
        let hidden_play = seeded_game(&db, 30).await;
        sqlx::query("UPDATE games SET engine_game_id = $1 WHERE game_id = $2")
            .bind(play_id.to_string())
            .bind(hidden_play)
            .execute(&db)
            .await
            .unwrap();
        hide_game(&db, hidden_play).await;
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": play_id.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Frameless → 409.
        let frameless = game(&db, "finished").await;
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": frameless.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // from > to → 400.
        let g = seeded_game(&db, 30).await;
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": g.to_string(), "from": 20, "to": 10 }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // from + turns → 400.
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": g.to_string(), "from": 0, "turns": 10 }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // A bad variant → 400.
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": g.to_string(), "variant": "nope" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // A malformed game_id → the Json extractor's own 422.
        let (status, _) =
            create(&app, &token, serde_json::json!({ "game_id": "not-a-uuid" })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // ---- C3: auth gates ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn auth_gates(db: PgPool) {
        let state = crate::state::AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let game_id = seeded_game(&db, 30).await;

        // No bearer → 401.
        let (status, _) = send_api(
            &app,
            "POST",
            "/api/admin/game-clips",
            None,
            Some(serde_json::json!({ "game_id": game_id.to_string() })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // A regular user's token → 403.
        let regular = crate::routes::test_support::create_user(&db, REGULAR_GH, false).await;
        let token = regular_token(&db, regular).await;
        let (status, _) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // A zero-permission ADMIN token → 403 (AdminApiUser requires the
        // admin permission too).
        let admin = crate::routes::test_support::create_user(&db, ADMIN_GH, true).await;
        let zero = regular_token(&db, admin).await;
        let (status, _) = create(
            &app,
            &zero,
            serde_json::json!({ "game_id": game_id.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // The show route gates the same way.
        let id = Uuid::new_v4();
        let (status, _) = send_api(
            &app,
            "GET",
            &format!("/api/admin/game-clips/{id}"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send_api(
            &app,
            "GET",
            &format!("/api/admin/game-clips/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // ---- C4: the show route ----

    async fn poll_clip(app: &axum::Router, token: &str, id: Uuid) -> serde_json::Value {
        let (status, body) = send_api(
            app,
            "GET",
            &format!("/api/admin/game-clips/{id}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn missing_turns_preserve_rendered_clip(db: PgPool) {
        let state = crate::state::AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let admin = crate::routes::test_support::create_user(&db, ADMIN_GH, true).await;
        let token = admin_token(&db, admin).await;
        let game_id = seeded_game(&db, 30).await;

        let (_, body) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string() }),
        )
        .await;
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let clip_id = json["game_clip_id"].as_str().unwrap().to_string();

        let id = Uuid::parse_str(&clip_id).unwrap();
        crate::game_clips::render_game_clip(&state, id)
            .await
            .unwrap();
        let before = poll_clip(&app, &token, id).await;
        assert!(before["timeline"].is_object());
        let deleted = sqlx::query("DELETE FROM turns WHERE game_id = $1")
            .bind(game_id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 30);
        let after = poll_clip(&app, &token, id).await;
        assert_eq!(after["status"], "rendered");
        assert_eq!(after["byte_size"], before["byte_size"]);
        assert!(after.get("timeline").is_none());
        let response = get_file(&app, &token, id).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(bytes.len() as u64, before["byte_size"].as_u64().unwrap());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn show_status(db: PgPool) {
        let state = crate::state::AppState::test_from_pool(db.clone());
        let app = api_app(&state);
        let admin = crate::routes::test_support::create_user(&db, ADMIN_GH, true).await;
        let token = admin_token(&db, admin).await;
        let game_id = seeded_game(&db, 30).await;

        let (status, body) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string() }),
        )
        .await;
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let clip_id = json["game_clip_id"].as_str().unwrap().to_string();

        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "pending");
        assert!(json.get("timeline").is_none());
        // Render it through the pipeline, then show: rendered with
        // byte_size.
        let clip_id = Uuid::parse_str(&clip_id).unwrap();
        let pending = poll_clip(&app, &token, clip_id).await;
        assert_eq!(pending["status"], "pending");
        assert!(pending.get("timeline").is_none());
        crate::game_clips::render_game_clip(&state, clip_id)
            .await
            .unwrap();
        let (status, body) = send_api(
            &app,
            "GET",
            &format!("/api/admin/game-clips/{clip_id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["status"], "rendered");
        assert!(json["byte_size"].as_i64().unwrap() > 0);

        let timeline = &json["timeline"];
        let version = crate::game_clips::GAME_CLIP_RENDER_VERSION;
        assert_eq!(timeline["render_version"], version);
        assert_eq!(timeline["fps"], 30);
        assert_eq!(timeline["turns"].as_array().unwrap().len(), 30);
        assert_eq!(
            timeline["turns"][0],
            serde_json::json!({"turn":0,"start_s":0.0})
        );
        assert_eq!(timeline["eliminations"], serde_json::json!([]));
        assert!(timeline.get("intro_end_s").is_none());
        assert_eq!(timeline["end_card_start_s"], 2.033);
        assert_eq!(timeline["duration_s"], 2.2);
        let (status, body) = create(&app, &token, serde_json::json!({"game_id":game_id})).await;
        assert_eq!(status, StatusCode::OK);
        let cached: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(cached["game_clip_id"], json["game_clip_id"]);
        assert_eq!(cached["status"], "rendered");
        assert_eq!(&cached["timeline"], timeline);
        for (status, v) in [
            ("failed", version),
            ("rendered", version - 1),
            ("rendered", version),
        ] {
            sqlx::query("UPDATE game_clips SET status=$1, render_version=$2 WHERE game_clip_id=$3")
                .bind(status)
                .bind(v)
                .bind(clip_id)
                .execute(&db)
                .await
                .unwrap();
            let row = poll_clip(&app, &token, clip_id).await;
            assert_eq!(row["status"], status);
            assert_eq!(
                row.get("timeline").is_some(),
                status == "rendered" && v == version
            );
        }
        hide_game(&db, game_id).await;
        let hidden = poll_clip(&app, &token, clip_id).await;
        assert_eq!(hidden["status"], "rendered");
        assert!(hidden.get("timeline").is_none());

        // Unknown id → 404.
        let (status, _) = send_api(
            &app,
            "GET",
            &format!("/api/admin/game-clips/{}", Uuid::new_v4()),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // ---- C5: the file route (raw bytes) ----

    /// A one-shot request with a Bearer header, returning the raw
    /// response (send_api is UTF-8-lossy).
    async fn get_file(
        app: &axum::Router,
        bearer: &str,
        clip_id: Uuid,
    ) -> axum::http::Response<axum::body::Body> {
        use tower::ServiceExt as _;
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/api/admin/game-clips/{clip_id}/file"))
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {bearer}"),
            )
            .body(axum::body::Body::empty())
            .unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn file_serves_bytes(db: PgPool) {
        let store = std::sync::Arc::new(crate::object_store::InMemoryObjectStore::default());
        let state = state_with_store(
            crate::state::AppState::test_from_pool(db.clone()),
            store.clone(),
        );
        let app = api_app(&state);
        let admin = crate::routes::test_support::create_user(&db, ADMIN_GH, true).await;
        let token = admin_token(&db, admin).await;
        let game_id = seeded_game(&db, 30).await;

        let (_, body) = create(
            &app,
            &token,
            serde_json::json!({ "game_id": game_id.to_string() }),
        )
        .await;
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let clip_id: Uuid = json["game_clip_id"].as_str().unwrap().parse().unwrap();

        // Pending → 409.
        let response = get_file(&app, &token, clip_id).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // Seed the rendered row + a known object, then serve. The row
        // was created through the API's create() — it lives at the
        // const's version, so the object goes at the const's path.
        let path = crate::game_clips::game_clip_object_path(
            game_id,
            0,
            29,
            VideoVariant::Square,
            crate::game_clips::GAME_CLIP_RENDER_VERSION,
        );
        let known: Vec<u8> = vec![0x00, 0x00, 0x00, 0x1f, b'f', b't', b'y', b'p'];
        store.put(&path, known.clone()).await.unwrap();
        sqlx::query(
            "UPDATE game_clips SET status = 'rendered', byte_size = 8, render_ms = 1, rendered_at = NOW() WHERE game_clip_id = $1",
        )
        .bind(clip_id)
        .execute(&db)
        .await
        .unwrap();

        let response = get_file(&app, &token, clip_id).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "video/mp4"
        );
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "private, max-age=300"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], &known[..]);

        // Unknown id → 404.
        let response = get_file(&app, &token, Uuid::new_v4()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // A rendered row with a missing object → 404 (loud, not empty).
        // The hand-seeded rows use their own windows so their unique
        // keys (game, window, variant, version) never collide with the
        // row the POST created (0-29-square) or with each other — the
        // file path is computed from the row's own columns, so the
        // distinct window only changes the (missing) object's path.
        let missing_row = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO game_clips (game_clip_id, game_id, from_turn, to_turn, variant, render_version, status, byte_size, render_ms, rendered_at)
             VALUES ($1, $2, 1, 29, 'square', 1, 'rendered', 8, 1, NOW())",
        )
        .bind(missing_row)
        .bind(game_id)
        .execute(&db)
        .await
        .unwrap();
        let response = get_file(&app, &token, missing_row).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // A hidden-again game → 403 (the serve-time privacy re-check).
        hide_game(&db, game_id).await;
        let response = get_file(&app, &token, clip_id).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // A failed row → 409.
        let failed_row = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO game_clips (game_clip_id, game_id, from_turn, to_turn, variant, render_version, status)
             VALUES ($1, $2, 2, 29, 'square', 1, 'failed')",
        )
        .bind(failed_row)
        .bind(game_id)
        .execute(&db)
        .await
        .unwrap();
        let response = get_file(&app, &token, failed_row).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
}
