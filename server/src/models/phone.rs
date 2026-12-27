//! Phones that get push messages, and what became of each message per phone
//! (DEV-3536).
//!
//! A phone lives as long as the OAuth grant that registered it: a database
//! trigger deletes a grant's phones when the grant is revoked, and every send
//! checks the grant, its token and its client again.

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context as _, eyre};
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::notifications::{NotificationChannel, NotificationKind};

/// Without a limit one app token could register endless invented phones, and
/// every notification would send to all of them.
pub const MAX_PHONES_PER_USER: i64 = 10;

/// First key of the two-integer advisory locks on push tokens ("PHON").
const PUSH_TOKEN_LOCK_NAMESPACE: i32 = 0x5048_4F4E;

/// Which of Apple's services issued a phone's push token: development builds
/// use the sandbox, TestFlight and App Store builds use production.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppleEnvironment {
    Sandbox,
    Production,
}

impl AppleEnvironment {
    pub fn key(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sandbox" => Some(Self::Sandbox),
            "production" => Some(Self::Production),
            _ => None,
        }
    }

    fn from_column(value: &str) -> cja::Result<Self> {
        Self::parse(value).ok_or_else(|| eyre!("Unknown Apple environment in the database"))
    }
}

/// One installation of the app. No `Debug`: it holds the push token.
pub struct Phone {
    pub phone_id: Uuid,
    pub push_token: String,
    pub environment: AppleEnvironment,
    pub registered_at: DateTime<Utc>,
    pub registration_version: Uuid,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Registration {
    Registered(Uuid),
    /// The grant was revoked meanwhile.
    GrantEnded,
    TooMany,
}

/// Apple's push token as we store it: lower-case hex. Apple says not to
/// assume a length. Hex only also keeps it safe inside a request path.
pub fn normalize_push_token(raw: &str) -> Option<String> {
    let token = raw.trim().to_ascii_lowercase();
    let valid = (32..=512).contains(&token.len())
        && token.len().is_multiple_of(2)
        && token.bytes().all(|byte| byte.is_ascii_hexdigit());
    valid.then_some(token)
}

/// The advisory-lock key text that makes one player's registrations wait for
/// each other.
fn user_phones_advisory_key(user_id: Uuid) -> String {
    format!("phones.user:{user_id}")
}

/// Second key of the push-token advisory lock. A hash, so the token stays out
/// of lock diagnostics.
fn push_token_lock_key(push_token: &str) -> i32 {
    let digest = Sha256::digest(push_token.as_bytes());
    i32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
}

/// Register a phone for the grant's user, or refresh it. A phone another
/// account registered moves to this one. `push_token` must be normalized.
///
/// Lock order: the player's advisory lock, the grant, the push token's
/// advisory lock, then phones. Revoking takes the grant, then its phones.
pub async fn register(
    pool: &PgPool,
    grant_id: Uuid,
    push_token: &str,
    environment: AppleEnvironment,
) -> cja::Result<Registration> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin phone registration transaction")?;
    // A grant's user never changes, so this needs no lock.
    let Some(user_id) =
        sqlx::query_scalar!("SELECT user_id FROM oauth_grants WHERE id = $1", grant_id)
            .fetch_optional(&mut *tx)
            .await
            .wrap_err("Failed to load the grant's user")?
    else {
        return Ok(Registration::GrantEnded);
    };
    // Two registrations of a player with nine phones can't both become the
    // tenth. Not the users row: the email job holds it while Mailgun answers.
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))",
        user_phones_advisory_key(user_id)
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to lock the player's phones")?;
    // Makes a simultaneous revoke wait, so its trigger sees the new phone.
    let live_grant = sqlx::query_scalar!(
        "SELECT user_id FROM oauth_grants WHERE id = $1 AND revoked_at IS NULL FOR SHARE",
        grant_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock the grant")?;
    if live_grant.is_none() {
        return Ok(Registration::GrantEnded);
    }
    // Two accounts claiming the same phone go one after the other.
    sqlx::query!(
        "SELECT pg_advisory_xact_lock($1::int4, $2::int4)",
        PUSH_TOKEN_LOCK_NAMESPACE,
        push_token_lock_key(push_token)
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to lock the push token")?;

    let others = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM phones WHERE user_id = $1 AND push_token <> $2"#,
        user_id,
        push_token
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to count the player's phones")?;
    if others >= MAX_PHONES_PER_USER {
        // Whoever had this phone before is signed out on it, so their
        // messages must stop even though the new account is full.
        sqlx::query!(
            "DELETE FROM phones WHERE push_token = $2 AND user_id <> $1",
            user_id,
            push_token
        )
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to detach the phone from its previous account")?;
        tx.commit()
            .await
            .wrap_err("Failed to commit phone detachment")?;
        return Ok(Registration::TooMany);
    }

    let phone_id = sqlx::query_scalar!(
        r#"
        INSERT INTO phones (user_id, oauth_grant_id, push_token, environment)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (push_token) DO UPDATE SET
            user_id = EXCLUDED.user_id,
            oauth_grant_id = EXCLUDED.oauth_grant_id,
            environment = EXCLUDED.environment,
            registration_version = CASE
                WHEN (phones.user_id, phones.oauth_grant_id, phones.environment)
                    IS DISTINCT FROM (EXCLUDED.user_id, EXCLUDED.oauth_grant_id, EXCLUDED.environment)
                THEN gen_random_uuid()
                ELSE phones.registration_version
            END,
            registered_at = clock_timestamp()
        RETURNING phone_id
        "#,
        user_id,
        grant_id,
        push_token,
        environment.key()
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to store the phone")?;
    tx.commit()
        .await
        .wrap_err("Failed to commit phone registration")?;
    Ok(Registration::Registered(phone_id))
}

/// Remove one of the player's phones. `false` when it isn't theirs.
pub async fn remove(pool: &PgPool, user_id: Uuid, phone_id: Uuid) -> cja::Result<bool> {
    let result = sqlx::query!(
        "DELETE FROM phones WHERE phone_id = $1 AND user_id = $2",
        phone_id,
        user_id
    )
    .execute(pool)
    .await
    .wrap_err("Failed to remove the phone")?;
    Ok(result.rows_affected() > 0)
}

/// Does this player have a phone? One indexed lookup.
pub async fn has_any(conn: &mut PgConnection, user_id: Uuid) -> cja::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS(SELECT 1 FROM phones WHERE user_id = $1) AS "exists!""#,
        user_id
    )
    .fetch_one(conn)
    .await
    .wrap_err("Failed to check for phones")
}

