use std::{path::Path, process::Command, time::Duration};

use cja::jobs::{
    Job,
    worker::{DEFAULT_MAX_RETRIES, job_worker},
};
use sqlx::PgPool;
use std::{num::NonZeroUsize, sync::Arc};
use tokio_util::sync::CancellationToken;

use super::{AppState, Jobs, SendNotificationEmailJob};
use crate::config::{AppConfig, DEFAULT_JOB_SHUTDOWN_DRAIN_SECS};
use uuid::Uuid;

fn assert_html_links_in_text(form: &std::collections::HashMap<String, String>) {
    let html = form.get("html").expect("HTML part");
    let text = form.get("text").expect("text part");
    for href in html
        .split("href=\"")
        .skip(1)
        .map(|part| part.split('"').next().unwrap())
    {
        let href = href
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        assert!(text.contains(&href), "HTML link missing from text: {href}");
    }
}

#[test]
fn html_link_parity_decodes_ampersands() {
    let form = std::collections::HashMap::from([
        (
            "html".to_string(),
            "<a href=\"https://arena.example/claim?a=1&amp;b=2\">Claim</a>".to_string(),
        ),
        (
            "text".to_string(),
            "https://arena.example/claim?a=1&b=2".to_string(),
        ),
    ]);
    assert_html_links_in_text(&form);
}

mod idle_gate_probes {
    use super::AppState;
    use cja::jobs::Job;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, Deserialize, Serialize)]
    pub struct StartedJob {
        pub id: uuid::Uuid,
    }

    #[async_trait::async_trait]
    impl Job<AppState> for StartedJob {
        const NAME: &'static str = "StartedJob";

        async fn run(&self, state: AppState) -> cja::Result<()> {
            sqlx::query(
                "INSERT INTO job_start_markers (id, started_at) VALUES ($1, clock_timestamp())",
            )
            .bind(self.id)
            .execute(&state.db)
            .await?;
            tokio::time::sleep(Duration::from_secs(3)).await;
            sqlx::query(
                "UPDATE job_start_markers SET finished_at = clock_timestamp() WHERE id = $1",
            )
            .bind(self.id)
            .execute(&state.db)
            .await?;
            Ok(())
        }
    }

    use std::time::Duration;
    cja::impl_job_registry!(AppState, StartedJob);
}

async fn run_idle_gate_burst(pool: PgPool, via_enqueue: bool) -> cja::Result<()> {
    use idle_gate_probes::StartedJob;

    sqlx::query("CREATE TABLE job_start_markers (id uuid PRIMARY KEY, started_at timestamptz NOT NULL, finished_at timestamptz)")
        .execute(&pool)
        .await?;
    let worker_pool = sqlx::postgres::PgPoolOptions::new()
        // CI's PostgreSQL service allows 100 clients; two burst tests may run
        // together, while each job releases its connection before sleeping.
        .max_connections(30)
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    let mut state = AppState::test_from_pool(worker_pool);
    let job = &mut Arc::make_mut(&mut state.config).job;
    job.workers = 100;
    job.idle_pollers = 2;
    job.poll_interval_ms = 200;
    state.idle_poll_gate =
        cja::jobs::worker::IdlePollGate::new(NonZeroUsize::new(2).expect("nonzero"));

    let shutdown = CancellationToken::new();
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..state.config.job.workers {
        workers.spawn(crate::job_worker_future(
            state.clone(),
            idle_gate_probes::Jobs,
            shutdown.clone(),
            Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS),
        ));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let result: cja::Result<()> = async {
        for _ in 0..32 {
            let item = StartedJob { id: uuid::Uuid::new_v4() };
            if via_enqueue {
                item.enqueue(state.clone(), "idle-gate-burst".to_owned(), None).await?;
            } else {
                sqlx::query("INSERT INTO jobs (job_id, name, payload, context, priority) VALUES ($1, $2, $3, 'idle-gate-burst', 0)")
                    .bind(uuid::Uuid::new_v4())
                    .bind(StartedJob::NAME)
                    .bind(serde_json::to_value(item)?)
                    .execute(&pool)
                    .await?;
            }
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let started: i64 = sqlx::query_scalar("SELECT count(*) FROM job_start_markers")
                    .fetch_one(&pool)
                    .await?;
                if started == 32 { break Ok::<(), cja::color_eyre::Report>(()); }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await??;
        let latest_start: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT max(started_at) FROM job_start_markers")
            .fetch_one(&pool).await?;
        let earliest_start: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT min(started_at) FROM job_start_markers")
            .fetch_one(&pool).await?;
        cja::color_eyre::eyre::ensure!(
            latest_start - earliest_start < chrono::Duration::seconds(2),
            "burst took too long to enter job bodies"
        );
        Ok(())
    }.await;

    shutdown.cancel();
    let drained = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(worker) = workers.join_next().await {
            worker??;
        }
        Ok::<(), cja::color_eyre::Report>(())
    })
    .await;
    if drained.is_err() {
        workers.abort_all();
    }
    drained??;
    let locked: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE locked_by IS NOT NULL")
        .fetch_one(&pool)
        .await?;
    cja::color_eyre::eyre::ensure!(locked == 0, "worker shutdown left {locked} locks");
    let active_overlap: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM job_start_markers WHERE started_at < (SELECT min(finished_at) FROM job_start_markers)"
    ).fetch_one(&pool).await?;
    cja::color_eyre::eyre::ensure!(
        active_overlap >= 32,
        "only {active_overlap} jobs were concurrently active"
    );
    result
}

#[sqlx::test(migrations = "../migrations")]
async fn gated_workers_pick_up_local_enqueue_burst(pool: PgPool) -> cja::Result<()> {
    run_idle_gate_burst(pool, true).await
}

#[sqlx::test(migrations = "../migrations")]
async fn gated_workers_pick_up_sql_insert_burst(pool: PgPool) -> cja::Result<()> {
    run_idle_gate_burst(pool, false).await
}

#[sqlx::test(migrations = "../migrations")]
async fn free_worker_takes_game_before_backup_backlog(pool: PgPool) -> cja::Result<()> {
    use idle_gate_probes::StartedJob;

    sqlx::query("CREATE TABLE job_start_markers (id uuid PRIMARY KEY, started_at timestamptz NOT NULL, finished_at timestamptz)")
        .execute(&pool).await?;
    let mut state = AppState::test_from_pool(pool.clone());
    Arc::make_mut(&mut state.config).job.poll_interval_ms = 200;
    let shutdown = CancellationToken::new();
    let mut worker = tokio::spawn(crate::job_worker_future(
        state.clone(),
        idle_gate_probes::Jobs,
        shutdown.clone(),
        Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS),
    ));
    let result: cja::Result<()> = async {
        let running = StartedJob {
            id: uuid::Uuid::new_v4(),
        };
        running
            .clone()
            .enqueue(state.clone(), "priority-test".into(), Some(0))
            .await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM job_start_markers")
                    .fetch_one(&pool)
                    .await?;
                if count == 1 {
                    break Ok::<(), cja::color_eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let backup = StartedJob {
            id: uuid::Uuid::new_v4(),
        };
        let game = StartedJob {
            id: uuid::Uuid::new_v4(),
        };
        backup
            .clone()
            .enqueue(state.clone(), "priority-test".into(), Some(-10))
            .await?;
        game.clone()
            .enqueue(state.clone(), "priority-test".into(), Some(0))
            .await?;
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM job_start_markers")
                    .fetch_one(&pool)
                    .await?;
                if count == 3 {
                    break Ok::<(), cja::color_eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let first: uuid::Uuid = sqlx::query_scalar(
            "SELECT id FROM job_start_markers WHERE id IN ($1, $2) ORDER BY started_at LIMIT 1",
        )
        .bind(game.id)
        .bind(backup.id)
        .fetch_one(&pool)
        .await?;
        cja::color_eyre::eyre::ensure!(first == game.id, "backup claimed before game");
        Ok(())
    }
    .await;
    shutdown.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(8), &mut worker).await;
    if joined.is_err() {
        worker.abort();
    }
    joined???;
    let locked: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE locked_by IS NOT NULL")
        .fetch_one(&pool)
        .await?;
    cja::color_eyre::eyre::ensure!(locked == 0, "shutdown left {locked} locks");
    result
}

/// Poll every 20 ms until `cond` is true, erroring after `timeout`.
/// Test helper for behavior probes against live workers.
async fn poll_until<F>(timeout: Duration, mut cond: impl FnMut() -> F) -> cja::Result<()>
where
    F: std::future::Future<Output = cja::Result<bool>>,
{
    tokio::time::timeout(timeout, async {
        loop {
            if cond().await? {
                return Ok::<(), cja::color_eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| cja::color_eyre::eyre::eyre!("condition not met within {timeout:?}"))??;
    Ok(())
}

/// Spawn `count` job workers through the REAL `crate::job_worker_future`
/// path — i.e. the real `JobConfig::worker_config`, whose
/// `type_concurrency` must be `ConcurrencyTracker::process_shared()`
/// (DEV-2427). The short drain is deliberate: probe bodies only sleep,
/// so a dropped body is the cheap shutdown path.
async fn spawn_real_workers<R>(
    state: &AppState,
    make_registry: impl Fn() -> R,
    shutdown: CancellationToken,
    count: usize,
) -> tokio::task::JoinSet<cja::Result<()>>
where
    R: cja::jobs::registry::JobRegistry<AppState> + std::marker::Send + Sync + 'static,
{
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..count {
        workers.spawn(crate::job_worker_future(
            state.clone(),
            make_registry(),
            shutdown.clone(),
            Duration::from_millis(500),
        ));
    }
    workers
}

/// Cancel, join (8 s cap, abort on timeout), and assert every lock was
/// released — the `run_idle_gate_burst` teardown, shared so a failed
/// assertion still drains its workers before propagating.
async fn drain_workers_and_assert_unlocked(
    mut workers: tokio::task::JoinSet<cja::Result<()>>,
    shutdown: CancellationToken,
    pool: &PgPool,
) -> cja::Result<()> {
    shutdown.cancel();
    let drained = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(worker) = workers.join_next().await {
            worker??;
        }
        Ok::<(), cja::color_eyre::Report>(())
    })
    .await;
    if drained.is_err() {
        workers.abort_all();
    }
    drained??;
    let locked: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE locked_by IS NOT NULL")
        .fetch_one(pool)
        .await?;
    cja::color_eyre::eyre::ensure!(locked == 0, "worker shutdown left {locked} locks");
    Ok(())
}

async fn count_locked(pool: &PgPool, name: &str) -> cja::Result<i64> {
    let locked: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE name = $1 AND locked_by IS NOT NULL")
            .bind(name)
            .fetch_one(pool)
            .await?;
    Ok(locked)
}

mod concurrency_probes {
    //! Probe job types for the DEV-2427 concurrency-cap tests. Names are
    //! unique to this module so the process-wide `ConcurrencyTracker`
    //! (keyed by job name) can never couple with another test's workers.

    use super::AppState;
    use cja::jobs::{Concurrency, Job};
    use serde::{Deserialize, Serialize};
    use std::num::NonZeroUsize;
    use std::time::Duration;

    /// Cap-1 probe: marks its start, sleeps 3 s, marks its finish.
    /// `PerProcess(1)` means only one attempt of this type may be claimed
    /// at a time across ALL workers sharing the process-wide tracker.
    #[derive(Clone, Debug, Deserialize, Serialize)]
    pub struct CapOneProbeJob {
        pub id: uuid::Uuid,
    }

    #[async_trait::async_trait]
    impl Job<AppState> for CapOneProbeJob {
        const NAME: &'static str = "CapOneProbeJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcess(NonZeroUsize::MIN);

        async fn run(&self, state: AppState) -> cja::Result<()> {
            sqlx::query("INSERT INTO cap_probe_markers (id, kind) VALUES ($1, 'cap')")
                .bind(self.id)
                .execute(&state.db)
                .await?;
            tokio::time::sleep(Duration::from_secs(3)).await;
            sqlx::query("UPDATE cap_probe_markers SET finished = TRUE WHERE id = $1")
                .bind(self.id)
                .execute(&state.db)
                .await?;
            Ok(())
        }
    }

    /// Uncapped probe: proves workers never starve on other types while
    /// a capped type is saturated (saturated rows are invisible at claim).
    #[derive(Clone, Debug, Deserialize, Serialize)]
    pub struct FastProbeJob {
        pub id: uuid::Uuid,
    }

    #[async_trait::async_trait]
    impl Job<AppState> for FastProbeJob {
        const NAME: &'static str = "FastProbeJob";

        async fn run(&self, state: AppState) -> cja::Result<()> {
            sqlx::query("INSERT INTO cap_probe_markers (id, kind) VALUES ($1, 'fast')")
                .bind(self.id)
                .execute(&state.db)
                .await?;
            Ok(())
        }
    }

    cja::impl_job_registry!(AppState, CapOneProbeJob, FastProbeJob);
}

mod shared_key_probes {
    //! Probe job types for the DEV-2432 shared-key tests. Every probe has
    //! a unique `NAME` AND a unique shared key (never the real `"archive"`
    //! key — only `wedged_archive_key_does_not_starve_game_runners` may
    //! contend that), so the process-wide `ConcurrencyTracker` can never
    //! couple with another test's workers.

    use super::AppState;
    use cja::jobs::{Concurrency, Job};
    use serde::{Deserialize, Serialize};
    use std::num::NonZeroUsize;
    use std::time::Duration;

    /// Inserts a start marker, sleeps, stamps `finished_at` — so marker
    /// intervals expose exactly when each attempt held the key.
    async fn mark_start_finish(state: &AppState, kind: &'static str) -> cja::Result<()> {
        sqlx::query("INSERT INTO shared_key_probe_markers (id, kind) VALUES ($1, $2)")
            .bind(uuid::Uuid::new_v4())
            .bind(kind)
            .execute(&state.db)
            .await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        sqlx::query(
            "UPDATE shared_key_probe_markers SET finished_at = NOW() \
             WHERE id = (SELECT id FROM shared_key_probe_markers WHERE kind = $1 ORDER BY started_at DESC LIMIT 1)",
        )
        .bind(kind)
        .execute(&state.db)
        .await?;
        Ok(())
    }

    pub mod serial {
        //! Two types sharing one limit-1 key: their attempts must never
        //! overlap.
        use super::*;

        #[derive(Clone, Debug, Deserialize, Serialize)]
        pub struct SerialAProbeJob;

        #[async_trait::async_trait]
        impl Job<AppState> for SerialAProbeJob {
            const NAME: &'static str = "SerialAProbeJob";
            const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
                key: "test-archive-serial",
                limit: NonZeroUsize::MIN,
            };

            async fn run(&self, state: AppState) -> cja::Result<()> {
                mark_start_finish(&state, "serial-a").await
            }
        }

        #[derive(Clone, Debug, Deserialize, Serialize)]
        pub struct SerialBProbeJob;

        #[async_trait::async_trait]
        impl Job<AppState> for SerialBProbeJob {
            const NAME: &'static str = "SerialBProbeJob";
            const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
                key: "test-archive-serial",
                limit: NonZeroUsize::MIN,
            };

            async fn run(&self, state: AppState) -> cja::Result<()> {
                mark_start_finish(&state, "serial-b").await
            }
        }

        cja::impl_job_registry!(AppState, SerialAProbeJob, SerialBProbeJob);
    }

    pub mod runtime {
        //! A hung holder bounded by `MAX_RUNTIME` plus a fast sibling on
        //! the same key: the expiry must free the key so the sibling is
        //! claimed.
        use super::*;

        #[derive(Clone, Debug, Deserialize, Serialize)]
        pub struct HungRuntimeProbeJob;

        #[async_trait::async_trait]
        impl Job<AppState> for HungRuntimeProbeJob {
            const NAME: &'static str = "HungRuntimeProbeJob";
            const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
                key: "test-archive-runtime",
                limit: NonZeroUsize::MIN,
            };
            const MAX_RUNTIME: Duration = Duration::from_secs(2);

            async fn run(&self, state: AppState) -> cja::Result<()> {
                sqlx::query("INSERT INTO shared_key_probe_markers (id, kind) VALUES ($1, 'hung')")
                    .bind(uuid::Uuid::new_v4())
                    .execute(&state.db)
                    .await?;
                // Hang: the claim commits before the body runs, so the
                // start marker (not `locked_by`) is the reliable signal.
                std::future::pending().await
            }
        }

        #[derive(Clone, Debug, Deserialize, Serialize)]
        pub struct FastSiblingProbeJob;

        #[async_trait::async_trait]
        impl Job<AppState> for FastSiblingProbeJob {
            const NAME: &'static str = "FastSiblingProbeJob";
            const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
                key: "test-archive-runtime",
                limit: NonZeroUsize::MIN,
            };

            async fn run(&self, state: AppState) -> cja::Result<()> {
                sqlx::query(
                    "INSERT INTO shared_key_probe_markers (id, kind) VALUES ($1, 'fast-sibling')",
                )
                .bind(uuid::Uuid::new_v4())
                .execute(&state.db)
                .await?;
                Ok(())
            }
        }

        cja::impl_job_registry!(AppState, HungRuntimeProbeJob, FastSiblingProbeJob);
    }
}

