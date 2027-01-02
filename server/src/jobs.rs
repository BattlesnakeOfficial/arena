use crate::apple_push::{Answer, PushMessage};
use crate::models::phone::{self, DeliveryOutcome, Eligibility, Phone, Target};
use crate::state::AppState;

use chrono::{TimeDelta, Utc};
use cja::jobs::{Concurrency, ConcurrencySlot, Job};
use color_eyre::eyre::{Context as _, eyre};
use futures::stream::{FuturesUnordered, StreamExt as _};
use serde::{Deserialize, Serialize};
use std::num::NonZeroUsize;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::aws_move_notice::{self, AwsMoveNoticeJob};
use crate::notifications::{NotificationChannel, NotificationKind};
use crate::play_shutdown_notices::PlayShutdownNoticeJob;

/// The shared budget name: one archive operation at a time per process,
/// across BOTH remaining archive job types (`NativeBackupSingleGameJob`,
/// `PruneGameTurnsJob`) via cja's `Concurrency::PerProcessShared`
/// (cja #97 / DEV-2431, adopted here in DEV-2432). The engine-DB members
/// of this key left with the engine-DB code (DEV-1545). The wait happens
/// at claim — while the key is saturated, every archive row is invisible to
/// the claim query, so a wedged holder parks ZERO workers. Both types
/// MUST reference this same const: cja fails worker startup on
/// conflicting limits for one key, but same-limit-different-key is silent.
const BACKUP_ARCHIVE_KEY: &str = "archive";
const BACKUP_ARCHIVE_CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
    key: BACKUP_ARCHIVE_KEY,
    limit: NonZeroUsize::MIN,
};
/// Hold-time bound for one archive attempt (was `BACKUP_SLOT_HOLD_LIMIT`,
/// the 2026-11-16 incident-fix wedge bound). The wait no longer counts:
/// it happens at claim, outside the attempt.
const BACKUP_ARCHIVE_MAX_RUNTIME: Duration = Duration::from_secs(5 * 60);

