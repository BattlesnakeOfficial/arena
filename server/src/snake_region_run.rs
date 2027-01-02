//! Compare regions (DEV-3693): send one board to a snake from every engine
//! region, one call at a time, and tell its owner which region answers best.
//!
//! Shares Test Snake's calling, routing and locking (`snake_test_run`,
//! `snake_health`), but has its own tables and job, so the two kinds of run
//! never replace each other. A snake has at most one run going, both kinds
//! together.
//!
//! Only the calls are stored. Everything the page says, and whether a switch
//! is allowed, is computed from them by [`outcome`], [`best`] and [`verdict`].

use cja::app_state::AppState as _;
use cja::jobs::Job as _;
use color_eyre::eyre::Context as _;
use sqlx::{PgConnection, PgPool};
use std::cmp::Reverse;
use std::str::FromStr as _;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::models::battlesnake::{self, Battlesnake, EngineRegion};
use crate::models::game_battlesnake::mark_running_games_direct;
use crate::proxy_backend::test_run_backend_in;
use crate::snake_client::ProxyClients;
use crate::snake_health::{self, HealthCallStatus, HealthCheckCall, RegionCall, RegionGame};
use crate::snake_test_run::{self, StartOutcome, TestRunStatus, clean, lock_owned_snake};
use crate::state::AppState;

/// No call starts later than this after the run began.
pub const CALL_WINDOW: Duration = Duration::from_secs(90);
/// As for the shared health clients: above the 5 s a snake gets and the
/// margin for the proxy, so those decide.
const PROXIED_TIMEOUT: Duration = Duration::from_secs(6);
/// Moves per region that count, after one warm-up.
pub const COUNTED_MOVES: usize = 5;
/// With equally many good moves, another region has to be this much faster.
const MIN_GAIN_MS: u64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
enum Step {
    Start,
    Warmup,
    Move,
    End,
}

impl Step {
    /// The persisted form (`snake_region_run_calls.step`).
    fn as_str(self) -> &'static str {
        match self {
            Step::Start => "start",
            Step::Warmup => "warmup",
            Step::Move => "move",
            Step::End => "end",
        }
    }
}

/// What a run found out about one region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionOutcome {
    /// Not called yet. Only while the run is going.
    Waiting,
    /// All counted moves were made. Times come from valid moves only.
    Measured {
        good: usize,
        typical_ms: Option<u64>,
        slowest_ms: Option<u64>,
    },
    /// Some counted moves are missing: the run is going, or ran out of time.
    Partial {
        counted: usize,
        good: usize,
        typical_ms: Option<u64>,
        slowest_ms: Option<u64>,
    },
    /// The snake gave no valid answer to either warm-up.
    Failed { reason: String },
    /// Our proxy failed, which says nothing about the snake.
    Unavailable,
}

/// What a finished run means for the snake's region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Switch {
        to: EngineRegion,
        to_ms: u64,
        /// `None` if the current region got no valid move.
        current_ms: Option<u64>,
    },
    CurrentIsFine,
    NoValidMove,
    CurrentNotMeasured,
    /// The current region failed and we can't say whether another one works.
    OthersNotMeasured,
}

/// One round's calling order: around [`EngineRegion::ALL`] from the region
/// after the previous leader, skipping regions that are out. The first one
/// leads, so the lead moves every round while two or more are left.
fn round_order(
    previous_leader: Option<EngineRegion>,
    active: &[EngineRegion],
) -> Vec<EngineRegion> {
    let skip = previous_leader
        .and_then(|leader| EngineRegion::ALL.iter().position(|r| *r == leader))
        .map_or(0, |position| position + 1);
    EngineRegion::ALL
        .into_iter()
        .cycle()
        .skip(skip)
        .take(EngineRegion::ALL.len())
        .filter(|region| active.contains(region))
        .collect()
}

/// The time of a valid move, however late.
fn valid_ms(call: &HealthCheckCall) -> Option<u64> {
    call.latency_ms
        .filter(|_| call.status == HealthCallStatus::Healthy)
}

/// A game would have used this move.
fn is_good(ms: u64) -> bool {
    i64::try_from(ms).is_ok_and(|ms| ms <= crate::engine::MOVE_TIMEOUT_MS)
}

/// The median of sorted times, rounded half up.
fn median(sorted: &[u64]) -> Option<u64> {
    let upper = *sorted.get(sorted.len() / 2)?;
    if sorted.len() % 2 == 1 {
        return Some(upper);
    }
    let lower = *sorted.get(sorted.len() / 2 - 1)?;
    Some((lower + upper).div_ceil(2))
}

/// What one region's calls amount to. First match wins.
fn outcome(warmups: &[HealthCheckCall], moves: &[HealthCheckCall], running: bool) -> RegionOutcome {
    if moves
        .iter()
        .any(|call| call.status == HealthCallStatus::ProxyFault)
    {
        return RegionOutcome::Unavailable;
    }
    let last = warmups.last();
    if last.is_some_and(|call| call.status == HealthCallStatus::Healthy) {
        let mut times: Vec<u64> = moves.iter().filter_map(valid_ms).collect();
        times.sort_unstable();
        let good = times.iter().filter(|ms| is_good(**ms)).count();
        let (typical_ms, slowest_ms) = (median(&times), times.last().copied());
        return if moves.len() == COUNTED_MOVES {
            RegionOutcome::Measured {
                good,
                typical_ms,
                slowest_ms,
            }
        } else {
            RegionOutcome::Partial {
                counted: moves.len(),
                good,
                typical_ms,
                slowest_ms,
            }
        };
    }
    if running && warmups.len() < 2 {
        return RegionOutcome::Waiting;
    }
    match last {
        Some(call) if call.status == HealthCallStatus::ProxyFault => RegionOutcome::Unavailable,
        Some(call) if warmups.len() >= 2 => RegionOutcome::Failed {
            reason: call.summary.clone(),
        },
        // Time ran out before the second try.
        _ => RegionOutcome::Partial {
            counted: 0,
            good: 0,
            typical_ms: None,
            slowest_ms: None,
        },
    }
}

/// Good moves and typical time of a fully measured region with a valid move.
fn score(outcome: &RegionOutcome) -> Option<(usize, u64)> {
    match outcome {
        RegionOutcome::Measured {
            good,
            typical_ms: Some(ms),
            ..
        } => Some((*good, *ms)),
        _ => None,
    }
}

/// The region with the most good moves, then the lowest typical time. On a
/// tie the current region wins, then the order of [`EngineRegion::ALL`].
pub fn best(
    results: &[(EngineRegion, RegionOutcome)],
    current: EngineRegion,
) -> Option<EngineRegion> {
    results
        .iter()
        .filter_map(|(region, outcome)| {
            let (good, ms) = score(outcome)?;
            Some((*region, (Reverse(good), ms, *region != current)))
        })
        .min_by_key(|(_, rank)| *rank)
        .map(|(region, _)| region)
}

/// The one rule behind the page's text and [`switch_region`].
pub fn verdict(results: &[(EngineRegion, RegionOutcome)], current: EngineRegion) -> Verdict {
    let find = |region| {
        results
            .iter()
            .find(|(r, _)| *r == region)
            .map(|(_, outcome)| outcome)
    };
    let conclusive = |outcome: &RegionOutcome| {
        matches!(
            outcome,
            RegionOutcome::Measured { .. } | RegionOutcome::Failed { .. }
        )
    };
    let Some(current_outcome) = find(current).filter(|outcome| conclusive(outcome)) else {
        return Verdict::CurrentNotMeasured;
    };
    let Some((to, (best_good, to_ms))) =
        best(results, current).and_then(|region| Some((region, score(find(region)?)?)))
    else {
        return if results.iter().all(|(_, outcome)| conclusive(outcome)) {
            Verdict::NoValidMove
        } else {
            Verdict::OthersNotMeasured
        };
    };
    let current_score = score(current_outcome);
    let worth_it = match current_score {
        None => true,
        Some((good, ms)) => best_good > good || (best_good == good && to_ms + MIN_GAIN_MS <= ms),
    };
    if to == current || !worth_it {
        return Verdict::CurrentIsFine;
    }
    Verdict::Switch {
        to,
        to_ms,
        current_ms: current_score.map(|(_, ms)| ms),
    }
}

/// The snake's comparison, if it is going. A `running` row whose job is gone
/// is a leftover, not a run.
pub(crate) async fn running_run(
    conn: &mut PgConnection,
    battlesnake_id: Uuid,
) -> cja::Result<Option<Uuid>> {
    let run_id = sqlx::query_scalar!(
        "SELECT run_id FROM snake_region_runs WHERE battlesnake_id = $1 AND status = 'running'",
        battlesnake_id
    )
    .fetch_optional(&mut *conn)
    .await
    .wrap_err("Failed to read running region comparison")?;
    match run_id {
        Some(run_id) if crate::jobs::region_comparison_job_exists(conn, run_id).await? => {
            Ok(Some(run_id))
        }
        _ => Ok(None),
    }
}

