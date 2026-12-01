use std::time::Duration;

use cja::{
    cron::{CronRegistry, Worker},
    jobs::Job as _,
};
use tokio_util::sync::CancellationToken;

use crate::config::AppConfig;
use crate::jobs::{
    AchievementClipsSweepJob, BackfillAchievementsJob, CustomizationActiveWeekBackfillJob,
    DroppedFieldsRepairSweepJob, GameBackupJob, LeaderboardMatchmakerJob, NativeGameBackupJob,
    PlayGrantReconcileJob, PlayHistoryWalkJob, RateLimitPruneJob, ReconcileRecentAchievementsJob,
    SessionPruneJob, SnakeHealthSweeperJob, StuckGameSweeperJob, StuckMatchSweeperJob,
    TurnRetentionJob,
};
use crate::state::AppState;

/// Nominal rounds per snake per ladder each day.
pub const GAMES_PER_SNAKE_PER_DAY: u64 = 100;
/// Nominal interval; worker scheduling and tick work can delay actual rounds.
pub const MATCHMAKER_INTERVAL_SECS: u64 = 86_400 / GAMES_PER_SNAKE_PER_DAY;
/// CJA requires elapsed > interval, so a short poll observes the 864s cadence
/// without rounding each round up to the default 60s poll boundary.
const CRON_POLL_SECS: u64 = 2;
const LADDER_DISPATCH_INTERVAL_SECS: u64 = 5;

/// Snake health sweep interval. With the default failure threshold of 3,
/// a broken entry is pulled from matchmaking ~90 minutes after its first
/// failed probe.
pub const SNAKE_HEALTH_SWEEP_INTERVAL_SECS: u64 = 30 * 60;

/// Stuck-game sweep interval. Fails non-tournament games left in
/// waiting/running past the configured max age.
pub const STUCK_GAME_SWEEP_INTERVAL_SECS: u64 = 30 * 60;

/// Session prune interval (DEV-2185): each run deletes up to 500k expired
/// `sessions` rows in 10k-row batches, so the 1.02M-row prod backlog
/// drains in ~2–3 hourly runs.
pub const SESSION_PRUNE_INTERVAL_SECS: u64 = 60 * 60;
pub const CUSTOMIZATION_ACTIVE_WEEK_BACKFILL_INTERVAL_SECS: u64 = 60 * 60;
pub const ACHIEVEMENT_BACKFILL_INTERVAL_SECS: u64 = 5 * 60;
pub const ACHIEVEMENT_RECONCILE_INTERVAL_SECS: u64 = 60 * 60;
/// Achievement clips sweep interval: a fresh earn's clip reaches the share
/// page within a few ticks even behind the hourly backup burst.
pub const ACHIEVEMENT_CLIPS_SWEEP_INTERVAL_SECS: u64 = 60;

/// Weekly highlights digest: hourly tick computes the latest completed
/// Saturday-noon week if missing, then retries pending Discord posts
/// (DEV-1993). The tick resolves the new week only after a 30-minute
/// settle (straggler results; a stored digest is never recomputed), so a
/// tick landing inside the settle window no-ops on the previous week and
/// the digest computes on the next hourly tick — worst case ~1.5 h after
/// the window end, still inside the 2-hour SLA.
pub const HIGHLIGHTS_CRON_INTERVAL_SECS: u64 = 60 * 60;

/// Play-history archive walk cadence (DEV-1984): 5 minutes -> 12 chances
/// an hour to land outside the ~:21-:45 hourly archive drain. The walk's
/// RATE lives on `play_history_walk::PLAY_WALK_INFLIGHT_CEILING`, not
/// here.
pub const PLAY_HISTORY_WALK_INTERVAL_SECS: u64 = 5 * 60;

/// Dropped-fields repair sweep cadence (DEV-2344): same 5-minute cadence
/// as the walk; the RATE lives on
/// `dropped_fields_repair::DROPPED_FIELDS_INFLIGHT_CEILING`, not here.
pub const DROPPED_FIELDS_REPAIR_INTERVAL_SECS: u64 = 5 * 60;

