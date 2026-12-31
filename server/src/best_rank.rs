//! Tells players when a snake reaches its best rank in 7 days on a public
//! ladder (DEV-3537).
//!
//! Every 15 minutes one check records the public rank of every ranked snake in
//! `leaderboard_entry_ranks` and compares it with the ranks recorded before.
//! There is no news in the first 7 days of a snake, ladder or season: a rank
//! must have been recorded at least 7 days earlier. A player gets at most one
//! message in 24 hours. Other new bests at the same check are dropped, and the
//! next check compares against recorded ranks only.
//!
//! A check is one transaction behind a lock. An overlapping check does nothing,
//! and ranks, notifications and phone jobs commit together, so a repeated one
//! never sends the same news twice.

use std::time::Instant;

use cja::app_state::AppState as _;
use color_eyre::eyre::Context as _;
use sqlx::{PgConnection, PgPool};

use crate::{
    models::leaderboard::{self, NewBestRank, ladder_short_name},
    notifications::{self, BatchNotification, NotificationKind},
    state::AppState,
};

/// In hours: a day changes length with daylight saving time.
const WINDOW_HOURS: i32 = 7 * 24;
const QUIET_HOURS: i32 = 24;
/// Only the latest best rank stays on the lock screen.
const COLLAPSE_ID: &str = "best_rank";

/// Entry point of [`crate::jobs::BestRankJob`].
pub async fn run_check(app_state: &AppState) -> cja::Result<()> {
    let started = Instant::now();
    let Some(result) = check(&app_state.db).await? else {
        tracing::info!("Another best rank check is running, skipping this one");
        return Ok(());
    };
    tracing::info!(
        told = result.told,
        pruned = result.pruned,
        elapsed_ms = started.elapsed().as_millis(),
        "Best rank check complete"
    );
    if result.told > 0 {
        // The phone jobs were inserted without cja's `enqueue`, which would
        // have woken an idle worker.
        app_state.job_enqueued();
    }
    Ok(())
}

struct CheckResult {
    told: usize,
    pruned: u64,
}

/// One check. `None` if another check is running.
async fn check(pool: &PgPool) -> cja::Result<Option<CheckResult>> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to start best rank check")?;
    // A statement of its own, so that the next one's snapshot is newer than
    // the lock.
    let locked = sqlx::query_scalar!(
        r#"SELECT pg_try_advisory_xact_lock(hashtextextended('best_rank_check', 0)) AS "locked!""#
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to lock best rank check")?;
    if !locked {
        return Ok(None);
    }
    let news = leaderboard::record_ranks_and_find_best(&mut tx, WINDOW_HOURS, QUIET_HOURS).await?;
    let receipts = notifications::record_batch_in_tx(
        &mut tx,
        NotificationKind::NewBestRank,
        news.iter().map(message).collect(),
    )
    .await?;
    let pruned = prune(&mut tx).await?;
    tx.commit()
        .await
        .wrap_err("Failed to commit best rank check")?;
    for receipt in &receipts {
        receipt.log_enqueued();
    }
    Ok(Some(CheckResult {
        told: receipts.len(),
        pruned,
    }))
}

fn message(best: &NewBestRank) -> BatchNotification {
    BatchNotification {
        user_id: best.user_id,
        title: format!(
            "{} is #{} on {}",
            best.snake_name,
            best.rank,
            ladder_short_name(&best.ladder_name)
        ),
        body: format!(
            "Its best rank in 7 days. Its best before that was #{}.",
            best.previous_best
        ),
        link: format!(
            "/leaderboards/{}/entries/{}",
            best.leaderboard_id, best.leaderboard_entry_id
        ),
        collapse_id: Some(COLLAPSE_ID.to_owned()),
    }
}

