use std::collections::HashMap;

use cja::jobs::Job;
use color_eyre::eyre::{Context as _, eyre};
use ring::hmac;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{
    jobs::{SendNotificationEmailJob, SendNotificationPhoneJob},
    models::{notification, phone},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationChannel {
    InApp,
    Email,
    Phone,
}

impl NotificationChannel {
    pub const ALL: [Self; 3] = [Self::InApp, Self::Email, Self::Phone];
    pub fn key(self) -> &'static str {
        match self {
            Self::InApp => "in_app",
            Self::Email => "email",
            Self::Phone => "phone",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::InApp => "Website",
            Self::Email => "Email",
            Self::Phone => "Phone",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "in_app" => Some(Self::InApp),
            "email" => Some(Self::Email),
            "phone" => Some(Self::Phone),
            _ => None,
        }
    }
}

macro_rules! notification_kinds {
    ($($kind:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum NotificationKind { $($kind),+ }

        impl NotificationKind {
            pub const ALL: [Self; notification_kinds!(@count $($kind),+)] = [$(Self::$kind),+];
        }
    };
    (@count $($kind:ident),+) => { <[()]>::len(&[$(notification_kinds!(@unit $kind)),+]) };
    (@unit $kind:ident) => { () };
}

notification_kinds!(
    SnakeMatchmakingPaused,
    SnakeMatchmakingResumed,
    PlayAccountClaimed,
    ClaimVerification,
    NotificationEmailConfirmation,
    AchievementEarned,
    NewBestRank,
    SnakeAwsMove,
    PasskeyRecovery,
    SecurityPasskeyAdded,
    SecurityPasskeyRemoved,
    SecurityGithubLinked,
    SecurityGithubUnlinked,
    SecurityRecoveryUsed,
    SecurityEmailChanged,
);

impl NotificationKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::SnakeMatchmakingPaused => "snake_matchmaking_paused",
            Self::SnakeMatchmakingResumed => "snake_matchmaking_resumed",
            Self::PlayAccountClaimed => "play_account_claimed",
            Self::ClaimVerification => "claim_verification",
            Self::NotificationEmailConfirmation => "notification_email_confirmation",
            Self::AchievementEarned => "achievement_earned",
            Self::NewBestRank => "new_best_rank",
            Self::SnakeAwsMove => "snake_aws_move",
            Self::PasskeyRecovery => "passkey_recovery",
            Self::SecurityPasskeyAdded => "security_passkey_added",
            Self::SecurityPasskeyRemoved => "security_passkey_removed",
            Self::SecurityGithubLinked => "security_github_linked",
            Self::SecurityGithubUnlinked => "security_github_unlinked",
            Self::SecurityRecoveryUsed => "security_recovery_used",
            Self::SecurityEmailChanged => "security_email_changed",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == value)
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::SnakeMatchmakingPaused => "Snake matchmaking paused",
            Self::SnakeMatchmakingResumed => "Snake matchmaking resumed",
            Self::PlayAccountClaimed => "Play account claimed",
            Self::ClaimVerification => "Claim verification",
            Self::NotificationEmailConfirmation => "Notification email confirmation",
            Self::AchievementEarned => "Achievement earned",
            Self::NewBestRank => "New best rank",
            Self::SnakeAwsMove => "Snake having trouble on AWS",
            Self::PasskeyRecovery => "Passkey recovery",
            Self::SecurityPasskeyAdded => "Passkey added",
            Self::SecurityPasskeyRemoved => "Passkey removed",
            Self::SecurityGithubLinked => "GitHub linked",
            Self::SecurityGithubUnlinked => "GitHub unlinked",
            Self::SecurityRecoveryUsed => "Recovery link used",
            Self::SecurityEmailChanged => "Email changed",
        }
    }
    pub fn description(self) -> &'static str {
        match self {
            Self::SnakeMatchmakingPaused => {
                "A snake is removed from matchmaking after failed health checks."
            }
            Self::SnakeMatchmakingResumed => "A snake is restored to matchmaking after recovery.",
            Self::PlayAccountClaimed => "Security notice when a play account is claimed.",
            Self::ClaimVerification => "A link to verify a play account claim.",
            Self::NotificationEmailConfirmation => {
                "A link to confirm an address for optional notification emails."
            }
            Self::AchievementEarned => "Cosmetics unlocked by finishing a game.",
            Self::NewBestRank => {
                "A snake reaches its best rank in 7 days on a ladder. At most one message a day."
            }
            Self::SnakeAwsMove => "One-time notice that a snake has trouble with our move to AWS.",
            Self::PasskeyRecovery => "A single-use link to recover your account.",
            Self::SecurityPasskeyAdded => {
                "Security notice when a passkey is added to your account."
            }
            Self::SecurityPasskeyRemoved => {
                "Security notice when a passkey is removed from your account."
            }
            Self::SecurityGithubLinked => "Security notice when GitHub is linked to your account.",
            Self::SecurityGithubUnlinked => {
                "Security notice when GitHub is unlinked from your account."
            }
            Self::SecurityRecoveryUsed => {
                "Security notice when a recovery link is used on your account."
            }
            Self::SecurityEmailChanged => "Security notice when your notification email changes.",
        }
    }
    /// `None` for a kind that sends no email.
    pub fn email_reason(self) -> Option<&'static str> {
        let reason = match self {
            Self::NewBestRank => return None,
            Self::SnakeMatchmakingPaused | Self::SnakeMatchmakingResumed => {
                "A snake associated with your Battlesnake account changed matchmaking state."
            }
            Self::PlayAccountClaimed => "A play account registered to this address was claimed.",
            Self::ClaimVerification => {
                "Someone requested a claim for a play account registered to this address."
            }
            Self::NotificationEmailConfirmation => {
                "Someone entered this address for Battlesnake notification emails."
            }
            Self::AchievementEarned => "You earned a new achievement in Battlesnake.",
            Self::SnakeAwsMove => "One of your snakes has trouble with our move to AWS.",
            Self::PasskeyRecovery => {
                "Someone asked to recover a Battlesnake account using this address."
            }
            Self::SecurityPasskeyAdded => "A new passkey was added to your Battlesnake account.",
            Self::SecurityPasskeyRemoved => "A passkey was removed from your Battlesnake account.",
            Self::SecurityGithubLinked => "GitHub was linked to your Battlesnake account.",
            Self::SecurityGithubUnlinked => "GitHub was unlinked from your Battlesnake account.",
            Self::SecurityRecoveryUsed => {
                "A recovery link was used to add a new passkey to your Battlesnake account."
            }
            Self::SecurityEmailChanged => {
                "Your Battlesnake notification email was changed or removed."
            }
        };
        Some(reason)
    }
    pub fn toggleable(self) -> bool {
        matches!(
            self,
            Self::SnakeMatchmakingPaused
                | Self::SnakeMatchmakingResumed
                | Self::AchievementEarned
                | Self::NewBestRank
        )
    }
    pub fn supports(self, channel: NotificationChannel) -> bool {
        if self == Self::NewBestRank {
            channel != NotificationChannel::Email
        } else {
            self.toggleable() || channel == NotificationChannel::Email
        }
    }
    pub fn default_enabled(self, channel: NotificationChannel) -> bool {
        self.supports(channel)
            && (channel != NotificationChannel::Phone
                || matches!(self, Self::SnakeMatchmakingPaused | Self::NewBestRank))
    }
}

