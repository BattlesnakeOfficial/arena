//! The DB-backed Test Snake run (DEV-3304): a locked start-or-attach, a
//! sequential and resumable executor, progressive persistence, and a
//! snapshot-consistent view for the results page.
//!
//! The on-demand test used to fire every ladder's game at once, so a host
//! shared across ladders saw concurrency spikes. A run now calls the snake one
//! call at a time (`GET /` first, then each ladder's game in order), inside a
//! cja job, committing each unit (the identity call, then one whole game) as
//! it finishes. The results page just renders whatever rows exist so far.
//!
//! Abuse hardening: at most one run per snake (the battlesnake row lock
//! serializes starters; a repeat start attaches to the run in flight), and the
//! callers check ownership on every entry point.

use cja::app_state::AppState as _;
use cja::jobs::{Job as _, JobYield};
use color_eyre::eyre::Context as _;
use std::collections::HashSet;
use std::str::FromStr as _;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::engine::GameSource;
use crate::models::battlesnake::{self, Battlesnake, EngineRegion};
use crate::models::game::{GameBoardSize, GameType};
use crate::proxy_backend::test_run_backend;
use crate::snake_client::ProxyClients;
use crate::snake_health::{self, FailureMode, HealthCallStatus, HealthCheckCall, TestGameSpec};
use crate::state::AppState;

/// Worst case for one unit (a game): 4 calls, each allowed a direct leg and a
/// proxy-fallback leg of `HEALTH_CHECK_TIMEOUT`, plus a margin for persistence.
const WORST_CASE_UNIT: Duration =
    Duration::from_secs(4 * 2 * snake_health::HEALTH_CHECK_TIMEOUT.as_secs() + 5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum TestRunStatus {
    Running,
    Finished,
    Error,
}

impl TestRunStatus {
    /// The persisted form (`snake_test_runs.status`).
    pub fn as_str(self) -> &'static str {
        match self {
            TestRunStatus::Running => "running",
            TestRunStatus::Finished => "finished",
            TestRunStatus::Error => "error",
        }
    }
}

/// One planned game of a run, rebuilt from its persisted row.
pub struct TestRunGameView {
    /// 1-based game index (0 is reserved for the identity call).
    pub game_index: i32,
    pub spec: TestGameSpec,
    /// Calls for this game, in persisted order. Empty when not yet started.
    pub calls: Vec<HealthCheckCall>,
}

/// Everything the results page needs, loaded as one consistent snapshot.
pub struct TestRunView {
    pub status: TestRunStatus,
    /// The host/region actually tested — rendered, never the live snake's.
    pub tested_url: String,
    pub tested_region: EngineRegion,
    pub identity: Option<HealthCheckCall>,
    pub games: Vec<TestRunGameView>,
}

impl TestRunView {
    /// Every planned unit present (identity + at least one call per game).
    pub fn is_complete(&self) -> bool {
        self.identity.is_some() && self.games.iter().all(|g| !g.calls.is_empty())
    }

    /// Calls persisted so far, identity included.
    pub fn call_count(&self) -> usize {
        usize::from(self.identity.is_some())
            + self.games.iter().map(|g| g.calls.len()).sum::<usize>()
    }
}

/// PostgreSQL `text` cannot hold NUL; a hostile snake's body can.
pub(crate) fn clean(text: &str) -> String {
    text.replace('\u{0}', "\\u{0000}")
}

/// What starting a Test Snake run or a region comparison came to. A snake has
/// at most one run going, both kinds together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartOutcome {
    /// The run that was started, or the one of this kind already going.
    Run(Uuid),
    /// A run of the other kind is going, so nothing was started.
    OtherRunInProgress,
}

/// The owner's snake, under the row lock that serializes starters.
pub(crate) struct LockedSnake {
    pub name: String,
    pub url: String,
    pub engine_region: EngineRegion,
}

