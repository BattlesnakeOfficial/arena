//! Passkey account recovery (DEV-2853): the "Lost your passkey?" flow's
//! magic-link tokens, rate-limit bookkeeping, and restricted-session state.
//!
//! Same secret handling as [`crate::models::claim_email_token`]: a 32-byte
//! random secret goes into the email link, only its SHA-256 lands in the
//! database. Consumption is a compare-and-set on `used_at`, so a link works
//! exactly once. One addition over a bare token table: redeeming any token
//! retires every other outstanding token for the same account
//! ([`invalidate_outstanding_tokens`]) — at most one recovery session can
//! ever be started from one email wave per account.
//!
//! Recovery is scoped to accounts that already have a passkey — a verified
//! email alone never becomes a takeover credential; GitHub-only users
//! recover via GitHub.

use color_eyre::eyre::Context as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

/// How long a recovery link stays valid. Short on purpose: the owner is
/// sitting at the login page when it's sent.
pub const RECOVERY_TOKEN_TTL_MINUTES: i64 = 15;
/// The restricted recovery session window (a superset of the token TTL so
/// the WebAuthn ceremony has room after the link is redeemed).
pub const RECOVERY_SESSION_MINUTES: i64 = 30;
/// Recovery link requests per IP per hour. This trusts the LB only with
/// INGRESS_TRAFFIC_INTERNAL_LOAD_BALANCER (infrastructure
/// gcp/terraform/arena.tf, DEV-2910); the global cap backs it up if
/// widened ingress makes XFF attacker-controlled again.
pub const MAX_RECOVERY_PER_IP_PER_HOUR: i64 = 10;
/// At most one recovery email per account per this many minutes. Bounded
/// by `RECOVERY_TOKEN_TTL_MINUTES` by design: tokens are minted at
/// delivery (after the `sent` row) and live the TTL, so a spacing refusal
/// always means a still-live link is already in the owner's inbox — an
/// anonymous caller can't block the owner's recovery, only trigger links
/// that go to the owner. It also caps recovery mail at 4/hour/account,
/// under the mailer's per-recipient hourly limit.
pub const RECOVERY_RESEND_SPACING_MINUTES: i64 = 15;
// The lockout fix depends on this bound: a spacing refusal must always mean
// a still-live link is in the owner's inbox.
const _: () = assert!(
    RECOVERY_RESEND_SPACING_MINUTES <= RECOVERY_TOKEN_TTL_MINUTES,
    "recovery resend spacing must not exceed the recovery token TTL"
);
/// Salt for the persisted recovery-IP digest. Not a secret — a
/// discriminator that keeps the stored value from being a plain raw-IP
/// hash (matching arena's no-persisted-IPs policy: the row is a counting
/// key, pruned at 24h, never reversible to an address by table reads).
const IP_HASH_SALT: &[u8] = b"arena:recovery_attempts:ip";