/// Start a comparison, or attach to the one already going. Starts nothing
/// while a Test Snake run is going.
///
/// The caller has already checked ownership; it is checked again under the
/// battlesnake row lock, which serializes starters of both kinds.
pub async fn start(
    state: &AppState,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<StartOutcome> {
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin region comparison transaction")?;
    let locked = lock_owned_snake(&mut tx, battlesnake_id, user_id)
        .await?
        .ok_or_else(|| color_eyre::eyre::eyre!("Battlesnake not found for region comparison"))?;

    if let Some(run_id) = running_run(&mut tx, battlesnake_id).await? {
        tx.commit()
            .await
            .wrap_err("Failed to commit region comparison attach")?;
        return Ok(StartOutcome::Run(run_id));
    }
    if snake_test_run::running_run(&mut tx, battlesnake_id)
        .await?
        .is_some()
    {
        return Ok(StartOutcome::OtherRunInProgress);
    }

    sqlx::query!(
        "DELETE FROM snake_region_runs WHERE battlesnake_id = $1",
        battlesnake_id
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to replace the previous region comparison")?;
    let run_id = Uuid::new_v4();
    sqlx::query!(
        "INSERT INTO snake_region_runs (run_id, battlesnake_id, status, tested_url, tested_region)
         VALUES ($1, $2, 'running', $3, $4)",
        run_id,
        battlesnake_id,
        locked.url,
        locked.engine_region.as_str(),
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to insert region comparison")?;
    crate::jobs::RunRegionComparisonJob { run_id }
        .enqueue_on(&mut tx, format!("snake-regions:{battlesnake_id}"), None)
        .await
        .wrap_err("Failed to enqueue region comparison job")?;
    tx.commit()
        .await
        .wrap_err("Failed to commit region comparison start")?;
    // Wake an idle worker; only valid AFTER the commit made the row visible.
    state.job_enqueued();
    tracing::info!(
        event_type = "snake_region_run",
        %run_id,
        %battlesnake_id,
        outcome = "started",
        "Started a region comparison"
    );
    Ok(StartOutcome::Run(run_id))
}

/// Why a run stops before its last call.
enum Stop {
    /// The call window is over. The run finishes with what it has.
    TimeUp,
    /// The run was replaced, its snake changed, or a Test Snake run started.
    Cancelled,
    Failed(color_eyre::eyre::Report),
}

impl From<color_eyre::eyre::Report> for Stop {
    fn from(error: color_eyre::eyre::Report) -> Self {
        Stop::Failed(error)
    }
}

/// One run's calls. They are strictly sequential: every method that calls the
/// snake takes `&mut self`.
struct Caller<'a> {
    db: &'a PgPool,
    clients: ProxyClients<'a>,
    run_id: Uuid,
    snake: Battlesnake,
    games: Vec<RegionGame>,
    deadline: Instant,
    /// Calls saved so far, which is also the next call's `seq`.
    seq: i32,
}

impl Caller<'_> {
    /// The whole comparison, at most 27 calls.
    async fn play(&mut self) -> Result<(), Stop> {
        let mut active = Vec::new();
        let mut retry = Vec::new();
        for region in EngineRegion::ALL {
            self.call(region, Step::Start).await?;
            match self.call(region, Step::Warmup).await? {
                HealthCallStatus::Healthy => active.push(region),
                _ => retry.push(region),
            }
        }
        // A sleeping server had the other regions' warm-ups to wake up.
        for region in retry {
            if self.call(region, Step::Warmup).await? == HealthCallStatus::Healthy {
                active.push(region);
            }
        }

        let mut leader = None;
        for _ in 0..COUNTED_MOVES {
            let order = round_order(leader, &active);
            if order.is_empty() {
                break;
            }
            leader = order.first().copied();
            for region in order {
                if self.call(region, Step::Move).await? == HealthCallStatus::ProxyFault {
                    active.retain(|r| *r != region);
                }
            }
        }

        for region in EngineRegion::ALL {
            self.call(region, Step::End).await?;
        }
        Ok(())
    }

    /// Check that the run may go on, make one call and save it. Holds no
    /// connection while the call is in flight.
    async fn call(&mut self, region: EngineRegion, step: Step) -> Result<HealthCallStatus, Stop> {
        if !self.may_go_on().await? {
            return Err(Stop::Cancelled);
        }
        let game = self
            .games
            .iter()
            .find(|game| game.region == region)
            .ok_or_else(|| color_eyre::eyre::eyre!("No game for region {}", region.as_str()))?;
        // After the queries, which can wait for the database, and with no
        // await before the request.
        if Instant::now() >= self.deadline {
            return Err(Stop::TimeUp);
        }
        let endpoint = match step {
            Step::Start => RegionCall::Start,
            Step::Warmup | Step::Move => RegionCall::Move,
            Step::End => RegionCall::End,
        };
        let call = snake_health::call_from_region(&self.clients, &self.snake, game, endpoint).await;
        self.save(region, step, &call).await?;
        Ok(call.status)
    }

    /// The run is still the snake's, the snake is still the one being tested,
    /// and no Test Snake run is going. The start functions rule the last one
    /// out, but the previous version's button doesn't know about comparisons
    /// during a deploy, so the comparison gives way.
    async fn may_go_on(&self) -> cja::Result<bool> {
        let mut conn = self
            .db
            .acquire()
            .await
            .wrap_err("Failed to acquire connection")?;
        let live = sqlx::query_scalar!(
            r#"SELECT EXISTS(
                SELECT 1
                FROM snake_region_runs r
                JOIN battlesnakes b ON b.battlesnake_id = r.battlesnake_id
                WHERE r.run_id = $1
                  AND r.status = 'running'
                  AND b.deleted_at IS NULL
                  AND b.url = r.tested_url
                  AND b.engine_region = r.tested_region
            ) AS "live!""#,
            self.run_id
        )
        .fetch_one(&mut *conn)
        .await
        .wrap_err("Failed to check region comparison")?;
        Ok(live
            && snake_test_run::running_run(&mut conn, self.snake.battlesnake_id)
                .await?
                .is_none())
    }

    async fn save(
        &mut self,
        region: EngineRegion,
        step: Step,
        call: &HealthCheckCall,
    ) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO snake_region_run_calls
                (run_id, seq, region, step, status, http_status, latency_ms, summary)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            self.run_id,
            self.seq,
            region.as_str(),
            step.as_str(),
            call.status.as_str(),
            call.http_status.map(i32::from),
            call.latency_ms.and_then(|ms| i64::try_from(ms).ok()),
            clean(&call.summary),
        )
        .execute(self.db)
        .await
        .wrap_err("Failed to save region call")?;
        self.seq += 1;
        Ok(())
    }
}

async fn mark_error(pool: &PgPool, run_id: Uuid) -> cja::Result<()> {
    sqlx::query!(
        "UPDATE snake_region_runs SET status = 'error', finished_at = now()
         WHERE run_id = $1 AND status = 'running'",
        run_id
    )
    .execute(pool)
    .await
    .wrap_err("Failed to mark region comparison errored")?;
    Ok(())
}

async fn mark_finished(pool: &PgPool, run_id: Uuid) -> cja::Result<()> {
    sqlx::query!(
        "UPDATE snake_region_runs SET status = 'finished', finished_at = now()
         WHERE run_id = $1 AND status = 'running'",
        run_id
    )
    .execute(pool)
    .await
    .wrap_err("Failed to finish region comparison")?;
    Ok(())
}

/// The job body. Calls the snake from every region, one call at a time, and
/// starts no call once `window` is over.
///
/// Never resumed: a second attempt marks the run as an error and calls nobody,
/// because half a comparison says nothing. An error is only returned if the
/// run couldn't be marked, so that the retry does it.
pub async fn execute_run(state: &AppState, run_id: Uuid, window: Duration) -> cja::Result<()> {
    // Before the claim, so time spent waiting for the database counts.
    let deadline = Instant::now() + window;
    if let Err(error) = claim_and_run(state, run_id, deadline).await {
        tracing::error!(
            event_type = "snake_region_run",
            %run_id,
            outcome = "error",
            error = %error,
            "Region comparison failed"
        );
        mark_error(&state.db, run_id).await?;
    }
    Ok(())
}

async fn claim_and_run(state: &AppState, run_id: Uuid, deadline: Instant) -> cja::Result<()> {
    let started = Instant::now();
    let Some(claimed) = sqlx::query!(
        "UPDATE snake_region_runs SET started_at = now()
         WHERE run_id = $1 AND status = 'running' AND started_at IS NULL
         RETURNING battlesnake_id, tested_url, tested_region",
        run_id
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to claim region comparison")?
    else {
        // Another attempt already called the snake. No effect on a run that
        // is over or gone.
        return mark_error(&state.db, run_id).await;
    };
    let battlesnake_id = claimed.battlesnake_id;
    let Some(snake) = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id).await? else {
        return Ok(());
    };
    // Every call goes to this copy of the snake, and the check before each
    // call only looks at the database. An edit that is undone in the meantime
    // would otherwise have another server measured under the tested URL.
    if snake.url != claimed.tested_url || snake.engine_region.as_str() != claimed.tested_region {
        tracing::info!(
            event_type = "snake_region_run",
            %run_id,
            %battlesnake_id,
            outcome = "cancelled",
            calls = 0,
            "Snake changed before its region comparison started"
        );
        return mark_error(&state.db, run_id).await;
    }

    // Dedicated clients that follow no redirect, or one call could become
    // many requests, some of them after the deadline. That goes for a proxied
    // call too: the proxy passes the snake's redirect on, and following it
    // would ask the proxy again or leave it for another host.
    let build_client = |timeout| {
        crate::snake_client::client_builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .wrap_err("Failed to build HTTP client for region comparison")
    };
    let direct = build_client(snake_health::HEALTH_CHECK_TIMEOUT)?;
    let proxied = build_client(PROXIED_TIMEOUT)?;
    let clients = ProxyClients {
        direct: &direct,
        east: &proxied,
        europe: &proxied,
        config: &state.config.engine_proxy,
    };
    let mut backends = Vec::with_capacity(EngineRegion::ALL.len());
    for region in EngineRegion::ALL {
        let backend = test_run_backend_in(&state.db, clients.config, &snake, region).await?;
        backends.push((region, backend));
    }
    let mut caller = Caller {
        db: &state.db,
        clients,
        run_id,
        games: snake_health::build_region_games(&snake, &backends),
        snake,
        deadline,
        seq: 0,
    };

    let outcome = match caller.play().await {
        Ok(()) => {
            mark_finished(&state.db, run_id).await?;
            "finished"
        }
        Err(Stop::TimeUp) => {
            mark_finished(&state.db, run_id).await?;
            "time_up"
        }
        Err(Stop::Cancelled) => {
            mark_error(&state.db, run_id).await?;
            "cancelled"
        }
        Err(Stop::Failed(error)) => return Err(error),
    };
    tracing::info!(
        event_type = "snake_region_run",
        %run_id,
        %battlesnake_id,
        outcome,
        calls = caller.seq,
        duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "Region comparison ended"
    );
    Ok(())
}