pub enum EmailRecipient {
    Override(String),
    Snake(Uuid),
    User,
}
pub struct NewEmail {
    pub subject: Option<String>,
    pub text: Option<String>,
    pub html_body: Option<String>,
    pub recipient: EmailRecipient,
    pub claim_imported_account_id: Option<Uuid>,
    pub notification_email_request_id: Option<Uuid>,
    /// The `users` row a `PasskeyRecovery` email mints its link for. Pins
    /// the outbox reference (set on PasskeyRecovery only, and it must
    /// equal the notification's own `user_id`).
    pub recovery_user_id: Option<Uuid>,
}
pub struct NewNotification {
    pub user_id: Uuid,
    pub kind: NotificationKind,
    pub title: String,
    pub body: String,
    pub link: Option<String>,
    pub email: Option<NewEmail>,
}
/// Phone text that differs from the web panel's.
pub struct PhoneText {
    pub title: String,
    pub body: String,
    /// A later message with the same id replaces the earlier one on the lock
    /// screen.
    pub collapse_id: Option<String>,
}
pub struct RecordResult {
    pub notification_id: Uuid,
    pub job_id: Option<Uuid>,
    pub phone_job_id: Option<Uuid>,
    pub kind: NotificationKind,
}

impl RecordResult {
    pub fn log_enqueued(&self) {
        if let Some(job_id) = self.job_id {
            tracing::info!(event_type = "job_enqueued", %job_id, name = SendNotificationEmailJob::NAME, context = %format!("notification:{}", self.kind.key()), "Notification email job enqueued");
        }
        if let Some(job_id) = self.phone_job_id {
            tracing::info!(event_type = "job_enqueued", %job_id, name = SendNotificationPhoneJob::NAME, context = %format!("notification:{}", self.kind.key()), "Notification phone job enqueued");
        }
    }
}

/// The link every pre-DEV-2869 `AchievementEarned` notification carries
/// (the achievements page). New reward notifications link to the
/// reward's share page instead; rows are never rewritten, so this
/// exact value is what marks a legacy row in the drawer.
pub const LEGACY_ACHIEVEMENT_LINK: &str = "/customizations/achievements";

/// Accept only paths within this site as notification targets.
pub fn valid_local_link(link: &str) -> bool {
    link.starts_with('/')
        && !link.starts_with("//")
        && !link
            .chars()
            .any(|character| character == '\\' || character.is_ascii_control())
}

/// Together these keep a phone message below Apple's 4096 bytes, whatever the
/// characters are.
const MAX_PHONE_TITLE_CHARS: usize = 100;
const MAX_PHONE_BODY_CHARS: usize = 400;

