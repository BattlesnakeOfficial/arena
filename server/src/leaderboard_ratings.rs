use color_eyre::eyre::Context as _;
use uuid::Uuid;

use crate::{
    models::{
        game_battlesnake,
        leaderboard::{self, LeaderboardGame},
    },
    scoring::{GameResultEntry, GameResultEvent},
    state::AppState,
};

/// Update ratings for all snakes in a completed leaderboard game.
/// Idempotent: safe to call multiple times (e.g. job retries).
/// Uses a database transaction with row locking (FOR UPDATE) to prevent
/// race conditions when concurrent games finish for the same snakes.
pub async fn update_ratings(app_state: &AppState, leaderboard_game_id: Uuid) -> cja::Result<()> {
    let pool = &app_state.db;

    // Idempotency check: bail if ratings were already applied for this game
    let existing: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM leaderboard_game_results WHERE leaderboard_game_id = $1",
    )
    .bind(leaderboard_game_id)
    .fetch_one(pool)
    .await
    .wrap_err("Failed to check existing game results")?;

    if existing.0 > 0 {
        tracing::info!(
            leaderboard_game_id = %leaderboard_game_id,
            "Ratings already applied for this game, skipping"
        );
        return Ok(());
    }

    // Fetch the leaderboard game (outside transaction — immutable data)
    let lb_game = sqlx::query_as::<_, LeaderboardGame>(
        "SELECT leaderboard_game_id, leaderboard_id, game_id, season_id, created_at
         FROM leaderboard_games
         WHERE leaderboard_game_id = $1",
    )
    .bind(leaderboard_game_id)
    .fetch_one(pool)
    .await
    .wrap_err("Failed to fetch leaderboard game")?;

    // Fetch all game_battlesnakes with their placements (outside transaction — immutable after game finishes)
    let game_snakes = game_battlesnake::get_battlesnakes_by_game_id(pool, lb_game.game_id).await?;

    if game_snakes.is_empty() {
        tracing::warn!(
            game_id = %lb_game.game_id,
            "No snakes found for leaderboard game"
        );
        return Ok(());
    }

    // Start a transaction for the rating update (locks entries to prevent concurrent overwrites)
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to start transaction for rating update")?;

    // Serialize concurrent update_ratings runs for the same game (DEV-2174).
    // This row lock is the transaction's FIRST statement: a concurrent run
    // blocks here — before its idempotency COUNT — until this run commits,
    // so the snapshot its COUNT takes afterwards includes this run's result
    // rows. Safe against deadlock: nothing acquires a game lock while
    // holding entry locks (this is always the first lock taken).
    let game_row = sqlx::query!(
        "SELECT 1 AS locked FROM leaderboard_games WHERE leaderboard_game_id = $1 FOR UPDATE",
        leaderboard_game_id,
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock leaderboard game row")?;

    if game_row.is_none() {
        tracing::warn!(
            leaderboard_game_id = %leaderboard_game_id,
            "Leaderboard game vanished while rating, skipping"
        );
        return Ok(());
    }

    // Authoritative idempotency check INSIDE the transaction, AFTER the game
    // row lock above: a READ COMMITTED snapshot taken here includes any
    // previous run's committed result rows, so a concurrent run that waited
    // on the lock now sees COUNT > 0 and skips.
    let existing_in_tx: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM leaderboard_game_results WHERE leaderboard_game_id = $1",
    )
    .bind(leaderboard_game_id)
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to check existing game results inside transaction")?;

    if existing_in_tx.0 > 0 {
        tracing::info!(
            leaderboard_game_id = %leaderboard_game_id,
            "Ratings already applied (detected inside transaction), skipping"
        );
        return Ok(());
    }

    // Look up each snake's leaderboard entry with FOR UPDATE to lock the rows.
    // Lock in one fixed order (entry id, then snake id), never placement order:
    // two games with the same snakes that finish together in different orders
    // would otherwise lock the rows in opposite orders and deadlock (DEV-1519).
    let mut lock_order: Vec<_> = game_snakes.iter().collect();
    lock_order.sort_by_key(|gs| (gs.leaderboard_entry_id, gs.battlesnake_id));

    let mut entries_with_placements: Vec<(leaderboard::LeaderboardEntry, i32, Uuid)> = Vec::new();

    for gs in lock_order {
        let placement = gs.placement.unwrap_or(game_snakes.len() as i32);

        // Use leaderboard_entry_id if stored (deterministic lookup by PK).
        // Fall back to battlesnake_id lookup for games created before this column was added.
        let entry = if let Some(entry_id) = gs.leaderboard_entry_id {
            leaderboard::get_entry_for_update_by_id(&mut *tx, entry_id)
                .await
                .wrap_err_with(|| {
                    format!("Failed to get leaderboard entry {entry_id} for update")
                })?
        } else {
            leaderboard::get_entry_for_update_by_season_snake(
                &mut *tx,
                lb_game.season_id,
                gs.battlesnake_id,
            )
            .await
            .wrap_err_with(|| {
                format!(
                    "Failed to get leaderboard entry for snake {}",
                    gs.battlesnake_id
                )
            })?
        };

        if let Some(entry) = entry {
            entries_with_placements.push((entry, placement, gs.game_battlesnake_id));
        } else {
            tracing::warn!(
                battlesnake_id = %gs.battlesnake_id,
                leaderboard_id = %lb_game.leaderboard_id,
                "Snake has no leaderboard entry, skipping"
            );
        }
    }

    if entries_with_placements.len() < 2 {
        tracing::warn!(
            game_id = %lb_game.game_id,
            "Fewer than 2 snakes with leaderboard entries, skipping rating update"
        );
        return Ok(());
    }

    // Shared seats now serialize application order. Disjoint games commute.
    sqlx::query!("UPDATE leaderboard_games SET public_apply_order=nextval('public_rating_apply_seq') WHERE leaderboard_game_id=$1 AND public_apply_order IS NULL",leaderboard_game_id).execute(&mut *tx).await?;

    // Build a GameResultEvent for the scoring algorithms
    let event = GameResultEvent {
        leaderboard_game_id,
        leaderboard_id: lb_game.leaderboard_id,
        game_id: lb_game.game_id,
        results: entries_with_placements
            .iter()
            .map(|(entry, placement, game_battlesnake_id)| GameResultEntry {
                public_mu: entry.public_mu,
                public_sigma: entry.public_sigma,
                games_played: entry.games_played,
                leaderboard_entry_id: entry.leaderboard_entry_id,
                battlesnake_id: entry.battlesnake_id,
                placement: *placement,
                mu: entry.mu,
                sigma: entry.sigma,
                game_battlesnake_id: *game_battlesnake_id,
            })
            .collect(),
    };

    // Run all scoring algorithms. An algorithm reports `false` when the game
    // was already applied by a concurrent run — abort without committing.
    let mut already_applied = false;
    for algo in app_state.scoring.algorithms() {
        if !algo.process_game_result(&mut tx, &event).await? {
            already_applied = true;
            break;
        }
    }

    if already_applied {
        tx.rollback()
            .await
            .wrap_err("Failed to roll back rating update transaction")?;
        tracing::info!(
            leaderboard_game_id = %leaderboard_game_id,
            "Ratings already applied (result insert conflicted), rolled back"
        );
        return Ok(());
    }

    // Commit the transaction — all rating updates are atomic
    tx.commit()
        .await
        .wrap_err("Failed to commit rating update transaction")?;

    tracing::info!(
        leaderboard_game_id = %leaderboard_game_id,
        game_id = %lb_game.game_id,
        snakes_updated = entries_with_placements.len(),
        "Ratings updated for leaderboard game"
    );

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::game::{self, CreateGame, GameBoardSize, GameType};
    use crate::scoring::{
        GameResultEntry, GameResultEvent, ScoringAlgorithm, ScoringRegistry,
        food_eaten::FoodEatenScoring, weng_lin::WengLinScoring, win_rate::WinRateScoring,
    };
    use sqlx::PgPool;
    use std::time::Duration;

    pub(crate) async fn create_user(pool: &PgPool, github_id: i64) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO users (username)
             VALUES ($1)
             RETURNING user_id",
            format!("gh-user-{github_id}"),
        )
        .fetch_one(pool)
        .await?;
        Ok(row.user_id)
    }

    pub(crate) async fn create_snake(
        pool: &PgPool,
        user_id: Uuid,
        name: &str,
    ) -> cja::Result<Uuid> {
        let id = sqlx::query_scalar!(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'http://example.com/snake')
             RETURNING battlesnake_id",
            user_id,
            name,
        )
        .fetch_one(pool)
        .await?;
        Ok(id)
    }

    /// A leaderboard game the given entries finished in the given places.
    pub(crate) async fn finished_game(
        pool: &PgPool,
        leaderboard_id: Uuid,
        placements: &[(Uuid, i32)],
    ) -> cja::Result<Uuid> {
        let leaderboard_game_id = Uuid::new_v4();
        finished_game_with_lb_game_id(pool, leaderboard_id, leaderboard_game_id, placements)
            .await?;
        Ok(leaderboard_game_id)
    }

    /// A leaderboard game the given entries finished in the given places,
    /// with an explicit leaderboard_game_id (the repair migration is keyed
    /// to one specific prod game id).
    pub(crate) async fn finished_game_with_lb_game_id(
        pool: &PgPool,
        leaderboard_id: Uuid,
        leaderboard_game_id: Uuid,
        placements: &[(Uuid, i32)],
    ) -> cja::Result<()> {
        let game = game::create_game(
            pool,
            CreateGame {
                board_size: GameBoardSize::Medium,
                game_type: GameType::Standard,
            },
        )
        .await?;
        for &(entry_id, placement) in placements {
            sqlx::query!(
                "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id, placement)
                 VALUES ($1, $2, $3)",
                game.game_id,
                entry_id,
                placement,
            )
            .execute(pool)
            .await?;
        }
        sqlx::query!(
            "INSERT INTO leaderboard_games (leaderboard_game_id, leaderboard_id, game_id, season_id)
             VALUES ($1, $2, $3, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $2))",
            leaderboard_game_id,
            leaderboard_id,
            game.game_id,
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Wait until `n` sessions in this test's database are blocked on a lock.
    pub(crate) async fn wait_for_lock_waiters(pool: &PgPool, n: i64) -> cja::Result<()> {
        for _ in 0..500 {
            let waiting: i64 = sqlx::query_scalar(
                r#"SELECT COUNT(*) AS "count!" FROM pg_stat_activity
                   WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND query ILIKE '%leaderboard_%FOR UPDATE%'"#,
            )
            .fetch_one(pool)
            .await?;
            if waiting >= n {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err(cja::color_eyre::eyre::eyre!(
            "timed out waiting for {n} lock waiters"
        ))
    }

    /// Replays the 2026-10-02 prod deadlock: two games with the same snakes
    /// finished in opposite orders, rated at the same moment. Locking in
    /// placement order made one job take A then B and the other B then A.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn concurrent_games_with_opposite_placements_do_not_deadlock(
        pool: PgPool,
    ) -> cja::Result<()> {
        let user_id = create_user(&pool, 15190).await?;
        let snake_a = create_snake(&pool, user_id, "snake-a").await?;
        let snake_b = create_snake(&pool, user_id, "snake-b").await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Deadlock Board",
        )
        .fetch_one(&pool)
        .await?;
        let a = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_a)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;
        let b = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_b)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;

        sqlx::query(
            "UPDATE leaderboard_entries SET boost_until_sequence=1 WHERE leaderboard_entry_id=$1",
        )
        .bind(a)
        .execute(&pool)
        .await?;
        let a_won = finished_game(&pool, leaderboard_id, &[(a, 1), (b, 2)]).await?;
        let b_won = finished_game(&pool, leaderboard_id, &[(b, 1), (a, 2)]).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);

        // Hold A so both jobs queue up behind it, the A-won job first. Under
        // placement-order locking the B-won job grabs B before it blocks, and
        // releasing A closes the cycle.
        let mut holder = pool.begin().await?;
        leaderboard::get_entry_for_update_by_id(&mut *holder, a).await?;

        let first_state = state.clone();
        let first = tokio::spawn(async move { update_ratings(&first_state, a_won).await });
        wait_for_lock_waiters(&pool, 1).await?;
        let second_state = state.clone();
        let second = tokio::spawn(async move { update_ratings(&second_state, b_won).await });
        wait_for_lock_waiters(&pool, 2).await?;
        holder.rollback().await?;

        let (first, second) = tokio::time::timeout(Duration::from_secs(30), async {
            (first.await, second.await)
        })
        .await?;
        first??;
        second??;
        let applied:Vec<(i64,f64)>=sqlx::query_as("SELECT public_sequence,public_tau FROM leaderboard_game_results JOIN leaderboard_games USING(leaderboard_game_id) WHERE leaderboard_entry_id=$1 ORDER BY public_apply_order").bind(a).fetch_all(&pool).await?;
        assert_eq!(applied, vec![(1, arena::rating_math::PEAK_TAU), (2, 0.01)]);

        assert_eq!(
            leaderboard::count_game_results_for_entry(&pool, a).await?,
            2
        );
        assert_eq!(
            leaderboard::count_game_results_for_entry(&pool, b).await?,
            2
        );
        Ok(())
    }

    /// DEV-2174 regression: two concurrent update_ratings calls for the SAME
    /// game. On main, both idempotency COUNTs read 0 while the first run is
    /// still uncommitted, so the second run re-increments every counter and
    /// ON CONFLICT DO NOTHING silently drops its result rows: one game,
    /// games_played = 2. With the game-row lock, the second run blocks before
    /// its COUNT, sees the committed rows after the first commits, and skips.
    /// This is the interleaving that double-scored prod game
    /// 3c7eb192-5e4d-4a97-a62b-4ca69594ce81.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn concurrent_update_ratings_for_one_game_applies_once(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 21740).await?;
        let snake_a = create_snake(&pool, user_id, "snake-a").await?;
        let snake_b = create_snake(&pool, user_id, "snake-b").await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Double-Apply Board",
        )
        .fetch_one(&pool)
        .await?;
        let a = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_a)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;
        let b = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_b)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;

        let lb_game = finished_game(&pool, leaderboard_id, &[(a, 1), (b, 2)]).await?;

        sqlx::query("UPDATE game_battlesnakes SET food_eaten = CASE WHEN leaderboard_entry_id=$1 THEN 2 ELSE 3 END
                     WHERE game_id=(SELECT game_id FROM leaderboard_games WHERE leaderboard_game_id=$2)")
            .bind(a).bind(lb_game).execute(&pool).await?;

        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);

        // Hold entry a so the first run is parked mid-transaction (its COUNTs
        // already read 0), then start the second run: it also reads COUNT = 0
        // under READ COMMITTED because the first run is uncommitted.
        let mut holder = pool.begin().await?;
        leaderboard::get_entry_for_update_by_id(&mut *holder, a).await?;

        let first_state = state.clone();
        let first = tokio::spawn(async move { update_ratings(&first_state, lb_game).await });
        wait_for_lock_waiters(&pool, 1).await?;
        let second_state = state.clone();
        let second = tokio::spawn(async move { update_ratings(&second_state, lb_game).await });
        wait_for_lock_waiters(&pool, 2).await?;
        holder.rollback().await?;

        let (first, second) = tokio::time::timeout(Duration::from_secs(30), async {
            (first.await, second.await)
        })
        .await?;
        first??;
        second??;

        let expected =
            crate::scoring::weng_lin::rate_game(&[(25., 8.333, 1, 0.01), (25., 8.333, 2, 0.01)]);
        for (id, rating) in [a, b].into_iter().zip(expected) {
            let actual:(f64,f64,i64,f64)=sqlx::query_as("SELECT public_mu,public_sigma,public_sequence,public_score_after FROM leaderboard_entries JOIN leaderboard_game_results USING(leaderboard_entry_id) WHERE leaderboard_entry_id=$1").bind(id).fetch_one(&pool).await?;
            assert_eq!(
                actual,
                (
                    rating.rating,
                    rating.uncertainty,
                    1,
                    rating.rating - 3. * rating.uncertainty
                )
            );
        }
        for (entry, expected) in [(a, 2_i32), (b, 3)] {
            let (score,food):(i64,i32)=sqlx::query_as(
                "SELECT food_score,food_eaten FROM food_eaten_stats JOIN leaderboard_game_results USING (leaderboard_entry_id)
                 WHERE leaderboard_entry_id=$1 AND leaderboard_game_id=$2")
                .bind(entry).bind(lb_game).fetch_one(&pool).await?;
            assert_eq!((score, food), (i64::from(expected), expected));
        }
        // One application: exactly one result row per snake...
        for id in [a, b] {
            assert_eq!(
                leaderboard::count_game_results_for_entry(&pool, id).await?,
                1
            );
        }
        // ...and every games_played counter incremented exactly once.
        let counters: Vec<(Uuid, i32, i32)> = sqlx::query_as(
            "SELECT le.leaderboard_entry_id, le.games_played, wr.games_played \
             FROM leaderboard_entries le \
             JOIN win_rate_stats wr USING (leaderboard_entry_id) \
             WHERE le.leaderboard_entry_id = ANY($1)",
        )
        .bind(&[a, b][..])
        .fetch_all(&pool)
        .await?;
        assert_eq!(counters.len(), 2);
        for (id, games, wr_games) in counters {
            assert_eq!((games, wr_games), (1, 1), "entry {id} scored exactly once");
        }
        Ok(())
    }

    /// Two snakes that die on the same final turn share first place. That is a
    /// draw: neither gets a win, and equally rated snakes keep their mu.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn shared_first_place_rates_as_a_draw(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 16400).await?;
        let snake_a = create_snake(&pool, user_id, "snake-a").await?;
        let snake_b = create_snake(&pool, user_id, "snake-b").await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Draw Board",
        )
        .fetch_one(&pool)
        .await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        state.scoring = std::sync::Arc::new(scoring);
        let mut entries = Vec::new();
        for snake_id in [snake_a, snake_b] {
            let entry = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_id)
                .await?
                .expect("live snake joins");
            for algo in state.scoring.algorithms() {
                algo.initialize_entry(&pool, entry.leaderboard_entry_id)
                    .await?;
            }
            entries.push(entry);
        }
        let (a, b) = (
            entries[0].leaderboard_entry_id,
            entries[1].leaderboard_entry_id,
        );

        let draw = finished_game(&pool, leaderboard_id, &[(a, 1), (b, 1)]).await?;
        update_ratings(&state, draw).await?;

        for entry in &entries {
            let id = entry.leaderboard_entry_id;
            let row = sqlx::query!(
                "SELECT le.mu, le.games_played, le.first_place_finishes, wr.wins, wr.games_played AS wr_games
                 FROM leaderboard_entries le
                 JOIN win_rate_stats wr USING (leaderboard_entry_id)
                 WHERE le.leaderboard_entry_id = $1",
                id,
            )
            .fetch_one(&pool)
            .await?;
            assert_eq!(row.games_played, 1);
            assert_eq!(row.first_place_finishes, 0, "a draw is not a win");
            assert_eq!((row.wins, row.wr_games), (0, 1), "a draw is not a win");
            assert!(
                (row.mu - entry.mu).abs() < 1e-9,
                "equals who draw keep their mu: {} -> {}",
                entry.mu,
                row.mu
            );
        }

        let a_won = finished_game(&pool, leaderboard_id, &[(a, 1), (b, 2)]).await?;
        update_ratings(&state, a_won).await?;
        let wins = sqlx::query!(
            "SELECT le.leaderboard_entry_id, le.first_place_finishes, wr.wins
             FROM leaderboard_entries le
             JOIN win_rate_stats wr USING (leaderboard_entry_id)
             WHERE le.leaderboard_entry_id = ANY($1)",
            &[a, b][..],
        )
        .fetch_all(&pool)
        .await?
        .into_iter()
        .map(|row| {
            (
                row.leaderboard_entry_id,
                (row.first_place_finishes, row.wins),
            )
        })
        .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(wins[&a], (1, 1));
        assert_eq!(wins[&b], (0, 0));
        Ok(())
    }

    async fn rating_state(pool: &PgPool) -> cja::Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT ROW(e.*,r.*)::text FROM leaderboard_entries e LEFT JOIN leaderboard_game_results r USING(leaderboard_entry_id) ORDER BY e.leaderboard_entry_id,r.leaderboard_game_result_id").fetch_all(pool).await?)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pipeline_dual_writes_once_per_game(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 30200).await?;
        let snake_a = create_snake(&pool, user_id, "smoothed-a").await?;
        let snake_b = create_snake(&pool, user_id, "smoothed-b").await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Smoothed Board",
        )
        .fetch_one(&pool)
        .await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        let a = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_a)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;
        let b = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_b)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;

        let mut entries = vec![
            (leaderboard::get_entry_by_id(&pool, a).await?.unwrap(), 1),
            (leaderboard::get_entry_by_id(&pool, b).await?.unwrap(), 2),
        ];
        for round in 1..=3 {
            let end = if round == 3 { 3_i64 } else { 1 };
            sqlx::query("UPDATE leaderboard_entries SET boost_until_sequence=$2 WHERE leaderboard_entry_id=$1").bind(a).bind(end).execute(&pool).await?;
            let control =
                crate::scoring::weng_lin::calculate_rating_updates(&entries, &Default::default());
            let expected = crate::scoring::weng_lin::calculate_rating_updates(
                &entries,
                &std::collections::HashMap::from([(a, end)]),
            );
            let game = finished_game(
                &pool,
                leaderboard_id,
                &[(a, entries[0].1), (b, entries[1].1)],
            )
            .await?;
            update_ratings(&state, game).await?;
            for ((entry, rank), update) in entries.iter_mut().zip(expected) {
                let id = entry.leaderboard_entry_id;
                let public_before = (entry.public_mu, entry.public_sigma);
                *entry = leaderboard::get_entry_by_id(&pool, id).await?.unwrap();
                assert_eq!(entry.games_played, round);
                let live = control
                    .iter()
                    .find(|u| u.leaderboard_entry_id == id)
                    .unwrap();
                assert_eq!((entry.mu, entry.sigma), (live.new_mu, live.new_sigma));
                let tau:f64=sqlx::query_scalar("SELECT public_tau FROM leaderboard_game_results WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2").bind(game).bind(id).fetch_one(&pool).await?;
                assert_eq!(
                    tau,
                    if id == a && round != 2 {
                        arena::rating_math::PEAK_TAU
                    } else {
                        0.01
                    }
                );
                assert_eq!((entry.mu, entry.sigma), (update.new_mu, update.new_sigma));
                assert_eq!(
                    (entry.public_mu, entry.public_sigma),
                    (update.new_public_mu, update.new_public_sigma)
                );
                let (
                    seq,
                    score,
                    mu0,
                    s0,
                    mu1,
                    s1,
                    mu_before,
                    mu_after,
                    sigma_before,
                    sigma_after,
                    change,
                ): (i64, f64, f64, f64, f64, f64, f64, f64, f64, f64, f64) = sqlx::query_as(
                    "SELECT public_sequence, public_score_after,
                        public_mu_before, public_sigma_before, public_mu_after, public_sigma_after,
                        mu_before, mu_after, sigma_before, sigma_after, display_score_change
                     FROM leaderboard_game_results
                     WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2",
                )
                .bind(game)
                .bind(id)
                .fetch_one(&pool)
                .await?;
                assert_eq!(
                    (seq, score),
                    (
                        i64::from(round),
                        update.new_public_mu - 3. * update.new_public_sigma
                    )
                );
                assert_eq!((mu0, s0), public_before);
                assert_eq!(
                    (update.old_public_mu, update.old_public_sigma),
                    public_before
                );
                assert_eq!((mu1, s1), (update.new_public_mu, update.new_public_sigma));
                assert!((score - (mu1 - 3. * s1)).abs() < 1e-9);
                assert_eq!(
                    (mu_before, mu_after, sigma_before, sigma_after, change),
                    (
                        update.old_mu,
                        update.new_mu,
                        update.old_sigma,
                        update.new_sigma,
                        update.display_score_change
                    )
                );
                *rank = 3 - *rank;
            }
            let before = rating_state(&pool).await?;
            assert_eq!(before.len(), 2 * round as usize);
            update_ratings(&state, game).await?;
            assert_eq!(before, rating_state(&pool).await?);
        }
        Ok(())
    }

    type AuditRow = (Uuid, f64, f64, f64, f64, f64);

    /// `(entry, public_mu_before, public_sigma_before, public_mu_after,
    /// public_sigma_after, public_score_after)` for every result of a game.
    async fn audit_rows(pool: &PgPool, game: Uuid) -> cja::Result<Vec<AuditRow>> {
        Ok(sqlx::query_as(
            "SELECT leaderboard_entry_id, public_mu_before, public_sigma_before,
                public_mu_after, public_sigma_after, public_score_after
             FROM leaderboard_game_results WHERE leaderboard_game_id=$1
             ORDER BY leaderboard_entry_id",
        )
        .bind(game)
        .fetch_all(pool)
        .await?)
    }

    async fn public_pairs(
        pool: &PgPool,
        ids: &[Uuid],
    ) -> cja::Result<std::collections::HashMap<Uuid, (f64, f64)>> {
        let rows: Vec<(Uuid, f64, f64)> = sqlx::query_as(
            "SELECT leaderboard_entry_id, public_mu, public_sigma FROM leaderboard_entries
             WHERE leaderboard_entry_id = ANY($1)",
        )
        .bind(ids)
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, mu, sigma)| (id, (mu, sigma)))
            .collect())
    }

    /// Rate `game` and assert every result row carries the entry's public
    /// pair from just before and just after the game.
    async fn rate_and_check_audit(
        state: &AppState,
        game: Uuid,
        seats: &[Uuid],
    ) -> cja::Result<Vec<AuditRow>> {
        let pool = &state.db;
        let before = public_pairs(pool, seats).await?;
        update_ratings(state, game).await?;
        let after = public_pairs(pool, seats).await?;
        let rows = audit_rows(pool, game).await?;
        assert_eq!(rows.len(), seats.len());
        for &(id, mu0, s0, mu1, s1, score) in &rows {
            for value in [mu0, s0, mu1, s1, score] {
                assert!(value.is_finite());
            }
            assert_eq!((mu0, s0), before[&id]);
            assert_eq!((mu1, s1), after[&id]);
            assert_ne!((mu0, s0), (mu1, s1));
            assert!((score - (mu1 - 3. * s1)).abs() < 1e-9);
        }
        Ok(rows)
    }

    /// Delete an entry the way an account deletion does: its seats fall back
    /// to the snake id and its results cascade away.
    async fn delete_entry(pool: &PgPool, id: Uuid) -> cja::Result<()> {
        sqlx::query("UPDATE game_battlesnakes SET leaderboard_entry_id=NULL,battlesnake_id=(SELECT battlesnake_id FROM leaderboard_entries WHERE leaderboard_entry_id=$1) WHERE leaderboard_entry_id=$1").bind(id).execute(pool).await?;
        sqlx::query("DELETE FROM leaderboard_entries WHERE leaderboard_entry_id=$1")
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn live_writes_store_public_audit_pairs(pool: PgPool) -> cja::Result<()> {
        let (state, board, [a, b, c, d, e]) =
            crate::public_rating_replay::tests::setup(&pool).await?;

        // (a) A four-seat game with a tie for second.
        let tied = finished_game(&pool, board, &[(a, 1), (b, 2), (c, 2), (d, 4)]).await?;
        let first = rate_and_check_audit(&state, tied, &[a, b, c, d]).await?;
        for &(_, mu0, s0, ..) in &first {
            assert_eq!((mu0, s0), (25.0, 8.333));
        }
        let tie: Vec<_> = first
            .iter()
            .filter(|r| r.0 == b || r.0 == c)
            .map(|r| (r.3, r.4))
            .collect();
        assert_eq!(tie[0], tie[1]);

        // (b) Continuity: a's next game starts from its previous after-pair.
        let duel = finished_game(&pool, board, &[(a, 2), (b, 1)]).await?;
        let second = rate_and_check_audit(&state, duel, &[a, b]).await?;
        let a_first = first.iter().find(|r| r.0 == a).unwrap();
        let a_second = second.iter().find(|r| r.0 == a).unwrap();
        assert_eq!((a_second.1, a_second.2), (a_first.3, a_first.4));

        // (c) An opponent deleted before rating: the survivors still get pairs.
        let depleted = finished_game(&pool, board, &[(a, 1), (c, 2), (e, 3)]).await?;
        delete_entry(&pool, e).await?;
        let survivors = rate_and_check_audit(&state, depleted, &[a, c]).await?;
        assert_eq!(survivors.len(), 2);
        let a_third = survivors.iter().find(|r| r.0 == a).unwrap();
        assert_eq!((a_third.1, a_third.2), (a_second.3, a_second.4));

        // (d) Deleting b after rating leaves singleton results whose pairs stay.
        let mut kept: Vec<AuditRow> = Vec::new();
        for game in [tied, duel] {
            kept.extend(
                audit_rows(&pool, game)
                    .await?
                    .into_iter()
                    .filter(|r| r.0 != b),
            );
        }
        delete_entry(&pool, b).await?;
        let mut remaining = Vec::new();
        for game in [tied, duel] {
            remaining.extend(audit_rows(&pool, game).await?);
        }
        assert_eq!(remaining.len(), 4);
        assert!(remaining.iter().all(|r| r.0 != b));
        assert_eq!(remaining, kept);
        assert_eq!(audit_rows(&pool, duel).await?.len(), 1);

        // (e) The live-written history satisfies replay verification as-is.
        crate::public_rating_replay::verify(&mut *pool.acquire().await?).await?;
        crate::public_rating_replay::replay(&pool).await?;
        Ok(())
    }

    /// The rating pipeline writes the smoothed public-ranking score inside
    /// the rating transaction (DEV-3020): after a game it equals the mean of
    /// the entry's `leaderboard_game_results` rows, a re-run of the same
    /// game changes nothing (the DEV-2174 rollback path never commits a
    /// partial recompute), and a second game with the opposite outcome moves
    /// the smoothed score exactly half as far as the raw score — the lag
    /// property, by construction, with no Weng-Lin sequence tuning.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pipeline_writes_smoothed_score_idempotently_and_lags(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 30200).await?;
        let snake_a = create_snake(&pool, user_id, "smoothed-a").await?;
        let snake_b = create_snake(&pool, user_id, "smoothed-b").await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Smoothed Board",
        )
        .fetch_one(&pool)
        .await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        let a = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_a)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;
        let b = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_b)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;

        let first = finished_game(&pool, leaderboard_id, &[(a, 1), (b, 2)]).await?;
        update_ratings(&state, first).await?;

        // The pipeline wrote the mean of each entry's result rows (the
        // trailing window contains exactly this game's row).
        for id in [a, b] {
            let smoothed: f64 = sqlx::query_scalar(
                "SELECT smoothed_score FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            let mean: f64 = sqlx::query_scalar(
                "SELECT AVG(mu_after - 3.0 * sigma_after)
                 FROM leaderboard_game_results WHERE leaderboard_entry_id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            assert!(
                (smoothed - mean).abs() < 1e-9,
                "entry {id}: {smoothed} vs {mean}"
            );
        }

        // Re-run the same game: the idempotent skip writes nothing.
        let before: Vec<(Uuid, f64)> = sqlx::query_as(
            "SELECT leaderboard_entry_id, smoothed_score FROM leaderboard_entries
             WHERE leaderboard_entry_id = ANY($1) ORDER BY leaderboard_entry_id",
        )
        .bind(&[a, b][..])
        .fetch_all(&pool)
        .await?;
        update_ratings(&state, first).await?;
        let after: Vec<(Uuid, f64)> = sqlx::query_as(
            "SELECT leaderboard_entry_id, smoothed_score FROM leaderboard_entries
             WHERE leaderboard_entry_id = ANY($1) ORDER BY leaderboard_entry_id",
        )
        .bind(&[a, b][..])
        .fetch_all(&pool)
        .await?;
        assert_eq!(before, after);

        // A second duel with the opposite outcome: the smoothed score is
        // exactly the midpoint of the two rows' display values — half the
        // raw move — while the raw display score tracks the latest row.
        let second = finished_game(&pool, leaderboard_id, &[(a, 2), (b, 1)]).await?;
        update_ratings(&state, second).await?;
        for id in [a, b] {
            let xs: Vec<f64> = sqlx::query_scalar(
                "SELECT mu_after - 3.0 * sigma_after FROM leaderboard_game_results
                 WHERE leaderboard_entry_id = $1 ORDER BY created_at",
            )
            .bind(id)
            .fetch_all(&pool)
            .await?;
            assert_eq!(xs.len(), 2, "entry {id} rated exactly twice");
            let smoothed: f64 = sqlx::query_scalar(
                "SELECT smoothed_score FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            assert!(
                (smoothed - (xs[0] + xs[1]) / 2.0).abs() < 1e-9,
                "entry {id}"
            );
            let raw_second: f64 = sqlx::query_scalar(
                "SELECT mu_after - 3.0 * sigma_after FROM leaderboard_game_results
                 WHERE leaderboard_entry_id = $1 AND leaderboard_game_id = $2",
            )
            .bind(id)
            .bind(second)
            .fetch_one(&pool)
            .await?;
            let display: f64 = sqlx::query_scalar(
                "SELECT display_score FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            assert!(
                (display - raw_second).abs() < 1e-9,
                "raw tracks the latest row"
            );
        }
        Ok(())
    }

    /// Food scoring credits exactly the count the game runner recorded on
    /// `game_battlesnakes`, and nothing for a snake with no recorded count.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn food_score_comes_from_recorded_food_eaten(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 233).await?;
        let eater = create_snake(&pool, user_id, "eater").await?;
        let unrecorded = create_snake(&pool, user_id, "unrecorded").await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Food Board",
        )
        .fetch_one(&pool)
        .await?;
        let a = leaderboard::get_or_create_entry(&pool, leaderboard_id, eater)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;
        let b = leaderboard::get_or_create_entry(&pool, leaderboard_id, unrecorded)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;

        let lb_game = finished_game(&pool, leaderboard_id, &[(a, 1), (b, 2)]).await?;
        sqlx::query!(
            "UPDATE game_battlesnakes SET food_eaten = 7 WHERE leaderboard_entry_id = $1",
            a,
        )
        .execute(&pool)
        .await?;

        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        update_ratings(&state, lb_game).await?;

        let eater_score = FoodEatenScoring.get_entry_score(&pool, a).await?;
        assert_eq!(eater_score.map(|s| s.score), Some(7.0));
        let unrecorded_score = FoodEatenScoring.get_entry_score(&pool, b).await?;
        assert_eq!(unrecorded_score.map_or(0.0, |s| s.score), 0.0);

        let per_game: Vec<(Uuid, i32)> = sqlx::query_as(
            "SELECT leaderboard_entry_id, food_eaten FROM leaderboard_game_results
             WHERE leaderboard_game_id = $1 ORDER BY food_eaten DESC",
        )
        .bind(lb_game)
        .fetch_all(&pool)
        .await?;
        assert_eq!(per_game, vec![(a, 7), (b, 0)]);
        Ok(())
    }
    /// DEV-2174, fix item 2: re-processing an already-rated game must
    /// report `false` so the caller rolls back, and must leave every
    /// counter untouched.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn weng_lin_second_application_reports_false_and_writes_nothing(
        pool: PgPool,
    ) -> cja::Result<()> {
        let user_id = create_user(&pool, 21741).await?;
        let snake_a = create_snake(&pool, user_id, "snake-a").await?;
        let snake_b = create_snake(&pool, user_id, "snake-b").await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Already-Applied Board",
        )
        .fetch_one(&pool)
        .await?;
        let a = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_a)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;
        let b = leaderboard::get_or_create_entry(&pool, leaderboard_id, snake_b)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;

        let lb_game = finished_game(&pool, leaderboard_id, &[(a, 1), (b, 2)]).await?;

        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        update_ratings(&state, lb_game).await?;

        let original = rating_state(&pool).await?;
        let before: Vec<(Uuid, i32, i32, i32, f64)> = sqlx::query_as(
            "SELECT leaderboard_entry_id, games_played, first_place_finishes, \
                    non_first_finishes, mu \
             FROM leaderboard_entries WHERE leaderboard_entry_id = ANY($1) \
             ORDER BY leaderboard_entry_id",
        )
        .bind(&[a, b][..])
        .fetch_all(&pool)
        .await?;

        // Rebuild the event update_ratings built for the first application.
        let game_id: Uuid = sqlx::query_scalar(
            "SELECT game_id FROM leaderboard_games WHERE leaderboard_game_id = $1",
        )
        .bind(lb_game)
        .fetch_one(&pool)
        .await?;
        let rows: Vec<(Uuid, Uuid, Option<i32>, f64, f64, Uuid)> = sqlx::query_as(
            "SELECT gb.leaderboard_entry_id, le.battlesnake_id, gb.placement, \
                    le.mu, le.sigma, gb.game_battlesnake_id \
             FROM game_battlesnakes gb \
             JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id \
             WHERE gb.game_id = $1 \
             ORDER BY gb.leaderboard_entry_id",
        )
        .bind(game_id)
        .fetch_all(&pool)
        .await?;
        let event = GameResultEvent {
            leaderboard_game_id: lb_game,
            leaderboard_id,
            game_id,
            results: rows
                .into_iter()
                .map(
                    |(
                        leaderboard_entry_id,
                        battlesnake_id,
                        placement,
                        mu,
                        sigma,
                        game_battlesnake_id,
                    )| GameResultEntry {
                        public_mu: 25.,
                        public_sigma: 8.333,
                        games_played: 0,
                        leaderboard_entry_id,
                        battlesnake_id,
                        placement: placement.unwrap_or(2),
                        mu,
                        sigma,
                        game_battlesnake_id,
                    },
                )
                .collect(),
        };

        let mut tx = pool.begin().await?;
        let applied = WengLinScoring.process_game_result(&mut tx, &event).await?;
        assert!(
            !applied,
            "re-processing a rated game must report already-applied"
        );
        tx.rollback().await?;

        assert_eq!(original, rating_state(&pool).await?);
        let after: Vec<(Uuid, i32, i32, i32, f64)> = sqlx::query_as(
            "SELECT leaderboard_entry_id, games_played, first_place_finishes, \
                    non_first_finishes, mu \
             FROM leaderboard_entries WHERE leaderboard_entry_id = ANY($1) \
             ORDER BY leaderboard_entry_id",
        )
        .bind(&[a, b][..])
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            after, before,
            "the rolled-back second application changed nothing"
        );
        for id in [a, b] {
            assert_eq!(
                leaderboard::count_game_results_for_entry(&pool, id).await?,
                1
            );
        }
        // Force the conflict on the second participant after the first insert succeeds.
        let first_id = event.results[0].leaderboard_entry_id;
        sqlx::query("DELETE FROM leaderboard_game_results WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2")
            .bind(lb_game).bind(first_id).execute(&pool).await?;
        let partial = rating_state(&pool).await?;
        let mut tx = pool.begin().await?;
        assert!(!WengLinScoring.process_game_result(&mut tx, &event).await?);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM leaderboard_game_results WHERE leaderboard_game_id=$1"
            )
            .bind(lb_game)
            .fetch_one(&mut *tx)
            .await?,
            2
        );
        tx.rollback().await?;
        assert_eq!(partial, rating_state(&pool).await?);
        Ok(())
    }

    /// What the doubled prod game did to one of its four entries.
    #[derive(Debug, Clone, Copy)]
    struct DoubledEntrySpec {
        placement: i32,
        /// Food recorded on the doubled game's game_battlesnakes row
        /// (None = left NULL: the snake ate nothing / was never recorded).
        /// i32 because game_battlesnakes.food_eaten and
        /// leaderboard_game_results.food_eaten are both INT (Int4 in the
        /// sqlx macros); convert with i64::from when binding into the
        /// BIGINT food_score corruption macro.
        food_eaten: Option<i32>,
        /// Whether the simulated second application drifts this entry.
        /// In the 5fe9fddf fixture the placement-4 snake is left healthy
        /// as an in-game control; in d02f3e8a all four drifted.
        corrupted: bool,
    }

    /// Shared body of the repair-migration regression tests (DEV-2174 and
    /// DEV-2218). Recreates a doubled prod game under its real
    /// leaderboard_game_id, corrupts the counters by simulating the second
    /// application, then runs the real migration file and asserts every
    /// counter returns to the single-application snapshot, that the repair
    /// is idempotent, and that all five DEV-2174 invariants hold. a and b
    /// carry a prior opposite-outcome game so their scores are 50% (not the
    /// degenerate 100%/0% of a single-game entry) and the score assertions
    /// can actually fail.
    async fn assert_migration_backs_out_second_application(
        pool: &PgPool,
        migration_sql: &'static str,
        doubled_game_id: Uuid,
        specs: &[DoubledEntrySpec; 4],
    ) -> cja::Result<()> {
        let user_id = create_user(pool, 21742).await?;
        let mut snake_ids = Vec::new();
        for name in [
            "repair-a", "repair-b", "repair-c", "repair-d", "repair-e", "repair-f",
        ] {
            snake_ids.push(create_snake(pool, user_id, name).await?);
        }
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            "Repair Board",
        )
        .fetch_one(pool)
        .await?;
        let mut ids = Vec::new();
        for snake_id in &snake_ids {
            ids.push(
                leaderboard::get_or_create_entry(pool, leaderboard_id, *snake_id)
                    .await?
                    .expect("live snake joins")
                    .leaderboard_entry_id,
            );
        }
        let [a, b, c, d, e, f] = [ids[0], ids[1], ids[2], ids[3], ids[4], ids[5]];

        assert_eq!(
            specs.iter().filter(|s| s.placement == 1).count(),
            1,
            "fixture needs a single outright winner"
        );
        assert!(
            specs[0].corrupted && specs[1].corrupted,
            "prior-game entries must be corrupted so the score check bites"
        );

        // A prior game with the OPPOSITE outcome for a and b (b beat a),
        // rated through update_ratings. Without it, every doubled-game
        // entry has played exactly one game: a sits at 100% and b at 0%
        // both before and after the double-apply, so `after == before` on
        // score would pass even if the migration never recomputed it. With
        // the prior game a is at 50% before / 66.67% corrupted / 50%
        // repaired, and b at 50% / 33.33% / 50% — the score check bites.
        // No food is set on this game, so every food value in the DB got
        // there through update_ratings (prior rows stay NULL — food_eaten
        // is NULL by default and FoodEatenScoring skips NULL/0). a's and
        // b's result-row count is now 2, so the migration's
        // `games_played = count + 1` guard still matches after corruption
        // (3 = 2 + 1).
        let prior = finished_game(pool, leaderboard_id, &[(b, 1), (a, 2)]).await?;

        // The doubled prod game, recreated with its real leaderboard_game_id
        // so the migration's keyed guards match it: placements and food
        // come from the specs (the prod evidence for that game).
        finished_game_with_lb_game_id(
            pool,
            leaderboard_id,
            doubled_game_id,
            &[
                (a, specs[0].placement),
                (b, specs[1].placement),
                (c, specs[2].placement),
                (d, specs[3].placement),
            ],
        )
        .await?;
        for (i, spec) in specs.iter().enumerate() {
            if let Some(food) = spec.food_eaten {
                // Scoped to the doubled game's game_id: a and b each also
                // have a prior-game game_battlesnakes row, and an unscoped
                // UPDATE would hand-set food on that row too.
                sqlx::query!(
                    "UPDATE game_battlesnakes SET food_eaten = $2 \
                     WHERE leaderboard_entry_id = $1 \
                       AND game_id = (SELECT game_id FROM leaderboard_games \
                                      WHERE leaderboard_game_id = $3)",
                    ids[i],
                    food,
                    doubled_game_id,
                )
                .execute(pool)
                .await?;
            }
        }
        // A healthy game elsewhere: e wins and eats 5, f loses.
        let healthy = finished_game(pool, leaderboard_id, &[(e, 1), (f, 2)]).await?;
        sqlx::query!(
            "UPDATE game_battlesnakes SET food_eaten = 5 WHERE leaderboard_entry_id = $1",
            e,
        )
        .execute(pool)
        .await?;

        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        update_ratings(&state, prior).await?;
        update_ratings(&state, doubled_game_id).await?;
        update_ratings(&state, healthy).await?;

        // Every counter the double-apply bumped, for one entry. Compared by
        // exact equality — the repaired score is recomputed with the same
        // double-precision expression the writer uses, over the same values.
        #[derive(Debug, Clone, Copy, PartialEq)]
        struct Counters {
            games_played: i32,
            first_place_finishes: i32,
            non_first_finishes: i32,
            wr_games_played: i32,
            wins: i32,
            losses: i32,
            score: f64,
            food_score: Option<i64>,
        }

        #[derive(Debug, sqlx::FromRow)]
        struct CounterRow {
            leaderboard_entry_id: Uuid,
            games_played: i32,
            first_place_finishes: i32,
            non_first_finishes: i32,
            wr_games_played: i32,
            wins: i32,
            losses: i32,
            score: f64,
            food_score: Option<i64>,
        }

        async fn read_counters(
            pool: &PgPool,
            ids: &[Uuid],
        ) -> cja::Result<std::collections::HashMap<Uuid, Counters>> {
            let rows: Vec<CounterRow> = sqlx::query_as(
                "SELECT le.leaderboard_entry_id, le.games_played, \
                            le.first_place_finishes, le.non_first_finishes, \
                            wr.games_played AS wr_games_played, wr.wins, wr.losses, wr.score, fe.food_score \
                     FROM leaderboard_entries le \
                     JOIN win_rate_stats wr USING (leaderboard_entry_id) \
                     LEFT JOIN food_eaten_stats fe USING (leaderboard_entry_id) \
                     WHERE le.leaderboard_entry_id = ANY($1)",
            )
            .bind(ids)
            .fetch_all(pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|row| {
                    (
                        row.leaderboard_entry_id,
                        Counters {
                            games_played: row.games_played,
                            first_place_finishes: row.first_place_finishes,
                            non_first_finishes: row.non_first_finishes,
                            wr_games_played: row.wr_games_played,
                            wins: row.wins,
                            losses: row.losses,
                            score: row.score,
                            food_score: row.food_score,
                        },
                    )
                })
                .collect())
        }

        // Before the double-apply: a and b are each 1W-1L (50%), c/d lost
        // the doubled game, e won the healthy game.
        let before = read_counters(pool, &ids).await?;

        // Simulate main's double-apply on the corrupted entries only (a
        // non-corrupted doubled-game entry stays healthy as the in-game
        // consistent control; e, f are the other-game controls). This is
        // what the second concurrent run wrote before its result inserts
        // were swallowed by ON CONFLICT DO NOTHING.
        let winners: Vec<Uuid> = specs
            .iter()
            .zip(&ids)
            .filter(|(s, _)| s.corrupted && s.placement == 1)
            .map(|(_, id)| *id)
            .collect();
        let losers: Vec<Uuid> = specs
            .iter()
            .zip(&ids)
            .filter(|(s, _)| s.corrupted && s.placement != 1)
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(winners.len(), 1, "fixture must corrupt the outright winner");
        sqlx::query!(
            "UPDATE leaderboard_entries SET games_played = games_played + 1, \
             first_place_finishes = first_place_finishes + 1 \
             WHERE leaderboard_entry_id = $1",
            winners[0],
        )
        .execute(pool)
        .await?;
        sqlx::query!(
            "UPDATE leaderboard_entries SET games_played = games_played + 1, \
             non_first_finishes = non_first_finishes + 1 \
             WHERE leaderboard_entry_id = ANY($1)",
            &losers[..],
        )
        .execute(pool)
        .await?;
        sqlx::query!(
            "UPDATE win_rate_stats SET games_played = games_played + 1, wins = wins + 1, \
             score = (wins + 1)::double precision / (games_played + 1)::double precision * 100.0, \
             updated_at = NOW() WHERE leaderboard_entry_id = $1",
            winners[0],
        )
        .execute(pool)
        .await?;
        sqlx::query!(
            "UPDATE win_rate_stats SET games_played = games_played + 1, losses = losses + 1, \
             score = wins::double precision / (games_played + 1)::double precision * 100.0, \
             updated_at = NOW() WHERE leaderboard_entry_id = ANY($1)",
            &losers[..],
        )
        .execute(pool)
        .await?;
        for (i, spec) in specs.iter().enumerate() {
            if let Some(food) = spec.food_eaten
                && spec.corrupted
            {
                sqlx::query!(
                    "UPDATE food_eaten_stats SET food_score = food_score + $2 \
                     WHERE leaderboard_entry_id = $1",
                    ids[i],
                    i64::from(food),
                )
                .execute(pool)
                .await?;
            }
        }

        let corrupted = read_counters(pool, &ids).await?;
        // The simulation must really have moved every corrupted counter —
        // otherwise the repair assertions below are vacuous.
        for (i, spec) in specs.iter().enumerate() {
            if spec.corrupted {
                assert_ne!(
                    corrupted[&ids[i]], before[&ids[i]],
                    "corruption applied to {}",
                    ids[i]
                );
            }
        }
        // Score must have moved too (a: 66.67% vs 50%; b: 33.33% vs 50%),
        // or the migration's score recomputation could never fail the
        // final equality check.
        assert_ne!(corrupted[&a].score, before[&a].score, "a's score moved");
        assert_ne!(corrupted[&b].score, before[&b].score, "b's score moved");
        for (i, spec) in specs.iter().enumerate() {
            if !spec.corrupted {
                assert_eq!(
                    corrupted[&ids[i]], before[&ids[i]],
                    "in-game control {} untouched by corruption",
                    ids[i]
                );
            }
        }
        assert_eq!(
            corrupted[&e], before[&e],
            "other-game control e untouched by corruption"
        );

        // The REAL migration file — not a copy.
        sqlx::raw_sql(migration_sql).execute(pool).await?;

        let after = read_counters(pool, &ids).await?;
        assert_eq!(
            after, before,
            "every counter repaired to the single-application snapshot"
        );

        // Idempotent: a second run changes nothing.
        sqlx::raw_sql(migration_sql).execute(pool).await?;
        let again = read_counters(pool, &ids).await?;
        assert_eq!(again, before, "repair is idempotent");

        // The tasks' success-criteria invariants hold for all six entries.
        let drifted_entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM leaderboard_entries le \
             WHERE le.leaderboard_entry_id = ANY($1) \
               AND le.games_played <> (SELECT count(*) FROM leaderboard_game_results r \
                                       WHERE r.leaderboard_entry_id = le.leaderboard_entry_id)",
        )
        .bind(&ids[..])
        .fetch_one(pool)
        .await?;
        assert_eq!(
            drifted_entries, 0,
            "leaderboard_entries.games_played = count(results)"
        );

        let drifted_wr: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM win_rate_stats wr \
             WHERE wr.leaderboard_entry_id = ANY($1) \
               AND wr.games_played <> (SELECT count(*) FROM leaderboard_game_results r \
                                       WHERE r.leaderboard_entry_id = wr.leaderboard_entry_id)",
        )
        .bind(&ids[..])
        .fetch_one(pool)
        .await?;
        assert_eq!(
            drifted_wr, 0,
            "win_rate_stats.games_played = count(results)"
        );

        let drifted_split: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM leaderboard_entries le \
             WHERE le.leaderboard_entry_id = ANY($1) \
               AND le.games_played <> le.first_place_finishes + le.non_first_finishes",
        )
        .bind(&ids[..])
        .fetch_one(pool)
        .await?;
        assert_eq!(
            drifted_split, 0,
            "leaderboard_entries.games_played = first_place_finishes + non_first_finishes"
        );

        let drifted_wl: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM win_rate_stats wr \
             WHERE wr.leaderboard_entry_id = ANY($1) \
               AND wr.wins + wr.losses <> wr.games_played",
        )
        .bind(&ids[..])
        .fetch_one(pool)
        .await?;
        assert_eq!(drifted_wl, 0, "win_rate_stats.wins + losses = games_played");

        let drifted_food: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM leaderboard_entries le \
             LEFT JOIN food_eaten_stats fe USING (leaderboard_entry_id) \
             WHERE le.leaderboard_entry_id = ANY($1) \
               AND COALESCE(fe.food_score, 0) <> COALESCE( \
                     (SELECT SUM(r.food_eaten) FROM leaderboard_game_results r \
                      WHERE r.leaderboard_entry_id = le.leaderboard_entry_id), 0)",
        )
        .bind(&ids[..])
        .fetch_one(pool)
        .await?;
        assert_eq!(
            drifted_food, 0,
            "food_eaten_stats.food_score = sum(food_eaten) (missing row counts as 0)"
        );
        Ok(())
    }

    /// The repair migration backs out exactly the second application of the
    /// doubled game, on every counter, and is idempotent. Executes the real
    /// migration file, not a copy. a and b carry a prior opposite-outcome
    /// game so their scores are 50% (not the degenerate 100%/0% of a
    /// single-game entry) and the score assertions can actually fail.
    /// (DEV-2174's game; the body lives in the shared helper.)
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn repair_migration_backs_out_second_application_exactly(
        pool: PgPool,
    ) -> cja::Result<()> {
        assert_migration_backs_out_second_application(
            &pool,
            include_str!("../../migrations/20261107170600_repair_double_applied_ratings.up.sql"),
            Uuid::parse_str("5fe9fddf-5a77-4c88-9ddd-05a3fbf9e175")
                .wrap_err("DEV-2174 fixture UUID")?,
            &[
                DoubledEntrySpec {
                    placement: 1,
                    food_eaten: Some(10),
                    corrupted: true,
                },
                DoubledEntrySpec {
                    placement: 2,
                    food_eaten: Some(8),
                    corrupted: true,
                },
                DoubledEntrySpec {
                    placement: 3,
                    food_eaten: Some(1),
                    corrupted: true,
                },
                DoubledEntrySpec {
                    placement: 4,
                    food_eaten: None,
                    corrupted: false,
                },
            ],
        )
        .await
    }

    /// DEV-2218: the second doubled prod game, d02f3e8a-e8fe-47fd-87d1-
    /// e2e2ac8a2256 (scored twice 2026-11-08T00:55:10Z, just before #322
    /// deployed). All four entries drifted this time — everyone ate
    /// (36/32/10/4) — so all four are corrupted; e and f remain the
    /// healthy-game controls.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn second_repair_migration_backs_out_d02f3e8a_exactly(pool: PgPool) -> cja::Result<()> {
        assert_migration_backs_out_second_application(
            &pool,
            include_str!(
                "../../migrations/20261108120500_repair_second_double_applied_ratings.up.sql"
            ),
            Uuid::parse_str("d02f3e8a-e8fe-47fd-87d1-e2e2ac8a2256")
                .wrap_err("DEV-2218 fixture UUID")?,
            &[
                DoubledEntrySpec {
                    placement: 1,
                    food_eaten: Some(36),
                    corrupted: true,
                },
                DoubledEntrySpec {
                    placement: 2,
                    food_eaten: Some(32),
                    corrupted: true,
                },
                DoubledEntrySpec {
                    placement: 3,
                    food_eaten: Some(10),
                    corrupted: true,
                },
                DoubledEntrySpec {
                    placement: 4,
                    food_eaten: Some(4),
                    corrupted: true,
                },
            ],
        )
        .await
    }
}