/// Everything the results page needs, loaded as one consistent snapshot.
pub struct RegionRunView {
    pub run_id: Uuid,
    pub status: TestRunStatus,
    pub tested_url: String,
    pub tested_region: EngineRegion,
    pub call_count: usize,
    /// In the order of [`EngineRegion::ALL`].
    pub results: Vec<(EngineRegion, RegionOutcome)>,
}

/// The snake's latest comparison, `None` if it never had one.
pub async fn load_latest(
    pool: &PgPool,
    battlesnake_id: Uuid,
) -> cja::Result<Option<RegionRunView>> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin region comparison snapshot")?;
    // Must be the first statement, so every read sees the same snapshot.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to set snapshot isolation")?;
    let view = load_view(&mut tx, battlesnake_id).await?;
    tx.commit()
        .await
        .wrap_err("Failed to close region comparison snapshot")?;
    Ok(view)
}

async fn load_view(
    conn: &mut PgConnection,
    battlesnake_id: Uuid,
) -> cja::Result<Option<RegionRunView>> {
    let Some(run) = sqlx::query!(
        r#"SELECT run_id, status AS "status: TestRunStatus", tested_url, tested_region
           FROM snake_region_runs WHERE battlesnake_id = $1"#,
        battlesnake_id
    )
    .fetch_optional(&mut *conn)
    .await
    .wrap_err("Failed to load region comparison")?
    else {
        return Ok(None);
    };
    // Nobody will finish a run without a job.
    let status = if run.status == TestRunStatus::Running
        && !crate::jobs::region_comparison_job_exists(&mut *conn, run.run_id).await?
    {
        TestRunStatus::Error
    } else {
        run.status
    };
    let rows = sqlx::query!(
        r#"SELECT region, step AS "step: Step", status AS "status: HealthCallStatus",
                  http_status, latency_ms, summary
           FROM snake_region_run_calls WHERE run_id = $1 ORDER BY seq"#,
        run.run_id
    )
    .fetch_all(conn)
    .await
    .wrap_err("Failed to load region calls")?;

    let call_count = rows.len();
    let mut calls = EngineRegion::ALL.map(|region| (region, Vec::new(), Vec::new()));
    for row in rows {
        let Some((_, warmups, moves)) = calls
            .iter_mut()
            .find(|(region, _, _)| region.as_str() == row.region)
        else {
            continue;
        };
        let call = HealthCheckCall {
            name: row.step.as_str().to_string(),
            status: row.status,
            http_status: row.http_status.and_then(|s| u16::try_from(s).ok()),
            latency_ms: row.latency_ms.and_then(|l| u64::try_from(l).ok()),
            summary: row.summary,
            body_excerpt: None,
        };
        match row.step {
            Step::Warmup => warmups.push(call),
            Step::Move => moves.push(call),
            Step::Start | Step::End => {}
        }
    }
    let running = status == TestRunStatus::Running;
    Ok(Some(RegionRunView {
        run_id: run.run_id,
        status,
        tested_url: run.tested_url,
        tested_region: EngineRegion::from_str(&run.tested_region)?,
        call_count,
        results: calls
            .into_iter()
            .map(|(region, warmups, moves)| (region, outcome(&warmups, &moves, running)))
            .collect(),
    }))
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegionSwitch {
    Switched {
        name: String,
        region: EngineRegion,
    },
    /// The latest comparison doesn't recommend that region (anymore).
    NotRecommended {
        name: String,
    },
    /// Deleted, or someone else's snake.
    NotFound,
}

/// Move the snake to the region its latest comparison recommends. Games that
/// are running keep their route.
pub async fn switch_region(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
    to: Option<EngineRegion>,
) -> cja::Result<RegionSwitch> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin region switch")?;
    let Some(snake) = lock_owned_snake(&mut tx, battlesnake_id, user_id).await? else {
        return Ok(RegionSwitch::NotFound);
    };
    let recommended = load_view(&mut tx, battlesnake_id)
        .await?
        .filter(|run| {
            run.status == TestRunStatus::Finished
                && run.tested_url == snake.url
                && run.tested_region == snake.engine_region
        })
        .and_then(|run| match verdict(&run.results, run.tested_region) {
            Verdict::Switch { to, .. } => Some(to),
            _ => None,
        });
    let Some(region) = recommended.filter(|region| to == Some(*region)) else {
        return Ok(RegionSwitch::NotRecommended { name: snake.name });
    };

    // A game from before `direct` was saved goes by the snake's region when it
    // resumes. In us-west1 we still know that it is direct.
    if snake.engine_region == EngineRegion::UsWest1 {
        mark_running_games_direct(&mut tx, battlesnake_id).await?;
    }
    sqlx::query!(
        "UPDATE battlesnakes SET engine_region = $2 WHERE battlesnake_id = $1",
        battlesnake_id,
        region.as_str()
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to switch engine region")?;
    tx.commit()
        .await
        .wrap_err("Failed to commit region switch")?;
    tracing::info!(
        event_type = "snake_region_switch",
        %battlesnake_id,
        from = snake.engine_region.as_str(),
        to = region.as_str(),
        "Owner switched engine region after a comparison"
    );
    Ok(RegionSwitch::Switched {
        name: snake.name,
        region,
    })
}

/// Fixtures shared by this module's tests and the route tests.
#[cfg(test)]
pub(crate) mod test_util {
    use super::*;

    /// One region of a seeded run.
    #[derive(Debug, Clone, Copy)]
    pub enum Seed {
        /// A good warm-up, then valid moves that took this long.
        Moves(&'static [i64]),
        /// Two warm-ups that failed for this reason.
        Failed(&'static str),
        /// Two warm-ups that our proxy lost.
        Fault,
        /// The run never got to this region.
        NotCalled,
    }

    const LOST: &str = "Engine proxy failed (HTTP 502) at aws-us-east-1";

    /// Replace the snake's comparison with one that found `seeds`, in the
    /// order of [`EngineRegion::ALL`]. It has no job.
    pub async fn seed_run(
        db: &PgPool,
        battlesnake_id: Uuid,
        status: &str,
        seeds: [Seed; 3],
    ) -> Uuid {
        sqlx::query("DELETE FROM snake_region_runs WHERE battlesnake_id = $1")
            .bind(battlesnake_id)
            .execute(db)
            .await
            .unwrap();
        let run_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO snake_region_runs (run_id, battlesnake_id, status, tested_url, tested_region)
             SELECT $1, battlesnake_id, $3, url, engine_region
             FROM battlesnakes WHERE battlesnake_id = $2",
        )
        .bind(run_id)
        .bind(battlesnake_id)
        .bind(status)
        .execute(db)
        .await
        .unwrap();

        let mut seq = 0;
        for (region, seed) in EngineRegion::ALL.into_iter().zip(seeds) {
            let calls: Vec<(&str, &str, Option<i64>, &str)> = match seed {
                Seed::Moves(times) => std::iter::once(("warmup", "healthy", Some(999), "ok"))
                    .chain(times.iter().map(|ms| ("move", "healthy", Some(*ms), "ok")))
                    .collect(),
                Seed::Failed(reason) => vec![("warmup", "snake_failure", Some(3), reason); 2],
                Seed::Fault => vec![("warmup", "proxy_fault", None, LOST); 2],
                Seed::NotCalled => Vec::new(),
            };
            for (step, call_status, latency_ms, summary) in calls {
                sqlx::query(
                    "INSERT INTO snake_region_run_calls
                        (run_id, seq, region, step, status, latency_ms, summary)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(run_id)
                .bind(seq)
                .bind(region.as_str())
                .bind(step)
                .bind(call_status)
                .bind(latency_ms)
                .bind(summary)
                .execute(db)
                .await
                .unwrap();
                seq += 1;
            }
        }
        run_id
    }

    pub async fn run_statuses(db: &PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT status FROM snake_region_runs")
            .fetch_all(db)
            .await
            .unwrap()
    }

    pub async fn region_job_count(db: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE name = 'RunRegionComparisonJob'")
            .fetch_one(db)
            .await
            .unwrap()
    }

    pub async fn engine_region(db: &PgPool, battlesnake_id: Uuid) -> String {
        sqlx::query_scalar("SELECT engine_region FROM battlesnakes WHERE battlesnake_id = $1")
            .bind(battlesnake_id)
            .fetch_one(db)
            .await
            .unwrap()
    }
}

/// The rules, without a database.
#[cfg(test)]
mod rule_tests {
    use super::EngineRegion::{EuropeWest4 as EUROPE, UsEast4 as EAST, UsWest1 as WEST};
    use super::*;

    fn call(status: HealthCallStatus, latency_ms: Option<u64>) -> HealthCheckCall {
        HealthCheckCall {
            name: "POST /move".to_string(),
            status,
            http_status: None,
            latency_ms,
            summary: format!("{status:?}"),
            body_excerpt: None,
        }
    }

    fn valid(times: &[u64]) -> Vec<HealthCheckCall> {
        times
            .iter()
            .map(|ms| call(HealthCallStatus::Healthy, Some(*ms)))
            .collect()
    }

    fn invalid(latency_ms: u64) -> HealthCheckCall {
        call(HealthCallStatus::SnakeFailure, Some(latency_ms))
    }

    fn fault() -> HealthCheckCall {
        call(HealthCallStatus::ProxyFault, None)
    }

    fn measured(good: usize, typical_ms: u64) -> RegionOutcome {
        RegionOutcome::Measured {
            good,
            typical_ms: Some(typical_ms),
            slowest_ms: Some(typical_ms + 7),
        }
    }

    fn no_valid_move() -> RegionOutcome {
        RegionOutcome::Measured {
            good: 0,
            typical_ms: None,
            slowest_ms: None,
        }
    }

    fn partial(counted: usize) -> RegionOutcome {
        RegionOutcome::Partial {
            counted,
            good: counted,
            typical_ms: (counted > 0).then_some(1),
            slowest_ms: (counted > 0).then_some(2),
        }
    }

    fn failed() -> RegionOutcome {
        RegionOutcome::Failed {
            reason: "Timed out".to_string(),
        }
    }

    /// The verdict for a snake in us-west1, with the regions in `ALL` order.
    fn judge(west: RegionOutcome, east: RegionOutcome, europe: RegionOutcome) -> Verdict {
        verdict(&[(WEST, west), (EAST, east), (EUROPE, europe)], WEST)
    }

    #[test]
    fn another_region_has_to_be_20_ms_faster() {
        for (east_ms, recommended) in [(81, false), (80, true), (79, true)] {
            let expected = if recommended {
                Verdict::Switch {
                    to: EAST,
                    to_ms: east_ms,
                    current_ms: Some(100),
                }
            } else {
                Verdict::CurrentIsFine
            };
            assert_eq!(
                judge(measured(5, 100), measured(5, east_ms), measured(5, 300)),
                expected,
                "{} ms faster",
                100 - east_ms
            );
        }
    }

    #[test]
    fn good_moves_beat_speed() {
        assert_eq!(
            judge(measured(4, 50), measured(5, 120), measured(4, 10)),
            Verdict::Switch {
                to: EAST,
                to_ms: 120,
                current_ms: Some(50)
            }
        );
        assert_eq!(
            judge(measured(5, 120), measured(4, 10), measured(3, 10)),
            Verdict::CurrentIsFine
        );
    }

    #[test]
    fn best_takes_only_fully_measured_regions() {
        let results = [
            (WEST, partial(4)),
            (EAST, RegionOutcome::Unavailable),
            (EUROPE, measured(1, 400)),
        ];
        assert_eq!(best(&results, WEST), Some(EUROPE));
        assert_eq!(best(&results[..2], WEST), None);
        assert_eq!(best(&[(WEST, no_valid_move())], WEST), None);
    }

    #[test]
    fn best_breaks_ties_for_the_current_region() {
        let results = EngineRegion::ALL.map(|region| (region, measured(5, 50)));
        for current in EngineRegion::ALL {
            assert_eq!(best(&results, current), Some(current));
            assert_eq!(verdict(&results, current), Verdict::CurrentIsFine);
        }
        let others_tie = [
            (WEST, measured(5, 90)),
            (EAST, measured(5, 50)),
            (EUROPE, measured(5, 50)),
        ];
        assert_eq!(best(&others_tie, WEST), Some(EAST));
    }

    /// Every row of the verdict table in the plan.
    #[test]
    fn a_failed_region_differs_from_an_unmeasured_one() {
        use RegionOutcome::{Unavailable, Waiting};

        // The current region is unknown, whatever the others say.
        for current in [partial(0), partial(4), Unavailable, Waiting] {
            for other in [measured(5, 10), partial(0), failed(), Unavailable] {
                assert_eq!(
                    judge(current.clone(), other.clone(), other.clone()),
                    Verdict::CurrentNotMeasured,
                    "{current:?}, {other:?}"
                );
            }
        }
        for current in [failed(), no_valid_move()] {
            for (east, europe) in [
                (failed(), failed()),
                (no_valid_move(), failed()),
                (no_valid_move(), no_valid_move()),
            ] {
                assert_eq!(
                    judge(current.clone(), east, europe),
                    Verdict::NoValidMove,
                    "{current:?}"
                );
            }
            for (east, europe) in [
                (Unavailable, Unavailable),
                (partial(3), partial(0)),
                (failed(), Unavailable),
                (partial(0), no_valid_move()),
            ] {
                assert_eq!(
                    judge(current.clone(), east, europe),
                    Verdict::OthersNotMeasured,
                    "{current:?}"
                );
            }
            for west in [failed(), Unavailable, partial(3)] {
                assert_eq!(
                    verdict(
                        &[
                            (WEST, west),
                            (EAST, current.clone()),
                            (EUROPE, measured(1, 450))
                        ],
                        EAST
                    ),
                    Verdict::Switch {
                        to: EUROPE,
                        to_ms: 450,
                        current_ms: None
                    },
                    "{current:?}"
                );
            }
        }
        // The current region works and the others are unknown.
        assert_eq!(
            judge(measured(5, 90), Unavailable, partial(4)),
            Verdict::CurrentIsFine
        );
    }

    #[test]
    fn times_come_from_valid_moves_only() {
        let warm = valid(&[900]);
        let times = |moves: &[HealthCheckCall]| match outcome(&warm, moves, false) {
            RegionOutcome::Measured {
                good,
                typical_ms,
                slowest_ms,
            } => (good, typical_ms, slowest_ms),
            other => panic!("not measured: {other:?}"),
        };
        assert_eq!(
            times(&valid(&[30, 10, 50, 20, 40])),
            (5, Some(30), Some(50))
        );
        // Four valid moves: (20 + 41) / 2 is 30.5, rounded up.
        let mut moves = valid(&[41, 10, 50, 20]);
        moves.push(invalid(1));
        assert_eq!(times(&moves), (4, Some(31), Some(50)));
        let blocked: Vec<_> = (0..5).map(|_| invalid(1)).collect();
        assert_eq!(times(&blocked), (0, None, None));
        // The game limit is 500 ms. Later answers are valid, but not good.
        assert_eq!(
            times(&valid(&[500, 500, 501, 501, 501])),
            (2, Some(501), Some(501))
        );
    }

    #[test]
    fn outcome_says_why_a_region_has_no_full_result() {
        let warm = valid(&[9]);
        let empty = RegionOutcome::Partial {
            counted: 0,
            good: 0,
            typical_ms: None,
            slowest_ms: None,
        };
        let failure = || invalid(4);
        let reason = RegionOutcome::Failed {
            reason: "SnakeFailure".to_string(),
        };
        let mut lost = valid(&[10, 11]);
        lost.push(fault());
        assert_eq!(outcome(&warm, &lost, false), RegionOutcome::Unavailable);
        assert_eq!(
            outcome(&warm, &valid(&[10, 20, 30]), false),
            RegionOutcome::Partial {
                counted: 3,
                good: 3,
                typical_ms: Some(20),
                slowest_ms: Some(30)
            }
        );
        assert_eq!(outcome(&warm, &[], true), empty);

        // (warm-ups, while running, once over)
        for (warmups, running, over) in [
            (vec![], RegionOutcome::Waiting, empty.clone()),
            (vec![failure()], RegionOutcome::Waiting, empty.clone()),
            (
                vec![fault()],
                RegionOutcome::Waiting,
                RegionOutcome::Unavailable,
            ),
            (vec![fault(), failure()], reason.clone(), reason.clone()),
            (
                vec![failure(), fault()],
                RegionOutcome::Unavailable,
                RegionOutcome::Unavailable,
            ),
        ] {
            assert_eq!(outcome(&warmups, &[], true), running);
            assert_eq!(outcome(&warmups, &[], false), over);
        }
        // The second warm-up worked.
        let second = [failure(), call(HealthCallStatus::Healthy, Some(20))];
        assert_eq!(
            outcome(&second, &valid(&[10, 10, 10, 10, 10]), false),
            RegionOutcome::Measured {
                good: 5,
                typical_ms: Some(10),
                slowest_ms: Some(10)
            }
        );
    }

    #[test]
    fn the_lead_moves_every_round() {
        let all = EngineRegion::ALL;
        assert_eq!(round_order(None, &all), [WEST, EAST, EUROPE]);
        assert_eq!(round_order(Some(WEST), &all), [EAST, EUROPE, WEST]);
        assert_eq!(round_order(Some(EAST), &all), [EUROPE, WEST, EAST]);
        assert_eq!(round_order(Some(EUROPE), &all), [WEST, EAST, EUROPE]);

        // US-West drops out in round two, which US-East led.
        let left = [EUROPE, EAST];
        assert_eq!(round_order(Some(EAST), &left), [EUROPE, EAST]);
        assert_eq!(round_order(Some(EUROPE), &left), [EAST, EUROPE]);
        // The leader itself drops out.
        assert_eq!(round_order(Some(EAST), &[WEST, EUROPE]), [EUROPE, WEST]);

        for leader in [None, Some(WEST), Some(EAST), Some(EUROPE)] {
            assert_eq!(round_order(leader, &[EAST]), [EAST]);
            assert_eq!(round_order(leader, &[]), []);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EngineRegion::{EuropeWest4 as EUROPE, UsEast4 as EAST, UsWest1 as WEST};
    use super::test_util::*;
    use super::*;
    use crate::fake_snake::{FakeProxy, FakeSnake, ProxyMode};
    use crate::snake_test_run::test_util::{job_count, seed_snake, seed_user};
    use std::collections::BTreeSet;

    /// What the two proxies say a call took.
    const EAST_MS: u64 = 31;
    const EUROPE_MS: u64 = 47;
    const INVALID_MOVE: &str = r#"{"move":"sideways"}"#;

    /// A snake in us-west1 and a working proxy for each of the other regions.
    struct Setup {
        db: PgPool,
        state: AppState,
        fake: FakeSnake,
        east: FakeProxy,
        europe: FakeProxy,
        owner: Uuid,
        snake_id: Uuid,
    }

    impl Setup {
        async fn new(db: &PgPool) -> Self {
            Self::with_delay(db, 0).await
        }

        async fn with_delay(db: &PgPool, delay_ms: u64) -> Self {
            let fake = FakeSnake::start(Duration::from_millis(delay_ms)).await;
            let east = FakeProxy::start(EAST_MS).await;
            let europe = FakeProxy::start(EUROPE_MS).await;
            let mut state = AppState::test_from_pool(db.clone());
            let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
            config.engine_proxy.token = Some("test-token".to_string());
            config.engine_proxy.us_east4_url = east.origin().to_string();
            config.engine_proxy.europe_west4_url = europe.origin().to_string();
            let owner = seed_user(db, 73001).await;
            let snake_id = seed_snake(db, owner, fake.origin()).await;
            Self {
                db: db.clone(),
                state,
                fake,
                east,
                europe,
                owner,
                snake_id,
            }
        }

        async fn start(&self) -> Uuid {
            match start(&self.state, self.snake_id, self.owner).await.unwrap() {
                StartOutcome::Run(run_id) => run_id,
                StartOutcome::OtherRunInProgress => panic!("no test run is going"),
            }
        }

        /// Run a whole comparison and return what the page would see.
        async fn run(&self) -> RegionRunView {
            let run_id = self.start().await;
            execute_run(&self.state, run_id, CALL_WINDOW).await.unwrap();
            self.view().await
        }

        async fn view(&self) -> RegionRunView {
            load_latest(&self.db, self.snake_id).await.unwrap().unwrap()
        }

        /// Run a comparison and do something while its first call is in
        /// flight, which takes `stall`.
        async fn run_interrupted<F: Future<Output = ()>>(
            &self,
            stall: Duration,
            window: Duration,
            during: F,
        ) -> Uuid {
            let before = self.fake.entries().len();
            let nth = 1 + self
                .fake
                .entries()
                .iter()
                .filter(|entry| entry.path == "/start")
                .count();
            self.fake.script_stall("/start", nth, stall);
            let run_id = self.start().await;
            let state = self.state.clone();
            let task = tokio::spawn(async move { execute_run(&state, run_id, window).await });
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.fake.in_flight() == 0 || self.fake.entries().len() == before {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the first call never arrived");
            during.await;
            tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .expect("the run never ended")
                .unwrap()
                .unwrap();
            run_id
        }

        async fn switch(&self, to: Option<EngineRegion>) -> RegionSwitch {
            switch_region(&self.db, self.snake_id, self.owner, to)
                .await
                .unwrap()
        }

        async fn sql(&self, sql: &'static str) {
            sqlx::raw_sql(sql).execute(&self.db).await.unwrap();
        }
    }

    /// The saved calls, in order: region and step.
    async fn saved(db: &PgPool) -> Vec<(String, String)> {
        sqlx::query_as("SELECT region, step FROM snake_region_run_calls ORDER BY seq")
            .fetch_all(db)
            .await
            .unwrap()
    }

    fn steps(regions: &[EngineRegion], step: &str) -> Vec<(String, String)> {
        regions
            .iter()
            .map(|region| (region.as_str().to_string(), step.to_string()))
            .collect()
    }

    /// `/start` and the first warm-up, region by region.
    fn openings() -> Vec<(String, String)> {
        EngineRegion::ALL
            .into_iter()
            .flat_map(|region| [steps(&[region], "start"), steps(&[region], "warmup")])
            .flatten()
            .collect()
    }

    fn result(view: &RegionRunView, region: EngineRegion) -> &RegionOutcome {
        &view.results.iter().find(|(r, _)| *r == region).unwrap().1
    }

    fn steady(ms: u64) -> RegionOutcome {
        RegionOutcome::Measured {
            good: COUNTED_MOVES,
            typical_ms: Some(ms),
            slowest_ms: Some(ms),
        }
    }

    fn judged(view: &RegionRunView) -> Verdict {
        verdict(&view.results, view.tested_region)
    }

    fn game_ids(fake: &FakeSnake) -> BTreeSet<String> {
        fake.entries()
            .into_iter()
            .map(|entry| entry.game_id.unwrap())
            .collect()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_run_interleaves_one_call_at_a_time(db: PgPool) {
        let s = Setup::with_delay(&db, 60).await;
        let view = s.run().await;

        let mut expected = openings();
        for round in [
            [WEST, EAST, EUROPE],
            [EAST, EUROPE, WEST],
            [EUROPE, WEST, EAST],
            [WEST, EAST, EUROPE],
            [EAST, EUROPE, WEST],
        ] {
            expected.extend(steps(&round, "move"));
        }
        expected.extend(steps(&EngineRegion::ALL, "end"));
        assert_eq!(saved(&db).await, expected);
        assert_eq!(view.call_count, 24);
        assert_eq!(view.status, TestRunStatus::Finished);
        assert_eq!(s.fake.max_in_flight(), 1);

        // The snake saw the same calls: each region has its own game, named
        // by the order of the three `/start` calls.
        let entries = s.fake.entries();
        let games: Vec<String> = entries
            .iter()
            .filter(|entry| entry.path == "/start")
            .map(|entry| entry.game_id.clone().unwrap())
            .collect();
        assert_eq!(games.iter().collect::<BTreeSet<_>>().len(), 3);
        let wire: Vec<(String, String)> = entries
            .iter()
            .map(|entry| {
                let id = entry.game_id.as_ref().unwrap();
                let region = EngineRegion::ALL[games.iter().position(|g| g == id).unwrap()];
                (region.as_str().to_string(), entry.path.clone())
            })
            .collect();
        let expected_wire: Vec<(String, String)> = expected
            .into_iter()
            .map(|(region, step)| {
                let path = match step.as_str() {
                    "start" => "/start",
                    "end" => "/end",
                    _ => "/move",
                };
                (region, path.to_string())
            })
            .collect();
        assert_eq!(wire, expected_wire);

        // Apart from the game id, every call carried the same board.
        let boards: BTreeSet<String> = entries
            .iter()
            .map(|entry| {
                let mut body = entry.body.clone().unwrap();
                body["game"]["id"] = serde_json::Value::Null;
                body.to_string()
            })
            .collect();
        assert_eq!(boards.len(), 1);
        assert_eq!(entries[0].turn, Some(0));
        assert_eq!(
            (entries[0].board_width, entries[0].snakes),
            (Some(11), Some(2))
        );

        // Proxied times are the proxy's own, below what we saw ourselves.
        assert_eq!(*result(&view, EAST), steady(EAST_MS));
        assert_eq!(*result(&view, EUROPE), steady(EUROPE_MS));
        let RegionOutcome::Measured {
            good: 5,
            typical_ms: Some(west_ms),
            ..
        } = *result(&view, WEST)
        else {
            panic!("{:?}", result(&view, WEST));
        };
        assert!(west_ms >= 60, "{west_ms}");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_warm_up_does_not_count(db: PgPool) {
        let s = Setup::new(&db).await;
        s.fake.script_stall("/move", 1, Duration::from_millis(1500));
        for (proxy, ms) in [(&s.east, EAST_MS), (&s.europe, EUROPE_MS)] {
            proxy.set_mode_from(2, ProxyMode::Forward { latency_ms: 1500 });
            proxy.set_mode_from(3, ProxyMode::Forward { latency_ms: ms });
        }

        let view = s.run().await;

        let warmups: Vec<i64> = sqlx::query_scalar(
            "SELECT latency_ms FROM snake_region_run_calls WHERE step = 'warmup' ORDER BY seq",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(warmups.len(), 3);
        assert!(warmups.iter().all(|ms| *ms >= 1500), "{warmups:?}");
        assert_eq!(*result(&view, EAST), steady(EAST_MS));
        assert_eq!(*result(&view, EUROPE), steady(EUROPE_MS));
        let RegionOutcome::Measured {
            slowest_ms: Some(west_ms),
            ..
        } = *result(&view, WEST)
        else {
            panic!("{:?}", result(&view, WEST));
        };
        assert!(west_ms < 1500, "{west_ms}");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_first_region_that_wakes_up_is_measured(db: PgPool) {
        let s = Setup::new(&db).await;
        // `/move` 1 to 3 are the warm-ups of US-West, US-East and Europe.
        s.fake.script("/move", 1, 503, None);

        let view = s.run().await;

        let calls = saved(&db).await;
        assert_eq!(calls.len(), 25);
        assert_eq!(calls[..6], openings());
        assert_eq!(calls[6..7], steps(&[WEST], "warmup"));
        assert!(matches!(
            result(&view, WEST),
            RegionOutcome::Measured { good: 5, .. }
        ));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_region_that_always_fails_says_why(db: PgPool) {
        let s = Setup::new(&db).await;
        // US-West's two warm-ups.
        s.fake.script("/move", 1, 500, None);
        s.fake.script("/move", 4, 200, Some(INVALID_MOVE));

        let view = s.run().await;

        let RegionOutcome::Failed { reason } = result(&view, WEST) else {
            panic!("{:?}", result(&view, WEST));
        };
        assert!(reason.contains("sideways"), "the last reason: {reason}");
        let calls = saved(&db).await;
        let west = |step: &str| {
            let wanted = (WEST.as_str().to_string(), step.to_string());
            calls.iter().filter(|call| **call == wanted).count()
        };
        assert_eq!((west("warmup"), west("move"), west("end")), (2, 0, 1));
        assert_eq!(
            judged(&view),
            Verdict::Switch {
                to: EAST,
                to_ms: EAST_MS,
                current_ms: None
            }
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_fast_answer_that_is_not_a_move_never_wins(db: PgPool) {
        let s = Setup::new(&db).await;
        let block_page = || ProxyMode::Reply {
            status: 403,
            body: "<h1>Sorry, you have been blocked</h1>",
            latency_ms: 2,
        };
        // US-East from its first counted move, Europe from the start.
        s.east.set_mode_from(3, block_page());
        s.europe.set_mode_from(1, block_page());

        let view = s.run().await;

        assert_eq!(
            *result(&view, EAST),
            RegionOutcome::Measured {
                good: 0,
                typical_ms: None,
                slowest_ms: None
            }
        );
        assert!(matches!(
            result(&view, EUROPE),
            RegionOutcome::Failed { reason } if reason.contains("403")
        ));
        assert_eq!(best(&view.results, EAST), Some(WEST));
        assert_eq!(judged(&view), Verdict::CurrentIsFine);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_move_over_the_game_limit_is_valid_but_not_good(db: PgPool) {
        let s = Setup::new(&db).await;
        s.east
            .set_mode_from(1, ProxyMode::Forward { latency_ms: 600 });

        let view = s.run().await;

        assert_eq!(
            *result(&view, EAST),
            RegionOutcome::Measured {
                good: 0,
                typical_ms: Some(600),
                slowest_ms: Some(600)
            }
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_broken_proxy_never_falls_back_to_a_direct_call(db: PgPool) {
        let s = Setup::new(&db).await;
        s.east.set_mode_from(1, ProxyMode::Reject);
        s.europe.set_mode_from(1, ProxyMode::Fault);

        let view = s.run().await;

        assert_eq!(*result(&view, EAST), RegionOutcome::Unavailable);
        assert_eq!(*result(&view, EUROPE), RegionOutcome::Unavailable);
        // Both were asked: `/start`, two warm-ups and `/end`.
        for proxy in [&s.east, &s.europe] {
            assert_eq!(proxy.targets(), ["/start", "/move", "/move", "/end"]);
        }
        // Only US-West's game reached the snake.
        assert_eq!(game_ids(&s.fake).len(), 1);
        assert_eq!(s.fake.entries().len(), 8);
        let times: i64 = sqlx::query_scalar(
            "SELECT count(latency_ms) FROM snake_region_run_calls WHERE region <> 'us-west1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(times, 0);
        assert_eq!(judged(&view), Verdict::CurrentIsFine);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn without_a_token_only_us_west_is_measured(db: PgPool) {
        let mut s = Setup::new(&db).await;
        std::sync::Arc::get_mut(&mut s.state.config)
            .unwrap()
            .engine_proxy
            .token = None;

        let view = s.run().await;

        assert_eq!(*result(&view, EAST), RegionOutcome::Unavailable);
        assert_eq!(*result(&view, EUROPE), RegionOutcome::Unavailable);
        assert!(matches!(
            result(&view, WEST),
            RegionOutcome::Measured { good: 5, .. }
        ));
        assert_eq!(game_ids(&s.fake).len(), 1);
        assert_eq!(s.fake.entries().len(), 8);
        assert!(s.east.targets().is_empty() && s.europe.targets().is_empty());

        // The snake fails in US-West too: we can't say that no region works.
        s.fake.set_move_response(500, "{}");
        let view = s.run().await;
        assert_eq!(view.status, TestRunStatus::Finished);
        assert_eq!(judged(&view), Verdict::OthersNotMeasured);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_snake_that_fails_everywhere_gets_twelve_calls(db: PgPool) {
        let s = Setup::new(&db).await;
        s.fake.set_move_response(500, "{}");

        let view = s.run().await;

        assert_eq!(view.status, TestRunStatus::Finished);
        let mut expected = openings();
        expected.extend(steps(&EngineRegion::ALL, "warmup"));
        expected.extend(steps(&EngineRegion::ALL, "end"));
        assert_eq!(saved(&db).await, expected);
        assert_eq!(s.fake.entries().len(), 12);
        assert_eq!(judged(&view), Verdict::NoValidMove);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_run_ends_when_the_last_region_drops_out(db: PgPool) {
        let s = Setup::new(&db).await;
        // US-West's two warm-ups, then each proxy's first counted move.
        s.fake.script("/move", 1, 500, None);
        s.fake.script("/move", 4, 500, None);
        s.east.set_mode_from(3, ProxyMode::Fault);
        s.europe.set_mode_from(3, ProxyMode::Fault);

        let view = s.run().await;

        assert_eq!(view.status, TestRunStatus::Finished);
        let mut expected = openings();
        expected.extend(steps(&[WEST], "warmup"));
        expected.extend(steps(&[EAST, EUROPE], "move"));
        expected.extend(steps(&EngineRegion::ALL, "end"));
        assert_eq!(saved(&db).await, expected);
        assert_eq!(judged(&view), Verdict::OthersNotMeasured);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_others_go_on_when_one_region_drops_out(db: PgPool) {
        let s = Setup::new(&db).await;
        // Its second counted move, which leads round two.
        s.east.set_mode_from(4, ProxyMode::Fault);

        let view = s.run().await;

        let mut expected = openings();
        for round in [
            &[WEST, EAST, EUROPE][..],
            &[EAST, EUROPE, WEST],
            &[EUROPE, WEST],
            &[WEST, EUROPE],
            &[EUROPE, WEST],
        ] {
            expected.extend(steps(round, "move"));
        }
        expected.extend(steps(&EngineRegion::ALL, "end"));
        assert_eq!(saved(&db).await, expected);
        assert_eq!(*result(&view, EAST), RegionOutcome::Unavailable);
        assert_eq!(*result(&view, EUROPE), steady(EUROPE_MS));
        assert!(matches!(
            result(&view, WEST),
            RegionOutcome::Measured { good: 5, .. }
        ));
    }

    /// Pins count as they do for Test Snake, also for a snake elsewhere.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn each_region_uses_the_backend_the_snake_would_get_there(db: PgPool) {
        let mut s = Setup::new(&db).await;
        let aws = FakeProxy::start(12).await;
        std::sync::Arc::get_mut(&mut s.state.config)
            .unwrap()
            .engine_proxy
            .aws_us_east_1_url = Some(aws.origin().to_string());
        let run = async || {
            let before = (s.east.targets().len(), aws.targets().len());
            s.run().await;
            (
                s.east.targets().len() - before.0,
                aws.targets().len() - before.1,
            )
        };
        let pin = async |backend: &str, ends_in_days: Option<i32>| {
            sqlx::query(
                "INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
                 VALUES ($1, $2, now() + make_interval(days => $3))
                 ON CONFLICT (battlesnake_id) DO UPDATE
                 SET backend = EXCLUDED.backend, ends_at = EXCLUDED.ends_at",
            )
            .bind(s.snake_id)
            .bind(backend)
            .bind(ends_in_days)
            .execute(&db)
            .await
            .unwrap();
        };

        // (Cloud Run, AWS). The seeded weights send US-East to Cloud Run.
        assert_eq!(run().await, (8, 0), "no pin");
        pin("aws-us-east-1", None).await;
        assert_eq!(run().await, (0, 8), "pinned to AWS");

        s.sql("UPDATE engine_proxy_backends SET weight = 100 - weight WHERE region = 'us-east4'")
            .await;
        pin("cloud-run-us-east4", Some(7)).await;
        assert_eq!(run().await, (0, 8), "an ending pin is skipped");
        pin("cloud-run-us-east4", None).await;
        assert_eq!(run().await, (8, 0), "a pin without an end counts");
        assert_eq!(s.europe.targets().len(), 4 * 8);
    }

    /// The tests below use shorter windows.
    #[test]
    fn a_run_calls_for_at_most_90_seconds() {
        assert_eq!(CALL_WINDOW, Duration::from_secs(90));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn redirects_respect_the_comparison_request_cap(db: PgPool) {
        use axum::{
            Router,
            http::Uri,
            response::{IntoResponse, Redirect},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let mut s = Setup::new(&db).await;
        Arc::get_mut(&mut s.state.config)
            .unwrap()
            .engine_proxy
            .token = None;
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let app = Router::new().fallback(move |uri: Uri| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                match uri.path() {
                    "/one" => Redirect::temporary("/two").into_response(),
                    "/two" => Redirect::temporary("/three").into_response(),
                    "/three" => r#"{"move":"up"}"#.into_response(),
                    _ => Redirect::temporary("/one").into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        sqlx::query("UPDATE battlesnakes SET url = $1 WHERE battlesnake_id = $2")
            .bind(url)
            .bind(s.snake_id)
            .execute(&db)
            .await
            .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let view = s.run().await;
        server.abort();
        let _ = server.await;
        assert_eq!(view.status, TestRunStatus::Finished);
        let requests = hits.load(Ordering::SeqCst);
        assert!((1..=30).contains(&requests), "{requests} requests");
    }

    /// A proxy passes the redirect on, and following it would ask that proxy
    /// for the same call again.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn no_region_follows_a_redirect(db: PgPool) {
        let s = Setup::new(&db).await;
        s.fake.redirect_to("/elsewhere");

        let view = s.run().await;

        // Per region: `/start`, two warm-ups and `/end`.
        assert_eq!(s.fake.entries().len(), 3 * 4);
        for proxy in [&s.east, &s.europe] {
            assert_eq!(proxy.targets(), ["/start", "/move", "/move", "/end"]);
        }
        for (region, outcome) in &view.results {
            let RegionOutcome::Failed { reason } = outcome else {
                panic!("{region:?}: {outcome:?}");
            };
            assert!(reason.contains("redirects (HTTP 307)"), "{reason}");
        }
        assert_eq!(judged(&view), Verdict::NoValidMove);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn no_call_starts_after_the_window(db: PgPool) {
        let s = Setup::new(&db).await;
        s.run_interrupted(Duration::from_secs(3), Duration::from_secs(2), async {})
            .await;

        let view = s.view().await;
        assert_eq!(s.fake.entries().len(), 1);
        assert_eq!(view.status, TestRunStatus::Finished);
        for (region, outcome) in &view.results {
            assert!(
                matches!(outcome, RegionOutcome::Partial { counted: 0, .. }),
                "{region:?}: {outcome:?}"
            );
        }
        assert_eq!(judged(&view), Verdict::CurrentNotMeasured);
        assert!(matches!(
            s.switch(Some(EAST)).await,
            RegionSwitch::NotRecommended { .. }
        ));
    }

    /// The clock is read after the queries: a runner that reads it before them
    /// sends a second call here.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn waiting_for_the_database_uses_up_the_window(db: PgPool) {
        let s = Setup::new(&db).await;
        let began = Instant::now();
        s.run_interrupted(Duration::from_secs(1), Duration::from_secs(3), async {
            let mut blocker = db.begin().await.unwrap();
            sqlx::query("LOCK TABLE battlesnakes IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *blocker)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(4).saturating_sub(began.elapsed())).await;
            blocker.commit().await.unwrap();
        })
        .await;

        assert_eq!(s.fake.entries().len(), 1);
        let view = s.view().await;
        assert_eq!(view.status, TestRunStatus::Finished);
        assert_eq!(view.call_count, 1, "the call in flight is kept");
    }

    /// During a deploy, the previous version starts a Test Snake run without
    /// looking for a comparison.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_run_gives_way_to_a_test_snake_run(db: PgPool) {
        let s = Setup::new(&db).await;
        let second = Duration::from_secs(1);
        let test_run = Uuid::new_v4();
        let insert_test_run = async || {
            sqlx::query(
                "INSERT INTO snake_test_runs
                    (run_id, battlesnake_id, status, tested_url, tested_region)
                 VALUES ($1, $2, 'running', $3, 'us-west1')",
            )
            .bind(test_run)
            .bind(s.snake_id)
            .bind(s.fake.origin())
            .execute(&db)
            .await
            .unwrap();
        };
        s.run_interrupted(second, CALL_WINDOW, async {
            insert_test_run().await;
            let mut conn = db.acquire().await.unwrap();
            crate::jobs::RunSnakeTestJob { run_id: test_run }
                .enqueue_on(&mut conn, "previous-version".to_string(), None)
                .await
                .unwrap();
        })
        .await;
        assert_eq!(run_statuses(&db).await, ["error"]);
        assert_eq!(s.fake.entries().len(), 1);

        // A leftover row without a job doesn't stop a run.
        s.sql("DELETE FROM jobs; DELETE FROM snake_test_runs").await;
        s.run_interrupted(second, CALL_WINDOW, insert_test_run())
            .await;
        assert_eq!(run_statuses(&db).await, ["finished"]);
        assert_eq!(s.fake.entries().len(), 1 + 24);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_second_attempt_calls_nobody(db: PgPool) {
        let s = Setup::new(&db).await;
        let run_id = s.start().await;
        // The first attempt's worker died.
        s.sql("UPDATE snake_region_runs SET started_at = now()")
            .await;
        execute_run(&s.state, run_id, CALL_WINDOW).await.unwrap();
        assert_eq!(run_statuses(&db).await, ["error"]);
        assert!(s.fake.entries().is_empty());

        // An attempt on a finished or unknown run changes nothing.
        s.run().await;
        let calls = s.fake.entries().len();
        assert_eq!(calls, 24);
        let run_id = s.view().await.run_id;
        execute_run(&s.state, run_id, CALL_WINDOW).await.unwrap();
        execute_run(&s.state, Uuid::new_v4(), CALL_WINDOW)
            .await
            .unwrap();
        assert_eq!(run_statuses(&db).await, ["finished"]);
        assert_eq!(s.fake.entries().len(), calls);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_changed_snake_stops_the_run(db: PgPool) {
        let s = Setup::new(&db).await;
        for (i, change) in [
            "UPDATE battlesnakes SET url = url || '/elsewhere'",
            "UPDATE battlesnakes SET engine_region = 'us-east4'",
            "UPDATE battlesnakes SET deleted_at = now()",
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query("UPDATE battlesnakes SET url = $1, engine_region = 'us-west1'")
                .bind(s.fake.origin())
                .execute(&db)
                .await
                .unwrap();
            s.run_interrupted(Duration::from_millis(500), CALL_WINDOW, s.sql(change))
                .await;
            assert_eq!(run_statuses(&db).await, ["error"], "{change}");
            assert_eq!(s.fake.entries().len(), i + 1, "{change}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_temporary_url_cannot_supply_the_original_urls_measurements(db: PgPool) {
        let s = Setup::new(&db).await;
        let run_id = s.start().await;
        let other = FakeSnake::start(Duration::ZERO).await;
        sqlx::query("UPDATE battlesnakes SET url = $1 WHERE battlesnake_id = $2")
            .bind(other.origin())
            .bind(s.snake_id)
            .execute(&db)
            .await
            .unwrap();

        // Holds a worker that loaded the other URL at the proxy routing. One
        // that rejects it right away ends early.
        let mut gate = db.begin().await.unwrap();
        sqlx::query("LOCK TABLE engine_proxy_backends IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *gate)
            .await
            .unwrap();
        let run = execute_run(&s.state, run_id, CALL_WINDOW);
        tokio::pin!(run);
        let early = tokio::select! {
            result = &mut run => Some(result),
            () = async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT FROM pg_locks
                         WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
                           AND relation = 'engine_proxy_backends'::regclass AND NOT granted)",
                    )
                    .fetch_one(&mut *gate)
                    .await
                    .unwrap();
                    if waiting {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => None,
            () = tokio::time::sleep(Duration::from_secs(10)) => panic!("worker stalled"),
        };
        sqlx::query("UPDATE battlesnakes SET url = $1 WHERE battlesnake_id = $2")
            .bind(s.fake.origin())
            .bind(s.snake_id)
            .execute(&mut *gate)
            .await
            .unwrap();
        gate.commit().await.unwrap();
        match early {
            Some(result) => result.unwrap(),
            None => run.await.unwrap(),
        }
        assert!(other.entries().is_empty());
        assert_eq!(s.view().await.status, TestRunStatus::Error);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_snake_has_one_run_of_either_kind(db: PgPool) {
        let s = Setup::new(&db).await;
        let start_test =
            async || snake_test_run::start_or_attach(&s.state, s.snake_id, s.owner).await;
        let test_runs = async || -> i64 {
            sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
                .fetch_one(&db)
                .await
                .unwrap()
        };

        let run_id = s.start().await;
        assert_eq!(s.start().await, run_id, "a second press attaches");
        assert_eq!(region_job_count(&db).await, 1);
        assert_eq!(
            start_test().await.unwrap(),
            StartOutcome::OtherRunInProgress
        );
        assert_eq!((test_runs().await, job_count(&db).await), (0, 0));

        // A leftover without a job blocks nobody and is shown as an error.
        s.sql("DELETE FROM jobs").await;
        assert_eq!(s.view().await.status, TestRunStatus::Error);
        assert!(matches!(start_test().await.unwrap(), StartOutcome::Run(_)));
        assert_eq!((test_runs().await, job_count(&db).await), (1, 1));
        assert_eq!(
            start(&s.state, s.snake_id, s.owner).await.unwrap(),
            StartOutcome::OtherRunInProgress
        );
        assert_eq!(region_job_count(&db).await, 0);
        assert_eq!(s.view().await.run_id, run_id, "the old row is still there");

        // Once the test run is over, a comparison replaces the old one.
        s.sql("UPDATE snake_test_runs SET status = 'finished'")
            .await;
        assert_ne!(s.start().await, run_id);
        assert_eq!(run_statuses(&db).await, ["running"]);
        assert_eq!(test_runs().await, 1, "the test results stay");

        let stranger = seed_user(&db, 73002).await;
        assert!(start(&s.state, s.snake_id, stranger).await.is_err());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn only_one_of_two_concurrent_starts_wins(db: PgPool) {
        let s = Setup::new(&db).await;
        // Hold the row lock until both starters wait for it.
        let mut blocker = db.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM battlesnakes WHERE battlesnake_id = $1 FOR UPDATE")
            .bind(s.snake_id)
            .execute(&mut *blocker)
            .await
            .unwrap();
        let release = async {
            tokio::time::timeout(Duration::from_secs(5), async {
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
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the starters never both waited for the lock");
            blocker.commit().await.unwrap();
        };
        let (comparison, test, ()) = tokio::join!(
            start(&s.state, s.snake_id, s.owner),
            snake_test_run::start_or_attach(&s.state, s.snake_id, s.owner),
            release
        );

        let outcomes = [comparison.unwrap(), test.unwrap()];
        let refused = outcomes
            .iter()
            .filter(|outcome| **outcome == StartOutcome::OtherRunInProgress)
            .count();
        assert_eq!(refused, 1, "{outcomes:?}");
        let runs: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM snake_region_runs) + (SELECT count(*) FROM snake_test_runs)",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(region_job_count(&db).await + job_count(&db).await, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleting_the_snake_removes_its_comparison(db: PgPool) {
        let s = Setup::new(&db).await;
        s.run().await;
        assert_eq!(saved(&db).await.len(), 24);

        battlesnake::delete_battlesnake(&db, s.snake_id, s.owner)
            .await
            .unwrap();

        assert!(run_statuses(&db).await.is_empty());
        assert!(saved(&db).await.is_empty());
        assert!(load_latest(&db, s.snake_id).await.unwrap().is_none());
    }

    const FAST: Seed = Seed::Moves(&[10, 10, 10, 10, 10]);
    const SLOW: Seed = Seed::Moves(&[90, 90, 90, 90, 90]);

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_owner_can_switch_to_the_recommended_region(db: PgPool) {
        let s = Setup::new(&db).await;
        let other = seed_snake(&db, s.owner, s.fake.origin()).await;
        seed_run(&db, s.snake_id, "finished", [SLOW, FAST, SLOW]).await;

        assert!(matches!(
            s.switch(Some(EAST)).await,
            RegionSwitch::Switched { region: EAST, .. }
        ));
        assert_eq!(engine_region(&db, s.snake_id).await, "us-east4");
        assert_eq!(engine_region(&db, other).await, "us-west1");
        // The result is about the old region now.
        assert!(matches!(
            s.switch(Some(EAST)).await,
            RegionSwitch::NotRecommended { .. }
        ));
        assert_eq!(engine_region(&db, s.snake_id).await, "us-east4");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn any_other_switch_changes_nothing(db: PgPool) {
        let s = Setup::new(&db).await;
        let refused = async |to: Option<EngineRegion>, why: &str| {
            assert!(
                matches!(s.switch(to).await, RegionSwitch::NotRecommended { .. }),
                "{why}"
            );
            assert_eq!(engine_region(&db, s.snake_id).await, "us-west1", "{why}");
        };
        refused(Some(EAST), "no run").await;

        for status in ["running", "error"] {
            seed_run(&db, s.snake_id, status, [SLOW, FAST, SLOW]).await;
            refused(Some(EAST), status).await;
        }
        for (why, seeds) in [
            ("current is fine", [FAST, FAST, SLOW]),
            ("current not measured", [Seed::NotCalled, FAST, FAST]),
            (
                "others not measured",
                [Seed::Failed("x"), Seed::Fault, Seed::NotCalled],
            ),
            ("no valid move", [Seed::Failed("x"); 3]),
        ] {
            seed_run(&db, s.snake_id, "finished", seeds).await;
            refused(Some(EAST), why).await;
        }

        seed_run(&db, s.snake_id, "finished", [SLOW, FAST, SLOW]).await;
        refused(Some(EUROPE), "not the recommended one").await;
        refused(Some(WEST), "the current one").await;
        refused(None, "not a region").await;
        let stranger = seed_user(&db, 73002).await;
        assert_eq!(
            switch_region(&db, s.snake_id, stranger, Some(EAST))
                .await
                .unwrap(),
            RegionSwitch::NotFound
        );
        assert_eq!(engine_region(&db, s.snake_id).await, "us-west1");

        s.sql("UPDATE battlesnakes SET url = url || '/new'").await;
        refused(Some(EAST), "changed URL").await;
        seed_run(&db, s.snake_id, "finished", [SLOW, FAST, SLOW]).await;
        s.sql("UPDATE battlesnakes SET engine_region = 'europe-west4'")
            .await;
        assert!(matches!(
            s.switch(Some(EAST)).await,
            RegionSwitch::NotRecommended { .. }
        ));
        assert_eq!(engine_region(&db, s.snake_id).await, "europe-west4");
    }

    /// A game with one snake, by its own id or only through a ladder entry.
    async fn add_game(
        db: &PgPool,
        status: &str,
        (battlesnake_id, entry_id): (Option<Uuid>, Option<Uuid>),
        backend: Option<&str>,
    ) -> Uuid {
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'Standard', $1) RETURNING game_id",
        )
        .bind(status)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query_scalar(
            "INSERT INTO game_battlesnakes
                (game_id, battlesnake_id, leaderboard_entry_id, engine_proxy_backend)
             VALUES ($1, $2, $3, $4) RETURNING game_battlesnake_id",
        )
        .bind(game_id)
        .bind(battlesnake_id)
        .bind(entry_id)
        .bind(backend)
        .fetch_one(db)
        .await
        .unwrap()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_switch_from_us_west_keeps_running_games_direct(db: PgPool) {
        let s = Setup::new(&db).await;
        let rival = seed_snake(&db, s.owner, s.fake.origin()).await;
        let entry: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
             SELECT leaderboard_id, season_id, $1 FROM leaderboard_seasons LIMIT 1
             RETURNING leaderboard_entry_id",
        )
        .bind(s.snake_id)
        .fetch_one(&db)
        .await
        .unwrap();
        let (own, ladder) = ((Some(s.snake_id), None), (None, Some(entry)));
        let aws = Some("aws-us-east-1");
        let games = [
            (add_game(&db, "running", own, None).await, Some("direct")),
            (add_game(&db, "running", ladder, None).await, Some("direct")),
            (add_game(&db, "running", own, aws).await, aws),
            (add_game(&db, "finished", own, None).await, None),
            (add_game(&db, "waiting", ladder, None).await, None),
            (
                add_game(&db, "running", (Some(rival), None), None).await,
                None,
            ),
        ];
        let backend = async |row: Uuid| -> Option<String> {
            sqlx::query_scalar(
                "SELECT engine_proxy_backend FROM game_battlesnakes WHERE game_battlesnake_id = $1",
            )
            .bind(row)
            .fetch_one(&db)
            .await
            .unwrap()
        };

        seed_run(&db, s.snake_id, "finished", [SLOW, FAST, SLOW]).await;
        s.switch(Some(EAST)).await;
        for (i, (row, expected)) in games.iter().enumerate() {
            assert_eq!(backend(*row).await.as_deref(), *expected, "game {i}");
        }

        // From US-East, NULL could be anything.
        let unknown = add_game(&db, "running", own, None).await;
        seed_run(&db, s.snake_id, "finished", [SLOW, SLOW, FAST]).await;
        assert!(matches!(
            s.switch(Some(EUROPE)).await,
            RegionSwitch::Switched { region: EUROPE, .. }
        ));
        assert_eq!(backend(unknown).await, None);
    }

    /// Saving a turn locks the roster row through its foreign key, but doesn't
    /// write the backend, so a switch must not skip that game.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_switch_marks_a_running_game_that_is_saving_a_turn(db: PgPool) {
        let s = Setup::new(&db).await;
        let row = add_game(&db, "running", (Some(s.snake_id), None), None).await;
        seed_run(&db, s.snake_id, "finished", [SLOW, FAST, SLOW]).await;

        // What `persist_turn` holds between its first move and its commit.
        let mut turn = db.begin().await.unwrap();
        sqlx::query(
            "WITH t AS (
                 INSERT INTO turns (game_id, turn_number)
                 SELECT game_id, 1 FROM game_battlesnakes WHERE game_battlesnake_id = $1
                 RETURNING turn_id
             )
             INSERT INTO snake_turns (turn_id, game_battlesnake_id, direction)
             SELECT turn_id, $1, 'up' FROM t",
        )
        .bind(row)
        .execute(&mut *turn)
        .await
        .unwrap();

        let switched = tokio::time::timeout(Duration::from_secs(5), s.switch(Some(EAST)))
            .await
            .expect("the switch must not wait for the game");
        assert!(matches!(
            switched,
            RegionSwitch::Switched { region: EAST, .. }
        ));
        turn.commit().await.unwrap();

        let saved: Option<String> = sqlx::query_scalar(
            "SELECT engine_proxy_backend FROM game_battlesnakes WHERE game_battlesnake_id = $1",
        )
        .bind(row)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(saved.as_deref(), Some("direct"));
    }
}