/// One video render at a time per process, across BOTH video render job
/// types (`RenderClearVideoJob`, `RenderGameClipJob`) via cja's
/// `Concurrency::PerProcessShared` (cja #97 / DEV-2432 pattern). The
/// BACKUP_SLOT lesson: two `PerProcess(1)` types would be 2 concurrent
/// renders. Both types MUST reference this same const — cja fails worker
/// startup on conflicting limits for one key, but same-limit-different-
/// key is silent.
const VIDEO_RENDER_CONCURRENCY_KEY: &str = "video-render";
const VIDEO_RENDER_CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
    key: VIDEO_RENDER_CONCURRENCY_KEY,
    limit: NonZeroUsize::MIN,
};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SendNotificationEmailJob {
    pub notification_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for SendNotificationEmailJob {
    const NAME: &'static str = "SendNotificationEmailJob";

    async fn run(&self, state: AppState) -> cja::Result<()> {
        use crate::email::{
            SendOutcome,
            messages::{self, EmailContent},
        };
        use crate::models::{
            claim_email_token, leaderboard_registration, notification, notification_email,
        };

        let _permit = state.mailer.acquire_delivery_permit().await?;
        let mut tx = state.db.begin().await?;
        let Some(email) = sqlx::query!(
            "SELECT subject, text, html_body, recipient_override, battlesnake_id, recipient_user, claim_imported_account_id, notification_email_request_id, recovery_user_id, outcome FROM notification_emails WHERE notification_id = $1 FOR UPDATE",
            self.notification_id
        ).fetch_optional(&mut *tx).await? else { return Ok(()); };
        if email.outcome.is_some() {
            return Ok(());
        }
        let event = sqlx::query!(
            "SELECT user_id, kind FROM notifications WHERE notification_id = $1",
            self.notification_id
        )
        .fetch_one(&mut *tx)
        .await?;
        let kind = NotificationKind::parse(&event.kind);
        let mut terminal = None;
        if kind.is_none() {
            tracing::warn!(notification_id = %self.notification_id, "Unknown notification kind");
            terminal = Some("no_recipient");
        }
        if let Some(kind) = kind
            && !notification::effective_enabled(
                &mut tx,
                event.user_id,
                kind,
                NotificationChannel::Email,
            )
            .await?
        {
            terminal = Some("opted_out");
        }
        if !state.mailer.is_enabled() {
            terminal.get_or_insert("transport_disabled");
        }
        let mut recipient = None;
        let mut confirmation_request = None;
        if terminal.is_none()
            && let Some(kind) = kind
        {
            if kind.toggleable() {
                recipient = if email.recipient_user {
                    notification_email::resolved_recipient(&mut tx, event.user_id).await?
                } else if let Some(snake_id) = email.battlesnake_id {
                    leaderboard_registration::owner_notification_email(&mut tx, snake_id).await?
                } else {
                    None // Legacy override-only toggleable rows cannot bypass confirmation.
                };
            } else if kind == NotificationKind::NotificationEmailConfirmation {
                if let Some(request_id) = email.notification_email_request_id {
                    // Hold the user lock through Mailgun so only the current request can send.
                    let pending_id = sqlx::query_scalar!("SELECT pending_notification_email_request_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE", event.user_id).fetch_optional(&mut *tx).await?.flatten();
                    if pending_id == Some(request_id) {
                        let request = sqlx::query!("SELECT email, sent_at FROM notification_email_requests WHERE request_id = $1 AND user_id = $2 FOR UPDATE", request_id, event.user_id).fetch_optional(&mut *tx).await?;
                        if let Some(request) = request.filter(|request| {
                            request.sent_at.is_none()
                                && Some(&request.email) == email.recipient_override.as_ref()
                        }) {
                            let sent_count = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notification_email_requests WHERE user_id = $1 AND sent_at > NOW() - INTERVAL '24 hours'", event.user_id).fetch_one(&mut *tx).await?;
                            if sent_count >= 5 {
                                terminal = Some("rate_limited");
                            } else {
                                recipient = Some(request.email);
                                confirmation_request = Some(request_id);
                            }
                        }
                    }
                }
            } else {
                recipient = email.recipient_override;
            }
        }
        if terminal.is_none()
            && recipient
                .as_ref()
                .is_none_or(|value| value.trim().is_empty())
        {
            terminal = Some("no_recipient");
        }
        if terminal.is_none() {
            let to = recipient.as_deref().unwrap_or_default();
            let content = if let Some(request_id) = confirmation_request {
                let secret = notification_email::new_secret();
                sqlx::query!("UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours' WHERE request_id = $1", request_id, notification_email::hash_secret(&secret)).execute(&mut *tx).await?;
                let url = format!(
                    "{}/settings/notification-email/confirm?token={secret}",
                    state.config.base_url.trim_end_matches('/')
                );
                // Native signup verification (DEV-2852): when the user has
                // no confirmed email and no GitHub identity, this address
                // gates snake creation and ladders — send the signup copy,
                // not the "optional emails" one. Must run on the tx (it
                // holds the users-row FOR NO KEY UPDATE lock; a pool query
                // on the same row would block).
                let needs_signup_copy =
                    crate::models::user::needs_email_verification(&mut *tx, event.user_id).await?;
                Some(if needs_signup_copy {
                    messages::signup_email_verification(&url)
                } else {
                    messages::notification_email_confirmation(&url)
                })
            } else if let Some(imported_account_id) = email.claim_imported_account_id {
                let account = sqlx::query!("SELECT username FROM imported_accounts WHERE imported_account_id = $1 AND claimed_by_user_id IS NULL", imported_account_id).fetch_optional(&mut *tx).await?;
                if let Some(account) = account {
                    let token =
                        claim_email_token::create(&mut tx, imported_account_id, event.user_id)
                            .await?;
                    let url = format!("{}/claim/email/verify?token={token}", state.config.base_url);
                    Some(messages::claim_verification(&account.username, &url))
                } else {
                    terminal = Some("no_recipient");
                    None
                }
            } else if let Some(recovery_user_id) = email.recovery_user_id {
                // DEV-2853: re-validate eligibility under the outbox-row AND
                // users-row locks BEFORE minting — retries can deliver long
                // after the request. The verified address must still match
                // the request-time snapshot (the confirmation arm's
                // recipient guard, applied to recovery; the non-toggleable
                // arm already copied `recipient` from
                // `email.recipient_override`) and the account must still
                // have a passkey (GitHub-only accounts recover via GitHub).
                // FOR NO KEY UPDATE is the confirmation arm's exact lock
                // shape ("Hold the user lock through Mailgun"): consume /
                // clear / revoke all take the users row FOR NO KEY UPDATE,
                // so the re-check + mint + send are atomic against a
                // mid-flight email change or last-passkey revoke. The
                // Mailgun send running inside the job tx does NOT hit the
                // "external I/O inside a tx rolls back its own audit row"
                // trap: the recovery rate caps are enforced at REQUEST time
                // in the request handler's committed rows — never move
                // rate-limit counting into the delivery job, or a
                // transport failure would roll back the very rows the cap
                // counts on. (Lock ordering: outbox FOR UPDATE then users
                // FOR NO KEY UPDATE here; consume/clear/revoke take users
                // first and never lock outbox rows — no cycle.)
                let row = sqlx::query!(
                    r#"SELECT u.username, u.notification_email,
                              EXISTS(SELECT 1 FROM passkey_credentials pc
                                     WHERE pc.user_id = u.user_id) AS "has_passkey!"
                       FROM users u WHERE u.user_id = $1 FOR NO KEY UPDATE"#,
                    recovery_user_id,
                )
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    Some(row)
                        if row.has_passkey
                            && row.notification_email.as_deref().is_some_and(|current| {
                                recipient
                                    .as_deref()
                                    .is_some_and(|snapshot| current.eq_ignore_ascii_case(snapshot))
                            }) =>
                    {
                        // Mint at delivery so the 15-minute window starts
                        // when the email is sent; the tx rolls the mint back
                        // on any retryable failure (same semantics as the
                        // claim arm). The raw secret never lands in the DB —
                        // and never in a log.
                        let secret =
                            crate::models::recovery::create_token(&mut tx, recovery_user_id)
                                .await?;
                        let url = format!(
                            "{}/recover/verify?token={secret}",
                            state.config.base_url.trim_end_matches('/')
                        );
                        Some(messages::passkey_recovery(&row.username, &url))
                    }
                    _ => {
                        terminal = Some("no_recipient");
                        None
                    }
                }
            } else if kind == Some(NotificationKind::SnakeAwsMove) {
                // The pins may have changed since the sweep recorded this.
                let content =
                    aws_move_notice::current_content(&mut tx, &state.config, self.notification_id)
                        .await?;
                if content.is_none() {
                    tracing::info!(notification_id = %self.notification_id, "Dropped AWS move notice: none of its pins is ending anymore");
                    terminal = Some("no_recipient");
                }
                content
            } else {
                Some(match email.html_body {
                    Some(html_body) => EmailContent {
                        subject: email.subject.unwrap_or_default(),
                        text: email.text.unwrap_or_default(),
                        html_body,
                    },
                    None => EmailContent::from_text(
                        email.subject.unwrap_or_default(),
                        email.text.unwrap_or_default(),
                    ),
                })
            };
            if terminal.is_none()
                && let (Some(content), Some(kind)) = (content, kind)
            {
                let unsubscribe_url = if kind.toggleable() {
                    let token = crate::notifications::unsubscribe_token(
                        &state.cookie_key,
                        event.user_id,
                        kind,
                    );
                    Some(format!(
                        "{}/notifications/unsubscribe/{token}",
                        state.config.base_url
                    ))
                } else {
                    None
                };
                let message = messages::finish(
                    content,
                    to.to_string(),
                    kind,
                    &state.config.base_url,
                    unsubscribe_url.as_deref(),
                )?;
                let outcome = state
                    .mailer
                    .send_limited(
                        &state.db,
                        state.config.email_per_recipient_hourly_limit,
                        kind.key(),
                        &message,
                    )
                    .await?;
                if let Some(request_id) = confirmation_request {
                    match outcome {
                        SendOutcome::Sent => {
                            sqlx::query!("UPDATE notification_email_requests SET sent_at = NOW() WHERE request_id = $1", request_id).execute(&mut *tx).await?;
                        }
                        SendOutcome::RateLimited | SendOutcome::Disabled | SendOutcome::Failed => {
                            sqlx::query!("UPDATE notification_email_requests SET token_hash = NULL, expires_at = NULL WHERE request_id = $1", request_id).execute(&mut *tx).await?;
                        }
                    }
                }
                terminal = Some(match outcome {
                    SendOutcome::Sent => "sent",
                    SendOutcome::RateLimited => "rate_limited",
                    SendOutcome::Disabled => "transport_disabled",
                    SendOutcome::Failed => "failed",
                });
            }
        }
        sqlx::query!("UPDATE notification_emails SET outcome = $2, finished_at = NOW() WHERE notification_id = $1", self.notification_id, terminal).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Send one notification's phone message to every phone recorded with it
/// (DEV-3536). The phone twin of [`SendNotificationEmailJob`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SendNotificationPhoneJob {
    pub notification_id: Uuid,
}

/// What came of trying one phone.
enum PhoneAttempt {
    /// Nothing was sent.
    Skipped(DeliveryOutcome),
    Answered(Phone, Answer),
}

/// A phone Apple didn't take the message for yet.
struct PhoneRetry {
    phone_id: Uuid,
    status: Option<u16>,
    reason: String,
}

impl SendNotificationPhoneJob {
    /// Commit what came of one phone, on its own and on a different
    /// connection than the lock transaction, so that a phone that accepted
    /// the message never gets it again whatever happens to the others.
    async fn record_attempt(
        &self,
        db: &sqlx::PgPool,
        target: Target,
        attempt: PhoneAttempt,
    ) -> cja::Result<Option<PhoneRetry>> {
        let (phone, answer) = match attempt {
            PhoneAttempt::Skipped(outcome) => {
                let mut connection = db.acquire().await?;
                phone::finish_delivery(
                    &mut connection,
                    self.notification_id,
                    target.phone_id,
                    outcome,
                    None,
                    None,
                )
                .await?;
                return Ok(None);
            }
            PhoneAttempt::Answered(phone, answer) => (phone, answer),
        };
        answer.log(self.notification_id, target.phone_id);
        let (outcome, status, reason) = match answer {
            Answer::Retry { status, reason } => {
                return Ok(Some(PhoneRetry {
                    phone_id: target.phone_id,
                    status,
                    reason,
                }));
            }
            Answer::Expired => (DeliveryOutcome::Expired, None, None),
            Answer::TransportDisabled => (DeliveryOutcome::TransportDisabled, None, None),
            Answer::Accepted { status } => (DeliveryOutcome::Accepted, Some(status), None),
            Answer::DeadToken { status, reason } => {
                (DeliveryOutcome::DeadToken, Some(status), Some(reason))
            }
            Answer::Rejected { status, reason } => {
                (DeliveryOutcome::Rejected, Some(status), Some(reason))
            }
        };
        let mut receipt = db.begin().await?;
        phone::finish_delivery(
            &mut receipt,
            self.notification_id,
            target.phone_id,
            outcome,
            status,
            reason.as_deref(),
        )
        .await?;
        if outcome == DeliveryOutcome::DeadToken {
            phone::remove_dead(&mut receipt, &phone).await?;
        }
        receipt.commit().await?;
        Ok(None)
    }

    /// Send to every pending phone at the same time and record each answer
    /// as it arrives. Returns the phones that need another try.
    async fn send_to_phones(
        &self,
        state: &AppState,
        lock_connection: &mut sqlx::PgConnection,
        user_id: Uuid,
        kind: NotificationKind,
        message: &PushMessage<'_>,
    ) -> cja::Result<Vec<PhoneRetry>> {
        let mut targets = phone::pending_targets(lock_connection, self.notification_id).await?;
        if message.collapse_id.is_some() && !targets.is_empty() {
            let phone_ids: Vec<Uuid> = targets.iter().map(|target| target.phone_id).collect();
            let superseded =
                phone::phones_with_newer_message(lock_connection, self.notification_id, &phone_ids)
                    .await?;
            for target in targets.extract_if(.., |target| superseded.contains(&target.phone_id)) {
                self.record_attempt(
                    &state.db,
                    target,
                    PhoneAttempt::Skipped(DeliveryOutcome::Superseded),
                )
                .await?;
            }
        }

        // The last look at each phone happens right before its request. The
        // reads take turns on the lock transaction's connection, and none of
        // them is held while Apple answers.
        let reads = tokio::sync::Mutex::new(lock_connection);
        let mut sends = FuturesUnordered::new();
        for target in targets {
            let reads = &reads;
            sends.push(async move {
                let eligibility = {
                    let mut connection = reads.lock().await;
                    phone::eligibility(
                        &mut connection,
                        user_id,
                        target,
                        state.config.app_oauth_client_id.as_deref(),
                        Some(kind),
                    )
                    .await
                };
                let attempt = match eligibility {
                    Err(error) => Err(error),
                    Ok(Eligibility::NoPhone) => Ok(PhoneAttempt::Skipped(DeliveryOutcome::NoPhone)),
                    Ok(Eligibility::OptedOut) => {
                        Ok(PhoneAttempt::Skipped(DeliveryOutcome::OptedOut))
                    }
                    Ok(Eligibility::Send(phone)) => {
                        let answer = state
                            .phone_push
                            .send(phone.environment, &phone.push_token, message)
                            .await;
                        Ok(PhoneAttempt::Answered(phone, answer))
                    }
                };
                (target, attempt)
            });
        }

        let mut retries = Vec::new();
        let mut first_error = None;
        while let Some((target, attempt)) = sends.next().await {
            let recorded = match attempt {
                Ok(attempt) => self.record_attempt(&state.db, target, attempt).await,
                Err(error) => Err(error),
            };
            match recorded {
                Ok(retry) => retries.extend(retry),
                // One failed write must not cost the others their receipts.
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(retries),
        }
    }

    /// Would an error now end this job in the dead-letter table? cja does
    /// that when a job fails with `error_count >= max_retries`. The minimum,
    /// because a duplicated job may still have attempts left.
    async fn is_last_attempt(
        &self,
        connection: &mut sqlx::PgConnection,
        max_retries: i32,
    ) -> cja::Result<bool> {
        let error_count = sqlx::query_scalar!(
            "SELECT MIN(error_count) FROM jobs WHERE name = $1 AND payload->>'notification_id' = $2",
            Self::NAME,
            self.notification_id.to_string()
        )
        .fetch_one(connection)
        .await
        .wrap_err("Failed to read the phone job's error count")?;
        Ok(error_count.is_some_and(|count| count >= max_retries))
    }
}

#[async_trait::async_trait]
impl Job<AppState> for SendNotificationPhoneJob {
    const NAME: &'static str = "SendNotificationPhoneJob";
    /// Above the pool's 60 second acquire timeout: a receipt may have to wait
    /// for a connection.
    const MAX_RUNTIME: Duration = Duration::from_secs(120);
    /// One at a time: a run uses two of the pool's five connections while
    /// Apple answers, one for the lock and one for receipts.
    const CONCURRENCY: Concurrency = Concurrency::PerProcess(NonZeroUsize::MIN);

    async fn run(&self, state: AppState) -> cja::Result<()> {
        let Some(push) = sqlx::query!(
            "SELECT n.user_id, n.kind, n.link, n.created_at,
                    p.title, p.body, p.collapse_id, p.outcome
             FROM notification_pushes p
             JOIN notifications n ON n.notification_id = p.notification_id
             WHERE p.notification_id = $1",
            self.notification_id
        )
        .fetch_optional(&state.db)
        .await
        .wrap_err("Failed to load the phone message")?
        else {
            return Ok(());
        };
        if push.outcome.is_some() {
            return Ok(());
        }

        // One send at a time per player and lock-screen slot: a duplicated
        // job waits here and then finds the outcome, and an older message
        // can't overtake a newer one. An advisory lock and not a row lock,
        // because every receipt has a foreign key to the notification_pushes
        // row and would wait for our own lock. The dead-letter trigger
        // finish_dead_lettered_phone_push takes the same slot lock.
        let slot = match &push.collapse_id {
            Some(collapse_id) => format!("phone_push:{}:{collapse_id}", push.user_id),
            None => format!("phone_push:{}", self.notification_id),
        };
        let mut lock = state.db.begin().await?;
        sqlx::query!(
            "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))",
            slot
        )
        .execute(&mut *lock)
        .await
        .wrap_err("Failed to lock the phone message")?;
        let outcome = sqlx::query_scalar!(
            "SELECT outcome FROM notification_pushes WHERE notification_id = $1",
            self.notification_id
        )
        .fetch_optional(&mut *lock)
        .await
        .wrap_err("Failed to reload the phone message")?;
        let Some(None) = outcome else {
            return Ok(());
        };

        let deadline = push.created_at + TimeDelta::seconds(state.config.phone_push_max_age_secs);
        let kind = NotificationKind::parse(&push.kind);
        let wanted = match kind {
            Some(kind) => {
                crate::models::notification::effective_enabled(
                    &mut lock,
                    push.user_id,
                    kind,
                    NotificationChannel::Phone,
                )
                .await?
            }
            None => {
                tracing::warn!(notification_id = %self.notification_id, "Unknown notification kind");
                false
            }
        };
        match kind {
            None => {
                phone::finish_pending(&mut lock, self.notification_id, DeliveryOutcome::Failed)
                    .await?;
            }
            Some(_) if !wanted => {
                phone::finish_pending(&mut lock, self.notification_id, DeliveryOutcome::OptedOut)
                    .await?;
            }
            Some(_) if deadline <= Utc::now() => {
                phone::finish_pending(&mut lock, self.notification_id, DeliveryOutcome::Expired)
                    .await?;
            }
            Some(kind) => {
                let message = PushMessage {
                    title: &push.title,
                    body: &push.body,
                    collapse_id: push.collapse_id.as_deref(),
                    notification_id: self.notification_id,
                    kind: kind.key(),
                    link: push.link.as_deref(),
                    expires_at: deadline,
                };
                let retries = self
                    .send_to_phones(&state, &mut lock, push.user_id, kind, &message)
                    .await?;
                if !retries.is_empty()
                    && !self
                        .is_last_attempt(&mut lock, state.config.job.max_retries)
                        .await?
                {
                    let reasons: Vec<&str> =
                        retries.iter().map(|retry| retry.reason.as_str()).collect();
                    return Err(eyre!(
                        "Apple didn't take the message for {} phone(s) yet: {}",
                        retries.len(),
                        reasons.join(", ")
                    ));
                }
                for retry in retries {
                    phone::finish_delivery(
                        &mut lock,
                        self.notification_id,
                        retry.phone_id,
                        DeliveryOutcome::Failed,
                        retry.status,
                        Some(&retry.reason),
                    )
                    .await?;
                }
            }
        }
        let outcome = phone::finish_push(&mut lock, self.notification_id).await?;
        lock.commit().await?;
        tracing::info!(notification_id = %self.notification_id, outcome, "Phone message finished");
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NoopJob;

#[async_trait::async_trait]
impl Job<AppState> for NoopJob {
    const NAME: &'static str = "NoopJob";

    async fn run(&self, _app_state: AppState) -> cja::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlayGrantReconcileJob;

#[async_trait::async_trait]
impl Job<AppState> for PlayGrantReconcileJob {
    const NAME: &'static str = "PlayGrantReconcileJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        match crate::play_import::run_grant_reconcile(
            &app_state.config.database_url,
            "play",
            &app_state.db,
        )
        .await
        {
            Ok(None) => {
                tracing::info!("Play grant reconcile skipped: play database does not exist");
                Ok(())
            }
            Ok(Some(counts)) => {
                tracing::info!(
                    play_grants_read = counts.play_grants_read,
                    newly_staged = counts.newly_staged,
                    newly_materialized = counts.newly_materialized,
                    refunded_token_grants = counts.refunded_token_grants,
                    skipped_off_catalog = counts.skipped_off_catalog,
                    newly_staged_accounts = counts.newly_staged_accounts,
                    skipped_identity_conflict = counts.skipped_identity_conflict,
                    failed_account_staging = counts.failed_account_staging,
                    "Play grant reconcile completed"
                );
                Ok(())
            }
            Err(error) => {
                tracing::error!("Play grant reconcile failed: {error:#}");
                Err(error)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GameRunnerJob {
    pub game_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for GameRunnerJob {
    const NAME: &'static str = "GameRunnerJob";
    /// No bound on a whole game: `MAX_TURNS` (5000) × 500 ms move timeout
    /// plus proxy margin gives a worst case of ~67-110 min. 2h matches
    /// `STUCK_GAME_MAX_AGE_HOURS`; kept bounded so a hung DB call is
    /// still cut off (longest observed attempt: 874 s).
    const MAX_RUNTIME: Duration = Duration::from_secs(2 * 60 * 60);

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        // Run the game with HTTP calls to snake APIs, turn-by-turn persistence, and WebSocket notifications
        crate::game_runner::run_game(&app_state, self.game_id).await?;
        Ok(())
    }
}

/// True when a `GameRunnerJob` for `game_id` still exists in the queue —
/// queued, locked/running, or waiting out retry backoff. Recovery paths use
/// this to avoid enqueuing a second runner for a game one job already owns
/// (DEV-2175). cja moves jobs that exhaust their retries to
/// dead_letter_jobs, and panic/OOM-killed jobs are lease-reclaimed and stay
/// in the queue, so a missing row means no runner will ever pick this game
/// up again.
pub async fn game_runner_job_exists<'e, E>(executor: E, game_id: Uuid) -> cja::Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS(
            SELECT 1 FROM jobs
            WHERE name = 'GameRunnerJob' AND payload->>'game_id' = $1
        ) AS "exists!""#,
        game_id.to_string(),
    )
    .fetch_one(executor)
    .await
    .wrap_err("Failed to check for outstanding GameRunnerJob")?;
    Ok(exists)
}

/// Whether a `RunSnakeTestJob` for this run is still in the queue (queued,
/// locked, or backing off). cja moves jobs that exhaust their retries to
/// `dead_letter_jobs`, so a `running` run with no row here is a zombie that
/// a repeat POST may replace.
pub async fn run_snake_test_job_exists<'e, E>(executor: E, run_id: Uuid) -> cja::Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS(
            SELECT 1 FROM jobs
            WHERE name = 'RunSnakeTestJob' AND payload->>'run_id' = $1
        ) AS "exists!""#,
        run_id.to_string(),
    )
    .fetch_one(executor)
    .await
    .wrap_err("Failed to check for outstanding RunSnakeTestJob")?;
    Ok(exists)
}

/// [`run_snake_test_job_exists`] for a region comparison's job.
pub async fn region_comparison_job_exists<'e, E>(executor: E, run_id: Uuid) -> cja::Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS(
            SELECT 1 FROM jobs
            WHERE name = 'RunRegionComparisonJob' AND payload->>'run_id' = $1
        ) AS "exists!""#,
        run_id.to_string(),
    )
    .fetch_one(executor)
    .await
    .wrap_err("Failed to check for outstanding RunRegionComparisonJob")?;
    Ok(exists)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CustomizationActiveWeekBackfillJob;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AwardAchievementsForGameJob {
    pub game_id: Uuid,
}