/// Delete the recorded ranks that no later check needs. Returns how many.
async fn prune(conn: &mut PgConnection) -> cja::Result<u64> {
    // Older than the window, except each entry's newest such row: it proves
    // that a rank was recorded at least 7 days earlier, also after a gap.
    let old = sqlx::query!(
        "DELETE FROM leaderboard_entry_ranks r
         USING (SELECT leaderboard_entry_id, max(recorded_at) AS kept
                FROM leaderboard_entry_ranks
                WHERE recorded_at <= statement_timestamp() - make_interval(hours => $1)
                GROUP BY leaderboard_entry_id) old
         WHERE r.leaderboard_entry_id = old.leaderboard_entry_id AND r.recorded_at < old.kept",
        WINDOW_HOURS
    )
    .execute(&mut *conn)
    .await
    .wrap_err("Failed to delete old ranks")?
    .rows_affected();
    // The entry is gone or its season is over.
    let orphaned = sqlx::query!(
        "DELETE FROM leaderboard_entry_ranks r
         WHERE NOT EXISTS (
             SELECT 1 FROM leaderboard_entries le
             JOIN leaderboard_seasons s ON s.season_id = le.season_id
             WHERE le.leaderboard_entry_id = r.leaderboard_entry_id
               AND s.starts_at <= statement_timestamp()
               AND (s.ends_at IS NULL OR statement_timestamp() < s.ends_at))"
    )
    .execute(&mut *conn)
    .await
    .wrap_err("Failed to delete ranks of ended seasons")?
    .rows_affected();
    Ok(old + orphaned)
}

/// Ladders where a snake can have a new best rank.
#[cfg(test)]
pub(crate) mod test_support {
    use sqlx::PgPool;
    use uuid::Uuid;

    use crate::leaderboard_ratings::tests::{create_snake, create_user};

    pub(crate) struct Ladder {
        pub id: Uuid,
        pub season_id: Uuid,
    }

    /// A public ladder whose season began 30 days ago.
    pub(crate) async fn ladder(pool: &PgPool, name: &str) -> cja::Result<Ladder> {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
        )
        .bind(name)
        .fetch_one(pool)
        .await?;
        // A trigger created the season.
        let season_id: Uuid = sqlx::query_scalar(
            "UPDATE leaderboard_seasons SET starts_at = now() - make_interval(hours => 720)
             WHERE leaderboard_id = $1 RETURNING season_id",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        Ok(Ladder { id, season_id })
    }