/// DEV-2427: a job type declaring `PerProcess(1)` is claimed once at a
/// time across workers sharing the process-wide tracker wired by
/// `JobConfig::worker_config` — the tracker must be
/// `ConcurrencyTracker::process_shared()`, or every worker counts alone
/// and the cap silently becomes "one per worker" (100 concurrent
/// backups on prod's worker count). Bypass probe: temporarily swap in
/// `ConcurrencyTracker::isolated()` and this test fails.
#[sqlx::test(migrations = "../migrations")]
async fn capped_type_is_claimed_once_through_worker_config(pool: PgPool) -> cja::Result<()> {
    use concurrency_probes::{CapOneProbeJob, FastProbeJob};

    let markers = |kind: &'static str| {
        let pool = pool.clone();
        async move {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM cap_probe_markers WHERE kind = $1")
                    .bind(kind)
                    .fetch_one(&pool)
                    .await?;
            Ok::<i64, cja::color_eyre::Report>(count)
        }
    };

    sqlx::query(
        "CREATE TABLE cap_probe_markers (id uuid PRIMARY KEY, kind text NOT NULL, finished boolean NOT NULL DEFAULT FALSE)",
    )
    .execute(&pool)
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    Arc::make_mut(&mut state.config).job.poll_interval_ms = 200;

    for _ in 0..2 {
        CapOneProbeJob {
            id: uuid::Uuid::new_v4(),
        }
        .enqueue(state.clone(), "cap-probe".into(), None)
        .await?;
    }
    FastProbeJob {
        id: uuid::Uuid::new_v4(),
    }
    .enqueue(state.clone(), "cap-probe".into(), None)
    .await?;

    let shutdown = CancellationToken::new();
    let workers =
        spawn_real_workers(&state, || concurrency_probes::Jobs, shutdown.clone(), 3).await;

    let result: cja::Result<()> = async {
        // All three attempt starts happen (fast types never starve) ...
        poll_until(Duration::from_secs(3), || async {
            Ok(markers("cap").await? == 1 && markers("fast").await? == 1)
        })
        .await?;
        // ... but while the first cap attempt sleeps its 3 s, the second
        // cap row stays unclaimed: the type is saturated at claim.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let started = markers("cap").await?;
        cja::color_eyre::eyre::ensure!(
            started == 1,
            "second cap started concurrently: {started} markers"
        );
        let locked = count_locked(&pool, "CapOneProbeJob").await?;
        cja::color_eyre::eyre::ensure!(locked == 1, "expected 1 locked cap row, found {locked}");
        // After the first finishes, the second starts — the cap releases;
        // no deadlock.
        poll_until(Duration::from_secs(6), || async {
            Ok(markers("cap").await? == 2)
        })
        .await?;
        Ok(())
    }
    .await;

    drain_workers_and_assert_unlocked(workers, shutdown, &pool).await?;
    result
}

/// DEV-2432 incident regression (2026-11-16: 98/100 workers parked
/// behind one hung archive holding the old in-body `BACKUP_SLOT`; game
/// runners went unclaimed and matchmaking froze ~3 h). The two archive
/// types share one cja `PerProcessShared` key (`"archive"`, limit 1):
/// while the key is saturated — here held from OUTSIDE the worker, the
/// wedge shape — every archive row is invisible at claim, so a wedged
/// holder parks ZERO workers and a game enqueued alongside the archive
/// rows is still claimed and run.
///
/// Worst-case external hold time: the runner-error poll (≤3 s) plus the
/// ~1 s exclusion stability window ≈ ≤4 s from `try_acquire` to
/// `drop(held)`; the ≤10 s drain runs AFTER the hold is released.
///
/// Division of proof: this test's exclusion + drain steps prove the real
/// two types' WIRING (excluded at claim while the "archive" key is
/// held, claimed once it is released);
/// `shared_key_types_never_run_concurrently` proves NON-OVERLAP via
/// marker intervals. No locked-row count here: a claim on a shared key
/// can briefly lock a second row before yielding it back (see that
/// test's doc), so "≤1 archive row locked" is not an invariant
/// (DEV-2625). `Worker::new` also runs cja's `validate_shared_limits`
/// on spawn, so a same-key-conflicting-limits registry fails here
/// immediately.
///
/// INVARIANT: the cja type-concurrency tracker is process-wide and keyed
/// by `ConcurrencyScope` (type name or shared key), so this is the ONLY
/// test in the arena bin allowed to contend the real `"archive"` key and
/// spawn workers through the real `crate::jobs::Jobs` registry (it
/// enqueues exactly the two archive rows + one `GameRunnerJob`). Every
/// other worker test must use probe types with unique `NAME`s AND
/// unique shared keys, never the real `"archive"` key.
#[sqlx::test(migrations = "../migrations")]
async fn wedged_archive_key_does_not_starve_game_runners(pool: PgPool) -> cja::Result<()> {
    const ARCHIVE_JOB_NAMES: [&str; 2] = ["NativeBackupSingleGameJob", "PruneGameTurnsJob"];

    let mut state = AppState::test_from_pool(pool.clone());
    Arc::make_mut(&mut state.config).job.poll_interval_ms = 200;

    // Hold the REAL "archive" key from outside, before any worker runs —
    // exactly the wedge shape (a hung holder that has not yet hit its
    // MAX_RUNTIME). `try_acquire` takes the scope by value.
    let held = cja::jobs::ConcurrencyTracker::process_shared()
        .try_acquire(
            cja::jobs::ConcurrencyScope::Shared(super::BACKUP_ARCHIVE_KEY.to_owned()),
            NonZeroUsize::MIN,
        )
        .expect("the shared archive key must be free before any worker runs");

    // All three rows enqueued together, BEFORE any worker runs (the
    // incident's order: archive rows parked first, the game alongside).
    crate::jobs::NativeBackupSingleGameJob {
        game_id: Uuid::new_v4(),
    }
    .enqueue(state.clone(), "test".into(), None)
    .await?;
    crate::jobs::PruneGameTurnsJob {
        game_id: Uuid::new_v4(),
    }
    .enqueue(state.clone(), "test".into(), None)
    .await?;
    crate::jobs::GameRunnerJob {
        game_id: Uuid::new_v4(),
    }
    .enqueue(state.clone(), "game".into(), None)
    .await?;

    let shutdown = CancellationToken::new();
    let workers = spawn_real_workers(&state, || crate::jobs::Jobs, shutdown.clone(), 3).await;

    // Each of the two archive rows is still queued, unclaimed, and never
    // attempted while the key is held. Deliberately stronger than
    // `count_locked == 0`: cja DELETES successful attempts and failed
    // attempts return with `error_count >= 1`, so a miswired type gets
    // its row claimed and completes, collapsing this count to 0.
    let archive_rows_never_attempted = || async {
        for name in ARCHIVE_JOB_NAMES {
            let queued: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM jobs WHERE name = $1 AND locked_by IS NULL AND error_count = 0",
            )
            .bind(name)
            .fetch_one(&pool)
            .await?;
            cja::color_eyre::eyre::ensure!(
                queued == 1,
                "archive row for {name} must sit unclaimed and never-attempted \
                 while the shared archive key is held (found {queued})"
            );
        }
        Ok::<(), cja::color_eyre::Report>(())
    };

    let result: cja::Result<()> = async {
        // FIRST the liveness proof: the runner is claimed and fails fast
        // ("Game not found" — a fresh UUID has no game row); that error IS
        // the proof a worker was free and actively claiming DURING the
        // exclusion window.
        poll_until(Duration::from_secs(3), || async {
            let row: Option<(i32, Option<String>)> = sqlx::query_as(
                "SELECT error_count, last_error_message FROM jobs WHERE name = 'GameRunnerJob'",
            )
            .fetch_optional(&pool)
            .await?;
            Ok(matches!(&row, Some((count, Some(msg))) if *count >= 1 && msg.contains("Game not found")))
        })
        .await?;

        // THEN the exclusion stability window: assert, sleep ~1 s, assert
        // again — the two archive rows never moved while the key was held.
        archive_rows_never_attempted().await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        archive_rows_never_attempted().await?;
        Ok(())
    }
    .await;

    // Release the wedge; both archive rows must now drain. Drain-to-zero
    // proves each row WAS claimed (rows only disappear through a claim).
    // Expected outcomes: native — skips missing game → Ok; prune —
    // predicate no match → Ok. Releasing an external hold wakes no idle
    // worker; at 200 ms polling the 10 s drain window is ample.
    drop(held);
    let drain_result: cja::Result<()> = poll_until(Duration::from_secs(10), || async {
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE name = ANY($1)")
            .bind(&ARCHIVE_JOB_NAMES[..])
            .fetch_one(&pool)
            .await?;
        Ok(remaining == 0)
    })
    .await;

    drain_workers_and_assert_unlocked(workers, shutdown, &pool).await?;
    result?;
    drain_result?;
    Ok(())
}