/// DEV-2122 DD 9: 2 concurrent award jobs per process. 2 is statically
/// nonzero; the `None` arm is unreachable and exists only to keep the
/// match exhaustive — no unwrap/expect in prod code (house rule; the
/// codebase's precedent is `NonZeroUsize::MIN` for 1, and the only
/// `NonZeroUsize::new(2).expect` calls are test-only, jobs/tests.rs).
const AWARD_JOB_CONCURRENCY: NonZeroUsize = match NonZeroUsize::new(2) {
    Some(n) => n,
    None => panic!("2 is nonzero by construction"),
};

#[async_trait::async_trait]
impl Job<AppState> for AwardAchievementsForGameJob {
    const NAME: &'static str = "AwardAchievementsForGameJob";
    /// DEV-2122 DD 9: moments scoring loads frame history per game; cap
    /// concurrent award jobs so a matchmaker-round burst can't occupy
    /// the 5-connection pool. cja enforces at claim (DEV-2427 pattern).
    const CONCURRENCY: Concurrency = Concurrency::PerProcess(AWARD_JOB_CONCURRENCY);

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::customizations::achievements::award_for_game(
            &app_state.db,
            self.game_id,
            &app_state.config.base_url,
            crate::customizations::achievements::def_release,
        )
        .await?;
        crate::customizations::challenges::score_game(
            &app_state.db,
            crate::customizations::challenges::production_registry(),
            crate::customizations::sets::production_registry(),
            self.game_id,
            &app_state.config.base_url,
            "game",
        )
        .await?;
        crate::customizations::moments::score_game(
            &app_state.db,
            crate::customizations::moments::production_registry(),
            crate::customizations::sets::production_registry(),
            self.game_id,
            &app_state.config.base_url,
            "game",
            &app_state.config.highlights_house(),
        )
        .await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BackfillAchievementsJob;

#[async_trait::async_trait]
impl Job<AppState> for BackfillAchievementsJob {
    const NAME: &'static str = "BackfillAchievementsJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        match crate::customizations::achievements::backfill_earns_from_grants(
            &app_state.db,
            crate::customizations::achievements::def_release,
        )
        .await
        {
            Ok(earns) => tracing::info!(earns, "Achievement earns backfilled from grants"),
            Err(error) => tracing::error!(
                error = %format!("{error:#}"),
                "Failed to backfill achievement earns from grants"
            ),
        }
        let started = std::time::Instant::now();
        while started.elapsed() < std::time::Duration::from_secs(30) {
            let page = crate::customizations::achievements::backfill_achievement_page(
                &app_state.db,
                crate::customizations::achievements::def_release,
            )
            .await?;
            tracing::info!(
                inserted = page.inserted,
                processed = page.processed,
                complete = page.complete,
                "Achievement backfill page"
            );
            if page.complete || page.processed == 0 {
                break;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReconcileRecentAchievementsJob;

#[async_trait::async_trait]
impl Job<AppState> for ReconcileRecentAchievementsJob {
    const NAME: &'static str = "ReconcileRecentAchievementsJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        // Run all hourly backstops, THEN propagate: a failure of one must
        // not skip the others (each protects different machinery).
        let achievements = crate::customizations::achievements::reconcile_recent_achievements(
            &app_state.db,
            crate::customizations::achievements::def_release,
        )
        .await;
        let sweep = crate::customizations::challenges::sweep_recent_games(
            &app_state.db,
            crate::customizations::challenges::production_registry(),
            crate::customizations::sets::production_registry(),
            &app_state.config.base_url,
        )
        .await;
        let moments = crate::customizations::moments::sweep_recent_moments(
            &app_state.db,
            crate::customizations::moments::production_registry(),
            crate::customizations::sets::production_registry(),
            &app_state.config.base_url,
            &app_state.config.highlights_house(),
        )
        .await;
        achievements?;
        sweep?;
        moments?;
        Ok(())
    }
}

/// Cron job: sweep every clip source (achievement earns, challenge
/// clears, moment clears) to a rendered GIF (bounded retries). See
/// [`crate::clips`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClipsSweepJob;

#[async_trait::async_trait]
impl Job<AppState> for ClipsSweepJob {
    const NAME: &'static str = "ClipsSweepJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::clips::run_clip_sweep(&app_state, chrono::Utc::now()).await
    }
}

/// Cron job: sweep challenge and moment clears to branded MP4 videos
/// (bounded retries). See [`crate::clear_videos`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClearVideosSweepJob;

#[async_trait::async_trait]
impl Job<AppState> for ClearVideosSweepJob {
    const NAME: &'static str = "ClearVideosSweepJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::clear_videos::run_clear_video_sweep(&app_state, chrono::Utc::now()).await
    }
}

