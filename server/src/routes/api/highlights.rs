//! `GET /api/highlights`: the latest weekly highlights digest as player-facing
//! game stories. Public and cacheable. Takes no session extractor, because
//! those insert a `sessions` row for every anonymous visitor.

use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
    response::IntoResponse,
};

use crate::{errors::ServerResult, highlights::public::latest_public_highlights, state::AppState};

/// GET /api/highlights — see [`crate::highlights::public`] for what is served.
pub async fn latest(State(state): State<AppState>) -> ServerResult<impl IntoResponse, StatusCode> {
    let highlights = latest_public_highlights(&state.db).await?;
    Ok((
        [(header::CACHE_CONTROL, "public, max-age=300")],
        Json(highlights),
    ))
}

#[cfg(test)]
mod tests {
    use axum::http::{StatusCode, header};
    use serde_json::{Value, json};
    use sqlx::PgPool;
    use uuid::Uuid;

    use crate::highlights;
    use crate::models::game::{CreateGame, GameBoardSize, GameType, create_game};
    use crate::models::leaderboard;
    use crate::routes::test_support::{api_app, send_api, send_with_host};
    use crate::state::AppState;

    const WINDOW_END: &str = "2026-12-19T12:00:00Z";
    const BEFORE_WINDOW: &str = "2026-12-01T00:00:00Z";
    const THRONE_TEXT: &str = "The ladder had a new #1 after this game.";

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

