use color_eyre::eyre::Context as _;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::game_progress::{Phase, phase};

#[cfg(test)]
mod storage_tests;

/// A turn in a game with its frame data
#[derive(Debug, Serialize, Deserialize, FromRow)]
pub struct Turn {
    pub turn_id: Uuid,
    pub game_id: Uuid,
    pub turn_number: i32,
    pub frame_data: Option<serde_json::Value>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Get all turns for a game, ordered by turn number.
///
/// The websocket replay moved to chunked keyset loads
/// (`get_turn_frames_after`, DEV-2989); this remains the full pull for
/// the token-authed details endpoint and tests.
pub async fn get_turns_by_game_id(pool: &PgPool, game_id: Uuid) -> cja::Result<Vec<Turn>> {
    let turns = sqlx::query_as::<_, Turn>(
        r#"
        SELECT
            turn_id,
            game_id,
            turn_number,
            frame_data,
            created_at
        FROM turns
        WHERE game_id = $1
        ORDER BY turn_number ASC
        "#,
    )
    .bind(game_id)
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch turns from database")?;

    Ok(turns)
}

/// Get a page of turns (with frame data) for a game, ordered by turn number.
///
/// Used by the engine-compatible frames API. Games can have up to ~5000
/// turns, so the limit MUST always be applied in SQL — never load all turns
/// unbounded. Turns without frame data are filtered out in SQL so that
/// `offset` indexes stably into the sequence of renderable frames (a short
/// page signals "no more frames" to clients like the GIF exporter).
pub async fn get_turn_frames_page(
    pool: &PgPool,
    game_id: Uuid,
    offset: i64,
    limit: i64,
) -> cja::Result<Vec<Turn>> {
    let turns = sqlx::query_as::<_, Turn>(
        r#"
        SELECT
            turn_id,
            game_id,
            turn_number,
            frame_data,
            created_at
        FROM turns
        WHERE game_id = $1 AND frame_data IS NOT NULL
        ORDER BY turn_number ASC
        OFFSET $2
        LIMIT $3
        "#,
    )
    .bind(game_id)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch turn frames page from database")?;

    Ok(turns)
}

/// Keyset page of renderable frames strictly after `after_turn`, ascending
/// — the websocket replay's chunked DB load (DEV-2989). Same row selection
/// as `get_turn_frames_page` (`frame_data IS NOT NULL`, turn order), but
/// the cursor is `turn_number > $2` instead of OFFSET, so every page costs
/// one indexed range read regardless of game size and pages can be sent as
/// they load. The WS handler's first page starts at its `startFrame`-derived
/// cursor (it loads only the turns the send guard would keep); tests walk
/// from `-1`. Non-macro like its pagination siblings: keeps the offline
/// clippy job (no DATABASE_URL, `.sqlx` cache only) free of new entries.
pub async fn get_turn_frames_after(
    pool: &PgPool,
    game_id: Uuid,
    after_turn: i32,
    limit: i64,
) -> cja::Result<Vec<Turn>> {
    let turns = sqlx::query_as::<_, Turn>(
        r#"
        SELECT
            turn_id,
            game_id,
            turn_number,
            frame_data,
            created_at
        FROM turns
        WHERE game_id = $1 AND frame_data IS NOT NULL AND turn_number > $2
        ORDER BY turn_number ASC
        LIMIT $3
        "#,
    )
    .bind(game_id)
    .bind(after_turn)
    .bind(limit)
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch turn frames page from database")?;

    Ok(turns)
}

/// The `(turn_number, turn_id)` of a game's most recent renderable frame —
/// the watched-game subscription's seed cursor (DEV-2989). Fetches no
/// `frame_data` JSONB: the seed only needs the identity of the newest frame
/// row, which is exactly what the handler's old full-pull seed derived via
/// `existing_turns.iter().rev().find(|t| t.frame_data.is_some())`. The
/// poller's status query re-reads the row at this turn number for its
/// retry-regrowth Reset check, so both values must match that derivation.
/// Non-macro like the pagination siblings (see `get_turn_frames_after`).
pub async fn get_latest_frame_cursor(
    pool: &PgPool,
    game_id: Uuid,
) -> cja::Result<Option<(i32, Uuid)>> {
    let cursor = sqlx::query_as::<_, (i32, Uuid)>(
        r#"
        SELECT turn_number, turn_id
        FROM turns
        WHERE game_id = $1 AND frame_data IS NOT NULL
        ORDER BY turn_number DESC
        LIMIT 1
        "#,
    )
    .bind(game_id)
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch latest frame cursor")?;

    Ok(cursor)
}

/// The renderable frames whose turn falls in the inclusive range
/// [from_turn, to_turn], ascending — the clip renderer's DB window.
pub async fn get_turn_frames_range(
    pool: &PgPool,
    game_id: Uuid,
    from_turn: i32,
    to_turn: i32,
) -> cja::Result<Vec<serde_json::Value>> {
    let rows = sqlx::query!(
        r#"SELECT frame_data AS "frame_data!: serde_json::Value"
           FROM turns
           WHERE game_id = $1
             AND frame_data IS NOT NULL
             AND turn_number BETWEEN $2 AND $3
           ORDER BY turn_number ASC"#,
        game_id,
        from_turn,
        to_turn,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch turn frames range from database")?;
    Ok(rows.into_iter().map(|r| r.frame_data).collect())
}

/// The most recent persisted frame of a game (the engine API's `LastFrame`),
/// or `None` before turn 0 is stored.
pub async fn get_latest_frame(
    pool: &PgPool,
    game_id: Uuid,
) -> cja::Result<Option<serde_json::Value>> {
    let frame = sqlx::query_scalar!(
        r#"
        SELECT frame_data AS "frame_data!"
        FROM turns
        WHERE game_id = $1 AND frame_data IS NOT NULL
        ORDER BY turn_number DESC
        LIMIT 1
        "#,
        game_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch latest frame")?;

    Ok(frame)
}

/// The persisted frame for one turn of a game, or `None` if that turn has no
/// frame (not played yet, or rolled back by a retry).
pub async fn get_turn_frame(
    pool: &PgPool,
    game_id: Uuid,
    turn_number: i32,
) -> cja::Result<Option<serde_json::Value>> {
    let frame = sqlx::query_scalar!(
        r#"
        SELECT frame_data AS "frame_data!"
        FROM turns
        WHERE game_id = $1 AND turn_number = $2 AND frame_data IS NOT NULL
        "#,
        game_id,
        turn_number
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch turn frame")?;

    Ok(frame)
}

/// Get turns for a game starting from a specific turn number
/// Used for reconnection catch-up
pub async fn get_turns_from(
    pool: &PgPool,
    game_id: Uuid,
    from_turn: i32,
) -> cja::Result<Vec<Turn>> {
    let turns = sqlx::query_as!(
        Turn,
        r#"
        SELECT
            turn_id,
            game_id,
            turn_number,
            frame_data,
            created_at
        FROM turns
        WHERE game_id = $1 AND turn_number >= $2
        ORDER BY turn_number ASC
        "#,
        game_id,
        from_turn
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch turns from database")?;

    Ok(turns)
}

/// Create a new turn for a game
pub async fn create_turn(
    pool: &PgPool,
    game_id: Uuid,
    turn_number: i32,
    frame_data: Option<serde_json::Value>,
) -> cja::Result<Turn> {
    let turn = {
        let mut connection = phase(
            game_id,
            Phase::PersistTurnAcquireFrameConnection,
            Some(turn_number),
            async {
                pool.acquire()
                    .await
                    .wrap_err("Failed to acquire turn connection")
            },
        )
        .await?;
        phase(
            game_id,
            Phase::PersistTurnInsertFrame,
            Some(turn_number),
            async {
                sqlx::query_as!(
                    Turn,
                    r#"
        INSERT INTO turns (game_id, turn_number, frame_data)
        VALUES ($1, $2, $3)
        RETURNING turn_id, game_id, turn_number, frame_data, created_at
        "#,
                    game_id,
                    turn_number,
                    frame_data
                )
                .fetch_one(&mut *connection)
                .await
                .wrap_err("Failed to create turn")
            },
        )
        .await?
    };

    Ok(turn)
}

/// Survival stats for a finished Solo game, read from its final persisted
/// frame (`turns.frame_data`). `turns_survived` is the final frame's turn
/// number verbatim; `cause_of_death` is the wire-protocol elimination slug
/// from the frame's `Snakes[0].Death.Cause` (None for a snake still alive
/// at the MAX_TURNS cap, where `Death` serializes as JSON null).
#[derive(Debug, PartialEq, Eq)]
pub struct SoloGameStats {
    pub turns_survived: i32,
    pub cause_of_death: Option<String>,
}

/// Get the survival stats for a finished Solo game from its final frame.
///
/// Returns `Ok(None)` when the game has no persisted frames (archived or
/// imported finished games store their frames elsewhere). Reads the last
/// turn row by `turn_number DESC`: snakes are never removed from a board,
/// so `Snakes[0]` is the game's only snake. The nested `Death.Cause` path
/// (not the flat `EliminatedCause`, which is `""` for a live snake)
/// distinguishes "starved on turn N" from "alive at the turn cap".
pub async fn get_solo_game_stats(
    pool: &PgPool,
    game_id: Uuid,
) -> cja::Result<Option<SoloGameStats>> {
    let row = sqlx::query_as!(
        SoloGameStats,
        r#"
        SELECT
            turn_number AS "turns_survived!",
            frame_data #>> '{Snakes,0,Death,Cause}' AS "cause_of_death?"
        FROM turns
        WHERE game_id = $1
          AND frame_data IS NOT NULL
        ORDER BY turn_number DESC
        LIMIT 1
        "#,
        game_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch solo game stats")?;

    Ok(row)
}

/// A snake's move for a specific turn
#[derive(Debug, Serialize, Deserialize)]
pub struct SnakeTurn {
    pub snake_turn_id: Uuid,
    pub turn_id: Uuid,
    pub game_battlesnake_id: Uuid,
    pub direction: String,
    pub latency_ms: Option<i32>,
    pub timed_out: bool,
    pub errored: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}
/// One snake move to persist with a turn.
#[derive(Debug, Clone)]
pub struct SnakeMoveRecord {
    pub game_battlesnake_id: Uuid,
    pub direction: String,
    pub latency_ms: Option<i64>,
    pub timed_out: bool,
    pub errored: bool,
}

/// Persist one complete turn atomically: the turns row, every snake move,
/// and the live resume state in a single transaction, so a committed turn
/// is always complete and a killed worker leaves either all of turn N or
/// none of it — with resume state pointing at the last whole turn.
///
/// The caller wraps this in its `Phase::PersistTurn` span; the per-step
/// phases inside (`acquire_frame_connection`, `insert_frame`,
/// `insert_snake`) keep today's eyes vocabulary.
pub async fn persist_turn(
    pool: &PgPool,
    game_id: Uuid,
    turn_number: i32,
    frame_data: serde_json::Value,
    resume: &crate::engine::resume::ResumeStateData,
    moves: &[SnakeMoveRecord],
) -> cja::Result<()> {
    // Acquiring the tx connection is the same pool wait this phase already
    // measures.
    let mut tx = phase(
        game_id,
        Phase::PersistTurnAcquireFrameConnection,
        Some(turn_number),
        async {
            pool.begin()
                .await
                .wrap_err("Failed to acquire turn connection")
        },
    )
    .await?;

    let turn_id: Uuid = phase(
        game_id,
        Phase::PersistTurnInsertFrame,
        Some(turn_number),
        async {
            sqlx::query_scalar!(
                r#"
        INSERT INTO turns (game_id, turn_number, frame_data)
        VALUES ($1, $2, $3)
        RETURNING turn_id
        "#,
                game_id,
                turn_number,
                frame_data
            )
            .fetch_one(&mut *tx)
            .await
            .wrap_err("Failed to create turn")
        },
    )
    .await?;

    // Per-move phase receipts (not a batched insert) preserve today's eyes
    // vocabulary; each statement runs on the same tx connection.
    for mv in moves {
        let latency_i32 = mv.latency_ms.map(|ms| ms as i32);
        phase(
            game_id,
            Phase::PersistTurnInsertSnake,
            Some(turn_number),
            async {
                sqlx::query!(
                    r#"
        INSERT INTO snake_turns (turn_id, game_battlesnake_id, direction, latency_ms, timed_out, errored)
        VALUES ($1, $2, $3, $4, $5, $6)
        "#,
                    turn_id,
                    mv.game_battlesnake_id,
                    mv.direction,
                    latency_i32,
                    mv.timed_out,
                    mv.errored
                )
                .execute(&mut *tx)
                .await
                .wrap_err("Failed to create snake turn")
            },
        )
        .await?;
    }

    // Inside the same PersistTurn span: on any error the tx drops and the
    // resume upserts roll back with the frame and moves, so the stored
    // state always points at the last whole turn.
    crate::models::resume_state::upsert_resume_state(&mut tx, game_id, resume).await?;

    tx.commit()
        .await
        .wrap_err("Failed to commit turn persistence")?;

    Ok(())
}

/// Whether the game has any turns rows at all — distinguishes the "died
/// before turn 0" fallback reason from "turns exist but no state row".
pub async fn game_has_turns(pool: &PgPool, game_id: Uuid) -> cja::Result<bool> {
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS(SELECT 1 FROM turns WHERE game_id = $1) AS "exists!""#,
        game_id
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to probe game turns")?;
    Ok(exists)
}

/// Whether a turns row exists at exactly `turn_number` — the resume state
/// points at it; a missing row means hand-corrupted state → fallback.
pub async fn turn_row_exists(pool: &PgPool, game_id: Uuid, turn_number: i32) -> cja::Result<bool> {
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS(
            SELECT 1 FROM turns WHERE game_id = $1 AND turn_number = $2
        ) AS "exists!""#,
        game_id,
        turn_number
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to probe game turn row")?;
    Ok(exists)
}

/// Delete every turns row above `turn_number` (the incomplete tail a kill
/// or a foreign writer left behind). Fires the watched_game_reset trigger —
/// intended.
pub async fn delete_turns_above(pool: &PgPool, game_id: Uuid, turn_number: i32) -> cja::Result<()> {
    sqlx::query!(
        "DELETE FROM turns WHERE game_id = $1 AND turn_number > $2",
        game_id,
        turn_number
    )
    .execute(pool)
    .await
    .wrap_err("Failed to delete turns above the resume point")?;
    Ok(())
}

/// Get all snake turns for a specific turn
pub async fn get_snake_turns_by_turn_id(
    pool: &PgPool,
    turn_id: Uuid,
) -> cja::Result<Vec<SnakeTurn>> {
    let rows = sqlx::query!(
        r#"
        SELECT
            snake_turn_id,
            turn_id,
            game_battlesnake_id,
            direction,
            latency_ms,
            timed_out,
            errored,
            created_at
        FROM snake_turns
        WHERE turn_id = $1
        "#,
        turn_id
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch snake turns")?;

    let turns = rows
        .into_iter()
        .map(|row| SnakeTurn {
            snake_turn_id: row.snake_turn_id,
            turn_id: row.turn_id,
            game_battlesnake_id: row.game_battlesnake_id,
            direction: row.direction,
            latency_ms: row.latency_ms,
            timed_out: row.timed_out,
            errored: row.errored,
            created_at: row.created_at,
        })
        .collect();

    Ok(turns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_turn_struct_serialization() {
        let turn = Turn {
            turn_id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            game_id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap(),
            turn_number: 42,
            frame_data: Some(serde_json::json!({"test": "data"})),
            created_at: chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        };

        let json = serde_json::to_string(&turn).unwrap();
        assert!(json.contains("\"turn_id\":"));
        assert!(json.contains("\"game_id\":"));
        assert!(json.contains("\"turn_number\":42"));
        assert!(json.contains("\"frame_data\":{\"test\":\"data\"}"));
    }

    #[test]
    fn test_turn_struct_deserialization() {
        let json = r#"{
            "turn_id": "550e8400-e29b-41d4-a716-446655440000",
            "game_id": "550e8400-e29b-41d4-a716-446655440001",
            "turn_number": 10,
            "frame_data": null,
            "created_at": "2024-01-01T00:00:00Z"
        }"#;

        let turn: Turn = serde_json::from_str(json).unwrap();
        assert_eq!(turn.turn_number, 10);
        assert!(turn.frame_data.is_none());
    }

    #[test]
    fn test_turn_with_frame_data() {
        let frame_data = serde_json::json!({
            "Turn": 5,
            "Snakes": [{"ID": "snake-1", "Health": 100}],
            "Food": [{"X": 5, "Y": 5}],
            "Hazards": []
        });

        let turn = Turn {
            turn_id: Uuid::new_v4(),
            game_id: Uuid::new_v4(),
            turn_number: 5,
            frame_data: Some(frame_data.clone()),
            created_at: chrono::Utc::now(),
        };

        assert_eq!(turn.frame_data.as_ref().unwrap()["Turn"], 5);
        assert!(turn.frame_data.as_ref().unwrap()["Snakes"].is_array());
    }

    #[test]
    fn test_snake_turn_struct_serialization() {
        let snake_turn = SnakeTurn {
            snake_turn_id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            game_battlesnake_id: Uuid::new_v4(),
            direction: "up".to_string(),
            latency_ms: Some(123),
            timed_out: false,
            errored: false,
            created_at: chrono::Utc::now(),
        };

        let json = serde_json::to_string(&snake_turn).unwrap();
        assert!(json.contains("\"direction\":\"up\""));
        assert!(json.contains("\"latency_ms\":123"));
        assert!(json.contains("\"timed_out\":false"));
    }

    #[test]
    fn test_snake_turn_directions() {
        for direction in ["up", "down", "left", "right"] {
            let snake_turn = SnakeTurn {
                snake_turn_id: Uuid::new_v4(),
                turn_id: Uuid::new_v4(),
                game_battlesnake_id: Uuid::new_v4(),
                direction: direction.to_string(),
                latency_ms: None,
                timed_out: false,
                errored: false,
                created_at: chrono::Utc::now(),
            };
            assert_eq!(snake_turn.direction, direction);
        }
    }

    #[test]
    fn test_snake_turn_with_timeout() {
        let snake_turn = SnakeTurn {
            snake_turn_id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            game_battlesnake_id: Uuid::new_v4(),
            direction: "up".to_string(),
            latency_ms: None,
            timed_out: true,
            errored: false,
            created_at: chrono::Utc::now(),
        };
        assert!(snake_turn.timed_out);
        assert!(snake_turn.latency_ms.is_none());
    }

    // --- Solo stats (get_solo_game_stats) ---

    /// Insert a bare finished Solo game row (no snakes), mirroring what
    /// `GameType::as_str()` writes for real Solo games.
    async fn fixture_solo_game(pool: &sqlx::PgPool) -> cja::Result<Uuid> {
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'Solo', 'finished') RETURNING game_id",
        )
        .fetch_one(pool)
        .await?;
        Ok(game_id)
    }

    async fn fixture_turn(
        pool: &sqlx::PgPool,
        game_id: Uuid,
        turn_number: i32,
        frame_data: Option<serde_json::Value>,
    ) -> cja::Result<()> {
        sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
            .bind(game_id)
            .bind(turn_number)
            .bind(frame_data)
            .execute(pool)
            .await?;
        Ok(())
    }

    fn frame(turn: i32, death_cause: Option<&str>) -> serde_json::Value {
        let death = match death_cause {
            Some(cause) => serde_json::json!({"Cause": cause, "Turn": turn, "EliminatedBy": ""}),
            None => serde_json::Value::Null,
        };
        serde_json::json!({
            "Turn": turn,
            "Snakes": [{
                "ID": "snake-1",
                "Name": "Solo Snake",
                "Body": [{"X": 5, "Y": 5}],
                "Health": 0,
                "Death": death,
                "EliminatedCause": death_cause.unwrap_or(""),
                "EliminatedBy": "",
            }],
            "Food": [],
            "Hazards": [],
        })
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn solo_stats_reads_death_cause_from_final_frame(pool: sqlx::PgPool) -> cja::Result<()> {
        let game_id = fixture_solo_game(&pool).await?;
        fixture_turn(&pool, game_id, 0, Some(frame(0, None))).await?;
        fixture_turn(&pool, game_id, 41, Some(frame(41, None))).await?;
        fixture_turn(&pool, game_id, 42, Some(frame(42, Some("out-of-health")))).await?;

        let stats = get_solo_game_stats(&pool, game_id)
            .await?
            .expect("stats present");
        assert_eq!(stats.turns_survived, 42);
        assert_eq!(stats.cause_of_death.as_deref(), Some("out-of-health"));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn solo_stats_max_turns_frame_has_no_death_cause(pool: sqlx::PgPool) -> cja::Result<()> {
        let game_id = fixture_solo_game(&pool).await?;
        fixture_turn(&pool, game_id, 5000, Some(frame(5000, None))).await?;

        let stats = get_solo_game_stats(&pool, game_id)
            .await?
            .expect("stats present");
        assert_eq!(stats.turns_survived, 5000);
        assert_eq!(
            stats.cause_of_death, None,
            "alive at the cap: Death is null"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn solo_stats_missing_frames_returns_none(pool: sqlx::PgPool) -> cja::Result<()> {
        let game_id = fixture_solo_game(&pool).await?;

        let stats = get_solo_game_stats(&pool, game_id).await?;
        assert_eq!(stats, None);
        Ok(())
    }

    // --- Chunked replay loads (get_turn_frames_after / get_latest_frame_cursor, DEV-2989) ---

    /// Fixture: renderable frames at the given turn numbers, NULL-frame
    /// (rolled-back) rows at the others. Distinct turn numbers only.
    async fn fixture_frames(
        pool: &sqlx::PgPool,
        game_id: Uuid,
        frame_turns: &[i32],
        null_turns: &[i32],
    ) -> cja::Result<()> {
        for turn in frame_turns {
            fixture_turn(pool, game_id, *turn, Some(frame(*turn, None))).await?;
        }
        for turn in null_turns {
            fixture_turn(pool, game_id, *turn, None).await?;
        }
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn chunked_pages_match_single_pull(pool: sqlx::PgPool) -> cja::Result<()> {
        // Frames with NULL-frame rows interleaved between them — the
        // keyset cursor must skip NULLs so the walk never refetches them.
        let game_id = fixture_solo_game(&pool).await?;
        fixture_frames(&pool, game_id, &[0, 1, 2, 3, 5, 6, 7, 8, 10, 11], &[4, 9]).await?;

        let full_pull = get_turns_by_game_id(&pool, game_id).await?;
        let expected: Vec<(i32, Uuid, Option<serde_json::Value>)> = full_pull
            .iter()
            .filter(|t| t.frame_data.is_some())
            .map(|t| (t.turn_number, t.turn_id, t.frame_data.clone()))
            .collect();

        let mut walked: Vec<(i32, Uuid, Option<serde_json::Value>)> = Vec::new();
        let mut after = -1;
        let mut pages = 0;
        loop {
            let page = get_turn_frames_after(&pool, game_id, after, 3).await?;
            if page.is_empty() {
                break;
            }
            pages += 1;
            let short = page.len() < 3;
            if let Some(last) = page.last() {
                after = last.turn_number;
            }
            walked.extend(
                page.iter()
                    .map(|t| (t.turn_number, t.turn_id, t.frame_data.clone())),
            );
            if short {
                break;
            }
        }

        assert_eq!(walked, expected, "chunked walk equals the single pull");
        // 10 frames at limit 3: pages of 3, 3, 3, 1 — the last short.
        assert_eq!(pages, 4);
        assert_eq!(walked.last().unwrap().0, 11);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn chunked_after_start_midgame(pool: sqlx::PgPool) -> cja::Result<()> {
        let game_id = fixture_solo_game(&pool).await?;
        fixture_frames(&pool, game_id, &[0, 1, 2, 3, 5, 6, 7, 8, 10, 11], &[4, 9]).await?;

        // The `startFrame`-derived cursor: the first page loads only the
        // turns the send guard would keep.
        let page = get_turn_frames_after(&pool, game_id, 6, 2).await?;
        let turns: Vec<i32> = page.iter().map(|t| t.turn_number).collect();
        assert_eq!(turns, vec![7, 8]);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn chunked_empty_for_zero_frame_game(pool: sqlx::PgPool) -> cja::Result<()> {
        let game_id = fixture_solo_game(&pool).await?;
        fixture_frames(&pool, game_id, &[], &[0, 1]).await?;

        let page = get_turn_frames_after(&pool, game_id, -1, 3).await?;
        assert!(page.is_empty(), "NULL-frame turns are never returned");
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn latest_frame_cursor_matches_full_pull_seed(pool: sqlx::PgPool) -> cja::Result<()> {
        let game_id = fixture_solo_game(&pool).await?;
        fixture_frames(&pool, game_id, &(0..=11).collect::<Vec<_>>(), &[12]).await?;

        let full_pull = get_turns_by_game_id(&pool, game_id).await?;
        let last = full_pull
            .iter()
            .rev()
            .find(|t| t.frame_data.is_some())
            .expect("fixture has frames");

        let cursor = get_latest_frame_cursor(&pool, game_id).await?;
        assert_eq!(
            cursor,
            Some((last.turn_number, last.turn_id)),
            "cursor equals the full-pull seed derivation (turn 11, NULL at 12 ignored)"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn latest_frame_cursor_none_for_zero_frame_game(pool: sqlx::PgPool) -> cja::Result<()> {
        let game_id = fixture_solo_game(&pool).await?;
        fixture_frames(&pool, game_id, &[], &[0, 1]).await?;
        assert_eq!(get_latest_frame_cursor(&pool, game_id).await?, None);

        let empty_id = fixture_solo_game(&pool).await?;
        assert_eq!(get_latest_frame_cursor(&pool, empty_id).await?, None);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn chunked_pages_match_single_pull_at_production_size(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        // The production chunk constant through the same code path the
        // handler uses: 250 frames at limit 200 is 2 pages (200 + 50).
        let game_id = fixture_solo_game(&pool).await?;
        for turn in 0..250 {
            fixture_turn(&pool, game_id, turn, Some(frame(turn, None))).await?;
        }

        let full_pull = get_turns_by_game_id(&pool, game_id).await?;
        let expected: Vec<(i32, Uuid, Option<serde_json::Value>)> = full_pull
            .iter()
            .map(|t| (t.turn_number, t.turn_id, t.frame_data.clone()))
            .collect();

        let mut walked: Vec<(i32, Uuid, Option<serde_json::Value>)> = Vec::new();
        let mut after = -1;
        let mut pages = 0;
        loop {
            let page = get_turn_frames_after(&pool, game_id, after, 200).await?;
            if page.is_empty() {
                break;
            }
            pages += 1;
            let short = page.len() < 200;
            if let Some(last) = page.last() {
                after = last.turn_number;
            }
            walked.extend(
                page.iter()
                    .map(|t| (t.turn_number, t.turn_id, t.frame_data.clone())),
            );
            if short {
                break;
            }
        }

        assert_eq!(walked, expected, "chunked walk equals the single pull");
        assert_eq!(pages, 2, "200 + 50");
        Ok(())
    }
}
