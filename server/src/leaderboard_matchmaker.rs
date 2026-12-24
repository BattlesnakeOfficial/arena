use color_eyre::eyre::Context as _;
use std::str::FromStr;
use uuid::Uuid;

use crate::{
    jobs::GameRunnerJob,
    models::{
        game::{self, GameBoardSize, GameType},
        leaderboard::{self, Leaderboard, MIN_MATCH_SIZE, MatchmakingEntry},
        leaderboard_season,
    },
    state::AppState,
};

use crate::cron::{LADDER_ROUND_SCHEDULER_TICK_SECS, MATCHMAKER_INTERVAL_SECS};
use chrono::{DateTime, TimeDelta, Utc};
use color_eyre::eyre::ensure;
use std::time::Duration;

const LEGACY_PAUSE_TTL_SECS: u64 = 1200;
const LEGACY_PAUSE_RENEW_BELOW_SECS: u64 = 900;
const LADDER_ROUND_ACTIVATION_SETTLE_SECS: u64 = 120;
/// cja 7fecf45 registry.rs `claim_due` sets `statement_timeout` to 5s for a legacy
/// claim: a claim can snapshot just before a renewal commits and still evaluate
/// the old expiry up to 5s later, so renewal confirms only with more than this left.
const LEGACY_CLAIM_STATEMENT_TIMEOUT_SECS: u64 = 5;
const _: () = assert!(
    LEGACY_PAUSE_RENEW_BELOW_SECS
        >= MATCHMAKER_INTERVAL_SECS + 2 * LADDER_ROUND_SCHEDULER_TICK_SECS
);
const _: () = assert!(LEGACY_PAUSE_TTL_SECS > LEGACY_PAUSE_RENEW_BELOW_SECS);

type Time = DateTime<Utc>;
type Member = (Uuid, Option<Time>);
#[derive(sqlx::FromRow, Clone)]
struct Rotation {
    generation: i64,
    cursor_id: Option<Uuid>,
    visited_at: Option<Time>,
    activated: bool,
    drained_at: Option<Time>,
    pause_until: Option<Time>,
    renewal_from: Option<Time>,
    matching: bool,
    operator: bool,
    legacy: bool,
    now: Time,
}