/// `text`, cut to `max` characters with an ellipsis if it is longer.
fn shortened(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// A title that fits a phone message.
pub fn phone_title(text: &str) -> String {
    shortened(text, MAX_PHONE_TITLE_CHARS)
}

struct PhoneMessage {
    notification_id: Uuid,
    user_id: Uuid,
    text: PhoneText,
}

/// Outbox rows and jobs for the players who have a phone. The number of
/// statements doesn't depend on the number of messages.
/// Returns job ids by notification id.
async fn record_phone_messages(
    tx: &mut Transaction<'_, Postgres>,
    kind: NotificationKind,
    messages: Vec<PhoneMessage>,
) -> cja::Result<HashMap<Uuid, Uuid>> {
    let user_ids: Vec<Uuid> = messages.iter().map(|message| message.user_id).collect();
    let with_phone = phone::users_with_phones(tx, &user_ids).await?;
    let mut notification_ids = Vec::new();
    let mut titles = Vec::new();
    let mut bodies = Vec::new();
    let mut collapse_ids = Vec::new();
    let mut job_ids = Vec::new();
    let mut payloads = Vec::new();
    for message in messages {
        if !with_phone.contains(&message.user_id) {
            continue;
        }
        let notification_id = message.notification_id;
        notification_ids.push(notification_id);
        titles.push(phone_title(&message.text.title));
        bodies.push(shortened(&message.text.body, MAX_PHONE_BODY_CHARS));
        collapse_ids.push(message.text.collapse_id);
        job_ids.push(Uuid::new_v4());
        payloads.push(serde_json::to_value(SendNotificationPhoneJob {
            notification_id,
        })?);
    }
    if notification_ids.is_empty() {
        return Ok(HashMap::new());
    }
    sqlx::query!(
        "INSERT INTO notification_pushes (notification_id, title, body, collapse_id)
         SELECT * FROM unnest($1::uuid[], $2::text[], $3::text[], $4::text[])",
        &notification_ids,
        &titles,
        &bodies,
        &collapse_ids as &[Option<String>]
    )
    .execute(&mut **tx)
    .await
    .wrap_err("Failed to record phone messages")?;
    phone::freeze_targets(tx, &notification_ids).await?;
    sqlx::query!(
        "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
         SELECT m.job_id, $3, m.payload, 0, NOW(), NOW(), $4
         FROM unnest($1::uuid[], $2::jsonb[]) AS m(job_id, payload)",
        &job_ids,
        &payloads,
        SendNotificationPhoneJob::NAME,
        format!("notification:{}", kind.key())
    )
    .execute(&mut **tx)
    .await
    .wrap_err("Failed to enqueue phone messages")?;
    Ok(notification_ids.into_iter().zip(job_ids).collect())
}

pub async fn record_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    event: NewNotification,
) -> cja::Result<RecordResult> {
    record_with_phone_text_in_tx(tx, event, None).await
}

/// [`record_in_tx`] with its own text for the phone. Without one the phone
/// shows the notification's title and body.
pub async fn record_with_phone_text_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    event: NewNotification,
    phone_text: Option<PhoneText>,
) -> cja::Result<RecordResult> {
    if phone_text.is_some() && !event.kind.supports(NotificationChannel::Phone) {
        return Err(eyre!("Phone text does not match notification kind"));
    }
    if event.email.is_some() != event.kind.supports(NotificationChannel::Email) {
        return Err(eyre!("Email payload does not match notification kind"));
    }
    if let Some(email) = &event.email {
        if event.kind.toggleable()
            != matches!(
                email.recipient,
                EmailRecipient::Snake(_) | EmailRecipient::User
            )
        {
            return Err(eyre!(
                "Email recipient source does not match notification kind"
            ));
        }
        if (event.kind == NotificationKind::ClaimVerification)
            != email.claim_imported_account_id.is_some()
            || (event.kind == NotificationKind::NotificationEmailConfirmation)
                != email.notification_email_request_id.is_some()
            || (event.kind == NotificationKind::PasskeyRecovery) != email.recovery_user_id.is_some()
            || email.recovery_user_id.is_some_and(|id| id != event.user_id)
        {
            return Err(eyre!("Email payload does not match notification kind"));
        }
        if !(email.subject.is_some() == email.text.is_some()
            && email.text.is_some() == email.html_body.is_some())
        {
            return Err(eyre!(
                "Email subject, text, and HTML must be all present or all absent"
            ));
        }
        if (event.kind == NotificationKind::NotificationEmailConfirmation
            || event.kind == NotificationKind::PasskeyRecovery)
            && (email.subject.is_some() || email.text.is_some())
        {
            return Err(eyre!("Confirmation content must be rendered at delivery"));
        }
    }
    if event
        .link
        .as_ref()
        .is_some_and(|link| !valid_local_link(link))
    {
        return Err(eyre!("Notification link must be a local path"));
    }
    let visible =
        notification::effective_enabled(tx, event.user_id, event.kind, NotificationChannel::InApp)
            .await?;
    let notification_id = sqlx::query_scalar!("INSERT INTO notifications (user_id, kind, title, body, link, in_app_visible) VALUES ($1, $2, $3, $4, $5, $6) RETURNING notification_id", event.user_id, event.kind.key(), event.title, event.body, event.link, visible).fetch_one(&mut **tx).await?;
    let mut job_id = None;
    if let Some(email) = event.email {
        let (recipient_override, battlesnake_id, recipient_user) = match email.recipient {
            EmailRecipient::Override(address) => (Some(address), None, false),
            EmailRecipient::Snake(id) => (None, Some(id), false),
            EmailRecipient::User => (None, None, true),
        };
        sqlx::query!("INSERT INTO notification_emails (notification_id, subject, text, html_body, recipient_override, battlesnake_id, recipient_user, claim_imported_account_id, notification_email_request_id, recovery_user_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)", notification_id, email.subject, email.text, email.html_body, recipient_override, battlesnake_id, recipient_user, email.claim_imported_account_id, email.notification_email_request_id, email.recovery_user_id).execute(&mut **tx).await?;
        let id = Uuid::new_v4();
        let payload = serde_json::to_value(SendNotificationEmailJob { notification_id })?;
        sqlx::query!("INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context) VALUES ($1, $2, $3, 0, NOW(), NOW(), $4)", id, SendNotificationEmailJob::NAME, payload, format!("notification:{}", event.kind.key())).execute(&mut **tx).await?;
        job_id = Some(id);
    }
    // The player's switch is checked when the message is sent. Players
    // without a phone cost this one lookup and nothing else.
    let mut phone_job_id = None;
    if event.kind.supports(NotificationChannel::Phone) {
        let text = phone_text.unwrap_or(PhoneText {
            title: event.title,
            body: event.body,
            collapse_id: None,
        });
        let message = PhoneMessage {
            notification_id,
            user_id: event.user_id,
            text,
        };
        phone_job_id = record_phone_messages(tx, event.kind, vec![message])
            .await?
            .remove(&notification_id);
    }
    Ok(RecordResult {
        notification_id,
        job_id,
        phone_job_id,
        kind: event.kind,
    })
}