/// Render one clear_videos row's branded MP4. Enqueued by the sweep at
/// CLEAR_VIDEO_JOB_PRIORITY; idempotent (the attempt claim refuses
/// duplicates). One video render at a time per process across all
/// sources and variants — the shared `video-render` budget
/// (DEV-2886 switched this from `PerProcess(1)` so game clips and clear
/// videos cannot render concurrently), enforced at claim (DEV-2427), the
/// DEV-2817 OOM guard; the encode itself runs on a dedicated nice-19
/// thread (see [`crate::video`]) so live games always win the CPU on the
/// 1-vCPU box.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RenderClearVideoJob {
    pub clear_video_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for RenderClearVideoJob {
    const NAME: &'static str = "RenderClearVideoJob";
    const CONCURRENCY: Concurrency = VIDEO_RENDER_CONCURRENCY;
    /// The cja default (15 min), stated: a nice-19 render starved by
    /// game runners can outlive it in wall time while staying far
    /// under the CPU deadline — see [`crate::video::MAX_RENDER_CPU_SECS`]
    /// for what actually reclaims a wedged render.
    const MAX_RUNTIME: Duration = Duration::from_secs(15 * 60);

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::clear_videos::render_clear_video(&app_state, self.clear_video_id).await
    }
}

/// Render one game_clips row's MP4 (DEV-2886). Enqueued by the admin
/// game-clips route at GAME_CLIP_JOB_PRIORITY; idempotent (a rendered
/// or failed row no-ops). A lease-refused re-run — a double-enqueued
/// duplicate, or cja's re-run after the claiming process died
/// mid-render — returns `Err` so the job row survives as the row's
/// driver and cja retries with backoff until the claim lease elapses
/// (see [`crate::game_clips::render_game_clip`]). Shares the one
/// video-render budget with RenderClearVideoJob; the encode runs on a
/// dedicated nice-19 thread (see [`crate::video`]) so live games always
/// win the CPU on the 1-vCPU box.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RenderGameClipJob {
    pub game_clip_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for RenderGameClipJob {
    const NAME: &'static str = "RenderGameClipJob";
    const CONCURRENCY: Concurrency = VIDEO_RENDER_CONCURRENCY;
    /// 60 min, not cja's 15-min default: a 150-turn window is ~4.5× a
    /// clear video's frames, and at nice 19 a legitimately starved render
    /// can outlive 15 min of wall while staying far under the CPU deadline
    /// (see [`crate::game_clips::GAME_CLIP_MAX_RENDER_CPU_SECS`] for what
    /// actually reclaims a wedged render).
    const MAX_RUNTIME: Duration = Duration::from_secs(60 * 60);

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::game_clips::render_game_clip(&app_state, self.game_clip_id).await
    }
}