impl Rotation {
    fn due(&self, active: &[Member]) -> Option<Uuid> {
        let barrier = self.drained_at?;
        let now = self.now;
        if self.operator
            || self.legacy
            || !self.matching
            || self.renewal_from.is_some()
            || self.pause_until? < now + TimeDelta::seconds(MATCHMAKER_INTERVAL_SECS as i64)
            || now < barrier
        {
            return None;
        }
        let first = active.first()?;
        let &(id, last) = active
            .iter()
            .find(|(id, _)| Some(*id) > self.cursor_id)
            .unwrap_or(first);
        let interval = MATCHMAKER_INTERVAL_SECS as i64 * 1000;
        let n = active.len() as i64;
        let step = (interval / n - 8000.min(interval / (4 * n))).max(1);
        if self
            .visited_at
            .is_some_and(|t| now - t < TimeDelta::milliseconds(step))
            || last.is_some_and(|t| now - t < TimeDelta::milliseconds(interval))
        {
            return None;
        }
        Some(id)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Wait,
    RenewPause,
    ConfirmRenewal,
    Fence,
    Drain,
    Release,
    Released,
    Relapse,
}
fn cutover_action(s: &Rotation, uptime: Duration) -> Action {
    use Action::*;
    if s.operator {
        return Wait;
    }
    if !s.activated
        && s.pause_until.is_none()
        && uptime.as_secs() < LADDER_ROUND_ACTIVATION_SETTLE_SECS
    {
        return Wait;
    }
    if !s.matching || s.pause_until.is_none_or(|p| p <= s.now) {
        return if s.activated { Relapse } else { RenewPause };
    }
    if let Some(previous_expiry) = s.renewal_from {
        return if previous_expiry - s.now
            > TimeDelta::seconds(LEGACY_CLAIM_STATEMENT_TIMEOUT_SECS as i64)
        {
            ConfirmRenewal
        } else {
            Relapse
        };
    }
    if s.pause_until
        .is_some_and(|p| p - s.now < TimeDelta::seconds(LEGACY_PAUSE_RENEW_BELOW_SECS as i64))
    {
        return RenewPause;
    }
    if !s.activated {
        return Fence;
    }
    if s.legacy {
        return Drain;
    }
    if s.drained_at.is_none() {
        Release
    } else {
        Released
    }
}

// Never decode operator-provided timestamps (including infinity).
async fn rotation(db: &mut sqlx::PgConnection) -> cja::Result<Rotation> {
    Ok(sqlx::query_as("WITH stamp AS (SELECT clock_timestamp() AS now)
 SELECT generation,cursor_id,visited_at,activated_at IS NOT NULL AS activated,drained_at,pause_until,renewal_from,
 COALESCE(p.paused_until=r.pause_until,false) AS matching,
 COALESCE(p.paused_until>stamp.now AND p.paused_until>COALESCE(r.pause_until,'-infinity'),false) AS operator,
 EXISTS(SELECT FROM jobs WHERE name='LeaderboardMatchmakerJob') AS legacy,stamp.now
 FROM leaderboard_rotation r CROSS JOIN stamp LEFT JOIN cron_pauses p ON p.name='LeaderboardMatchmakerJob' WHERE singleton").fetch_one(db).await?)
}

#[derive(PartialEq, Eq, Debug)]
pub enum CutoverPhase {
    Waiting,
    Busy,
    Released,
}
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Point {
    Paused,
    Fenced,
    Claimed,
    Linked,
    RolledBack,
}
async fn noop(_: Point) -> cja::Result<()> {
    Ok(())
}

pub async fn advance_cutover(app: &AppState, uptime: Duration) -> cja::Result<CutoverPhase> {
    advance_with(app, uptime, &noop).await
}

async fn advance_with<F: std::future::Future<Output = cja::Result<()>>>(
    app: &AppState,
    uptime: Duration,
    hook: &impl Fn(Point) -> F,
) -> cja::Result<CutoverPhase> {
    use Action::*;
    // Each write commits separately. In particular the fence must see a
    // committed pause before it waits for legacy ACCESS SHARE holders.
    loop {
        let mut tx = app.db.begin().await?;
        match cutover_action(&rotation(&mut tx).await?, uptime) {
            Wait => return Ok(CutoverPhase::Waiting),
            Drain => {
                tracing::debug!("Draining legacy matchmaker jobs");
                return Ok(CutoverPhase::Waiting);
            }
            Released => return Ok(CutoverPhase::Released),
            _ => {}
        }
        if let Err(e) = sqlx::query(
            "SELECT singleton FROM leaderboard_rotation WHERE singleton FOR UPDATE NOWAIT",
        )
        .fetch_one(&mut *tx)
        .await
        {
            if e.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03") {
                tx.rollback().await?;
                tracing::debug!("Leaderboard rotation busy");
                return Ok(CutoverPhase::Busy);
            }
            return Err(e.into());
        }
        let state = rotation(&mut tx).await?;
        let action = cutover_action(&state, uptime);
        match action {
            RenewPause if state.activated => {
                // A legacy claim can read the old expiry while this UPDATE
                // waits or commits. Keep admission closed until a later
                // transaction observes the renewal before that expiry.
                let until: Option<Time> = sqlx::query_scalar(
                    "UPDATE cron_pauses SET paused_until=clock_timestamp()+make_interval(secs=>$1)
                     WHERE name='LeaderboardMatchmakerJob' AND paused_until=$2
                     RETURNING paused_until",
                )
                .bind(LEGACY_PAUSE_TTL_SECS as f64)
                .bind(state.pause_until)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(until) = until else {
                    // Changed or removed by an operator. Re-evaluate next tick.
                    return Ok(CutoverPhase::Waiting);
                };
                sqlx::query(
                    "UPDATE leaderboard_rotation SET renewal_from=pause_until, pause_until=$1",
                )
                .bind(until)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                tracing::info!(%until, "Legacy matchmaker pause renewed pending confirmation");
                hook(Point::Paused).await?;
            }
            ConfirmRenewal => {
                sqlx::query("UPDATE leaderboard_rotation SET renewal_from=NULL")
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            RenewPause | Relapse => {
                let until:Option<Time>=sqlx::query_scalar("INSERT INTO cron_pauses(name,paused_until)
 VALUES ('LeaderboardMatchmakerJob',clock_timestamp()+make_interval(secs=>$1))
 ON CONFLICT(name) DO UPDATE SET paused_until=EXCLUDED.paused_until
 WHERE cron_pauses.paused_until<=GREATEST(clock_timestamp(),COALESCE($2::timestamptz,'-infinity')) RETURNING paused_until")
 .bind(LEGACY_PAUSE_TTL_SECS as f64).bind(state.pause_until).fetch_optional(&mut *tx).await?;
                let Some(until) = until else {
                    return Ok(CutoverPhase::Waiting);
                };
                sqlx::query(
                    "UPDATE leaderboard_rotation SET pause_until=$1, renewal_from=NULL,
                             activated_at=NULL, drained_at=NULL",
                )
                .bind(until)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                tracing::info!(%until,?action,"Legacy matchmaker pause written");
                hook(Point::Paused).await?;
            }
            Fence => {
                sqlx::query("SET LOCAL lock_timeout='3s'")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("LOCK TABLE cron_pauses IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE leaderboard_rotation SET activated_at=clock_timestamp(),drained_at=NULL").execute(&mut *tx).await?;
                tx.commit().await?;
                tracing::info!("Legacy matchmaker fenced");
                hook(Point::Fenced).await?;
            }
            Release => {
                tracing::info!("Legacy matchmaker drained");
                // One index probe per season via leaderboard_games_season_created_idx.
                let seeds=sqlx::query("UPDATE leaderboards l SET matchmaker_last_round_at=GREATEST(l.matchmaker_last_round_at,s.last)
 FROM (SELECT ls.leaderboard_id,MAX(g.created_at) AS last FROM leaderboard_seasons ls
 CROSS JOIN LATERAL (SELECT created_at FROM leaderboard_games WHERE season_id=ls.season_id ORDER BY created_at DESC LIMIT 1) g
 WHERE g.created_at>=clock_timestamp()-make_interval(secs=>$1) GROUP BY ls.leaderboard_id) s
 WHERE l.leaderboard_id=s.leaderboard_id").bind(MATCHMAKER_INTERVAL_SECS as f64).execute(&mut *tx).await?.rows_affected();
                sqlx::query("UPDATE leaderboard_rotation SET drained_at=clock_timestamp()")
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                tracing::info!(seeds, "Leaderboard rotation released");
            }
            _ => return Ok(CutoverPhase::Waiting),
        }
    }
}

async fn members(db: &mut sqlx::PgConnection) -> cja::Result<Vec<Member>> {
    Ok(sqlx::query_as("SELECT leaderboard_id,matchmaker_last_round_at FROM leaderboards WHERE disabled_at IS NULL ORDER BY leaderboard_id").fetch_all(db).await?)
}
pub async fn schedule_due_rounds(app: &AppState, uptime: Duration) -> cja::Result<()> {
    if advance_cutover(app, uptime).await? != CutoverPhase::Released {
        return Ok(());
    }
    let mut db = app.db.acquire().await?;
    let active = members(&mut db).await?;
    let state = rotation(&mut db).await?;
    drop(db);
    let generation = state.generation;
    if let Some(id) = state.due(&active)
        && !crate::jobs::round_job_exists(&app.db, generation).await?
    {
        cja::jobs::Job::enqueue(
            crate::jobs::LeaderboardRoundJob { generation },
            app.clone(),
            format!("Leaderboard rotation {generation}"),
            None,
        )
        .await?;
        tracing::info!(generation,leaderboard_id=%id,"Enqueued leaderboard round");
    }
    Ok(())
}

async fn lock_rotation(app: &AppState) -> cja::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = app.db.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='5s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT singleton FROM leaderboard_rotation WHERE singleton FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    Ok(tx)
}

async fn visit(
    db: &mut sqlx::PgConnection,
    generation: i64,
    id: Uuid,
    start: Option<Time>,
) -> cja::Result<()> {
    let updated=sqlx::query("UPDATE leaderboard_rotation SET generation=generation+1,cursor_id=$1,visited_at=COALESCE($2,clock_timestamp()) WHERE generation=$3").bind(id).bind(start).bind(generation).execute(db).await?;
    ensure!(updated.rows_affected() == 1, "Lost leaderboard generation");
    Ok(())
}
async fn record_failed_visit(app: &AppState, generation: i64, id: Uuid) -> cja::Result<()> {
    let mut tx = lock_rotation(app).await?;
    if rotation(&mut tx).await?.generation == generation {
        visit(&mut tx, generation, id, None).await?;
        tx.commit().await?;
    }
    Ok(())
}

pub async fn run_scheduled_round(app: &AppState, generation: i64) -> cja::Result<()> {
    run_with(app, generation, &noop).await
}

async fn run_with<F: std::future::Future<Output = cja::Result<()>>>(
    app: &AppState,
    generation: i64,
    hook: &impl Fn(Point) -> F,
) -> cja::Result<()> {
    let mut tx = lock_rotation(app).await?;
    let active = members(&mut tx).await?;
    let state = rotation(&mut tx).await?;
    if state.generation != generation {
        return Ok(());
    }
    let Some(id) = state.due(&active) else {
        return Ok(());
    };
    let Some(lb) = leaderboard::get_leaderboard_by_id(&app.db, id).await? else {
        return Ok(());
    };
    if sqlx::query("SELECT leaderboard_id FROM leaderboards WHERE leaderboard_id=$1 AND disabled_at IS NULL FOR SHARE").bind(id).fetch_optional(&mut *tx).await?.is_none(){return Ok(())}
    let active = members(&mut tx).await?;
    let admission = rotation(&mut tx).await?;
    if admission.due(&active) != Some(id) {
        return Ok(());
    }
    let start = admission.now;
    visit(&mut tx, generation, id, Some(start)).await?;
    let result = async {
        hook(Point::Claimed).await?;
        round_core(app, &lb, &mut tx, |games| async { Ok(games) }, hook).await
    }
    .await;
    match result {
        Err(error) => {
            tracing::error!(leaderboard_id=%id,generation,?error,"Leaderboard round failed");
            tx.rollback().await?;
            hook(Point::RolledBack).await?;
            record_failed_visit(app, generation, id).await?;
        }
        Ok(Outcome::Skipped(reason)) => {
            tx.commit().await?;
            tracing::info!(leaderboard_id=%id,generation,reason,"Leaderboard round skipped");
        }
        Ok(Outcome::Completed(completed)) => {
            let update = sqlx::query(
                "UPDATE leaderboards SET matchmaker_last_round_at=$1 WHERE leaderboard_id=$2",
            )
            .bind(start)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            ensure!(update.rows_affected() == 1, "Lost leaderboard");
            let lock_phase = completed.lock_started.elapsed();
            tx.commit().await?;
            let games = completed.games;
            tracing::info!(leaderboard_id=%id,generation,lock_phase_ms=lock_phase.as_millis() as u64,round_started_at=%start.to_rfc3339_opts(chrono::SecondsFormat::Micros,true),active_count=active.len(),game_count=games.len(),"Leaderboard round committed");
            for game_id in games {
                tracing::info!(leaderboard_id=%id,%game_id,"Created leaderboard match game");
            }
        }
    }
    Ok(())
}
#[cfg(test)]
/// Run the matchmaker for all active leaderboards
pub async fn run_matchmaker(app_state: &AppState) -> cja::Result<()> {
    let pool = &app_state.db;

    let leaderboards = leaderboard::get_active_leaderboards(pool)
        .await
        .wrap_err("Failed to fetch active leaderboards")?;

    for lb in &leaderboards {
        if let Err(e) = run_matchmaker_for_leaderboard(app_state, lb).await {
            tracing::error!(
                leaderboard_id = %lb.leaderboard_id,
                leaderboard_name = %lb.name,
                error = ?e,
                "Failed to run matchmaker for leaderboard"
            );
        }
    }

    Ok(())
}

#[cfg(test)]
async fn run_matchmaker_for_leaderboard(app_state: &AppState, lb: &Leaderboard) -> cja::Result<()> {
    run_leaderboard_round(app_state, lb, |round| async { Ok(round) }).await
}

struct CompletedRound {
    games: Vec<Uuid>,
    lock_started: std::time::Instant,
}

enum Outcome {
    Skipped(&'static str),
    Completed(CompletedRound),
}

#[cfg(test)]
async fn run_leaderboard_round<F, Fut>(
    app_state: &AppState,
    lb: &Leaderboard,
    after_selection: F,
) -> cja::Result<()>
where
    F: FnOnce(Vec<Vec<MatchmakingEntry>>) -> Fut,
    Fut: std::future::Future<Output = cja::Result<Vec<Vec<MatchmakingEntry>>>>,
{
    let mut tx = app_state.db.begin().await?;
    round_core(app_state, lb, &mut tx, after_selection, &noop).await?;
    tx.commit().await?;
    Ok(())
}

async fn round_core<F, Fut, H, HF>(
    app_state: &AppState,
    lb: &Leaderboard,
    tx: &mut sqlx::PgConnection,
    after_selection: F,
    hook: &H,
) -> cja::Result<Outcome>
where
    H: Fn(Point) -> HF,
    HF: std::future::Future<Output = cja::Result<()>>,
    F: FnOnce(Vec<Vec<MatchmakingEntry>>) -> Fut,
    Fut: std::future::Future<Output = cja::Result<Vec<Vec<MatchmakingEntry>>>>,
{
    let pool = &app_state.db;
    let leaderboard_id = lb.leaderboard_id;
    // A gap between seasons is an intended pause, not a fault.
    if leaderboard_season::get_active_season(pool, leaderboard_id)
        .await?
        .is_none()
    {
        tracing::debug!(leaderboard_id = %leaderboard_id, leaderboard_name = %lb.name,
            "Skipping matchmaker round: no active season");
        return Ok(Outcome::Skipped("season gap"));
    }
    let backlog = sqlx::query!(
        r#"SELECT COUNT(*) AS "backlog_count!", MIN(oldest_job_at) AS oldest_job_at
           FROM (SELECT MIN(j.created_at) AS oldest_job_at
                 FROM games g
                 JOIN leaderboard_games lg ON lg.game_id = g.game_id
                 JOIN leaderboard_seasons bs ON bs.season_id = lg.season_id
                   AND bs.starts_at <= clock_timestamp()
                   AND (bs.ends_at IS NULL OR clock_timestamp() < bs.ends_at)
                 JOIN jobs j ON j.name = 'GameRunnerJob'
                   AND j.payload->>'game_id' = g.game_id::text
                 WHERE lg.leaderboard_id = $1 AND g.status = 'waiting'
                   AND j.locked_at IS NULL AND j.locked_by IS NULL
                   AND j.run_at <= clock_timestamp()
                   AND j.created_at < clock_timestamp() - interval '30 seconds'
                 GROUP BY g.game_id) pending"#,
        leaderboard_id,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to check unclaimed runner backlog")?;
    if backlog.backlog_count > 0 {
        tracing::warn!(leaderboard_id = %leaderboard_id, leaderboard_name = %lb.name,
            backlog_count = backlog.backlog_count,
            oldest_unclaimed_job_age_secs = backlog.oldest_job_at.map(|at| (chrono::Utc::now() - at).num_seconds().max(0)).unwrap_or(0),
            "Skipping matchmaker round: old unclaimed runner jobs remain");
        return Ok(Outcome::Skipped("runner backlog"));
    }

    leaderboard::ensure_active_season_entries(pool, &app_state.scoring, leaderboard_id)
        .await
        .wrap_err("Failed to ensure active-season entries")?;
    let entries = leaderboard::get_active_entries_with_owners(pool, leaderboard_id)
        .await
        .wrap_err("Failed to fetch active entries")?;

    // Play short-handed (down to MIN_MATCH_SIZE) rather than freezing the
    // ladder when snakes drop out — a health-disabled snake once starved
    // matchmaking for 10 days because this was a silent 4-or-nothing check.
    if entries.len() < MIN_MATCH_SIZE {
        if entries.is_empty() {
            tracing::debug!(leaderboard_id = %leaderboard_id, "No snakes entered in leaderboard");
        } else {
            tracing::warn!(
                leaderboard_id = %leaderboard_id,
                active_snakes = entries.len(),
                "Matchmaking starved: not enough active snakes (need at least {})",
                MIN_MATCH_SIZE
            );
        }
        return Ok(Outcome::Skipped("insufficient players"));
    }
    let match_size = entries.len().min(lb.match_size as usize);
    let game_type = GameType::from_str(&lb.game_type)
        .wrap_err_with(|| format!("Invalid game type for leaderboard {}", lb.name))?;
    let board_size = GameBoardSize::from_str(&lb.board_size)
        .wrap_err_with(|| format!("Invalid board size for leaderboard {}", lb.name))?;

    let selection = {
        #[cfg(not(test))]
        let mut rng = rand::thread_rng();
        #[cfg(test)]
        let mut rng = tests::round_rng();
        select_round(&mut rng, &entries, lb.match_size as usize)
    };
    let deferred_snakes = selection.deferred.len();
    let distinct_owners = entries
        .iter()
        .map(|p| p.owner_id)
        .collect::<std::collections::HashSet<_>>()
        .len();
    let round = after_selection(selection.games).await?;

    tracing::info!(
        leaderboard_id = %leaderboard_id,
        active_snakes = entries.len(),
        match_size,
        configured_match_size = lb.match_size,
        games_to_create = round.len(),
        deferred_snakes,
        "Running matchmaker"
    );
    if deferred_snakes > 0 {
        if distinct_owners < MIN_MATCH_SIZE {
            // Structural: this pool can never produce a same-owner-free game
            // (e.g. a private ladder whose members are all one user's snakes).
            // Permanent state — not warn-worthy every tick.
            tracing::info!(
                leaderboard_id = %leaderboard_id,
                leaderboard_name = %lb.name,
                distinct_owners,
                deferred_snakes,
                "Matchmaker pool has too few distinct snake owners to schedule any game"
            );
        } else {
            tracing::warn!(
                leaderboard_id = %leaderboard_id,
                leaderboard_name = %lb.name,
                deferred_snakes,
                "Matchmaker deferred snakes: no same-owner-free game could take them this round"
            );
        }
    }

    if round.is_empty() {
        return Ok(Outcome::Skipped("insufficient owners"));
    }
    let lock_started = std::time::Instant::now();
    let games = link_round(tx, leaderboard_id, &round, &board_size, &game_type).await?;
    if games.is_empty() {
        return Ok(Outcome::Skipped("all selected groups became stale"));
    }
    hook(Point::Linked).await?;
    Ok(Outcome::Completed(CompletedRound {
        games,
        lock_started,
    }))
}

#[cfg(test)]
async fn create_selected_game(
    pool: &sqlx::PgPool,
    leaderboard_id: Uuid,
    selected: &[MatchmakingEntry],
    board_size: &GameBoardSize,
    game_type: &GameType,
) -> cja::Result<Option<Uuid>> {
    let mut tx = pool.begin().await?;
    let games = link_round(
        &mut tx,
        leaderboard_id,
        &[selected.to_vec()],
        board_size,
        game_type,
    )
    .await?;
    tx.commit().await?;
    Ok(games.into_iter().next())
}

async fn link_round(
    tx: &mut sqlx::PgConnection,
    leaderboard_id: Uuid,
    round: &[Vec<MatchmakingEntry>],
    board_size: &GameBoardSize,
    game_type: &GameType,
) -> cja::Result<Vec<Uuid>> {
    use std::collections::HashSet;
    // Lock each row once in global order, even when fillers play several games.
    let (mut snake_ids, mut entry_ids): (Vec<_>, Vec<_>) = round
        .iter()
        .flatten()
        .map(|p| (p.entry.battlesnake_id, p.entry.leaderboard_entry_id))
        .unzip();
    for ids in [&mut snake_ids, &mut entry_ids] {
        ids.sort_unstable();
        ids.dedup();
    }
    let locked = sqlx::query_scalar!(
            "SELECT battlesnake_id FROM battlesnakes WHERE battlesnake_id = ANY($1) AND deleted_at IS NULL AND retired_at IS NULL ORDER BY battlesnake_id FOR SHARE",
            &snake_ids
        )
        .fetch_all(&mut *tx)
        .await
        .wrap_err("Failed to lock matchmaker snakes")?;
    let live: HashSet<_> = locked.into_iter().collect();

    // Separate statements give each check a fresh snapshot after lock waits.
    // Recheck natural season expiry again during the final insert.
    let Some(season) = leaderboard_season::lock_active_season(&mut *tx, leaderboard_id).await?
    else {
        return Ok(Vec::new());
    };
    let registrations = sqlx::query!(
        "SELECT battlesnake_id, disabled_at FROM leaderboard_registrations WHERE leaderboard_id = $1 AND battlesnake_id = ANY($2) ORDER BY battlesnake_id FOR UPDATE",
        leaderboard_id,
        &snake_ids
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to lock matchmaker registrations")?;
    let active: HashSet<_> = registrations
        .into_iter()
        .filter(|r| r.disabled_at.is_none())
        .map(|r| r.battlesnake_id)
        .collect();
    let entry_seasons = sqlx::query!(
        "SELECT leaderboard_entry_id, battlesnake_id, leaderboard_id, season_id FROM leaderboard_entries WHERE leaderboard_entry_id = ANY($1) ORDER BY leaderboard_entry_id FOR SHARE",
        &entry_ids
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to lock matchmaker entries")?;
    let eligible: HashSet<_> = entry_seasons
        .into_iter()
        .filter(|e| e.leaderboard_id == leaderboard_id && e.season_id == Some(season.season_id))
        .map(|e| (e.leaderboard_entry_id, e.battlesnake_id))
        .collect();
    let mut games = Vec::with_capacity(round.len());
    let mut roster_games = Vec::new();
    let mut roster_entries = Vec::new();
    for group in round {
        let mut seen = HashSet::new();
        if !group.iter().all(|p| {
            let snake = p.entry.battlesnake_id;
            let entry = p.entry.leaderboard_entry_id;
            live.contains(&snake)
                && active.contains(&snake)
                && eligible.contains(&(entry, snake))
                && seen.insert(entry)
        }) {
            continue;
        }
        let game_id = Uuid::new_v4();
        games.push(game_id);
        for p in group {
            roster_games.push(game_id);
            roster_entries.push(p.entry.leaderboard_entry_id);
        }
    }
    if games.is_empty() {
        return Ok(games);
    }
    ensure!(
        roster_games.len() == roster_entries.len(),
        "Mismatched roster arrays"
    );
    let inserted = sqlx::query!(
        "INSERT INTO games (game_id, board_size, game_type, status)
         SELECT id, $2, $3, $4 FROM unnest($1::uuid[]) AS g(id)",
        &games,
        board_size.as_str(),
        game_type.as_str(),
        game::GameStatus::Waiting.as_str()
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to create games")?;
    ensure!(
        inserted.rows_affected() == games.len() as u64,
        "Incomplete round game insert"
    );

    let inserted = sqlx::query!(
        "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id)
         SELECT gid, eid FROM unnest($1::uuid[], $2::uuid[]) AS p(gid, eid)",
        &roster_games,
        &roster_entries
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to insert game rosters")?;
    ensure!(
        inserted.rows_affected() == roster_entries.len() as u64,
        "Incomplete round roster insert"
    );

    let inserted = sqlx::query!(
        "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id)
         SELECT $1, g.id, s.season_id
         FROM unnest($2::uuid[]) AS g(id)
         JOIN leaderboard_seasons s ON s.season_id = $3 AND s.leaderboard_id = $1
         WHERE s.starts_at <= clock_timestamp()
           AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at)",
        leaderboard_id,
        &games,
        season.season_id
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to link leaderboard games")?;
    ensure!(
        inserted.rows_affected() == games.len() as u64,
        "Incomplete round link insert"
    );
    Ok(games)
}

/// Discover and enqueue eligible waiting ladder games. The runner repeats the
/// eligibility check under participant locks before the game can start.
pub async fn dispatch_pending_ladder_games(app_state: &AppState) -> cja::Result<()> {
    let mut conn = app_state
        .db
        .acquire()
        .await
        .wrap_err("Failed to acquire schedule connection")?;
    let snapshot = game::load_schedule_snapshot(&mut conn)
        .await
        .wrap_err("Failed to discover pending ladder games")?;
    drop(conn);
    for waiting in snapshot
        .games
        .iter()
        .filter(|g| g.status == "waiting" && g.leaderboard_id.is_some() && g.disabled_at.is_none())
    {
        let held_age = snapshot
            .at
            .signed_duration_since(waiting.created_at)
            .num_seconds();
        if held_age < app_state.config.ladder_start_deadline_secs {
            continue;
        }
        let blocking: Vec<_> = snapshot
            .games
            .iter()
            .filter(|running| {
                running.status == "running"
                    && running.leaderboard_id == waiting.leaderboard_id
                    && running
                        .participants
                        .iter()
                        .any(|id| waiting.participants.contains(id))
            })
            .map(|g| g.game_id)
            .collect();
        if !blocking.is_empty() && should_warn_held(waiting.game_id, std::time::Instant::now()) {
            tracing::warn!(game_id = %waiting.game_id, leaderboard_id = ?waiting.leaderboard_id,
                blocking_game_ids = ?blocking, held_age_secs = held_age,
                "Past-deadline ladder game held by same-ladder running game");
        }
    }
    let mut candidates: Vec<_> = snapshot
        .games
        .iter()
        .filter(|g| {
            game::ladder_eligibility(&snapshot, g, app_state.config.ladder_start_deadline_secs)
                .is_some()
        })
        .collect();
    candidates.sort_by_key(|g| (g.created_at, g.game_id));
    let attempted = candidates.len();
    let mut failed = 0_usize;
    for candidate in candidates {
        let result: cja::Result<()> = async {
            let mut tx = app_state.db.begin().await.wrap_err("Failed to begin ladder dispatch")?;
            // This runs inline in the cron loop that also drives the matchmaker,
            // so a row held by another dispatch pass must not stall it.
            sqlx::query_scalar!("SELECT set_config('lock_timeout', $1, true)", DISPATCH_LOCK_TIMEOUT)
                .fetch_one(&mut *tx)
                .await
                .wrap_err("Failed to set ladder dispatch lock timeout")?;
            let row = sqlx::query!(
                r#"SELECT g.status, lb.disabled_at,
                          COALESCE(lg.last_dispatch_at > clock_timestamp() - interval '5 seconds', false) AS "throttled!"
                   FROM leaderboard_games lg
                   JOIN games g ON g.game_id = lg.game_id
                   JOIN leaderboards lb ON lb.leaderboard_id = lg.leaderboard_id
                   WHERE lg.game_id = $1 FOR UPDATE OF lg"#,
                candidate.game_id,
            )
            .fetch_optional(&mut *tx)
            .await
            .wrap_err("Failed to lock ladder dispatch row")?;
            let Some(row) = row else { return Ok(()); };
            if row.status != "waiting" || row.disabled_at.is_some() || row.throttled {
                return Ok(());
            }
            // Separate statement after the row lock (never inline it into the
            // FOR UPDATE above): a game whose season ended is held, and a pass
            // that waited for the lock needs a fresh snapshot of the season.
            let season = sqlx::query!(
                r#"SELECT (s.season_id IS NOT NULL AND s.starts_at <= clock_timestamp()
                           AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at)) AS "season_active!"
                   FROM leaderboard_games lg
                   LEFT JOIN leaderboard_seasons s ON s.season_id = lg.season_id
                   WHERE lg.game_id = $1"#,
                candidate.game_id,
            )
            .fetch_one(&mut *tx)
            .await
            .wrap_err("Failed to re-check ladder game season")?;
            if !season.season_active {
                return Ok(());
            }
            // This must be a separate READ COMMITTED statement after the row lock.
            // A pass that waited for the lock needs a fresh snapshot of jobs
            // committed by the previous holder, even if that holder rolled back.
            let has_job =
                crate::jobs::game_runner_job_exists(&mut *tx, candidate.game_id).await?;
            if has_job {
                return Ok(());
            }
            // Stamp enqueued_at before the job exists. The claim reads it under
            // its own FOR UPDATE on this games row, so it waits for this commit,
            // and queue_wait measures enqueue-to-claim rather than the hold.
            sqlx::query!(
                "UPDATE games SET enqueued_at = clock_timestamp() WHERE game_id = $1",
                candidate.game_id,
            )
            .execute(&mut *tx)
            .await
            .wrap_err("Failed to stamp ladder game enqueue time")?;
            cja::jobs::Job::enqueue(GameRunnerJob { game_id: candidate.game_id }, app_state.clone(),
                format!("Leaderboard game {}", candidate.game_id), None)
                .await.wrap_err("Failed to enqueue ladder game runner")?;
            let dispatched_at = sqlx::query_scalar!(
                r#"UPDATE leaderboard_games SET last_dispatch_at = clock_timestamp()
                   WHERE game_id = $1
                   RETURNING last_dispatch_at AS "dispatched_at!""#,
                candidate.game_id,
            )
            .fetch_one(&mut *tx)
            .await
            .wrap_err("Failed to record ladder dispatch")?;
            tx.commit().await.wrap_err("Failed to commit ladder dispatch")?;
            tracing::info!(event_type = "ladder_game_eligible", game_id = %candidate.game_id,
                leaderboard_id = ?candidate.leaderboard_id,
                eligible_observed_at = %snapshot.at,
                dispatched_at = %dispatched_at, "ladder game eligible for dispatch");
            Ok(())
        }.await;
        if let Err(error) = result {
            tracing::error!(game_id = %candidate.game_id, error = %format!("{error:#}"), "Ladder dispatch failed");
            failed += 1;
        }
    }
    // Each failure was logged above with its game and cause; the caller only
    // needs the summary, so the cron log doesn't repeat the first error.
    if failed > 0 {
        return Err(cja::color_eyre::eyre::eyre!(
            "{failed} of {attempted} ladder dispatches failed; see the per-game errors"
        ));
    }
    Ok(())
}

/// Lock wait bound for one dispatch transaction.
const DISPATCH_LOCK_TIMEOUT: &str = "2s";

/// A game held past the deadline is seen by every dispatch pass (~6s), so its
/// WARN repeats at most this often.
const HELD_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// True at most once per [`HELD_WARN_INTERVAL`] per game. Process-local: a
/// restart warns again, which is fine for log de-duplication.
fn should_warn_held(game_id: uuid::Uuid, now: std::time::Instant) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, PoisonError};
    static LAST: OnceLock<Mutex<HashMap<uuid::Uuid, std::time::Instant>>> = OnceLock::new();
    let mut last = LAST
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    last.retain(|_, at| now.saturating_duration_since(*at) < HELD_WARN_INTERVAL);
    if last.contains_key(&game_id) {
        return false;
    }
    last.insert(game_id, now);
    true
}

// Bounded rank jitter keeps groups local while varying opponents between ticks.
pub(crate) const RANK_JITTER: f64 = 4.0;
// Duels need a wider band to expose edge-ranked snakes to enough opponents.
pub(crate) const DUEL_RANK_JITTER: f64 = 5.0;

/// A selected round plus the pool snakes deferred because no same-owner-free
/// game could take them (they retry next matchmaker tick).
#[derive(Debug, Default)]
struct RoundSelection {
    games: Vec<Vec<MatchmakingEntry>>,
    deferred: Vec<MatchmakingEntry>,
}

/// One matchmaker round that never places two snakes of the same owner in a
/// game (anti-collusion, DEV-2871). Non-reserved snakes are placed by
/// first-fit into the rank-banded groups; a snake that fits nowhere is
/// repaired into a group by a rank-local swap when one exists, and only then
/// deferred to a later round. Identical to the previous rank-banded chunking
/// when every pool snake has a distinct owner.
fn select_round(
    rng: &mut impl rand::Rng,
    pool: &[MatchmakingEntry],
    match_size: usize,
) -> RoundSelection {
    // Original rank is stable for ties and determines the skill gap for
    // fillers. Sorting before any branch makes the single-game one-per-owner
    // dedup a property of the pool, not of the caller's input order.
    let mut sorted: Vec<MatchmakingEntry> = pool.to_vec();
    sorted.sort_by(|a, b| {
        b.entry
            .public_score
            .total_cmp(&a.entry.public_score)
            .then_with(|| {
                a.entry
                    .leaderboard_entry_id
                    .cmp(&b.entry.leaderboard_entry_id)
            })
    });

    if sorted.len() < MIN_MATCH_SIZE {
        return RoundSelection::default();
    }

    // Short-handed single game: keep the strongest snake per owner; if too
    // few distinct owners remain, no game at all (defer, never pair).
    // Consumes no RNG, same as before.
    if sorted.len() < match_size {
        let mut game: Vec<MatchmakingEntry> = Vec::new();
        for snake in &sorted {
            if !game.iter().any(|p| p.owner_id == snake.owner_id) {
                game.push(snake.clone());
            }
        }
        return finalize_deferred(pool, vec![game]);
    }

    let n = sorted.len();
    let remainder = n % match_size;
    let reserved_start = if remainder > 0 {
        rng.gen_range(0..=n - remainder)
    } else {
        0
    };
    // Reserved ranks for the remainder game: the first `remainder` ranks
    // walking upward from `reserved_start`, SKIPPING (not demoting) any rank
    // whose owner already appears in `reserved`; if the walk runs off the
    // bottom of the ladder it continues from `reserved_start - 1` toward
    // rank 0. Skipped ranks stay in the jitter pool, so exactly `remainder`
    // ranks are reserved whenever enough distinct owners exist and the
    // regular groups' slot count closes exactly. With no owner conflicts
    // this is the previous contiguous window, and RNG consumption is
    // unchanged.
    let mut reserved: Vec<usize> = Vec::with_capacity(remainder);
    let mut rank = reserved_start;
    while reserved.len() < remainder && rank < n {
        let owner = sorted[rank].owner_id;
        if !reserved.iter().any(|&p| sorted[p].owner_id == owner) {
            reserved.push(rank);
        }
        rank += 1;
    }
    let mut rank = reserved_start;
    while reserved.len() < remainder && rank > 0 {
        rank -= 1;
        let owner = sorted[rank].owner_id;
        if !reserved.iter().any(|&p| sorted[p].owner_id == owner) {
            reserved.push(rank);
        }
    }

    let rank_jitter = if match_size == 2 {
        DUEL_RANK_JITTER
    } else {
        RANK_JITTER
    };
    let mut assigned: Vec<(usize, f64)> = (0..n)
        .filter(|rank| !reserved.contains(rank))
        .map(|rank| (rank, rank as f64 + rng.gen_range(-rank_jitter..rank_jitter)))
        .collect();
    assigned.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    // Groups carry each member's original rank (stripped before returning).
    // First-fit placement: each snake joins the first band with room and no
    // same-owner snake. With all-distinct owners this is exactly the old
    // chunks(match_size). A snake that fits nowhere is collected for the
    // swap repair below.
    let num_groups = (n - remainder) / match_size;
    let mut groups: Vec<Vec<(usize, MatchmakingEntry)>> = vec![Vec::new(); num_groups];
    let mut unplaced: Vec<(usize, MatchmakingEntry)> = Vec::new();
    for (rank, _) in &assigned {
        let snake = sorted[*rank].clone();
        let home = groups
            .iter_mut()
            .find(|g| g.len() < match_size && !g.iter().any(|(_, p)| p.owner_id == snake.owner_id));
        match home {
            Some(group) => group.push((*rank, snake)),
            None => unplaced.push((*rank, snake)),
        }
    }

    // Conflict-free swap repair: first-fit only ever displaces a snake
    // down-band, so an owner with several snakes clustered at the bottom of
    // the ladder has no group left below and would starve (up to 79% of
    // rounds for the worst snake on today's prod pools). An unplaced snake
    // x instead takes the place of a snake y in the nearest group g that
    // holds no x-owner snake, provided y's owner is absent from an open
    // group h (h holds x's owner — that is exactly why first-fit could not
    // place x there directly). Only regular groups participate; the
    // remainder game is built afterwards. Bounded O(unplaced × groups ×
    // match_size), and it only places more snakes, so deferral tightness is
    // preserved: swap sources are always full, and open groups only gain.
    for (x_rank, x) in std::mem::take(&mut unplaced) {
        let open: Vec<usize> = (0..groups.len())
            .filter(|&h| groups[h].len() < match_size)
            .collect();
        'outer: for &h in &open {
            let mut order: Vec<usize> = (0..groups.len()).filter(|&g| g != h).collect();
            order.sort_by_key(|&g| g.abs_diff(h));
            for g in order {
                if groups[g].iter().any(|(_, p)| p.owner_id == x.owner_id) {
                    continue;
                }
                // Choose y: owner absent from h, nearest to x in original
                // rank (ties to the lower rank = the stronger snake).
                let mut best: Option<(usize, usize, usize)> = None; // (rank dist, y rank, index)
                for (k, (y_rank, y)) in groups[g].iter().enumerate() {
                    if groups[h].iter().any(|(_, p)| p.owner_id == y.owner_id) {
                        continue;
                    }
                    let candidate = (y_rank.abs_diff(x_rank), *y_rank, k);
                    let better = match best {
                        None => true,
                        Some(b) => candidate < b,
                    };
                    if better {
                        best = Some(candidate);
                    }
                }
                if let Some((_, _, k)) = best {
                    let y = groups[g].remove(k);
                    groups[g].push((x_rank, x));
                    groups[h].push(y);
                    break 'outer;
                }
            }
        }
        // A snake with no available swap stays unplaced: it is still a
        // filler candidate for the remainder game, and finalize_deferred
        // derives the round's deferred set from game membership.
    }

    if remainder > 0 {
        const FILLER_NOISE: f64 = 6.0;
        // Filler candidates are every assigned rank, placed or not (a
        // deferred snake picked as filler plays instead of deferring).
        let mut fillers: Vec<(usize, f64)> = assigned
            .iter()
            .map(|(rank, _)| {
                // Distance to the reserved ranks — the post-skip window the
                // remainder game actually draws from.
                let distance = reserved
                    .iter()
                    .map(|r| rank.abs_diff(*r))
                    .min()
                    .unwrap_or(usize::MAX);
                (*rank, distance as f64 + rng.gen_range(0.0..FILLER_NOISE))
            })
            .collect();
        fillers.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut final_group: Vec<(usize, MatchmakingEntry)> = reserved
            .iter()
            .map(|&rank| (rank, sorted[rank].clone()))
            .collect();
        // The accumulating game covers reserved-vs-filler and
        // filler-vs-filler conflicts (the skip window already keeps the
        // reserved ranks owner-distinct); a candidate may already play in a
        // regular group (fillers duplicate by design, serialized at
        // dispatch).
        for (rank, _) in fillers {
            if final_group.len() >= match_size {
                break;
            }
            let candidate = &sorted[rank];
            if !final_group
                .iter()
                .any(|(_, p)| p.owner_id == candidate.owner_id)
            {
                final_group.push((rank, candidate.clone()));
            }
        }
        groups.push(final_group);
    }

    let games = groups
        .into_iter()
        .map(|g| g.into_iter().map(|(_, entry)| entry).collect())
        .collect();
    finalize_deferred(pool, games)
}

/// Drop sub-MIN games and compute the deferred snakes: pool members that
/// appear in no surviving game. A deferred snake faced only games that were
/// full or already held one of its owner's snakes; it carries no state and
/// retries next tick with fresh jitter.
fn finalize_deferred(
    pool: &[MatchmakingEntry],
    mut games: Vec<Vec<MatchmakingEntry>>,
) -> RoundSelection {
    games.retain(|g| g.len() >= MIN_MATCH_SIZE);
    let deferred: Vec<MatchmakingEntry> = pool
        .iter()
        .filter(|p| {
            !games.iter().any(|g| {
                g.iter()
                    .any(|q| q.entry.leaderboard_entry_id == p.entry.leaderboard_entry_id)
            })
        })
        .cloned()
        .collect();
    RoundSelection { games, deferred }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::MATCHMAKER_INTERVAL_SECS;
    use crate::models::leaderboard::LeaderboardEntry;
    use proptest::prelude::*;
    use rand::SeedableRng;
    use std::io::Write as _;
    use uuid::Uuid;

    const SETTLED: Duration = Duration::from_secs(120);

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn scheduled_round_allows_waiting_entry_update(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 4).await?;
        let barrier = LinkBarrier::default();
        let mut observer = pool.acquire().await?;
        let hook = |p| barrier.hook(p);
        let update = async {
            barrier.reached.notified().await;
            tokio::join!(
                sqlx::query(
                    "UPDATE leaderboard_entries SET public_mu=public_mu WHERE leaderboard_id=$1"
                )
                .bind(id)
                .execute(&pool),
                barrier.observe(
                    &mut observer,
                    "%UPDATE leaderboard_entries%",
                    1,
                    Duration::from_secs(1)
                )
            )
        };
        let (round, (write, waiters)) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(run_with(&app, 0, &hook), update)
        })
        .await?;
        round?;
        assert_eq!(waiters?, 1);
        assert_eq!(write?.rows_affected(), 4);
        assert!(stamp(&pool, id).await?.is_some());
        assert_eq!(totals(&pool).await?, (1, 4, 1));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn suppressed_link_rolls_back_entire_round(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 8).await?;
        sqlx::raw_sql("CREATE FUNCTION suppress_link() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
            CREATE TRIGGER suppress_link BEFORE INSERT ON leaderboard_games FOR EACH ROW EXECUTE FUNCTION suppress_link()").execute(&pool).await?;
        let lb = leaderboard::get_leaderboard_by_id(&pool, id)
            .await?
            .unwrap();
        let error = run_matchmaker_for_leaderboard(&app, &lb).await.unwrap_err();
        assert!(
            error.to_string().contains("Incomplete round link insert"),
            "{error:?}"
        );
        run_with(&app, 0, &noop).await?;
        assert_eq!(snapshot(&app).await?.generation, 1);
        assert!(stamp(&pool, id).await?.is_none());
        assert_eq!(totals(&pool).await?, (0, 0, 0));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn soft_delete_skips_only_affected_group(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 8).await?;
        let app = AppState::test_from_pool(pool.clone());
        let mut expected = Vec::<Uuid>::new();
        run_leaderboard_round(&app, &lb, |groups| {
            assert_eq!(groups.len(), 2);
            expected.extend(groups[1].iter().map(|p| p.entry.leaderboard_entry_id));
            let db = &pool;
            async move {
                let snake = groups[0][0].entry.battlesnake_id;
                sqlx::query("UPDATE battlesnakes SET deleted_at=now() WHERE battlesnake_id=$1")
                    .bind(snake)
                    .execute(db)
                    .await?;
                Ok(groups)
            }
        })
        .await?;
        expected.sort_unstable();
        let actual: Vec<Uuid> = sqlx::query_scalar(
            "SELECT leaderboard_entry_id FROM game_battlesnakes ORDER BY leaderboard_entry_id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(actual, expected);
        assert_eq!(totals(&pool).await?, (1, 4, 1));
        Ok(())
    }

    #[derive(Default)]
    struct LinkBarrier {
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
        entered: std::sync::atomic::AtomicBool,
    }

    impl LinkBarrier {
        async fn hook(&self, point: Point) -> cja::Result<()> {
            if point == Point::Linked
                && !self.entered.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.reached.notify_one();
                self.release.notified().await;
            }
            Ok(())
        }

        async fn observe(
            &self,
            conn: &mut sqlx::PgConnection,
            pattern: &str,
            expected: i64,
            hold: Duration,
        ) -> cja::Result<i64> {
            let result = wait_for_lock_waiters(conn, pattern, expected).await;
            if result.is_ok() {
                tokio::time::sleep(hold).await;
            }
            self.release.notify_one();
            result
        }
    }

    async fn wait_for_lock_waiters(
        conn: &mut sqlx::PgConnection,
        pattern: &str,
        expected: i64,
    ) -> cja::Result<i64> {
        let start = std::time::Instant::now();
        loop {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT pid) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE $1",
            )
            .bind(pattern)
            .fetch_one(&mut *conn)
            .await?;
            if count == expected {
                return Ok(count);
            }
            ensure!(
                start.elapsed() < Duration::from_millis(750),
                "Expected {expected} lock waiters for {pattern}, observed {count}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// On main Linked fires after group one, leaving 55 groups of rechecks and
    /// writes behind the barrier. Batched linking fires once after all writes.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn large_round_releases_shared_snakes_promptly(pool: sqlx::PgPool) -> cja::Result<()> {
        const GREEN_BOUND: Duration = Duration::from_millis(880); // 0.4 × 55 × 40 ms
        let (duels, _) = seeded_mode(&pool, "Duels 11x11", 112).await?;
        let (standard, _) = seeded_mode(&pool, "Standard 11x11", 0).await?;
        let app = AppState::test_from_pool(pool.clone());
        let mut shared: Vec<_> =
            leaderboard::get_active_entries_with_owners(&pool, duels.leaderboard_id)
                .await?
                .into_iter()
                .take(4)
                .map(|p| p.entry.battlesnake_id)
                .collect();
        // claim_game_start locks participants in ascending UUID order.
        shared.sort_unstable();
        for &id in &shared {
            assert!(
                leaderboard::get_or_create_entry(&pool, standard.leaderboard_id, id)
                    .await?
                    .is_some()
            );
        }
        for (lb, n) in [(&duels, 112), (&standard, 4)] {
            let season = leaderboard_season::get_active_season(&pool, lb.leaderboard_id)
                .await?
                .unwrap();
            let entries =
                leaderboard::get_active_entries_with_owners(&pool, lb.leaderboard_id).await?;
            assert_eq!(entries.len(), n);
            assert!(
                entries
                    .iter()
                    .all(|p| p.entry.season_id == season.season_id)
            );
        }
        run_matchmaker_for_leaderboard(&app, &standard).await?;
        let game_id: Uuid = sqlx::query_scalar("SELECT game_id FROM games WHERE status='waiting'")
            .fetch_one(&pool)
            .await?;
        dispatch_pending_ladder_games(&app).await?;
        let seats: i64=sqlx::query_scalar("SELECT count(DISTINCT e.battlesnake_id) FROM game_battlesnakes g JOIN leaderboard_entries e USING(leaderboard_entry_id) WHERE g.game_id=$1 AND e.battlesnake_id=ANY($2)").bind(game_id).bind(&shared).fetch_one(&pool).await?;
        assert_eq!(seats, 4);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM games WHERE status='running'")
                .fetch_one(&pool)
                .await?,
            0
        );
        let mut observer = pool.acquire().await?;
        drop((
            pool.acquire().await?,
            pool.acquire().await?,
            pool.acquire().await?,
        ));
        sqlx::raw_sql("CREATE FUNCTION delay_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(0.04); RETURN NULL; END $$;
        CREATE TRIGGER delay_games AFTER INSERT ON games FOR EACH STATEMENT EXECUTE FUNCTION delay_insert()").execute(&pool).await?;
        let barrier = LinkBarrier::default();
        let round = async {
            let mut tx = pool.begin().await?;
            round_core(&app, &duels, &mut tx, |r| async { Ok(r) }, &|p| {
                barrier.hook(p)
            })
            .await?;
            tx.commit().await?;
            Ok::<_, color_eyre::Report>(())
        };
        let clients = async {
            barrier.reached.notified().await;
            let claim_waiting = tokio::sync::Notify::new();
            let start = std::time::Instant::now();
            tokio::join!(
                async {
                    let result = game::claim_game_start(&pool, game_id, 480).await;
                    (result, start.elapsed())
                },
                async {
                    // The claim holds the game FOR UPDATE. If the writer gets the
                    // snake first its first_seen_game_id FK waits on that game,
                    // creating a cycle that cannot occur on a real fresh start.
                    claim_waiting.notified().await;
                    let result = crate::models::battlesnake_version::record_battlesnake_version(
                        &pool,
                        shared[0],
                        game_id,
                        Some("round-lock-test"),
                    )
                    .await;
                    (result, start.elapsed())
                },
                async {
                    let pattern = "%FOR NO KEY UPDATE%";
                    let first = wait_for_lock_waiters(&mut observer, pattern, 1).await;
                    claim_waiting.notify_one();
                    if let Err(error) = first {
                        barrier.release.notify_one();
                        return Err(error);
                    }
                    barrier
                        .observe(&mut observer, pattern, 2, Duration::ZERO)
                        .await
                }
            )
        };
        let (result, ((claim, ct), (version, vt), waiters)) =
            tokio::time::timeout(Duration::from_secs(15), async {
                tokio::join!(round, clients)
            })
            .await?;
        result?;
        let waiters = waiters?;
        assert!(
            waiters == 2
                && matches!(claim, Ok(game::StartClaim::Started { .. }))
                && version.is_ok()
                && ct < GREEN_BOUND
                && vt < GREEN_BOUND,
            "waiters={waiters} claim={claim:?} after {ct:?}, version={version:?} after {vt:?}"
        );
        let seen:Uuid=sqlx::query_scalar("SELECT first_seen_game_id FROM battlesnake_versions WHERE battlesnake_id=$1 AND version='round-lock-test'").bind(shared[0]).fetch_one(&pool).await?;
        assert_eq!(seen, game_id);
        assert_eq!(totals(&pool).await?, (57, 116, 57));
        writeln!(
            std::io::stderr().lock(),
            "cross-ladder waiters={waiters} claim=Started after {ct:?}, version=persisted after {vt:?}"
        )?;
        Ok(())
    }

    async fn sample_round(
        pool: &sqlx::PgPool,
        lb: &Leaderboard,
        app: &AppState,
        n: usize,
    ) -> cja::Result<()> {
        let start = std::time::Instant::now();
        let mut tx = pool.begin().await?;
        let selected = std::cell::Cell::new(start);
        let result = round_core(
            app,
            lb,
            &mut tx,
            |groups| {
                assert_eq!(groups.len(), n);
                selected.set(std::time::Instant::now());
                async { Ok(groups) }
            },
            &noop,
        )
        .await?;
        let Outcome::Completed(completed) = result else {
            panic!("sample round skipped")
        };
        assert_eq!(completed.games.len(), n);
        let stamp = std::time::Instant::now();
        sqlx::query(
            "UPDATE leaderboards SET matchmaker_last_round_at=now() WHERE leaderboard_id=$1",
        )
        .bind(lb.leaderboard_id)
        .execute(&mut *tx)
        .await?;
        let commit = std::time::Instant::now();
        tx.commit().await?;
        let end = std::time::Instant::now();
        // Keep the samples visible in CI even when libtest captures passing tests.
        writeln!(
            std::io::stderr().lock(),
            "games={n} full={:?} selection={:?} lock_phase={:?} stamp={:?} commit={:?}",
            end - start,
            selected.get() - start,
            commit - completed.lock_started,
            commit - stamp,
            end - commit
        )?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn benchmark_duels_60_round_samples(pool: sqlx::PgPool) -> cja::Result<()> {
        let app = scoring_state(&pool);
        let (lb, _) = seeded_mode(&pool, "Duels 11x11", 120).await?;
        for _ in 0..3 {
            sample_round(&pool, &lb, &app, 60).await?;
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn benchmark_duels_56_round_samples(pool: sqlx::PgPool) -> cja::Result<()> {
        let app = scoring_state(&pool);
        let (lb, _) = seeded_mode(&pool, "Duels 11x11", 112).await?;
        for _ in 0..3 {
            sample_round(&pool, &lb, &app, 56).await?;
        }
        Ok(())
    }

    fn released() -> Rotation {
        let now = Time::from_timestamp(1_700_000_000, 0).unwrap();
        Rotation {
            generation: 0,
            cursor_id: None,
            visited_at: None,
            activated: true,
            drained_at: Some(now),
            pause_until: Some(now + TimeDelta::days(8)),
            renewal_from: None,
            matching: true,
            operator: false,
            legacy: false,
            now,
        }
    }
    #[test]
    fn confirm_renewal_requires_margin_over_legacy_claim_statement_timeout() {
        let margin = TimeDelta::seconds(LEGACY_CLAIM_STATEMENT_TIMEOUT_SECS as i64);
        let mut r = released();
        let old_expiry = r.now + TimeDelta::seconds(1000);
        r.renewal_from = Some(old_expiry);
        r.pause_until = Some(r.now + TimeDelta::seconds(LEGACY_PAUSE_TTL_SECS as i64));
        for (left, want) in [
            (margin + TimeDelta::milliseconds(1), Action::ConfirmRenewal),
            (margin, Action::Relapse),
            (TimeDelta::milliseconds(1), Action::Relapse),
            (TimeDelta::zero(), Action::Relapse),
            (-TimeDelta::seconds(1), Action::Relapse),
        ] {
            r.renewal_from = Some(r.now + left);
            assert_eq!(cutover_action(&r, SETTLED), want, "old expiry {left} ahead");
        }
    }
    fn four() -> Vec<Member> {
        (1..=4).map(|i| (Uuid::from_u128(i * 10), None)).collect()
    }

    #[test]
    fn admission_requires_a_full_interval_of_pause_coverage() {
        let mut r = released();
        let active = four();
        r.pause_until = Some(r.now + TimeDelta::seconds(864));
        assert_eq!(r.due(&active), Some(active[0].0));
        r.now += TimeDelta::milliseconds(1);
        assert_eq!(r.due(&active), None);
    }

    #[test]
    fn seven_day_rotation() {
        for jitter in [false, true] {
            for failing in [false, true] {
                let mut r = released();
                let origin = r.now;
                let mut active = four();
                let mut counts = [0; 4];
                let mut tick = 0;
                let mut time = origin;
                while time < origin + TimeDelta::days(7) {
                    r.now = time;
                    if let Some(id) = r.due(&active) {
                        r.now += TimeDelta::seconds(if jitter { r.generation % 2 } else { 1 });
                        assert_eq!(r.due(&active), Some(id));
                        let i = r.generation as usize % 4;
                        assert_eq!(active[i].0, id);
                        if let Some(last) = r.visited_at {
                            assert!(r.now - last >= TimeDelta::seconds(208))
                        }
                        if let Some(last) = active[i].1 {
                            assert!(r.now - last >= TimeDelta::seconds(864))
                        }
                        if !failing || i != 0 {
                            active[i].1 = Some(r.now);
                            counts[i] += 1
                        }
                        r.visited_at = Some(r.now);
                        r.cursor_id = Some(id);
                        r.generation += 1;
                    }
                    time += TimeDelta::seconds(if jitter { 5 + tick % 3 } else { 6 });
                    tick += 1;
                }
                for (i, count) in counts.into_iter().enumerate() {
                    if failing && i == 0 {
                        assert_eq!(count, 0);
                        assert!(active[i].1.is_none())
                    } else {
                        assert!((686..=707).contains(&count), "{counts:?}")
                    }
                }
            }
        }
    }

    #[test]
    fn all_overdue_still_staggered() {
        let mut r = released();
        let origin = r.now;
        let mut active = four();
        for (i, t) in [0, 216, 432, 648, 1800, 2008, 2216, 2424, 2664]
            .into_iter()
            .enumerate()
        {
            let id = active[i % 4].0;
            let when = origin + TimeDelta::seconds(t);
            if i > 4 {
                r.now = when - TimeDelta::milliseconds(1);
                assert_eq!(r.due(&active), None, "all-overdue minimum gap");
            }
            r.now = when;
            assert_eq!(r.due(&active), Some(id));
            active[i % 4].1 = Some(when);
            r.visited_at = Some(when);
            r.cursor_id = Some(id);
            if i >= 4 {
                assert!(r.due(&active).is_none(), "all-overdue minimum gap")
            }
        }
    }

    #[test]
    fn successor_changes_at_pickup() {
        let mut r = released();
        let active = four();
        let [a, b, c, d] = [active[0], active[1], active[2], active[3]];
        assert!(r.due(&[]).is_none());
        assert_eq!(r.due(&[a]), Some(a.0));
        r.cursor_id = Some(b.0);
        r.visited_at = Some(r.now);
        r.now += TimeDelta::seconds(423);
        assert!(r.due(&[a, c]).is_none());
        r.now += TimeDelta::seconds(1);
        assert_eq!(r.due(&[a, c]), Some(c.0));
        assert_eq!(r.due(&[a, d]), Some(d.0));
        let recent = (c.0, Some(r.now));
        assert!(r.due(&[a, b, recent, d]).is_none());
        r.now += TimeDelta::seconds(864);
        assert_eq!(r.due(&[a, b, recent, d]), Some(c.0));
    }

    #[test]
    fn automatic_cutover() {
        let mut r = released();
        let origin = r.now;
        r.activated = false;
        r.drained_at = None;
        r.pause_until = None;
        r.matching = false;
        r.legacy = true;
        assert_eq!(cutover_action(&r, Duration::from_secs(119)), Action::Wait);
        r.operator = true;
        assert_eq!(cutover_action(&r, SETTLED), Action::Wait);
        r.operator = false;
        assert_eq!(cutover_action(&r, SETTLED), Action::RenewPause);
        r.matching = true;
        r.pause_until = Some(origin + TimeDelta::seconds(1200));
        assert_eq!(cutover_action(&r, SETTLED), Action::Fence);
        r.activated = true;
        assert_eq!(cutover_action(&r, SETTLED), Action::Drain);
        r.legacy = false;
        assert_eq!(cutover_action(&r, SETTLED), Action::Release);
        r.drained_at = Some(origin);
        r.now = origin + TimeDelta::seconds(300);
        assert_eq!(cutover_action(&r, Duration::ZERO), Action::Released);
        r.now += TimeDelta::milliseconds(1);
        assert_eq!(cutover_action(&r, SETTLED), Action::RenewPause);
        r.now = r.pause_until.unwrap();
        assert_eq!(cutover_action(&r, SETTLED), Action::Relapse);
        let mut ladders = four();
        for item in &mut ladders {
            item.1 = Some(origin)
        }
        for (i, t) in [864, 1072, 1280, 1488, 1728].into_iter().enumerate() {
            r.now = origin + TimeDelta::seconds(t);
            if cutover_action(&r, SETTLED) == Action::RenewPause {
                r.pause_until = Some(r.now + TimeDelta::seconds(1200))
            }
            let id = r.due(&ladders).unwrap();
            assert_eq!(id, ladders[i % 4].0);
            ladders[i % 4].1 = Some(r.now);
            r.cursor_id = Some(id);
            r.visited_at = Some(r.now);
        }
    }

    async fn fresh(pool: &sqlx::PgPool) -> cja::Result<AppState> {
        sqlx::query("UPDATE leaderboards SET disabled_at=now()")
            .execute(pool)
            .await?;
        Ok(AppState::test_from_pool(pool.clone()))
    }
    async fn snapshot(app: &AppState) -> cja::Result<Rotation> {
        let mut db = app.db.acquire().await?;
        rotation(&mut db).await
    }
    async fn setup(pool: &sqlx::PgPool, n: usize) -> cja::Result<(AppState, Uuid)> {
        let app = fresh(pool).await?;
        let id = leaderboard_with_snakes(pool, n).await?;
        assert_eq!(
            advance_cutover(&app, SETTLED).await?,
            CutoverPhase::Released
        );
        Ok((app, id))
    }
    async fn age(pool: &sqlx::PgPool) -> cja::Result<()> {
        sqlx::query("UPDATE leaderboard_rotation SET visited_at=now()-interval '1 hour'")
            .execute(pool)
            .await?;
        Ok(())
    }
    async fn margin(pool: &sqlx::PgPool, seconds: f64) -> cja::Result<()> {
        sqlx::query("WITH m AS (UPDATE leaderboard_rotation SET pause_until=clock_timestamp()+make_interval(secs=>$1) RETURNING pause_until) UPDATE cron_pauses SET paused_until=m.pause_until FROM m WHERE name='LeaderboardMatchmakerJob'").bind(seconds).execute(pool).await?;
        Ok(())
    }
    async fn stamp(pool: &sqlx::PgPool, id: Uuid) -> cja::Result<Option<Time>> {
        Ok(sqlx::query_scalar(
            "SELECT matchmaker_last_round_at FROM leaderboards WHERE leaderboard_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?)
    }
    async fn totals(pool: &sqlx::PgPool) -> cja::Result<(i64, i64, i64)> {
        Ok(sqlx::query_as("SELECT (SELECT count(*) FROM games),(SELECT count(*) FROM game_battlesnakes),(SELECT count(*) FROM leaderboard_games)").fetch_one(pool).await?)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn delayed_pickup_rechecks_membership_and_never_drains_overdue_rounds(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (app, a) = setup(&pool, 3).await?;
        let b: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards(name) VALUES('next') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "UPDATE leaderboard_rotation SET cursor_id=$1,visited_at=now()-interval '1 day'",
        )
        .bind(b)
        .execute(&pool)
        .await?;
        schedule_due_rounds(&app, SETTLED).await?;
        assert!(crate::jobs::round_job_exists(&pool, 0).await?);
        sqlx::query("UPDATE leaderboards SET disabled_at=now() WHERE leaderboard_id=$1")
            .bind(a)
            .execute(&pool)
            .await?;
        cja::jobs::Job::run(
            &crate::jobs::LeaderboardRoundJob { generation: 0 },
            app.clone(),
        )
        .await?;
        let r = snapshot(&app).await?;
        assert_eq!((r.cursor_id, r.generation), (Some(b), 1));
        assert!(stamp(&pool, a).await?.is_none());
        sqlx::query("UPDATE leaderboards SET disabled_at=NULL WHERE leaderboard_id=$1")
            .bind(a)
            .execute(&pool)
            .await?;
        schedule_due_rounds(&app, SETTLED).await?;
        assert!(!crate::jobs::round_job_exists(&pool, 1).await?);
        age(&pool).await?;
        schedule_due_rounds(&app, SETTLED).await?;
        assert!(crate::jobs::round_job_exists(&pool, 1).await?);
        run_scheduled_round(&app, 1).await?;
        assert_eq!(game_sizes(&pool, a).await?, [3]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn duplicate_round_jobs_create_one_round(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 8).await?;
        sqlx::query("UPDATE leaderboards SET visibility='private',invite_code='private' WHERE leaderboard_id=$1").bind(id).execute(&pool).await?;
        for _ in 0..2 {
            schedule_due_rounds(&app, SETTLED).await?
        }
        let wakes: Vec<String> = sqlx::query_scalar(
            "SELECT payload->>'generation' FROM jobs WHERE name='LeaderboardRoundJob'",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(wakes, ["0"]);
        run_scheduled_round(&app, 1).await?;
        assert_eq!(snapshot(&app).await?.generation, 0);
        let (a, b) = tokio::join!(run_scheduled_round(&app, 0), run_scheduled_round(&app, 0));
        a?;
        b?;
        assert_eq!(game_sizes(&pool, id).await?, [4, 4]);
        let r = snapshot(&app).await?;
        assert_eq!((r.generation, r.cursor_id), (1, Some(id)));
        assert_eq!(stamp(&pool, id).await?, r.visited_at);
        schedule_due_rounds(&app, SETTLED).await?;
        assert!(!crate::jobs::round_job_exists(&pool, 1).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn round_claims_enforce_actual_interval_between_rounds(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (app, id) = setup(&pool, 3).await?;
        age(&pool).await?;
        for seconds in [800., 900.] {
            sqlx::query(
                "UPDATE leaderboards SET matchmaker_last_round_at=now()-make_interval(secs=>$1)",
            )
            .bind(seconds)
            .execute(&pool)
            .await?;
            schedule_due_rounds(&app, SETTLED).await?;
            assert_eq!(
                crate::jobs::round_job_exists(&pool, 0).await?,
                seconds > 864.
            );
            run_scheduled_round(&app, 0).await?;
            assert_eq!(
                game_sizes(&pool, id).await?.len(),
                usize::from(seconds > 864.)
            );
        }
        Ok(())
    }

    async fn failure_case(pool: sqlx::PgPool, n: usize, fault: Point) -> cja::Result<()> {
        let (app, a) = setup(&pool, n).await?;
        let b: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards(name) VALUES('successor') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query("UPDATE leaderboard_rotation SET cursor_id=$1")
            .bind(b)
            .execute(&pool)
            .await?;
        let before = totals(&pool).await?;
        let start = snapshot(&app).await?.now;
        run_with(&app, 0, &|p| async move {
            ensure!(p != fault, "injected");
            Ok(())
        })
        .await?;
        let r = snapshot(&app).await?;
        assert_eq!(r.generation, 1);
        assert_eq!(r.cursor_id, Some(a));
        assert!((start..=r.now).contains(&r.visited_at.unwrap()));
        assert_eq!(totals(&pool).await?, before);
        assert!(stamp(&pool, a).await?.is_none());
        run_scheduled_round(&app, 0).await?;
        run_scheduled_round(&app, 1).await?;
        assert_eq!(snapshot(&app).await?.generation, 1);
        age(&pool).await?;
        run_scheduled_round(&app, 1).await?;
        assert_eq!(snapshot(&app).await?.cursor_id, Some(b));
        assert!(stamp(&pool, b).await?.is_none());
        age(&pool).await?;
        let start = snapshot(&app).await?.now;
        for generation in [2, 2, 3] {
            run_scheduled_round(&app, generation).await?
        }
        let r = snapshot(&app).await?;
        assert_eq!(r.generation, 3);
        assert!((start..=r.now).contains(&stamp(&pool, a).await?.unwrap()));
        assert_eq!(game_sizes(&pool, a).await?, [4, 4]);
        let entries:i64=sqlx::query_scalar("SELECT count(DISTINCT gb.leaderboard_entry_id) FROM game_battlesnakes gb JOIN leaderboard_games lg USING(game_id) WHERE lg.leaderboard_id=$1").bind(a).fetch_one(&pool).await?;
        assert_eq!(entries, n as i64);
        let owners:Vec<i64>=sqlx::query_scalar("SELECT count(DISTINCT b.user_id) FROM game_battlesnakes gb JOIN leaderboard_games lg USING(game_id) JOIN leaderboard_entries e ON e.leaderboard_entry_id=gb.leaderboard_entry_id JOIN battlesnakes b ON b.battlesnake_id=e.battlesnake_id WHERE lg.leaderboard_id=$1 GROUP BY lg.game_id").bind(a).fetch_all(&pool).await?;
        assert_eq!(owners, [4, 4]);
        Ok(())
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retry_after_linked_5(pool: sqlx::PgPool) -> cja::Result<()> {
        failure_case(pool, 5, Point::Linked).await
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retry_after_claimed_5(pool: sqlx::PgPool) -> cja::Result<()> {
        failure_case(pool, 5, Point::Claimed).await
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retry_after_linked_8(pool: sqlx::PgPool) -> cja::Result<()> {
        failure_case(pool, 8, Point::Linked).await
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retry_after_claimed_8(pool: sqlx::PgPool) -> cja::Result<()> {
        failure_case(pool, 8, Point::Claimed).await
    }

    async fn legacy_claim(db: &mut sqlx::PgConnection) -> cja::Result<bool> {
        sqlx::raw_sql("SET LOCAL lock_timeout='1s'; SET LOCAL statement_timeout='5s'; SET LOCAL idle_in_transaction_session_timeout='15s'").execute(&mut *db).await?;
        if sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM cron_pauses WHERE name='LeaderboardMatchmakerJob' AND paused_until>clock_timestamp())").fetch_one(&mut *db).await?{return Ok(false)}
        sqlx::query(
            "SELECT last_run_at FROM crons WHERE name='LeaderboardMatchmakerJob' FOR UPDATE NOWAIT",
        )
        .fetch_one(&mut *db)
        .await?;
        sqlx::query("INSERT INTO jobs(job_id,name,payload,priority,context) VALUES(gen_random_uuid(),'LeaderboardMatchmakerJob','null',0,'cron')").execute(&mut *db).await?;
        sqlx::query(
            "UPDATE crons SET last_run_at=clock_timestamp() WHERE name='LeaderboardMatchmakerJob'",
        )
        .execute(db)
        .await?;
        Ok(true)
    }
    async fn old_cron(pool: &sqlx::PgPool) -> cja::Result<()> {
        sqlx::query("INSERT INTO crons VALUES(gen_random_uuid(),'LeaderboardMatchmakerJob',now()-interval '1 hour',now(),now())").execute(pool).await?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn interrupted_renewal_blocks_workers_until_confirmed(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (app, id) = setup(&pool, 3).await?;
        margin(&pool, 880.).await?;
        let before = snapshot(&app).await?;
        assert!(
            advance_with(&app, SETTLED, &|point| async move {
                ensure!(point != Point::Paused, "crash after renewal commit");
                Ok(())
            })
            .await
            .is_err()
        );
        let mut pending = snapshot(&app).await?;
        assert_eq!(pending.renewal_from, before.pause_until);
        assert_eq!(
            cutover_action(&pending, Duration::ZERO),
            Action::ConfirmRenewal
        );
        pending.now = before.pause_until.unwrap();
        assert_eq!(cutover_action(&pending, Duration::ZERO), Action::Relapse);
        run_scheduled_round(&app, 0).await?;
        assert_eq!(snapshot(&app).await?.generation, 0);
        assert_eq!(
            advance_cutover(&app, Duration::ZERO).await?,
            CutoverPhase::Released
        );
        let confirmed = snapshot(&app).await?;
        assert_eq!(confirmed.drained_at, before.drained_at);
        assert!(confirmed.renewal_from.is_none());
        run_scheduled_round(&app, 0).await?;
        assert_eq!(game_sizes(&pool, id).await?, [3]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn renewal_crossing_expiry_reseeds(pool: sqlx::PgPool) -> cja::Result<()> {
        use tokio::time::timeout;
        let (app, id) = setup(&pool, 3).await?;
        old_cron(&pool).await?;
        margin(&pool, 2.).await?;
        let mut holder = pool.begin().await?;
        sqlx::query(
            "SELECT name FROM cron_pauses WHERE name='LeaderboardMatchmakerJob' FOR UPDATE",
        )
        .fetch_one(&mut *holder)
        .await?;
        let tick = advance_cutover(&app, SETTLED);
        tokio::pin!(tick);
        assert!(timeout(Duration::from_secs(3), &mut tick).await.is_err());
        let mut claim = pool.begin().await?;
        assert!(legacy_claim(&mut claim).await?);
        claim.commit().await?;
        insert_backlog_game(&pool, id, true).await?;
        sqlx::query("DELETE FROM jobs WHERE name='LeaderboardMatchmakerJob'")
            .execute(&pool)
            .await?;
        holder.commit().await?;
        timeout(Duration::from_secs(5), &mut tick).await??;
        advance_cutover(&app, SETTLED).await?;
        let last: Time = sqlx::query_scalar(
            "SELECT max(created_at) FROM leaderboard_games WHERE leaderboard_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(stamp(&pool, id).await?, Some(last));
        assert!(snapshot(&app).await?.renewal_from.is_none());
        run_scheduled_round(&app, 0).await?;
        assert_eq!(snapshot(&app).await?.generation, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn legacy_claim_crossing_activation(pool: sqlx::PgPool) -> cja::Result<()> {
        let app = fresh(&pool).await?;
        old_cron(&pool).await?;
        assert_eq!(
            advance_cutover(&app, Duration::ZERO).await?,
            CutoverPhase::Waiting
        );
        let mut claim = pool.begin().await?;
        assert!(legacy_claim(&mut claim).await?);
        // The uncommitted claim retains ACCESS SHARE through the fence timeout.
        let err = advance_cutover(&app, SETTLED).await.unwrap_err();
        assert!(format!("{err:#}").contains("lock timeout"));
        let r = snapshot(&app).await?;
        assert!(r.matching && !r.activated && r.drained_at.is_none());
        let mut later = pool.begin().await?;
        assert!(!legacy_claim(&mut later).await?);
        later.rollback().await?;
        let fence = advance_cutover(&app, SETTLED);
        tokio::pin!(fence);
        tokio::time::timeout(Duration::from_secs(2),async{
            loop{
                tokio::select!{
                    result=&mut fence=>panic!("fence returned early {result:?}"),
                    waiting=sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM pg_locks WHERE relation='cron_pauses'::regclass AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND mode='AccessExclusiveLock' AND NOT granted)").fetch_one(&pool)=>if waiting.unwrap(){break}
                }
            }
        }).await?;
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT activated_at IS NULL FROM leaderboard_rotation")
                .fetch_one(&pool)
                .await?
        );
        claim.commit().await?;
        assert_eq!(fence.await?, CutoverPhase::Waiting);
        let r = snapshot(&app).await?;
        assert!(r.legacy && r.activated && r.drained_at.is_none());
        assert_eq!(r.generation, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn outstanding_legacy_jobs_block_release_and_are_consumed(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let app = fresh(&pool).await?;
        leaderboard_with_snakes(&pool, 3).await?;
        sqlx::query("INSERT INTO jobs(job_id,name,payload,priority,context,locked_at,locked_by,error_count) SELECT gen_random_uuid(),'LeaderboardMatchmakerJob','null',0,'cron',CASE i WHEN 1 THEN now() WHEN 2 THEN now()-interval '1 day' END,CASE WHEN i IN(1,2) THEN 'worker' END,CASE WHEN i=3 THEN 1 ELSE 0 END FROM generate_series(1,4) i").execute(&pool).await?;
        let before = totals(&pool).await?;
        for left in (1..=4).rev() {
            assert_eq!(advance_cutover(&app, SETTLED).await?, CutoverPhase::Waiting);
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM jobs WHERE name='LeaderboardMatchmakerJob'"
                )
                .fetch_one(&pool)
                .await?,
                left
            );
            cja::jobs::Job::run(&crate::jobs::LeaderboardMatchmakerJob, app.clone()).await?;
            sqlx::query("DELETE FROM jobs WHERE job_id=(SELECT job_id FROM jobs WHERE name='LeaderboardMatchmakerJob' LIMIT 1)").execute(&pool).await?;
        }
        assert_eq!(
            advance_cutover(&app, SETTLED).await?,
            CutoverPhase::Released
        );
        assert_eq!(snapshot(&app).await?.generation, 0);
        assert_eq!(before, totals(&pool).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn existing_operator_pause_is_respected(pool: sqlx::PgPool) -> cja::Result<()> {
        let app = fresh(&pool).await?;
        leaderboard_with_snakes(&pool, 3).await?;
        for expiry in ["tomorrow", "infinity"] {
            sqlx::query("INSERT INTO cron_pauses(name,paused_until) VALUES('LeaderboardMatchmakerJob',$1::text::timestamptz) ON CONFLICT(name) DO UPDATE SET paused_until=excluded.paused_until").bind(expiry).execute(&pool).await?;
            assert_eq!(advance_cutover(&app, SETTLED).await?, CutoverPhase::Waiting);
            let r = snapshot(&app).await?;
            assert!(r.operator && !r.activated && r.pause_until.is_none());
        }
        sqlx::query(
            "UPDATE cron_pauses SET paused_until=now() WHERE name='LeaderboardMatchmakerJob'",
        )
        .execute(&pool)
        .await?;
        advance_cutover(&app, SETTLED).await?;
        margin(&pool, 880.).await?;
        sqlx::query(
            "UPDATE cron_pauses SET paused_until='infinity' WHERE name='LeaderboardMatchmakerJob'",
        )
        .execute(&pool)
        .await?;
        schedule_due_rounds(&app, SETTLED).await?;
        run_scheduled_round(&app, 0).await?;
        let r = snapshot(&app).await?;
        assert!(r.operator && r.drained_at.is_some());
        assert_eq!(r.generation, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn crash_between_cutover_steps_resumes(pool: sqlx::PgPool) -> cja::Result<()> {
        let app = fresh(&pool).await?;
        let id = leaderboard_with_snakes(&pool, 3).await?;
        insert_backlog_game(&pool, id, true).await?;
        insert_backlog_game(&pool, id, true).await?;
        let last: Time = sqlx::query_scalar(
            "SELECT max(created_at) FROM leaderboard_games WHERE leaderboard_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        for fault in [Point::Paused, Point::Fenced] {
            assert!(
                advance_with(&app, SETTLED, &|p| async move {
                    ensure!(p != fault, "crash");
                    Ok(())
                })
                .await
                .is_err()
            );
            let r = snapshot(&app).await?;
            assert_eq!(r.activated, fault == Point::Fenced);
            assert!(r.matching && r.drained_at.is_none());
        }
        advance_cutover(&app, Duration::ZERO).await?;
        let barrier = snapshot(&app).await?.drained_at.unwrap();
        assert_eq!(stamp(&pool, id).await?, Some(last));
        run_scheduled_round(&app, 0).await?;
        assert_eq!(snapshot(&app).await?.generation, 0);
        advance_cutover(&app, Duration::ZERO).await?;
        assert_eq!(snapshot(&app).await?.drained_at, Some(barrier));
        margin(&pool, -1.).await?;
        sqlx::query("UPDATE leaderboards SET matchmaker_last_round_at=clock_timestamp()+interval '1 hour' WHERE leaderboard_id=$1").bind(id).execute(&pool).await?;
        let later = stamp(&pool, id).await?;
        assert!(
            advance_with(&app, SETTLED, &|p| async move {
                ensure!(p != Point::Paused, "stop");
                Ok(())
            })
            .await
            .is_err()
        );
        let r = snapshot(&app).await?;
        assert!(!r.activated && r.drained_at.is_none());
        advance_cutover(&app, SETTLED).await?;
        assert!(snapshot(&app).await?.drained_at.unwrap() > barrier);
        assert_eq!(stamp(&pool, id).await?, later);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rollback_interlock(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 3).await?;
        old_cron(&pool).await?;
        for (generation, seconds) in [(0, 901.), (1, 870.)] {
            margin(&pool, seconds).await?;
            run_scheduled_round(&app, generation).await?;
            let r = snapshot(&app).await?;
            assert!(r.matching);
            assert!(
                r.pause_until.unwrap() - stamp(&pool, id).await?.unwrap()
                    >= TimeDelta::seconds(864)
            );
            for offset in [seconds - 863., -1.] {
                margin(&pool, offset).await?;
                let mut tx = pool.begin().await?;
                assert_eq!(legacy_claim(&mut tx).await?, offset < 0.);
                tx.rollback().await?;
            }
            age(&pool).await?;
            sqlx::query("UPDATE leaderboards SET matchmaker_last_round_at=now()-interval '1 hour'")
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn busy_tick_and_cancelled_worker(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 3).await?;
        schedule_due_rounds(&app, SETTLED).await?;
        let ready = tokio::sync::Notify::new();
        let hook = |p| {
            let ready = &ready;
            async move {
                if p == Point::Linked {
                    ready.notify_one();
                    std::future::pending::<()>().await
                }
                Ok(())
            }
        };
        for seconds in [1000., 890.] {
            margin(&pool, seconds).await?;
            let original = snapshot(&app).await?.pause_until;
            {
                let worker = run_with(&app, 0, &hook);
                tokio::pin!(worker);
                tokio::select! {r=&mut worker=>panic!("worker returned {r:?}"),()=ready.notified()=>{}}
                tokio::time::timeout(Duration::from_secs(2), schedule_due_rounds(&app, SETTLED))
                    .await??;
                assert_eq!(snapshot(&app).await?.pause_until, original);
                assert_eq!(
                    sqlx::query_scalar::<_, i64>(
                        "SELECT count(*) FROM jobs WHERE name='LeaderboardRoundJob'"
                    )
                    .fetch_one(&pool)
                    .await?,
                    1
                );
            }
            // Dropping a SQLx transaction queues rollback on its connection.
            lock_rotation(&app).await?.rollback().await?;
            schedule_due_rounds(&app, SETTLED).await?;
            let r = snapshot(&app).await?;
            assert_eq!(r.generation, 0);
            assert_eq!(r.pause_until != original, seconds < 900.);
            assert!(game_sizes(&pool, id).await?.is_empty());
        }
        margin(&pool, 850.).await?;
        run_scheduled_round(&app, 0).await?;
        assert_eq!(snapshot(&app).await?.generation, 0);
        schedule_due_rounds(&app, SETTLED).await?;
        run_scheduled_round(&app, 0).await?;
        assert_eq!(game_sizes(&pool, id).await?, [3]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failed_visit_persistence_and_replay(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 3).await?;
        let fail = |p| {
            let pool = &pool;
            async move {
                ensure!(p != Point::Linked, "rollback");
                if p == Point::RolledBack {
                    sqlx::query("ALTER TABLE leaderboard_rotation ADD CONSTRAINT reject_failed_visit CHECK (generation=0)").execute(pool).await?;
                }
                Ok(())
            }
        };
        let err = run_with(&app, 0, &fail).await.unwrap_err();
        assert!(format!("{err:#}").contains("reject_failed_visit"));
        assert_eq!(snapshot(&app).await?.generation, 0);
        sqlx::query("ALTER TABLE leaderboard_rotation DROP CONSTRAINT reject_failed_visit")
            .execute(&pool)
            .await?;
        let retry = |p| {
            let app = &app;
            async move {
                ensure!(p != Point::Linked, "failed");
                if p == Point::RolledBack {
                    run_scheduled_round(app, 0).await?
                }
                Ok(())
            }
        };
        run_with(&app, 0, &retry).await?;
        assert_eq!(snapshot(&app).await?.generation, 1);
        assert_eq!(game_sizes(&pool, id).await?, [3]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backlog_consumes_visit_only(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 3).await?;
        let game = insert_backlog_game(&pool, id, true).await?;
        insert_old_unclaimed_job(&pool, game).await?;
        run_scheduled_round(&app, 0).await?;
        assert_eq!(snapshot(&app).await?.generation, 1);
        assert!(stamp(&pool, id).await?.is_none());
        sqlx::query("DELETE FROM jobs WHERE name='GameRunnerJob'")
            .execute(&pool)
            .await?;
        age(&pool).await?;
        run_scheduled_round(&app, 1).await?;
        assert_eq!(game_sizes(&pool, id).await?, [3]);
        Ok(())
    }
    fn make_owned_entry(public_score: f64, owner_id: Uuid) -> MatchmakingEntry {
        MatchmakingEntry {
            entry: LeaderboardEntry {
                public_mu: public_score + 3. * 8.333,
                public_sigma: 8.333,
                leaderboard_entry_id: Uuid::new_v4(),
                leaderboard_id: Uuid::new_v4(),
                season_id: Uuid::new_v4(),
                battlesnake_id: Uuid::new_v4(),
                public_score,
                games_played: 0,
                first_place_finishes: 0,
                non_first_finishes: 0,
                disabled_at: None,
                disabled_reason: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
            owner_id,
        }
    }

    fn make_entry(public_score: f64) -> MatchmakingEntry {
        make_owned_entry(public_score, Uuid::new_v4())
    }

    /// Build a pool whose entry i has score 100 − 0.5·i (so index = rank)
    /// and owner `owners[i]` (equal values = one owner).
    fn ranked_pool(owners: &[usize]) -> Vec<MatchmakingEntry> {
        owners
            .iter()
            .enumerate()
            .map(|(i, &o)| {
                make_owned_entry(100.0 - i as f64 * 0.5, Uuid::from_u64_pair(o as u64, 0))
            })
            .collect()
    }

    /// Assert the round's hard invariants: no game pairs two same-owner
    /// snakes, sizes stay within bounds, and every deferred snake faced only
    /// full or owner-blocked games (the tightness property).
    fn assert_owner_exclusion_invariants(selection: &RoundSelection, match_size: usize) {
        for game in &selection.games {
            let mut owner_ids: Vec<Uuid> = game.iter().map(|p| p.owner_id).collect();
            owner_ids.sort_unstable();
            owner_ids.dedup();
            assert_eq!(owner_ids.len(), game.len(), "same-owner pair in a game");
            assert!(game.len() >= MIN_MATCH_SIZE && game.len() <= match_size);
        }
        for d in &selection.deferred {
            for game in &selection.games {
                let has_room = game.len() < match_size;
                let owner_conflict = game.iter().any(|p| p.owner_id == d.owner_id);
                assert!(
                    !has_room || owner_conflict,
                    "deferred snake had a same-owner-free open game"
                );
            }
        }
    }

    /// Do the two named snakes appear together in some game of the round?
    fn pair_shares_a_game(
        selection: &RoundSelection,
        a: &MatchmakingEntry,
        b: &MatchmakingEntry,
    ) -> bool {
        selection.games.iter().any(|g| {
            g.iter()
                .any(|p| p.entry.leaderboard_entry_id == a.entry.leaderboard_entry_id)
                && g.iter()
                    .any(|p| p.entry.leaderboard_entry_id == b.entry.leaderboard_entry_id)
        })
    }

    fn seeded_rng() -> rand::rngs::StdRng {
        rand::rngs::StdRng::seed_from_u64(42)
    }

    fn assert_round(entries: &[MatchmakingEntry], size: usize, round: &[Vec<MatchmakingEntry>]) {
        use std::collections::HashSet;
        let expected = if entries.len() < MIN_MATCH_SIZE {
            0
        } else {
            entries.len().div_ceil(size)
        };
        assert_eq!(round.len(), expected);
        let mut covered = HashSet::new();
        for game in round {
            assert_eq!(game.len(), size.min(entries.len()));
            let ids: HashSet<_> = game.iter().map(|e| e.entry.leaderboard_entry_id).collect();
            assert_eq!(ids.len(), game.len(), "duplicate snake within a game");
            covered.extend(ids);
        }
        let expected_ids: HashSet<_> = if expected == 0 {
            HashSet::new()
        } else {
            entries
                .iter()
                .map(|e| e.entry.leaderboard_entry_id)
                .collect()
        };
        assert_eq!(covered, expected_ids);
    }

    #[test]
    fn round_shapes_and_coverage() {
        for size in [2, 4] {
            for n in 0..=21 {
                let entries: Vec<_> = (0..n).map(|i| make_entry(i as f64 * 5.0)).collect();
                let round = select_round(&mut seeded_rng(), &entries, size).games;
                assert_round(&entries, size, &round);
            }
        }
    }

    #[test]
    fn seeded_round_fairness() {
        use std::collections::{HashMap, HashSet};
        for (n, size) in [(21, 4), (17, 2), (8, 4)] {
            let entries: Vec<_> = (0..n).map(|i| make_entry((n - i) as f64)).collect();
            let ranks: HashMap<_, _> = entries
                .iter()
                .enumerate()
                .map(|(rank, e)| (e.entry.leaderboard_entry_id, rank))
                .collect();
            for seed in [0, 1, 2, 3, 42] {
                let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
                let mut appearances = vec![0; n];
                let mut opponents: Vec<HashSet<Uuid>> = vec![HashSet::new(); n];
                let mut gap_sum = 0_usize;
                let mut pair_count = 0_usize;
                for _ in 0..100 {
                    let round = select_round(&mut rng, &entries, size).games;
                    assert_round(&entries, size, &round);
                    for game in &round {
                        for (i, left) in game.iter().enumerate() {
                            let left_rank = ranks[&left.entry.leaderboard_entry_id];
                            appearances[left_rank] += 1;
                            for right in game.iter().skip(i + 1) {
                                let right_rank = ranks[&right.entry.leaderboard_entry_id];
                                gap_sum += left_rank.abs_diff(right_rank);
                                pair_count += 1;
                                opponents[left_rank].insert(right.entry.leaderboard_entry_id);
                                opponents[right_rank].insert(left.entry.leaderboard_entry_id);
                            }
                        }
                    }
                }
                let min_games = *appearances.iter().min().unwrap();
                let max_games = *appearances.iter().max().unwrap();
                let mean_gap = gap_sum as f64 / pair_count as f64;
                let min_opponents = opponents.iter().map(HashSet::len).min().unwrap();
                eprintln!(
                    "N={n} size={size} seed={seed}: games={min_games}..{max_games}, mean_rank_gap={mean_gap:.3}, min_opponents={min_opponents}"
                );
                assert!(min_games >= 100 && max_games <= 130);
                assert!(mean_gap <= 4.0);
                assert!(min_opponents >= 6);
            }
        }
    }

    /// DEV-2871: no game ever pairs two snakes of one owner, every snake
    /// plays or defers (never both), and a snake is deferred only when every
    /// game was full or already held one of its owner's snakes.
    ///
    /// First-fit is greedy: walk order alone defers beyond the pigeonhole
    /// floor on this pool at measured rates of 131/20,000 rounds (size 2)
    /// and 1,124/20,000 (size 4) — so deferred emptiness is NOT asserted.
    #[test]
    fn same_owner_snakes_are_never_paired() {
        for match_size in [2, 4] {
            for seed in [0, 1, 2, 42] {
                let entries: Vec<_> = (0..21)
                    .map(|i| {
                        make_owned_entry(100.0 - i as f64, Uuid::from_u64_pair((i % 7) as u64, 0))
                    })
                    .collect();
                let selection = select_round(
                    &mut rand::rngs::StdRng::seed_from_u64(seed),
                    &entries,
                    match_size,
                );
                for game in &selection.games {
                    let mut owner_ids: Vec<Uuid> = game.iter().map(|p| p.owner_id).collect();
                    owner_ids.sort_unstable();
                    owner_ids.dedup();
                    assert_eq!(owner_ids.len(), game.len(), "same-owner pair in a game");
                    let mut ids: Vec<Uuid> =
                        game.iter().map(|p| p.entry.leaderboard_entry_id).collect();
                    ids.sort_unstable();
                    ids.dedup();
                    assert_eq!(ids.len(), game.len(), "duplicate snake in a game");
                    assert!(game.len() >= MIN_MATCH_SIZE && game.len() <= match_size);
                }
                for p in &entries {
                    let id = p.entry.leaderboard_entry_id;
                    let plays = selection
                        .games
                        .iter()
                        .any(|g| g.iter().any(|q| q.entry.leaderboard_entry_id == id));
                    let deferred = selection
                        .deferred
                        .iter()
                        .any(|q| q.entry.leaderboard_entry_id == id);
                    assert!(
                        plays != deferred,
                        "snake must play or be deferred, not both/neither"
                    );
                }
                // Tightness: deferred only when the rule forces it — no
                // surviving game had a free slot without that owner in it.
                for d in &selection.deferred {
                    for game in &selection.games {
                        let has_room = game.len() < match_size;
                        let owner_conflict = game.iter().any(|p| p.owner_id == d.owner_id);
                        assert!(
                            !has_room || owner_conflict,
                            "deferred snake had a same-owner-free open game"
                        );
                    }
                }
            }
        }
    }

    /// The short-handed single-game path keeps the strongest snake per owner
    /// regardless of the caller's input order (sorted first, then deduped).
    #[test]
    fn single_game_path_keeps_one_snake_per_owner() {
        let owner_a = Uuid::from_u64_pair(1, 0);
        let owner_b = Uuid::from_u64_pair(2, 0);
        // Ascending input order: the sort, not the caller, must decide.
        let entries = vec![
            make_owned_entry(10.0, owner_a),
            make_owned_entry(20.0, owner_a),
            make_owned_entry(30.0, owner_b),
        ];
        let selection = select_round(&mut seeded_rng(), &entries, 4);
        assert_eq!(selection.games.len(), 1);
        let game = &selection.games[0];
        assert_eq!(game.len(), 2);
        let scores: Vec<f64> = game.iter().map(|p| p.entry.public_score).collect();
        assert_eq!(
            scores,
            vec![30.0, 20.0],
            "strongest snake per owner, sorted"
        );
        assert_eq!(selection.deferred.len(), 1);
        assert_eq!(selection.deferred[0].entry.public_score, 10.0);
    }

    /// Two same-owner snakes on a match-size-2 league defer — the ladder
    /// pauses instead of scheduling a colluding duel.
    #[test]
    fn duels_two_same_owner_snakes_defer() {
        let owner = Uuid::from_u64_pair(3, 0);
        let entries = vec![make_owned_entry(10.0, owner), make_owned_entry(9.0, owner)];
        let selection = select_round(&mut seeded_rng(), &entries, 2);
        assert!(selection.games.is_empty());
        assert_eq!(selection.deferred.len(), 2);
    }

    /// An owner with more snakes than games defers exactly the floor
    /// (count(A) − games), never more than the rule forces on this pool.
    #[test]
    fn owner_excess_defers_only_the_floor() {
        let owner_a = Uuid::from_u64_pair(1, 0);
        let owner_b = Uuid::from_u64_pair(2, 0);
        let entries = vec![
            make_owned_entry(10.0, owner_a),
            make_owned_entry(9.0, owner_a),
            make_owned_entry(8.0, owner_a),
            make_owned_entry(7.0, owner_b),
        ];
        let selection = select_round(&mut seeded_rng(), &entries, 2);
        assert_eq!(selection.games.len(), 1);
        let game = &selection.games[0];
        assert_eq!(game.len(), 2);
        assert!(game.iter().any(|p| p.owner_id == owner_a));
        assert!(game.iter().any(|p| p.owner_id == owner_b));
        assert_eq!(selection.deferred.len(), 2);
        assert!(selection.deferred.iter().all(|d| d.owner_id == owner_a));
    }

    /// DEV-2871 coordinator revision: the live collusion shape — the
    /// ladder's #1 and #2 snakes share an owner (on Standard 11x11 today,
    /// #1 Phobos Phlox and #2 Deimos Denim are both skalermo's). They must
    /// never land in the same game, on any seed.
    #[test]
    fn top_two_same_owner_never_share_a_game() {
        // 7 entries, match_size 4: one regular 4-slot group plus a
        // remainder game. The displaced #2 can legitimately defer (a
        // 7-snake pool with one 4-slot group), so only the hard invariants
        // are asserted on this scenario.
        let owners: Vec<usize> = (0..7).map(|i| if i < 2 { 0 } else { i }).collect();
        let entries = ranked_pool(&owners);
        for seed in 0..500u64 {
            let selection = select_round(&mut rand::rngs::StdRng::seed_from_u64(seed), &entries, 4);
            assert_owner_exclusion_invariants(&selection, 4);
            assert!(
                !pair_shares_a_game(&selection, &entries[0], &entries[1]),
                "#1 and #2 shared a game (seed {seed})"
            );
        }

        // 10 entries, match_size 2: five full games, no remainder game —
        // the pair splits across the first two games and nothing defers
        // (0 of 20,000 seeds in the coordinator's harness).
        let owners: Vec<usize> = (0..10).map(|i| if i < 2 { 0 } else { i }).collect();
        let entries = ranked_pool(&owners);
        for seed in 0..500u64 {
            let selection = select_round(&mut rand::rngs::StdRng::seed_from_u64(seed), &entries, 2);
            assert_owner_exclusion_invariants(&selection, 2);
            assert!(
                !pair_shares_a_game(&selection, &entries[0], &entries[1]),
                "#1 and #2 shared a game (seed {seed})"
            );
            assert!(
                selection.deferred.is_empty(),
                "seed {seed} deferred {} snakes; one same-owner pair in a full \
                 10-snake match-size-2 pool always schedules",
                selection.deferred.len()
            );
        }
    }

    /// DEV-2871 coordinator revision: first-fit only ever displaces a snake
    /// down-band, so an owner with several snakes clustered at the BOTTOM
    /// of the ladder has no group left below and starves (today that hits
    /// byte-the-bot's four DEV-1954 probes — up to 79% of Royale rounds).
    /// The swap repair places them: nothing defers on these prod-shaped
    /// layouts, structurally — every other group is swap-eligible. (Plan-2
    /// first-fit deferred in 19,848 / 19,998 / 6,495 of 20,000 rounds on
    /// them.) If any seed defers, find the mechanism — do not change seeds
    /// and do not weaken this assertion.
    #[test]
    fn bottom_clustered_owner_is_not_starved() {
        // (match_size, owner per rank; rank = 0-based ladder position)
        let layouts: Vec<(usize, Vec<usize>)> = vec![
            // Standard-shaped, n=123: the #1/#2 collusion pair plus a
            // 4-snake owner at 1-based ranks 116-119.
            {
                let mut owners: Vec<usize> = (0..123).collect();
                owners[1] = 0;
                owners[115..119].fill(115);
                (4, owners)
            },
            // Royale-shaped, n=81: one owner holds 1-based ranks
            // 77, 79, 80, 81.
            {
                let mut owners: Vec<usize> = (0..81).collect();
                for r in [76usize, 78, 79, 80] {
                    owners[r] = 76;
                }
                (4, owners)
            },
            // Duels-shaped, n=120: one owner holds 1-based ranks 115-118.
            {
                let mut owners: Vec<usize> = (0..120).collect();
                owners[114..118].fill(114);
                (2, owners)
            },
        ];
        for (match_size, owners) in &layouts {
            let entries = ranked_pool(owners);
            for seed in 0..500u64 {
                let selection = select_round(
                    &mut rand::rngs::StdRng::seed_from_u64(seed),
                    &entries,
                    *match_size,
                );
                assert_owner_exclusion_invariants(&selection, *match_size);
                assert!(
                    selection.deferred.is_empty(),
                    "seed {seed} starved a bottom-clustered snake ({} deferred)",
                    selection.deferred.len()
                );
            }
        }
    }

    proptest! {
        #[test]
        fn matchmaker_never_pairs_same_owner_snakes(
            owners in proptest::collection::vec(0u32..=10, 0..=40),
            match_size in proptest::sample::select(vec![2usize, 4usize]),
            seed in 0u64..=16,
        ) {
            let entries: Vec<MatchmakingEntry> = owners.iter().enumerate()
                .map(|(i, &o)| make_owned_entry(100.0 - i as f64 * 0.5, Uuid::from_u64_pair(o as u64, 0)))
                .collect();
            let selection = select_round(&mut rand::rngs::StdRng::seed_from_u64(seed), &entries, match_size);
            if entries.len() < MIN_MATCH_SIZE {
                prop_assert!(selection.games.is_empty() && selection.deferred.is_empty());
                return Ok(());
            }
            for game in &selection.games {
                let mut owner_ids: Vec<Uuid> = game.iter().map(|p| p.owner_id).collect();
                owner_ids.sort_unstable();
                owner_ids.dedup();
                prop_assert_eq!(owner_ids.len(), game.len(), "same-owner pair in a game");
                let mut ids: Vec<Uuid> = game.iter().map(|p| p.entry.leaderboard_entry_id).collect();
                ids.sort_unstable();
                ids.dedup();
                prop_assert_eq!(ids.len(), game.len(), "duplicate snake in a game");
                prop_assert!(game.len() >= MIN_MATCH_SIZE && game.len() <= match_size);
            }
            for p in &entries {
                let id = p.entry.leaderboard_entry_id;
                let plays = selection.games.iter().any(|g| g.iter().any(|q| q.entry.leaderboard_entry_id == id));
                let deferred = selection.deferred.iter().any(|q| q.entry.leaderboard_entry_id == id);
                prop_assert!(plays != deferred, "snake must play or be deferred, not both/neither");
            }
            // deferred only when the rule forces it: no game had a free slot
            // without a same-owner snake in it
            for d in &selection.deferred {
                for game in &selection.games {
                    let has_room = game.len() < match_size;
                    let owner_conflict = game.iter().any(|p| p.owner_id == d.owner_id);
                    prop_assert!(!has_room || owner_conflict,
                        "deferred snake had a same-owner-free open game");
                }
            }
        }
    }

    async fn leaderboard_with_snakes(pool: &sqlx::PgPool, snake_count: usize) -> cja::Result<Uuid> {
        // One user per snake: the same-owner exclusion must leave these
        // rounds byte-identical to the owner-blind algorithm.
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ('mm-test') RETURNING leaderboard_id",
        )
        .fetch_one(pool)
        .await?;
        for i in 0..snake_count {
            let user_id = sqlx::query_scalar!(
                "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
                format!("mm-owner-{i}"),
            )
            .fetch_one(pool)
            .await?;
            let battlesnake_id = sqlx::query_scalar!(
                "INSERT INTO battlesnakes (user_id, name, url)
                 VALUES ($1, $2, 'http://example.com/snake')
                 RETURNING battlesnake_id",
                user_id,
                format!("mm-snake-{i}"),
            )
            .fetch_one(pool)
            .await?;
            leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
                .await?
                .expect("live snake joins");
        }
        Ok(leaderboard_id)
    }

    // Scope the seed to one scheduled call, including across transaction awaits.
    tokio::task_local! {
        static ROUND_SEED: u64;
    }

    pub(super) fn round_rng() -> rand::rngs::StdRng {
        ROUND_SEED
            .try_with(|&seed| rand::rngs::StdRng::seed_from_u64(seed))
            .unwrap_or_else(|_| rand::rngs::StdRng::from_entropy())
    }

    fn roster_ids(selection: &RoundSelection, map_id: impl Fn(Uuid) -> Uuid) -> Vec<Vec<Uuid>> {
        selection
            .games
            .iter()
            .map(|game| {
                game.iter()
                    .map(|p| map_id(p.entry.leaderboard_entry_id))
                    .collect()
            })
            .collect()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn scheduled_public_order_preserves_bottom_cluster(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        use rand::rngs::StdRng;
        use std::collections::HashMap;

        let (app, id) = setup(&pool, 19).await?;
        let ids = sqlx::query_scalar::<_, Uuid>(
            "SELECT leaderboard_entry_id FROM leaderboard_entries
             WHERE leaderboard_id = $1 ORDER BY leaderboard_entry_id",
        )
        .bind(id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(ids.len(), 19);
        // A permutation of UUID order. As n increases, both μ and the retired
        // score increase, but μ − 3σ = 22 − n/2 decreases.
        let by_rank: Vec<_> = (0..ids.len())
            .map(|i| ids[(7 * i + 5) % ids.len()])
            .collect();
        sqlx::query(
            "UPDATE leaderboard_entries e
             SET public_mu = 25 + n * 0.25, public_sigma = 1 + n * 0.25, display_score = n
             FROM unnest($1::uuid[]) WITH ORDINALITY AS ranks(entry_id, n)
             WHERE e.leaderboard_entry_id = ranks.entry_id",
        )
        .bind(&by_rank)
        .execute(&pool)
        .await?;
        sqlx::query(
            "UPDATE battlesnakes SET user_id = (
                 SELECT b.user_id FROM leaderboard_entries e JOIN battlesnakes b USING (battlesnake_id)
                 WHERE e.leaderboard_entry_id = $1
             ) WHERE battlesnake_id IN (
                 SELECT battlesnake_id FROM leaderboard_entries WHERE leaderboard_entry_id = ANY($2)
             )",
        )
        .bind(by_rank[15])
        .bind(&by_rank[15..])
        .execute(&pool)
        .await?;
        let mut entries = leaderboard::get_active_entries_with_owners(&pool, id).await?;
        assert_eq!(
            entries
                .iter()
                .map(|p| p.entry.leaderboard_entry_id)
                .collect::<Vec<_>>(),
            by_rank
        );
        // The scheduled query supplies sorted input. Also exercise the selector
        // directly with a different order so it must perform its own sort.
        entries.sort_by_key(|p| p.entry.leaderboard_entry_id);

        // In the reference pool, score, μ and ascending UUID all agree on rank.
        // Translate to fixture IDs only after selecting the expected games.
        let owners: Vec<_> = (0..19).map(|i| i.min(15)).collect();
        let mut reference = ranked_pool(&owners);
        for (p, &entry_id) in reference.iter_mut().zip(&ids) {
            p.entry.leaderboard_entry_id = entry_id;
        }
        let fixture_ids: HashMap<_, _> = ids.into_iter().zip(by_rank.iter().copied()).collect();
        let mut previous_games = Vec::new();
        let mut misses = [0; 19];
        for generation in 0..32 {
            let seed = generation as u64;
            let expected = select_round(&mut StdRng::seed_from_u64(seed), &reference, 4);
            assert!(expected.deferred.is_empty());
            let mut groups = roster_ids(&expected, |id| fixture_ids[&id]);
            let selected = select_round(&mut StdRng::seed_from_u64(seed), &entries, 4);
            assert_owner_exclusion_invariants(&selected, 4);
            assert!(selected.deferred.is_empty());
            assert_eq!(
                roster_ids(&selected, |id| id),
                groups,
                "permuted input, seed {seed}"
            );

            // The remainder game starts with three reserved seats, then one filler.
            // Save those roles before normalizing unordered database rosters.
            let remainder = groups.last().unwrap().clone();
            for group in &mut groups {
                group.sort_unstable();
            }
            groups.sort_unstable();

            age(&pool).await?;
            sqlx::query(
                "UPDATE leaderboards SET matchmaker_last_round_at = now() - interval '1 hour'
                 WHERE leaderboard_id = $1",
            )
            .bind(id)
            .execute(&pool)
            .await?;
            ROUND_SEED
                .scope(seed, run_scheduled_round(&app, generation))
                .await?;
            let games = sqlx::query_as::<_, (Uuid, Vec<Uuid>, i64)>(
                "SELECT lg.game_id, array_agg(gb.leaderboard_entry_id ORDER BY gb.leaderboard_entry_id),
                        count(DISTINCT b.user_id)
                 FROM leaderboard_games lg
                 LEFT JOIN game_battlesnakes gb ON gb.game_id = lg.game_id
                 LEFT JOIN leaderboard_entries e ON e.leaderboard_entry_id = gb.leaderboard_entry_id
                 LEFT JOIN battlesnakes b ON b.battlesnake_id = e.battlesnake_id
                 WHERE lg.leaderboard_id = $1 AND NOT (lg.game_id = ANY($2))
                 GROUP BY lg.game_id",
            )
            .bind(id)
            .bind(&previous_games)
            .fetch_all(&pool)
            .await?;
            assert_eq!(games.len(), 5, "generation {generation}");
            let mut persisted = Vec::new();
            let mut appearances = HashMap::new();
            for (game, roster, owner_count) in games {
                previous_games.push(game);
                assert_eq!(roster.len(), 4);
                assert_eq!(owner_count, 4, "duplicate owner in {game}");
                for &entry in &roster {
                    *appearances.entry(entry).or_insert(0) += 1;
                }
                persisted.push(roster);
            }
            persisted.sort_unstable();
            assert_eq!(persisted, groups, "scheduled generation {generation}");
            assert_eq!(appearances.len(), 19);
            for reserved in &remainder[..3] {
                assert_eq!(appearances[reserved], 1);
            }
            assert_eq!(appearances[&remainder[3]], 2, "expected repeated filler");
            for (rank, entry) in by_rank.iter().enumerate() {
                if !appearances.contains_key(entry) {
                    misses[rank] += 1;
                }
            }
        }
        assert_eq!(
            misses.iter().max(),
            Some(&0),
            "missed rounds by rank: {misses:?}"
        );
        Ok(())
    }

    async fn game_sizes(pool: &sqlx::PgPool, leaderboard_id: Uuid) -> cja::Result<Vec<i64>> {
        // Matchmaker rows carry leaderboard_entry_id only (battlesnake_id
        // stays NULL and is resolved via JOIN), so count rows, not that column.
        let sizes = sqlx::query_scalar!(
            r#"SELECT COUNT(*) as "size!"
             FROM leaderboard_games lg
             JOIN game_battlesnakes gb ON gb.game_id = lg.game_id
             WHERE lg.leaderboard_id = $1
             GROUP BY lg.game_id"#,
            leaderboard_id,
        )
        .fetch_all(pool)
        .await?;
        Ok(sizes)
    }

    /// A pool short of the configured match size still gets games — sized to the pool.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn matchmaker_creates_short_handed_games(pool: sqlx::PgPool) -> cja::Result<()> {
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        let leaderboard_id = leaderboard_with_snakes(&pool, 3).await?;

        let lb = leaderboard::get_leaderboard_by_id(&pool, leaderboard_id)
            .await?
            .expect("test leaderboard exists");
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;

        let sizes = game_sizes(&pool, leaderboard_id).await?;
        assert_eq!(sizes, vec![3], "one short-handed game uses the whole pool");
        Ok(())
    }

    /// Below MIN_MATCH_SIZE the matchmaker pauses instead of erroring.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn matchmaker_pauses_below_min_match_size(pool: sqlx::PgPool) -> cja::Result<()> {
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        let leaderboard_id = leaderboard_with_snakes(&pool, 1).await?;

        let lb = leaderboard::get_leaderboard_by_id(&pool, leaderboard_id)
            .await?
            .expect("test leaderboard exists");
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;

        assert!(game_sizes(&pool, leaderboard_id).await?.is_empty());
        Ok(())
    }

    /// Seed `owners` users with `per_owner` snakes each on the named league,
    /// display scores clustered per owner (owner o's snakes hold adjacent
    /// ranks — the collusion shape DEV-2871 guards against). Returns every
    /// entry id.
    async fn clustered_owner_pool(
        pool: &sqlx::PgPool,
        name: &str,
        owners: usize,
        per_owner: usize,
    ) -> cja::Result<std::collections::HashSet<Uuid>> {
        let leaderboard_id = sqlx::query_scalar!(
            "SELECT leaderboard_id FROM leaderboards WHERE name = $1",
            name,
        )
        .fetch_one(pool)
        .await?;
        let mut ids = std::collections::HashSet::new();
        for o in 0..owners {
            let user_id = sqlx::query_scalar!(
                "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
                format!("mm-clustered-owner-{o}"),
            )
            .fetch_one(pool)
            .await?;
            for i in 0..per_owner {
                let battlesnake_id = sqlx::query_scalar!(
                    "INSERT INTO battlesnakes (user_id, name, url)
                     VALUES ($1, $2, 'http://example.com/snake')
                     RETURNING battlesnake_id",
                    user_id,
                    format!("mm-clustered-{o}-{i}"),
                )
                .fetch_one(pool)
                .await?;
                let entry = leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
                    .await?
                    .expect("live snake joins");
                sqlx::query(
                    "UPDATE leaderboard_entries SET public_mu = $2::float8 + 3 * public_sigma, display_score = -$2
                     WHERE leaderboard_entry_id = $1",
                ).bind(entry.leaderboard_entry_id).bind(100.0 - (o * per_owner + i) as f64)
                .execute(pool)
                .await?;
                ids.insert(entry.leaderboard_entry_id);
            }
        }
        Ok(ids)
    }

    /// DEV-2871: a leaderboard game must never contain two snakes owned by
    /// the same arena user — clustered same-owner ranks (the collusion
    /// shape) must not land in one game, across repeated rounds.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn same_owner_snakes_never_share_a_leaderboard_game(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let ids = clustered_owner_pool(&pool, "Standard 11x11", 4, 5).await?;
        let leaderboard_id = sqlx::query_scalar!(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
        )
        .fetch_one(&pool)
        .await?;
        let lb = leaderboard::get_leaderboard_by_id(&pool, leaderboard_id)
            .await?
            .expect("test leaderboard exists");
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        // Two rounds: fresh jitter each, so a lucky first round can't hide a pair.
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;

        // Matchmaker rows carry leaderboard_entry_id only (battlesnake_id
        // stays NULL and is resolved via JOIN), so resolve the snake through
        // leaderboard_entries — never gb.battlesnake_id.
        let conflict_games: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "conflict_games!" FROM (
                SELECT lg.game_id, b.user_id
                FROM leaderboard_games lg
                JOIN game_battlesnakes gb ON gb.game_id = lg.game_id
                JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
                JOIN battlesnakes b ON b.battlesnake_id = le.battlesnake_id
                WHERE lg.leaderboard_id = $1
                GROUP BY lg.game_id, b.user_id
                HAVING COUNT(*) > 1
            ) conflicts"#,
            leaderboard_id,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            conflict_games, 0,
            "a leaderboard game paired two snakes of one owner"
        );

        let games: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(DISTINCT lg.game_id) AS "games!" FROM leaderboard_games lg
             WHERE lg.leaderboard_id = $1"#,
            leaderboard_id,
        )
        .fetch_one(&pool)
        .await?;
        assert!(games > 0, "the rule must not freeze the ladder");

        let covered: std::collections::HashSet<Uuid> = sqlx::query_scalar!(
            "SELECT DISTINCT gb.leaderboard_entry_id FROM leaderboard_games lg
             JOIN game_battlesnakes gb ON gb.game_id = lg.game_id
             WHERE lg.leaderboard_id = $1",
            leaderboard_id,
        )
        .fetch_all(&pool)
        .await?
        .into_iter()
        .flatten()
        .collect();
        assert_eq!(covered, ids, "every snake must appear in some game");
        Ok(())
    }

    /// DEV-2871: two snakes of one owner on a match-size-2 league defer
    /// rather than pairing — the ladder pauses instead of scheduling a
    /// colluding duel.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn duels_same_owner_pair_defers_instead_of_pairing(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let user_id = sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ('mm-duel-owner') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await?;
        let leaderboard_id = sqlx::query_scalar!(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Duels 11x11'",
        )
        .fetch_one(&pool)
        .await?;
        for i in 0..2 {
            let battlesnake_id = sqlx::query_scalar!(
                "INSERT INTO battlesnakes (user_id, name, url)
                 VALUES ($1, $2, 'http://example.com/snake')
                 RETURNING battlesnake_id",
                user_id,
                format!("mm-duel-{i}"),
            )
            .fetch_one(&pool)
            .await?;
            leaderboard::get_or_create_entry(&pool, leaderboard_id, battlesnake_id)
                .await?
                .expect("live snake joins");
        }
        let lb = leaderboard::get_leaderboard_by_id(&pool, leaderboard_id)
            .await?
            .expect("test leaderboard exists");
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert!(
            game_sizes(&pool, leaderboard_id).await?.is_empty(),
            "a same-owner pair must defer, not play"
        );
        Ok(())
    }

    async fn seeded_mode(
        pool: &sqlx::PgPool,
        name: &str,
        snake_count: usize,
    ) -> cja::Result<(Leaderboard, std::collections::HashSet<Uuid>)> {
        let lb = sqlx::query_as!(
            Leaderboard,
            r#"SELECT leaderboard_id, name, game_type, board_size, match_size,
                      visibility as "visibility: crate::models::battlesnake::Visibility",
                      disabled_at, created_at, updated_at
               FROM leaderboards WHERE name = $1"#,
            name,
        )
        .fetch_one(pool)
        .await?;
        // One user per snake: the same-owner exclusion must leave these
        // rounds byte-identical to the owner-blind algorithm.
        let mut ids = std::collections::HashSet::new();
        for i in 0..snake_count {
            let user_id = sqlx::query_scalar!(
                "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
                format!("mode-owner-{i}"),
            )
            .fetch_one(pool)
            .await?;
            let battlesnake_id = sqlx::query_scalar!(
                "INSERT INTO battlesnakes (user_id, name, url)
                 VALUES ($1, $2, 'http://example.com/snake') RETURNING battlesnake_id",
                user_id,
                format!("mode-snake-{i}"),
            )
            .fetch_one(pool)
            .await?;
            let entry = leaderboard::get_or_create_entry(pool, lb.leaderboard_id, battlesnake_id)
                .await?
                .expect("live snake joins");
            ids.insert(entry.leaderboard_entry_id);
        }
        Ok((lb, ids))
    }

    async fn assert_created_round(
        pool: &sqlx::PgPool,
        lb: &Leaderboard,
        expected_ids: &std::collections::HashSet<Uuid>,
        expected_games: usize,
        expected_size: usize,
    ) -> cja::Result<()> {
        use std::collections::{HashMap, HashSet};
        let rows = sqlx::query!(
            r#"SELECT g.game_id, g.game_type, g.board_size, g.enqueued_at,
                      gb.leaderboard_entry_id
               FROM leaderboard_games lg
               JOIN games g ON g.game_id = lg.game_id
               JOIN game_battlesnakes gb ON gb.game_id = g.game_id
               WHERE lg.leaderboard_id = $1"#,
            lb.leaderboard_id,
        )
        .fetch_all(pool)
        .await?;
        assert!(!rows.is_empty(), "a round must produce participant rows");
        let mut games: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        let mut covered = HashSet::new();
        for row in rows {
            assert_eq!(row.game_type, lb.game_type);
            assert_eq!(row.board_size, lb.board_size);
            assert!(
                row.enqueued_at.is_none(),
                "a held round game isn't enqueued until the dispatcher enqueues its runner"
            );
            let id = row.leaderboard_entry_id.expect("ranked game participant");
            games.entry(row.game_id).or_default().push(id);
            covered.insert(id);
        }
        assert_eq!(games.len(), expected_games);
        for ids in games.values() {
            assert_eq!(ids.len(), expected_size);
            assert_eq!(ids.iter().copied().collect::<HashSet<_>>().len(), ids.len());
        }
        assert_eq!(&covered, expected_ids);
        Ok(())
    }

    async fn mode_round(
        pool: sqlx::PgPool,
        name: &str,
        game_type: &str,
        match_size: i32,
        snake_count: usize,
        expected_games: usize,
    ) -> cja::Result<()> {
        let (lb, ids) = seeded_mode(&pool, name, snake_count).await?;
        assert_eq!(lb.match_size, match_size);
        assert_eq!(lb.game_type, game_type);
        assert_eq!(lb.board_size, "11x11");
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_created_round(&pool, &lb, &ids, expected_games, match_size as usize).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn standard_round(pool: sqlx::PgPool) -> cja::Result<()> {
        mode_round(pool, "Standard 11x11", "Standard", 4, 21, 6).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retired_snake_is_not_scheduled_and_unretirement_restores_eligibility(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        use crate::models::battlesnake::{
            self, RetireBattlesnakeOutcome, UnretireBattlesnakeOutcome,
        };
        let (lb, entries) = seeded_mode(&pool, "Standard 11x11", 5).await?;
        let retired_entry = *entries.iter().next().unwrap();
        let (snake, owner): (Uuid, Uuid) = sqlx::query_as(
            "SELECT b.battlesnake_id, b.user_id FROM leaderboard_entries le JOIN battlesnakes b ON b.battlesnake_id = le.battlesnake_id WHERE le.leaderboard_entry_id = $1",
        )
        .bind(retired_entry)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            battlesnake::retire_battlesnake(&pool, snake, owner).await?,
            RetireBattlesnakeOutcome::Retired {
                withdrawn_registrations: 0
            }
        );
        let active = leaderboard::get_active_entries(&pool, lb.leaderboard_id).await?;
        assert_eq!(active.len(), 4);
        assert!(!active.iter().any(|entry| entry.battlesnake_id == snake));
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        let scheduled: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM leaderboard_games lg JOIN game_battlesnakes gb ON gb.game_id = lg.game_id WHERE lg.leaderboard_id = $1 AND gb.leaderboard_entry_id = $2",
        )
        .bind(lb.leaderboard_id)
        .bind(retired_entry)
        .fetch_one(&pool)
        .await?;
        assert_eq!(scheduled, 0);
        assert_created_round(
            &pool,
            &lb,
            &entries
                .difference(&std::collections::HashSet::from([retired_entry]))
                .copied()
                .collect(),
            1,
            4,
        )
        .await?;
        assert_eq!(
            battlesnake::unretire_battlesnake(&pool, snake, owner).await?,
            UnretireBattlesnakeOutcome::Unretired
        );
        assert!(
            leaderboard::get_active_entries(&pool, lb.leaderboard_id)
                .await?
                .iter()
                .any(|entry| entry.battlesnake_id == snake)
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn stale_only_group_is_a_skip(pool: sqlx::PgPool) -> cja::Result<()> {
        let (app, id) = setup(&pool, 3).await?;
        let lb = leaderboard::get_leaderboard_by_id(&pool, id)
            .await?
            .unwrap();
        let mut tx = pool.begin().await?;
        let other = pool.clone();
        let outcome = round_core(
            &app,
            &lb,
            &mut tx,
            move |groups| async move {
                assert_eq!(groups.len(), 1);
                sqlx::query("UPDATE battlesnakes SET retired_at=now() WHERE battlesnake_id=$1")
                    .bind(groups[0][0].entry.battlesnake_id)
                    .execute(&other)
                    .await?;
                Ok(groups)
            },
            &noop,
        )
        .await?;
        assert!(matches!(outcome, Outcome::Skipped(_)));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn stale_selected_group_is_skipped_but_next_group_runs(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        use crate::models::battlesnake::{self, RetireBattlesnakeOutcome};
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 8).await?;
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        let retire_pool = pool.clone();
        run_leaderboard_round(&app_state, &lb, move |round| async move {
            assert_eq!(round.len(), 2);
            let stale_snake = round[0][0].entry.battlesnake_id;
            let owner: Uuid =
                sqlx::query_scalar("SELECT user_id FROM battlesnakes WHERE battlesnake_id = $1")
                    .bind(stale_snake)
                    .fetch_one(&retire_pool)
                    .await?;
            assert_eq!(
                battlesnake::retire_battlesnake(&retire_pool, stale_snake, owner).await?,
                RetireBattlesnakeOutcome::Retired {
                    withdrawn_registrations: 0
                }
            );
            Ok(round)
        })
        .await?;
        let stale_snake: Uuid = sqlx::query_scalar(
            "SELECT battlesnake_id FROM battlesnakes WHERE retired_at IS NOT NULL",
        )
        .fetch_one(&pool)
        .await?;
        let created: Uuid =
            sqlx::query_scalar("SELECT game_id FROM leaderboard_games WHERE leaderboard_id = $1")
                .bind(lb.leaderboard_id)
                .fetch_one(&pool)
                .await?;
        let participants: Vec<Uuid> = sqlx::query_scalar(
            "SELECT le.battlesnake_id FROM game_battlesnakes gb JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id WHERE gb.game_id = $1",
        )
        .bind(created)
        .fetch_all(&pool)
        .await?;
        assert_eq!(participants.len(), 4);
        assert!(!participants.contains(&stale_snake));
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM leaderboard_games WHERE leaderboard_id = $1")
                .bind(lb.leaderboard_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(games, 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn duels_round(pool: sqlx::PgPool) -> cja::Result<()> {
        mode_round(pool, "Duels 11x11", "Standard", 2, 17, 9).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn royale_round(pool: sqlx::PgPool) -> cja::Result<()> {
        mode_round(pool, "Royale 11x11", "Royale", 4, 12, 3).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn constrictor_round(pool: sqlx::PgPool) -> cja::Result<()> {
        mode_round(pool, "Constrictor 11x11", "Constrictor", 4, 8, 2).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn disabled_entries_do_not_join_round(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, mut ids) = seeded_mode(&pool, "Standard 11x11", 6).await?;
        let disabled = *ids.iter().next().unwrap();
        sqlx::query!(
            "UPDATE leaderboard_registrations r SET disabled_at = NOW(), disabled_reason = 'test' FROM leaderboard_entries le WHERE le.leaderboard_entry_id = $1 AND r.leaderboard_id = le.leaderboard_id AND r.battlesnake_id = le.battlesnake_id",
            disabled,
        )
        .execute(&pool)
        .await?;
        ids.remove(&disabled);
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_created_round(&pool, &lb, &ids, 2, 4).await
    }

    async fn insert_backlog_game(
        pool: &sqlx::PgPool,
        leaderboard_id: Uuid,
        enqueued: bool,
    ) -> cja::Result<Uuid> {
        let game_id = sqlx::query_scalar!(
            "INSERT INTO games (board_size, game_type, enqueued_at)
             VALUES ('11x11', 'Standard', CASE WHEN $1 THEN NOW() ELSE NULL END)
             RETURNING game_id",
            enqueued,
        )
        .fetch_one(pool)
        .await?;
        sqlx::query!(
            "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id) VALUES ($1, $2, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1))",
            leaderboard_id,
            game_id,
        )
        .execute(pool)
        .await?;
        Ok(game_id)
    }

    async fn insert_old_unclaimed_job(pool: &sqlx::PgPool, game_id: Uuid) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO jobs (job_id, name, payload, priority, context, created_at)
             VALUES (gen_random_uuid(), 'GameRunnerJob', jsonb_build_object('game_id', $1::text), 0, 'test', clock_timestamp() - interval '31 seconds')",
            game_id.to_string(),
        ).execute(pool).await?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn waiting_backlog_skips_then_running_allows_round(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, ids) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let game_id = insert_backlog_game(&pool, lb.leaderboard_id, true).await?;
        insert_old_unclaimed_job(&pool, game_id).await?;
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_eq!(game_sizes(&pool, lb.leaderboard_id).await?.len(), 0);
        sqlx::query!(
            "UPDATE games SET status = 'running' WHERE game_id = $1",
            game_id
        )
        .execute(&pool)
        .await?;
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_created_round(&pool, &lb, &ids, 1, 4).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn old_waiting_game_does_not_block_round(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, ids) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let game_id = insert_backlog_game(&pool, lb.leaderboard_id, true).await?;
        let old_enqueued_at = chrono::Utc::now()
            - chrono::Duration::seconds((2 * MATCHMAKER_INTERVAL_SECS + 1) as i64);
        sqlx::query!(
            "UPDATE games SET enqueued_at = $1 WHERE game_id = $2",
            old_enqueued_at,
            game_id,
        )
        .execute(&pool)
        .await?;

        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_created_round(&pool, &lb, &ids, 1, 4).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn other_ladder_backlog_does_not_block(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, ids) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let other = sqlx::query_scalar!(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Duels 11x11'",
        )
        .fetch_one(&pool)
        .await?;
        let other_game = insert_backlog_game(&pool, other, true).await?;
        insert_old_unclaimed_job(&pool, other_game).await?;
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_created_round(&pool, &lb, &ids, 1, 4).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn claimed_old_job_does_not_block_new_round(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, ids) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let game_id = insert_backlog_game(&pool, lb.leaderboard_id, true).await?;
        insert_old_unclaimed_job(&pool, game_id).await?;
        sqlx::query!(
            "UPDATE jobs SET locked_at = clock_timestamp(), locked_by = 'test-worker'
            WHERE name = 'GameRunnerJob' AND payload->>'game_id' = $1",
            game_id.to_string()
        )
        .execute(&pool)
        .await?;
        let app = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        assert_created_round(&pool, &lb, &ids, 1, 4).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn unenqueued_waiting_game_does_not_block(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, ids) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        insert_backlog_game(&pool, lb.leaderboard_id, false).await?;
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_created_round(&pool, &lb, &ids, 1, 4).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn held_rounds_dispatch_once_and_same_ladder_never_overlap(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let limited_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect_with((*pool.connect_options()).clone())
            .await?;
        let app = crate::state::AppState::test_from_pool(limited_pool);
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        let games = sqlx::query_scalar!(
            "SELECT g.game_id FROM games g JOIN leaderboard_games lg ON lg.game_id = g.game_id
             WHERE lg.leaderboard_id = $1 ORDER BY g.created_at, g.game_id",
            lb.leaderboard_id
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(games.len(), 2, "a held round must not skip the next round");
        let (left, right) = tokio::join!(
            dispatch_pending_ladder_games(&app),
            dispatch_pending_ladder_games(&app)
        );
        left?;
        right?;
        let queued = sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE name = 'GameRunnerJob'")
            .fetch_one(&pool)
            .await?
            .unwrap_or(0);
        assert_eq!(queued, 1, "overlapping dispatches must create one job");
        let queued_game: String =
            sqlx::query_scalar("SELECT payload->>'game_id' FROM jobs WHERE name = 'GameRunnerJob'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            queued_game,
            games[0].to_string(),
            "oldest shared-snake game must dispatch first"
        );
        let (left, right) = tokio::join!(
            game::claim_game_start(&pool, games[0], 480),
            game::claim_game_start(&pool, games[0], 480),
        );
        let claims = [left?, right?];
        assert_eq!(
            claims
                .iter()
                .filter(|c| matches!(c, game::StartClaim::Started { .. }))
                .count(),
            1
        );
        sqlx::query!("UPDATE games SET created_at = clock_timestamp() - interval '600 seconds' WHERE game_id = $1", games[1])
            .execute(&pool).await?;
        assert_eq!(
            game::claim_game_start(&pool, games[1], 480).await?,
            game::StartClaim::Busy
        );
        sqlx::query!(
            "UPDATE games SET status = 'finished' WHERE game_id = $1",
            games[0]
        )
        .execute(&pool)
        .await?;
        assert!(matches!(
            game::claim_game_start(&pool, games[1], 480).await?,
            game::StartClaim::Started { .. }
        ));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_busy_job_is_redispatched_after_throttle(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let app = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        dispatch_pending_ladder_games(&app).await?;
        let game_id = sqlx::query_scalar!(
            "SELECT game_id FROM leaderboard_games WHERE leaderboard_id = $1",
            lb.leaderboard_id
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query!(
            "DELETE FROM jobs WHERE name = 'GameRunnerJob' AND payload->>'game_id' = $1",
            game_id.to_string()
        )
        .execute(&pool)
        .await?;
        dispatch_pending_ladder_games(&app).await?;
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE name = 'GameRunnerJob'")
                .fetch_one(&pool)
                .await?
                .unwrap_or(0),
            0
        );
        sqlx::query!("UPDATE leaderboard_games SET last_dispatch_at = clock_timestamp() - interval '6 seconds' WHERE game_id = $1", game_id)
            .execute(&pool).await?;
        dispatch_pending_ladder_games(&app).await?;
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE name = 'GameRunnerJob'")
                .fetch_one(&pool)
                .await?
                .unwrap_or(0),
            1
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn disabled_leaderboard_waits_then_dispatches_after_enable(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let app = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        sqlx::query!(
            "UPDATE leaderboards SET disabled_at = clock_timestamp() WHERE leaderboard_id = $1",
            lb.leaderboard_id
        )
        .execute(&pool)
        .await?;
        dispatch_pending_ladder_games(&app).await?;
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE name = 'GameRunnerJob'")
                .fetch_one(&pool)
                .await?
                .unwrap_or(0),
            0
        );
        sqlx::query!(
            "UPDATE leaderboards SET disabled_at = NULL WHERE leaderboard_id = $1",
            lb.leaderboard_id
        )
        .execute(&pool)
        .await?;
        dispatch_pending_ladder_games(&app).await?;
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) FROM jobs WHERE name = 'GameRunnerJob'")
                .fetch_one(&pool)
                .await?
                .unwrap_or(0),
            1
        );
        Ok(())
    }

    /// Plan DEV-1613.4 step 6: "A crash after enqueue but before commit leaves
    /// the durable job; a concurrent pass waits on the row and sees it." A pass
    /// blocked on the `leaderboard_games` lock must not enqueue a second runner
    /// once the holder's job is committed and the holder rolls back.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn blocked_dispatch_sees_job_enqueued_by_rolled_back_holder(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let app = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        let game_id: Uuid =
            sqlx::query_scalar("SELECT game_id FROM leaderboard_games WHERE leaderboard_id = $1")
                .bind(lb.leaderboard_id)
                .fetch_one(&pool)
                .await?;

        // First dispatcher: holds the row lock, enqueues (committed on another
        // connection), then dies before recording last_dispatch_at.
        let mut holder = pool.begin().await?;
        sqlx::query("SELECT game_id FROM leaderboard_games WHERE game_id = $1 FOR UPDATE")
            .bind(game_id)
            .fetch_one(&mut *holder)
            .await?;

        let concurrent_app = app.clone();
        let concurrent =
            tokio::spawn(async move { dispatch_pending_ladder_games(&concurrent_app).await });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND query LIKE '%FOR UPDATE OF lg%'",
            )
            .fetch_one(&pool)
            .await?;
            if blocked > 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "concurrent dispatch never blocked on the leaderboard_games lock"
            );
            tokio::task::yield_now().await;
        }

        cja::jobs::Job::enqueue(
            GameRunnerJob { game_id },
            app.clone(),
            "first dispatcher".to_string(),
            None,
        )
        .await?;
        holder.rollback().await?;

        tokio::time::timeout(std::time::Duration::from_secs(10), concurrent)
            .await
            .expect("concurrent dispatch timed out")
            .expect("concurrent dispatch panicked")?;

        let jobs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs
             WHERE name = 'GameRunnerJob' AND payload->>'game_id' = $1",
        )
        .bind(game_id.to_string())
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            jobs, 1,
            "a blocked dispatch pass enqueued a duplicate GameRunnerJob; the duplicate \
             reaches run_game's Running branch and resets a live game"
        );
        Ok(())
    }

    /// queue_wait must measure enqueue-to-claim, not the deliberate hold, or the
    /// Eyes "Game queue delay" monitor (p95 > 30s critical) fires on every hold.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn dispatch_stamps_enqueued_at_and_claim_reads_it(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let app = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        let game_id = sqlx::query_scalar!(
            "SELECT game_id FROM leaderboard_games WHERE leaderboard_id = $1",
            lb.leaderboard_id
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query!(
            "UPDATE games SET created_at = clock_timestamp() - interval '300 seconds' WHERE game_id = $1",
            game_id
        )
        .execute(&pool)
        .await?;
        dispatch_pending_ladder_games(&app).await?;
        let row = sqlx::query!(
            r#"SELECT created_at, enqueued_at AS "enqueued_at!" FROM games WHERE game_id = $1"#,
            game_id
        )
        .fetch_one(&pool)
        .await?;
        assert!(
            row.enqueued_at - row.created_at >= chrono::Duration::seconds(299),
            "enqueued_at must be the dispatch time, not round creation"
        );
        match game::claim_game_start(&pool, game_id, 480).await? {
            game::StartClaim::Started {
                enqueued_at,
                wait_ms,
                ..
            } => {
                assert_eq!(enqueued_at, Some(row.enqueued_at));
                assert!(wait_ms >= 300_000, "wait_ms still carries the whole hold");
            }
            other => panic!("expected a start, got {other:?}"),
        }
        Ok(())
    }

    /// The one group of a two-snake league, and its game-shape arguments.
    async fn two_snake_group(
        pool: &sqlx::PgPool,
    ) -> cja::Result<(Leaderboard, Vec<MatchmakingEntry>, GameBoardSize, GameType)> {
        let (lb, _) = seeded_mode(pool, "Standard 11x11", 2).await?;
        let selected = leaderboard::get_active_entries_with_owners(pool, lb.leaderboard_id).await?;
        assert_eq!(selected.len(), 2);
        let board = GameBoardSize::from_str(&lb.board_size)?;
        let game_type = GameType::from_str(&lb.game_type)?;
        Ok((lb, selected, board, game_type))
    }

    async fn wait_for_season_lock_waiter(pool: &sqlx::PgPool) -> cja::Result<()> {
        for _ in 0..3000 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await?;
            if waiting >= 1 {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Err(cja::color_eyre::eyre::eyre!(
            "timed out waiting for a lock waiter"
        ))
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn create_selected_game_rejects_swapped_snakes(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, mut selected, board, game_type) = two_snake_group(&pool).await?;
        // Both sets of IDs remain valid. Only the entry-to-snake pairs change.
        let (first, second) = selected.split_at_mut(1);
        std::mem::swap(
            &mut first[0].entry.battlesnake_id,
            &mut second[0].entry.battlesnake_id,
        );
        assert_eq!(
            create_selected_game(&pool, lb.leaderboard_id, &selected, &board, &game_type).await?,
            None
        );
        assert_eq!(totals(&pool).await?, (0, 0, 0));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn create_selected_game_rejects_another_ladders_entry(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, mut selected, board, game_type) = two_snake_group(&pool).await?;
        let (other, _) = seeded_mode(&pool, "Duels 11x11", 0).await?;
        let snake = selected[0].entry.battlesnake_id;
        selected[0].entry = leaderboard::get_or_create_entry(&pool, other.leaderboard_id, snake)
            .await?
            .expect("same snake joins both ladders");
        assert_eq!(
            create_selected_game(&pool, lb.leaderboard_id, &selected, &board, &game_type).await?,
            None
        );
        assert_eq!(totals(&pool).await?, (0, 0, 0));
        Ok(())
    }

    /// A season that ended (ends_at is exclusive) creates no game, while the
    /// same group in an active season does.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn create_selected_game_requires_an_active_season(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, selected, board, game_type) = two_snake_group(&pool).await?;
        sqlx::query(
            "UPDATE leaderboard_seasons SET ends_at = clock_timestamp() WHERE leaderboard_id = $1",
        )
        .bind(lb.leaderboard_id)
        .execute(&pool)
        .await?;
        assert_eq!(
            create_selected_game(&pool, lb.leaderboard_id, &selected, &board, &game_type).await?,
            None
        );
        assert!(game_sizes(&pool, lb.leaderboard_id).await?.is_empty());

        // Same group, active again (the half-open window reopened by moving
        // ends_at into the future): the game is created in that season.
        sqlx::query(
            "UPDATE leaderboard_seasons SET ends_at = clock_timestamp() + interval '1 day' WHERE leaderboard_id = $1",
        )
        .bind(lb.leaderboard_id)
        .execute(&pool)
        .await?;
        let game_id = create_selected_game(&pool, lb.leaderboard_id, &selected, &board, &game_type)
            .await?
            .expect("active season creates the game");
        let season: Option<Uuid> =
            sqlx::query_scalar("SELECT season_id FROM leaderboard_games WHERE game_id = $1")
                .bind(game_id)
                .fetch_one(&pool)
                .await?;
        let active = leaderboard_season::get_active_season(&pool, lb.leaderboard_id)
            .await?
            .expect("season");
        assert_eq!(season, Some(active.season_id));
        Ok(())
    }

    /// Game start vs season end: the creator waits on the season row, the
    /// season ends meanwhile, and the re-check after the wait skips the group.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn season_ending_while_creator_waits_skips_the_game(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, selected, board, game_type) = two_snake_group(&pool).await?;
        let mut admin = pool.begin().await?;
        let season_id: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1 FOR UPDATE",
        )
        .bind(lb.leaderboard_id)
        .fetch_one(&mut *admin)
        .await?;
        let creator_pool = pool.clone();
        let leaderboard_id = lb.leaderboard_id;
        let creator = tokio::spawn(async move {
            create_selected_game(&creator_pool, leaderboard_id, &selected, &board, &game_type).await
        });
        wait_for_season_lock_waiter(&pool).await?;
        sqlx::query(
            "UPDATE leaderboard_seasons SET ends_at = clock_timestamp() WHERE season_id = $1",
        )
        .bind(season_id)
        .execute(&mut *admin)
        .await?;
        admin.commit().await?;
        let created = tokio::time::timeout(std::time::Duration::from_secs(30), creator)
            .await
            .expect("creator unblocks")
            .expect("creator panicked")?;
        assert_eq!(created, None);
        assert!(game_sizes(&pool, lb.leaderboard_id).await?.is_empty());
        Ok(())
    }

    /// Registration variant: a pause committed while the creator waits on
    /// the registration lock skips the group; an uncontended group is created.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pause_while_creator_waits_skips_the_game(pool: sqlx::PgPool) -> cja::Result<()> {
        let (lb, selected, board, game_type) = two_snake_group(&pool).await?;
        let paused_snake = selected[0].entry.battlesnake_id;
        let mut owner = pool.begin().await?;
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at = NOW()
             WHERE leaderboard_id = $1 AND battlesnake_id = $2",
        )
        .bind(lb.leaderboard_id)
        .bind(paused_snake)
        .execute(&mut *owner)
        .await?;
        let creator_pool = pool.clone();
        let leaderboard_id = lb.leaderboard_id;
        let group = selected.clone();
        let (board2, type2) = (board.clone(), game_type.clone());
        let creator = tokio::spawn(async move {
            create_selected_game(&creator_pool, leaderboard_id, &group, &board2, &type2).await
        });
        wait_for_season_lock_waiter(&pool).await?;
        owner.commit().await?;
        let created = tokio::time::timeout(std::time::Duration::from_secs(30), creator)
            .await
            .expect("creator unblocks")
            .expect("creator panicked")?;
        assert_eq!(created, None);
        assert!(game_sizes(&pool, lb.leaderboard_id).await?.is_empty());

        // Resume: the same group is created.
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at = NULL
             WHERE leaderboard_id = $1 AND battlesnake_id = $2",
        )
        .bind(lb.leaderboard_id)
        .bind(paused_snake)
        .execute(&pool)
        .await?;
        assert!(
            create_selected_game(&pool, lb.leaderboard_id, &selected, &board, &game_type)
                .await?
                .is_some()
        );
        Ok(())
    }

    /// The round itself does nothing in a gap, and resumes when a season
    /// starts (the gap-join arrangement creates the first entries lazily).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn round_waits_out_a_gap_and_runs_once_a_season_starts(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let lb = sqlx::query_as!(
            Leaderboard,
            r#"SELECT leaderboard_id, name, game_type, board_size, match_size,
                      visibility as "visibility: crate::models::battlesnake::Visibility",
                      disabled_at, created_at, updated_at
               FROM leaderboards WHERE name = 'Standard 11x11'"#,
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "UPDATE leaderboard_seasons SET ends_at = clock_timestamp() WHERE leaderboard_id = $1",
        )
        .bind(lb.leaderboard_id)
        .execute(&pool)
        .await?;
        // One user per snake: the same-owner exclusion must leave this
        // round identical to the owner-blind algorithm.
        for i in 0..4 {
            let user_id: Uuid =
                sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
                    .bind(format!("gap-owner-{i}"))
                    .fetch_one(&pool)
                    .await?;
            let snake: Uuid = sqlx::query_scalar(
                "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'http://example.com/snake') RETURNING battlesnake_id",
            )
            .bind(user_id)
            .bind(format!("gap-snake-{i}"))
            .fetch_one(&pool)
            .await?;
            crate::models::leaderboard_registration::get_or_create_registration(
                &pool,
                lb.leaderboard_id,
                snake,
            )
            .await?
            .expect("registers");
        }
        let app_state = crate::state::AppState::test_from_pool(pool.clone());
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert!(game_sizes(&pool, lb.leaderboard_id).await?.is_empty());

        let season_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at)
             VALUES ($1, 'Season 1', clock_timestamp()) RETURNING season_id",
        )
        .bind(lb.leaderboard_id)
        .fetch_one(&pool)
        .await?;
        run_matchmaker_for_leaderboard(&app_state, &lb).await?;
        assert_eq!(game_sizes(&pool, lb.leaderboard_id).await?, vec![4]);
        let seasons: Vec<Option<Uuid>> =
            sqlx::query_scalar("SELECT season_id FROM leaderboard_games WHERE leaderboard_id = $1")
                .bind(lb.leaderboard_id)
                .fetch_all(&pool)
                .await?;
        assert_eq!(seasons, vec![Some(season_id)]);
        Ok(())
    }

    /// End the league's open season now and start "Season 1" right after it.
    /// Test-only: never do this to a real league.
    async fn roll_into_season_one(pool: &sqlx::PgPool, leaderboard_id: Uuid) -> cja::Result<Uuid> {
        sqlx::query(
            "UPDATE leaderboard_seasons SET ends_at = clock_timestamp()
             WHERE leaderboard_id = $1 AND ends_at IS NULL",
        )
        .bind(leaderboard_id)
        .execute(pool)
        .await?;
        Ok(sqlx::query_scalar(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at)
             VALUES ($1, 'Season 1', clock_timestamp()) RETURNING season_id",
        )
        .bind(leaderboard_id)
        .fetch_one(pool)
        .await?)
    }

    /// An app state whose scoring registry has the production algorithms
    /// (`test_from_pool` ships an empty one).
    fn scoring_state(pool: &sqlx::PgPool) -> crate::state::AppState {
        let mut state = crate::state::AppState::test_from_pool(pool.clone());
        state.scoring = std::sync::Arc::new(crate::scoring::default_registry());
        state
    }

    type EntryValues = (Uuid, f64, f64, f64, i32);

    async fn season_entries(pool: &sqlx::PgPool, season_id: Uuid) -> cja::Result<Vec<EntryValues>> {
        Ok(sqlx::query_as(
            "SELECT battlesnake_id, public_mu, public_sigma, public_score, games_played
             FROM leaderboard_entries WHERE season_id = $1 ORDER BY battlesnake_id",
        )
        .bind(season_id)
        .fetch_all(pool)
        .await?)
    }

    async fn ladder_season_games(
        pool: &sqlx::PgPool,
        leaderboard_id: Uuid,
    ) -> cja::Result<Vec<(Uuid, Uuid)>> {
        Ok(sqlx::query_as(
            "SELECT lg.game_id, lg.season_id FROM leaderboard_games lg
             JOIN games g ON g.game_id = lg.game_id
             WHERE lg.leaderboard_id = $1 ORDER BY g.created_at, g.game_id",
        )
        .bind(leaderboard_id)
        .fetch_all(pool)
        .await?)
    }

    /// Rolling into Season 1 gives every registered snake a fresh
    /// default-rated entry (with its scoring rows) without rejoining, leaves
    /// the Preseason entries untouched, and stays one entry per snake across
    /// repeated rounds.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rollover_gives_registered_snakes_fresh_entries_without_rejoin(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, preseason_ids) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let app = scoring_state(&pool);
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        let preseason: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1",
        )
        .bind(lb.leaderboard_id)
        .fetch_one(&pool)
        .await?;
        let preseason_games = ladder_season_games(&pool, lb.leaderboard_id).await?;
        assert_eq!(preseason_games.len(), 1);
        assert_eq!(preseason_games[0].1, preseason);
        // Distinct, non-default values per snake so a rewrite of any column shows.
        for (i, id) in preseason_ids.iter().enumerate() {
            sqlx::query(
                "UPDATE leaderboard_entries
                 SET public_mu = 30.5 + $2::float8, public_sigma = 5.25, games_played = 6 + $3
                 WHERE leaderboard_entry_id = $1",
            )
            .bind(id)
            .bind(i as f64)
            .bind(i as i32)
            .execute(&pool)
            .await?;
        }
        let preseason_before = season_entries(&pool, preseason).await?;
        assert_eq!(preseason_before.len(), 4);

        let season_one = roll_into_season_one(&pool, lb.leaderboard_id).await?;
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        run_matchmaker_for_leaderboard(&app, &lb).await?;

        let fresh = season_entries(&pool, season_one).await?;
        assert_eq!(fresh.len(), 4, "one Season 1 entry per registered snake");
        let snakes: Vec<Uuid> = preseason_before.iter().map(|e| e.0).collect();
        assert_eq!(fresh.iter().map(|e| e.0).collect::<Vec<_>>(), snakes);
        for (_, mu, sigma, public_score, games_played) in &fresh {
            assert_eq!(*mu, 25.0);
            assert!((sigma - 8.333).abs() < 1e-9, "{sigma}");
            assert!((*public_score - 0.001).abs() < 1e-9);
            assert_eq!(*games_played, 0);
        }
        for table in ["weng_lin_ratings", "win_rate_stats", "food_eaten_stats"] {
            let rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} t
                 JOIN leaderboard_entries le ON le.leaderboard_entry_id = t.leaderboard_entry_id
                 WHERE le.season_id = $1"
            )))
            .bind(season_one)
            .fetch_one(&pool)
            .await?;
            assert_eq!(
                rows,
                if table == "weng_lin_ratings" { 0 } else { 4 },
                "{table}"
            );
        }
        assert_eq!(
            season_entries(&pool, preseason).await?,
            preseason_before,
            "Preseason entries keep their values"
        );
        let games = ladder_season_games(&pool, lb.leaderboard_id).await?;
        assert_eq!(
            games.len(),
            3,
            "the Preseason game plus two Season 1 rounds"
        );
        assert_eq!(games[0], preseason_games[0]);
        assert!(games[1..].iter().all(|(_, season)| *season == season_one));
        let season_one_participants: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM game_battlesnakes gb
             JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
             JOIN leaderboard_games lg ON lg.game_id = gb.game_id
             WHERE lg.season_id = $1 AND le.season_id = $1",
        )
        .bind(season_one)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            season_one_participants, 8,
            "Season 1 games seat Season 1 entries"
        );
        Ok(())
    }

    /// A waiting game whose season ended reserves no snakes: the same snakes'
    /// younger game in the new season dispatches and claims, while the
    /// expired one is never dispatched and claims Busy.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn expired_season_game_does_not_reserve_the_next_seasons_game(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let app = scoring_state(&pool);
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        let season_one = roll_into_season_one(&pool, lb.leaderboard_id).await?;
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        let games = ladder_season_games(&pool, lb.leaderboard_id).await?;
        assert_eq!(games.len(), 2);
        let (expired, current) = (games[0].0, games[1].0);
        assert_ne!(games[0].1, season_one);
        assert_eq!(games[1].1, season_one);

        dispatch_pending_ladder_games(&app).await?;
        let queued: Vec<String> =
            sqlx::query_scalar("SELECT payload->>'game_id' FROM jobs WHERE name = 'GameRunnerJob'")
                .fetch_all(&pool)
                .await?;
        assert_eq!(queued, vec![current.to_string()]);
        assert_eq!(
            game::claim_game_start(&pool, expired, 480).await?,
            game::StartClaim::Busy
        );
        assert!(matches!(
            game::claim_game_start(&pool, current, 480).await?,
            game::StartClaim::Started { .. }
        ));
        Ok(())
    }

    /// The expired season's leftover unclaimed runner job doesn't count as
    /// backlog for the league's next-season round.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn expired_season_backlog_does_not_starve_the_next_season(
        pool: sqlx::PgPool,
    ) -> cja::Result<()> {
        let (lb, _) = seeded_mode(&pool, "Standard 11x11", 4).await?;
        let app = scoring_state(&pool);
        let expired = insert_backlog_game(&pool, lb.leaderboard_id, true).await?;
        insert_old_unclaimed_job(&pool, expired).await?;
        // Control: in its own season the leftover job blocks the round.
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        assert_eq!(
            ladder_season_games(&pool, lb.leaderboard_id).await?.len(),
            1
        );

        let season_one = roll_into_season_one(&pool, lb.leaderboard_id).await?;
        run_matchmaker_for_leaderboard(&app, &lb).await?;
        let games = ladder_season_games(&pool, lb.leaderboard_id).await?;
        assert_eq!(games.len(), 2, "the next-season round runs");
        assert_eq!(games[0].0, expired);
        assert_eq!(games[1].1, season_one);
        Ok(())
    }