/// A message for the web panel and the phone, with the same text on both.
pub struct BatchNotification {
    pub user_id: Uuid,
    pub title: String,
    pub body: String,
    pub link: String,
    /// See [`PhoneText::collapse_id`].
    pub collapse_id: Option<String>,
}

/// Record any number of messages of one kind with a fixed number of
/// statements. Only for switchable kinds without email.
/// Callers call `log_enqueued()` on each result after their commit.
pub async fn record_batch_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    kind: NotificationKind,
    messages: Vec<BatchNotification>,
) -> cja::Result<Vec<RecordResult>> {
    if !kind.toggleable()
        || kind.supports(NotificationChannel::Email)
        || !kind.supports(NotificationChannel::Phone)
    {
        return Err(eyre!(
            "Only switchable kinds without email can be recorded in a batch"
        ));
    }
    if messages
        .iter()
        .any(|message| !valid_local_link(&message.link))
    {
        return Err(eyre!("Notification link must be a local path"));
    }
    if messages.is_empty() {
        return Ok(Vec::new());
    }
    let notification_ids: Vec<Uuid> = messages.iter().map(|_| Uuid::new_v4()).collect();
    let mut user_ids = Vec::with_capacity(messages.len());
    let mut titles = Vec::with_capacity(messages.len());
    let mut bodies = Vec::with_capacity(messages.len());
    let mut links = Vec::with_capacity(messages.len());
    for message in &messages {
        user_ids.push(message.user_id);
        titles.push(message.title.clone());
        bodies.push(message.body.clone());
        links.push(message.link.clone());
    }
    sqlx::query!(
        "INSERT INTO notifications (notification_id, user_id, kind, title, body, link, in_app_visible)
         SELECT m.notification_id, m.user_id, $6, m.title, m.body, m.link, COALESCE(p.enabled, $7)
         FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::text[], $5::text[])
              AS m(notification_id, user_id, title, body, link)
         LEFT JOIN notification_preferences p
           ON p.user_id = m.user_id AND p.kind = $6 AND p.channel = 'in_app'",
        &notification_ids,
        &user_ids,
        &titles,
        &bodies,
        &links,
        kind.key(),
        kind.default_enabled(NotificationChannel::InApp)
    )
    .execute(&mut **tx)
    .await
    .wrap_err("Failed to record notifications")?;
    let phone_messages = notification_ids
        .iter()
        .zip(messages)
        .map(|(&notification_id, message)| PhoneMessage {
            notification_id,
            user_id: message.user_id,
            text: PhoneText {
                title: message.title,
                body: message.body,
                collapse_id: message.collapse_id,
            },
        })
        .collect();
    let phone_jobs = record_phone_messages(tx, kind, phone_messages).await?;
    Ok(notification_ids
        .into_iter()
        .map(|notification_id| RecordResult {
            notification_id,
            job_id: None,
            phone_job_id: phone_jobs.get(&notification_id).copied(),
            kind,
        })
        .collect())
}

pub async fn record(pool: &PgPool, event: NewNotification) -> cja::Result<RecordResult> {
    let mut tx = pool.begin().await?;
    let receipt = record_in_tx(&mut tx, event).await?;
    tx.commit().await?;
    receipt.log_enqueued();
    Ok(receipt)
}