/// Render one clip row's GIF. Enqueued by the sweep at
/// CLIP_JOB_PRIORITY; idempotent (a duplicate run is refused by the
/// attempt claim and no-ops). Renders serialize per process via
/// `CONCURRENCY = PerProcess(1)`, enforced at claim (DEV-2427) — one
/// GIF render at a time per process across ALL clip sources, so peak
/// memory is exactly the achievement-clip path's, whatever the source mix.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RenderClipJob {
    pub clip_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for RenderClipJob {
    const NAME: &'static str = "RenderClipJob";
    /// Replaces the old in-body `CLIP_RENDER_SLOT`: cja enforces the cap
    /// at claim, so no worker parks waiting for a render (DEV-2427).
    const CONCURRENCY: Concurrency = Concurrency::PerProcess(NonZeroUsize::MIN);

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::clips::render_clip(&app_state, self.clip_id).await
    }
}

#[async_trait::async_trait]
impl Job<AppState> for CustomizationActiveWeekBackfillJob {
    const NAME: &'static str = "CustomizationActiveWeekBackfillJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        let inserted = crate::customizations::backfill_active_weeks(&app_state.db).await?;
        let cursor = sqlx::query!(
            "SELECT scanned_through FROM customization_active_week_backfill_cursor WHERE singleton = TRUE"
        )
        .fetch_one(&app_state.db)
        .await
        .wrap_err("Failed to read active-week backfill cursor")?
        .scanned_through;
        tracing::info!(inserted, %cursor, "Customization active-week backfill completed");
        Ok(())
    }
}