/// DEV-2432: two job types sharing one `PerProcessShared` key never run
/// concurrently — attempts across BOTH types are serialized on one
/// budget. Asserted via pairwise-disjoint marker intervals (an overlap
/// that starts and finishes between polls still shows in the intervals),
/// plus at most one unfinished marker on every poll iteration while
/// waiting.
///
/// Deliberately NOT asserted: "at most one probe row locked". cja's claim
/// filters saturated keys with a snapshot taken BEFORE the claim query and
/// only takes the slot after the claim returns, so two workers can both
/// claim rows on this key; the loser's `try_acquire` fails and it yields
/// the row back uncharged (DEV-2625). Two rows are briefly locked while
/// one body runs. It happens on nearly every run at worker start (the
/// enqueue wake and the periodic poller claim together) and at a few
/// percent of handoffs (the periodic poll lands inside the finishing
/// worker's next claim).
#[sqlx::test(migrations = "../migrations")]
async fn shared_key_types_never_run_concurrently(pool: PgPool) -> cja::Result<()> {
    use shared_key_probes::serial::{SerialAProbeJob, SerialBProbeJob};

    sqlx::query(
        "CREATE TABLE shared_key_probe_markers (id uuid PRIMARY KEY, kind text NOT NULL, started_at timestamptz NOT NULL DEFAULT NOW(), finished_at timestamptz)",
    )
    .execute(&pool)
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    Arc::make_mut(&mut state.config).job.poll_interval_ms = 200;

    for _ in 0..2 {
        SerialAProbeJob
            .enqueue(state.clone(), "probe".into(), None)
            .await?;
        SerialBProbeJob
            .enqueue(state.clone(), "probe".into(), None)
            .await?;
    }

    let shutdown = CancellationToken::new();
    let workers = spawn_real_workers(
        &state,
        || shared_key_probes::serial::Jobs,
        shutdown.clone(),
        3,
    )
    .await;

    let result: cja::Result<()> = async {
        poll_until(Duration::from_secs(10), || async {
            // One statement, so both counts come from one snapshot.
            let (finished, running): (i64, i64) = sqlx::query_as(
                "SELECT count(*) FILTER (WHERE finished_at IS NOT NULL), \
                        count(*) FILTER (WHERE finished_at IS NULL) \
                 FROM shared_key_probe_markers",
            )
            .fetch_one(&pool)
            .await?;
            cja::color_eyre::eyre::ensure!(
                running <= 1,
                "{running} probe bodies running at once on key test-archive-serial; \
                 the shared key must serialize them"
            );
            Ok(finished == 4)
        })
        .await?;

        let intervals: Vec<(
            String,
            chrono::DateTime<chrono::Utc>,
            chrono::DateTime<chrono::Utc>,
        )> = sqlx::query_as(
            "SELECT kind, started_at, finished_at FROM shared_key_probe_markers \
                 ORDER BY started_at",
        )
        .fetch_all(&pool)
        .await?;
        cja::color_eyre::eyre::ensure!(
            intervals.len() == 4,
            "expected 4 probe markers, found {}",
            intervals.len()
        );
        for (i, (kind_a, start_a, end_a)) in intervals.iter().enumerate() {
            for (kind_b, start_b, end_b) in intervals.iter().skip(i + 1) {
                let disjoint = end_a <= start_b || end_b <= start_a;
                cja::color_eyre::eyre::ensure!(
                    disjoint,
                    "probe intervals overlapped on key test-archive-serial: \
                     {kind_a} [{start_a:?}..{end_a:?}] vs {kind_b} [{start_b:?}..{end_b:?}]"
                );
            }
        }
        Ok(())
    }
    .await;

    drain_workers_and_assert_unlocked(workers, shutdown, &pool).await?;
    result
}

/// DEV-2432: a holder hung past its `MAX_RUNTIME` frees the shared key —
/// the expiry drops the attempt future, which releases the worker's slot
/// handle, so a sibling on the same key becomes claimable. The hung row
/// retries with backoff (its terminal state is NOT asserted); the
/// load-bearing assertions are the sibling's completion and the
/// "max runtime" error on the hung row.
#[sqlx::test(migrations = "../migrations")]
async fn hung_holder_frees_shared_key_at_max_runtime(pool: PgPool) -> cja::Result<()> {
    use shared_key_probes::runtime::{FastSiblingProbeJob, HungRuntimeProbeJob};

    sqlx::query(
        "CREATE TABLE shared_key_probe_markers (id uuid PRIMARY KEY, kind text NOT NULL, started_at timestamptz NOT NULL DEFAULT NOW(), finished_at timestamptz)",
    )
    .execute(&pool)
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    Arc::make_mut(&mut state.config).job.poll_interval_ms = 200;

    HungRuntimeProbeJob
        .enqueue(state.clone(), "probe".into(), None)
        .await?;

    let shutdown = CancellationToken::new();
    let workers = spawn_real_workers(
        &state,
        || shared_key_probes::runtime::Jobs,
        shutdown.clone(),
        3,
    )
    .await;

    let result: cja::Result<()> = async {
        // Wait for the hung probe's START MARKER (the claim commits before
        // the body runs; `locked_by` alone can miss it), then enqueue the
        // sibling: it is invisible at claim while the key is held.
        poll_until(Duration::from_secs(3), || async {
            let hung_started: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM shared_key_probe_markers WHERE kind = 'hung'",
            )
            .fetch_one(&pool)
            .await?;
            Ok(hung_started == 1)
        })
        .await?;
        FastSiblingProbeJob
            .enqueue(state.clone(), "probe".into(), None)
            .await?;

        // Best-effort only: at ~1 s the hung attempt (2 s budget) still
        // holds the key, so the sibling should not have started. Soft on
        // purpose — scheduler starvation can compress this window; the
        // load-bearing assertions below are the sibling completing and
        // the "max runtime" error text.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let early: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM shared_key_probe_markers WHERE kind = 'fast-sibling'",
        )
        .fetch_one(&pool)
        .await?;
        if early == 0 {
            tracing::info!(
                "sibling not started while the hung probe held the key test-archive-runtime"
            );
        }

        // The hung attempt dies at its 2 s MAX_RUNTIME → the worker's slot
        // handle releases → the key frees → the sibling is claimed and
        // completes; the hung row carries the "max runtime" error.
        poll_until(Duration::from_secs(10), || async {
            let sibling_done: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM shared_key_probe_markers WHERE kind = 'fast-sibling'",
            )
            .fetch_one(&pool)
            .await?;
            let max_runtime_error: Option<String> = sqlx::query_scalar(
                "SELECT last_error_message FROM jobs WHERE name = 'HungRuntimeProbeJob'",
            )
            .fetch_optional(&pool)
            .await?
            .flatten();
            Ok(sibling_done == 1
                && max_runtime_error.is_some_and(|msg| msg.contains("max runtime")))
        })
        .await?;
        Ok(())
    }
    .await;

    drain_workers_and_assert_unlocked(workers, shutdown, &pool).await?;
    result
}