fn generate_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub(crate) fn hash_secret(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// `hex(sha256(salt || ip))` — the stored form of a recovery-request IP.
/// Crate-visible so tests can compute digests.
pub(crate) fn hash_ip(ip: &str) -> String {
    let mut input = IP_HASH_SALT.to_vec();
    input.extend_from_slice(ip.as_bytes());
    hex::encode(Sha256::digest(&input))
}

/// Mint a recovery token for `user_id`; returns the raw secret for the
/// email link — it is never stored and can't be recovered later. Called
/// INSIDE `SendNotificationEmailJob`'s transaction (expiry counts from
/// delivery, and only after that job re-validated eligibility under the
/// users-row lock).
pub async fn create_token(connection: &mut PgConnection, user_id: Uuid) -> cja::Result<String> {
    let secret = generate_secret();

    sqlx::query!(
        r#"INSERT INTO recovery_tokens (token_hash, user_id, expires_at)
         VALUES ($1, $2, NOW() + make_interval(mins => $3))"#,
        hash_secret(&secret),
        user_id,
        RECOVERY_TOKEN_TTL_MINUTES as i32,
    )
    .execute(connection)
    .await
    .wrap_err("Failed to create recovery token")?;

    Ok(secret)
}

/// Redeem a token: compare-and-set `used_at` and return the account it
/// recovers. `None` when the token is unknown, expired, or already used —
/// the caller shows one uniform "invalid link" message for all three, so
/// the response doesn't reveal which check failed. Input guard first:
/// exactly 64 ASCII-hex characters (truncated prefixes are measured
/// scanner traffic, not a corner case).
pub async fn consume_token(
    connection: &mut PgConnection,
    secret: &str,
) -> cja::Result<Option<Uuid>> {
    if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let user_id = sqlx::query_scalar!(
        r#"UPDATE recovery_tokens
         SET used_at = NOW()
         WHERE token_hash = $1
           AND used_at IS NULL
           AND expires_at > NOW()
         RETURNING user_id"#,
        hash_secret(secret),
    )
    .fetch_optional(connection)
    .await
    .wrap_err("Failed to consume recovery token")?;

    Ok(user_id)
}

/// Retire every not-yet-used token for `user_id` (its account only — a
/// shared-email sibling account's tokens are untouched). Called in the same
/// transaction as a successful [`consume_token`] so at most one link per
/// account from any email wave can ever start a session.
pub async fn invalidate_outstanding_tokens(
    connection: &mut PgConnection,
    user_id: Uuid,
) -> cja::Result<()> {
    sqlx::query!(
        "UPDATE recovery_tokens SET used_at = NOW() WHERE user_id = $1 AND used_at IS NULL",
        user_id,
    )
    .execute(connection)
    .await
    .wrap_err("Failed to invalidate outstanding recovery tokens")?;
    Ok(())
}

/// An account a recovery identifier resolved to.
pub struct RecoveryTarget {
    pub user_id: Uuid,
    pub username: String,
    pub verified_email: String,
}

/// EVERY eligible account (verified email AND >= 1 passkey) matching the
/// username OR the verified email, case-insensitive. Usernames are unique
/// (`users_username_lower_unique`), so a username identifier returns 0..1
/// rows; an email identifier returns every account that confirmed it —
/// `users.notification_email` has no unique constraint, shared addresses
/// are a live prod shape, and each account gets its own email naming its
/// own username. A confirmed notification email must not become a takeover
/// credential for a GitHub-only account — those recover via GitHub —
/// hence the passkey predicate. Results are ordered by `user_id` so every
/// caller (the request handler locks each account's users row in sequence)
/// takes its locks in one deterministic order — no lock-order deadlock
/// between two concurrent fan-out requests.
pub async fn find_recovery_targets(
    pool: &sqlx::PgPool,
    identifier: &str,
) -> cja::Result<Vec<RecoveryTarget>> {
    let rows = sqlx::query!(
        r#"
        SELECT user_id, username, notification_email AS "verified_email!"
        FROM users
        WHERE notification_email IS NOT NULL
          AND EXISTS (
              SELECT 1 FROM passkey_credentials pc WHERE pc.user_id = users.user_id
          )
          AND (LOWER(username) = LOWER($1) OR LOWER(notification_email) = LOWER($1))
        ORDER BY user_id
        "#,
        identifier,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to find recovery targets")?;

    Ok(rows
        .into_iter()
        .map(|row| RecoveryTarget {
            user_id: row.user_id,
            username: row.username,
            verified_email: row.verified_email,
        })
        .collect())
}

/// Counts for one validated request, including the just-recorded row.
#[derive(Debug)]
pub struct RecoveryAttemptCounts {
    pub by_ip: i64,
    pub global: i64,
}

/// Record ONE `request` row for this validated POST — the per-IP charge;
/// `ip_hash` is the salted digest when a client IP is known and NULL
/// otherwise — then count `request` rows globally and for that IP in the
/// trailing hour, including this one, so callers reject when the count is strictly
/// greater than [`MAX_RECOVERY_PER_IP_PER_HOUR`]. Record-before-check
/// keeps the per-IP cap race-safe: a hammering IP never earns extra
/// requests, and refused requests still spend budget. A NULL ip records
/// the row (exactly one per validated POST) globally but never matches by IP —
/// a NULL bind never equals a stored hash. There is deliberately NO
/// per-account request budget: refused requests carry no per-account
/// state (that was the lockout bug), so per-account abuse control is the
/// [`sent_recently`] spacing rule on emails actually enqueued.
pub async fn record_and_count_requests(
    pool: &sqlx::PgPool,
    ip: Option<&str>,
) -> cja::Result<RecoveryAttemptCounts> {
    let ip_hash = ip.map(hash_ip);
    sqlx::query!(
        "INSERT INTO recovery_attempts (kind, ip_hash, user_id) VALUES ('request', $1, NULL)",
        ip_hash,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to record recovery request")?;

    // NULL ip_hash never equals a non-null bind, so a NULL-ip request
    // counts 0 without a special case.
    let by_ip = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_attempts
           WHERE kind = 'request' AND ip_hash = $1
             AND attempted_at > NOW() - INTERVAL '1 hour'"#,
        ip_hash,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count recovery requests by IP")?;

    let global = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "global!" FROM recovery_attempts
           WHERE kind = 'request' AND attempted_at > NOW() - INTERVAL '1 hour'"#,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count global recovery requests")?;

    Ok(RecoveryAttemptCounts { by_ip, global })
}

/// Whether a recovery email was enqueued for `user_id` within the resend
/// spacing window ([`RECOVERY_RESEND_SPACING_MINUTES`]). Runs on the
/// caller's transaction, under the users-row lock, together with
/// [`record_sent`] and the enqueue — a rollback charges nothing, and a
/// spacing refusal writes nothing against the account.
pub async fn sent_recently(connection: &mut PgConnection, user_id: Uuid) -> cja::Result<bool> {
    let recent = sqlx::query_scalar!(
        r#"SELECT EXISTS(
               SELECT 1 FROM recovery_attempts
               WHERE kind = 'sent' AND user_id = $1
                 AND attempted_at > NOW() - make_interval(mins => $2)
           ) AS "recent!""#,
        user_id,
        RECOVERY_RESEND_SPACING_MINUTES as i32,
    )
    .fetch_one(connection)
    .await
    .wrap_err("Failed to check recovery resend spacing")?;
    Ok(recent)
}

/// Record the `sent` row for `user_id` — the spacing clock's tick. Same
/// transaction as the [`sent_recently`] check and the enqueue it gates.
pub async fn record_sent(connection: &mut PgConnection, user_id: Uuid) -> cja::Result<()> {
    sqlx::query!(
        "INSERT INTO recovery_attempts (kind, ip_hash, user_id) VALUES ('sent', NULL, $1)",
        user_id,
    )
    .execute(connection)
    .await
    .wrap_err("Failed to record recovery send")?;
    Ok(())
}

/// The restricted recovery session state (DEV-2853): stashed on the
/// session row between the link's redemption and the new passkey's
/// enrollment. Same home as `pending_github_signup` — ceremony state, not
/// account state. The restriction is by construction: `user_id` on the
/// session row stays NULL, so every existing route sees an anonymous
/// session; only the `/recover/passkey*` routes read this column.
/// `rotate_session` never carries it (completing recovery rotates into a
/// normal session) and logout clears it (see
/// `disassociate_user_from_session`).
#[derive(Debug, Serialize, Deserialize)]
pub struct PendingRecovery {
    #[serde(default)]
    pub grant_id: Option<Uuid>,
    pub user_id: Uuid,
    /// Display only, avoids a lookup on the page.
    pub username: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// Enter recovery mode: stash the state, drop ceremony leftovers that
/// could hijack the eventual login, and truncate the row to the recovery
/// window. Runs on the caller's transaction (`start_recovery` keeps the
/// redemption and this stash atomic — a failure rolls the whole redeem
/// back so the link survives).
pub async fn set_pending_recovery(
    connection: &mut sqlx::PgConnection,
    session_id: Uuid,
    user_id: Uuid,
    username: &str,
) -> cja::Result<()> {
    if sqlx::query(
        "SELECT 1 FROM sessions WHERE session_id=$1 AND user_id IS NULL FOR NO KEY UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *connection)
    .await?
    .is_none()
    {
        return Err(color_eyre::eyre::eyre!("Recovery session unavailable"));
    }
    let pending = PendingRecovery {
        grant_id: Some(Uuid::new_v4()),
        user_id,
        username: username.to_string(),
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(RECOVERY_SESSION_MINUTES),
    };
    let value = serde_json::to_value(&pending).wrap_err("Failed to serialize pending recovery")?;
    let updated = sqlx::query!(
        r#"
        UPDATE sessions
        SET pending_recovery = $2,
            post_login_redirect = NULL,
            pending_github_signup = NULL,
            expires_at = NOW() + make_interval(mins => $3)
        WHERE session_id = $1
        "#,
        session_id,
        value,
        RECOVERY_SESSION_MINUTES as i32,
    )
    .execute(&mut *connection)
    .await
    .wrap_err("Failed to set pending recovery")?;
    if updated.rows_affected() != 1 {
        return Err(color_eyre::eyre::eyre!("Recovery session disappeared"));
    }
    invalidate(connection, session_id).await?;
    Ok(())
}

/// Read without consuming; `None` when unset, corrupt JSON, or expired. An
/// expired-but-present value is lazily cleared (set NULL).
pub async fn pending_recovery(
    pool: &sqlx::PgPool,
    session_id: Uuid,
) -> cja::Result<Option<PendingRecovery>> {
    let row = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        session_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch pending recovery")?;
    let Some(value) = row.flatten() else {
        return Ok(None);
    };
    match serde_json::from_value::<PendingRecovery>(value.clone()) {
        Ok(pending) if pending.expires_at > chrono::Utc::now() => Ok(Some(pending)),
        _ => {
            clear_observed(pool, session_id, Some(value)).await?;
            Ok(None)
        }
    }
}

/// Abandon recovery (the cancel button, or the flow's terminal pages).
pub async fn clear_pending_recovery(pool: &sqlx::PgPool, session_id: Uuid) -> cja::Result<()> {
    clear_observed(pool, session_id, None).await
}

async fn invalidate(conn: &mut sqlx::PgConnection, id: Uuid) -> cja::Result<()> {
    sqlx::query("DELETE FROM webauthn_challenges WHERE session_id=$1 AND kind='registration' AND user_id IS NOT NULL").bind(id).execute(conn).await?;
    Ok(())
}

async fn clear_observed(
    pool: &sqlx::PgPool,
    id: Uuid,
    observed: Option<serde_json::Value>,
) -> cja::Result<()> {
    let mut tx = pool.begin().await?;
    let current: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT pending_recovery
            FROM sessions
            WHERE session_id=$1
            AND user_id IS NULL
            AND pending_recovery IS NOT NULL
            FOR NO KEY UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_some() && (observed.is_none() || current == observed) {
        clear_locked(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn clear_locked(conn: &mut sqlx::PgConnection, id: Uuid) -> cja::Result<()> {
    sqlx::query("UPDATE sessions SET pending_recovery=NULL WHERE session_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    invalidate(conn, id).await
}

pub async fn lock_grant(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    grant: &PendingRecovery,
    starting: bool,
) -> cja::Result<bool> {
    let lock = if starting {
        "SELECT 1 FROM sessions WHERE session_id=$1 FOR NO KEY UPDATE"
    } else {
        "SELECT 1 FROM sessions WHERE session_id=$1 FOR UPDATE"
    };
    sqlx::query(lock)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    let current: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT pending_recovery
            FROM sessions
            WHERE session_id=$1
            AND user_id IS NULL
            AND expires_at>clock_timestamp()
            AND pending_recovery IS NOT NULL",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(current
        .and_then(|v| serde_json::from_value::<PendingRecovery>(v).ok())
        .is_some_and(|g| {
            g.user_id == grant.user_id
                && g.grant_id == grant.grant_id
                && g.expires_at == grant.expires_at
                && g.expires_at > chrono::Utc::now()
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::PgPool;

    async fn user(pool: &PgPool, name: &str) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
            name,
        )
        .fetch_one(pool)
        .await?)
    }

    async fn session(pool: &PgPool) -> cja::Result<Uuid> {
        Ok(crate::models::session::create_session(pool)
            .await?
            .session_id)
    }

    async fn passkey_row(pool: &PgPool, user_id: Uuid, credential_id: &str) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
             VALUES ($1, $2, $3, 'Key')",
            user_id,
            credential_id,
            serde_json::json!({}),
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// The standard recoverable-user seed: verified email + passkey.
    async fn recoverable_user(pool: &PgPool, name: &str, email: &str) -> cja::Result<Uuid> {
        let id = user(pool, name).await?;
        sqlx::query!(
            "UPDATE users SET notification_email = $2 WHERE user_id = $1",
            id,
            email,
        )
        .execute(pool)
        .await?;
        passkey_row(pool, id, &format!("cred-{name}")).await?;
        Ok(id)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn token_consumes_exactly_once(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, "token-roundtrip").await?;

        let secret = create_token(&mut *pool.acquire().await?, id).await?;
        // The raw secret never hits the DB.
        let stored: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens WHERE token_hash = $1"#,
            secret,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(stored, 0);

        assert_eq!(
            consume_token(&mut *pool.acquire().await?, &secret).await?,
            Some(id)
        );
        // Single-use: the CAS refuses a replay.
        assert_eq!(
            consume_token(&mut *pool.acquire().await?, &secret).await?,
            None
        );

        // Bogus / malformed secrets (truncated ~7-char scanner prefixes
        // are real traffic, not a corner case; non-ASCII; empty).
        for bad in [
            "not-a-real-token",
            &secret[..7],
            &"é".repeat(64),
            "",
            &"z".repeat(64),
        ] {
            assert_eq!(
                consume_token(&mut *pool.acquire().await?, bad).await?,
                None,
                "must refuse {bad:?}"
            );
        }

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn expired_tokens_are_rejected(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, "token-expiry").await?;
        let secret = create_token(&mut *pool.acquire().await?, id).await?;
        // Expiry is within 15 minutes of mint (read BEFORE backdating —
        // backdated rows have negative TTL by construction).
        let ttl: f64 = sqlx::query_scalar!(
            r#"SELECT EXTRACT(EPOCH FROM (expires_at - NOW()))::float8 AS "ttl!" FROM recovery_tokens"#
        )
        .fetch_one(&pool)
        .await?;
        assert!((0.0..=15.0 * 60.0).contains(&ttl), "{ttl}");
        sqlx::query!("UPDATE recovery_tokens SET expires_at = NOW() - INTERVAL '1 second'")
            .execute(&pool)
            .await?;
        assert_eq!(
            consume_token(&mut *pool.acquire().await?, &secret).await?,
            None
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn invalidate_outstanding_tokens_retires_only_that_account(
        pool: PgPool,
    ) -> cja::Result<()> {
        let a = user(&pool, "sibling-a").await?;
        let b = user(&pool, "sibling-b").await?;
        let first = create_token(&mut *pool.acquire().await?, a).await?;
        let second = create_token(&mut *pool.acquire().await?, a).await?;
        let other = create_token(&mut *pool.acquire().await?, b).await?;

        invalidate_outstanding_tokens(&mut *pool.acquire().await?, a).await?;

        let used: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens
               WHERE user_id = $1 AND used_at IS NOT NULL"#,
            a,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(used, 2, "both of A's tokens retired");
        // A fresh consume of the survivor is refused.
        assert_eq!(
            consume_token(&mut *pool.acquire().await?, &second).await?,
            None
        );
        assert_eq!(
            consume_token(&mut *pool.acquire().await?, &first).await?,
            None
        );
        // B's tokens are untouched.
        let b_used: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens
               WHERE user_id = $1 AND used_at IS NOT NULL"#,
            b,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(b_used, 0, "sibling account's tokens survive");
        assert_eq!(
            consume_token(&mut *pool.acquire().await?, &other).await?,
            Some(b)
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn find_recovery_targets_matches_username_and_email(pool: PgPool) -> cja::Result<()> {
        let a = recoverable_user(&pool, "alpha", "beta@example.com").await?;
        let b = user(&pool, "gamma").await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'delta@example.com' WHERE user_id = $1",
            b,
        )
        .execute(&pool)
        .await?;
        passkey_row(&pool, b, "cred-gamma").await?;

        // Exact username → that user only (namespace: a bare identifier
        // never matches an email).
        let ids = |targets: Vec<RecoveryTarget>| {
            let mut ids: Vec<Uuid> = targets.into_iter().map(|t| t.user_id).collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(find_recovery_targets(&pool, "alpha").await?), vec![a]);
        // Case-insensitive username.
        assert_eq!(ids(find_recovery_targets(&pool, "ALPHA").await?), vec![a]);
        // Email (case-insensitive) → that user only (namespace: an
        // @-containing identifier never matches a username).
        assert_eq!(
            ids(find_recovery_targets(&pool, "BETA@EXAMPLE.COM").await?),
            vec![a]
        );
        // Another user's username → that user only.
        assert_eq!(ids(find_recovery_targets(&pool, "gamma").await?), vec![b]);
        // Unknown identifier → empty.
        assert!(find_recovery_targets(&pool, "nobody").await?.is_empty());
        assert!(
            find_recovery_targets(&pool, "nobody@example.com")
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn find_recovery_targets_requires_email_and_passkey(pool: PgPool) -> cja::Result<()> {
        // Verified email but NO passkey row: the eligibility predicate —
        // GitHub-only accounts (or a user who revoked their last passkey)
        // recover via GitHub.
        let email_only = user(&pool, "email-only").await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'email-only@example.com' WHERE user_id = $1",
            email_only,
        )
        .execute(&pool)
        .await?;
        assert!(find_recovery_targets(&pool, "email-only").await?.is_empty());
        // Seeding the passkey flips it to eligible.
        passkey_row(&pool, email_only, "cred-flip").await?;
        assert_eq!(find_recovery_targets(&pool, "email-only").await?.len(), 1);

        // Passkey but no verified email: nothing to send a link to.
        let passkey_only = user(&pool, "passkey-only").await?;
        passkey_row(&pool, passkey_only, "cred-passkey-only").await?;
        assert!(
            find_recovery_targets(&pool, "passkey-only")
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn find_recovery_targets_fans_out_on_a_shared_email(pool: PgPool) -> cja::Result<()> {
        let a = recoverable_user(&pool, "shared-a", "shared@example.com").await?;
        let b = user(&pool, "shared-b").await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'shared@example.com' WHERE user_id = $1",
            b,
        )
        .execute(&pool)
        .await?;
        passkey_row(&pool, b, "cred-shared-b").await?;

        let targets = find_recovery_targets(&pool, "shared@example.com").await?;
        // The result order is deterministic (ORDER BY user_id — the
        // lock-order discipline the request handler relies on), so the
        // EXPECTED side is the one to sort: comparing a sorted actual
        // side against a creation-order literal fails ~half the time on
        // random v4 UUIDs.
        let mut expected = vec![a, b];
        expected.sort_unstable();
        let ids: Vec<Uuid> = targets.iter().map(|t| t.user_id).collect();
        assert_eq!(ids, expected, "fan-out, not None");
        // Each target carries its own username + the shared address.
        let usernames: Vec<&str> = targets.iter().map(|t| t.username.as_str()).collect();
        assert!(usernames.contains(&"shared-a"));
        assert!(usernames.contains(&"shared-b"));
        assert!(
            targets
                .iter()
                .all(|t| t.verified_email == "shared@example.com")
        );

        // A shared-email sibling with no passkey is skipped.
        let c = user(&pool, "shared-c").await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'shared@example.com' WHERE user_id = $1",
            c,
        )
        .execute(&pool)
        .await?;
        assert_eq!(
            find_recovery_targets(&pool, "SHARED@example.com")
                .await?
                .len(),
            2
        );
        Ok(())
    }

    async fn request_row_count(pool: &PgPool) -> cja::Result<i64> {
        let rows: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM recovery_attempts WHERE kind = 'request'"#,
        )
        .fetch_one(pool)
        .await?;
        Ok(rows)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn global_request_count_excludes_sent_rows_and_slides(pool: PgPool) -> cja::Result<()> {
        assert_eq!(
            record_and_count_requests(&pool, Some("203.0.113.1"))
                .await?
                .global,
            1
        );
        let counts = record_and_count_requests(&pool, Some("198.51.100.2")).await?;
        assert_eq!((counts.global, counts.by_ip), (2, 1));
        let user = recoverable_user(&pool, "global-sent", "global-sent@example.com").await?;
        let mut connection = pool.acquire().await?;
        record_sent(&mut connection, user).await?;
        drop(connection);
        sqlx::query("UPDATE recovery_attempts SET attempted_at = NOW() - INTERVAL '2 hours' WHERE ip_hash = $1")
            .bind(hash_ip("203.0.113.1")).execute(&pool).await?;
        let counts = record_and_count_requests(&pool, None).await?;
        assert_eq!((counts.global, counts.by_ip), (2, 0));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn requests_record_one_row_per_post_and_count_by_ip(pool: PgPool) -> cja::Result<()> {
        // One row per request, counted by IP — the request is the charge,
        // not the accounts it resolves to (there is no per-account request
        // budget: that was the lockout bug).
        assert_eq!(
            record_and_count_requests(&pool, Some("203.0.113.10"))
                .await?
                .by_ip,
            1
        );
        assert_eq!(
            record_and_count_requests(&pool, Some("203.0.113.10"))
                .await?
                .by_ip,
            2
        );
        // By-IP isolation.
        assert_eq!(
            record_and_count_requests(&pool, Some("198.51.100.1"))
                .await?
                .by_ip,
            1
        );
        // NULL ip: the row is still recorded (exactly one per validated
        // POST) but never matches the count — a NULL bind never equals a
        // stored hash.
        assert_eq!(record_and_count_requests(&pool, None).await?.by_ip, 0);
        assert_eq!(request_row_count(&pool).await?, 4);

        // 'sent' rows never count as requests.
        let a = recoverable_user(&pool, "sent-row-a", "sent-row-a@example.com").await?;
        let mut connection = pool.acquire().await?;
        record_sent(&mut connection, a).await?;
        drop(connection);
        assert_eq!(
            record_and_count_requests(&pool, Some("203.0.113.10"))
                .await?
                .by_ip,
            3
        );

        // Backdated request rows slide out of the window (drive expiry
        // with data, never sleeps).
        sqlx::query!(
            "UPDATE recovery_attempts SET attempted_at = NOW() - INTERVAL '2 hours'
             WHERE kind = 'request' AND ip_hash = $1",
            hash_ip("203.0.113.10"),
        )
        .execute(&pool)
        .await?;
        assert_eq!(
            record_and_count_requests(&pool, Some("203.0.113.10"))
                .await?
                .by_ip,
            1
        );
        // A NULL-ip request row (2 hours old) still never matches.
        assert_eq!(record_and_count_requests(&pool, None).await?.by_ip, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn sent_spacing_window_checks_and_slides_per_account(pool: PgPool) -> cja::Result<()> {
        let a = recoverable_user(&pool, "spacing-a", "spacing-a@example.com").await?;
        let b = recoverable_user(&pool, "spacing-b", "spacing-b@example.com").await?;
        let mut connection = pool.acquire().await?;

        // Empty clock: nothing sent recently.
        assert!(!sent_recently(&mut connection, a).await?);
        record_sent(&mut connection, a).await?;
        assert!(sent_recently(&mut connection, a).await?);
        // Per-account isolation: B's clock is untouched.
        assert!(!sent_recently(&mut connection, b).await?);

        // Backdate A's sent row past the spacing window: the clock slides
        // (drive expiry with data, never sleeps).
        sqlx::query!(
            "UPDATE recovery_attempts SET attempted_at = NOW() - make_interval(mins => $2)
             WHERE kind = 'sent' AND user_id = $1",
            a,
            (RECOVERY_RESEND_SPACING_MINUTES + 1) as i32,
        )
        .execute(&pool)
        .await?;
        assert!(!sent_recently(&mut connection, a).await?);

        // 'request' rows never tick the spacing clock.
        drop(connection);
        record_and_count_requests(&pool, Some("203.0.113.10")).await?;
        let mut connection = pool.acquire().await?;
        assert!(!sent_recently(&mut connection, a).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pending_recovery_round_trip_and_clearing(pool: PgPool) -> cja::Result<()> {
        let sid = session(&pool).await?;
        let id = user(&pool, "pending-user").await?;

        // Seed ceremony leftovers that entering recovery must drop.
        crate::models::session::set_post_login_redirect(&pool, sid, "/welcome-back".to_string())
            .await?;
        sqlx::query!(
            "UPDATE sessions SET pending_github_signup = '{\"github_id\":1}'::jsonb WHERE session_id = $1",
            sid,
        )
        .execute(&pool)
        .await?;

        assert!(pending_recovery(&pool, sid).await?.is_none());
        set_pending_recovery(&mut *pool.acquire().await?, sid, id, "pending-user").await?;

        // The row was truncated to the recovery window and the leftovers
        // dropped.
        let row = sqlx::query!(
            r#"SELECT pending_recovery AS "pending?",
                    post_login_redirect AS "redirect?",
                    pending_github_signup AS "github?",
                    EXTRACT(EPOCH FROM (expires_at - NOW()))::float8 AS "ttl!"
             FROM sessions WHERE session_id = $1"#,
            sid,
        )
        .fetch_one(&pool)
        .await?;
        assert!(row.pending.is_some());
        assert!(row.redirect.is_none());
        assert!(row.github.is_none());
        assert!(
            (0.0..=RECOVERY_SESSION_MINUTES as f64 * 60.0).contains(&row.ttl),
            "{}",
            row.ttl
        );

        let pending = pending_recovery(&pool, sid)
            .await?
            .expect("round trip returns the state");
        assert_eq!(pending.user_id, id);
        assert_eq!(pending.username, "pending-user");

        clear_pending_recovery(&pool, sid).await?;
        assert!(pending_recovery(&pool, sid).await?.is_none());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn expired_pending_recovery_is_lazily_cleared(pool: PgPool) -> cja::Result<()> {
        let sid = session(&pool).await?;
        let id = user(&pool, "expired-pending").await?;
        set_pending_recovery(&mut *pool.acquire().await?, sid, id, "expired-pending").await?;
        sqlx::query!(
            "UPDATE sessions SET pending_recovery =
                 jsonb_set(pending_recovery, '{expires_at}',
                           to_jsonb((NOW() - INTERVAL '1 minute')::timestamptz))
             WHERE session_id = $1",
            sid,
        )
        .execute(&pool)
        .await?;
        assert!(pending_recovery(&pool, sid).await?.is_none());
        let cleared: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM sessions
               WHERE session_id = $1 AND pending_recovery IS NULL"#,
            sid,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(cleared, 1, "expired state is lazily cleared");

        // Corrupt JSON reads as None (and is cleared too).
        set_pending_recovery(&mut *pool.acquire().await?, sid, id, "corrupt-pending").await?;
        sqlx::query!(
            "UPDATE sessions SET pending_recovery = '\"not-an-object\"'::jsonb WHERE session_id = $1",
            sid,
        )
        .execute(&pool)
        .await?;
        assert!(pending_recovery(&pool, sid).await?.is_none());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn stale_cleanup_preserves_replacement_and_legacy_grants_read(
        pool: PgPool,
    ) -> cja::Result<()> {
        let sid = session(&pool).await?;
        let owner = user(&pool, "grant-owner").await?;
        let old = serde_json::json!({"username":"grant-owner","user_id":owner,"expires_at":chrono::Utc::now()+chrono::Duration::minutes(1)});
        sqlx::query("UPDATE sessions SET pending_recovery=$2 WHERE session_id=$1")
            .bind(sid)
            .bind(&old)
            .execute(&pool)
            .await?;
        assert!(
            pending_recovery(&pool, sid)
                .await?
                .unwrap()
                .grant_id
                .is_none()
        );
        let mut tx = pool.begin().await?;
        set_pending_recovery(&mut tx, sid, owner, "grant-owner").await?;
        tx.commit().await?;
        clear_observed(&pool, sid, Some(old)).await?;
        assert!(
            pending_recovery(&pool, sid)
                .await?
                .unwrap()
                .grant_id
                .is_some()
        );
        Ok(())
    }
}