pub(crate) fn cron_registry(config: &AppConfig) -> CronRegistry<AppState> {
    let mut registry = CronRegistry::new();

    // Game backup discovery: runs every hour, enqueues backup jobs for games from the last 4 hours
    registry.register_job(
        GameBackupJob,
        Some("Enqueue backup jobs for games from the last 4 hours"),
        Duration::from_secs(60 * 60),
    );
    // Native game archive discovery: hourly, covers fresh terminal flips
    // (2h SLA) and drains the unarchived backlog oldest-first (DEV-1980)
    registry.register_job(
        NativeGameBackupJob,
        Some("Discover arena-native games needing GCS archive"),
        Duration::from_secs(60 * 60),
    );
    // Play-history archive walk (DEV-1984): backfill every un-archived
    // engine game oldest-first, oldest bugs corrected as it passes, then
    // keep ticking as a safety net until Play closes. The crons row is
    // seeded by a migration (20261105000000) so the first tick runs one
    // interval after the migration applies, not at boot.
    registry.register_job(
        PlayHistoryWalkJob,
        Some("Play history archive walk: backfill engine games oldest-first"),
        Duration::from_secs(PLAY_HISTORY_WALK_INTERVAL_SECS),
    );
    // Dropped-fields repair sweep (DEV-2344): re-archive the 1,024 v1
    // Play objects that dropped snake Team / header Mode /
    // MaxTurnsToNextFoodSpawn. The crons row is seeded by a migration
    // (20261114230000) so the first tick runs one interval after the
    // migration applies, not at boot.
    registry.register_job(
        DroppedFieldsRepairSweepJob,
        Some("DEV-2344: re-archive v1 Play objects that dropped Team/Mode/MaxTurnsToNextFoodSpawn"),
        Duration::from_secs(DROPPED_FIELDS_REPAIR_INTERVAL_SECS),
    );
    // Turn retention: hourly, prunes archived native games' turns past
    // retention (DEV-1981), oldest-first. The crons row is seeded by a
    // migration (20261103210000) so the first prune tick runs one
    // interval after the migration applies, not at boot — cja treats a
    // cron with no row as never-run and fires it on the first tick.
    registry.register_job(
        TurnRetentionJob,
        Some("Prune archived native games' turns past retention"),
        Duration::from_secs(60 * 60),
    );
    registry.register_job(
        CustomizationActiveWeekBackfillJob,
        Some("Credit historical finished-game weeks"),
        Duration::from_secs(CUSTOMIZATION_ACTIVE_WEEK_BACKFILL_INTERVAL_SECS),
    );
    registry.register(
        "AchievementBackfillSchedule",
        Some("Resume historical achievement awards"),
        Duration::from_secs(ACHIEVEMENT_BACKFILL_INTERVAL_SECS),
        |app_state, _| Box::pin(backfill_achievements_callback(app_state)),
    );
    registry.register(
        "AchievementReconcileSchedule",
        Some("Repair recent achievement awards"),
        Duration::from_secs(ACHIEVEMENT_RECONCILE_INTERVAL_SECS),
        |app_state, _| Box::pin(reconcile_achievements_callback(app_state)),
    );
    // Achievement clips: drive new and pending clips to a rendered GIF
    // (bounded retries). The 60s tick keeps a fresh earn's clip on the share
    // page within minutes even behind the hourly backup burst.
    registry.register_job(
        AchievementClipsSweepJob,
        Some("Sweep achievement earns needing clips"),
        Duration::from_secs(ACHIEVEMENT_CLIPS_SWEEP_INTERVAL_SECS),
    );

    // Hourly play grant and new-account reconciliation; configurable for rollout.
    registry.register_job(
        PlayGrantReconcileJob,
        Some("Reconcile play customization grants"),
        Duration::from_secs(config.play_grant_reconcile_interval_secs),
    );
    registry.register_job(
        crate::play_shutdown_notices::PlayShutdownNoticeJob,
        Some("Send a batch of play.battlesnake.com shutdown notices (no-op unless armed)"),
        Duration::from_secs(crate::play_shutdown_notices::CRON_INTERVAL_SECS),
    );

    // Leaderboard matchmaker: one round per derived interval, subject to worker delay.
    registry.register_job(
        LeaderboardMatchmakerJob,
        Some("Create leaderboard match games"),
        Duration::from_secs(MATCHMAKER_INTERVAL_SECS),
    );
    registry.register(
        "LeaderboardGameDispatch",
        Some("Dispatch eligible ladder games"),
        Duration::from_secs(LADDER_DISPATCH_INTERVAL_SECS),
        |app_state, _| Box::pin(dispatch_ladder_callback(app_state)),
    );

    // Stuck-match sweeper: runs every 2 minutes, re-enqueues evaluation for
    // stuck tournament matches (stale in-progress matches, scheduled
    // matches stranded in a started round) and lost round progression
    registry.register_job(
        StuckMatchSweeperJob,
        Some("Re-enqueue evaluation for stuck tournament matches"),
        Duration::from_secs(2 * 60),
    );

    // Rate-limit bookkeeping prune: keeps the attempt tables from growing
    // without bound (every request inserts, including rejected ones)
    registry.register_job(
        RateLimitPruneJob,
        Some("Prune rate-limit attempt rows past retention"),
        Duration::from_secs(6 * 60 * 60),
    );

    // Session prune (DEV-2185): batched delete of expired `sessions` rows
    // (every cookie-less request creates one and nothing deleted them
    // before). The crons row is seeded by a migration (20261108160000) so
    // the first prune runs one interval after the migration applies, not
    // at boot against the 1M-row backlog.
    registry.register_job(
        SessionPruneJob,
        Some("Prune expired sessions in bounded batches"),
        Duration::from_secs(SESSION_PRUNE_INTERVAL_SECS),
    );

    // Snake health sweeper: probes leaderboard entries whose games show
    // timeouts or errors and pulls ones that keep failing, emailing the
    // owner (BS-3534, DEV-1515)
    registry.register_job(
        SnakeHealthSweeperJob,
        Some("Health-check failing leaderboard entries and pause broken ones"),
        Duration::from_secs(SNAKE_HEALTH_SWEEP_INTERVAL_SECS),
    );

    // Stuck-game sweeper: every 30 min, fails non-tournament games left in
    // waiting/running past STUCK_GAME_MAX_AGE_HOURS
    registry.register_job(
        StuckGameSweeperJob,
        Some("Fail non-tournament games stuck in waiting/running"),
        Duration::from_secs(STUCK_GAME_SWEEP_INTERVAL_SECS),
    );

    // Weekly highlights digest: hourly tick computes the latest completed
    // Saturday-noon week if missing, then retries pending Discord posts.
    registry.register_job(
        crate::highlights::WeeklyHighlightsJob,
        Some("Compute and announce the weekly highlights digest"),
        Duration::from_secs(HIGHLIGHTS_CRON_INTERVAL_SECS),
    );

    registry
}