/// Cron job: hourly discovery of arena-native games needing GCS archive —
/// fresh terminal flips (recent tier) plus the unarchived backlog, oldest
/// first. See [`crate::native_backup`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NativeGameBackupJob;

#[async_trait::async_trait]
impl Job<AppState> for NativeGameBackupJob {
    const NAME: &'static str = "NativeGameBackupJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::native_backup::run_native_backup_discovery(&app_state).await?;
        Ok(())
    }
}

/// Archive one arena-native game to GCS. Enqueued by NativeGameBackupJob;
/// idempotent (re-checks archived_at inside the attempt before any work).
/// Member of the shared `"archive"` cja concurrency key (DEV-2432): one
/// archive operation at a time per process across both remaining archive
/// types, enforced at claim; the attempt's slot rides into the compress
/// `spawn_blocking` closure (arena#221).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NativeBackupSingleGameJob {
    pub game_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for NativeBackupSingleGameJob {
    const NAME: &'static str = "NativeBackupSingleGameJob";
    const CONCURRENCY: Concurrency = BACKUP_ARCHIVE_CONCURRENCY;
    const MAX_RUNTIME: Duration = BACKUP_ARCHIVE_MAX_RUNTIME;

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::native_backup::archive_native_game(&app_state, self.game_id).await?;
        Ok(())
    }

    async fn run_with_cancellation(
        &self,
        app_state: AppState,
        _cancellation_token: CancellationToken,
        slot: ConcurrencySlot,
    ) -> cja::Result<()> {
        crate::native_backup::archive_native_game_with_slot(&app_state, self.game_id, slot).await?;
        Ok(())
    }
}