    #[test]
    fn held_warn_is_rate_limited_per_game() {
        let game = Uuid::new_v4();
        let other = Uuid::new_v4();
        let t0 = std::time::Instant::now();
        assert!(should_warn_held(game, t0));
        assert!(!should_warn_held(
            game,
            t0 + std::time::Duration::from_secs(6)
        ));
        assert!(should_warn_held(
            other,
            t0 + std::time::Duration::from_secs(6)
        ));
        assert!(should_warn_held(game, t0 + HELD_WARN_INTERVAL));
    }

    #[test]
    fn ladder_dispatch_sim() {
        use crate::models::game::{ScheduleGame, ScheduleSnapshot, ladder_eligibility};
        use rand::Rng;
        use std::collections::{HashMap, HashSet};
        // Seed 1613. Ratings: 1000 - 10 * seeded rotated rank + 0.01 * ladder index.
        // Assumptions: one dispatch pass per 6s tick (5s cron interval polled
        // every 2s, and cja needs elapsed > interval); every candidate from that
        // pass's single snapshot starts with instant worker pickup; no
        // non-ladder games.
        let mut rng = rand::rngs::StdRng::seed_from_u64(1613);
        let snakes: Vec<Uuid> = (1..=24).map(Uuid::from_u128).collect();
        let membership: [Vec<usize>; 4] = [
            (0..22).collect(),
            (0..16).chain(std::iter::once(22)).collect(),
            (0..11).chain(std::iter::once(16)).collect(),
            (0..8).chain(std::iter::once(23)).collect(),
        ];
        let sizes = [4, 2, 4, 4];
        let lengths: [(f64, f64, i64); 4] = [
            (162.0, 343.0, 619),
            (91.0, 315.0, 467),
            (122.0, 182.0, 226),
            (27.0, 37.0, 52),
        ];
        let ladders: Vec<Uuid> = (100..104).map(Uuid::from_u128).collect();
        let rating_rotations: Vec<usize> = membership
            .iter()
            .map(|members| rng.gen_range(0..members.len()))
            .collect();
        let entries: Vec<Vec<MatchmakingEntry>> = membership
            .iter()
            .enumerate()
            .map(|(mode, members)| {
                members
                    .iter()
                    .enumerate()
                    .map(|(rank, &snake)| {
                        let mut entry = make_entry(
                            1000.0
                                - ((rank + rating_rotations[mode]) % members.len()) as f64 * 10.0
                                + mode as f64 * 0.01,
                        );
                        entry.entry.battlesnake_id = snakes[snake];
                        entry.entry.leaderboard_id = ladders[mode];
                        entry.entry.leaderboard_entry_id =
                            Uuid::from_u128(1000 + mode as u128 * 100 + snake as u128);
                        entry
                    })
                    .collect()
            })
            .collect();
        #[derive(Clone)]
        struct Sim {
            schedule: ScheduleGame,
            mode: usize,
            start: Option<i64>,
            end: Option<i64>,
        }
        let origin = chrono::Utc::now();
        let mut games: Vec<Sim> = Vec::new();
        let mut next_id = 10_000_u128;
        let mut next_round = 0_i64;
        let mut deadline_starts = 0;
        let mut waits = Vec::new();
        for tick in (0..86_400).step_by(6) {
            for game in &mut games {
                if game.schedule.status == "running" && game.end.is_some_and(|end| end <= tick) {
                    game.schedule.status = "finished".into();
                }
            }
            if tick >= next_round {
                next_round += 864;
                for mode in 0..4 {
                    let round = select_round(&mut rng, &entries[mode], sizes[mode]).games;
                    assert_eq!(round.len(), entries[mode].len().div_ceil(sizes[mode]));
                    let covered: HashSet<_> = round
                        .iter()
                        .flatten()
                        .map(|e| e.entry.leaderboard_entry_id)
                        .collect();
                    assert_eq!(covered.len(), entries[mode].len(), "round skipped an entry");
                    for group in round {
                        games.push(Sim {
                            schedule: ScheduleGame {
                                game_id: Uuid::from_u128(next_id),
                                status: "waiting".into(),
                                created_at: origin + chrono::Duration::seconds(tick),
                                leaderboard_id: Some(ladders[mode]),
                                disabled_at: None,
                                season_active: true,
                                participants: group
                                    .iter()
                                    .map(|e| e.entry.battlesnake_id)
                                    .collect(),
                            },
                            mode,
                            start: None,
                            end: None,
                        });
                        next_id += 1;
                    }
                }
            }
            // Like the real dispatcher: one snapshot per pass, every candidate
            // from it starts. Candidates never share a snake (a younger game
            // sharing one with an older base-eligible game isn't a candidate),
            // so the claims all succeed.
            let snapshot = ScheduleSnapshot {
                at: origin + chrono::Duration::seconds(tick),
                games: games
                    .iter()
                    .filter(|g| g.schedule.status != "finished")
                    .map(|g| g.schedule.clone())
                    .collect(),
            };
            let mut candidates: Vec<(usize, &'static str)> = games
                .iter()
                .enumerate()
                .filter(|(_, g)| g.schedule.status == "waiting")
                .filter_map(|(i, g)| {
                    ladder_eligibility(&snapshot, &g.schedule, 480).map(|via| (i, via))
                })
                .collect();
            candidates
                .sort_by_key(|&(i, _)| (games[i].schedule.created_at, games[i].schedule.game_id));
            for (index, via) in candidates {
                if via == "deadline" {
                    deadline_starts += 1;
                }
                let (p50, p90, max) = lengths[games[index].mode];
                let u1 = rng.gen_range(f64::EPSILON..1.0);
                let u2 = rng.gen_range(0.0..1.0);
                let z = (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos();
                let duration = (p50.ln() + (p90 / p50).ln() / 1.2816 * z).exp().round() as i64;
                let duration = duration.clamp(1, max);
                let created = games[index]
                    .schedule
                    .created_at
                    .signed_duration_since(origin)
                    .num_seconds();
                waits.push((tick - created) * 1000);
                games[index].schedule.status = "running".into();
                games[index].start = Some(tick);
                games[index].end = Some(tick + duration);
            }
        }
        let completed: Vec<_> = games
            .iter()
            .filter(|g| g.end.is_some_and(|end| end <= 86_400))
            .collect();
        let mut counts: HashMap<(Uuid, Uuid), usize> = HashMap::new();
        let mut buckets = [(0usize, 0usize); 4];
        let mut same_ladder_overlap = 0;
        let mut max_four_live = 0;
        for game in &completed {
            let (Some(start), Some(end)) = (game.start, game.end) else {
                continue;
            };
            for &snake in &game.schedule.participants {
                *counts
                    .entry((game.schedule.leaderboard_id.unwrap(), snake))
                    .or_default() += 1;
                let ladder_count = membership
                    .iter()
                    .filter(|members| members.iter().any(|&n| snakes[n] == snake))
                    .count();
                // Include games still running at the day boundary as overlap
                // partners for completed games, even though they do not count
                // toward completed volume.
                let overlapping: Vec<_> = games
                    .iter()
                    .filter(|other| {
                        other.schedule.game_id != game.schedule.game_id
                            && other.schedule.participants.contains(&snake)
                            && other.start.is_some_and(|other_start| other_start < end)
                            && other.end.is_some_and(|other_end| start < other_end)
                    })
                    .collect();
                same_ladder_overlap += overlapping
                    .iter()
                    .filter(|other| other.schedule.leaderboard_id == game.schedule.leaderboard_id)
                    .count();
                buckets[ladder_count - 1].0 += usize::from(overlapping.is_empty());
                buckets[ladder_count - 1].1 += 1;
                if ladder_count == 4 {
                    max_four_live = max_four_live.max(overlapping.len() + 1);
                }
            }
        }
        let share = |good: usize, total: usize| {
            if total == 0 {
                0.0
            } else {
                100.0 * good as f64 / total as f64
            }
        };
        let one = share(buckets[0].0, buckets[0].1);
        let two_three = share(buckets[1].0 + buckets[2].0, buckets[1].1 + buckets[2].1);
        let all = share(
            buckets.iter().map(|x| x.0).sum(),
            buckets.iter().map(|x| x.1).sum(),
        );
        let four = share(buckets[3].0, buckets[3].1);
        let min_entry = entries
            .iter()
            .flatten()
            .map(|e| {
                counts
                    .get(&(e.entry.leaderboard_id, e.entry.battlesnake_id))
                    .copied()
                    .unwrap_or(0)
            })
            .min()
            .unwrap();
        waits.sort_unstable();
        let percentile = |p: f64| waits[((waits.len() - 1) as f64 * p).round() as usize];
        let mut starts: Vec<_> = games.iter().filter_map(|g| g.start).collect();
        starts.sort_unstable();
        let max_burst = starts
            .iter()
            .map(|&s| {
                starts
                    .iter()
                    .filter(|&&other| other >= s && other < s + 10)
                    .count()
            })
            .max()
            .unwrap_or(0);
        println!(
            "metric | result | gate\n---|---:|---\nsame-ladder overlap | {same_ladder_overlap} | zero\none-ladder no-overlap | {one:.1}% | {}\ntwo/three-ladder no-overlap | {two_three:.1}% | {}\noverall no-overlap | {all:.1}% | {}\nfour-ladder no-overlap | {four:.1}% | report\nfour-ladder max live | {max_four_live} | report\ncompleted/day | {} | {}\nminimum completed/entry | {min_entry} | {}\ndeadline starts/day | {deadline_starts} | report\nmax starts/rolling 10s | {max_burst} | report\nwait p50/p95/max ms | {}/{}/{} | report",
            if one >= 95.0 { "PASS" } else { "MISS" },
            if two_three >= 75.0 { "PASS" } else { "MISS" },
            if all >= 50.0 { "PASS" } else { "MISS" },
            completed.len(),
            if completed.len() >= 2000 {
                "PASS"
            } else {
                "MISS"
            },
            if min_entry >= 95 { "PASS" } else { "MISS" },
            percentile(0.5),
            percentile(0.95),
            waits[waits.len() - 1]
        );
        assert_eq!(same_ladder_overlap, 0);
        // DEV-1613's gated bars. Deterministic (seed 1613), so a MISS is a
        // real regression, not noise.
        assert!(one >= 95.0, "one-ladder no-overlap {one:.1}% < 95%");
        assert!(
            two_three >= 75.0,
            "two/three-ladder no-overlap {two_three:.1}% < 75%"
        );
        assert!(all >= 50.0, "overall no-overlap {all:.1}% < 50%");
        assert!(
            completed.len() >= 2000,
            "completed/day {} < 2000",
            completed.len()
        );
        assert!(min_entry >= 95, "minimum completed/entry {min_entry} < 95");
    }
}