/// The player's phones that are still signed in to the app `app_client_id`
/// (its public client id). Without one configured there are none.
pub async fn live_phones(
    conn: &mut PgConnection,
    user_id: Uuid,
    app_client_id: Option<&str>,
) -> cja::Result<Vec<Phone>> {
    sqlx::query!(
        r#"
        SELECT p.phone_id, p.push_token, p.environment, p.registered_at, p.registration_version
        FROM phones p
        JOIN oauth_grants g
          ON g.id = p.oauth_grant_id AND g.user_id = p.user_id AND g.revoked_at IS NULL
        JOIN oauth_clients c
          ON c.id = g.oauth_client_id AND c.disabled_at IS NULL
         AND c.kind = 'public' AND c.public_client_id = $2
        WHERE p.user_id = $1
          AND EXISTS (
              SELECT 1 FROM api_tokens t
              WHERE t.oauth_grant_id = g.id AND t.revoked_at IS NULL
          )
        ORDER BY p.registered_at, p.phone_id
        "#,
        user_id,
        app_client_id
    )
    .fetch_all(conn)
    .await
    .wrap_err("Failed to load phones")?
    .into_iter()
    .map(|row| {
        Ok(Phone {
            phone_id: row.phone_id,
            push_token: row.push_token,
            environment: AppleEnvironment::from_column(&row.environment)?,
            registered_at: row.registered_at,
            registration_version: row.registration_version,
        })
    })
    .collect()
}

