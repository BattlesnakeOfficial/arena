//! Periodic health sweep of leaderboard entries (BS-3534, DEV-1515).
//!
//! Arena's port of play's ArenaDeactivator, driven by evidence: healthy
//! snakes never see a probe. Each sweep probes only
//!
//! - **suspect** entries in matchmaking: at least
//!   [`SUSPECT_BAD_MOVE_PERCENT`]% of the entry's moves in its recent games
//!   (since its last probe, within [`EVIDENCE_WINDOW_HOURS`]) timed out or
//!   errored, or it's partway through a failure streak; and
//! - entries the sweeper **paused** earlier, so they can recover on their own.
//!
//! An entry is probed with a full test game shaped like its leaderboard
//! ([`snake_health::play_test_game`]: same mode, board size and snake count),
//! so a snake that only breaks on Royale fails only its Royale entry. An entry
//! that fails [`crate::config::AppConfig::snake_health_failure_threshold`]
//! consecutive sweeps is pulled from that leaderboard's matchmaking
//! (`disabled_reason = 'health'`); a paused entry that passes
//! [`crate::config::AppConfig::snake_health_recovery_threshold`] consecutive
//! sweeps is put back. The owner gets one email per snake per sweep listing
//! what changed, with a link to the profile page where they can resume.
//!
//! Re-entrancy (cja jobs retry, and duplicate enqueues are routine): every
//! step is a guarded update, and the emails are gated by the transitions in
//! [`leaderboard_registration::deactivate`] and
//! [`leaderboard_registration::reactivate`], which only one call can win, so
//! a retried sweep cannot create a second event for the same transition.

use crate::notifications::{
    self, EmailRecipient, NewEmail, NewNotification, NotificationKind, PhoneText,
};
use chrono::{DateTime, Utc};
use color_eyre::eyre::Context as _;
use futures::future::join_all;
use sqlx::PgConnection;
use std::collections::BTreeMap;
use uuid::Uuid;

use crate::models::battlesnake::{Battlesnake, EngineRegion, Visibility};
use crate::models::leaderboard_registration::{self, DISABLED_REASON_HEALTH};
use crate::proxy_backend::{ProxyBackend, current_backends};
use crate::snake_health::{
    self, FailureMode, HEALTH_CHECK_TIMEOUT, HealthCallStatus, HealthCheckCall, TestGameSpec,
};
use crate::state::AppState;

/// Share of an entry's recent moves that must have timed out or errored
/// before it's probed. The snakes the probe can actually catch sit near 100%:
/// a dead server, a crash on this leaderboard's payloads, or a snake that's
/// always over the move budget. Healthy snakes sit far below: arena-side
/// stalls time out roughly 1 in 1,000 moves of every snake (DEV-1498), and
/// snakes that search right up to the deadline overshoot 8-10% of moves (in
/// prod on 2026-10-02, none of the busiest one's 198 games reached 50%) while
/// passing most probes. Snakes that only break late in a game fall in
/// between, but the probe only plays turns 0-1 and couldn't confirm them.
pub const SUSPECT_BAD_MOVE_PERCENT: i32 = 50;

/// How far back to look for an entry's games when weighing its moves.
/// Comfortably more than the 30-minute sweep interval, so a missed sweep
/// (deploy, backlog) doesn't lose the evidence; already-probed moves are
/// excluded by the entry's last-check cursor.
pub const EVIDENCE_WINDOW_HOURS: i32 = 2;

/// An entry the sweep will probe.
struct Candidate {
    leaderboard_registration_id: Uuid,
    /// Paused by the sweeper earlier: this is a recovery probe.
    paused: bool,
    spec: TestGameSpec,
}

/// What one probe concluded.
struct ProbeOutcome {
    status: HealthCallStatus,
    /// The calls that would break a real game, e.g.
    /// `"POST /move (turn 0): Snake timed out at engine proxy"`. Empty when
    /// healthy.
    failure_summary: String,
}

fn summarize(calls: &[HealthCheckCall]) -> ProbeOutcome {
    let has = |status| calls.iter().any(|c| c.status == status);
    let failures: Vec<String> = calls
        .iter()
        .filter(|c| c.status == HealthCallStatus::SnakeFailure)
        .map(|c| format!("{}: {}", c.name, c.summary))
        .collect();
    ProbeOutcome {
        status: if has(HealthCallStatus::ProxyFault) {
            HealthCallStatus::ProxyFault
        } else if failures.is_empty() {
            // Warnings (spec problems real games shrug off) are healthy here.
            HealthCallStatus::Healthy
        } else {
            HealthCallStatus::SnakeFailure
        },
        failure_summary: failures.join("; "),
    }
}

/// Every entry this sweep should probe, grouped by snake.
///
/// Evidence is weighed per entry, from its own leaderboard games: the
/// `(leaderboard_entry_id, created_at)` index bounds each lookup to the
/// entry's games in the window, and only moves after the entry's last probe
/// (and before this sweep began, so the next sweep sees the rest) count.
/// Only enabled leaderboards matter: the matchmaker never draws from retired
/// ones. Manual pauses (NULL reason) are the owner's business and are never
/// probed.
async fn candidates(
    pool: &sqlx::PgPool,
    sweep_started: DateTime<Utc>,
) -> cja::Result<BTreeMap<Uuid, (Battlesnake, Vec<Candidate>)>> {
    let rows = sqlx::query!(
        r#"SELECT
            r.leaderboard_registration_id,
            r.disabled_at IS NOT NULL AS "paused!",
            l.name AS leaderboard_name,
            l.game_type,
            l.board_size,
            l.match_size,
            b.battlesnake_id,
            b.user_id,
            b.name,
            b.url,
            b.visibility AS "visibility: Visibility",
            b.engine_region AS "engine_region: EngineRegion",
            b.color,
            b.head,
            b.tail,
            b.created_at,
            b.updated_at,
            b.retired_at
         FROM leaderboard_registrations r
         JOIN leaderboards l ON l.leaderboard_id = r.leaderboard_id
         JOIN battlesnakes b ON b.battlesnake_id = r.battlesnake_id
         LEFT JOIN leaderboard_seasons s
           ON s.leaderboard_id = r.leaderboard_id
          AND s.starts_at <= clock_timestamp()
          AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at)
         LEFT JOIN leaderboard_entries le
           ON le.season_id = s.season_id AND le.battlesnake_id = r.battlesnake_id
         CROSS JOIN LATERAL (
            SELECT COUNT(*) AS moves,
                   COUNT(*) FILTER (WHERE st.timed_out OR st.errored) AS bad
            FROM game_battlesnakes gb
            JOIN snake_turns st ON st.game_battlesnake_id = gb.game_battlesnake_id
            WHERE gb.leaderboard_entry_id = le.leaderboard_entry_id
              AND gb.created_at > $1::timestamptz - make_interval(hours => $2)
              AND st.created_at <= $1::timestamptz
              AND st.created_at > COALESCE(r.health_last_checked_at, '-infinity')
         ) evidence
         WHERE l.disabled_at IS NULL
           AND b.deleted_at IS NULL
           AND b.retired_at IS NULL
           AND (
             (r.disabled_at IS NOT NULL AND r.disabled_reason = $3)
             OR (
               r.disabled_at IS NULL
               AND (
                 r.health_consecutive_failures > 0
                 OR (evidence.bad > 0 AND evidence.bad * 100 >= evidence.moves * $4)
               )
             )
           )
         ORDER BY b.battlesnake_id, l.name"#,
        sweep_started,
        EVIDENCE_WINDOW_HOURS,
        DISABLED_REASON_HEALTH,
        i64::from(SUSPECT_BAD_MOVE_PERCENT),
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch health sweep candidates")?;

    let mut by_snake: BTreeMap<Uuid, (Battlesnake, Vec<Candidate>)> = BTreeMap::new();
    for row in rows {
        let spec = TestGameSpec::for_leaderboard(
            &row.leaderboard_name,
            &row.game_type,
            &row.board_size,
            row.match_size,
        )?;
        let candidate = Candidate {
            leaderboard_registration_id: row.leaderboard_registration_id,
            paused: row.paused,
            spec,
        };
        by_snake
            .entry(row.battlesnake_id)
            .or_insert_with(|| {
                (
                    Battlesnake {
                        battlesnake_id: row.battlesnake_id,
                        user_id: row.user_id,
                        name: row.name,
                        url: row.url,
                        visibility: row.visibility,
                        engine_region: row.engine_region,
                        color: row.color,
                        head: row.head,
                        tail: row.tail,
                        created_at: row.created_at,
                        updated_at: row.updated_at,
                        retired_at: row.retired_at,
                    },
                    Vec::new(),
                )
            })
            .1
            .push(candidate);
    }
    Ok(by_snake)
}