/// Cron job: hourly discovery of archived v2 native games past turn
/// retention, enqueuing per-game prune jobs (DEV-1981). See
/// [`crate::turn_retention`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TurnRetentionJob;

#[async_trait::async_trait]
impl Job<AppState> for TurnRetentionJob {
    const NAME: &'static str = "TurnRetentionJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::turn_retention::run_retention_discovery(&app_state).await
    }
}

/// Prune one archived native game's `turns` rows (snake_turns cascade)
/// after confirming the archive object's content (version, id, frames).
/// Enqueued by TurnRetentionJob; idempotent — the prune predicate is
/// re-checked inside the attempt and `turns_pruned_at` is set inside
/// the delete transaction. Member of the shared `"archive"` cja
/// concurrency key (DEV-2432): one archive operation at a time per
/// process across both remaining archive types, enforced at claim; the
/// attempt's slot rides into the confirm `spawn_blocking` closure
/// (arena#221).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PruneGameTurnsJob {
    pub game_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for PruneGameTurnsJob {
    const NAME: &'static str = "PruneGameTurnsJob";
    const CONCURRENCY: Concurrency = BACKUP_ARCHIVE_CONCURRENCY;
    const MAX_RUNTIME: Duration = BACKUP_ARCHIVE_MAX_RUNTIME;

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::turn_retention::prune_game_turns(&app_state, self.game_id).await
    }

    async fn run_with_cancellation(
        &self,
        app_state: AppState,
        _cancellation_token: CancellationToken,
        slot: ConcurrencySlot,
    ) -> cja::Result<()> {
        crate::turn_retention::prune_game_turns_with_slot(&app_state, self.game_id, slot)
            .await
            .map(|_| ())
    }
}

/// Consume queued legacy work during cutover. Remove after the retirement window.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LeaderboardMatchmakerJob;

#[async_trait::async_trait]
impl Job<AppState> for LeaderboardMatchmakerJob {
    const NAME: &'static str = "LeaderboardMatchmakerJob";

    async fn run(&self, _app_state: AppState) -> cja::Result<()> {
        tracing::info!(
            "Retired LeaderboardMatchmakerJob consumed without running a round (DEV-3289 cutover)"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaderboardRoundJob {
    pub generation: i64,
}

#[async_trait::async_trait]
impl Job<AppState> for LeaderboardRoundJob {
    const NAME: &'static str = "LeaderboardRoundJob";
    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::leaderboard_matchmaker::run_scheduled_round(&app_state, self.generation).await
    }
}

pub async fn round_job_exists(pool: &sqlx::PgPool, generation: i64) -> cja::Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT FROM jobs WHERE name='LeaderboardRoundJob' AND payload->>'generation'=$1)").bind(generation.to_string()).fetch_one(pool).await?)
}

/// Job to update ratings after a leaderboard game completes.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LeaderboardRatingUpdateJob {
    pub leaderboard_game_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for LeaderboardRatingUpdateJob {
    const NAME: &'static str = "LeaderboardRatingUpdateJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::leaderboard_ratings::update_ratings(&app_state, self.leaderboard_game_id).await?;
        Ok(())
    }
}

/// Job to kick off every ready match in a tournament's current round.
/// Enqueued when the owner clicks "Run Round".
///
/// `round` pins the job to the round the owner saw when they clicked: if the
/// tournament has moved on (or was reset and restarted) by the time the job
/// runs, `run_round` no-ops instead of firing matches the owner never asked
/// for. `serde(default)` makes payloads enqueued before this field existed
/// deserialize to round 0, which never matches a live round — a safe no-op.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunTournamentRoundJob {
    pub tournament_id: Uuid,
    #[serde(default)]
    pub round: i32,
}

#[async_trait::async_trait]
impl Job<AppState> for RunTournamentRoundJob {
    const NAME: &'static str = "RunTournamentRoundJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::tournament_match::run_round(&app_state, self.tournament_id, self.round).await?;
        Ok(())
    }
}

/// Job to evaluate a tournament match and take its next step: create the
/// next game, wait on one in flight, or complete the match and advance the
/// winner. Re-enqueued by the game completion hook, so it is re-entrant.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunMatchJob {
    pub match_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for RunMatchJob {
    const NAME: &'static str = "RunMatchJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::tournament_match::run_match(&app_state, self.match_id).await?;
        Ok(())
    }
}

/// Job to advance a tournament's round counter when a round finishes, and
/// mark the tournament completed after the final.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateTournamentStatusJob {
    pub tournament_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for UpdateTournamentStatusJob {
    const NAME: &'static str = "UpdateTournamentStatusJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::tournament_match::update_tournament_progress(&app_state, self.tournament_id).await?;
        Ok(())
    }
}

/// Cron job that re-enqueues evaluation for stuck tournament matches whose
/// driving jobs died — stale in-progress matches, scheduled matches
/// stranded in a started round — and recovers lost round progression (the
/// job system deletes jobs that exhaust their retries, so a tournament can
/// otherwise get stuck forever). Runs every couple of minutes; see
/// [`crate::tournament_match::sweep_stuck_matches`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StuckMatchSweeperJob;

#[async_trait::async_trait]
impl Job<AppState> for StuckMatchSweeperJob {
    const NAME: &'static str = "StuckMatchSweeperJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::tournament_match::sweep_stuck_matches(&app_state).await?;
        Ok(())
    }
}

/// Cron job that prunes rate-limit bookkeeping (game_creation_attempts,
/// claim_attempts) past its retention window. The limits record every
/// attempt — including rejected ones — so without this the tables grow
/// without bound.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RateLimitPruneJob;

#[async_trait::async_trait]
impl Job<AppState> for RateLimitPruneJob {
    const NAME: &'static str = "RateLimitPruneJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::models::rate_limit::prune_old_attempts(&app_state.db).await?;
        Ok(())
    }
}