/// Record a security notice email: full content + recipient snapshot at
/// record time (the `PlayAccountClaimed` shape). Non-toggleable kinds only.
/// Also carries the one-time `SnakeAwsMove` service notice, whose content is
/// rendered again at delivery.
/// Callers that own the tx call `receipt.log_enqueued()` after their commit.
pub async fn record_security_notice_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    kind: NotificationKind,
    body: String,
    content: crate::email::messages::EmailContent,
    verified_email: &str,
) -> cja::Result<RecordResult> {
    record_in_tx(
        tx,
        NewNotification {
            user_id,
            kind,
            title: content.subject.clone(),
            body,
            link: None,
            email: Some(NewEmail {
                subject: Some(content.subject),
                text: Some(content.text),
                html_body: Some(content.html_body),
                recipient: EmailRecipient::Override(verified_email.to_string()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        },
    )
    .await
}

fn unsubscribe_key(cookie_key: &cja::server::cookies::CookieKey) -> hmac::Key {
    let root = hmac::Key::new(hmac::HMAC_SHA256, cookie_key.0.signing());
    let digest = hmac::sign(&root, b"arena.notification-unsubscribe.v1");
    hmac::Key::new(hmac::HMAC_SHA256, digest.as_ref())
}

pub fn unsubscribe_token(
    cookie_key: &cja::server::cookies::CookieKey,
    user_id: Uuid,
    kind: NotificationKind,
) -> String {
    let message = format!("v1.{user_id}.{}", kind.key());
    let mac = hmac::sign(&unsubscribe_key(cookie_key), message.as_bytes());
    format!("{message}.{}", hex::encode(mac.as_ref()))
}

pub fn verify_unsubscribe_token(
    cookie_key: &cja::server::cookies::CookieKey,
    token: &str,
) -> Option<(Uuid, NotificationKind)> {
    let mut parts = token.split('.');
    if parts.next()? != "v1" {
        return None;
    }
    let user_part = parts.next()?;
    let user_id = Uuid::parse_str(user_part).ok()?;
    if user_part != user_id.to_string() {
        return None;
    }
    let kind = NotificationKind::parse(parts.next()?)?;
    if !kind.toggleable() || !kind.supports(NotificationChannel::Email) {
        return None;
    }
    let mac = hex::decode(parts.next()?).ok()?;
    if parts.next().is_some() {
        return None;
    }
    let canonical = format!("v1.{user_id}.{}", kind.key());
    hmac::verify(&unsubscribe_key(cookie_key), canonical.as_bytes(), &mac).ok()?;
    if token != unsubscribe_token(cookie_key, user_id, kind) {
        return None;
    }
    Some((user_id, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn user(pool: &PgPool, suffix: &str) -> cja::Result<Uuid> {
        // Unique per call: several tests create more than one user.
        Ok(sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
            format!("notification-{suffix}")
        )
        .fetch_one(pool)
        .await?)
    }

    #[test]
    fn catalog_and_tokens() {
        for kind in NotificationKind::ALL {
            assert_eq!(NotificationKind::parse(kind.key()), Some(kind));
            assert!(!kind.name().is_empty());
            assert!(!kind.description().is_empty());
            let has_email = kind != NotificationKind::NewBestRank;
            assert_eq!(kind.supports(NotificationChannel::Email), has_email);
            assert_eq!(kind.default_enabled(NotificationChannel::Email), has_email);
            assert_eq!(kind.email_reason().is_some(), has_email);
        }
        let best_rank = NotificationKind::NewBestRank;
        assert_eq!(best_rank.key(), "new_best_rank");
        assert!(best_rank.toggleable());
        for channel in [NotificationChannel::InApp, NotificationChannel::Phone] {
            assert!(best_rank.supports(channel) && best_rank.default_enabled(channel));
        }
        assert!(NotificationKind::parse("unknown").is_none());
        let earned = NotificationKind::AchievementEarned;
        assert_eq!(NotificationKind::parse("achievement_earned"), Some(earned));
        assert!(earned.toggleable());
        for channel in NotificationChannel::ALL {
            assert!(earned.supports(channel));
            assert_eq!(
                earned.default_enabled(channel),
                channel != NotificationChannel::Phone
            );
        }
        assert!(!NotificationKind::ClaimVerification.supports(NotificationChannel::InApp));
        assert_eq!(
            NotificationKind::NotificationEmailConfirmation.key(),
            "notification_email_confirmation"
        );
        assert!(!NotificationKind::NotificationEmailConfirmation.toggleable());
        assert!(
            !NotificationKind::NotificationEmailConfirmation.supports(NotificationChannel::InApp)
        );
        let cookie_key = cja::server::cookies::CookieKey::generate();
        let id = Uuid::new_v4();
        let token = unsubscribe_token(&cookie_key, id, NotificationKind::SnakeMatchmakingPaused);
        assert_eq!(
            verify_unsubscribe_token(&cookie_key, &token),
            Some((id, NotificationKind::SnakeMatchmakingPaused))
        );
        assert!(
            verify_unsubscribe_token(&cookie_key, &token.replace("paused", "resumed")).is_none()
        );
        // A correctly signed token, but there is no email to unsubscribe from.
        let token = unsubscribe_token(&cookie_key, id, best_rank);
        assert!(verify_unsubscribe_token(&cookie_key, &token).is_none());
        let message = format!("v1.{id}.snake_matchmaking_paused");
        let raw_key = hmac::Key::new(hmac::HMAC_SHA256, cookie_key.0.signing());
        let raw_token = format!(
            "{message}.{}",
            hex::encode(hmac::sign(&raw_key, message.as_bytes()).as_ref())
        );
        assert!(verify_unsubscribe_token(&cookie_key, &raw_token).is_none());
        assert_ne!(
            hmac::sign(&unsubscribe_key(&cookie_key), message.as_bytes()).as_ref(),
            hmac::sign(&raw_key, message.as_bytes()).as_ref()
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn records_snapshot_visibility_and_email_outbox(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "test").await?;
        let mut connection = pool.acquire().await?;
        assert!(
            notification::effective_enabled(
                &mut connection,
                user_id,
                NotificationKind::SnakeMatchmakingPaused,
                NotificationChannel::InApp
            )
            .await?
        );
        notification::set_preference(
            &mut connection,
            user_id,
            NotificationKind::SnakeMatchmakingPaused,
            NotificationChannel::InApp,
            false,
        )
        .await?;
        drop(connection);
        let receipt = record(
            &pool,
            NewNotification {
                user_id,
                kind: NotificationKind::SnakeMatchmakingPaused,
                title: "Paused".into(),
                body: "Health checks failed".into(),
                link: Some("/battlesnakes/one/profile".into()),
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
        assert!(receipt.job_id.is_some());
        let row = sqlx::query!("SELECT kind, title, body, link, in_app_visible FROM notifications WHERE notification_id = $1", receipt.notification_id).fetch_one(&pool).await?;
        assert_eq!(row.kind, NotificationKind::SnakeMatchmakingPaused.key());
        assert!(!row.in_app_visible);
        assert_eq!(row.title, "Paused");
        assert_eq!(row.body, "Health checks failed");
        let email_count = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM notification_emails WHERE notification_id = $1",
            receipt.notification_id
        )
        .fetch_one(&pool)
        .await?;
        let job_count = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM jobs WHERE job_id = $1",
            receipt.job_id
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!((email_count, job_count), (1, 1));
        let in_app_id = sqlx::query_scalar!("INSERT INTO notifications (user_id, kind, title, body, in_app_visible) VALUES ($1, 'future_in_app_only', 'Update', 'body', true) RETURNING notification_id", user_id).fetch_one(&pool).await?;
        let email_count = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM notification_emails WHERE notification_id = $1",
            in_app_id
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(email_count, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn invalid_payloads_do_not_record(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "test").await?;
        let bad = NewNotification {
            user_id,
            kind: NotificationKind::ClaimVerification,
            title: "Nope".into(),
            body: "Nope".into(),
            link: Some("//evil.example".into()),
            email: None,
        };
        assert!(record(&pool, bad).await.is_err());
        let count = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notifications")
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 0);
        let toggleable_override = NewNotification {
            user_id,
            kind: NotificationKind::SnakeMatchmakingPaused,
            title: "Paused".into(),
            body: "Body".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Paused".into()),
                text: Some("Body".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::Override("unconfirmed@example.com".into()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        };
        assert!(record(&pool, toggleable_override).await.is_err());
        let partial = NewNotification {
            user_id,
            kind: NotificationKind::SnakeMatchmakingPaused,
            title: "Paused".into(),
            body: "Body".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Paused".into()),
                text: Some("Body".into()),
                html_body: None,
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        };
        assert!(record(&pool, partial).await.is_err());
        // DEV-2853: a PasskeyRecovery must render its content at delivery —
        // content at record time is rejected.
        let recovery_with_content = NewNotification {
            user_id,
            kind: NotificationKind::PasskeyRecovery,
            title: "Recovery".into(),
            body: "Body".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Recovery".into()),
                text: Some("Body".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::Override("owner@example.com".into()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: Some(user_id),
            }),
        };
        assert!(record(&pool, recovery_with_content).await.is_err());
        // The reference on a NON-recovery kind is rejected.
        let reference_on_other_kind = NewNotification {
            user_id,
            kind: NotificationKind::SecurityPasskeyAdded,
            title: "Added".into(),
            body: "Body".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Added".into()),
                text: Some("Body".into()),
                html_body: Some("<p>body</p>".into()),
                recipient: EmailRecipient::Override("owner@example.com".into()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: Some(user_id),
            }),
        };
        assert!(record(&pool, reference_on_other_kind).await.is_err());
        // A mismatched user_id pin is rejected (the column is a
        // discriminator, and a mismatched value is unrepresentable).
        let other_user = user(&pool, "other").await?;
        let mismatched_pin = NewNotification {
            user_id,
            kind: NotificationKind::PasskeyRecovery,
            title: "Recovery".into(),
            body: "Body".into(),
            link: None,
            email: Some(NewEmail {
                subject: None,
                text: None,
                html_body: None,
                recipient: EmailRecipient::Override("owner@example.com".into()),
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: Some(other_user),
            }),
        };
        assert!(record(&pool, mismatched_pin).await.is_err());
        // The happy recovery shape is accepted (the negative cases above
        // mean something).
        let good = record(
            &pool,
            NewNotification {
                user_id,
                kind: NotificationKind::PasskeyRecovery,
                title: "Recovery".into(),
                body: "Body".into(),
                link: None,
                email: Some(NewEmail {
                    subject: None,
                    text: None,
                    html_body: None,
                    recipient: EmailRecipient::Override("owner@example.com".into()),
                    claim_imported_account_id: None,
                    notification_email_request_id: None,
                    recovery_user_id: Some(user_id),
                }),
            },
        )
        .await?;
        assert_eq!(good.kind, NotificationKind::PasskeyRecovery);
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notifications")
                .fetch_one(&pool)
                .await?,
            1
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn enqueue_failure_rolls_back_event_and_outbox(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "test").await?;
        sqlx::query!("ALTER TABLE jobs ADD CONSTRAINT reject_notification_job CHECK (name <> 'SendNotificationEmailJob')")
            .execute(&pool).await?;
        let result = record(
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
        .await;
        assert!(result.is_err());
        let events = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notifications")
            .fetch_one(&pool)
            .await?;
        let emails = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notification_emails")
            .fetch_one(&pool)
            .await?;
        assert_eq!((events, emails), (0, 0));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn outbox_checks_rendered_and_deferred_content(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "test").await?;
        let first = sqlx::query_scalar!("INSERT INTO notifications (user_id, kind, title, body, in_app_visible) VALUES ($1, 'snake_matchmaking_paused', 'Paused', 'body', true) RETURNING notification_id", user_id).fetch_one(&pool).await?;
        assert!(sqlx::query!("INSERT INTO notification_emails (notification_id, subject, text, recipient_override) VALUES ($1, 'Subject', NULL, 'owner@example.com')", first).execute(&pool).await.is_err());
        sqlx::query!("INSERT INTO notification_emails (notification_id, subject, text, recipient_override) VALUES ($1, 'Subject', 'Body', 'owner@example.com')", first).execute(&pool).await?;
        let second = sqlx::query_scalar!("INSERT INTO notifications (user_id, kind, title, body, in_app_visible) VALUES ($1, 'claim_verification', 'Verify', 'body', false) RETURNING notification_id", user_id).fetch_one(&pool).await?;
        let imported_id = Uuid::new_v4();
        sqlx::query!("INSERT INTO notification_emails (notification_id, recipient_override, claim_imported_account_id) VALUES ($1, 'owner@example.com', $2)", second, imported_id).execute(&pool).await?;
        Ok(())
    }

    #[test]
    fn long_phone_text_is_shortened() {
        for max in [MAX_PHONE_TITLE_CHARS, MAX_PHONE_BODY_CHARS] {
            // Four bytes each: the limit counts characters, not bytes.
            let fits = "🐍".repeat(max);
            assert_eq!(shortened(&fits, max), fits);
            assert_eq!(
                shortened(&"🐍".repeat(max + 1), max),
                format!("{}…", "🐍".repeat(max - 1))
            );
        }
        assert_eq!(phone_title(&"a".repeat(101)).chars().count(), 100);
        assert_eq!(shortened("one two", 5), "one…", "no space before the …");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn every_channel_can_be_stored(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "channels").await?;
        let kind = NotificationKind::SnakeMatchmakingPaused;
        let mut connection = pool.acquire().await?;
        for channel in NotificationChannel::ALL {
            notification::set_preference(&mut connection, user_id, kind, channel, false).await?;
            assert!(
                !notification::effective_enabled(&mut connection, user_id, kind, channel).await?
            );
        }
        Ok(())
    }

    fn event(user_id: Uuid, kind: NotificationKind) -> NewNotification {
        let toggleable = kind.toggleable();
        NewNotification {
            user_id,
            kind,
            title: "Panel title".into(),
            body: "Panel body".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("subject".into()),
                text: Some("text".into()),
                html_body: Some("<p>text</p>".into()),
                recipient: if toggleable {
                    EmailRecipient::User
                } else {
                    EmailRecipient::Override("player@example.com".into())
                },
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        }
    }

    /// (phone messages, their recipients, phone jobs)
    async fn phone_rows(pool: &PgPool) -> cja::Result<(i64, i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notification_pushes),
                    (SELECT COUNT(*) FROM notification_push_deliveries WHERE outcome IS NULL),
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationPhoneJob')",
        )
        .fetch_one(pool)
        .await?)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn phone_messages_are_recorded_only_for_phones(pool: PgPool) -> cja::Result<()> {
        use crate::models::phone::{
            AppleEnvironment,
            test_support::{add_phone, public_client, push_token, sign_in},
        };

        let user_id = user(&pool, "phone").await?;
        let paused = NotificationKind::SnakeMatchmakingPaused;
        let receipt = record(&pool, event(user_id, paused)).await?;
        assert!(receipt.phone_job_id.is_none());
        assert_eq!(phone_rows(&pool).await?, (0, 0, 0));

        let client = public_client(&pool, "Battlesnake").await;
        let app = sign_in(&pool, &client, user_id).await;
        add_phone(
            &pool,
            app.grant_id,
            &push_token(1),
            AppleEnvironment::Production,
        )
        .await;
        // Somebody else's notification doesn't use this phone.
        let stranger = user(&pool, "stranger").await?;
        record(&pool, event(stranger, paused)).await?;
        // Security notices go by email only, phone or not.
        record(
            &pool,
            event(user_id, NotificationKind::SecurityPasskeyAdded),
        )
        .await?;
        assert_eq!(phone_rows(&pool).await?, (0, 0, 0));

        let receipt = record(&pool, event(user_id, paused)).await?;
        assert!(receipt.phone_job_id.is_some());
        assert!(receipt.job_id.is_some(), "the email is still sent");
        assert_eq!(phone_rows(&pool).await?, (1, 1, 1));
        let text: (String, String, Option<String>) =
            sqlx::query_as("SELECT title, body, collapse_id FROM notification_pushes")
                .fetch_one(&pool)
                .await?;
        assert_eq!(text, ("Panel title".into(), "Panel body".into(), None));

        // The same for a batch: only one of these two has a phone.
        let mut tx = pool.begin().await?;
        let receipts = record_batch_in_tx(
            &mut tx,
            NotificationKind::NewBestRank,
            vec![best_rank(stranger), best_rank(user_id)],
        )
        .await?;
        tx.commit().await?;
        assert_eq!(receipts.len(), 2);
        assert!(receipts[0].phone_job_id.is_none());
        let job_id = receipts[1].phone_job_id.expect("a phone job");
        assert_eq!(phone_rows(&pool).await?, (2, 2, 2));
        let push: (String, String, Option<String>) = sqlx::query_as(
            "SELECT title, body, collapse_id FROM notification_pushes WHERE notification_id = $1",
        )
        .bind(receipts[1].notification_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            push,
            (
                "Best title".into(),
                "Best body".into(),
                Some("best_rank".into())
            )
        );
        let job: (serde_json::Value, String, i32) =
            sqlx::query_as("SELECT payload, context, priority FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            job,
            (
                serde_json::json!({ "notification_id": receipts[1].notification_id }),
                "notification:new_best_rank".into(),
                0
            )
        );
        Ok(())
    }

    fn best_rank(user_id: Uuid) -> BatchNotification {
        BatchNotification {
            user_id,
            title: "Best title".into(),
            body: "Best body".into(),
            link: "/leaderboards/one/entries/two".into(),
            collapse_id: Some("best_rank".into()),
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_batch_reads_each_players_panel_switch(pool: PgPool) -> cja::Result<()> {
        let kind = NotificationKind::NewBestRank;
        let off = user(&pool, "off").await?;
        let on = user(&pool, "on").await?;
        let other_channel_off = user(&pool, "other").await?;
        let mut tx = pool.begin().await?;
        notification::set_preference(&mut tx, off, kind, NotificationChannel::InApp, false).await?;
        notification::set_preference(
            &mut tx,
            other_channel_off,
            kind,
            NotificationChannel::Phone,
            false,
        )
        .await?;
        let messages = [off, on, other_channel_off].map(best_rank).into();
        let receipts = record_batch_in_tx(&mut tx, kind, messages).await?;
        tx.commit().await?;
        for (receipt, visible) in receipts.iter().zip([false, true, true]) {
            let row: (String, String, String, Option<String>, bool) = sqlx::query_as(
                "SELECT kind, title, body, link, in_app_visible FROM notifications
                 WHERE notification_id = $1",
            )
            .bind(receipt.notification_id)
            .fetch_one(&pool)
            .await?;
            assert_eq!(
                row,
                (
                    "new_best_rank".into(),
                    "Best title".into(),
                    "Best body".into(),
                    Some("/leaderboards/one/entries/two".into()),
                    visible
                )
            );
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_batch_refuses_other_kinds_and_foreign_links(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "batch").await?;
        let mut tx = pool.begin().await?;
        for kind in [
            NotificationKind::AchievementEarned,
            NotificationKind::SecurityPasskeyAdded,
        ] {
            let result = record_batch_in_tx(&mut tx, kind, vec![best_rank(user_id)]).await;
            assert!(result.is_err(), "{}", kind.key());
        }
        let foreign = BatchNotification {
            link: "//evil.example".into(),
            ..best_rank(user_id)
        };
        let kind = NotificationKind::NewBestRank;
        let result = record_batch_in_tx(&mut tx, kind, vec![best_rank(user_id), foreign]).await;
        assert!(result.is_err());
        let none = record_batch_in_tx(&mut tx, kind, Vec::new()).await?;
        assert!(none.is_empty());
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(stored, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn phone_text_needs_a_kind_that_reaches_phones(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "phone-text").await?;
        let text = PhoneText {
            title: "title".into(),
            body: "body".into(),
            collapse_id: None,
        };
        let mut tx = pool.begin().await?;
        let result = record_with_phone_text_in_tx(
            &mut tx,
            event(user_id, NotificationKind::SecurityPasskeyAdded),
            Some(text),
        )
        .await;
        assert!(result.is_err());
        Ok(())
    }
}