    /// Put `snake` on the ladder with 10 games and a public score of `score`.
    pub(crate) async fn enroll_as(
        pool: &PgPool,
        entry_id: Uuid,
        ladder: &Ladder,
        snake: Uuid,
        score: f64,
    ) -> cja::Result<()> {
        sqlx::query(
            "INSERT INTO leaderboard_registrations (leaderboard_id, battlesnake_id)
             VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(ladder.id)
        .bind(snake)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO leaderboard_entries
                 (leaderboard_entry_id, leaderboard_id, season_id, battlesnake_id,
                  games_played, public_mu, public_sigma)
             VALUES ($1, $2, $3, $4, 10, $5, 0)",
        )
        .bind(entry_id)
        .bind(ladder.id)
        .bind(ladder.season_id)
        .bind(snake)
        .bind(score)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn enroll(
        pool: &PgPool,
        ladder: &Ladder,
        snake: Uuid,
        score: f64,
    ) -> cja::Result<Uuid> {
        let entry_id = Uuid::new_v4();
        enroll_as(pool, entry_id, ladder, snake, score).await?;
        Ok(entry_id)
    }

    /// Somebody else's `count` snakes with this score and no recorded ranks.
    pub(crate) async fn crowd(
        pool: &PgPool,
        ladder: &Ladder,
        count: usize,
        score: f64,
    ) -> cja::Result<()> {
        let owner = player(pool).await?;
        for number in 0..count {
            let snake = create_snake(pool, owner, &format!("crowd-{number}")).await?;
            enroll(pool, ladder, snake, score).await?;
        }
        Ok(())
    }

    pub(crate) async fn player(pool: &PgPool) -> cja::Result<Uuid> {
        use std::sync::atomic::{AtomicI64, Ordering};
        static NEXT: AtomicI64 = AtomicI64::new(353_700_000);
        create_user(pool, NEXT.fetch_add(1, Ordering::Relaxed)).await
    }

    /// Recorded ranks of an entry, as (hours ago, rank).
    pub(crate) async fn remember(
        pool: &PgPool,
        entry_id: Uuid,
        ranks: &[(i32, i32)],
    ) -> cja::Result<()> {
        for (hours_ago, rank) in ranks {
            sqlx::query(
                "INSERT INTO leaderboard_entry_ranks (leaderboard_entry_id, recorded_at, rank)
                 VALUES ($1, now() - make_interval(hours => $2), $3)",
            )
            .bind(entry_id)
            .bind(hours_ago)
            .bind(rank)
            .execute(pool)
            .await?;
        }
        Ok(())
    }

    /// A snake whose next check is news.
    pub(crate) struct Promising {
        pub user_id: Uuid,
        pub snake_id: Uuid,
        pub ladder: Ladder,
        pub entry_id: Uuid,
    }

    /// "Hobbs" of this player is #2 on a "Standard 11x11" of its own. Its best
    /// in the 7 days before was #5, and its first rank is 200 hours old.
    pub(crate) async fn promising(pool: &PgPool, user_id: Uuid) -> cja::Result<Promising> {
        let ladder = ladder(pool, "Standard 11x11").await?;
        crowd(pool, &ladder, 1, 100.0).await?;
        let snake_id = create_snake(pool, user_id, "Hobbs").await?;
        let entry_id = enroll(pool, &ladder, snake_id, 50.0).await?;
        remember(pool, entry_id, &[(200, 7), (100, 5), (1, 6)]).await?;
        Ok(Promising {
            user_id,
            snake_id,
            ladder,
            entry_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use tracing::Instrument as _;
    use uuid::Uuid;

    use super::{
        test_support::{Ladder, crowd, enroll, enroll_as, ladder, player, promising, remember},
        *,
    };
    use crate::leaderboard_ratings::tests::create_snake;

    /// One check that must not find another one running.
    async fn told(pool: &PgPool) -> cja::Result<usize> {
        Ok(check(pool).await?.expect("no other check is running").told)
    }

    /// Titles of a player's messages, oldest first.
    async fn titles(pool: &PgPool, user_id: Uuid) -> cja::Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT title FROM notifications
             WHERE user_id = $1 AND kind = 'new_best_rank' ORDER BY created_at",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await?)
    }

    async fn body(pool: &PgPool, user_id: Uuid) -> cja::Result<String> {
        Ok(sqlx::query_scalar(
            "SELECT body FROM notifications
             WHERE user_id = $1 AND kind = 'new_best_rank' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await?)
    }

    /// Ranks on record for an entry, oldest first.
    async fn recorded(pool: &PgPool, entry_id: Uuid) -> cja::Result<Vec<i32>> {
        Ok(sqlx::query_scalar(
            "SELECT rank FROM leaderboard_entry_ranks
             WHERE leaderboard_entry_id = $1 ORDER BY recorded_at",
        )
        .bind(entry_id)
        .fetch_all(pool)
        .await?)
    }

    async fn set_score(pool: &PgPool, entry_id: Uuid, score: f64) -> cja::Result<()> {
        sqlx::query(
            "UPDATE leaderboard_entries SET public_mu = $2 WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .bind(score)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Pretend that every message so far was sent this long ago.
    async fn told_ago(pool: &PgPool, hours: i32, minutes: i32) -> cja::Result<()> {
        sqlx::query(
            "UPDATE notifications
             SET created_at = now() - make_interval(hours => $1, mins => $2)",
        )
        .bind(hours)
        .bind(minutes)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// A player's snake at rank `rank` on a new ladder.
    async fn at_rank(
        pool: &PgPool,
        user_id: Uuid,
        name: &str,
        ladder_name: &str,
        rank: usize,
    ) -> cja::Result<(Ladder, Uuid)> {
        let ladder = ladder(pool, ladder_name).await?;
        crowd(pool, &ladder, rank - 1, 100.0).await?;
        let snake = create_snake(pool, user_id, name).await?;
        let entry_id = enroll(pool, &ladder, snake, 50.0).await?;
        Ok((ladder, entry_id))
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_better_rank_than_in_the_last_7_days_is_news(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        let (ladder, entry_id) =
            at_rank(&pool, user_id, "Hovering Hobbs", "Standard 11x11", 2).await?;
        remember(&pool, entry_id, &[(200, 9), (100, 3), (10, 4)]).await?;

        assert_eq!(told(&pool).await?, 1);
        let message: (String, String, String, bool) =
            sqlx::query_as("SELECT title, body, link, in_app_visible FROM notifications")
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            message,
            (
                "Hovering Hobbs is #2 on Standard".into(),
                "Its best rank in 7 days. Its best before that was #3.".into(),
                format!("/leaderboards/{}/entries/{entry_id}", ladder.id),
                true
            )
        );
        assert_eq!(recorded(&pool, entry_id).await?, [9, 3, 4, 2]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn an_equal_rank_is_not_news(pool: PgPool) -> cja::Result<()> {
        let equal = player(&pool).await?;
        let (_, entry_id) = at_rank(&pool, equal, "Equal", "One", 2).await?;
        remember(&pool, entry_id, &[(200, 9), (100, 2)]).await?;
        let better = player(&pool).await?;
        let (_, entry_id) = at_rank(&pool, better, "Better", "Two", 2).await?;
        remember(&pool, entry_id, &[(200, 9), (100, 3)]).await?;

        assert_eq!(told(&pool).await?, 1);
        assert!(titles(&pool, equal).await?.is_empty());
        assert_eq!(titles(&pool, better).await?, ["Better is #2 on Two"]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ranks_before_the_window_dont_count(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        let (_, entry_id) = at_rank(&pool, user_id, "Hobbs", "One", 2).await?;
        remember(&pool, entry_id, &[(192, 1), (100, 6), (5, 5)]).await?;
        assert_eq!(told(&pool).await?, 1);
        assert_eq!(
            body(&pool, user_id).await?,
            "Its best rank in 7 days. Its best before that was #5."
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_first_7_days_are_quiet(pool: PgPool) -> cja::Result<()> {
        let mut players = Vec::new();
        for (name, oldest) in [("Day 6", 144), ("Almost", 167), ("Day 7", 168)] {
            let user_id = player(&pool).await?;
            let (_, entry_id) = at_rank(&pool, user_id, name, "One", 2).await?;
            remember(&pool, entry_id, &[(oldest, 9), (1, 9)]).await?;
            players.push(user_id);
        }
        // No records at all.
        let new = player(&pool).await?;
        at_rank(&pool, new, "New", "One", 2).await?;

        assert_eq!(told(&pool).await?, 1);
        assert!(titles(&pool, players[0]).await?.is_empty());
        assert!(titles(&pool, players[1]).await?.is_empty());
        assert_eq!(titles(&pool, players[2]).await?, ["Day 7 is #2 on One"]);
        assert!(titles(&pool, new).await?.is_empty());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn after_a_long_absence_the_first_check_is_quiet(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        let (_, entry_id) = at_rank(&pool, user_id, "Hobbs", "One", 2).await?;
        remember(&pool, entry_id, &[(192, 9)]).await?;
        assert_eq!(told(&pool).await?, 0, "nothing in the window to beat");
        set_score(&pool, entry_id, 200.0).await?;
        assert_eq!(told(&pool).await?, 1);
        assert_eq!(
            body(&pool, user_id).await?,
            "Its best rank in 7 days. Its best before that was #2."
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_new_season_starts_without_history(pool: PgPool) -> cja::Result<()> {
        let control = promising(&pool, player(&pool).await?).await?;
        let old = promising(&pool, player(&pool).await?).await?;
        sqlx::query(
            "UPDATE leaderboard_seasons SET ends_at = now() - make_interval(hours => 2)
             WHERE season_id = $1",
        )
        .bind(old.ladder.season_id)
        .execute(&pool)
        .await?;
        let season_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at)
             VALUES ($1, 'Next', now() - make_interval(hours => 1)) RETURNING season_id",
        )
        .bind(old.ladder.id)
        .fetch_one(&pool)
        .await?;
        let next = Ladder {
            id: old.ladder.id,
            season_id,
        };
        let entry_id = enroll(&pool, &next, old.snake_id, 50.0).await?;

        assert_eq!(told(&pool).await?, 1);
        assert_eq!(titles(&pool, control.user_id).await?.len(), 1);
        assert!(titles(&pool, old.user_id).await?.is_empty());
        assert!(recorded(&pool, old.entry_id).await?.is_empty());
        assert_eq!(recorded(&pool, entry_id).await?, [1]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn one_player_gets_only_the_best_rank(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        let (one, first) = at_rank(&pool, user_id, "First", "One", 4).await?;
        let (_, second) = at_rank(&pool, user_id, "Second", "Two", 2).await?;
        // A second snake on the first ladder, at #5.
        let snake = create_snake(&pool, user_id, "Third").await?;
        let third = enroll(&pool, &one, snake, 40.0).await?;
        for entry_id in [first, second, third] {
            remember(&pool, entry_id, &[(200, 9), (1, 9)]).await?;
        }
        assert_eq!(told(&pool).await?, 1);
        assert_eq!(titles(&pool, user_id).await?, ["Second is #2 on Two"]);

        // The others were dropped, not saved: their ranks are on record now.
        assert_eq!(told(&pool).await?, 0);
        told_ago(&pool, 25, 0).await?;
        assert_eq!(told(&pool).await?, 0);
        assert_eq!(recorded(&pool, first).await?, [9, 9, 4, 4, 4]);
        assert_eq!(recorded(&pool, third).await?, [9, 9, 5, 5, 5]);
        assert_eq!(titles(&pool, user_id).await?.len(), 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn at_equal_ranks_the_bigger_ladder_wins(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        // The smaller ladder has the smaller entry id, which decides last.
        for (id, name, below) in [(1, "Small", 1), (2, "Big", 2)] {
            let ladder = ladder(&pool, name).await?;
            crowd(&pool, &ladder, 1, 100.0).await?;
            crowd(&pool, &ladder, below, 10.0).await?;
            let snake = create_snake(&pool, user_id, &format!("{name} snake")).await?;
            let entry_id = Uuid::from_u128(id);
            enroll_as(&pool, entry_id, &ladder, snake, 50.0).await?;
            remember(&pool, entry_id, &[(200, 9), (1, 9)]).await?;
        }
        assert_eq!(told(&pool).await?, 1);
        assert_eq!(titles(&pool, user_id).await?, ["Big snake is #2 on Big"]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_player_is_told_once_in_24_hours(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        let ladder = ladder(&pool, "One").await?;
        for score in [100.0, 90.0] {
            crowd(&pool, &ladder, 1, score).await?;
        }
        let snake = create_snake(&pool, user_id, "Hobbs").await?;
        let entry_id = enroll(&pool, &ladder, snake, 50.0).await?;
        remember(&pool, entry_id, &[(200, 9), (1, 9)]).await?;
        assert_eq!(told(&pool).await?, 1);

        told_ago(&pool, 23, 0).await?;
        set_score(&pool, entry_id, 95.0).await?;
        assert_eq!(told(&pool).await?, 0);

        told_ago(&pool, 25, 0).await?;
        set_score(&pool, entry_id, 105.0).await?;
        assert_eq!(told(&pool).await?, 1);
        assert_eq!(
            titles(&pool, user_id).await?,
            ["Hobbs is #3 on One", "Hobbs is #1 on One"]
        );
        assert_eq!(
            body(&pool, user_id).await?,
            "Its best rank in 7 days. Its best before that was #2.",
            "the rank nobody was told about is on record too"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_24_hours_count_for_all_snakes_of_a_player(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        let (_, first) = at_rank(&pool, user_id, "First", "One", 2).await?;
        remember(&pool, first, &[(200, 9), (1, 9)]).await?;
        // At #3 on another ladder, as before: not news yet.
        let two = ladder(&pool, "Two").await?;
        for score in [100.0, 90.0] {
            crowd(&pool, &two, 1, score).await?;
        }
        let snake = create_snake(&pool, user_id, "Second").await?;
        let second = enroll(&pool, &two, snake, 50.0).await?;
        remember(&pool, second, &[(200, 9), (1, 3)]).await?;
        assert_eq!(told(&pool).await?, 1);
        assert_eq!(titles(&pool, user_id).await?, ["First is #2 on One"]);

        told_ago(&pool, 23, 59).await?;
        set_score(&pool, second, 95.0).await?;
        assert_eq!(told(&pool).await?, 0);
        assert_eq!(recorded(&pool, second).await?, [9, 3, 3, 2]);

        told_ago(&pool, 24, 0).await?;
        set_score(&pool, second, 105.0).await?;
        assert_eq!(told(&pool).await?, 1);
        assert_eq!(
            titles(&pool, user_id).await?,
            ["First is #2 on One", "Second is #1 on Two"]
        );
        assert_eq!(
            body(&pool, user_id).await?,
            "Its best rank in 7 days. Its best before that was #2."
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn two_players_are_told_independently(pool: PgPool) -> cja::Result<()> {
        let one = promising(&pool, player(&pool).await?).await?;
        let two = promising(&pool, player(&pool).await?).await?;
        assert_eq!(told(&pool).await?, 2);
        for user_id in [one.user_id, two.user_id] {
            assert_eq!(titles(&pool, user_id).await?, ["Hobbs is #2 on Standard"]);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn some_snakes_and_ladders_are_never_news(pool: PgPool) -> cja::Result<()> {
        let mut cases = Vec::new();
        // Whether the rank is recorded all the same: it counts for others.
        for (case, still_ranked, change) in [
            (
                "paused",
                false,
                "UPDATE leaderboard_registrations SET disabled_at = now()
                 WHERE leaderboard_id = $1 AND battlesnake_id = $2",
            ),
            (
                "retired",
                true,
                "UPDATE battlesnakes SET retired_at = now()
                 WHERE $1::uuid IS NOT NULL AND battlesnake_id = $2",
            ),
            (
                "deleted",
                true,
                "UPDATE battlesnakes SET deleted_at = now()
                 WHERE $1::uuid IS NOT NULL AND battlesnake_id = $2",
            ),
            (
                "private",
                false,
                "UPDATE leaderboards SET visibility = 'private', invite_code = 'code'
                 WHERE leaderboard_id = $1 AND $2::uuid IS NOT NULL",
            ),
            (
                "disabled",
                false,
                "UPDATE leaderboards SET disabled_at = now()
                 WHERE leaderboard_id = $1 AND $2::uuid IS NOT NULL",
            ),
            (
                "ended",
                false,
                "UPDATE leaderboard_seasons SET ends_at = now() - make_interval(hours => 1)
                 WHERE leaderboard_id = $1 AND $2::uuid IS NOT NULL",
            ),
            (
                "9 games",
                false,
                "UPDATE leaderboard_entries SET games_played = 9
                 WHERE leaderboard_id = $1 AND battlesnake_id = $2",
            ),
        ] {
            let snake = promising(&pool, player(&pool).await?).await?;
            let changed = sqlx::query(change)
                .bind(snake.ladder.id)
                .bind(snake.snake_id)
                .execute(&pool)
                .await?;
            assert_eq!(changed.rows_affected(), 1, "{case}");
            cases.push((case, still_ranked, snake));
        }
        let control = promising(&pool, player(&pool).await?).await?;

        assert_eq!(told(&pool).await?, 1);
        assert_eq!(titles(&pool, control.user_id).await?.len(), 1);
        for (case, still_ranked, snake) in cases {
            assert!(titles(&pool, snake.user_id).await?.is_empty(), "{case}");
            let ranks = recorded(&pool, snake.entry_id).await?;
            assert_eq!(ranks.contains(&2), still_ranked, "{case}: {ranks:?}");
        }
        Ok(())
    }

    /// The season is active when the check's statement starts and over by the
    /// wall clock while it runs.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn paused_at_the_last_instant_of_a_season(pool: PgPool) -> cja::Result<()> {
        let paused = promising(&pool, player(&pool).await?).await?;
        let active = promising(&pool, player(&pool).await?).await?;
        let mut tx = pool.begin().await?;
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at = now()
             WHERE leaderboard_id = $1 AND battlesnake_id = $2",
        )
        .bind(paused.ladder.id)
        .bind(paused.snake_id)
        .execute(&mut *tx)
        .await?;
        // Temporary relations are found before the ones in `public`.
        sqlx::query(
            "CREATE TEMP VIEW leaderboard_seasons AS
             SELECT leaderboard_id, season_id, starts_at,
                    statement_timestamp() + interval '1 microsecond' AS ends_at
             FROM public.leaderboard_seasons",
        )
        .execute(&mut *tx)
        .await?;
        let news =
            leaderboard::record_ranks_and_find_best(&mut tx, WINDOW_HOURS, QUIET_HOURS).await?;
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].leaderboard_entry_id, active.entry_id);
        tx.rollback().await?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn overlapping_checks_tell_once(pool: PgPool) -> cja::Result<()> {
        let snake = promising(&pool, player(&pool).await?).await?;
        let (one, two) = tokio::join!(check(&pool), check(&pool));
        let told: usize = [one?, two?]
            .into_iter()
            .flatten()
            .map(|result| result.told)
            .sum();
        assert_eq!(told, 1);
        assert_eq!(titles(&pool, snake.user_id).await?.len(), 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_check_does_nothing_while_another_runs(pool: PgPool) -> cja::Result<()> {
        let snake = promising(&pool, player(&pool).await?).await?;
        let mut other = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('best_rank_check', 0))")
            .execute(&mut *other)
            .await?;
        assert!(check(&pool).await?.is_none());
        assert_eq!(recorded(&pool, snake.entry_id).await?, [7, 5, 6]);
        assert!(titles(&pool, snake.user_id).await?.is_empty());

        other.rollback().await?;
        assert_eq!(told(&pool).await?, 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_gap_of_a_day_causes_no_burst(pool: PgPool) -> cja::Result<()> {
        let mut players = Vec::new();
        for _ in 0..2 {
            let user_id = player(&pool).await?;
            for (name, ladder_name) in [("First", "One"), ("Second", "Two")] {
                let (_, entry_id) = at_rank(&pool, user_id, name, ladder_name, 2).await?;
                remember(&pool, entry_id, &[(200, 9), (48, 6), (25, 7)]).await?;
            }
            players.push(user_id);
        }
        assert_eq!(told(&pool).await?, 2);
        assert_eq!(told(&pool).await?, 0);
        for user_id in players {
            assert_eq!(titles(&pool, user_id).await?.len(), 1);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ranks_that_no_check_needs_are_deleted(pool: PgPool) -> cja::Result<()> {
        let user_id = player(&pool).await?;
        let (_, kept) = at_rank(&pool, user_id, "Kept", "One", 2).await?;
        remember(
            &pool,
            kept,
            &[(300, 9), (250, 8), (169, 7), (167, 6), (1, 5)],
        )
        .await?;
        let ended = promising(&pool, player(&pool).await?).await?;
        sqlx::query("UPDATE leaderboard_seasons SET ends_at = now() WHERE season_id = $1")
            .bind(ended.ladder.season_id)
            .execute(&pool)
            .await?;
        let orphan = Uuid::new_v4();
        remember(&pool, orphan, &[(1, 1)]).await?;

        let result = check(&pool).await?.expect("no other check is running");
        assert_eq!(recorded(&pool, kept).await?, [7, 6, 5, 2]);
        assert!(recorded(&pool, ended.entry_id).await?.is_empty());
        assert!(recorded(&pool, orphan).await?.is_empty());
        // Two old ones, three of the ended season and the orphan.
        assert_eq!(result.pruned, 6);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn recorded_ranks_are_the_public_ones(pool: PgPool) -> cja::Result<()> {
        use crate::models::leaderboard::{LeaderboardSort, get_rank_for_entry, get_ranked_entries};

        let ladder = ladder(&pool, "One").await?;
        let mut entries = Vec::new();
        for (name, score, change) in [
            ("Top", 30.0, None),
            (
                "Deleted",
                28.0,
                Some("UPDATE battlesnakes SET deleted_at = now() WHERE battlesnake_id = $1"),
            ),
            (
                "Few games",
                26.0,
                Some("UPDATE leaderboard_entries SET games_played = 9 WHERE battlesnake_id = $1"),
            ),
            (
                "Paused",
                24.0,
                Some(
                    "UPDATE leaderboard_registrations SET disabled_at = now()
                     WHERE battlesnake_id = $1",
                ),
            ),
            ("Tied one", 20.0, None),
            ("Tied two", 20.0, None),
            ("Last", 10.0, None),
        ] {
            let user_id = player(&pool).await?;
            let snake = create_snake(&pool, user_id, name).await?;
            let entry_id = enroll(&pool, &ladder, snake, score).await?;
            if let Some(change) = change {
                sqlx::query(change).bind(snake).execute(&pool).await?;
            }
            entries.push((name, user_id, entry_id));
        }
        for (_, _, entry_id) in &entries {
            remember(&pool, *entry_id, &[(200, 9), (1, 9)]).await?;
        }

        assert_eq!(told(&pool).await?, 4);
        let public =
            get_ranked_entries(&pool, ladder.id, ladder.season_id, LeaderboardSort::Rating).await?;
        assert_eq!(public.len(), 5);
        for (name, user_id, entry_id) in entries {
            let rank = get_rank_for_entry(&pool, entry_id).await?;
            let position = public
                .iter()
                .position(|entry| entry.leaderboard_entry_id == entry_id);
            assert_eq!(rank, position.map(|index| index as i64 + 1), "{name}");
            let ranks = recorded(&pool, entry_id).await?;
            assert_eq!(ranks[..2], [9, 9]);
            assert_eq!(
                ranks.get(2).copied().map(i64::from),
                rank,
                "{name}: the recorded rank"
            );
            let expected: Vec<String> = rank
                .filter(|_| name != "Deleted")
                .map(|rank| format!("{name} is #{rank} on One"))
                .into_iter()
                .collect();
            assert_eq!(titles(&pool, user_id).await?, expected);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_check_has_a_fixed_number_of_statements(pool: PgPool) -> cja::Result<()> {
        use crate::models::phone::{
            AppleEnvironment,
            test_support::{add_phone, public_client, push_token, sign_in},
        };

        let capture = crate::test_capture::Capture::shared();
        let client = public_client(&pool, "Battlesnake").await;
        let mut runs = Vec::new();
        for numbers in [1..=1_u8, 2..=31] {
            let players = numbers.clone().count();
            for number in numbers {
                let user_id = player(&pool).await?;
                promising(&pool, user_id).await?;
                let app = sign_in(&pool, &client, user_id).await;
                add_phone(
                    &pool,
                    app.grant_id,
                    &push_token(number),
                    AppleEnvironment::Production,
                )
                .await;
            }
            let probe = Uuid::new_v4();
            let result = check(&pool)
                .instrument(tracing::info_span!("test.query_probe", probe = %probe))
                .await?
                .expect("no other check is running");
            assert_eq!(result.told, players);
            runs.push(capture.probed_queries(probe));
        }
        let phone_jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationPhoneJob'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(phone_jobs, 31);
        assert!(!runs[0].is_empty());
        assert_eq!(runs[0].len(), runs[1].len(), "{runs:#?}");
        Ok(())
    }

    /// The app gets the link and has to find the snake it means.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_link_can_be_built_from_the_standings(pool: PgPool) -> cja::Result<()> {
        use crate::models::api_token::{Permission, SnakeAccess, create_api_token};
        use crate::routes::test_support::{api_app, send_api};

        let snake = promising(&pool, player(&pool).await?).await?;
        assert_eq!(told(&pool).await?, 1);
        let link: String = sqlx::query_scalar("SELECT link FROM notifications")
            .fetch_one(&pool)
            .await?;

        let token = create_api_token(
            &pool,
            snake.user_id,
            "app",
            &[Permission::SnakesRead],
            SnakeAccess::All,
            &[],
        )
        .await?;
        let app = api_app(&AppState::test_from_pool(pool.clone()));
        let (status, body) = send_api(
            &app,
            "GET",
            "/api/snakes/standings",
            Some(&token.secret),
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let groups: serde_json::Value = serde_json::from_str(&body)?;
        let standing = &groups[0]["standings"][0];
        assert_eq!(standing["status"], "ranked");
        let ladder_id = standing["leaderboard"]["id"].as_str().expect("ladder id");
        let entry_id = standing["leaderboard_entry_id"].as_str().expect("entry id");
        assert_eq!(
            link,
            format!("/leaderboards/{ladder_id}/entries/{entry_id}")
        );
        Ok(())
    }
}