async fn dispatch_ladder_callback(
    app_state: crate::state::AppState,
) -> Result<(), std::convert::Infallible> {
    if let Err(error) =
        crate::leaderboard_matchmaker::dispatch_pending_ladder_games(&app_state).await
    {
        tracing::error!(error = %format!("{error:#}"), "Ladder dispatch failed");
    }
    Ok(())
}

async fn backfill_achievements_callback(app_state: AppState) -> std::io::Result<()> {
    BackfillAchievementsJob
        .enqueue(app_state, "Backfill achievements".to_string(), Some(-10))
        .await
        .map_err(|error| std::io::Error::other(format!("{error:#}")))?;
    Ok(())
}

async fn reconcile_achievements_callback(app_state: AppState) -> std::io::Result<()> {
    ReconcileRecentAchievementsJob
        .enqueue(
            app_state,
            "Reconcile recent achievements".to_string(),
            Some(-10),
        )
        .await
        .map_err(|error| std::io::Error::other(format!("{error:#}")))?;
    Ok(())
}

pub(crate) async fn run_cron(
    app_state: AppState,
    registry: CronRegistry<AppState>,
    shutdown: CancellationToken,
) -> cja::Result<()> {
    Worker::new_with_timezone(
        app_state,
        registry,
        cja::jiff::tz::TimeZone::UTC,
        Duration::from_secs(CRON_POLL_SECS),
    )
    .run(shutdown)
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing::{field::Visit, instrument::WithSubscriber};
    use tracing_subscriber::{Layer, prelude::*};

    #[derive(Clone, Default)]
    struct Errors(Arc<Mutex<Vec<String>>>);

    struct ErrorField(Option<String>);

    impl Visit for ErrorField {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "error" {
                self.0 = Some(format!("{value:?}"));
            }
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "error" {
                self.0 = Some(value.to_owned());
            }
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for Errors {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut field = ErrorField(None);
            event.record(&mut field);
            if let Some(error) = field.0 {
                self.0.lock().unwrap().push(error);
            }
        }
    }

    #[test]
    fn matchmaker_cadence() {
        assert_eq!(MATCHMAKER_INTERVAL_SECS, 864);
        assert_eq!(LADDER_DISPATCH_INTERVAL_SECS, 5);
        const { assert!(CRON_POLL_SECS < MATCHMAKER_INTERVAL_SECS) };
    }

    use cja::cron::{IntervalSchedule, Schedule};

    #[test]
    fn play_reconcile_job_is_registered_with_configured_interval() {
        assert!(
            <crate::jobs::Jobs as cja::jobs::registry::JobRegistry<AppState>>::job_names()
                .contains(&"PlayGrantReconcileJob")
        );
        let mut config = AppConfig::test_default();
        for interval in [3600, 15] {
            config.play_grant_reconcile_interval_secs = interval;
            let registry = cron_registry(&config);
            let job = registry
                .get("PlayGrantReconcileJob")
                .expect("cron registered");
            assert!(
                matches!(&job.schedule, Schedule::Interval(IntervalSchedule(duration)) if *duration == Duration::from_secs(interval))
            );
        }
    }
    #[test]
    fn highlights_job_registered_hourly() {
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("WeeklyHighlightsJob")
            .expect("highlights registered");
        assert_eq!(
            job.description,
            Some("Compute and announce the weekly highlights digest")
        );
        let cja::cron::Schedule::Interval(interval) = &job.schedule else {
            panic!("highlights must use an interval");
        };
        assert_eq!(
            interval.0,
            Duration::from_secs(HIGHLIGHTS_CRON_INTERVAL_SECS)
        );
        assert_eq!(HIGHLIGHTS_CRON_INTERVAL_SECS, 60 * 60);
    }

    #[test]
    fn native_backup_cadence() {
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("NativeGameBackupJob")
            .expect("native backup registered");
        assert_eq!(
            job.description,
            Some("Discover arena-native games needing GCS archive")
        );
        let cja::cron::Schedule::Interval(interval) = &job.schedule else {
            panic!("native backup must use an interval");
        };
        assert_eq!(interval.0, Duration::from_secs(60 * 60));
    }

    #[test]
    fn turn_retention_cadence() {
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("TurnRetentionJob")
            .expect("turn retention registered");
        assert_eq!(
            job.description,
            Some("Prune archived native games' turns past retention")
        );
        let cja::cron::Schedule::Interval(interval) = &job.schedule else {
            panic!("turn retention must use an interval");
        };
        assert_eq!(interval.0, Duration::from_secs(60 * 60));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn turn_retention_cron_row_seeded_so_first_prune_is_not_at_boot(pool: sqlx::PgPool) {
        // 20261103210000 seeds the crons row: without it, cja's
        // IntervalSchedule::should_run treats the cron as never-run and
        // the first tick (2s poll) enqueues the prune batch at boot.
        let last_run_at: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar!("SELECT last_run_at FROM crons WHERE name = 'TurnRetentionJob'")
                .fetch_one(&pool)
                .await
                .expect("20261103210000 must seed the TurnRetentionJob cron row");
        let last_run_at: cja::jiff::Timestamp = last_run_at.to_rfc3339().parse().unwrap();
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("TurnRetentionJob")
            .expect("turn retention registered");
        // One second after the seeded last_run_at — i.e. right after the
        // deploy that applied the migration — the tick must not fire.
        let just_after_boot = last_run_at + cja::jiff::SignedDuration::from_secs(1);
        assert!(!job.schedule.should_run(
            Some(&last_run_at),
            just_after_boot,
            just_after_boot,
            &cja::jiff::tz::TimeZone::UTC
        ));
        // One registered interval (hourly) plus a second later, it must.
        let one_interval_later = last_run_at + cja::jiff::SignedDuration::from_secs(3601);
        assert!(job.schedule.should_run(
            Some(&last_run_at),
            one_interval_later,
            one_interval_later,
            &cja::jiff::tz::TimeZone::UTC
        ));
    }

    #[test]
    fn session_prune_cadence() {
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("SessionPruneJob")
            .expect("session prune registered");
        assert_eq!(
            job.description,
            Some("Prune expired sessions in bounded batches")
        );
        let cja::cron::Schedule::Interval(interval) = &job.schedule else {
            panic!("session prune must use an interval");
        };
        assert_eq!(interval.0, Duration::from_secs(SESSION_PRUNE_INTERVAL_SECS));
        assert_eq!(SESSION_PRUNE_INTERVAL_SECS, 60 * 60);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn session_prune_cron_row_seeded_so_first_prune_is_not_at_boot(pool: sqlx::PgPool) {
        // 20261108160000 seeds the crons row: without it, cja's
        // IntervalSchedule::should_run treats the cron as never-run and
        // the first tick (2s poll) enqueues the prune at boot — against
        // the 1M-row prod backlog.
        let last_run_at: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar!("SELECT last_run_at FROM crons WHERE name = 'SessionPruneJob'")
                .fetch_one(&pool)
                .await
                .expect("20261108160000 must seed the SessionPruneJob cron row");
        let last_run_at: cja::jiff::Timestamp = last_run_at.to_rfc3339().parse().unwrap();
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("SessionPruneJob")
            .expect("session prune registered");
        let just_after_boot = last_run_at + cja::jiff::SignedDuration::from_secs(1);
        assert!(!job.schedule.should_run(
            Some(&last_run_at),
            just_after_boot,
            just_after_boot,
            &cja::jiff::tz::TimeZone::UTC
        ));
        let one_interval_later = last_run_at + cja::jiff::SignedDuration::from_secs(3601);
        assert!(job.schedule.should_run(
            Some(&last_run_at),
            one_interval_later,
            one_interval_later,
            &cja::jiff::tz::TimeZone::UTC
        ));
    }

    #[test]
    fn play_history_walk_registered_at_walk_interval() {
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("PlayHistoryWalkJob")
            .expect("play history walk registered");
        assert_eq!(
            job.description,
            Some("Play history archive walk: backfill engine games oldest-first")
        );
        let cja::cron::Schedule::Interval(interval) = &job.schedule else {
            panic!("play history walk must use an interval");
        };
        assert_eq!(
            interval.0,
            Duration::from_secs(PLAY_HISTORY_WALK_INTERVAL_SECS)
        );
        assert_eq!(PLAY_HISTORY_WALK_INTERVAL_SECS, 5 * 60);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn play_history_walk_cron_row_seeded_so_first_tick_is_not_at_boot(pool: sqlx::PgPool) {
        // 20261105000000 seeds the crons row: without it, cja's
        // IntervalSchedule::should_run treats the cron as never-run and
        // the first tick (2s poll) enqueues the walk at boot.
        let last_run_at: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar!("SELECT last_run_at FROM crons WHERE name = 'PlayHistoryWalkJob'")
                .fetch_one(&pool)
                .await
                .expect("20261105000000 must seed the PlayHistoryWalkJob cron row");
        let last_run_at: cja::jiff::Timestamp = last_run_at.to_rfc3339().parse().unwrap();
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("PlayHistoryWalkJob")
            .expect("play history walk registered");
        let just_after_boot = last_run_at + cja::jiff::SignedDuration::from_secs(1);
        assert!(!job.schedule.should_run(
            Some(&last_run_at),
            just_after_boot,
            just_after_boot,
            &cja::jiff::tz::TimeZone::UTC
        ));
        let one_interval_later = last_run_at
            + cja::jiff::SignedDuration::from_secs(PLAY_HISTORY_WALK_INTERVAL_SECS as i64 + 1);
        assert!(job.schedule.should_run(
            Some(&last_run_at),
            one_interval_later,
            one_interval_later,
            &cja::jiff::tz::TimeZone::UTC
        ));
    }

    #[test]
    fn every_cron_job_is_dispatchable_by_the_worker() {
        let dispatchable =
            <crate::jobs::Jobs as cja::jobs::registry::JobRegistry<AppState>>::job_names();
        let mut undispatchable: Vec<_> = cron_registry(&AppConfig::test_default())
            .jobs()
            .keys()
            .copied()
            .filter(|name| !dispatchable.contains(name))
            .collect();
        undispatchable.sort_unstable();
        // Closure crons run in the cron worker; every Job cron is enqueued for
        // the job worker, which fails names missing from impl_job_registry!.
        // Job crons enqueue exactly once per interval across schedulers;
        // callback crons take the same claim, so they run at most once.
        assert_eq!(
            undispatchable,
            [
                "AchievementBackfillSchedule",
                "AchievementReconcileSchedule",
                "LeaderboardGameDispatch"
            ]
        );
    }

    #[test]
    fn active_week_backfill_runs_on_boot_then_hourly() {
        let registry = cron_registry(&AppConfig::test_default());
        let job = registry
            .get("CustomizationActiveWeekBackfillJob")
            .expect("active-week backfill registered");
        assert_eq!(
            job.description,
            Some("Credit historical finished-game weeks")
        );
        let cja::cron::Schedule::Interval(interval) = &job.schedule else {
            panic!("active-week backfill must use an interval");
        };
        assert_eq!(
            interval.0,
            Duration::from_secs(CUSTOMIZATION_ACTIVE_WEEK_BACKFILL_INTERVAL_SECS)
        );
        let now = cja::jiff::Timestamp::now();
        assert!(
            job.schedule
                .should_run(None, now, now, &cja::jiff::tz::TimeZone::UTC)
        );
        assert!(
            !job.schedule
                .should_run(Some(&now), now, now, &cja::jiff::tz::TimeZone::UTC)
        );
        assert!(job.schedule.should_run(
            Some(&(now - cja::jiff::SignedDuration::from_secs(7200))),
            now,
            now,
            &cja::jiff::tz::TimeZone::UTC
        ));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn achievement_schedules_enqueue_background_priority(pool: sqlx::PgPool) {
        let app = AppState::test_from_pool(pool.clone());
        let registry = cron_registry(&AppConfig::test_default());
        for (name, interval) in [
            (
                "AchievementBackfillSchedule",
                ACHIEVEMENT_BACKFILL_INTERVAL_SECS,
            ),
            (
                "AchievementReconcileSchedule",
                ACHIEVEMENT_RECONCILE_INTERVAL_SECS,
            ),
        ] {
            let schedule = registry.get(name).expect("achievement schedule registered");
            let cja::cron::Schedule::Interval(actual) = &schedule.schedule else {
                panic!("expected interval")
            };
            assert_eq!(actual.0, Duration::from_secs(interval));
        }
        backfill_achievements_callback(app.clone()).await.unwrap();
        reconcile_achievements_callback(app.clone()).await.unwrap();
        crate::jobs::GameRunnerJob {
            game_id: uuid::Uuid::new_v4(),
        }
        .enqueue(app.clone(), "Runner priority".to_string(), None)
        .await
        .unwrap();
        crate::jobs::AwardAchievementsForGameJob {
            game_id: uuid::Uuid::new_v4(),
        }
        .enqueue(app, "Award priority".to_string(), None)
        .await
        .unwrap();
        let rows: Vec<(String, i32)> = sqlx::query_as("SELECT name, priority FROM jobs")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(rows.contains(&("BackfillAchievementsJob".to_string(), -10)));
        assert!(rows.contains(&("ReconcileRecentAchievementsJob".to_string(), -10)));
        assert!(rows.contains(&("GameRunnerJob".to_string(), 0)));
        assert!(rows.contains(&("AwardAchievementsForGameJob".to_string(), 0)));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn next_backfill_schedule_resumes_an_unfinished_page(pool: sqlx::PgPool) {
        let app = AppState::test_from_pool(pool.clone());
        for number in 0..27_i64 {
            sqlx::query("INSERT INTO users (external_github_id, github_login) VALUES ($1, $2)")
                .bind(1644300 + number)
                .bind(format!("backfill-resume-{number}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        let page = crate::customizations::achievements::backfill_achievement_page(
            &pool,
            crate::customizations::achievements::def_release,
        )
        .await
        .unwrap();
        assert_eq!(page.processed, 25);
        assert!(!page.complete);
        backfill_achievements_callback(app.clone()).await.unwrap();
        BackfillAchievementsJob.run(app).await.unwrap();
        let completed: bool = sqlx::query_scalar(
            "SELECT completed_at IS NOT NULL FROM achievement_backfill_cursor WHERE singleton = TRUE"
        ).fetch_one(&pool).await.unwrap();
        assert!(completed);
    }

    #[tokio::test]
    async fn dispatch_callback_logs_cause_and_returns_success() -> cja::Result<()> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy("postgres://127.0.0.1:1/arena")?;
        let app = crate::state::AppState::test_from_pool(pool);
        let errors = Errors::default();
        dispatch_ladder_callback(app)
            .with_subscriber(tracing_subscriber::registry().with(errors.clone()))
            .await
            .expect("cron callback should absorb a dispatch failure");
        let logged = errors.0.lock().unwrap();
        assert!(
            logged.iter().any(
                |error| error.contains("Failed to acquire schedule connection")
                    && (error.contains("refused") || error.contains("timed out"))
            ),
            "missing error cause chain: {logged:?}"
        );
        Ok(())
    }
}