/// A phone as it was when a message was recorded (or an admin test started).
/// It names the registration, never the push token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub phone_id: Uuid,
    pub registration_version: Uuid,
    pub environment: AppleEnvironment,
}

impl From<&Phone> for Target {
    fn from(phone: &Phone) -> Self {
        Self {
            phone_id: phone.phone_id,
            registration_version: phone.registration_version,
            environment: phone.environment,
        }
    }
}

/// May this target get the message now?
pub enum Eligibility {
    Send(Phone),
    /// Gone, moved, registered anew, or no longer signed in.
    NoPhone,
    OptedOut,
}

/// Look up a target's current address right before sending, in one statement:
/// the registration must be the same one, still signed in to the app, and the
/// player must want `kind` on their phone. `kind: None` skips the player's
/// switch, for the admin's explicit test.
pub async fn eligibility(
    conn: &mut PgConnection,
    user_id: Uuid,
    target: Target,
    app_client_id: Option<&str>,
    kind: Option<NotificationKind>,
) -> cja::Result<Eligibility> {
    let row = sqlx::query!(
        r#"
        SELECT p.push_token, p.registered_at,
               COALESCE((
                   SELECT np.enabled FROM notification_preferences np
                   WHERE np.user_id = p.user_id AND np.kind = $6 AND np.channel = $7
               ), $8) AS "enabled!"
        FROM phones p
        JOIN oauth_grants g
          ON g.id = p.oauth_grant_id AND g.user_id = p.user_id AND g.revoked_at IS NULL
        JOIN oauth_clients c
          ON c.id = g.oauth_client_id AND c.disabled_at IS NULL
         AND c.kind = 'public' AND c.public_client_id = $5
        WHERE p.user_id = $1 AND p.phone_id = $2
          AND p.registration_version = $3 AND p.environment = $4
          AND EXISTS (
              SELECT 1 FROM api_tokens t
              WHERE t.oauth_grant_id = g.id AND t.revoked_at IS NULL
          )
        "#,
        user_id,
        target.phone_id,
        target.registration_version,
        target.environment.key(),
        app_client_id,
        kind.map(NotificationKind::key),
        NotificationChannel::Phone.key(),
        kind.is_none_or(|kind| kind.default_enabled(NotificationChannel::Phone))
    )
    .fetch_optional(conn)
    .await
    .wrap_err("Failed to check the phone before sending")?;
    Ok(match row {
        None => Eligibility::NoPhone,
        Some(row) if !row.enabled => Eligibility::OptedOut,
        Some(row) => Eligibility::Send(Phone {
            phone_id: target.phone_id,
            push_token: row.push_token,
            environment: target.environment,
            registered_at: row.registered_at,
            registration_version: target.registration_version,
        }),
    })
}

/// Remove a phone whose push token Apple called dead. If it registered again
/// while Apple was answering, it stays.
pub async fn remove_dead(conn: &mut PgConnection, phone: &Phone) -> cja::Result<()> {
    sqlx::query!(
        "DELETE FROM phones
         WHERE phone_id = $1 AND registered_at = $2 AND registration_version = $3",
        phone.phone_id,
        phone.registered_at,
        phone.registration_version
    )
    .execute(conn)
    .await
    .wrap_err("Failed to remove a dead phone")?;
    Ok(())
}

/// Freeze a notification's recipients: only these registrations can ever get
/// it, also on a retry.
pub async fn freeze_targets(
    conn: &mut PgConnection,
    notification_id: Uuid,
    user_id: Uuid,
) -> cja::Result<()> {
    sqlx::query!(
        "INSERT INTO notification_push_deliveries
             (notification_id, phone_id, registration_version, environment)
         SELECT $1, phone_id, registration_version, environment
         FROM phones WHERE user_id = $2",
        notification_id,
        user_id
    )
    .execute(conn)
    .await
    .wrap_err("Failed to record phone message recipients")?;
    Ok(())
}