/// What a probe changed for one entry, for the owner's email.
enum Transition {
    /// Pulled from matchmaking, with the most recent problem.
    Paused(String),
    /// Put back into matchmaking.
    Resumed,
}

/// Run one full sweep. Called from the cron-scheduled
/// [`crate::jobs::SnakeHealthSweeperJob`].
pub async fn run_sweep(app_state: &AppState) -> cja::Result<()> {
    let sweep_started = Utc::now();
    let by_snake = candidates(&app_state.db, sweep_started).await?;
    if by_snake.is_empty() {
        return Ok(());
    }

    let (paused, suspect): (Vec<&Candidate>, Vec<&Candidate>) = by_snake
        .values()
        .flat_map(|(_, candidates)| candidates)
        .partition(|c| c.paused);
    tracing::info!(
        snakes = by_snake.len(),
        suspect_probe_count = suspect.len(),
        recovery_probe_count = paused.len(),
        "Starting snake health sweep"
    );

    // Same generous per-call budget as the on-demand test. Snakes are probed
    // one at a time to keep the sweep from hammering shared snake hosts; a
    // snake's own entries play concurrently, like the real games it serves.
    let client = crate::snake_client::client_builder()
        .timeout(HEALTH_CHECK_TIMEOUT)
        .build()
        .wrap_err("Failed to build health check client")?;
    let clients = app_state
        .regional_clients
        .for_health_checks(&client, &app_state.config.engine_proxy);

    let snakes: Vec<_> = by_snake
        .values()
        .map(|(snake, _)| (snake.battlesnake_id, snake.engine_region))
        .collect();
    let backends = current_backends(&app_state.db, clients.config, &snakes).await?;

    for (snake, candidates) in by_snake.values() {
        let backend = backends.get(&snake.battlesnake_id).copied();
        let games = join_all(candidates.iter().map(|c| {
            snake_health::play_test_game(
                &clients,
                snake,
                backend,
                &c.spec,
                FailureMode::AbortOnFailure,
            )
        }))
        .await;

        let mut tx = match app_state.db.begin().await {
            Ok(tx) => tx,
            Err(error) => {
                tracing::error!(battlesnake_id = %snake.battlesnake_id, error = format!("{error:#}"), "Failed to begin health sweep transaction");
                continue;
            }
        };
        let live = sqlx::query_scalar!(
            "SELECT battlesnake_id FROM battlesnakes WHERE battlesnake_id = $1 AND deleted_at IS NULL AND retired_at IS NULL FOR SHARE",
            snake.battlesnake_id
        )
        .fetch_optional(&mut *tx)
        .await;
        match live {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(battlesnake_id = %snake.battlesnake_id, error = format!("{error:#}"), "Failed to lock health sweep snake");
                continue;
            }
        }
        let mut pulled = Vec::new();
        let mut resumed = Vec::new();
        let mut failed = false;
        for (candidate, calls) in candidates.iter().zip(games) {
            let calls = match calls {
                Ok(calls) => calls,
                Err(e) => {
                    tracing::error!(battlesnake_id = %snake.battlesnake_id, leaderboard_registration_id = %candidate.leaderboard_registration_id, error = format!("{e:#}"), "Failed to probe snake health");
                    continue;
                }
            };
            let transition = record(
                app_state,
                &mut tx,
                snake,
                backend,
                candidate,
                &calls,
                sweep_started,
            )
            .await;
            match transition {
                Ok(Some(Transition::Paused(problem))) => {
                    pulled.push((candidate.spec.label.clone(), problem))
                }
                Ok(Some(Transition::Resumed)) => resumed.push(candidate.spec.label.clone()),
                Ok(None) => {}
                Err(e) => {
                    tracing::error!(battlesnake_id = %snake.battlesnake_id, leaderboard_registration_id = %candidate.leaderboard_registration_id, error = format!("{e:#}"), "Failed to record health sweep outcome");
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        let receipts = match notify_owner(app_state, &mut tx, snake, &pulled, &resumed).await {
            Ok(receipts) => receipts,
            Err(e) => {
                tracing::error!(battlesnake_id = %snake.battlesnake_id, error = format!("{e:#}"), "Failed to record health notifications");
                continue;
            }
        };
        if let Err(e) = tx.commit().await {
            tracing::error!(battlesnake_id = %snake.battlesnake_id, error = format!("{e:#}"), "Failed to commit health sweep");
            continue;
        }
        for receipt in receipts {
            receipt.log_enqueued();
        }
    }

    Ok(())
}

/// Record one entry's probe and apply any transition it earns.
async fn record(
    app_state: &AppState,
    connection: &mut PgConnection,
    snake: &Battlesnake,
    backend: Option<ProxyBackend>,
    candidate: &Candidate,
    calls: &[HealthCheckCall],
    sweep_started: DateTime<Utc>,
) -> cja::Result<Option<Transition>> {
    let outcome = summarize(calls);
    if outcome.status == HealthCallStatus::ProxyFault {
        if let Some(status) = calls.iter().find_map(HealthCheckCall::redirect_status) {
            tracing::warn!(
                battlesnake_id = %snake.battlesnake_id,
                leaderboard_registration_id = %candidate.leaderboard_registration_id,
                region = snake.engine_region.as_str(),
                backend = backend.map(ProxyBackend::as_str),
                status,
                "Snake redirected its health check; preserving entry state"
            );
        } else {
            tracing::error!(
                battlesnake_id = %snake.battlesnake_id,
                leaderboard_registration_id = %candidate.leaderboard_registration_id,
                region = snake.engine_region.as_str(),
                backend = backend.map(ProxyBackend::as_str),
                "Engine proxy fault during health sweep; preserving entry state"
            );
        }
        return Ok(None);
    }
    if candidate.paused {
        apply_recovery_probe(
            app_state,
            connection,
            snake,
            candidate,
            &outcome,
            sweep_started,
        )
        .await
    } else {
        apply_probe(
            app_state,
            connection,
            snake,
            candidate,
            &outcome,
            sweep_started,
        )
        .await
    }
}

/// Record a probe of an entry in matchmaking; pull it once the failure streak
/// crosses the threshold.
async fn apply_probe(
    app_state: &AppState,
    connection: &mut PgConnection,
    snake: &Battlesnake,
    candidate: &Candidate,
    outcome: &ProbeOutcome,
    sweep_started: DateTime<Utc>,
) -> cja::Result<Option<Transition>> {
    let registration_id = candidate.leaderboard_registration_id;
    if outcome.status == HealthCallStatus::Healthy {
        leaderboard_registration::record_success(connection, registration_id, sweep_started)
            .await?;
        return Ok(None);
    }

    let Some(failures) = leaderboard_registration::record_failure(
        connection,
        registration_id,
        &outcome.failure_summary,
        sweep_started,
    )
    .await?
    else {
        // The owner paused it meanwhile.
        return Ok(None);
    };
    let threshold = app_state.config.snake_health_failure_threshold;
    tracing::info!(
        battlesnake_id = %snake.battlesnake_id,
        snake_name = %snake.name,
        failure = %outcome.failure_summary,
        leaderboard = %candidate.spec.label,
        consecutive_failures = failures,
        threshold,
        "Snake failed health probe"
    );
    if failures < threshold
        || !leaderboard_registration::deactivate(connection, registration_id).await?
    {
        return Ok(None);
    }

    tracing::warn!(
        battlesnake_id = %snake.battlesnake_id,
        snake_name = %snake.name,
        leaderboard = %candidate.spec.label,
        consecutive_failures = failures,
        "Pulled snake from leaderboard matchmaking"
    );
    Ok(Some(Transition::Paused(outcome.failure_summary.clone())))
}

/// Record a recovery probe of a paused entry; put it back once the healthy
/// streak crosses the recovery threshold.
async fn apply_recovery_probe(
    app_state: &AppState,
    connection: &mut PgConnection,
    snake: &Battlesnake,
    candidate: &Candidate,
    outcome: &ProbeOutcome,
    sweep_started: DateTime<Utc>,
) -> cja::Result<Option<Transition>> {
    let registration_id = candidate.leaderboard_registration_id;
    if outcome.status != HealthCallStatus::Healthy {
        leaderboard_registration::record_recovery_failure(
            connection,
            registration_id,
            &outcome.failure_summary,
            sweep_started,
        )
        .await?;
        return Ok(None);
    }

    let Some(successes) = leaderboard_registration::record_recovery_success(
        connection,
        registration_id,
        sweep_started,
    )
    .await?
    else {
        // The owner resumed it meanwhile.
        return Ok(None);
    };
    let threshold = app_state.config.snake_health_recovery_threshold;
    tracing::info!(
        battlesnake_id = %snake.battlesnake_id,
        snake_name = %snake.name,
        leaderboard = %candidate.spec.label,
        consecutive_successes = successes,
        threshold,
        "Paused snake passed recovery probe"
    );
    if successes < threshold
        || !leaderboard_registration::reactivate(connection, registration_id).await?
    {
        return Ok(None);
    }

    tracing::info!(
        battlesnake_id = %snake.battlesnake_id,
        snake_name = %snake.name,
        leaderboard = %candidate.spec.label,
        "Put recovered snake back into leaderboard matchmaking"
    );
    Ok(Some(Transition::Resumed))
}

/// Up to two ladders by name, then how many more.
fn ladder_list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first, second] => format!("{first} and {second}"),
        [first, second, rest @ ..] => {
            let ladders = if rest.len() == 1 { "ladder" } else { "ladders" };
            format!("{first}, {second} and {} more {ladders}", rest.len())
        }
    }
}