/// Cron job: batched prune of expired `sessions` rows (DEV-2185). Every
/// request without a cookie creates a row and nothing deleted them before;
/// see [`crate::models::session::clean_expired_sessions`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionPruneJob;

#[async_trait::async_trait]
impl Job<AppState> for SessionPruneJob {
    const NAME: &'static str = "SessionPruneJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        let deleted = crate::models::session::clean_expired_sessions(
            &app_state.db,
            crate::models::session::SESSION_PRUNE_BATCH_ROWS,
            crate::models::session::SESSION_PRUNE_MAX_BATCHES,
        )
        .await?;
        tracing::info!(deleted, "Expired session prune completed");
        Ok(())
    }
}

/// Cron job that health-checks leaderboard entries whose games show
/// timeouts or errors and pulls the ones that keep failing (BS-3534,
/// DEV-1515). All bookkeeping is idempotent and the owner emails are gated by
/// the pause/resume transitions, so retries and duplicate enqueues are safe;
/// see [`crate::snake_health_sweeper`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SnakeHealthSweeperJob;

#[async_trait::async_trait]
impl Job<AppState> for SnakeHealthSweeperJob {
    const NAME: &'static str = "SnakeHealthSweeperJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::snake_health_sweeper::run_sweep(&app_state).await?;
        Ok(())
    }
}

/// DEV-3304: bounds concurrent on-demand test runs per process; each run
/// holds one in-flight call against an owner's host, and prod is a single
/// instance, so 4 caps the fleet.
const SNAKE_TEST_JOB_CONCURRENCY: NonZeroUsize = match NonZeroUsize::new(4) {
    Some(n) => n,
    None => panic!("4 is nonzero by construction"),
};

/// Per-attempt runtime budget for a Test Snake run. Four direct games plus
/// the identity call budget ~85s of HTTP time (170s with a proxy fallback on
/// every call); 800s leaves 100s below cja's 900s `MAX_RUNTIME`, and the run
/// checkpoints (yields) past it and resumes at the next incomplete unit.
const RUN_ATTEMPT_BUDGET: Duration = Duration::from_secs(800);

/// One Test Snake run (DEV-3304): calls the snake one call at a time and
/// persists each unit as it finishes. Stores only the run id; everything else
/// is looked up in the DB, and the body resumes at the first incomplete unit,
/// so retries are safe. See [`crate::snake_test_run`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunSnakeTestJob {
    pub run_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for RunSnakeTestJob {
    const NAME: &'static str = "RunSnakeTestJob";
    const CONCURRENCY: Concurrency = Concurrency::PerProcess(SNAKE_TEST_JOB_CONCURRENCY);

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::snake_test_run::execute_run(&app_state, self.run_id, RUN_ATTEMPT_BUDGET).await
    }
}

/// The same bound for region comparisons: one call in flight per run.
const REGION_COMPARISON_JOB_CONCURRENCY: NonZeroUsize = match NonZeroUsize::new(4) {
    Some(n) => n,
    None => panic!("4 is nonzero by construction"),
};

/// One region comparison (DEV-3693). Never resumed: a second attempt only
/// marks the run as failed. See [`crate::snake_region_run`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunRegionComparisonJob {
    pub run_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for RunRegionComparisonJob {
    const NAME: &'static str = "RunRegionComparisonJob";
    const CONCURRENCY: Concurrency = Concurrency::PerProcess(REGION_COMPARISON_JOB_CONCURRENCY);

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::snake_region_run::execute_run(
            &app_state,
            self.run_id,
            crate::snake_region_run::CALL_WINDOW,
        )
        .await
    }
}

/// Cron job that fails non-tournament games stuck in `waiting`/`running` past
/// [`crate::config::AppConfig::stuck_game_max_age_hours`]. Idempotent and safe
/// to retry; see [`crate::stuck_game_sweeper`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StuckGameSweeperJob;

#[async_trait::async_trait]
impl Job<AppState> for StuckGameSweeperJob {
    const NAME: &'static str = "StuckGameSweeperJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::stuck_game_sweeper::run_sweep(&app_state).await?;
        Ok(())
    }
}

/// Cron job that records every public rank and tells players about a new best
/// (DEV-3537). A repeated or overlapping run never sends the same news twice;
/// see [`crate::best_rank`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BestRankJob;

#[async_trait::async_trait]
impl Job<AppState> for BestRankJob {
    const NAME: &'static str = "BestRankJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::best_rank::run_check(&app_state).await
    }
}

/// Post-completion job: screen a finished game's distinct shouts with one
/// Jev call and record suppressions (DEV-1297). Fail-open: never retries on
/// Jev errors (the `shout_screenings` marker row makes re-runs no-ops).
/// See [`crate::moderation::shouts`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScreenShoutsJob {
    pub game_id: Uuid,
}

#[async_trait::async_trait]
impl Job<AppState> for ScreenShoutsJob {
    const NAME: &'static str = "ScreenShoutsJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        crate::moderation::shouts::screen_game_shouts(&app_state, self.game_id).await
    }
}

cja::impl_job_registry!(
    AppState,
    NoopJob,
    PlayGrantReconcileJob,
    SendNotificationEmailJob,
    SendNotificationPhoneJob,
    GameRunnerJob,
    CustomizationActiveWeekBackfillJob,
    AwardAchievementsForGameJob,
    BackfillAchievementsJob,
    ReconcileRecentAchievementsJob,
    ClipsSweepJob,
    RenderClipJob,
    ClearVideosSweepJob,
    RenderClearVideoJob,
    RenderGameClipJob,
    NativeGameBackupJob,
    NativeBackupSingleGameJob,
    TurnRetentionJob,
    PruneGameTurnsJob,
    LeaderboardMatchmakerJob,
    LeaderboardRoundJob,
    LeaderboardRatingUpdateJob,
    RunTournamentRoundJob,
    RunMatchJob,
    UpdateTournamentStatusJob,
    StuckMatchSweeperJob,
    RateLimitPruneJob,
    SessionPruneJob,
    SnakeHealthSweeperJob,
    RunSnakeTestJob,
    RunRegionComparisonJob,
    StuckGameSweeperJob,
    BestRankJob,
    AwsMoveNoticeJob,
    ScreenShoutsJob,
    PlayShutdownNoticeJob,
    crate::highlights::WeeklyHighlightsJob
);

#[cfg(test)]
mod phone_tests;
#[cfg(test)]
mod tests;