/// The recipients that have no outcome yet.
pub async fn pending_targets(
    conn: &mut PgConnection,
    notification_id: Uuid,
) -> cja::Result<Vec<Target>> {
    sqlx::query!(
        "SELECT phone_id, registration_version, environment
         FROM notification_push_deliveries
         WHERE notification_id = $1 AND outcome IS NULL
         ORDER BY phone_id",
        notification_id
    )
    .fetch_all(conn)
    .await
    .wrap_err("Failed to load phone message recipients")?
    .into_iter()
    .map(|row| {
        Ok(Target {
            phone_id: row.phone_id,
            registration_version: row.registration_version,
            environment: AppleEnvironment::from_column(&row.environment)?,
        })
    })
    .collect()
}

/// Which of `phone_ids` already accepted a newer message for the same player
/// and lock-screen slot. Uses `notification_push_accepted_phone_idx`.
pub async fn phones_with_newer_message(
    conn: &mut PgConnection,
    notification_id: Uuid,
    phone_ids: &[Uuid],
) -> cja::Result<Vec<Uuid>> {
    sqlx::query_scalar!(
        "SELECT DISTINCT d.phone_id
         FROM notification_push_deliveries d
         JOIN notification_pushes newer_push ON newer_push.notification_id = d.notification_id
         JOIN notifications newer ON newer.notification_id = d.notification_id
         JOIN notifications old ON old.notification_id = $1
         JOIN notification_pushes old_push ON old_push.notification_id = old.notification_id
         WHERE d.phone_id = ANY($2::uuid[]) AND d.outcome = 'accepted'
           AND newer.user_id = old.user_id AND newer_push.collapse_id = old_push.collapse_id
           AND (newer.created_at, newer.notification_id) > (old.created_at, old.notification_id)",
        notification_id,
        phone_ids
    )
    .fetch_all(conn)
    .await
    .wrap_err("Failed to look for newer phone messages")
}

/// How one phone's delivery ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    NoPhone,
    TransportDisabled,
    OptedOut,
    Accepted,
    DeadToken,
    Rejected,
    Expired,
    Superseded,
    Failed,
}

impl DeliveryOutcome {
    pub fn key(self) -> &'static str {
        match self {
            Self::NoPhone => "no_phone",
            Self::TransportDisabled => "transport_disabled",
            Self::OptedOut => "opted_out",
            Self::Accepted => "accepted",
            Self::DeadToken => "dead_token",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Superseded => "superseded",
            Self::Failed => "failed",
        }
    }
}

/// Record how one phone's delivery ended. The first outcome stays.
pub async fn finish_delivery(
    conn: &mut PgConnection,
    notification_id: Uuid,
    phone_id: Uuid,
    outcome: DeliveryOutcome,
    status: Option<u16>,
    reason: Option<&str>,
) -> cja::Result<()> {
    sqlx::query!(
        "UPDATE notification_push_deliveries
         SET outcome = $3, status = $4, reason = $5, finished_at = clock_timestamp()
         WHERE notification_id = $1 AND phone_id = $2 AND outcome IS NULL",
        notification_id,
        phone_id,
        outcome.key(),
        status.map(i32::from),
        reason
    )
    .execute(conn)
    .await
    .wrap_err("Failed to record a phone delivery")?;
    Ok(())
}

/// End every delivery of a notification that has no outcome yet.
pub async fn finish_pending(
    conn: &mut PgConnection,
    notification_id: Uuid,
    outcome: DeliveryOutcome,
) -> cja::Result<()> {
    sqlx::query!(
        "UPDATE notification_push_deliveries
         SET outcome = $2, finished_at = clock_timestamp()
         WHERE notification_id = $1 AND outcome IS NULL",
        notification_id,
        outcome.key()
    )
    .execute(conn)
    .await
    .wrap_err("Failed to end the pending phone deliveries")?;
    Ok(())
}