/// Every message about one snake shares a lock-screen slot, so the latest
/// replaces the one before.
fn phone_collapse_id(snake: &Battlesnake) -> String {
    format!("snake:{}", snake.battlesnake_id)
}

/// What a phone shows when a snake is pulled from matchmaking.
fn paused_phone_text(snake: &Battlesnake, pulled: &[(String, String)]) -> PhoneText {
    let ladders: Vec<&str> = pulled
        .iter()
        .map(|(ladder, _)| crate::models::leaderboard::ladder_short_name(ladder))
        .collect();
    PhoneText {
        title: format!("{} is out", snake.name),
        body: format!(
            "It gets no games on {} until its server passes our health checks.",
            ladder_list(&ladders)
        ),
        collapse_id: Some(phone_collapse_id(snake)),
    }
}

/// One event of each changed kind per snake and sweep.
async fn notify_owner(
    app_state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    snake: &Battlesnake,
    pulled: &[(String, String)],
    resumed: &[String],
) -> cja::Result<Vec<notifications::RecordResult>> {
    let mut receipts = Vec::new();
    let link = format!("/battlesnakes/{}/profile", snake.battlesnake_id);
    let profile_url = format!("{}{}", app_state.config.base_url, link);
    if !pulled.is_empty() {
        let content = crate::email::messages::matchmaking_deactivated_content(
            &snake.name,
            pulled,
            &profile_url,
        );
        receipts.push(
            notifications::record_with_phone_text_in_tx(
                tx,
                NewNotification {
                    user_id: snake.user_id,
                    kind: NotificationKind::SnakeMatchmakingPaused,
                    title: content.subject.clone(),
                    body: format!(
                        "{} was paused on {} leaderboard(s).",
                        snake.name,
                        pulled.len()
                    ),
                    link: Some(link.clone()),
                    email: Some(NewEmail {
                        subject: Some(content.subject),
                        text: Some(content.text),
                        html_body: Some(content.html_body),
                        recipient: EmailRecipient::Snake(snake.battlesnake_id),
                        claim_imported_account_id: None,
                        notification_email_request_id: None,
                        recovery_user_id: None,
                    }),
                },
                Some(paused_phone_text(snake, pulled)),
            )
            .await?,
        );
    }
    if !resumed.is_empty() {
        let content = crate::email::messages::matchmaking_reactivated_content(
            &snake.name,
            resumed,
            &profile_url,
        );
        let body = format!(
            "{} resumed on {} leaderboard(s).",
            snake.name,
            resumed.len()
        );
        let phone_text = PhoneText {
            title: content.subject.clone(),
            body: body.clone(),
            // Out on one ladder and back on another in the same sweep: both
            // are true, so neither may replace the other.
            collapse_id: pulled.is_empty().then(|| phone_collapse_id(snake)),
        };
        receipts.push(
            notifications::record_with_phone_text_in_tx(
                tx,
                NewNotification {
                    user_id: snake.user_id,
                    kind: NotificationKind::SnakeMatchmakingResumed,
                    title: content.subject.clone(),
                    body,
                    link: Some(link),
                    email: Some(NewEmail {
                        subject: Some(content.subject),
                        text: Some(content.text),
                        html_body: Some(content.html_body),
                        recipient: EmailRecipient::Snake(snake.battlesnake_id),
                        claim_imported_account_id: None,
                        notification_email_request_id: None,
                        recovery_user_id: None,
                    }),
                },
                Some(phone_text),
            )
            .await?,
        );
    }
    Ok(receipts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use sqlx::PgPool;
    use wiremock::matchers::{any, body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone, Copy)]
    enum Bad {
        TimedOut,
        Errored,
    }

    struct Seed {
        pool: PgPool,
        snake_id: Uuid,
    }

    impl Seed {
        async fn new(pool: &PgPool, url: &str) -> cja::Result<Self> {
            let user_id = sqlx::query_scalar!(
                "INSERT INTO users (username)
                 VALUES ('sweep-owner')
                 RETURNING user_id",
            )
            .fetch_one(pool)
            .await?;
            let snake_id = sqlx::query_scalar!(
                "INSERT INTO battlesnakes (user_id, name, url)
                 VALUES ($1, 'sweepy', $2)
                 RETURNING battlesnake_id",
                user_id,
                url,
            )
            .fetch_one(pool)
            .await?;
            Ok(Self {
                pool: pool.clone(),
                snake_id,
            })
        }

        /// Enter the snake in a fresh 11x11 leaderboard.
        async fn join(&self, name: &str, game_type: &str, match_size: i32) -> cja::Result<Uuid> {
            let leaderboard_id = sqlx::query_scalar!(
                "INSERT INTO leaderboards (name, game_type, board_size, match_size)
                 VALUES ($1, $2, '11x11', $3)
                 RETURNING leaderboard_id",
                name,
                game_type,
                match_size,
            )
            .fetch_one(&self.pool)
            .await?;
            Ok(crate::models::leaderboard::get_or_create_entry(
                &self.pool,
                leaderboard_id,
                self.snake_id,
            )
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id)
        }

        /// One leaderboard game `minutes_ago` in which the entry made `bad`
        /// unusable moves and `good` fine ones.
        async fn game(
            &self,
            entry_id: Uuid,
            minutes_ago: i32,
            bad: usize,
            good: usize,
            kind: Bad,
        ) -> cja::Result<()> {
            let game_id = sqlx::query_scalar!(
                "INSERT INTO games (board_size, game_type, status, created_at)
                 VALUES ('11x11', 'Standard', 'finished', NOW() - make_interval(mins => $1))
                 RETURNING game_id",
                minutes_ago,
            )
            .fetch_one(&self.pool)
            .await?;
            let game_battlesnake_id = sqlx::query_scalar!(
                "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id, created_at)
                 SELECT $1, $2, created_at FROM games WHERE game_id = $1
                 RETURNING game_battlesnake_id",
                game_id,
                entry_id,
            )
            .fetch_one(&self.pool)
            .await?;
            for turn in 0..bad + good {
                let is_bad = turn < bad;
                let turn_id = sqlx::query_scalar!(
                    "INSERT INTO turns (game_id, turn_number) VALUES ($1, $2) RETURNING turn_id",
                    game_id,
                    turn as i32,
                )
                .fetch_one(&self.pool)
                .await?;
                sqlx::query!(
                    "INSERT INTO snake_turns
                         (turn_id, game_battlesnake_id, direction, latency_ms, timed_out, errored, created_at)
                     VALUES ($1, $2, 'up', $3, $4, $5, NOW() - make_interval(mins => $6))",
                    turn_id,
                    game_battlesnake_id,
                    (!is_bad || matches!(kind, Bad::Errored)).then_some(40),
                    is_bad && matches!(kind, Bad::TimedOut),
                    is_bad && matches!(kind, Bad::Errored),
                    minutes_ago,
                )
                .execute(&self.pool)
                .await?;
            }
            Ok(())
        }

        /// Make the snake's server fail everything its real games ask of it.
        async fn broken_games(&self, entry_id: Uuid) -> cja::Result<()> {
            self.game(entry_id, 20, 20, 0, Bad::TimedOut).await
        }
    }

    struct Health {
        disabled: bool,
        reason: Option<String>,
        failures: i32,
        successes: i32,
        last_failure: Option<String>,
        checked: bool,
    }

    async fn health(pool: &PgPool, entry_id: Uuid) -> cja::Result<Health> {
        let row = sqlx::query!(
            r#"SELECT r.disabled_at IS NOT NULL AS "disabled!", r.disabled_reason,
                      r.health_consecutive_failures, r.health_consecutive_successes,
                      r.health_last_failure, r.health_last_checked_at
             FROM leaderboard_registrations r
             JOIN leaderboard_entries le
               ON le.leaderboard_id = r.leaderboard_id AND le.battlesnake_id = r.battlesnake_id
             WHERE le.leaderboard_entry_id = $1"#,
            entry_id,
        )
        .fetch_one(pool)
        .await?;
        Ok(Health {
            disabled: row.disabled,
            reason: row.disabled_reason,
            failures: row.health_consecutive_failures,
            successes: row.health_consecutive_successes,
            last_failure: row.health_last_failure,
            checked: row.health_last_checked_at.is_some(),
        })
    }

    /// Simulate a real sweep interval passing: push every registration's last check
    /// past the probe-count spacing gate.
    async fn age_checks(pool: &PgPool) -> cja::Result<()> {
        sqlx::query!(
            "UPDATE leaderboard_registrations
             SET health_last_checked_at = health_last_checked_at - INTERVAL '31 minutes'"
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// The registration behind a test entry (the health state's home).
    async fn registration_of(pool: &PgPool, entry_id: Uuid) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar!(
            "SELECT r.leaderboard_registration_id
             FROM leaderboard_entries le
             JOIN leaderboard_registrations r
               ON r.leaderboard_id = le.leaderboard_id AND r.battlesnake_id = le.battlesnake_id
             WHERE le.leaderboard_entry_id = $1",
            entry_id
        )
        .fetch_one(pool)
        .await?)
    }

    async fn pause(pool: &PgPool, entry_id: Uuid) -> cja::Result<()> {
        let registration_id = registration_of(pool, entry_id).await?;
        let failed = leaderboard_registration::record_failure(
            &mut *pool.acquire().await?,
            registration_id,
            "was down",
            Utc::now(),
        )
        .await?;
        assert_eq!(failed, Some(1));
        assert!(
            leaderboard_registration::deactivate(&mut *pool.acquire().await?, registration_id)
                .await?
        );
        Ok(())
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    async fn healthy_snake_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"up"}"#))
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    async fn broken_snake_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        server
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failed_probe_logs_snake_name_and_failure(pool: PgPool) -> cja::Result<()> {
        let capture = crate::test_capture::Capture::shared();
        let name = Uuid::new_v4().to_string();
        let failure = Uuid::new_v4().to_string();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(format!(r#"{{"move":"{failure}"}}"#)),
            )
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        sqlx::query!(
            "UPDATE battlesnakes SET name = $1 WHERE battlesnake_id = $2",
            name,
            seed.snake_id
        )
        .execute(&pool)
        .await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        seed.broken_games(entry).await?;
        let mut app_state = AppState::test_from_pool(pool.clone());
        let mut config = (*app_state.config).clone();
        config.snake_health_failure_threshold = 1;
        app_state.config = std::sync::Arc::new(config);
        run_sweep(&app_state).await?;
        let lines = capture.log_lines();
        for message in [
            "Snake failed health probe",
            "Pulled snake from leaderboard matchmaking",
        ] {
            let line = lines
                .iter()
                .find(|line| {
                    line.get("message").map(String::as_str) == Some(message)
                        && line.get("battlesnake_id") == Some(&seed.snake_id.to_string())
                })
                .expect("sweeper event");
            assert_eq!(line.get("snake_name"), Some(&name), "{line:?}");
            if message == "Snake failed health probe" {
                assert!(
                    line.get("failure")
                        .is_some_and(|value| value.contains(&failure)),
                    "{line:?}"
                );
            }
        }
        let state = health(&pool, entry).await?;
        assert!(state.disabled);
        assert!(
            state
                .last_failure
                .is_some_and(|value| value.contains(&failure))
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn recovery_probe_logs_snake_name(pool: PgPool) -> cja::Result<()> {
        let capture = crate::test_capture::Capture::shared();
        let server = healthy_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let name = Uuid::new_v4().to_string();
        sqlx::query!(
            "UPDATE battlesnakes SET name = $1 WHERE battlesnake_id = $2",
            name,
            seed.snake_id
        )
        .execute(&pool)
        .await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        pause(&pool, entry).await?;
        age_checks(&pool).await?;
        let mut app_state = AppState::test_from_pool(pool.clone());
        let mut config = (*app_state.config).clone();
        config.snake_health_recovery_threshold = 1;
        app_state.config = std::sync::Arc::new(config);
        run_sweep(&app_state).await?;
        let lines = capture.log_lines();
        for message in [
            "Paused snake passed recovery probe",
            "Put recovered snake back into leaderboard matchmaking",
        ] {
            let line = lines
                .iter()
                .find(|line| {
                    line.get("message").map(String::as_str) == Some(message)
                        && line.get("battlesnake_id") == Some(&seed.snake_id.to_string())
                })
                .expect("sweeper event");
            assert_eq!(line.get("snake_name"), Some(&name), "{line:?}");
        }
        assert!(!health(&pool, entry).await?.disabled);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn healthy_snakes_get_no_probe_traffic(pool: PgPool) -> cja::Result<()> {
        let server = healthy_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let playing = seed.join("Standard", "Standard", 4).await?;
        let idle = seed.join("Duels", "Standard", 2).await?;
        seed.game(playing, 10, 0, 150, Bad::TimedOut).await?;
        // One arena-side stall is noise, not evidence.
        seed.game(playing, 5, 1, 149, Bad::TimedOut).await?;
        // Neither is a snake that searches right up to the deadline and
        // often overshoots it: just under the threshold, it plays.
        let deadline_pusher = seed.join("Constrictor", "Constrictor", 4).await?;
        seed.game(deadline_pusher, 10, 49, 51, Bad::TimedOut)
            .await?;

        run_sweep(&AppState::test_from_pool(pool.clone())).await?;

        assert_eq!(requests(&server).await, 0);
        assert!(!health(&pool, playing).await?.checked);
        assert!(!health(&pool, idle).await?.checked);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn timeouts_trigger_a_probe_shaped_like_the_leaderboard(pool: PgPool) -> cja::Result<()> {
        let server = healthy_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let royale = seed.join("Royale", "Royale", 4).await?;
        seed.game(royale, 10, 30, 10, Bad::TimedOut).await?;
        let app_state = AppState::test_from_pool(pool.clone());

        run_sweep(&app_state).await?;

        let received = server.received_requests().await.unwrap();
        let paths: Vec<&str> = received.iter().map(|r| r.url.path()).collect();
        assert_eq!(
            paths,
            ["/start", "/move", "/move", "/end"],
            "no GET / in sweeps"
        );
        let start: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(start["game"]["map"], "royale");
        assert_eq!(start["game"]["source"], "arena");
        assert_eq!(start["board"]["snakes"].as_array().unwrap().len(), 4);
        let state = health(&pool, royale).await?;
        assert!(state.checked);
        assert_eq!(state.failures, 0);

        // The evidence was spent on that probe: the next sweep leaves it be.
        run_sweep(&app_state).await?;
        assert_eq!(requests(&server).await, 4);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn errored_moves_are_evidence_too(pool: PgPool) -> cja::Result<()> {
        let server = healthy_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        // Exactly at the threshold counts.
        seed.game(entry, 10, 25, 25, Bad::Errored).await?;

        run_sweep(&AppState::test_from_pool(pool.clone())).await?;

        assert_eq!(requests(&server).await, 4);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn evidence_from_before_the_last_probe_does_not_count(pool: PgPool) -> cja::Result<()> {
        let server = healthy_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        seed.game(entry, 30, 20, 0, Bad::TimedOut).await?;
        sqlx::query!(
            "UPDATE leaderboard_registrations r SET health_last_checked_at = NOW() - INTERVAL '10 minutes'
             FROM leaderboard_entries le WHERE le.leaderboard_entry_id = $1 AND r.leaderboard_id = le.leaderboard_id AND r.battlesnake_id = le.battlesnake_id",
            entry
        )
        .execute(&pool)
        .await?;

        run_sweep(&AppState::test_from_pool(pool.clone())).await?;

        assert_eq!(requests(&server).await, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failing_entry_is_pulled_after_threshold_sweeps(pool: PgPool) -> cja::Result<()> {
        let server = broken_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        seed.broken_games(entry).await?;
        let app_state = AppState::test_from_pool(pool.clone());
        let threshold = app_state.config.snake_health_failure_threshold;
        assert!(threshold >= 2, "test assumes a multi-sweep threshold");

        // Once failing, it keeps being probed with no new evidence, and
        // stays in matchmaking until the threshold.
        for expected in 1..threshold {
            run_sweep(&app_state).await?;
            let state = health(&pool, entry).await?;
            assert_eq!(state.failures, expected);
            assert!(!state.disabled);
            age_checks(&pool).await?;
        }
        run_sweep(&app_state).await?;

        let state = health(&pool, entry).await?;
        assert!(state.disabled);
        assert_eq!(state.reason.as_deref(), Some(DISABLED_REASON_HEALTH));
        assert_eq!(state.failures, threshold);
        // The /start 500 is only a warning; the /move 500 is what pulled it.
        let failure = state.last_failure.unwrap();
        assert!(failure.starts_with("POST /move (turn 0):"), "{failure}");
        assert!(!failure.contains("POST /start"), "{failure}");
        let events = sqlx::query!("SELECT n.kind, n.user_id, n.title, n.link, e.battlesnake_id FROM notifications n JOIN notification_emails e USING (notification_id)").fetch_all(&pool).await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "snake_matchmaking_paused");
        assert_eq!(events[0].battlesnake_id, Some(seed.snake_id));
        assert!(events[0].title.contains("paused"));
        assert!(
            events[0]
                .link
                .as_deref()
                .unwrap_or_default()
                .starts_with("/battlesnakes/")
        );
        run_sweep(&app_state).await?;
        let event_count = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notifications")
            .fetch_one(&pool)
            .await?;
        assert_eq!(event_count, 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failed_notification_enqueue_rolls_back_health_transition(
        pool: PgPool,
    ) -> cja::Result<()> {
        let server = broken_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        seed.broken_games(entry).await?;
        let mut app_state = AppState::test_from_pool(pool.clone());
        let mut config = (*app_state.config).clone();
        config.snake_health_failure_threshold = 1;
        app_state.config = std::sync::Arc::new(config);
        sqlx::query!("ALTER TABLE jobs ADD CONSTRAINT reject_notification_job CHECK (name <> 'SendNotificationEmailJob')").execute(&pool).await?;
        run_sweep(&app_state).await?;
        let state = health(&pool, entry).await?;
        assert!(!state.disabled);
        assert_eq!(state.failures, 0);
        let notices = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notifications")
            .fetch_one(&pool)
            .await?;
        assert_eq!(notices, 0);
        sqlx::query!("ALTER TABLE jobs DROP CONSTRAINT reject_notification_job")
            .execute(&pool)
            .await?;
        run_sweep(&app_state).await?;
        assert!(health(&pool, entry).await?.disabled);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failed_entry_rolls_back_its_snake_but_other_snake_commits(
        pool: PgPool,
    ) -> cja::Result<()> {
        let server = broken_snake_server().await;
        let first = Seed::new(&pool, &server.uri()).await?;
        let first_a = first.join("A First", "Standard", 4).await?;
        let first_z = first.join("Z Fails", "Standard", 4).await?;
        first.broken_games(first_a).await?;
        first.broken_games(first_z).await?;

        let second_user: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username) VALUES ('second-sweep-owner') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await?;
        let second_snake: Uuid = sqlx::query_scalar("INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, 'second-sweep-snake', $2) RETURNING battlesnake_id")
            .bind(second_user).bind(server.uri()).fetch_one(&pool).await?;
        let second = Seed {
            pool: pool.clone(),
            snake_id: second_snake,
        };
        let good_entry = second.join("Other Snake", "Standard", 4).await?;
        second.broken_games(good_entry).await?;

        // The first registration's update is valid, but the next aborts its
        // entire snake transaction. The independent snake must still commit.
        // DDL cannot take parameters; the UUID was generated by the DB.
        let first_z_registration = registration_of(&pool, first_z).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("ALTER TABLE leaderboard_registrations ADD CONSTRAINT reject_one_health_registration CHECK (leaderboard_registration_id <> '{first_z_registration}'::uuid OR health_consecutive_failures = 0)")))
            .execute(&pool).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let mut config = (*state.config).clone();
        config.snake_health_failure_threshold = 1;
        state.config = std::sync::Arc::new(config);
        run_sweep(&state).await?;

        assert_eq!(health(&pool, first_a).await?.failures, 0);
        assert_eq!(health(&pool, first_z).await?.failures, 0);
        assert!(!health(&pool, first_a).await?.disabled);
        assert!(health(&pool, good_entry).await?.disabled);
        let notices: Vec<Uuid> = sqlx::query_scalar("SELECT user_id FROM notifications")
            .fetch_all(&pool)
            .await?;
        assert_eq!(notices, [second_user]);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn one_sweep_groups_pause_and_resume_and_records_without_email_address(
        pool: PgPool,
    ) -> cja::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .and(body_partial_json(
                serde_json::json!({"game": {"map": "royale"}}),
            ))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"up"}"#))
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let failing_a = seed.join("Royale A", "Royale", 4).await?;
        let failing_b = seed.join("Royale B", "Royale", 4).await?;
        let recovering = seed.join("Standard Recovery", "Standard", 4).await?;
        seed.broken_games(failing_a).await?;
        seed.broken_games(failing_b).await?;
        pause(&pool, recovering).await?;
        age_checks(&pool).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let mut config = (*state.config).clone();
        config.snake_health_failure_threshold = 1;
        config.snake_health_recovery_threshold = 1;
        state.config = std::sync::Arc::new(config);
        run_sweep(&state).await?;

        let events: Vec<(String, Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT n.kind, n.user_id, e.battlesnake_id FROM notifications n JOIN notification_emails e USING (notification_id) ORDER BY n.kind",
        ).fetch_all(&pool).await?;
        assert_eq!(
            events.len(),
            2,
            "multiple winners of a kind produce one event"
        );
        assert_eq!(events[0].0, "snake_matchmaking_paused");
        assert_eq!(events[1].0, "snake_matchmaking_resumed");
        assert!(
            events
                .iter()
                .all(|(_, _, snake)| *snake == Some(seed.snake_id))
        );
        let mut connection = pool.acquire().await?;
        assert_eq!(
            leaderboard_registration::owner_notification_email(&mut connection, seed.snake_id)
                .await?,
            None
        );
        run_sweep(&state).await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications")
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 2);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_royale_only_crash_pulls_only_the_royale_entry(pool: PgPool) -> cja::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .and(body_partial_json(
                serde_json::json!({"game": {"map": "royale"}}),
            ))
            .respond_with(ResponseTemplate::new(500).set_body_string("hazards?!"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"up"}"#))
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let royale = seed.join("Royale", "Royale", 4).await?;
        let duels = seed.join("Duels", "Standard", 2).await?;
        seed.broken_games(royale).await?;
        seed.broken_games(duels).await?;
        let app_state = AppState::test_from_pool(pool.clone());

        for _ in 0..app_state.config.snake_health_failure_threshold {
            run_sweep(&app_state).await?;
            age_checks(&pool).await?;
        }

        let royale = health(&pool, royale).await?;
        assert!(royale.disabled);
        assert_eq!(royale.reason.as_deref(), Some(DISABLED_REASON_HEALTH));
        let duels = health(&pool, duels).await?;
        assert!(!duels.disabled, "Duels games work fine");
        assert_eq!(duels.failures, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn paused_entry_comes_back_after_recovery_threshold(pool: PgPool) -> cja::Result<()> {
        let server = healthy_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        pause(&pool, entry).await?;
        let app_state = AppState::test_from_pool(pool.clone());
        let threshold = app_state.config.snake_health_recovery_threshold;
        assert!(threshold >= 2, "test assumes a multi-sweep threshold");

        for expected in 1..threshold {
            age_checks(&pool).await?;
            run_sweep(&app_state).await?;
            let state = health(&pool, entry).await?;
            assert_eq!(state.successes, expected);
            assert!(state.disabled);
        }
        // A piled-up sweep inside the spacing window must not fake the last
        // step of the streak.
        run_sweep(&app_state).await?;
        assert_eq!(health(&pool, entry).await?.successes, threshold - 1);

        age_checks(&pool).await?;
        run_sweep(&app_state).await?;
        let state = health(&pool, entry).await?;
        assert!(!state.disabled);
        assert_eq!(state.reason, None);
        assert_eq!((state.failures, state.successes), (0, 0));
        let notices =
            sqlx::query!("SELECT kind FROM notifications ORDER BY created_at, notification_id")
                .fetch_all(&pool)
                .await?;
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, "snake_matchmaking_resumed");
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failed_recovery_probe_resets_the_streak(pool: PgPool) -> cja::Result<()> {
        let server = broken_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        pause(&pool, entry).await?;
        age_checks(&pool).await?;
        assert_eq!(
            leaderboard_registration::record_recovery_success(
                &mut *pool.acquire().await?,
                registration_of(&pool, entry).await?,
                Utc::now()
            )
            .await?,
            Some(1)
        );

        age_checks(&pool).await?;
        run_sweep(&AppState::test_from_pool(pool.clone())).await?;

        let state = health(&pool, entry).await?;
        assert_eq!(state.successes, 0);
        assert!(state.disabled);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retirement_during_probe_preserves_health_pause_and_sends_no_notice(
        pool: PgPool,
    ) -> cja::Result<()> {
        use crate::models::battlesnake::{
            self, RetireBattlesnakeOutcome, UnretireBattlesnakeOutcome,
        };
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"move":"up"}"#)
                    .set_delay(std::time::Duration::from_secs(2)),
            )
            .mount(&server)
            .await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed
            .join("Recovery After Retirement", "Standard", 4)
            .await?;
        pause(&pool, entry).await?;
        age_checks(&pool).await?;
        let owner: Uuid =
            sqlx::query_scalar("SELECT user_id FROM battlesnakes WHERE battlesnake_id = $1")
                .bind(seed.snake_id)
                .fetch_one(&pool)
                .await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let mut config = (*state.config).clone();
        config.snake_health_recovery_threshold = 1;
        state.config = std::sync::Arc::new(config);
        let sweep = tokio::spawn(async move { run_sweep(&state).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while requests(&server).await == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(
            battlesnake::retire_battlesnake(&pool, seed.snake_id, owner).await?,
            RetireBattlesnakeOutcome::Retired {
                withdrawn_registrations: 0
            }
        );
        sweep.await??;
        let paused = health(&pool, entry).await?;
        assert!(paused.disabled);
        assert_eq!(paused.reason.as_deref(), Some("health"));
        assert_eq!(paused.successes, 0);
        let notices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications")
            .fetch_one(&pool)
            .await?;
        assert_eq!(notices, 0);
        assert_eq!(
            battlesnake::unretire_battlesnake(&pool, seed.snake_id, owner).await?,
            UnretireBattlesnakeOutcome::Unretired
        );
        assert_eq!(
            health(&pool, entry).await?.reason.as_deref(),
            Some("health")
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retired_boards_and_manual_pauses_are_never_probed(pool: PgPool) -> cja::Result<()> {
        let server = broken_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let retired = seed.join("Retired", "Standard", 4).await?;
        let paused = seed.join("Paused", "Standard", 4).await?;
        seed.broken_games(retired).await?;
        seed.broken_games(paused).await?;
        sqlx::query!("UPDATE leaderboards SET disabled_at = NOW() WHERE name = 'Retired'")
            .execute(&pool)
            .await?;
        let paused_league = sqlx::query_scalar!(
            "SELECT leaderboard_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
            paused
        )
        .fetch_one(&pool)
        .await?;
        leaderboard_registration::set_registration_disabled(
            &pool,
            paused_league,
            seed.snake_id,
            Some(Utc::now()),
        )
        .await?;

        run_sweep(&AppState::test_from_pool(pool.clone())).await?;

        assert_eq!(requests(&server).await, 0);
        Ok(())
    }

    /// Probes use the snake's current backend, and a fault names it.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn probes_go_to_the_snakes_pinned_backend(pool: PgPool) -> cja::Result<()> {
        let capture = crate::test_capture::Capture::shared();
        let (cloud_run, aws) = (healthy_snake_server().await, MockServer::start().await);
        Mock::given(any())
            .respond_with(ResponseTemplate::new(502))
            .mount(&aws)
            .await;
        let seed = Seed::new(&pool, "https://example.com/pinned").await?;
        sqlx::query("UPDATE battlesnakes SET engine_region = 'us-east4' WHERE battlesnake_id = $1")
            .bind(seed.snake_id)
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO engine_proxy_pins (battlesnake_id, backend) VALUES ($1, 'aws-us-east-1')",
        )
        .bind(seed.snake_id)
        .execute(&pool)
        .await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        seed.broken_games(entry).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
        config.engine_proxy.token = Some("test-token".to_string());
        config.engine_proxy.us_east4_url = cloud_run.uri();
        config.engine_proxy.aws_us_east_1_url = Some(aws.uri());

        run_sweep(&state).await?;

        assert_eq!(requests(&aws).await, 1, "stops at the first fault");
        assert_eq!(requests(&cloud_run).await, 0);
        let lines = capture.log_lines();
        let fault = lines
            .iter()
            .find(|line| {
                line.get("battlesnake_id") == Some(&seed.snake_id.to_string())
                    && line.get("message").is_some_and(|message| {
                        message.starts_with("Engine proxy fault during health sweep")
                    })
            })
            .expect("fault log");
        assert_eq!(fault.get("region").map(String::as_str), Some("us-east4"));
        assert_eq!(
            fault.get("backend").map(String::as_str),
            Some("aws-us-east-1")
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn probes_follow_the_owners_switch(pool: PgPool) -> cja::Result<()> {
        let snake = healthy_snake_server().await;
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
        let seed = Seed::new(&pool, &snake.uri()).await?;
        let owner: Uuid = sqlx::query_scalar(
            "UPDATE battlesnakes SET engine_region = 'us-east4' WHERE battlesnake_id = $1
             RETURNING user_id",
        )
        .bind(seed.snake_id)
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "UPDATE engine_proxy_backends SET weight = 100 - weight WHERE region = 'us-east4'",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
             VALUES ($1, 'cloud-run-us-east4', now() + interval '7 days')",
        )
        .bind(seed.snake_id)
        .execute(&pool)
        .await?;
        let entry = seed.join("Standard", "Standard", 4).await?;
        seed.broken_games(entry).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
        config.engine_proxy.token = Some("test-token".to_string());
        config.engine_proxy.us_east4_url = cloud_run.uri();
        config.engine_proxy.aws_us_east_1_url = Some(aws.uri());

        for (switch, probed, spared) in [
            (None, &cloud_run, &aws),
            (Some(true), &aws, &cloud_run),
            (Some(false), &cloud_run, &aws),
        ] {
            if let Some(to_aws) = switch {
                crate::proxy_backend::switch_snake(
                    &pool,
                    &state.config.engine_proxy,
                    seed.snake_id,
                    owner,
                    to_aws,
                )
                .await?;
            }
            // Never checked, so the broken games count as evidence again.
            sqlx::query("UPDATE leaderboard_registrations SET health_last_checked_at = NULL")
                .execute(&pool)
                .await?;
            let (probed_before, spared_before) = (requests(probed).await, requests(spared).await);

            run_sweep(&state).await?;

            assert!(requests(probed).await > probed_before, "{switch:?}");
            assert_eq!(requests(spared).await, spared_before, "{switch:?}");
        }
        assert_eq!(requests(&snake).await, 0, "nothing is called directly");
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn proxy_fault_preserves_entry_state(pool: PgPool) -> cja::Result<()> {
        let proxy = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(502))
            .mount(&proxy)
            .await;
        let seed = Seed::new(&pool, "https://example.com/eu").await?;
        sqlx::query!(
            "UPDATE battlesnakes SET engine_region = 'europe-west4' WHERE battlesnake_id = $1",
            seed.snake_id
        )
        .execute(&pool)
        .await?;
        let suspect = seed.join("Standard", "Standard", 4).await?;
        let paused = seed.join("Duels", "Standard", 2).await?;
        seed.broken_games(suspect).await?;
        pause(&pool, paused).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
        config.engine_proxy.token = Some("test-token".to_string());
        config.engine_proxy.europe_west4_url = proxy.uri();

        for _ in 0..=state.config.snake_health_failure_threshold {
            run_sweep(&state).await?;
            age_checks(&pool).await?;
        }

        assert!(requests(&proxy).await > 0, "the sweep did try");
        let suspect = health(&pool, suspect).await?;
        assert!(!suspect.disabled);
        assert_eq!(suspect.failures, 0);
        let paused = health(&pool, paused).await?;
        assert!(paused.disabled);
        assert_eq!(paused.successes, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn redirect_preserves_entry_state(pool: PgPool) -> cja::Result<()> {
        let capture = crate::test_capture::Capture::shared();
        let (proxy, second_host) = (MockServer::start().await, healthy_snake_server().await);
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", format!("{}/elsewhere", second_host.uri()))
                    .insert_header("X-Battlesnake-Latency-Ms", "12"),
            )
            .mount(&proxy)
            .await;
        let seed = Seed::new(&pool, "https://example.com/eu").await?;
        sqlx::query(
            "UPDATE battlesnakes SET engine_region = 'europe-west4' WHERE battlesnake_id = $1",
        )
        .bind(seed.snake_id)
        .execute(&pool)
        .await?;
        let suspect = seed.join("Standard", "Standard", 4).await?;
        let paused = seed.join("Duels", "Standard", 2).await?;
        seed.broken_games(suspect).await?;
        pause(&pool, paused).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
        config.engine_proxy.token = Some("test-token".to_string());
        config.engine_proxy.europe_west4_url = proxy.uri();

        // One short of each threshold, so a step either way would show.
        let (failing, recovering) = (
            state.config.snake_health_failure_threshold - 1,
            state.config.snake_health_recovery_threshold - 1,
        );
        assert!(failing > 0 && recovering > 0, "both streaks are under way");
        let sweeps = state.config.snake_health_failure_threshold + 1;
        let registrations = [
            registration_of(&pool, suspect).await?,
            registration_of(&pool, paused).await?,
        ];
        let message = "Snake redirected its health check; preserving entry state";
        let redirect_logs = |registration: Uuid| {
            capture
                .log_lines()
                .into_iter()
                .filter(|line| {
                    line.get("leaderboard_registration_id") == Some(&registration.to_string())
                        && line.get("message").map(String::as_str) == Some(message)
                })
                .collect::<Vec<_>>()
        };

        for (failures, successes) in [(0, 0), (failing, recovering)] {
            for (registration, failures, successes) in [
                (registrations[0], failures, 0),
                (registrations[1], failing, successes),
            ] {
                sqlx::query(
                    "UPDATE leaderboard_registrations
                     SET health_consecutive_failures = $2, health_consecutive_successes = $3
                     WHERE leaderboard_registration_id = $1",
                )
                .bind(registration)
                .bind(failures)
                .bind(successes)
                .execute(&pool)
                .await?;
            }
            let logged = registrations.map(|registration| redirect_logs(registration).len());
            let proxied = requests(&proxy).await;

            for _ in 0..sweeps {
                age_checks(&pool).await?;
                run_sweep(&state).await?;
            }

            assert!(requests(&proxy).await > proxied, "the sweep did try");
            assert_eq!(requests(&second_host).await, 0, "not followed");
            for (registration, before) in registrations.into_iter().zip(logged) {
                let lines = redirect_logs(registration);
                assert_eq!(
                    lines.len() - before,
                    sweeps as usize,
                    "every sweep met the redirect"
                );
                for line in lines {
                    assert_eq!(line["battlesnake_id"], seed.snake_id.to_string());
                    assert_eq!(line["status"], "307");
                    assert_eq!(line["region"], "europe-west4");
                    assert_eq!(line["backend"], "cloud-run-europe-west4");
                }
            }
            let suspect = health(&pool, suspect).await?;
            assert!(!suspect.disabled);
            assert_eq!((suspect.failures, suspect.successes), (failures, 0));
            let paused = health(&pool, paused).await?;
            assert!(paused.disabled);
            assert_eq!(paused.reason.as_deref(), Some("health"));
            assert_eq!((paused.failures, paused.successes), (failing, successes));
        }

        let snake_id = seed.snake_id.to_string();
        assert!(
            !capture.log_lines().iter().any(|line| {
                line.get("battlesnake_id") == Some(&snake_id)
                    && line.get("message").is_some_and(|message| {
                        message.starts_with("Engine proxy fault during health sweep")
                    })
            }),
            "a redirect is not logged as a proxy fault"
        );
        Ok(())
    }

    /// (panel entries, email jobs, phone jobs)
    async fn notices(pool: &PgPool) -> cja::Result<(i64, i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications),
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob'),
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationPhoneJob')",
        )
        .fetch_one(pool)
        .await?)
    }

    async fn owner_phone(seed: &Seed) -> cja::Result<Uuid> {
        use crate::models::phone::{
            AppleEnvironment,
            test_support::{add_phone, public_client, push_token, sign_in},
        };

        let owner = sqlx::query_scalar::<_, Uuid>(
            "SELECT user_id FROM battlesnakes WHERE battlesnake_id = $1",
        )
        .bind(seed.snake_id)
        .fetch_one(&seed.pool)
        .await?;
        let client = public_client(&seed.pool, "Battlesnake").await;
        let app = sign_in(&seed.pool, &client, owner).await;
        add_phone(
            &seed.pool,
            app.grant_id,
            &push_token(1),
            AppleEnvironment::Production,
        )
        .await;
        Ok(owner)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_paused_snake_reaches_its_owners_phone(pool: PgPool) -> cja::Result<()> {
        let server = broken_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Test Ladder 11x11", "Standard", 4).await?;
        seed.broken_games(entry).await?;
        owner_phone(&seed).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        std::sync::Arc::make_mut(&mut state.config).snake_health_failure_threshold = 1;
        run_sweep(&state).await?;
        assert!(health(&pool, entry).await?.disabled);
        assert_eq!(notices(&pool).await?, (1, 1, 1));
        let text: (String, String, Option<String>) =
            sqlx::query_as("SELECT title, body, collapse_id FROM notification_pushes")
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            text,
            (
                "sweepy is out".into(),
                "It gets no games on Test Ladder until its server passes our health checks.".into(),
                Some(format!("snake:{}", seed.snake_id)),
            )
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_paused_snake_without_a_phone_adds_no_job(pool: PgPool) -> cja::Result<()> {
        let server = broken_snake_server().await;
        let seed = Seed::new(&pool, &server.uri()).await?;
        let entry = seed.join("Test Ladder 11x11", "Standard", 4).await?;
        seed.broken_games(entry).await?;
        let mut state = AppState::test_from_pool(pool.clone());
        std::sync::Arc::make_mut(&mut state.config).snake_health_failure_threshold = 1;
        run_sweep(&state).await?;
        assert!(health(&pool, entry).await?.disabled);
        assert_eq!(notices(&pool).await?, (1, 1, 0));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn phone_text_names_two_ladders_and_replaces_only_older_news(
        pool: PgPool,
    ) -> cja::Result<()> {
        let seed = Seed::new(&pool, "https://example.com").await?;
        let owner = owner_phone(&seed).await?;
        let snake = crate::models::battlesnake::get_battlesnakes_by_user_id(&pool, owner)
            .await?
            .remove(0);
        // Only the usual board size is left out.
        let pulled: Vec<(String, String)> = [
            "Duels 11x11",
            "Standard 11x11",
            "Royale 11x11",
            "Maze 19x19",
        ]
        .into_iter()
        .map(|ladder| (ladder.to_owned(), "timed out".to_owned()))
        .collect();
        for (ladders, expected) in [
            (&pulled[..1], "Duels"),
            (&pulled[..2], "Duels and Standard"),
            (&pulled[..3], "Duels, Standard and 1 more ladder"),
            (&pulled[..4], "Duels, Standard and 2 more ladders"),
            (&pulled[3..], "Maze 19x19"),
        ] {
            assert_eq!(
                paused_phone_text(&snake, ladders).body,
                format!(
                    "It gets no games on {expected} until its server passes our health checks."
                )
            );
        }

        let state = AppState::test_from_pool(pool.clone());
        let resumed = ["Royale 11x11".to_owned()];
        let slot = Some(format!("snake:{}", seed.snake_id));
        // Back everywhere: replaces "is out". Out on one ladder and back on
        // another: both stay visible.
        for (pulled, expected) in [
            (
                &pulled[..0],
                vec![("snake_matchmaking_resumed", slot.clone())],
            ),
            (
                &pulled[..1],
                vec![
                    ("snake_matchmaking_paused", slot.clone()),
                    ("snake_matchmaking_resumed", None),
                ],
            ),
        ] {
            let mut tx = pool.begin().await?;
            notify_owner(&state, &mut tx, &snake, pulled, &resumed).await?;
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT n.kind, p.collapse_id FROM notification_pushes p
                 JOIN notifications n USING (notification_id) ORDER BY n.kind",
            )
            .fetch_all(&mut *tx)
            .await?;
            let rows: Vec<(&str, Option<String>)> = rows
                .iter()
                .map(|(kind, slot)| (kind.as_str(), slot.clone()))
                .collect();
            assert_eq!(rows, expected);
            tx.rollback().await?;
        }
        Ok(())
    }
}
