use async_trait::async_trait;
use color_eyre::eyre::Context as _;
use sqlx::PgPool;
use uuid::Uuid;

use super::{EntryScore, GameResultEvent, ScoringAlgorithm};

/// Win Rate scoring algorithm implementation.
pub struct WinRateScoring;

#[async_trait]
impl ScoringAlgorithm for WinRateScoring {
    fn key(&self) -> &'static str {
        "win_rate"
    }

    fn display_name(&self) -> &'static str {
        "Win Rate"
    }

    fn score_column_name(&self) -> &'static str {
        "Win %"
    }

    async fn initialize_entry(&self, pool: &PgPool, leaderboard_entry_id: Uuid) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO win_rate_stats (leaderboard_entry_id) \
             VALUES ($1) \
             ON CONFLICT (leaderboard_entry_id) DO NOTHING",
            leaderboard_entry_id,
        )
        .execute(pool)
        .await
        .wrap_err("Failed to initialize win_rate_stats entry")?;

        Ok(())
    }

    async fn initialize_entries(&self, pool: &PgPool, entry_ids: &[Uuid]) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO win_rate_stats (leaderboard_entry_id) \
             SELECT id FROM unnest($1::uuid[]) AS u(id) \
             ON CONFLICT (leaderboard_entry_id) DO NOTHING",
            entry_ids,
        )
        .execute(pool)
        .await
        .wrap_err("Failed to initialize win_rate_stats entry")?;

        Ok(())
    }

    async fn process_game_result(
        &self,
        conn: &mut sqlx::PgConnection,
        event: &GameResultEvent,
    ) -> cja::Result<bool> {
        let winner = event
            .outright_winner()
            .map(|winner| winner.leaderboard_entry_id);
        for result in &event.results {
            let is_win = winner == Some(result.leaderboard_entry_id);

            // Try UPDATE first
            let rows_affected = sqlx::query!(
                "UPDATE win_rate_stats SET \
                    games_played = games_played + 1, \
                    wins = wins + CASE WHEN $2 THEN 1 ELSE 0 END, \
                    losses = losses + CASE WHEN $2 THEN 0 ELSE 1 END, \
                    score = CASE WHEN games_played + 1 > 0 \
                        THEN (wins + CASE WHEN $2 THEN 1 ELSE 0 END)::double precision \
                             / (games_played + 1)::double precision * 100.0 \
                        ELSE 0.0 END, \
                    updated_at = NOW() \
                 WHERE leaderboard_entry_id = $1",
                result.leaderboard_entry_id,
                is_win,
            )
            .execute(&mut *conn)
            .await
            .wrap_err("Failed to update win_rate_stats")?
            .rows_affected();

            // If no row existed, lazily insert then retry
            if rows_affected == 0 {
                sqlx::query!(
                    "INSERT INTO win_rate_stats (leaderboard_entry_id) \
                     VALUES ($1) \
                     ON CONFLICT (leaderboard_entry_id) DO NOTHING",
                    result.leaderboard_entry_id,
                )
                .execute(&mut *conn)
                .await
                .wrap_err("Failed to lazy-insert win_rate_stats")?;

                sqlx::query!(
                    "UPDATE win_rate_stats SET \
                        games_played = games_played + 1, \
                        wins = wins + CASE WHEN $2 THEN 1 ELSE 0 END, \
                        losses = losses + CASE WHEN $2 THEN 0 ELSE 1 END, \
                        score = CASE WHEN games_played + 1 > 0 \
                            THEN (wins + CASE WHEN $2 THEN 1 ELSE 0 END)::double precision \
                                 / (games_played + 1)::double precision * 100.0 \
                            ELSE 0.0 END, \
                        updated_at = NOW() \
                     WHERE leaderboard_entry_id = $1",
                    result.leaderboard_entry_id,
                    is_win,
                )
                .execute(&mut *conn)
                .await
                .wrap_err("Failed to retry update win_rate_stats")?;
            }
        }

        Ok(true)
    }

    // Rankings and the API only use scores. Keep the placement scan on the entry page.
    async fn get_scores(&self, pool: &PgPool, entry_ids: &[Uuid]) -> cja::Result<Vec<EntryScore>> {
        let rows = sqlx::query!(
            "SELECT leaderboard_entry_id, score, wins, losses, games_played \
             FROM win_rate_stats \
             WHERE leaderboard_entry_id = ANY($1)",
            entry_ids as &[Uuid],
        )
        .fetch_all(pool)
        .await
        .wrap_err("Failed to fetch win-rate scores")?;

        Ok(rows
            .into_iter()
            .map(|r| EntryScore {
                leaderboard_entry_id: r.leaderboard_entry_id,
                score: r.score,
                details: vec![
                    ("wins".to_string(), r.wins.to_string()),
                    ("losses".to_string(), r.losses.to_string()),
                    ("games_played".to_string(), r.games_played.to_string()),
                ],
            })
            .collect())
    }

    async fn get_entry_score(
        &self,
        pool: &PgPool,
        leaderboard_entry_id: Uuid,
    ) -> cja::Result<Option<EntryScore>> {
        // Read the stored score and placement details in the same snapshot.
        let row = sqlx::query!(
            r#"WITH recs AS (
                SELECT lgr.leaderboard_entry_id,
                       COUNT(*)::int AS games,
                       COUNT(*) FILTER (WHERE lgr.placement = 1)::int AS firsts,
                       COUNT(*) FILTER (WHERE lgr.placement = 1 AND EXISTS (
                           SELECT 1 FROM leaderboard_game_results tied
                           WHERE tied.leaderboard_game_id = lgr.leaderboard_game_id
                             AND tied.placement = 1
                             AND tied.leaderboard_entry_id <> lgr.leaderboard_entry_id
                       ))::int AS shared_firsts
                FROM leaderboard_game_results lgr
                WHERE lgr.leaderboard_entry_id = $1
                GROUP BY lgr.leaderboard_entry_id
            )
            SELECT wrs.leaderboard_entry_id, wrs.score,
                   COALESCE(recs.firsts, 0) - COALESCE(recs.shared_firsts, 0) AS "wins!",
                   COALESCE(recs.shared_firsts, 0) AS "draws!",
                   COALESCE(recs.games, 0) - COALESCE(recs.firsts, 0) AS "losses!",
                   COALESCE(recs.games, 0) AS "games_played!"
            FROM win_rate_stats wrs
            LEFT JOIN recs ON recs.leaderboard_entry_id = wrs.leaderboard_entry_id
            WHERE wrs.leaderboard_entry_id = $1"#,
            leaderboard_entry_id,
        )
        .fetch_optional(pool)
        .await
        .wrap_err("Failed to fetch win-rate entry score")?;

        Ok(row.map(|r| EntryScore {
            leaderboard_entry_id: r.leaderboard_entry_id,
            score: r.score,
            details: vec![
                ("wins".to_string(), r.wins.to_string()),
                ("draws".to_string(), r.draws.to_string()),
                ("losses".to_string(), r.losses.to_string()),
                ("games_played".to_string(), r.games_played.to_string()),
            ],
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::scoring::ScoringAlgorithm;
    use uuid::Uuid;

    /// Mirrors the SQL score computation in `process_game_result`:
    ///   score = CASE WHEN games_played > 0
    ///     THEN wins::double precision / games_played::double precision * 100.0
    ///     ELSE 0.0 END
    ///
    /// Note: These unit tests validate the formula conceptually but cannot verify
    /// the actual SQL expression. The SQL uses post-increment values
    /// (e.g. `games_played + 1`, `wins + CASE WHEN $2 THEN 1 ELSE 0 END`) inline
    /// in the UPDATE, so the real score computation happens entirely in PostgreSQL.
    /// Integration tests with a live database are needed to fully validate the SQL path.
    fn compute_win_rate(wins: i32, games_played: i32) -> f64 {
        if games_played > 0 {
            wins as f64 / games_played as f64 * 100.0
        } else {
            0.0
        }
    }

    /// Simulates the SQL UPDATE's post-increment score calculation.
    /// In the SQL: after incrementing games_played by 1 and conditionally
    /// incrementing wins, the score is recomputed using the new values.
    /// This function mirrors that post-increment logic for test validation.
    fn compute_win_rate_post_increment(current_wins: i32, current_games: i32, is_win: bool) -> f64 {
        let new_wins = current_wins + if is_win { 1 } else { 0 };
        let new_games = current_games + 1;
        compute_win_rate(new_wins, new_games)
    }

    #[test]
    fn test_win_rate_key() {
        let algo = WinRateScoring;
        assert_eq!(algo.key(), "win_rate");
    }

    #[test]
    fn test_win_rate_display_name() {
        let algo = WinRateScoring;
        assert_eq!(algo.display_name(), "Win Rate");
    }

    #[test]
    fn test_win_rate_score_column_name() {
        let algo = WinRateScoring;
        assert_eq!(algo.score_column_name(), "Win %");
    }

    #[test]
    fn test_win_rate_perfect_record() {
        let rate = compute_win_rate(10, 10);
        assert!(
            (rate - 100.0).abs() < f64::EPSILON,
            "10 wins out of 10 games should be 100%, got {}",
            rate
        );
    }

    #[test]
    fn test_win_rate_no_wins() {
        let rate = compute_win_rate(0, 10);
        assert!(
            rate.abs() < f64::EPSILON,
            "0 wins out of 10 games should be 0%, got {}",
            rate
        );
    }

    #[test]
    fn test_win_rate_half_wins() {
        let rate = compute_win_rate(5, 10);
        assert!(
            (rate - 50.0).abs() < f64::EPSILON,
            "5 wins out of 10 games should be 50%, got {}",
            rate
        );
    }

    #[test]
    fn test_win_rate_division_by_zero() {
        let rate = compute_win_rate(0, 0);
        assert!(
            rate.abs() < f64::EPSILON,
            "0 games played should return 0.0, not NaN or infinity, got {}",
            rate
        );
    }

    #[test]
    fn test_win_rate_incremental_update() {
        let mut wins = 3;
        let mut games_played = 10;

        let placement = 1;
        games_played += 1;
        if placement == 1 {
            wins += 1;
        }
        let rate = compute_win_rate(wins, games_played);
        assert!(
            (rate - (4.0 / 11.0 * 100.0)).abs() < 1e-10,
            "After winning: 4/11 * 100 = {:.4}, got {:.4}",
            4.0 / 11.0 * 100.0,
            rate
        );

        let placement = 3;
        games_played += 1;
        if placement == 1 {
            wins += 1;
        }
        let rate = compute_win_rate(wins, games_played);
        assert!(
            (rate - (4.0 / 12.0 * 100.0)).abs() < 1e-10,
            "After losing: 4/12 * 100 = {:.4}, got {:.4}",
            4.0 / 12.0 * 100.0,
            rate
        );
    }

    #[test]
    fn test_post_increment_win() {
        // Simulates the SQL: starting with 3 wins / 10 games, then winning
        // SQL computes: (3 + 1) / (10 + 1) * 100.0
        let rate = compute_win_rate_post_increment(3, 10, true);
        let expected = 4.0 / 11.0 * 100.0;
        assert!(
            (rate - expected).abs() < 1e-10,
            "Post-increment win: expected {:.6}, got {:.6}",
            expected,
            rate
        );
    }

    #[test]
    fn test_post_increment_loss() {
        // Simulates the SQL: starting with 3 wins / 10 games, then losing
        // SQL computes: (3 + 0) / (10 + 1) * 100.0
        let rate = compute_win_rate_post_increment(3, 10, false);
        let expected = 3.0 / 11.0 * 100.0;
        assert!(
            (rate - expected).abs() < 1e-10,
            "Post-increment loss: expected {:.6}, got {:.6}",
            expected,
            rate
        );
    }

    #[test]
    fn test_post_increment_from_zero() {
        // Simulates the SQL: starting with 0 wins / 0 games, first game is a win
        // SQL computes: (0 + 1) / (0 + 1) * 100.0 = 100.0
        let rate = compute_win_rate_post_increment(0, 0, true);
        assert!(
            (rate - 100.0).abs() < f64::EPSILON,
            "First game win should be 100%, got {}",
            rate
        );

        // First game is a loss: (0 + 0) / (0 + 1) * 100.0 = 0.0
        let rate = compute_win_rate_post_increment(0, 0, false);
        assert!(
            rate.abs() < f64::EPSILON,
            "First game loss should be 0%, got {}",
            rate
        );
    }

    /// Returns the snake's entry (1 win, 1 draw, 2 losses) and its rival's (3, 2, 1).
    pub(crate) async fn seed_record(
        pool: &PgPool,
        ladder: Uuid,
        snake: Uuid,
        owner: Uuid,
    ) -> cja::Result<(Uuid, Uuid)> {
        use crate::leaderboard_ratings::{
            tests::{create_snake, finished_game},
            update_ratings,
        };
        let rival = create_snake(pool, owner, "Rival").await?;
        let third = create_snake(pool, owner, "Third").await?;
        let mut ids = Vec::new();
        for id in [snake, rival, third] {
            ids.push(
                crate::models::leaderboard::get_or_create_entry(pool, ladder, id)
                    .await?
                    .unwrap()
                    .leaderboard_entry_id,
            );
        }
        let mut state = crate::state::AppState::test_from_pool(pool.clone());
        state.scoring = std::sync::Arc::new(crate::scoring::default_registry());
        for places in [[1, 2, 3], [1, 1, 3], [2, 1, 3], [3, 1, 1]] {
            let seats: Vec<_> = ids.iter().copied().zip(places).collect();
            let game = finished_game(pool, ladder, &seats).await?;
            update_ratings(&state, game).await?;
        }
        // Give the rival distinct counts without changing the snake's four games.
        for _ in 0..2 {
            let game = finished_game(pool, ladder, &[(ids[1], 1), (ids[2], 2)]).await?;
            update_ratings(&state, game).await?;
        }
        Ok((ids[0], ids[1]))
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn get_entry_score_derives_draws_and_get_scores_stays_stored(
        pool: PgPool,
    ) -> cja::Result<()> {
        use crate::leaderboard_ratings::tests::{create_snake, create_user};
        let owner = create_user(&pool, 3398).await?;
        let snake = create_snake(&pool, owner, "Snake").await?;
        let ladder = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE name='Standard 11x11'",
        )
        .fetch_one(&pool)
        .await?;
        let (entry, rival) = seed_record(&pool, ladder, snake, owner).await?;
        let score = WinRateScoring.get_entry_score(&pool, entry).await?.unwrap();
        assert!((score.score - 25.0).abs() < f64::EPSILON);
        let detail = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        assert_eq!(
            score.details,
            vec![
                detail("wins", "1"),
                detail("draws", "1"),
                detail("losses", "2"),
                detail("games_played", "4")
            ]
        );
        let rival_score = WinRateScoring.get_entry_score(&pool, rival).await?.unwrap();
        assert!((rival_score.score - 50.0).abs() < f64::EPSILON);
        assert_eq!(
            rival_score.details,
            vec![
                detail("wins", "3"),
                detail("draws", "2"),
                detail("losses", "1"),
                detail("games_played", "6")
            ]
        );
        let batch = WinRateScoring.get_scores(&pool, &[entry]).await?;
        assert_eq!(
            batch[0].details,
            vec![
                detail("wins", "1"),
                detail("losses", "3"),
                detail("games_played", "4")
            ]
        );
        Ok(())
    }
}