/// Give the message its overall outcome from its deliveries: the first one
/// present in the order below. Errors while a delivery is still pending.
pub async fn finish_push(
    conn: &mut PgConnection,
    notification_id: Uuid,
) -> cja::Result<&'static str> {
    let outcomes = sqlx::query_scalar!(
        "SELECT outcome FROM notification_push_deliveries WHERE notification_id = $1",
        notification_id
    )
    .fetch_all(&mut *conn)
    .await
    .wrap_err("Failed to load phone deliveries")?
    .into_iter()
    .collect::<Option<Vec<String>>>()
    .ok_or_else(|| eyre!("A phone delivery is still pending"))?;
    let overall = overall_outcome(&outcomes);
    sqlx::query!(
        "UPDATE notification_pushes SET outcome = $2, finished_at = clock_timestamp()
         WHERE notification_id = $1 AND outcome IS NULL",
        notification_id,
        overall
    )
    .execute(conn)
    .await
    .wrap_err("Failed to record the phone message outcome")?;
    Ok(overall)
}

fn overall_outcome(deliveries: &[String]) -> &'static str {
    use DeliveryOutcome::{
        Accepted, DeadToken, Expired, Failed, OptedOut, Rejected, Superseded, TransportDisabled,
    };
    let any = |outcomes: &[DeliveryOutcome]| {
        deliveries
            .iter()
            .any(|delivery| outcomes.iter().any(|outcome| outcome.key() == delivery))
    };
    if any(&[Accepted]) {
        return "sent";
    }
    if any(&[Failed, DeadToken, Rejected]) {
        return "failed";
    }
    [Expired, Superseded, OptedOut, TransportDisabled]
        .into_iter()
        .find(|outcome| any(&[*outcome]))
        .map_or("no_phone", DeliveryOutcome::key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_tokens_are_normalized_hex() {
        let normalize = normalize_push_token;
        assert_eq!(
            normalize(&format!("  {}\n", "Ab".repeat(16))),
            Some("ab".repeat(16))
        );
        // Both limits, one step inside and outside.
        assert_eq!(normalize(&"a".repeat(30)), None);
        assert_eq!(normalize(&"a".repeat(32)), Some("a".repeat(32)));
        assert_eq!(normalize(&"a".repeat(33)), None);
        assert_eq!(normalize(&"a".repeat(512)), Some("a".repeat(512)));
        assert_eq!(normalize(&"a".repeat(514)), None);
        for bad in ["", "../../secret", &"g".repeat(64), &"é".repeat(32)] {
            assert_eq!(normalize(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn overall_outcome_takes_the_first_present() {
        let overall = |outcomes: &[&str]| {
            overall_outcome(
                &outcomes
                    .iter()
                    .map(|outcome| (*outcome).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(overall(&[]), "no_phone");
        // Dropping the strongest outcome each time reveals the next one.
        let ranked = [
            ("accepted", "sent"),
            ("failed", "failed"),
            ("dead_token", "failed"),
            ("rejected", "failed"),
            ("expired", "expired"),
            ("superseded", "superseded"),
            ("opted_out", "opted_out"),
            ("transport_disabled", "transport_disabled"),
            ("no_phone", "no_phone"),
        ];
        for first in 0..ranked.len() {
            let mut rest: Vec<&str> = ranked[first..].iter().map(|(key, _)| *key).collect();
            rest.reverse();
            assert_eq!(overall(&rest), ranked[first].1, "{rest:?}");
        }
    }
}

/// Real sign-ins to the app, for tests that need phones.
#[cfg(test)]
pub(crate) mod test_support {
    use std::{sync::Arc, time::Duration};

    use super::*;
    use crate::models::{
        api_token::{Permission, SnakeAccess},
        oauth::{
            self, CreateOauthClientInput, NATIVE_REDIRECT_URI, NewAuthorizationCode, OauthClient,
            OauthClientKind,
        },
    };
    use crate::state::AppState;

    const VERIFIER: &str = "a-code-verifier-that-is-long-enough-for-pkce-123";

    /// A distinct push token per `n`.
    pub(crate) fn push_token(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    /// A public (native app) client.
    pub(crate) async fn public_client(db: &PgPool, name: &str) -> OauthClient {
        oauth::create_client(
            db,
            CreateOauthClientInput {
                name: name.to_owned(),
                logo_url: None,
                homepage_url: None,
                onboarding_url: None,
                description: None,
                kind: OauthClientKind::Public,
                redirect_uris: vec![NATIVE_REDIRECT_URI.to_owned()],
                hosting_domains: Vec::new(),
            },
        )
        .await
        .unwrap()
        .client
    }

    /// Create the Battlesnake app's client and configure `state` with it.
    pub(crate) async fn configure_app(state: &mut AppState) -> OauthClient {
        let client = public_client(&state.db, "Battlesnake").await;
        Arc::make_mut(&mut state.config).app_oauth_client_id =
            Some(client.public_client_id.clone());
        client
    }

    pub(crate) struct SignIn {
        pub grant_id: Uuid,
        pub token_id: Uuid,
        pub secret: String,
        pub code: String,
    }

    /// Sign in through the authorization-code flow. Like in production, this
    /// ends the user's previous sign-in to the same client.
    pub(crate) async fn sign_in(db: &PgPool, client: &OauthClient, user_id: Uuid) -> SignIn {
        let code = oauth::create_authorization_code(
            db,
            NewAuthorizationCode {
                client_db_id: client.id,
                user_id,
                redirect_uri: NATIVE_REDIRECT_URI,
                code_challenge: &oauth::pkce_s256(VERIFIER),
                permissions: &[Permission::ProfileRead],
                snake_access: SnakeAccess::All,
                snake_ids: &[],
            },
        )
        .await
        .unwrap();
        let Ok(exchanged) =
            oauth::exchange_authorization_code(db, client, &code, NATIVE_REDIRECT_URI, VERIFIER)
                .await
                .unwrap()
        else {
            panic!("the code exchange was refused");
        };
        let grant_id =
            sqlx::query_scalar::<_, Uuid>("SELECT oauth_grant_id FROM api_tokens WHERE id = $1")
                .bind(exchanged.token.id)
                .fetch_one(db)
                .await
                .unwrap();
        SignIn {
            grant_id,
            token_id: exchanged.token.id,
            secret: exchanged.secret,
            code,
        }
    }

    /// Register a phone and return its id.
    pub(crate) async fn add_phone(
        db: &PgPool,
        grant_id: Uuid,
        push_token: &str,
        environment: AppleEnvironment,
    ) -> Uuid {
        match register(db, grant_id, push_token, environment)
            .await
            .unwrap()
        {
            Registration::Registered(phone_id) => phone_id,
            other => panic!("not registered: {other:?}"),
        }
    }

    pub(crate) async fn phone_exists(db: &PgPool, phone_id: Uuid) -> bool {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM phones WHERE phone_id = $1)")
            .bind(phone_id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    /// Wait until some statement in this database waits for a lock on `table`.
    pub(crate) async fn wait_for_blocked(db: &PgPool, table: &str) -> cja::Result<()> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let blocked = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(
                         SELECT 1 FROM pg_locks
                         WHERE NOT granted AND relation = to_regclass($1)
                           AND database = (SELECT oid FROM pg_database
                                           WHERE datname = current_database())
                     )",
                )
                .bind(table)
                .fetch_one(db)
                .await?;
                if blocked {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .wrap_err("Nothing waited for the table")?
    }
}