/// Lock the snake's row until the transaction ends. `None` if it is deleted
/// or belongs to someone else.
pub(crate) async fn lock_owned_snake(
    conn: &mut sqlx::PgConnection,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<Option<LockedSnake>> {
    sqlx::query_as!(
        LockedSnake,
        r#"SELECT name, url, engine_region AS "engine_region: EngineRegion"
           FROM battlesnakes
           WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL
           FOR UPDATE"#,
        battlesnake_id,
        user_id
    )
    .fetch_optional(conn)
    .await
    .wrap_err("Failed to lock battlesnake")
}

/// The snake's Test Snake run, if it is going. A `running` row whose job is
/// gone is a leftover, not a run.
pub(crate) async fn running_run(
    conn: &mut sqlx::PgConnection,
    battlesnake_id: Uuid,
) -> cja::Result<Option<Uuid>> {
    let run_id = sqlx::query_scalar!(
        "SELECT run_id FROM snake_test_runs WHERE battlesnake_id = $1 AND status = 'running'",
        battlesnake_id
    )
    .fetch_optional(&mut *conn)
    .await
    .wrap_err("Failed to read running test run")?;
    match run_id {
        Some(run_id) if crate::jobs::run_snake_test_job_exists(conn, run_id).await? => {
            Ok(Some(run_id))
        }
        _ => Ok(None),
    }
}

/// Start a run for this snake, or attach to the one already in flight. Starts
/// nothing while a region comparison is going.
///
/// The caller has already checked ownership; the transaction re-checks owner
/// and liveness under the battlesnake row lock, which serializes concurrent
/// starters (the loser waits, re-reads, and attaches). A `running` row whose
/// job is gone (a zombie after a crash or dead-letter) is replaced.
pub async fn start_or_attach(
    state: &AppState,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<StartOutcome> {
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin test run transaction")?;

    let locked = lock_owned_snake(&mut tx, battlesnake_id, user_id)
        .await?
        .ok_or_else(|| color_eyre::eyre::eyre!("Battlesnake not found for test run"))?;

    // Read AFTER the lock, in its own statement, so a racing starter's
    // committed row is visible.
    let existing = sqlx::query!(
        r#"SELECT run_id, status AS "status: TestRunStatus"
           FROM snake_test_runs WHERE battlesnake_id = $1"#,
        battlesnake_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to read existing test run")?;

    if let Some(existing) = &existing
        && existing.status == TestRunStatus::Running
        && crate::jobs::run_snake_test_job_exists(&mut *tx, existing.run_id).await?
    {
        tx.commit()
            .await
            .wrap_err("Failed to commit test run attach")?;
        tracing::info!(
            event_type = "snake_test_run",
            run_id = %existing.run_id,
            %battlesnake_id,
            outcome = "attached",
            "Attached to the test run already in flight"
        );
        return Ok(StartOutcome::Run(existing.run_id));
    }

    if crate::snake_region_run::running_run(&mut tx, battlesnake_id)
        .await?
        .is_some()
    {
        return Ok(StartOutcome::OtherRunInProgress);
    }

    let mut specs = crate::models::leaderboard::get_active_leaderboards_for_battlesnake(
        &mut *tx,
        battlesnake_id,
    )
    .await
    .wrap_err("Failed to get active leaderboards")?
    .iter()
    .map(|lb| TestGameSpec::for_leaderboard(&lb.name, &lb.game_type, &lb.board_size, lb.match_size))
    .collect::<cja::Result<Vec<_>>>()?;
    if specs.is_empty() {
        specs.push(TestGameSpec::fallback());
    }

    if let Some(existing) = &existing {
        // Only the inspected row, never by battlesnake_id; cascades its
        // games and calls.
        sqlx::query!(
            "DELETE FROM snake_test_runs WHERE run_id = $1",
            existing.run_id
        )
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to replace the previous test run")?;
    }

    let run_id = Uuid::new_v4();
    sqlx::query!(
        "INSERT INTO snake_test_runs (run_id, battlesnake_id, status, tested_url, tested_region)
         VALUES ($1, $2, 'running', $3, $4)",
        run_id,
        battlesnake_id,
        locked.url,
        locked.engine_region.as_str(),
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to insert test run")?;

    for (i, spec) in specs.iter().enumerate() {
        sqlx::query!(
            "INSERT INTO snake_test_run_games
                (run_id, game_index, label, game_type, board_size, snake_count, source)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            run_id,
            i32::try_from(i + 1)?,
            spec.label,
            spec.game_type.as_str(),
            spec.board_size.as_str(),
            i32::try_from(spec.snake_count)?,
            spec.source.as_str(),
        )
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to insert test run game")?;
    }

    crate::jobs::RunSnakeTestJob { run_id }
        .enqueue_on(&mut tx, format!("snake-test:{battlesnake_id}"), None)
        .await
        .wrap_err("Failed to enqueue test run job")?;
    tx.commit()
        .await
        .wrap_err("Failed to commit test run start")?;
    // Wake an idle worker; only valid AFTER the commit made the row visible.
    state.job_enqueued();

    tracing::info!(
        event_type = "snake_test_run",
        %run_id,
        %battlesnake_id,
        games = specs.len(),
        outcome = "started",
        "Started a test run"
    );
    Ok(StartOutcome::Run(run_id))
}

/// The planned games of a run, in order, with typed specs and no calls yet.
async fn load_games(
    conn: &mut sqlx::PgConnection,
    run_id: Uuid,
) -> cja::Result<Vec<TestRunGameView>> {
    let rows = sqlx::query!(
        "SELECT game_index, label, game_type, board_size, snake_count, source
         FROM snake_test_run_games WHERE run_id = $1 ORDER BY game_index",
        run_id
    )
    .fetch_all(conn)
    .await
    .wrap_err("Failed to load test run games")?;
    rows.into_iter()
        .map(|row| {
            Ok(TestRunGameView {
                game_index: row.game_index,
                spec: TestGameSpec {
                    label: row.label,
                    game_type: GameType::from_str(&row.game_type)?,
                    board_size: GameBoardSize::from_str(&row.board_size)?,
                    snake_count: usize::try_from(row.snake_count)?,
                    source: match row.source.as_str() {
                        "arena" => GameSource::Ladder,
                        "custom" => GameSource::Custom,
                        // A `bail!` arm would expand with a trailing
                        // semicolon in expression position (clippy:
                        // semicolon_in_expressions_from_non_local_macros).
                        other => {
                            return Err(color_eyre::eyre::eyre!(
                                "unknown test game source {other:?}"
                            ));
                        }
                    },
                },
                calls: Vec::new(),
            })
        })
        .collect()
}

/// Load one run as a single snapshot. `None` when the run doesn't exist or
/// belongs to another snake (so a foreign run id is a 404).
pub async fn load_run(
    pool: &sqlx::PgPool,
    battlesnake_id: Uuid,
    run_id: Uuid,
) -> cja::Result<Option<TestRunView>> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin test run snapshot")?;
    // Must be the first statement: every read below sees the same snapshot,
    // so a finished run is never shown with calls from a later write.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to set snapshot isolation")?;

    let Some(run) = sqlx::query!(
        r#"SELECT status AS "status: TestRunStatus", tested_url, tested_region
           FROM snake_test_runs WHERE run_id = $1 AND battlesnake_id = $2"#,
        run_id,
        battlesnake_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to load test run")?
    else {
        return Ok(None);
    };

    let mut games = load_games(&mut tx, run_id).await?;
    let calls = sqlx::query!(
        r#"SELECT game_index, name, status AS "status: HealthCallStatus",
                  http_status, latency_ms, summary, body_excerpt
           FROM snake_test_run_calls WHERE run_id = $1 ORDER BY game_index, seq"#,
        run_id
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to load test run calls")?;
    tx.commit()
        .await
        .wrap_err("Failed to close test run snapshot")?;

    let mut identity = None;
    for row in calls {
        let call = HealthCheckCall {
            name: row.name,
            status: row.status,
            http_status: row.http_status.and_then(|s| u16::try_from(s).ok()),
            latency_ms: row.latency_ms.and_then(|l| u64::try_from(l).ok()),
            summary: row.summary,
            body_excerpt: row.body_excerpt,
        };
        if row.game_index == 0 {
            identity = Some(call);
        } else if let Some(game) = games.iter_mut().find(|g| g.game_index == row.game_index) {
            game.calls.push(call);
        }
    }

    Ok(Some(TestRunView {
        status: run.status,
        tested_url: run.tested_url,
        tested_region: EngineRegion::from_str(&run.tested_region)?,
        identity,
        games,
    }))
}

struct RunRow {
    battlesnake_id: Uuid,
}

/// `Some` when the run is still live and the snake still matches the
/// recorded target. A missing run, a terminal run, or a deleted snake is
/// cancellation (`None`, no error); a changed target marks the run `error`
/// and sends NO traffic to the old endpoint.
async fn check_live(state: &AppState, run_id: Uuid) -> cja::Result<Option<(RunRow, Battlesnake)>> {
    let Some(run) = sqlx::query!(
        r#"SELECT battlesnake_id, status AS "status: TestRunStatus", tested_url, tested_region
           FROM snake_test_runs WHERE run_id = $1"#,
        run_id
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to load test run")?
    else {
        return Ok(None);
    };
    if run.status != TestRunStatus::Running {
        return Ok(None);
    }
    let Some(snake) = battlesnake::get_battlesnake_by_id(&state.db, run.battlesnake_id).await?
    else {
        return Ok(None);
    };
    if snake.url != run.tested_url || snake.engine_region.as_str() != run.tested_region {
        tracing::error!(
            event_type = "snake_test_run",
            %run_id,
            battlesnake_id = %run.battlesnake_id,
            outcome = "target_changed",
            "Snake target changed mid-run; marking the test run errored without sending traffic"
        );
        mark_error(state, run_id).await?;
        return Ok(None);
    }
    Ok(Some((
        RunRow {
            battlesnake_id: run.battlesnake_id,
        },
        snake,
    )))
}

async fn mark_error(state: &AppState, run_id: Uuid) -> cja::Result<()> {
    sqlx::query!(
        "UPDATE snake_test_runs SET status = 'error', finished_at = now()
         WHERE run_id = $1 AND status = 'running'",
        run_id
    )
    .execute(&state.db)
    .await
    .wrap_err("Failed to mark test run errored")?;
    Ok(())
}

/// Commit one unit's calls in a single transaction (atomic: a crash leaves
/// zero rows for the unit, so a retry replays at most that one).
async fn persist_unit(
    state: &AppState,
    run_id: Uuid,
    game_index: i32,
    calls: &[HealthCheckCall],
) -> cja::Result<()> {
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin unit transaction")?;
    for (seq, call) in calls.iter().enumerate() {
        sqlx::query!(
            "INSERT INTO snake_test_run_calls
                (run_id, game_index, seq, name, status, http_status, latency_ms, summary, body_excerpt)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (run_id, game_index, seq) DO NOTHING",
            run_id,
            game_index,
            i32::try_from(seq)?,
            clean(&call.name),
            call.status.as_str(),
            call.http_status.map(i32::from),
            call.latency_ms.and_then(|l| i64::try_from(l).ok()),
            clean(&call.summary),
            call.body_excerpt.as_deref().map(clean),
        )
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to persist test call")?;
    }
    tx.commit()
        .await
        .wrap_err("Failed to commit unit transaction")?;
    Ok(())
}

/// The job body. Calls the snake strictly one call at a time: identity, then
/// each planned game in order, committing every unit as it finishes.
///
/// Resumable: units whose rows already exist are skipped, so a retry replays
/// at most the one interrupted game. `max_elapsed` bounds the attempt; on
/// approach it yields (released uncharged, still queued) instead of running
/// into cja's `MAX_RUNTIME`.
pub async fn execute_run(state: &AppState, run_id: Uuid, max_elapsed: Duration) -> cja::Result<()> {
    let started = Instant::now();
    let Some((run, snake)) = check_live(state, run_id).await? else {
        return Ok(());
    };

    // Dedicated client: the shared snake client enforces the real in-game
    // budget; the test is deliberately more forgiving so a slow snake's
    // answer is still visible, and flags moves over the game budget.
    let client = crate::snake_client::client_builder()
        .timeout(snake_health::HEALTH_CHECK_TIMEOUT)
        .build()
        .wrap_err("Failed to build HTTP client for snake test")?;
    let clients = ProxyClients {
        direct: &client,
        east: &state.proxy_east_health_client,
        europe: &state.proxy_europe_health_client,
        config: &state.config.engine_proxy,
    };

    // Resolved once: `check_live` stops the run if the snake's region changes.
    let backend = test_run_backend(&state.db, clients.config, &snake).await?;

    let games = {
        let mut conn = state
            .db
            .acquire()
            .await
            .wrap_err("Failed to acquire connection")?;
        load_games(&mut conn, run_id).await?
    };
    let done: HashSet<i32> = sqlx::query_scalar!(
        "SELECT DISTINCT game_index FROM snake_test_run_calls WHERE run_id = $1",
        run_id
    )
    .fetch_all(&state.db)
    .await
    .wrap_err("Failed to load completed units")?
    .into_iter()
    .collect();

    // Unit 0 is the identity call; units 1..=N are the games, in order.
    let units: Vec<i32> = std::iter::once(0)
        .chain(games.iter().map(|g| g.game_index))
        .filter(|unit| !done.contains(unit))
        .collect();
    let pending = units.len();

    for (n, unit) in units.into_iter().enumerate() {
        // Liveness and the recorded-target check before every unit's first call.
        let Some((_, snake)) = check_live(state, run_id).await? else {
            return Ok(());
        };
        if unit == 0 {
            let identity = snake_health::check_identity(&clients, &snake, backend).await;
            persist_unit(state, run_id, 0, &[identity]).await?;
        } else {
            let Some(game) = games.iter().find(|g| g.game_index == unit) else {
                continue;
            };
            match snake_health::play_test_game(
                &clients,
                &snake,
                backend,
                &game.spec,
                FailureMode::RunAll,
            )
            .await
            {
                Ok(calls) => persist_unit(state, run_id, unit, &calls).await?,
                Err(error) => {
                    // An engine failure, never the snake's fault; retrying
                    // would only hit the host again.
                    tracing::error!(
                        event_type = "snake_test_run",
                        %run_id,
                        battlesnake_id = %run.battlesnake_id,
                        outcome = "engine_error",
                        error = %error,
                        "Test run hit an engine failure"
                    );
                    mark_error(state, run_id).await?;
                    return Ok(());
                }
            }
        }

        let remaining = pending - (n + 1);
        if remaining > 0 && started.elapsed() + WORST_CASE_UNIT > max_elapsed {
            return Err(JobYield::new(format!(
                "runtime budget low after {} units, checkpointing",
                n + 1
            ))
            .into());
        }
    }

    let finished = sqlx::query!(
        "UPDATE snake_test_runs SET status = 'finished', finished_at = now()
         WHERE run_id = $1 AND status = 'running'",
        run_id
    )
    .execute(&state.db)
    .await
    .wrap_err("Failed to finish test run")?;
    if finished.rows_affected() != 1 {
        tracing::info!(
            event_type = "snake_test_run",
            %run_id,
            outcome = "cancelled",
            "Test run was replaced or deleted before it could finish"
        );
        return Ok(());
    }
    let calls = sqlx::query_scalar!(
        r#"SELECT count(*) AS "count!" FROM snake_test_run_calls WHERE run_id = $1"#,
        run_id
    )
    .fetch_one(&state.db)
    .await
    .wrap_err("Failed to count test calls")?;
    tracing::info!(
        event_type = "snake_test_run",
        %run_id,
        battlesnake_id = %run.battlesnake_id,
        outcome = "finished",
        calls,
        duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "Test run finished"
    );
    Ok(())
}

/// Fixtures shared by this module's tests and the route tests.
#[cfg(test)]
pub(crate) mod test_util {
    use super::*;
    use sqlx::PgPool;

    /// Disable the four seeded ladders so a test controls the plan exactly.
    pub async fn disable_seeded_ladders(db: &PgPool) {
        sqlx::query("UPDATE leaderboards SET disabled_at = now() WHERE disabled_at IS NULL")
            .execute(db)
            .await
            .unwrap();
    }

    /// A public ladder created `age_secs` ago (older ladders sort first).
    pub async fn add_ladder(
        db: &PgPool,
        name: &str,
        game_type: &str,
        board_size: &str,
        match_size: i32,
        age_secs: i32,
    ) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO leaderboards (name, game_type, board_size, match_size, created_at)
             VALUES ($1, $2, $3, $4, now() - make_interval(secs => $5))
             RETURNING leaderboard_id",
        )
        .bind(name)
        .bind(game_type)
        .bind(board_size)
        .bind(match_size)
        .bind(f64::from(age_secs))
        .fetch_one(db)
        .await
        .unwrap()
    }

    /// The three controlled ladders (distinct width and snake count each).
    pub async fn three_ladders(db: &PgPool) {
        disable_seeded_ladders(db).await;
        add_ladder(db, "Sequencing Duel", "Standard", "7x7", 2, 300).await;
        add_ladder(db, "Sequencing Royale", "Royale", "11x11", 4, 200).await;
        add_ladder(db, "Sequencing Wide", "Standard", "19x19", 3, 100).await;
    }

    pub async fn seed_snake(db: &PgPool, owner: Uuid, url: &str) -> Uuid {
        // `unique_battlesnake_name_per_user` allows one name per owner, and
        // some tests seed a second snake for the same owner, so every seed
        // gets its own name.
        let name = format!("Run Snake {}", Uuid::new_v4());
        sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, visibility)
             VALUES ($1, $2, $3, 'public') RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .bind(url)
        .fetch_one(db)
        .await
        .unwrap()
    }

    pub async fn seed_user(db: &PgPool, github_id: i64) -> Uuid {
        crate::routes::test_support::create_user(db, github_id, false).await
    }

    /// The wire order the three controlled ladders must produce.
    pub fn expected_wire_three() -> Vec<String> {
        let mut expected = vec!["GET /".to_string()];
        for _ in 0..3 {
            expected.extend(
                [
                    "POST /start turn=0",
                    "POST /move turn=0",
                    "POST /move turn=1",
                    "POST /end turn=2",
                ]
                .map(String::from),
            );
        }
        expected
    }

    pub async fn count_calls(db: &PgPool, run_id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM snake_test_run_calls WHERE run_id = $1")
            .bind(run_id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    pub async fn run_status(db: &PgPool, run_id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM snake_test_runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    pub async fn job_count(db: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE name = 'RunSnakeTestJob'")
            .fetch_one(db)
            .await
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::*;
    use super::*;
    use crate::fake_snake::FakeSnake;
    use sqlx::PgPool;

    const BIG_BUDGET: Duration = Duration::from_secs(3600);

    /// No test in this module has a region comparison going.
    async fn start_or_attach(
        state: &AppState,
        battlesnake_id: Uuid,
        user_id: Uuid,
    ) -> cja::Result<Uuid> {
        match super::start_or_attach(state, battlesnake_id, user_id).await? {
            StartOutcome::Run(run_id) => Ok(run_id),
            StartOutcome::OtherRunInProgress => panic!("no comparison is running"),
        }
    }

    struct Setup {
        state: AppState,
        fake: FakeSnake,
        owner: Uuid,
        snake_id: Uuid,
    }

    async fn setup(db: PgPool, delay_ms: u64) -> Setup {
        let state = AppState::test_from_pool(db.clone());
        let fake = FakeSnake::start(Duration::from_millis(delay_ms)).await;
        let owner = seed_user(&db, 71001).await;
        let snake_id = seed_snake(&db, owner, fake.origin()).await;
        Setup {
            state,
            fake,
            owner,
            snake_id,
        }
    }

    fn labels(fake: &FakeSnake) -> Vec<String> {
        fake.entries().iter().map(|e| e.label()).collect()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn run_test_sequence_never_overlaps_and_preserves_wire_order(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 40).await;

        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(
            s.fake.max_in_flight(),
            1,
            "observed concurrent arena calls against the snake host: peak in flight = {}",
            s.fake.max_in_flight()
        );
        assert_eq!(labels(&s.fake), expected_wire_three());
        let entries = s.fake.entries();
        assert_eq!(entries.len(), 13);
        let starts: Vec<_> = entries.iter().filter(|e| e.path == "/start").collect();
        assert_eq!(
            starts.iter().map(|e| e.board_width).collect::<Vec<_>>(),
            [Some(7), Some(11), Some(19)]
        );
        assert_eq!(
            starts.iter().map(|e| e.snakes).collect::<Vec<_>>(),
            [Some(2), Some(4), Some(3)]
        );
        // One game id per game, shared by its four calls and nobody else's.
        let ids: Vec<_> = entries
            .iter()
            .skip(1)
            .map(|e| e.game_id.clone().unwrap())
            .collect();
        for (game, chunk) in ids.chunks(4).enumerate() {
            assert!(chunk.iter().all(|id| id == &chunk[0]), "game {game}");
        }
        let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), 3);
        assert_eq!(count_calls(&db, run_id).await, 13);
        assert_eq!(run_status(&db, run_id).await, "finished");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_times_out_a_stalled_call_and_the_next_starts_only_after_the_deadline(
        db: PgPool,
    ) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        // Game 2's turn-0 move is the third /move.
        s.fake.script_stall("/move", 3, Duration::from_secs(10));

        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(run_status(&db, run_id).await, "finished");
        assert_eq!(count_calls(&db, run_id).await, 13);
        let timed_out: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM snake_test_run_calls
             WHERE run_id = $1 AND game_index = 2 AND status = 'snake_failure'
               AND http_status IS NULL AND summary LIKE '%Timed out%'",
        )
        .bind(run_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(timed_out, 1);

        let entries = s.fake.entries();
        assert_eq!(entries.len(), 13);
        let stalled = entries
            .iter()
            .find(|e| e.path == "/move" && e.occurrence == 3)
            .unwrap();
        let next = entries
            .iter()
            .find(|e| e.path == "/move" && e.occurrence == 4)
            .unwrap();
        let gap = next.arrived.duration_since(stalled.arrived);
        assert!(
            gap >= Duration::from_millis(4900) && gap <= Duration::from_millis(7000),
            "next call must wait out the 5s deadline, gap was {gap:?}"
        );
        // Games 1 and 3 still played in full around the stalled game.
        assert_eq!(
            entries.iter().filter(|e| e.path == "/end").count(),
            3,
            "every game reaches /end"
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_or_attach_freezes_eligible_ladders_or_fallback(db: PgPool) {
        disable_seeded_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        add_ladder(&db, "Alpha Public", "Standard", "11x11", 2, 100).await;
        // Equal creation timestamps, distinct names: name order breaks the tie.
        sqlx::query("UPDATE leaderboards SET created_at = '2026-01-01T00:00:00Z' WHERE name = 'Alpha Public'")
            .execute(&db)
            .await
            .unwrap();
        let private_reg: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name, game_type, board_size, match_size, visibility, invite_code, created_at)
             VALUES ('Beta Private', 'Royale', '7x7', 3, 'private', 'code-b', '2026-01-01T00:00:00Z')
             RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO leaderboard_registrations (leaderboard_id, battlesnake_id) VALUES ($1, $2)",
        )
        .bind(private_reg)
        .bind(s.snake_id)
        .execute(&db)
        .await
        .unwrap();
        // Unregistered private and a disabled registered ladder stay out.
        sqlx::query(
            "INSERT INTO leaderboards (name, game_type, board_size, match_size, visibility, invite_code)
             VALUES ('Gamma Private', 'Standard', '11x11', 2, 'private', 'code-g')",
        )
        .execute(&db)
        .await
        .unwrap();
        let disabled: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name, game_type, board_size, match_size, visibility, invite_code, disabled_at)
             VALUES ('Delta Disabled', 'Standard', '11x11', 2, 'private', 'code-d', now())
             RETURNING leaderboard_id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO leaderboard_registrations (leaderboard_id, battlesnake_id) VALUES ($1, $2)",
        )
        .bind(disabled)
        .bind(s.snake_id)
        .execute(&db)
        .await
        .unwrap();

        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        let rows: Vec<(i32, String, String, String, i32, String)> = sqlx::query_as(
            "SELECT game_index, label, game_type, board_size, snake_count, source
             FROM snake_test_run_games WHERE run_id = $1 ORDER BY game_index",
        )
        .bind(run_id)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    1,
                    "Alpha Public".into(),
                    "Standard".into(),
                    "11x11".into(),
                    2,
                    "arena".into()
                ),
                (
                    2,
                    "Beta Private".into(),
                    "Royale".into(),
                    "7x7".into(),
                    3,
                    "arena".into()
                ),
            ]
        );

        // No eligible ladders: one custom fallback, exactly TestGameSpec::fallback().
        disable_seeded_ladders(&db).await;
        let other = seed_user(&db, 71002).await;
        let fresh = seed_snake(&db, other, s.fake.origin()).await;
        let run_id = start_or_attach(&s.state, fresh, other).await.unwrap();
        let view = load_run(&db, fresh, run_id).await.unwrap().unwrap();
        assert_eq!(view.games.len(), 1);
        assert_eq!(view.games[0].spec, TestGameSpec::fallback());
        let source: String =
            sqlx::query_scalar("SELECT source FROM snake_test_run_games WHERE run_id = $1")
                .bind(run_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(source, "custom");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_persists_each_unit_and_never_overlaps(db: PgPool) {
        let s = setup(db.clone(), 5).await;
        let ladders: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM leaderboards WHERE disabled_at IS NULL AND visibility = 'public'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(ladders, 4, "the four seeded ladders");

        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(s.fake.max_in_flight(), 1);
        assert_eq!(run_status(&db, run_id).await, "finished");
        assert_eq!(count_calls(&db, run_id).await, 1 + 4 * ladders);
        let view = load_run(&db, s.snake_id, run_id).await.unwrap().unwrap();
        assert_eq!(view.identity.as_ref().unwrap().name, "GET /");
        assert!(view.is_complete());
        // The persisted spec order is the eligibility helper's order
        // (`created_at ASC, name ASC` — Duels and Royale share a created_at,
        // so the name tiebreak puts Duels first), not a hand-picked list.
        let expected: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM leaderboards
             WHERE disabled_at IS NULL AND visibility = 'public'
             ORDER BY created_at ASC, name ASC",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(expected.len(), usize::try_from(ladders).unwrap());
        let order: Vec<String> = view.games.iter().map(|g| g.spec.label.clone()).collect();
        assert_eq!(order, expected);
        assert!(view.games.iter().all(|g| g.calls.len() == 4));
        assert_eq!(view.games[0].calls[0].name, "POST /start");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_is_idempotent_and_terminal_replay_is_silent(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();
        let before = s.fake.entries().len();

        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(s.fake.entries().len(), before);
        assert_eq!(before, 13);
        assert_eq!(run_status(&db, run_id).await, "finished");
        assert_eq!(count_calls(&db, run_id).await, 13);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_resumes_at_first_incomplete_unit(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        // Identity and game 1 are already committed (as after a crash).
        for (game_index, seq, name) in [
            (0, 0, "GET /"),
            (1, 0, "POST /start"),
            (1, 1, "POST /move (turn 0)"),
            (1, 2, "POST /move (turn 1)"),
            (1, 3, "POST /end"),
        ] {
            sqlx::query(
                "INSERT INTO snake_test_run_calls (run_id, game_index, seq, name, status, summary)
                 VALUES ($1, $2, $3, $4, 'healthy', 'seeded')",
            )
            .bind(run_id)
            .bind(game_index)
            .bind(seq)
            .bind(name)
            .execute(&db)
            .await
            .unwrap();
        }

        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        let mut expected = expected_wire_three();
        expected.drain(0..5); // no identity, no game 1
        assert_eq!(labels(&s.fake), expected);
        assert_eq!(count_calls(&db, run_id).await, 13);
        assert_eq!(run_status(&db, run_id).await, "finished");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_checkpoints_and_leaves_a_live_job(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();

        let err = execute_run(&s.state, run_id, Duration::from_millis(1))
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<JobYield>().is_some(), "{err:?}");
        assert_eq!(run_status(&db, run_id).await, "running");
        assert_eq!(count_calls(&db, run_id).await, 1, "only the identity unit");
        assert_eq!(job_count(&db).await, 1);
        // A repeat start while the job is alive attaches to the same run.
        assert_eq!(
            start_or_attach(&s.state, s.snake_id, s.owner)
                .await
                .unwrap(),
            run_id
        );

        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();
        assert_eq!(labels(&s.fake), expected_wire_three());
        assert_eq!(run_status(&db, run_id).await, "finished");

        // Only the final game left: even a tiny budget finishes, no extra yield.
        let other = seed_user(&db, 71003).await;
        let fresh = seed_snake(&db, other, s.fake.origin()).await;
        let run_id = start_or_attach(&s.state, fresh, other).await.unwrap();
        let games: Vec<i32> = sqlx::query_scalar(
            "SELECT game_index FROM snake_test_run_games WHERE run_id = $1 ORDER BY game_index",
        )
        .bind(run_id)
        .fetch_all(&db)
        .await
        .unwrap();
        for game_index in std::iter::once(0).chain(games.iter().copied().take(games.len() - 1)) {
            sqlx::query(
                "INSERT INTO snake_test_run_calls (run_id, game_index, seq, name, status, summary)
                 VALUES ($1, $2, 0, 'seeded', 'healthy', 'seeded')",
            )
            .bind(run_id)
            .bind(game_index)
            .execute(&db)
            .await
            .unwrap();
        }
        execute_run(&s.state, run_id, Duration::from_millis(1))
            .await
            .unwrap();
        assert_eq!(run_status(&db, run_id).await, "finished");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_on_missing_run_is_a_noop(db: PgPool) {
        let s = setup(db.clone(), 0).await;
        execute_run(&s.state, Uuid::new_v4(), BIG_BUDGET)
            .await
            .unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_run_calls")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        assert!(s.fake.entries().is_empty());
    }

    /// A us-east4 snake with fresh mocks for (Cloud Run, AWS).
    async fn setup_proxied(db: &PgPool) -> (Setup, wiremock::MockServer, wiremock::MockServer) {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

        three_ladders(db).await;
        let mut s = setup(db.clone(), 0).await;
        let (cloud_run, aws) = (MockServer::start().await, MockServer::start().await);
        for proxy in [&cloud_run, &aws] {
            Mock::given(any())
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("X-Battlesnake-Latency-Ms", "5")
                        .set_body_string(r#"{"apiversion":"1","move":"up"}"#),
                )
                .mount(proxy)
                .await;
        }
        let config = std::sync::Arc::get_mut(&mut s.state.config).unwrap();
        config.engine_proxy.token = Some("test-token".to_string());
        config.engine_proxy.us_east4_url = cloud_run.uri();
        config.engine_proxy.aws_us_east_1_url = Some(aws.uri());
        sqlx::query("UPDATE battlesnakes SET engine_region = 'us-east4' WHERE battlesnake_id = $1")
            .bind(s.snake_id)
            .execute(db)
            .await
            .unwrap();
        (s, cloud_run, aws)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_uses_the_snakes_pinned_backend(db: PgPool) {
        let (s, cloud_run, aws) = setup_proxied(&db).await;
        sqlx::query(
            "INSERT INTO engine_proxy_pins (battlesnake_id, backend) VALUES ($1, 'aws-us-east-1')",
        )
        .bind(s.snake_id)
        .execute(&db)
        .await
        .unwrap();

        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(run_status(&db, run_id).await, "finished");
        // The identity call, then four calls in each of the three games.
        assert_eq!(aws.received_requests().await.unwrap().len(), 13);
        assert!(cloud_run.received_requests().await.unwrap().is_empty());
        assert!(s.fake.entries().is_empty(), "nothing is called directly");
    }

    /// Only a pin with an end time is skipped (DEV-3656).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_tests_a_snake_with_an_ending_pin_on_aws(db: PgPool) {
        let (s, cloud_run, aws) = setup_proxied(&db).await;
        sqlx::query(
            "UPDATE engine_proxy_backends SET weight = 100 - weight WHERE region = 'us-east4'",
        )
        .execute(&db)
        .await
        .unwrap();
        for (ends_in_days, on_cloud_run, on_aws) in [(Some(7), 0, 13), (None, 13, 0)] {
            sqlx::query(
                "INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
                 VALUES ($1, 'cloud-run-us-east4', now() + make_interval(days => $2))
                 ON CONFLICT (battlesnake_id) DO UPDATE SET ends_at = EXCLUDED.ends_at",
            )
            .bind(s.snake_id)
            .bind(ends_in_days)
            .execute(&db)
            .await
            .unwrap();
            let (cloud_run_before, aws_before) = (
                cloud_run.received_requests().await.unwrap().len(),
                aws.received_requests().await.unwrap().len(),
            );

            let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
                .await
                .unwrap();
            execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

            assert_eq!(run_status(&db, run_id).await, "finished");
            assert_eq!(
                cloud_run.received_requests().await.unwrap().len() - cloud_run_before,
                on_cloud_run,
                "ends in {ends_in_days:?} days"
            );
            assert_eq!(
                aws.received_requests().await.unwrap().len() - aws_before,
                on_aws,
                "ends in {ends_in_days:?} days"
            );
            assert!(s.fake.entries().is_empty(), "nothing is called directly");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_marks_changed_target_error_without_traffic(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        battlesnake::update_battlesnake(
            &db,
            s.snake_id,
            s.owner,
            battlesnake::UpdateBattlesnake {
                name: "Run Snake".to_string(),
                url: "http://127.0.0.1:1/elsewhere".to_string(),
                visibility: battlesnake::Visibility::Public,
                engine_region: None,
            },
        )
        .await
        .unwrap();

        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(run_status(&db, run_id).await, "error");
        assert!(
            s.fake.entries().is_empty(),
            "no traffic to the old endpoint"
        );
        assert_eq!(count_calls(&db, run_id).await, 0);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn execute_run_persists_progressively(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let (arrived, release) = s.fake.set_gate(2);
        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();

        let state = s.state.clone();
        let task = tokio::spawn(async move { execute_run(&state, run_id, BIG_BUDGET).await });
        tokio::time::timeout(Duration::from_secs(3), arrived)
            .await
            .expect("game 2 never started")
            .unwrap();

        // Identity and game 1 are committed while game 2 is still in flight.
        let committed: Vec<(i32, i64)> = sqlx::query_as(
            "SELECT game_index, count(*) FROM snake_test_run_calls
             WHERE run_id = $1 GROUP BY game_index ORDER BY game_index",
        )
        .bind(run_id)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(committed, vec![(0, 1), (1, 4)]);
        assert_eq!(run_status(&db, run_id).await, "running");
        assert_eq!(s.fake.in_flight(), 1);
        assert_eq!(s.fake.max_in_flight(), 1);

        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("run did not finish")
            .unwrap()
            .unwrap();
        assert!(!s.fake.gate_expired());
        assert_eq!(run_status(&db, run_id).await, "finished");
        assert_eq!(count_calls(&db, run_id).await, 13);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_or_attach_attaches_while_job_in_flight(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let first = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        let second = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(job_count(&db).await, 1);

        // A zombie (running row, job gone) is replaced, never wedged.
        sqlx::query("DELETE FROM jobs WHERE name = 'RunSnakeTestJob'")
            .execute(&db)
            .await
            .unwrap();
        let third = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        assert_ne!(third, first);
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        let old: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_runs WHERE run_id = $1")
            .bind(first)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(old, 0);
        assert_eq!(job_count(&db).await, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_or_attach_replaces_finished_runs(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let first = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        sqlx::query("UPDATE snake_test_runs SET status = 'finished', finished_at = now()")
            .execute(&db)
            .await
            .unwrap();
        let second = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        assert_ne!(first, second);
        let rows: Vec<Uuid> = sqlx::query_scalar("SELECT run_id FROM snake_test_runs")
            .fetch_all(&db)
            .await
            .unwrap();
        assert_eq!(rows, vec![second]);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_or_attach_rejects_a_non_owner(db: PgPool) {
        let s = setup(db.clone(), 0).await;
        let stranger = seed_user(&db, 71009).await;
        assert!(
            start_or_attach(&s.state, s.snake_id, stranger)
                .await
                .is_err()
        );
        assert!(start_or_attach(&s.state, s.snake_id, s.owner).await.is_ok());
        assert_eq!(job_count(&db).await, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_or_attach_serializes_concurrent_posts_and_attaches(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;

        // Hold the battlesnake row lock so both starters queue behind it.
        let mut blocker = db.begin().await.unwrap();
        sqlx::query("SELECT battlesnake_id FROM battlesnakes WHERE battlesnake_id = $1 FOR UPDATE")
            .bind(s.snake_id)
            .fetch_one(&mut *blocker)
            .await
            .unwrap();

        let spawn = || {
            let state = s.state.clone();
            let (snake_id, owner) = (s.snake_id, s.owner);
            tokio::spawn(async move { start_or_attach(&state, snake_id, owner).await })
        };
        let (a, b) = (spawn(), spawn());

        // Both are genuinely waiting on the lock before it is released.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            if waiting == 2 {
                break;
            }
            if Instant::now() > deadline {
                a.abort();
                b.abort();
                panic!("starters never both blocked on the row lock (saw {waiting})");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        blocker.commit().await.unwrap();

        let (a, b) = (a.await.unwrap().unwrap(), b.await.unwrap().unwrap());
        assert_eq!(a, b);
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(job_count(&db).await, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn soft_delete_removes_the_run(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO snake_test_run_calls (run_id, game_index, seq, name, status, summary)
             VALUES ($1, 0, 0, 'GET /', 'healthy', 'x')",
        )
        .bind(run_id)
        .execute(&db)
        .await
        .unwrap();

        let outcome = battlesnake::delete_battlesnake(&db, s.snake_id, s.owner)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            battlesnake::DeleteBattlesnakeOutcome::Deleted
        ));

        for table in [
            "snake_test_runs",
            "snake_test_run_games",
            "snake_test_run_calls",
        ] {
            let rows: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(rows, 0, "{table}");
        }
        // The job treats the missing run as cancellation.
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();
        assert!(s.fake.entries().is_empty());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn nul_bytes_from_a_hostile_snake_are_escaped(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        s.fake.set_info_response("1", r"a\u0000b");
        // Game 1's turn-0 move (the first /move) answers with a raw NUL.
        s.fake.script("/move", 1, 200, Some("bad\u{0}body"));

        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(
            run_status(&db, run_id).await,
            "finished",
            "remaining games still play"
        );
        assert_eq!(count_calls(&db, run_id).await, 13);
        let summary: String = sqlx::query_scalar(
            "SELECT summary FROM snake_test_run_calls WHERE run_id = $1 AND game_index = 0",
        )
        .bind(run_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(summary.contains("\\u{0000}"), "{summary}");
        let excerpt: String = sqlx::query_scalar(
            "SELECT body_excerpt FROM snake_test_run_calls
             WHERE run_id = $1 AND body_excerpt IS NOT NULL ORDER BY game_index, seq LIMIT 1",
        )
        .bind(run_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(excerpt.contains("\\u{0000}"), "{excerpt}");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failed_move_still_completes_the_game_and_next_game_plays(db: PgPool) {
        three_ladders(&db).await;
        let s = setup(db.clone(), 0).await;
        s.fake.set_move_response(500, r#"{"move":"up"}"#);

        let run_id = start_or_attach(&s.state, s.snake_id, s.owner)
            .await
            .unwrap();
        execute_run(&s.state, run_id, BIG_BUDGET).await.unwrap();

        assert_eq!(run_status(&db, run_id).await, "finished");
        let ends = s.fake.entries().iter().filter(|e| e.path == "/end").count();
        assert_eq!(ends, 3, "RunAll plays every game to /end");
        let failed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM snake_test_run_calls
             WHERE run_id = $1 AND status = 'snake_failure'",
        )
        .bind(run_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(failed > 0);
    }
}