    /// A finished ladder game between the given entries, `(entry_id, placement)`.
    async fn league_game(pool: &PgPool, leaderboard_id: Uuid, seats: &[(Uuid, i32)]) -> Uuid {
        let game_id = create_game(
            pool,
            CreateGame {
                board_size: GameBoardSize::Medium,
                game_type: GameType::Standard,
            },
        )
        .await
        .unwrap()
        .game_id;
        sqlx::query("UPDATE games SET status = 'finished' WHERE game_id = $1")
            .bind(game_id)
            .execute(pool)
            .await
            .unwrap();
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

    async fn ladder(pool: &PgPool, name: &str) -> Uuid {
        sqlx::query_scalar("SELECT leaderboard_id FROM leaderboards WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn make_private(pool: &PgPool, leaderboard_id: Uuid) {
        sqlx::query(
            "UPDATE leaderboards SET visibility = 'private', invite_code = 'x'
             WHERE leaderboard_id = $1",
        )
        .bind(leaderboard_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn soft_delete(pool: &PgPool, battlesnake_id: Uuid) {
        sqlx::query("UPDATE battlesnakes SET deleted_at = now() WHERE battlesnake_id = $1")
            .bind(battlesnake_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Rows for turns 0 and `last_turn`, plus a later turn still waiting for
    /// its frame, which must not count as the last one.
    async fn turns(pool: &PgPool, game_id: Uuid, last_turn: i32) {
        for (turn, frame) in [
            (0, Some(json!({}))),
            (last_turn, Some(json!({}))),
            (last_turn + 1, None),
        ] {
            sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
                .bind(game_id)
                .bind(turn)
                .bind(frame)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// A digest for the week ending at `window_end` (a Saturday noon UTC).
    async fn digest(pool: &PgPool, window_end: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO highlight_digests
                 (window_start, window_end, games_count, duel_calibration_k,
                  four_snake_calibration_k, discord_message)
             VALUES ($1::timestamptz - INTERVAL '168 hours', $1::timestamptz, 7, 1.1, 1.2,
                     'LEAKED-MESSAGE')
             RETURNING digest_id",
        )
        .bind(window_end.parse::<chrono::DateTime<chrono::Utc>>().unwrap())
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Store one item, creating its `(kind, ladder)` section when needed.
    /// The stored text and subject are marked, so serving either one fails.
    async fn item(
        pool: &PgPool,
        digest_id: Uuid,
        kind: &str,
        ladder_id: Option<Uuid>,
        game_id: Option<Uuid>,
        value: Option<f64>,
    ) {
        sqlx::query(
            "INSERT INTO highlight_sections (digest_id, kind, ladder_id, position, summary)
             VALUES ($1, $2, $3,
                     (SELECT COUNT(*)::int FROM highlight_sections WHERE digest_id = $1),
                     'LEAKED-SUMMARY')
             ON CONFLICT DO NOTHING",
        )
        .bind(digest_id)
        .bind(kind)
        .bind(ladder_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO highlight_items (section_id, position, game_id, subject, value, text)
             SELECT s.section_id,
                    (SELECT COUNT(*)::int FROM highlight_items i
                     WHERE i.section_id = s.section_id),
                    $4, 'LEAKED-SUBJECT', $5, 'LEAKED-TEXT'
             FROM highlight_sections s
             WHERE s.digest_id = $1 AND s.kind = $2 AND s.ladder_id IS NOT DISTINCT FROM $3",
        )
        .bind(digest_id)
        .bind(kind)
        .bind(ladder_id)
        .bind(game_id)
        .bind(value)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A finished duel, "Alpha" beating "Beta", each with its own owner.
    struct Duel {
        ladder: Uuid,
        beta_owner: Uuid,
        alpha: Uuid,
        beta: Uuid,
        game: Uuid,
    }

    async fn duel(pool: &PgPool) -> Duel {
        let ladder = ladder(pool, "Duels 11x11").await;
        let alpha_owner = owner(pool, "alpha-owner").await;
        let beta_owner = owner(pool, "beta-owner").await;
        let alpha = snake(pool, alpha_owner, "Alpha").await;
        let beta = snake(pool, beta_owner, "Beta").await;
        let alpha_entry = join(pool, ladder, alpha).await;
        let beta_entry = join(pool, ladder, beta).await;
        let game = league_game(pool, ladder, &[(alpha_entry, 1), (beta_entry, 2)]).await;
        Duel {
            ladder,
            beta_owner,
            alpha,
            beta,
            game,
        }
    }

    /// The anonymous response, asserted 200 and free of stored strings.
    async fn get(pool: &PgPool) -> (String, Value) {
        let app = api_app(&AppState::test_from_pool(pool.clone()));
        let (status, body) = send_api(&app, "GET", "/api/highlights", None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("LEAKED"), "stored string served: {body}");
        let json = serde_json::from_str(&body).unwrap();
        (body, json)
    }

    /// `(kind, text)` of every served item, in order.
    fn stories(json: &Value) -> Vec<(&str, &str)> {
        json["items"]
            .as_array()
            .expect("items array")
            .iter()
            .map(|i| (i["kind"].as_str().unwrap(), i["text"].as_str().unwrap()))
            .collect()
    }

    async fn cache_control(pool: &PgPool) -> String {
        let app = api_app(&AppState::test_from_pool(pool.clone()));
        let response =
            send_with_host(&app, "GET", "/api/highlights", "arena.battlesnake.com", &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .to_string()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn no_digest_is_an_empty_list(pool: PgPool) {
        let (_, json) = get(&pool).await;
        assert_eq!(
            json,
            json!({"window_start": null, "window_end": null, "items": []})
        );
        assert_eq!(cache_control(&pool).await, "public, max-age=300");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn serves_the_exact_item_shape(pool: PgPool) {
        let d = duel(&pool).await;
        turns(&pool, d.game, 853).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(
            &pool,
            digest,
            "photo_finishes",
            Some(d.ladder),
            Some(d.game),
            Some(853.0),
        )
        .await;

        let (_, json) = get(&pool).await;
        assert_eq!(
            json,
            json!({
                "window_start": "2026-12-12T12:00:00Z",
                "window_end": "2026-12-19T12:00:00Z",
                "items": [{
                    "kind": "photo_finishes",
                    "heading": "Photo finishes",
                    "leaderboard_id": d.ladder,
                    "leaderboard_name": "Duels 11x11",
                    "game_id": d.game,
                    "text": "Alpha won a last-turn head-to-head on turn 853, longer by one.",
                    "value": 853.0,
                    "start_turn": 824,
                }],
            })
        );
        assert_eq!(cache_control(&pool).await, "public, max-age=300");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_short_game_starts_at_turn_zero(pool: PgPool) {
        let d = duel(&pool).await;
        turns(&pool, d.game, 10).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(
            &pool,
            digest,
            "fumes",
            Some(d.ladder),
            Some(d.game),
            Some(2.0),
        )
        .await;

        let (_, json) = get(&pool).await;
        assert_eq!(
            stories(&json),
            [("fumes", "Alpha won on turn 10 with 2 health left.")]
        );
        assert_eq!(json["items"][0]["start_turn"], 0);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn only_the_latest_window_is_served(pool: PgPool) {
        let d = duel(&pool).await;
        // The later window is stored first, so insertion order can't pass.
        let later = digest(&pool, WINDOW_END).await;
        let earlier = digest(&pool, "2026-12-12T12:00:00Z").await;
        item(
            &pool,
            later,
            "marathons",
            Some(d.ladder),
            Some(d.game),
            Some(900.0),
        )
        .await;
        item(
            &pool,
            earlier,
            "upsets",
            Some(d.ladder),
            Some(d.game),
            Some(0.1),
        )
        .await;

        let (_, json) = get(&pool).await;
        assert_eq!(json["window_end"], WINDOW_END);
        assert_eq!(
            stories(&json),
            [("marathons", "Alpha won after 900 turns.")]
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn admin_only_kinds_are_absent_even_with_a_game(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        let (ladder, game) = (Some(d.ladder), Some(d.game));
        item(&pool, digest, "ops_footnote", ladder, game, Some(4.0)).await;
        item(&pool, digest, "calibration", None, game, Some(1.1)).await;
        item(&pool, digest, "marathons", ladder, game, Some(900.0)).await;

        let (body, json) = get(&pool).await;
        assert_eq!(
            stories(&json),
            [("marathons", "Alpha won after 900 turns.")]
        );
        assert!(!body.contains("ops_footnote"));
        assert!(!body.contains("calibration"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn items_without_a_game_are_absent(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(&pool, digest, "upsets", Some(d.ladder), None, Some(0.1)).await;
        item(
            &pool,
            digest,
            "marathons",
            Some(d.ladder),
            Some(d.game),
            Some(900.0),
        )
        .await;
        let (_, json) = get(&pool).await;
        assert_eq!(
            stories(&json),
            [("marathons", "Alpha won after 900 turns.")]
        );

        // Deleting the game nulls the stored link.
        sqlx::query("DELETE FROM games WHERE game_id = $1")
            .bind(d.game)
            .execute(&pool)
            .await
            .unwrap();
        let (_, json) = get(&pool).await;
        assert_eq!(json["items"], json!([]));
        // The week still has its dates when every item is filtered out.
        assert_eq!(json["window_end"], WINDOW_END);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn an_unfinished_game_is_absent(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(&pool, digest, "throne", Some(d.ladder), Some(d.game), None).await;
        let (_, json) = get(&pool).await;
        assert_eq!(stories(&json), [("throne", THRONE_TEXT)]);

        // Only the status changes; the roster stays complete.
        sqlx::query("UPDATE games SET status = 'failed' WHERE game_id = $1")
            .bind(d.game)
            .execute(&pool)
            .await
            .unwrap();
        let (_, json) = get(&pool).await;
        assert_eq!(json["items"], json!([]));
        assert_eq!(json["window_start"], "2026-12-12T12:00:00Z");
        assert_eq!(json["window_end"], WINDOW_END);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_deleted_loser_keeps_the_game_and_loses_its_name(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(
            &pool,
            digest,
            "upsets",
            Some(d.ladder),
            Some(d.game),
            Some(0.0498),
        )
        .await;
        soft_delete(&pool, d.beta).await;

        let (body, json) = get(&pool).await;
        assert_eq!(
            stories(&json),
            [(
                "upsets",
                "Alpha beat Deleted snake with a 5.0% chance of winning."
            )]
        );
        assert!(!body.contains("Beta"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_deleted_winner_keeps_the_game_and_loses_its_name(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        let game = Some(d.game);
        item(&pool, digest, "upsets", Some(d.ladder), game, Some(0.0498)).await;
        // A newcomer story is about the winner, so it goes with the winner.
        item(&pool, digest, "newcomers", None, game, None).await;
        soft_delete(&pool, d.alpha).await;

        let (body, json) = get(&pool).await;
        assert_eq!(
            stories(&json),
            [(
                "upsets",
                "Deleted snake beat Beta with a 5.0% chance of winning."
            )]
        );
        assert!(!body.contains("Alpha"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_deleted_account_drops_the_item(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(
            &pool,
            digest,
            "marathons",
            Some(d.ladder),
            Some(d.game),
            Some(900.0),
        )
        .await;
        item(&pool, digest, "throne", Some(d.ladder), Some(d.game), None).await;
        let (_, json) = get(&pool).await;
        assert_eq!(stories(&json).len(), 2);

        sqlx::query("DELETE FROM users WHERE user_id = $1")
            .bind(d.beta_owner)
            .execute(&pool)
            .await
            .unwrap();
        let (body, json) = get(&pool).await;
        assert_eq!(json["items"], json!([]));
        assert!(!body.contains("Beta"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_ladder_made_private_drops_its_items(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        let game = Some(d.game);
        item(
            &pool,
            digest,
            "marathons",
            Some(d.ladder),
            game,
            Some(900.0),
        )
        .await;
        // Newcomer sections carry no ladder; the game's ladder still counts.
        item(&pool, digest, "newcomers", None, game, None).await;
        let (_, json) = get(&pool).await;
        assert_eq!(stories(&json).len(), 2);

        make_private(&pool, d.ladder).await;
        let (body, json) = get(&pool).await;
        assert_eq!(json["items"], json!([]));
        assert!(!body.contains("Duels"));
        assert!(!body.contains(&d.ladder.to_string()));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_renamed_snake_is_served_under_its_new_name(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(
            &pool,
            digest,
            "marathons",
            Some(d.ladder),
            Some(d.game),
            Some(900.0),
        )
        .await;
        sqlx::query("UPDATE battlesnakes SET name = 'Omega' WHERE battlesnake_id = $1")
            .bind(d.alpha)
            .execute(&pool)
            .await
            .unwrap();

        let (body, json) = get(&pool).await;
        assert_eq!(
            stories(&json),
            [("marathons", "Omega won after 900 turns.")]
        );
        assert!(!body.contains("Alpha"));
    }

    const NEWCOMER_TEXT: &str = "Alpha is new on the public ladders. This was its first win there.";

    /// A stored newcomer item for the duel's winner.
    async fn newcomer(pool: &PgPool) -> Duel {
        let d = duel(pool).await;
        let digest = digest(pool, WINDOW_END).await;
        item(pool, digest, "newcomers", None, Some(d.game), Some(3.0)).await;
        d
    }

    /// Give the duel's winner a pre-window entry on a second public ladder.
    async fn earlier_entry_elsewhere(pool: &PgPool, d: &Duel) -> Uuid {
        let other = ladder(pool, "Royale 11x11").await;
        let entry = join(pool, other, d.alpha).await;
        sqlx::query(
            "UPDATE leaderboard_entries SET created_at = $2 WHERE leaderboard_entry_id = $1",
        )
        .bind(entry)
        .bind(
            BEFORE_WINDOW
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap(),
        )
        .execute(pool)
        .await
        .unwrap();
        other
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_newcomer_takes_its_ladder_from_the_game(pool: PgPool) {
        let d = newcomer(&pool).await;
        let (_, json) = get(&pool).await;
        assert_eq!(stories(&json), [("newcomers", NEWCOMER_TEXT)]);
        let served = &json["items"][0];
        assert_eq!(served["leaderboard_id"], d.ladder.to_string());
        assert_eq!(served["leaderboard_name"], "Duels 11x11");
        // Present and null, not missing.
        assert_eq!(served.get("value"), Some(&Value::Null));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_newcomer_with_an_earlier_entry_on_any_public_ladder_even_a_different_one_is_dropped(
        pool: PgPool,
    ) {
        let d = newcomer(&pool).await;
        earlier_entry_elsewhere(&pool, &d).await;
        let (_, json) = get(&pool).await;
        assert_eq!(json["items"], json!([]));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_newcomers_earlier_private_ladder_entry_is_not_revealed(pool: PgPool) {
        let d = newcomer(&pool).await;
        let other = earlier_entry_elsewhere(&pool, &d).await;
        make_private(&pool, other).await;

        let (body, json) = get(&pool).await;
        assert_eq!(stories(&json), [("newcomers", NEWCOMER_TEXT)]);
        assert!(!body.contains("Royale"));
        assert!(!body.contains(&other.to_string()));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pruned_turns_leave_a_null_start_turn(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(
            &pool,
            digest,
            "fumes",
            Some(d.ladder),
            Some(d.game),
            Some(2.0),
        )
        .await;

        let (_, json) = get(&pool).await;
        assert_eq!(stories(&json), [("fumes", "Alpha won with 2 health left.")]);
        // Present and null, not missing.
        assert_eq!(json["items"][0].get("start_turn"), Some(&Value::Null));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn an_anonymous_read_creates_no_session(pool: PgPool) {
        get(&pool).await;
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(sessions, 0);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_admin_digest_keeps_its_stored_text(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        let ladder = Some(d.ladder);
        item(&pool, digest, "upsets", ladder, Some(d.game), Some(0.1)).await;
        item(&pool, digest, "ops_footnote", ladder, None, Some(4.0)).await;
        item(&pool, digest, "calibration", None, None, Some(1.1)).await;
        get(&pool).await;

        let (_, sections) = highlights::load_digest(&pool, digest)
            .await
            .unwrap()
            .expect("stored digest");
        let stored: Vec<(&str, &str)> = sections
            .iter()
            .flat_map(|s| s.items.iter().map(|i| (s.kind.as_str(), i.text.as_str())))
            .collect();
        assert_eq!(
            stored,
            [
                ("upsets", "LEAKED-TEXT"),
                ("ops_footnote", "LEAKED-TEXT"),
                ("calibration", "LEAKED-TEXT"),
            ]
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_game_is_served_once_per_kind(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        let (ladder, game) = (Some(d.ladder), Some(d.game));
        item(&pool, digest, "photo_finishes", ladder, game, Some(853.0)).await;
        item(&pool, digest, "photo_finishes", ladder, game, Some(853.0)).await;
        item(&pool, digest, "marathons", ladder, game, Some(853.0)).await;

        let (_, json) = get(&pool).await;
        assert_eq!(
            stories(&json),
            [
                (
                    "photo_finishes",
                    "Alpha won a last-turn head-to-head on turn 853, longer by one."
                ),
                ("marathons", "Alpha won after 853 turns."),
            ]
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn throne_never_names_the_stored_leader(pool: PgPool) {
        let d = duel(&pool).await;
        let digest = digest(&pool, WINDOW_END).await;
        item(&pool, digest, "throne", Some(d.ladder), Some(d.game), None).await;
        sqlx::query("UPDATE highlight_items SET subject = 'Alpha'")
            .execute(&pool)
            .await
            .unwrap();

        let (body, json) = get(&pool).await;
        assert_eq!(stories(&json), [("throne", THRONE_TEXT)]);
        // Present and null, not missing.
        assert_eq!(json["items"][0].get("value"), Some(&Value::Null));
        assert!(!body.contains("Alpha"));
    }
}