/// Run manually against an isolated PostgreSQL cluster with at least 200
/// available connections. This measures the same table counters used in prod.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "60-second before/after idle poll measurement"]
async fn idle_claim_scan_rate_before_and_after_gate(pool: PgPool) -> cja::Result<()> {
    for gated in [false, true] {
        let worker_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(200)
            .connect_with(pool.connect_options().as_ref().clone())
            .await?;
        let mut state = AppState::test_from_pool(worker_pool);
        let job = &mut Arc::make_mut(&mut state.config).job;
        job.workers = 100;
        job.idle_pollers = 2;
        job.poll_interval_ms = 200;
        state.idle_poll_gate =
            cja::jobs::worker::IdlePollGate::new(NonZeroUsize::new(2).expect("nonzero"));
        let shutdown = CancellationToken::new();
        let mut workers = tokio::task::JoinSet::new();
        for _ in 0..100 {
            let worker_config = state.config.job.worker_config(
                Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS),
                state.idle_poll_gate.clone(),
            );
            let worker_config = if gated {
                worker_config
            } else {
                cja::jobs::worker::JobWorkerConfig {
                    idle_poll_gate: None,
                    ..worker_config
                }
            };
            workers.spawn(job_worker(
                state.clone(),
                idle_gate_probes::Jobs,
                Duration::from_millis(200),
                DEFAULT_MAX_RETRIES,
                shutdown.clone(),
                worker_config,
            ));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut stats = pool.acquire().await?;
        sqlx::query("SET default_transaction_read_only = on")
            .execute(&mut *stats)
            .await?;
        sqlx::query("SELECT pg_stat_clear_snapshot()")
            .execute(&mut *stats)
            .await?;
        let before: i64 = sqlx::query_scalar(
            "SELECT seq_scan + idx_scan FROM pg_stat_user_tables WHERE schemaname = 'public' AND relname = 'jobs'"
        ).fetch_one(&mut *stats).await?;
        let started_at = chrono::Utc::now();
        let instant = std::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(60)).await;
        sqlx::query("SELECT pg_stat_clear_snapshot()")
            .execute(&mut *stats)
            .await?;
        let after: i64 = sqlx::query_scalar(
            "SELECT seq_scan + idx_scan FROM pg_stat_user_tables WHERE schemaname = 'public' AND relname = 'jobs'"
        ).fetch_one(&mut *stats).await?;
        let elapsed = instant.elapsed().as_secs_f64();
        let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE locked_by IS NULL")
            .fetch_one(&pool)
            .await?;
        let running: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE locked_by IS NOT NULL")
                .fetch_one(&pool)
                .await?;
        println!(
            "gated={gated} started_at={started_at} ended_at={} workers=100 idle_pollers=2 interval_ms=200 before={before} after={after} delta={} elapsed_secs={elapsed:.3} scans_per_sec={:.2} queued={queued} running={running}",
            chrono::Utc::now(),
            after - before,
            (after - before) as f64 / elapsed
        );
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(worker) = workers.join_next().await {
                worker??;
            }
            Ok::<(), cja::color_eyre::Report>(())
        })
        .await??;
    }
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn exhausted_job_is_archived_and_worker_continues(pool: PgPool) -> cja::Result<()> {
    let failed_id = uuid::Uuid::new_v4();
    let healthy_id = uuid::Uuid::new_v4();
    // A registered job whose first fetch deterministically fails: the
    // leaderboard game does not exist, so `update_ratings` errors before
    // any side effect. (An unknown job NAME no longer works for this:
    // cja #87 releases unknown names uncharged on an age-scaled delay
    // instead of charging them toward dead-letter.) Higher priority
    // guarantees it runs before the healthy control job.
    let created_at = sqlx::query_scalar!(
        "INSERT INTO jobs (job_id, name, payload, context, priority, error_count)
         VALUES ($1, 'LeaderboardRatingUpdateJob', $3, 'migration-test', 10, $2)
         RETURNING created_at",
        failed_id,
        DEFAULT_MAX_RETRIES,
        serde_json::json!({"leaderboard_game_id": failed_id}),
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query!(
        "INSERT INTO jobs (job_id, name, payload, context, priority)
         VALUES ($1, 'NoopJob', 'null', 'migration-test', 0)",
        healthy_id,
    )
    .execute(&pool)
    .await?;

    let shutdown = CancellationToken::new();
    let state = AppState::test_from_pool(pool.clone());
    let worker = job_worker(
        state.clone(),
        Jobs,
        Duration::from_millis(10),
        DEFAULT_MAX_RETRIES,
        shutdown.clone(),
        AppConfig::test_default().job.worker_config(
            Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS),
            state.idle_poll_gate.clone(),
        ),
    );
    let observe = async {
        // Cancel even on a query failure or timeout, so the worker always exits.
        let _cancel = shutdown.drop_guard();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let remaining = sqlx::query_scalar!("SELECT COUNT(*) FROM jobs")
                    .fetch_one(&pool)
                    .await?;
                if remaining == Some(0) {
                    return Ok::<_, cja::color_eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    };
    let (worker_result, observed) = tokio::join!(worker, observe);
    worker_result?;
    observed?;

    let archived = sqlx::query!(
        "SELECT original_job_id, name, payload, context, priority, error_count,
                last_error_message, created_at, failed_at FROM dead_letter_jobs"
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(archived.len(), 1, "only the exhausted job is archived");
    let archived = &archived[0];
    assert_eq!(archived.original_job_id, failed_id);
    assert_eq!(archived.name, "LeaderboardRatingUpdateJob");
    assert_eq!(
        archived.payload,
        serde_json::json!({"leaderboard_game_id": failed_id})
    );
    assert_eq!(archived.context, "migration-test");
    assert_eq!(archived.priority, 10);
    assert_eq!(archived.error_count, DEFAULT_MAX_RETRIES + 1);
    assert!(
        archived
            .last_error_message
            .as_deref()
            .is_some_and(|message| message.contains("Failed to fetch leaderboard game")),
        "unexpected dead-letter message: {:?}",
        archived.last_error_message
    );
    assert_eq!(archived.created_at, created_at);
    assert!(archived.failed_at >= created_at);
    Ok(())
}

/// cja #87: a job whose `name` is not in this binary's registry is released
/// UNCHARGED on an age-scaled delay (30s while the row is young) instead of
/// climbing the retry ladder — so a newer binary's job type survives a
/// rolling deploy where an old replica claims it. Assert that behaviour:
/// the row stays in `jobs` with `error_count` untouched, nothing lands in
/// `dead_letter_jobs`, and a healthy job in the same queue still completes.
#[sqlx::test(migrations = "../migrations")]
async fn unknown_job_name_is_released_uncharged_and_worker_continues(
    pool: PgPool,
) -> cja::Result<()> {
    let unknown_id = uuid::Uuid::new_v4();
    let healthy_id = uuid::Uuid::new_v4();
    let created_at = sqlx::query_scalar!(
        "INSERT INTO jobs (job_id, name, payload, context, priority)
         VALUES ($1, 'JobTypeFromANewerBinary', '{}', 'unknown-name-test', 10)
         RETURNING created_at",
        unknown_id,
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query!(
        "INSERT INTO jobs (job_id, name, payload, context, priority)
         VALUES ($1, 'NoopJob', 'null', 'unknown-name-test', 0)",
        healthy_id,
    )
    .execute(&pool)
    .await?;

    let shutdown = CancellationToken::new();
    let state = AppState::test_from_pool(pool.clone());
    let worker = job_worker(
        state.clone(),
        Jobs,
        Duration::from_millis(10),
        DEFAULT_MAX_RETRIES,
        shutdown.clone(),
        AppConfig::test_default().job.worker_config(
            Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS),
            state.idle_poll_gate.clone(),
        ),
    );
    let observe = async {
        let _cancel = shutdown.drop_guard();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                // Only the unknown-name row remains once NoopJob completes.
                let remaining =
                    sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE name = 'NoopJob'")
                        .fetch_one(&pool)
                        .await?;
                if remaining == Some(0) {
                    return Ok::<_, cja::color_eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    };
    let (worker_result, observed) = tokio::join!(worker, observe);
    worker_result?;
    observed?;

    let released = sqlx::query!(
        "SELECT error_count, locked_by, locked_at, run_at FROM jobs WHERE job_id = $1",
        unknown_id,
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        released.error_count, 0,
        "unknown names are released uncharged"
    );
    assert!(released.locked_by.is_none());
    assert!(released.locked_at.is_none());
    assert!(
        released.run_at > created_at,
        "run_at is pushed into the future by the age-scaled release"
    );
    let archived = sqlx::query_scalar!(
        "SELECT COUNT(*) FROM dead_letter_jobs WHERE original_job_id = $1",
        unknown_id,
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(archived, Some(0));
    Ok(())
}

mod lease_probes {
    use super::AppState;
    use cja::jobs::Job;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    pub struct PanicProbeJob;

    #[async_trait::async_trait]
    impl Job<AppState> for PanicProbeJob {
        const NAME: &'static str = "PanicProbeJob";

        async fn run(&self, _state: AppState) -> cja::Result<()> {
            panic!("poison job");
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    pub struct HealthyProbeJob;

    #[async_trait::async_trait]
    impl Job<AppState> for HealthyProbeJob {
        const NAME: &'static str = "HealthyProbeJob";

        async fn run(&self, _state: AppState) -> cja::Result<()> {
            Ok(())
        }
    }

    cja::impl_job_registry!(AppState, PanicProbeJob, HealthyProbeJob);
}

struct ProbeWorker {
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<cja::Result<()>>,
}

impl ProbeWorker {
    fn start(pool: PgPool, max_retries: i32) -> Self {
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            AppState::test_from_pool(pool),
            lease_probes::Jobs,
            Duration::from_millis(50),
            max_retries,
            shutdown.clone(),
            AppConfig::test_default().job.worker_config(
                Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS),
                cja::jobs::worker::IdlePollGate::new(std::num::NonZeroUsize::MIN),
            ),
        ));
        Self { shutdown, handle }
    }

    async fn stop(&mut self) {
        self.shutdown.cancel();
        assert!(matches!(
            tokio::time::timeout(
                Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS + 1),
                &mut self.handle,
            )
            .await,
            Ok(Ok(Ok(())))
        ));
    }
}

impl Drop for ProbeWorker {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.handle.abort();
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn panicking_job_is_charged_and_arena_worker_continues(pool: PgPool) -> cja::Result<()> {
    let panic_id = uuid::Uuid::new_v4();
    let healthy_id = uuid::Uuid::new_v4();
    for (id, name, priority) in [
        (panic_id, "PanicProbeJob", 10),
        (healthy_id, "HealthyProbeJob", 0),
    ] {
        sqlx::query!(
            "INSERT INTO jobs (job_id, name, payload, context, priority)
             VALUES ($1, $2, 'null', 'lease-probe', $3)",
            id,
            name,
            priority,
        )
        .execute(&pool)
        .await?;
    }
    let mut worker = ProbeWorker::start(pool.clone(), DEFAULT_MAX_RETRIES);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let row = sqlx::query!(
                "SELECT error_count, locked_by, locked_at, last_error_message
                     FROM jobs WHERE job_id = $1",
                panic_id,
            )
            .fetch_one(&pool)
            .await?;
            let healthy_count =
                sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE job_id = $1", healthy_id)
                    .fetch_one(&pool)
                    .await?;
            if row.error_count >= 1
                && row.locked_by.is_none()
                && row.locked_at.is_none()
                && row
                    .last_error_message
                    .as_deref()
                    .is_some_and(|m| m.contains("poison job"))
                && healthy_count == Some(0)
            {
                break Ok::<(), cja::color_eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    assert!(!worker.handle.is_finished(), "panic ended Arena's worker");
    worker.stop().await;
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn arena_job_lease_uses_240_second_reclaim_window(pool: PgPool) -> cja::Result<()> {
    let stale_id = uuid::Uuid::new_v4();
    sqlx::query!(
        "INSERT INTO jobs (job_id, name, payload, context, priority, locked_by, locked_at)
         VALUES ($1, 'HealthyProbeJob', '{\"probe\":true}', 'lease-probe', 0,
                 'lease:dead-worker', NOW() - interval '5 minutes')",
        stale_id,
    )
    .execute(&pool)
    .await?;
    let mut worker = ProbeWorker::start(pool.clone(), 0);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let row = sqlx::query!(
                "SELECT error_count, last_error_message, payload
                 FROM dead_letter_jobs WHERE original_job_id = $1",
                stale_id,
            )
            .fetch_optional(&pool)
            .await?;
            if let Some(row) = row {
                assert_eq!(row.error_count, 1);
                assert!(
                    row.last_error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("lease:dead-worker"))
                );
                assert_eq!(row.payload, serde_json::json!({"probe": true}));
                break Ok::<(), cja::color_eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    let active_count = sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE job_id = $1", stale_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(active_count, Some(0));
    worker.stop().await;

    let live_id = uuid::Uuid::new_v4();
    let locked_at = sqlx::query_scalar!(
        "INSERT INTO jobs (job_id, name, payload, context, priority, locked_by, locked_at)
         VALUES ($1, 'HealthyProbeJob', 'null', 'lease-probe', 0,
                 'lease:live-elsewhere', NOW() - interval '180 seconds')
         RETURNING locked_at",
        live_id,
    )
    .fetch_one(&pool)
    .await?;
    let mut worker = ProbeWorker::start(pool.clone(), 0);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let row = sqlx::query!(
        "SELECT locked_by, locked_at, error_count FROM jobs WHERE job_id = $1",
        live_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(row.locked_by.as_deref(), Some("lease:live-elsewhere"));
    assert_eq!(row.locked_at, locked_at);
    assert_eq!(row.error_count, 0);
    let archived_count = sqlx::query_scalar!(
        "SELECT COUNT(*) FROM dead_letter_jobs WHERE original_job_id = $1",
        live_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(archived_count, Some(0));
    worker.stop().await;
    Ok(())
}

#[test]
fn cja_migrations_are_present_and_unchanged() {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version=1", "--locked"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo metadata to locate the pinned cja dependency");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let manifests: Vec<_> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|package| package["name"] == "cja")
        .map(|package| package["manifest_path"].as_str().unwrap())
        .collect();
    assert_eq!(manifests.len(), 1, "expected exactly one cja dependency");
    let upstream = Path::new(manifests[0]).parent().unwrap().join("migrations");
    let local = Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations");
    let mut checked = 0;
    let mut problems = Vec::new();
    for entry in std::fs::read_dir(upstream).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if path.extension().is_none_or(|extension| extension != "sql") {
            continue;
        }
        // Arena owns its session schema and does not use cja's AppSession.
        if matches!(
            name,
            "20250413182934_AddSessions.up.sql" | "20250413182934_AddSessions.down.sql"
        ) {
            continue;
        }
        checked += 1;
        let mut copy = local.join(name);
        if !copy.exists() && !name.ends_with(".up.sql") && !name.ends_with(".down.sql") {
            copy = local.join(format!("{}.up.sql", name.strip_suffix(".sql").unwrap()));
        }
        match std::fs::read(&copy) {
            Ok(bytes) if bytes == std::fs::read(&path).unwrap() => {}
            Ok(_) => problems.push(format!("differs from cja: {name}")),
            Err(error) => problems.push(format!("missing/unreadable {name}: {error}")),
        }
    }
    assert!(
        checked > 0,
        "no cja migrations found; check dependency layout"
    );
    assert!(
        problems.is_empty(),
        "Copy cja migrations unmodified into migrations/ (a .up.sql suffix is supported). \
         Never edit an applied migration.\n{}",
        problems.join("\n")
    );
}
async fn wait_for_notification_row_waiters(pool: &PgPool, expected: i64) -> cja::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%notification_emails%'",
            )
            .fetch_one(pool)
            .await?;
            if blocked >= expected {
                break Ok::<_, color_eyre::Report>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn notification_email_is_sent_once_even_for_concurrent_runs(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('notification-job-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, user_id, Some("owner@example.com")).await;
    let receipt = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::SnakeMatchmakingPaused,
            title: "Paused".into(),
            body: "Health checks failed".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Paused".into()),
                text: Some("Message".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let job = SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    };
    // Separate Mailers model separate server processes: their semaphores do
    // not coordinate, so the outbox row lock must serialize delivery.
    let mut other_state = AppState::test_from_pool(pool.clone());
    other_state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let mut holder = pool.begin().await?;
    sqlx::query(
        "SELECT notification_id FROM notification_emails WHERE notification_id = $1 FOR UPDATE",
    )
    .bind(receipt.notification_id)
    .fetch_one(&mut *holder)
    .await?;
    let first_job = job.clone();
    let first_state = state.clone();
    let first = tokio::spawn(async move { first_job.run(first_state).await });
    wait_for_notification_row_waiters(&pool, 1).await?;
    let second_job = job.clone();
    let second = tokio::spawn(async move { second_job.run(other_state).await });
    wait_for_notification_row_waiters(&pool, 2).await?;
    holder.commit().await?;
    first.await??;
    second.await??;
    job.run(state).await?;
    let outcome = sqlx::query_scalar!(
        "SELECT outcome FROM notification_emails WHERE notification_id = $1",
        receipt.notification_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(outcome.as_deref(), Some("sent"));
    let purpose = sqlx::query_scalar!("SELECT purpose FROM email_log LIMIT 1")
        .fetch_one(&pool)
        .await?;
    assert_eq!(purpose, NotificationKind::SnakeMatchmakingPaused.key());
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| color_eyre::eyre::eyre!("wiremock did not record requests"))?;
    assert_eq!(requests.len(), 1);
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect();
    assert_html_links_in_text(&form);
    let delivered_html = form.get("html").expect("HTML part");
    let delivered_text = form.get("text").expect("text part");
    assert!(delivered_html.contains("Why you got this email"));
    assert!(delivered_text.contains("Why you got this email"));
    assert!(delivered_html.contains("/me"));
    assert!(delivered_text.contains("/me"));
    assert!(delivered_html.contains("/notifications/unsubscribe/"));
    assert!(delivered_text.contains("/notifications/unsubscribe/"));
    assert_eq!(
        form.get("h:List-Unsubscribe-Post").map(String::as_str),
        Some("List-Unsubscribe=One-Click")
    );
    assert!(
        form.get("h:List-Unsubscribe")
            .is_some_and(|value| value.starts_with('<') && value.ends_with('>'))
    );
    assert!(
        form.get("text").is_some_and(
            |value| value.contains("Unsubscribe from Snake matchmaking paused emails:")
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn achievement_email_uses_confirmed_player_address_and_one_layout(
    pool: PgPool,
) -> cja::Result<()> {
    use crate::customizations::achievements::{Achievement, achievement_unlock};
    use crate::email::{Mailer, MailgunConfig, messages};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('achievement-mail-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, user_id, Some("github@example.com")).await;
    sqlx::query!(
        "UPDATE users SET notification_email = 'confirmed@example.com' WHERE user_id = $1",
        user_id
    )
    .execute(&pool)
    .await?;
    let pending_id = sqlx::query_scalar::<_, uuid::Uuid>(
        "INSERT INTO notification_email_requests (user_id, email) VALUES ($1, 'pending@example.com') RETURNING request_id",
    )
    .bind(user_id)
    .fetch_one(&pool)
    .await?;
    sqlx::query("UPDATE users SET pending_notification_email_request_id = $2 WHERE user_id = $1")
        .bind(user_id)
        .bind(pending_id)
        .execute(&pool)
        .await?;
    let url = "https://arena.example/customizations/achievements";
    let content = messages::achievement_earned(
        &[
            achievement_unlock(Achievement::FirstWin, true, false)?,
            achievement_unlock(Achievement::CrowdPleaser, true, true)?,
        ],
        url,
        None,
    );
    let receipt = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::AchievementEarned,
            title: content.subject.clone(),
            body: "First Win: head frog\nCrowd Pleaser: head monkey, tail monkey".into(),
            link: Some("/customizations/achievements".into()),
            email: Some(NewEmail {
                subject: Some(content.subject),
                text: Some(content.text),
                html_body: Some(content.html_body),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let job = SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    };
    job.run(state.clone()).await?;
    job.run(state).await?;
    let outcome = sqlx::query_scalar!(
        "SELECT outcome FROM notification_emails WHERE notification_id = $1",
        receipt.notification_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(outcome.as_deref(), Some("sent"));
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 1);
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect();
    assert_eq!(form["to"], "confirmed@example.com");
    assert_eq!(form["html"].matches("<html ").count(), 1);
    // 3 customization images + the 2 wordmark header images.
    assert_eq!(form["html"].matches("<img ").count(), 5);
    assert_eq!(
        form["html"]
            .matches("Unsubscribe from Achievement earned emails")
            .count(),
        1
    );
    assert!(form["text"].contains("set head to \"frog\""));
    assert!(form["text"].contains("set tail to \"monkey\""));
    assert!(form["text"].contains(url));
    assert_html_links_in_text(&form);
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn legacy_text_row_gets_escaped_html(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('legacy-html-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, user_id, Some("owner@example.com")).await;
    let notification_id = sqlx::query_scalar!("INSERT INTO notifications (user_id, kind, title, body, in_app_visible) VALUES ($1, 'snake_matchmaking_paused', 'Legacy', 'Legacy', true) RETURNING notification_id", user_id).fetch_one(&pool).await?;
    sqlx::query!("INSERT INTO notification_emails (notification_id, subject, text, recipient_user) VALUES ($1, 'Legacy', $2, true)", notification_id, "First line\n<script>alert(1)</script>\nLast line").execute(&pool).await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    SendNotificationEmailJob { notification_id }
        .run(state)
        .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect();
    assert!(form["html"].contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!form["html"].contains("<script>"));
    assert!(form["html"].find("First line").unwrap() < form["html"].find("Last line").unwrap());
    assert!(form["text"].contains("First line\n<script>alert(1)</script>\nLast line"));
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn send_time_opt_out_keeps_in_app_event(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{
        EmailRecipient, NewEmail, NewNotification, NotificationChannel, NotificationKind,
    };
    use wiremock::MockServer;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('notification-optout-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    let receipt = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::AchievementEarned,
            title: "Achievement unlocked: First Win".into(),
            body: "First Win: head frog".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Achievement unlocked: First Win".into()),
                text: Some("First Win: head frog".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    let mut connection = pool.acquire().await?;
    crate::models::notification::set_preference(
        &mut connection,
        user_id,
        NotificationKind::AchievementEarned,
        NotificationChannel::Email,
        false,
    )
    .await?;
    drop(connection);
    SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    }
    .run(AppState::test_from_pool(pool.clone()))
    .await?;
    let row = sqlx::query!("SELECT n.in_app_visible, e.outcome FROM notifications n JOIN notification_emails e USING (notification_id) WHERE n.notification_id = $1", receipt.notification_id).fetch_one(&pool).await?;
    assert!(row.in_app_visible);
    assert_eq!(row.outcome.as_deref(), Some("opted_out"));
    let mut connection = pool.acquire().await?;
    crate::models::notification::set_preference(
        &mut connection,
        user_id,
        NotificationKind::AchievementEarned,
        NotificationChannel::Email,
        true,
    )
    .await?;
    drop(connection);
    let no_address = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::AchievementEarned,
            title: "Achievement unlocked: First Win".into(),
            body: "First Win: head frog".into(),
            link: Some("/customizations/achievements".into()),
            email: Some(NewEmail {
                subject: Some("Achievement unlocked: First Win".into()),
                text: Some("First Win: head frog".into()),
                html_body: Some("<p>Unlocked: Head Frog</p>".into()),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    let server = MockServer::start().await;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    SendNotificationEmailJob {
        notification_id: no_address.notification_id,
    }
    .run(state)
    .await?;
    let row = sqlx::query!("SELECT n.in_app_visible, e.outcome FROM notifications n JOIN notification_emails e USING (notification_id) WHERE n.notification_id = $1", no_address.notification_id).fetch_one(&pool).await?;
    assert!(row.in_app_visible);
    assert_eq!(row.outcome.as_deref(), Some("no_recipient"));
    assert!(
        server
            .received_requests()
            .await
            .expect("wiremock requests")
            .is_empty()
    );
    let matchmaking = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::SnakeMatchmakingResumed,
            title: "Matchmaking resumed".into(),
            body: "Your snake is back on the ladder.".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Matchmaking resumed".into()),
                text: Some("Your snake is back on the ladder.".into()),
                html_body: Some("<p>Matchmaking resumed</p>".into()),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    let mut connection = pool.acquire().await?;
    crate::models::notification::set_preference(
        &mut connection,
        user_id,
        NotificationKind::SnakeMatchmakingResumed,
        NotificationChannel::Email,
        false,
    )
    .await?;
    drop(connection);
    SendNotificationEmailJob {
        notification_id: matchmaking.notification_id,
    }
    .run(AppState::test_from_pool(pool.clone()))
    .await?;
    let row = sqlx::query!("SELECT n.in_app_visible, e.outcome FROM notifications n JOIN notification_emails e USING (notification_id) WHERE n.notification_id = $1", matchmaking.notification_id).fetch_one(&pool).await?;
    assert!(row.in_app_visible);
    assert_eq!(row.outcome.as_deref(), Some("opted_out"));
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn in_app_opt_out_at_raise_does_not_suppress_email(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{
        EmailRecipient, NewEmail, NewNotification, NotificationChannel, NotificationKind,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('in-app-off-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, user_id, Some("owner@example.com")).await;
    let mut connection = pool.acquire().await?;
    crate::models::notification::set_preference(
        &mut connection,
        user_id,
        NotificationKind::SnakeMatchmakingPaused,
        NotificationChannel::InApp,
        false,
    )
    .await?;
    drop(connection);
    let receipt = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::SnakeMatchmakingPaused,
            title: "Paused".into(),
            body: "Unhealthy".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Paused".into()),
                text: Some("body".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    }
    .run(state)
    .await?;
    let row = sqlx::query!("SELECT n.in_app_visible, e.outcome FROM notifications n JOIN notification_emails e USING (notification_id) WHERE n.notification_id = $1", receipt.notification_id).fetch_one(&pool).await?;
    assert!(!row.in_app_visible);
    assert_eq!(row.outcome.as_deref(), Some("sent"));
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn verification_ignores_preferences_and_retries_transport_failure(
    pool: PgPool,
) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    Mock::given(method("POST"))
        .respond_with(
            move |_: &wiremock::Request| match counter.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(500),
                1 => ResponseTemplate::new(200).set_delay(Duration::from_secs(11)),
                _ => ResponseTemplate::new(200),
            },
        )
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('verification-job-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query!(
        "UPDATE users SET notification_email = 'confirmed@example.com' WHERE user_id = $1",
        user_id
    )
    .execute(&pool)
    .await?;
    let account_id = sqlx::query_scalar!("INSERT INTO imported_accounts (play_user_id, play_account_id, email, username) VALUES ('1673play', '1673account', 'play@example.com', 'player') RETURNING imported_account_id").fetch_one(&pool).await?;
    sqlx::query!("INSERT INTO notification_preferences (user_id, kind, channel, enabled) VALUES ($1, 'claim_verification', 'email', false)", user_id).execute(&pool).await?;
    let receipt = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::ClaimVerification,
            title: "Finish claiming your Battlesnake account".into(),
            body: "Verification requested".into(),
            link: None,
            email: Some(NewEmail {
                subject: None,
                text: None,
                html_body: None,
                recipient: EmailRecipient::Override("play@example.com".into()),
                claim_imported_account_id: Some(account_id),
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        // The per-request timeout no longer exists in `Mailer::send`; the
        // client-level timeout governs (mirrors `state.rs`), keeping the
        // elapsed-time assertion below meaningful.
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?,
    );
    let job = SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    };
    assert!(job.run(state.clone()).await.is_err());
    let outcome = sqlx::query_scalar!(
        "SELECT outcome FROM notification_emails WHERE notification_id = $1",
        receipt.notification_id
    )
    .fetch_one(&pool)
    .await?;
    assert!(outcome.is_none());
    let tokens = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM claim_email_tokens")
        .fetch_one(&pool)
        .await?;
    let logs = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM email_log")
        .fetch_one(&pool)
        .await?;
    // The 500 failed the send, but the attempt still logged (and spent
    // budget) — the log row commits before the HTTP call.
    assert_eq!((tokens, logs), (0, 1));
    let started = std::time::Instant::now();
    assert!(job.run(state.clone()).await.is_err());
    assert!(
        started.elapsed() < Duration::from_secs(11),
        "request timeout was not enforced"
    );
    let tokens = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM claim_email_tokens")
        .fetch_one(&pool)
        .await?;
    let logs = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM email_log")
        .fetch_one(&pool)
        .await?;
    // The timed-out attempt logged too; the job tx rolled back, so the
    // minted token was never persisted in the clear.
    assert_eq!((tokens, logs), (0, 2));
    job.run(state.clone()).await?;
    let outcome = sqlx::query_scalar!(
        "SELECT outcome FROM notification_emails WHERE notification_id = $1",
        receipt.notification_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(outcome.as_deref(), Some("sent"));
    let tokens = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM claim_email_tokens")
        .fetch_one(&pool)
        .await?;
    assert_eq!(tokens, 1);
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| color_eyre::eyre::eyre!("wiremock did not record requests"))?;
    assert_eq!(requests.len(), 3);
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[2].body)
        .into_owned()
        .collect();
    assert_html_links_in_text(&form);
    assert_eq!(form.get("to").map(String::as_str), Some("play@example.com"));
    let delivered_text = form.get("text").expect("verification text");
    let delivered_html = form.get("html").expect("verification HTML");
    let token = delivered_text
        .split("/claim/email/verify?token=")
        .nth(1)
        .and_then(|tail| tail.split_whitespace().next())
        .expect("delivered bearer token");
    assert_eq!(token.len(), 64);
    assert!(delivered_html.contains(token));
    assert!(delivered_html.contains("/me"));
    let persisted: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(n)::text FROM notifications n
         UNION ALL SELECT row_to_json(e)::text FROM notification_emails e
         UNION ALL SELECT payload::text FROM jobs",
    )
    .fetch_all(&pool)
    .await?;
    assert!(
        persisted.iter().all(|row| !row.contains(token)),
        "raw claim token leaked into notification or job storage"
    );
    assert!(!form.contains_key("h:List-Unsubscribe"));
    assert!(!form.contains_key("h:List-Unsubscribe-Post"));
    assert!(
        !form
            .get("text")
            .is_some_and(|value| value.contains("Unsubscribe"))
    );
    let claimed = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::PlayAccountClaimed,
            title: "Claimed".into(),
            body: "Body".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Claimed".into()),
                text: Some("Body".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::Override("play@example.com".into()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    SendNotificationEmailJob {
        notification_id: claimed.notification_id,
    }
    .run(state)
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[3].body)
        .into_owned()
        .collect();
    assert_eq!(form.get("to").map(String::as_str), Some("play@example.com"));
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn terminal_delivery_conditions_do_not_retry(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('terminal-job-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, user_id, Some("owner@example.com")).await;
    let make = |recipient| NewNotification {
        user_id,
        kind: NotificationKind::SnakeMatchmakingPaused,
        title: "Paused".into(),
        body: "Unhealthy".into(),
        link: None,
        email: Some(NewEmail {
            subject: Some("Paused".into()),
            text: Some("body".into()),
            html_body: Some("<p>body</p>".into()),
            recipient,
            claim_imported_account_id: None,
            notification_email_request_id: None,
            recovery_user_id: None,
        }),
    };
    let disabled = crate::notifications::record(&pool, make(EmailRecipient::User)).await?;
    let missing =
        crate::notifications::record(&pool, make(EmailRecipient::Snake(uuid::Uuid::new_v4())))
            .await?;
    let limited = crate::notifications::record(&pool, make(EmailRecipient::User)).await?;
    SendNotificationEmailJob {
        notification_id: disabled.notification_id,
    }
    .run(AppState::test_from_pool(pool.clone()))
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    SendNotificationEmailJob {
        notification_id: missing.notification_id,
    }
    .run(state.clone())
    .await?;
    let mut config = (*state.config).clone();
    config.email_per_recipient_hourly_limit = 0;
    state.config = std::sync::Arc::new(config);
    SendNotificationEmailJob {
        notification_id: limited.notification_id,
    }
    .run(state.clone())
    .await?;
    let legacy_id = sqlx::query_scalar!("INSERT INTO notifications (user_id, kind, title, body, in_app_visible) VALUES ($1, 'snake_matchmaking_paused', 'Legacy', 'Body', true) RETURNING notification_id", user_id).fetch_one(&pool).await?;
    sqlx::query!("INSERT INTO notification_emails (notification_id, subject, text, recipient_override) VALUES ($1, 'Legacy', 'Body', 'legacy@example.com')", legacy_id).execute(&pool).await?;
    SendNotificationEmailJob {
        notification_id: legacy_id,
    }
    .run(state.clone())
    .await?;
    let snake_id = sqlx::query_scalar!("INSERT INTO battlesnakes (user_id, name, url, deleted_at) VALUES ($1, 'deleted-snake', 'https://example.com', NOW()) RETURNING battlesnake_id", user_id).fetch_one(&pool).await?;
    let deleted =
        crate::notifications::record(&pool, make(EmailRecipient::Snake(snake_id))).await?;
    SendNotificationEmailJob {
        notification_id: deleted.notification_id,
    }
    .run(state)
    .await?;
    for (id, expected) in [
        (disabled.notification_id, "transport_disabled"),
        (missing.notification_id, "no_recipient"),
        (limited.notification_id, "rate_limited"),
        (legacy_id, "no_recipient"),
        (deleted.notification_id, "no_recipient"),
    ] {
        let outcome = sqlx::query_scalar!(
            "SELECT outcome FROM notification_emails WHERE notification_id = $1",
            id
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(outcome.as_deref(), Some(expected));
    }
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn waiting_email_jobs_do_not_hold_pool_connections(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use sqlx::postgres::PgPoolOptions;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
        .expect(2)
        .mount(&server)
        .await;
    let options = pool
        .connect_options()
        .as_ref()
        .clone()
        .application_name("notification-delivery-test");
    let delivery_pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('semaphore-job-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, user_id, Some("owner@example.com")).await;
    let mut ids = Vec::new();
    for _address in ["first@example.com", "second@example.com"] {
        let receipt = crate::notifications::record(
            &pool,
            NewNotification {
                user_id,
                kind: NotificationKind::SnakeMatchmakingPaused,
                title: "Paused".into(),
                body: "Unhealthy".into(),
                link: None,
                email: Some(NewEmail {
                    subject: Some("Paused".into()),
                    text: Some("body".into()),
                    html_body: Some("<p>body</p>".into()),
                    recipient: EmailRecipient::User,
                    claim_imported_account_id: None,
                    notification_email_request_id: None,
                    recovery_user_id: None,
                }),
            },
        )
        .await?;
        ids.push(receipt.notification_id);
    }
    let mut state = AppState::test_from_pool(delivery_pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let first_id = ids[0];
    let first_state = state.clone();
    let first = tokio::spawn(async move {
        SendNotificationEmailJob {
            notification_id: first_id,
        }
        .run(first_state)
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            // Runtime-checked form; the age filter excludes the
            // milliseconds-old email-log transaction that `send_limited`
            // opens alongside the job transaction.
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity 
                 WHERE datname = current_database() 
                   AND application_name = 'notification-delivery-test' 
                   AND state = 'idle in transaction' 
                   AND xact_start < NOW() - INTERVAL '500 milliseconds'",
            )
            .fetch_one(&pool)
            .await?;
            if count == 1 {
                break Ok::<_, color_eyre::Report>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let second_id = ids[1];
    let second = tokio::spawn(async move {
        SendNotificationEmailJob {
            notification_id: second_id,
        }
        .run(state)
        .await
    });
    let unrelated = tokio::time::timeout(
        Duration::from_secs(1),
        sqlx::query_scalar!("SELECT 1 AS \"one!\"").fetch_one(&delivery_pool),
    )
    .await??;
    assert_eq!(unrelated, 1);
    while !first.is_finished() {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity 
             WHERE datname = current_database() 
               AND application_name = 'notification-delivery-test' 
               AND state = 'idle in transaction' 
               AND xact_start < NOW() - INTERVAL '500 milliseconds'",
        )
        .fetch_one(&pool)
        .await?;
        assert!(
            count <= 1,
            "only the active delivery may hold a transaction"
        );
        tokio::task::yield_now().await;
    }
    first.await??;
    second.await??;
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn permanent_mailgun_failure_writes_failed_outcome(pool: PgPool) -> cja::Result<()> {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_string("Bad Request"))
        .expect(1)
        .mount(&server)
        .await;
    let receipt = paused_notification(&pool, "failed-outcome").await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = mailer_pointing_at(&server);

    let job = SendNotificationEmailJob {
        notification_id: receipt,
    };
    job.run(state.clone()).await?;

    let row = sqlx::query_as::<_, (Option<String>, bool)>(
        "SELECT outcome, finished_at IS NOT NULL FROM notification_emails WHERE notification_id = $1",
    )
    .bind(receipt)
    .fetch_one(&pool)
    .await?;
    assert_eq!(row.0.as_deref(), Some("failed"));
    assert!(row.1, "failed outcome must be terminal (finished_at set)");
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 1);

    // Terminal outcome short-circuits inside the row lock: a second run
    // must not spend another HTTP attempt.
    job.run(state).await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn transient_mailgun_failure_leaves_null_outcome_and_logs(pool: PgPool) -> cja::Result<()> {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let receipt = paused_notification(&pool, "transient-outcome").await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = mailer_pointing_at(&server);

    let job = SendNotificationEmailJob {
        notification_id: receipt,
    };
    assert!(job.run(state.clone()).await.is_err());

    let outcome: Option<String> =
        sqlx::query_scalar("SELECT outcome FROM notification_emails WHERE notification_id = $1")
            .bind(receipt)
            .fetch_one(&pool)
            .await?;
    assert!(
        outcome.is_none(),
        "transient failure keeps outcome NULL for retry"
    );
    let logs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM email_log")
        .fetch_one(&pool)
        .await?;
    assert_eq!(logs, 1, "the failed attempt still logged and spent budget");

    // Recovery: wiremock matches the lowest priority number first (ties by
    // insertion order), so the 200 mock needs `.with_priority(1)` to beat
    // the already-mounted 503; the retry then sends successfully.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .with_priority(1)
        .mount(&server)
        .await;
    job.run(state).await?;
    let outcome: Option<String> =
        sqlx::query_scalar("SELECT outcome FROM notification_emails WHERE notification_id = $1")
            .bind(receipt)
            .fetch_one(&pool)
            .await?;
    assert_eq!(outcome.as_deref(), Some("sent"));
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn sustained_transient_failure_ends_rate_limited_after_the_cap(
    pool: PgPool,
) -> cja::Result<()> {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    // Exactly five requests may reach the mock: the hourly cap (default 5
    // in the test config) bounds the retries.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(5)
        .mount(&server)
        .await;
    let receipt = paused_notification(&pool, "rate-limited-terminal").await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = mailer_pointing_at(&server);

    let job = SendNotificationEmailJob {
        notification_id: receipt,
    };
    // Five attempts, each a transient 503 that leaves outcome NULL.
    for _ in 0..5 {
        assert!(job.run(state.clone()).await.is_err());
    }
    let outcome: Option<String> =
        sqlx::query_scalar("SELECT outcome FROM notification_emails WHERE notification_id = $1")
            .bind(receipt)
            .fetch_one(&pool)
            .await?;
    assert!(outcome.is_none());

    // The sixth attempt is suppressed by the cap before any HTTP call and
    // terminally resolves as rate_limited.
    job.run(state.clone()).await?;
    let row = sqlx::query_as::<_, (Option<String>, bool)>(
        "SELECT outcome, finished_at IS NOT NULL FROM notification_emails WHERE notification_id = $1",
    )
    .bind(receipt)
    .fetch_one(&pool)
    .await?;
    assert_eq!(row.0.as_deref(), Some("rate_limited"));
    assert!(row.1);

    // Terminal: further runs spend nothing.
    job.run(state).await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 5);
    Ok(())
}

/// A matchmaking-paused notification addressed to the owner's confirmed
/// email — the simplest shape that reaches `send_limited`.
async fn paused_notification(pool: &sqlx::PgPool, login: &str) -> cja::Result<Uuid> {
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};

    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, notification_email) VALUES ($1, $2) RETURNING user_id",
    )
    .bind(login)
    .bind(format!("{login}@example.com"))
    .fetch_one(pool)
    .await?;
    let receipt = crate::notifications::record(
        pool,
        NewNotification {
            user_id,
            kind: NotificationKind::SnakeMatchmakingPaused,
            title: "Paused".into(),
            body: "Unhealthy".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Paused".into()),
                text: Some("body".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    Ok(receipt.notification_id)
}

fn mailer_pointing_at(server: &wiremock::MockServer) -> crate::email::Mailer {
    crate::email::Mailer::new(
        Some(crate::email::MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    )
}

#[sqlx::test(migrations = "../migrations")]
async fn confirmation_uses_hashed_single_use_link_and_user_mail_uses_confirmed_address(
    pool: PgPool,
) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::models::notification_email::{self, ConfirmationRequestResult};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(6)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('confirmation-job-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, user_id, Some("public@example.com")).await;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let mut tx = pool.begin().await?;
    let (request_id, confirmation_id) =
        match notification_email::request_confirmation(&mut tx, user_id, "confirmed@example.com")
            .await?
        {
            ConfirmationRequestResult::Requested {
                request_id,
                receipt,
            } => (request_id, receipt.notification_id),
            _ => panic!("first request must enqueue"),
        };
    tx.commit().await?;
    SendNotificationEmailJob {
        notification_id: confirmation_id,
    }
    .run(state.clone())
    .await?;
    SendNotificationEmailJob {
        notification_id: confirmation_id,
    }
    .run(state.clone())
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 1);
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect();
    assert_html_links_in_text(&form);
    assert_eq!(
        form.get("to").map(String::as_str),
        Some("confirmed@example.com")
    );
    assert!(!form.contains_key("h:List-Unsubscribe"));
    let text = form.get("text").expect("confirmation body");
    let html = form.get("html").expect("confirmation HTML");
    assert!(html.contains("/me"));
    assert!(html.contains("24 hours"));
    assert!(html.contains("signed-out browser"));
    assert!(html.contains("you can ignore this email"));
    let secret = text
        .split("token=")
        .nth(1)
        .expect("confirmation token")
        .split_whitespace()
        .next()
        .expect("token end");
    let row = sqlx::query!("SELECT token_hash, expires_at, sent_at FROM notification_email_requests WHERE request_id = $1", request_id).fetch_one(&pool).await?;
    assert_eq!(
        row.token_hash.as_deref(),
        Some(notification_email::hash_secret(secret).as_str())
    );
    assert!(!format!("{row:?}").contains(secret));
    assert!(row.sent_at.is_some());
    let ttl = row.expires_at.expect("expiry") - chrono::Utc::now();
    assert!(ttl.num_hours() >= 23 && ttl.num_hours() <= 24);
    let send_user = |user_id| NewNotification {
        user_id,
        kind: NotificationKind::SnakeMatchmakingPaused,
        title: "Paused".into(),
        body: "Body".into(),
        link: None,
        email: Some(NewEmail {
            subject: Some("Paused".into()),
            text: Some("Body".into()),
            html_body: Some("<p>body</p>".into()),
            recipient: EmailRecipient::User,
            claim_imported_account_id: None,
            notification_email_request_id: None,
            recovery_user_id: None,
        }),
    };
    let pending = crate::notifications::record(&pool, send_user(user_id)).await?;
    SendNotificationEmailJob {
        notification_id: pending.notification_id,
    }
    .run(state.clone())
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[1].body)
        .into_owned()
        .collect();
    assert_eq!(
        form.get("to").map(String::as_str),
        Some("public@example.com")
    );
    assert!(notification_email::consume(&pool, user_id, secret).await?);
    assert!(!notification_email::consume(&pool, user_id, secret).await?);

    let receipt = crate::notifications::record(&pool, send_user(user_id)).await?;
    SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    }
    .run(state.clone())
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[2].body)
        .into_owned()
        .collect();
    assert_eq!(
        form.get("to").map(String::as_str),
        Some("confirmed@example.com")
    );

    let mut tx = pool.begin().await?;
    let replacement_id =
        match notification_email::request_confirmation(&mut tx, user_id, "replacement@example.com")
            .await?
        {
            ConfirmationRequestResult::Requested { receipt, .. } => receipt.notification_id,
            _ => panic!("replacement must enqueue"),
        };
    tx.commit().await?;
    let receipt = crate::notifications::record(&pool, send_user(user_id)).await?;
    SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    }
    .run(state.clone())
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[3].body)
        .into_owned()
        .collect();
    assert_eq!(
        form.get("to").map(String::as_str),
        Some("confirmed@example.com")
    );
    let mut tx = pool.begin().await?;
    assert!(matches!(
        notification_email::clear_unless_sole_verified_email(&mut tx, user_id).await?,
        notification_email::ClearOutcome::Cleared
            | notification_email::ClearOutcome::ClearedNotified { .. }
    ));
    tx.commit().await?;
    SendNotificationEmailJob {
        notification_id: replacement_id,
    }
    .run(state.clone())
    .await?;
    assert_eq!(
        sqlx::query_scalar!(
            "SELECT outcome FROM notification_emails WHERE notification_id = $1",
            replacement_id
        )
        .fetch_one(&pool)
        .await?
        .as_deref(),
        Some("no_recipient")
    );
    let public = crate::notifications::record(&pool, send_user(user_id)).await?;
    SendNotificationEmailJob {
        notification_id: public.notification_id,
    }
    .run(state.clone())
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[4].body)
        .into_owned()
        .collect();
    assert_eq!(
        form.get("to").map(String::as_str),
        Some("public@example.com")
    );
    crate::routes::test_support::set_github_email(&pool, user_id, None).await;
    sqlx::query!("INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, claimed_by_user_id) VALUES ('job-play', 'job-account', 'play@example.com', 'player', $1)", user_id).execute(&pool).await?;
    let play = crate::notifications::record(&pool, send_user(user_id)).await?;
    SendNotificationEmailJob {
        notification_id: play.notification_id,
    }
    .run(state)
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[5].body)
        .into_owned()
        .collect();
    assert_eq!(form.get("to").map(String::as_str), Some("play@example.com"));
    Ok(())
}

/// DEV-2852: a NATIVE signup's verification email (no GitHub identity, no
/// confirmed email) uses the activation copy — the address gates snake
/// creation and ladders — while the same request flow for a GitHub-linked
/// user keeps the old "optional emails" copy.
#[sqlx::test(migrations = "../migrations")]
async fn signup_verification_email_uses_activation_copy(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::models::notification_email::{self, ConfirmationRequestResult};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('signup-copy-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );

    let mut tx = pool.begin().await?;
    let confirmation_id =
        match notification_email::request_confirmation(&mut tx, user_id, "signup@example.com")
            .await?
        {
            ConfirmationRequestResult::Requested { receipt, .. } => receipt.notification_id,
            _ => panic!("native signup request must enqueue"),
        };
    tx.commit().await?;
    SendNotificationEmailJob {
        notification_id: confirmation_id,
    }
    .run(state.clone())
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect();
    assert_eq!(
        form.get("subject").map(String::as_str),
        Some("Verify your email to finish setting up Battlesnake")
    );
    assert_eq!(
        form.get("to").map(String::as_str),
        Some("signup@example.com")
    );
    let text = form.get("text").expect("signup text");
    let html = form.get("html").expect("signup html");
    for body in [text.as_str(), html.as_str()] {
        assert!(body.contains("Verify this address"), "{body}");
        assert!(body.contains("create snakes"), "{body}");
        assert!(body.contains("join ladders"), "{body}");
        assert!(
            body.contains("/settings/notification-email/confirm?token="),
            "{body}"
        );
        assert!(!body.contains("optional Battlesnake emails"), "{body}");
    }
    let outcome = sqlx::query_scalar!(
        "SELECT outcome FROM notification_emails WHERE notification_id = $1",
        confirmation_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(outcome.as_deref(), Some("sent"));

    // The in-app notification row carries the signup-verification copy
    // too (same predicate as the email body, chosen inside the request
    // tx): "optional email updates" would mislead a gated native user.
    let in_app = sqlx::query!(
        "SELECT title, body FROM notifications WHERE notification_id = $1",
        confirmation_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(in_app.title, "Verify your email");
    assert_eq!(
        in_app.body,
        "Verify your email address to create snakes, start games, and join ladders and tournaments."
    );

    // Control: a GitHub-linked user's notification-email request keeps the
    // old "optional" copy.
    let github_user = crate::routes::test_support::create_user(&pool, 2_852_201, false).await;
    let mut tx = pool.begin().await?;
    let control_id =
        match notification_email::request_confirmation(&mut tx, github_user, "github@example.com")
            .await?
        {
            ConfirmationRequestResult::Requested { receipt, .. } => receipt.notification_id,
            _ => panic!("control request must enqueue"),
        };
    tx.commit().await?;
    SendNotificationEmailJob {
        notification_id: control_id,
    }
    .run(state)
    .await?;
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 2);
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[1].body)
        .into_owned()
        .collect();
    let text = form.get("text").expect("control text");
    let html = form.get("html").expect("control html");
    for body in [text.as_str(), html.as_str()] {
        assert!(body.contains("optional Battlesnake emails"), "{body}");
        assert!(!body.contains("create snakes"), "{body}");
    }
    // Control: the in-app notification keeps the old optional-updates copy.
    let control_in_app = sqlx::query!(
        "SELECT title, body FROM notifications WHERE notification_id = $1",
        control_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(control_in_app.title, "Confirm notification email");
    assert_eq!(
        control_in_app.body,
        "Confirm your notification email address to receive optional email updates."
    );
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn confirmation_actual_send_budget_blocks_sixth_delayed_request(
    pool: PgPool,
) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::models::notification_email::{self, ConfirmationRequestResult};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(5)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('confirmation-cap-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let mut config = (*state.config).clone();
    config.email_per_recipient_hourly_limit = 100;
    state.config = std::sync::Arc::new(config);
    for n in 0..6 {
        if n == 5 {
            sqlx::query!("UPDATE notification_email_requests SET created_at = NOW() - INTERVAL '25 hours' WHERE user_id = $1", user_id).execute(&pool).await?;
        }
        let mut tx = pool.begin().await?;
        let result = if n == 0 {
            notification_email::request_confirmation(&mut tx, user_id, "target@example.com").await?
        } else {
            notification_email::resend(&mut tx, user_id).await?
        };
        let notification_id = match result {
            ConfirmationRequestResult::Requested { receipt, .. } => receipt.notification_id,
            _ => panic!("request {n} should enqueue"),
        };
        tx.commit().await?;
        SendNotificationEmailJob { notification_id }
            .run(state.clone())
            .await?;
        let outcome = sqlx::query_scalar!(
            "SELECT outcome FROM notification_emails WHERE notification_id = $1",
            notification_id
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            outcome.as_deref(),
            Some(if n == 5 { "rate_limited" } else { "sent" })
        );
    }
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("wiremock requests")
            .len(),
        5
    );
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn confirmation_transport_error_rolls_back_secret_and_retry_mints_another(
    pool: PgPool,
) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::models::notification_email::{self, ConfirmationRequestResult};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(500)
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('confirmation-retry-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let (request_id, notification_id) =
        match notification_email::request_confirmation(&mut tx, user_id, "retry@example.com")
            .await?
        {
            ConfirmationRequestResult::Requested {
                request_id,
                receipt,
            } => (request_id, receipt.notification_id),
            _ => panic!("request must enqueue"),
        };
    tx.commit().await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let job = SendNotificationEmailJob { notification_id };
    assert!(job.run(state.clone()).await.is_err());
    let row = sqlx::query!("SELECT token_hash, expires_at, sent_at FROM notification_email_requests WHERE request_id = $1", request_id).fetch_one(&pool).await?;
    assert!(row.token_hash.is_none() && row.expires_at.is_none() && row.sent_at.is_none());
    assert!(
        sqlx::query_scalar!(
            "SELECT outcome FROM notification_emails WHERE notification_id = $1",
            notification_id
        )
        .fetch_one(&pool)
        .await?
        .is_none()
    );
    job.run(state.clone()).await?;
    job.run(state).await?;
    let row = sqlx::query!("SELECT token_hash, expires_at, sent_at FROM notification_email_requests WHERE request_id = $1", request_id).fetch_one(&pool).await?;
    assert!(row.token_hash.is_some() && row.expires_at.is_some() && row.sent_at.is_some());
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 2);
    let tokens: Vec<_> = requests
        .iter()
        .map(|request| {
            let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&request.body)
                .into_owned()
                .collect();
            form["text"]
                .split("token=")
                .nth(1)
                .expect("token")
                .split_whitespace()
                .next()
                .expect("token end")
                .to_string()
        })
        .collect();
    assert_ne!(tokens[0], tokens[1]);
    assert_eq!(
        row.token_hash.as_deref(),
        Some(notification_email::hash_secret(&tokens[1]).as_str())
    );
    Ok(())
}

/// DEV-2853: the recovery link mints its hashed, single-use token at
/// DELIVERY — the 15-minute window starts when the email is sent, and a
/// second job run sends nothing.
#[sqlx::test(migrations = "../migrations")]
async fn passkey_recovery_link_mints_hashed_single_use_token_at_delivery(
    pool: PgPool,
) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::models::recovery;
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('recovery-mail-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query!(
        "UPDATE users SET notification_email = 'recover@example.com' WHERE user_id = $1",
        user_id
    )
    .execute(&pool)
    .await?;
    sqlx::query!(
        "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
         VALUES ($1, 'cred-recovery-mail', $2, 'Key')",
        user_id,
        serde_json::json!({}),
    )
    .execute(&pool)
    .await?;
    let receipt = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::PasskeyRecovery,
            title: "Passkey recovery link".into(),
            body: "A passkey recovery link was requested for your account.".into(),
            link: None,
            email: Some(NewEmail {
                subject: None,
                text: None,
                html_body: None,
                recipient: EmailRecipient::Override("recover@example.com".into()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: Some(user_id),
            }),
        },
    )
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let job = SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    };
    job.run(state.clone()).await?;
    // The outbox guard makes the send exactly-once.
    job.run(state).await?;
    let outcome = sqlx::query_scalar!(
        "SELECT outcome FROM notification_emails WHERE notification_id = $1",
        receipt.notification_id
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(outcome.as_deref(), Some("sent"));

    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 1);
    let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect();
    assert_eq!(form["to"], "recover@example.com");
    assert!(form["text"].contains("/recover/verify?token="));
    let secret = form["text"]
        .split("token=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    // The minted token is hashed, single-use, and unexpired.
    let rows = sqlx::query!(
        r#"SELECT used_at,
                  EXTRACT(EPOCH FROM (expires_at - NOW()))::float8 AS "ttl!"
         FROM recovery_tokens WHERE token_hash = $1"#,
        recovery::hash_secret(&secret),
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].used_at.is_none());
    assert!(
        (0.0..=15.0 * 60.0).contains(&rows[0].ttl),
        "ttl={}",
        rows[0].ttl
    );
    // The raw secret never matches a token_hash row.
    let leaked: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens WHERE token_hash = $1"#,
        secret,
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(leaked, 0);
    assert_html_links_in_text(&form);
    Ok(())
}

/// DEV-2853: the delivery arm re-validates eligibility under the locks —
/// an email changed after the request, or a last-passkey revoke, ends in
/// `no_recipient` with zero wiremock requests and zero minted tokens.
#[sqlx::test(migrations = "../migrations")]
async fn passkey_recovery_delivery_rechecks_recipient_and_passkey(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    async fn state_with_mock(pool: &PgPool, server: &MockServer) -> AppState {
        let mut state = AppState::test_from_pool(pool.clone());
        state.mailer = Mailer::new(
            Some(MailgunConfig {
                api_key: "test".into(),
                domain: "mg.example.com".into(),
                from: "Arena <reply@example.com>".into(),
                base_url: server.uri(),
            }),
            reqwest::Client::new(),
        );
        state
    }

    async fn seed(pool: &PgPool, username: &str, email: &str) -> cja::Result<uuid::Uuid> {
        let user_id = sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
            username,
        )
        .fetch_one(pool)
        .await?;
        sqlx::query!(
            "UPDATE users SET notification_email = $2 WHERE user_id = $1",
            user_id,
            email,
        )
        .execute(pool)
        .await?;
        sqlx::query!(
            "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
             VALUES ($1, $2, $3, 'Key')",
            user_id,
            format!("cred-{username}"),
            serde_json::json!({}),
        )
        .execute(pool)
        .await?;
        Ok(user_id)
    }

    async fn record_recovery(pool: &PgPool, user_id: uuid::Uuid) -> cja::Result<uuid::Uuid> {
        let receipt = crate::notifications::record(
            pool,
            NewNotification {
                user_id,
                kind: NotificationKind::PasskeyRecovery,
                title: "Passkey recovery link".into(),
                body: "A passkey recovery link was requested for your account.".into(),
                link: None,
                email: Some(NewEmail {
                    subject: None,
                    text: None,
                    html_body: None,
                    recipient: EmailRecipient::Override("recheck@example.com".into()),
                    claim_imported_account_id: None,
                    notification_email_request_id: None,
                    recovery_user_id: Some(user_id),
                }),
            },
        )
        .await?;
        Ok(receipt.notification_id)
    }

    // (a) The verified email changed between request and delivery.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let moved = seed(&pool, "recheck-moved", "recheck@example.com").await?;
    let moved_id = record_recovery(&pool, moved).await?;
    sqlx::query!(
        "UPDATE users SET notification_email = 'moved@example.com' WHERE user_id = $1",
        moved
    )
    .execute(&pool)
    .await?;
    SendNotificationEmailJob {
        notification_id: moved_id,
    }
    .run(state_with_mock(&pool, &server).await)
    .await?;
    assert_eq!(
        sqlx::query_scalar!(
            "SELECT outcome FROM notification_emails WHERE notification_id = $1",
            moved_id
        )
        .fetch_one(&pool)
        .await?
        .as_deref(),
        Some("no_recipient")
    );
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        0,
        "no send on a moved address"
    );
    assert_eq!(
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens"#)
            .fetch_one(&pool)
            .await?,
        0,
        "no token minted on a moved address"
    );

    // (b) The account dropped its last passkey between request and delivery.
    let dekeyed = seed(&pool, "recheck-dekeyed", "recheck@example.com").await?;
    let dekeyed_id = record_recovery(&pool, dekeyed).await?;
    sqlx::query!(
        "DELETE FROM passkey_credentials WHERE user_id = $1",
        dekeyed
    )
    .execute(&pool)
    .await?;
    SendNotificationEmailJob {
        notification_id: dekeyed_id,
    }
    .run(state_with_mock(&pool, &server).await)
    .await?;
    assert_eq!(
        sqlx::query_scalar!(
            "SELECT outcome FROM notification_emails WHERE notification_id = $1",
            dekeyed_id
        )
        .fetch_one(&pool)
        .await?
        .as_deref(),
        Some("no_recipient")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens"#)
            .fetch_one(&pool)
            .await?,
        0
    );

    // (c) No passkey at all (a GitHub-only account with a confirmed email).
    let github_only = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('recheck-github-only') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query!(
        "UPDATE users SET notification_email = 'recheck@example.com' WHERE user_id = $1",
        github_only
    )
    .execute(&pool)
    .await?;
    crate::routes::test_support::set_github_email(&pool, github_only, Some("gh@example.com")).await;
    let github_id = record_recovery(&pool, github_only).await?;
    SendNotificationEmailJob {
        notification_id: github_id,
    }
    .run(state_with_mock(&pool, &server).await)
    .await?;
    assert_eq!(
        sqlx::query_scalar!(
            "SELECT outcome FROM notification_emails WHERE notification_id = $1",
            github_id
        )
        .fetch_one(&pool)
        .await?
        .as_deref(),
        Some("no_recipient")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    Ok(())
}

/// DEV-2853: a transport failure rolls the mint back with the job tx, and
/// the retry re-runs the re-check and mints a FRESH token (the claim arm's
/// tested semantics).
#[sqlx::test(migrations = "../migrations")]
async fn passkey_recovery_transport_failure_rolls_back_the_mint(pool: PgPool) -> cja::Result<()> {
    use crate::email::{Mailer, MailgunConfig};
    use crate::notifications::{EmailRecipient, NewEmail, NewNotification, NotificationKind};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(500)
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ('recovery-retry-test') RETURNING user_id"
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query!(
        "UPDATE users SET notification_email = 'retry-recover@example.com' WHERE user_id = $1",
        user_id
    )
    .execute(&pool)
    .await?;
    sqlx::query!(
        "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
         VALUES ($1, 'cred-recovery-retry', $2, 'Key')",
        user_id,
        serde_json::json!({}),
    )
    .execute(&pool)
    .await?;
    let receipt = crate::notifications::record(
        &pool,
        NewNotification {
            user_id,
            kind: NotificationKind::PasskeyRecovery,
            title: "Passkey recovery link".into(),
            body: "A passkey recovery link was requested for your account.".into(),
            link: None,
            email: Some(NewEmail {
                subject: None,
                text: None,
                html_body: None,
                recipient: EmailRecipient::Override("retry-recover@example.com".into()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: Some(user_id),
            }),
        },
    )
    .await?;
    let mut state = AppState::test_from_pool(pool.clone());
    state.mailer = Mailer::new(
        Some(MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    let job = SendNotificationEmailJob {
        notification_id: receipt.notification_id,
    };
    // The failed send rolls the whole tx back — the mint included.
    assert!(job.run(state.clone()).await.is_err());
    assert_eq!(
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens"#)
            .fetch_one(&pool)
            .await?,
        0,
        "the mint rolled back with the failed send"
    );
    // The retry re-runs the re-check and mints a fresh token.
    job.run(state.clone()).await?;
    job.run(state).await?;
    assert_eq!(
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens"#)
            .fetch_one(&pool)
            .await?,
        1,
        "exactly one token after the successful retry"
    );
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 2);
    let tokens: Vec<String> = requests
        .iter()
        .map(|request| {
            let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&request.body)
                .into_owned()
                .collect();
            form["text"]
                .split("token=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_ne!(tokens[0], tokens[1], "the retry minted a fresh token");
    Ok(())
}

/// D1 (DEV-2886): both video render job types sit on the ONE shared
/// `video-render` budget. Two `PerProcess(1)` types would allow 2
/// concurrent renders (the BACKUP_SLOT lesson); cja fails worker startup
/// on conflicting limits for one key, but same-limit-different-key is
/// silent — this pins the key itself. The behavioral serialization is
/// proven by `shared_key_types_never_run_concurrently` (DEV-2432).
#[test]
fn video_render_job_types_share_one_budget() {
    use cja::jobs::Concurrency;

    let clear = <super::RenderClearVideoJob as Job<crate::state::AppState>>::CONCURRENCY;
    let game = <super::RenderGameClipJob as Job<crate::state::AppState>>::CONCURRENCY;
    assert_eq!(clear, game, "both video job types must share the budget");
    assert_eq!(
        clear,
        Concurrency::PerProcessShared {
            key: super::VIDEO_RENDER_CONCURRENCY_KEY,
            limit: NonZeroUsize::MIN,
        },
        "the shared key IS video-render, not a same-limit look-alike"
    );
}

/// The captured record for `job_id`'s outcome event with `message`,
/// selected by EXACT target, message, and `job_id` field equality — the
/// same keys Blink's job queries filter on (`splitByChar('@',
/// instrumentation_scope)[1] = 'cja::jobs::worker'`, `body = 'Job Ran' |
/// 'Job Errored'`, `attributes['job_id']` for failure grouping). A move
/// of the events to a child module, a renamed message, or a renamed id
/// field makes this return None and redden the caller. Returns None
/// until the event is observed.
fn worker_outcome_record(
    capture: &crate::test_capture::Capture,
    job_id: &Uuid,
    message: &str,
) -> Option<std::collections::BTreeMap<String, String>> {
    capture.worker_outcome_lines().into_iter().find(|fields| {
        fields.get("target").map(String::as_str) == Some("cja::jobs::worker")
            && fields.get("message").map(String::as_str) == Some(message)
            && fields.get("job_id").map(String::as_str) == Some(&job_id.to_string())
    })
}

/// DEV-3255: the two game-critical job types must stay in the production
/// registry — the boot manifest, cron dispatch, and Blink's job
/// classification all key off registry membership.
#[test]
fn critical_game_jobs_remain_registered() {
    let names = <Jobs as cja::jobs::registry::JobRegistry<AppState>>::job_names();
    assert!(
        names.contains(&"RunMatchJob"),
        "RunMatchJob must remain in the production job registry"
    );
    assert!(
        names.contains(&"GameRunnerJob"),
        "GameRunnerJob must remain in the production job registry"
    );
}

/// DEV-3304: the Test Snake run job must stay registered, or enqueued runs
/// would sit unclaimable and the page would spin on a zombie.
#[test]
fn run_snake_test_job_is_registered() {
    let names = <Jobs as cja::jobs::registry::JobRegistry<AppState>>::job_names();
    assert!(
        names.contains(&"RunSnakeTestJob"),
        "RunSnakeTestJob must be in the production job registry"
    );
}

/// DEV-3255 (cja #116): the worker's outcome log events carry the claimed
/// job's identity (`job.name`, `job.context`), so Blink can classify job
/// outcomes from log records without a per-run job_id lookup. One
/// real-registry worker observes both outcomes: a `NoopJob` (success ->
/// "Job Ran") and a `GameRunnerJob` for a nonexistent game (fast
/// "Game not found" failure -> "Job Errored"). The global `Capture`
/// subscriber records the events in its exact-target
/// `worker_outcome_lines` buffer — the target must equal
/// `cja::jobs::worker` exactly, because Blink's HogQL filters the scope
/// by equality, so a move to a child module must redden this test rather
/// than silently pass. Each record is selected by exact target, message,
/// and its unique context-keyed job UUID (recovered from this test's
/// private database before the worker spawns), so sibling tests' worker
/// traffic cannot collide.
#[sqlx::test(migrations = "../migrations")]
async fn worker_outcome_logs_carry_job_identity(pool: PgPool) -> cja::Result<()> {
    let capture = crate::test_capture::Capture::shared();
    let state = AppState::test_from_pool(pool.clone()); // keep `&pool` usable below
    let shutdown = CancellationToken::new();

    // enqueue returns Result<(), _> — it does not hand back the job id.
    // Recover the ids by their unique contexts BEFORE the worker spawns
    // (each #[sqlx::test] database is private to this test, so these two
    // rows are the only ones there). Function-form sqlx only: no macros,
    // zero .sqlx churn.
    crate::jobs::NoopJob
        .enqueue(state.clone(), "identity-probe-noop".to_owned(), None)
        .await?;
    crate::jobs::GameRunnerJob {
        game_id: Uuid::new_v4(),
    }
    .enqueue(state.clone(), "identity-probe-runner".to_owned(), None)
    .await?;
    let noop_id: Uuid = sqlx::query_scalar("SELECT job_id FROM jobs WHERE context = $1")
        .bind("identity-probe-noop")
        .fetch_one(&pool)
        .await?;
    let runner_id: Uuid = sqlx::query_scalar("SELECT job_id FROM jobs WHERE context = $1")
        .bind("identity-probe-runner")
        .fetch_one(&pool)
        .await?;

    let worker = job_worker(
        state.clone(),
        Jobs,
        Duration::from_millis(10),
        DEFAULT_MAX_RETRIES,
        shutdown.clone(),
        AppConfig::test_default().job.worker_config(
            Duration::from_secs(DEFAULT_JOB_SHUTDOWN_DRAIN_SECS),
            state.idle_poll_gate.clone(),
        ),
    );
    let observe = async {
        let _cancel = shutdown.drop_guard();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if worker_outcome_record(capture, &noop_id, "Job Ran").is_some()
                    && worker_outcome_record(capture, &runner_id, "Job Errored").is_some()
                {
                    return Ok::<(), cja::color_eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    };
    let (worker_result, observed) = tokio::join!(worker, observe);
    worker_result?;
    observed?;

    let ran = worker_outcome_record(capture, &noop_id, "Job Ran")
        .expect("Job Ran record (exact target cja::jobs::worker) for the NoopJob id");
    assert_eq!(
        ran.get("target").map(String::as_str),
        Some("cja::jobs::worker")
    );
    assert_eq!(ran.get("job.name").map(String::as_str), Some("NoopJob"));
    assert_eq!(
        ran.get("job.context").map(String::as_str),
        Some("identity-probe-noop")
    );

    let errored = worker_outcome_record(capture, &runner_id, "Job Errored")
        .expect("Job Errored record (exact target cja::jobs::worker) for the GameRunnerJob id");
    assert_eq!(
        errored.get("target").map(String::as_str),
        Some("cja::jobs::worker")
    );
    assert_eq!(
        errored.get("job.name").map(String::as_str),
        Some("GameRunnerJob")
    );
    assert_eq!(
        errored.get("job.context").map(String::as_str),
        Some("identity-probe-runner")
    );
    // Blink's failure grouping reads error_count from the Job Errored
    // event — the selected record must carry it as a value that parses
    // as an integer.
    let error_count = errored
        .get("error_count")
        .expect("Job Errored record carries error_count");
    assert!(
        error_count.parse::<i64>().is_ok(),
        "Job Errored record's error_count must parse as an integer (Blink failure grouping), got: {error_count:?}"
    );
    Ok(())
}
