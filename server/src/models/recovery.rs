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
use std::collections::HashMap;
use uuid::Uuid;

/// How long a recovery link stays valid. Short on purpose: the owner is
/// sitting at the login page when it's sent.
pub const RECOVERY_TOKEN_TTL_MINUTES: i64 = 15;
/// The restricted recovery session window (a superset of the token TTL so
/// the WebAuthn ceremony has room after the link is redeemed).
pub const RECOVERY_SESSION_MINUTES: i64 = 30;
/// Recovery link requests per IP per hour.
pub const MAX_RECOVERY_PER_IP_PER_HOUR: i64 = 10;
/// Recovery link requests per account per hour. The key-independent bound:
/// on the attacker-controlled XFF path this is the limit that actually
/// holds.
pub const MAX_RECOVERY_PER_ACCOUNT_PER_HOUR: i64 = 5;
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
/// hence the passkey predicate.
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

/// Counts of recovery requests in the trailing hour: the per-IP bucket and
/// the per-account buckets for the accounts THIS request resolved to
/// (absent = zero), each including the just-recorded rows.
#[derive(Debug, Default)]
pub struct RecoveryAttemptCounts {
    pub by_ip: i64,
    /// Per-account counts for the accounts THIS request resolved to
    /// (absent = zero). Keyed by user_id.
    pub by_user: HashMap<Uuid, i64>,
}

/// Record one recovery request, then count both windows — including the
/// just-recorded rows, so callers reject when a count is strictly greater
/// than the limit. Record-before-check (rejected requests still count)
/// makes the limits race-safe; a hammering request never earns extra
/// links.
///
/// Charging shape: ONE row carrying the ip_hash (NULL `user_id`) per
/// REQUEST — the request is charged once against the per-IP cap however
/// many accounts it resolved to — plus ONE row (NULL `ip_hash`,
/// `user_id`) per resolved account. A NULL ip (no XFF) records no ip row
/// and never matches `by_ip`; an identifier that resolves to nothing
/// records only the ip row. The typed identifier is never persisted.
pub async fn record_and_count_recovery_attempts(
    pool: &sqlx::PgPool,
    ip: Option<&str>,
    targets: &[RecoveryTarget],
) -> cja::Result<RecoveryAttemptCounts> {
    let ip_hash = ip.map(hash_ip);
    if ip_hash.is_some() {
        sqlx::query!(
            "INSERT INTO recovery_attempts (ip_hash, user_id) VALUES ($1, NULL)",
            ip_hash,
        )
        .execute(pool)
        .await
        .wrap_err("Failed to record recovery attempt")?;
    }
    for target in targets {
        sqlx::query!(
            "INSERT INTO recovery_attempts (ip_hash, user_id) VALUES (NULL, $1)",
            target.user_id,
        )
        .execute(pool)
        .await
        .wrap_err("Failed to record recovery attempt")?;
    }

    // NULL ip_hash never equals a non-null bind, so the by-IP count is 0
    // for NULL-ip requests without a special case.
    let by_ip = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "by_ip!" FROM recovery_attempts
           WHERE ip_hash = $1 AND attempted_at > NOW() - INTERVAL '1 hour'"#,
        ip_hash,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count recovery attempts by IP")?;

    let mut by_user = HashMap::new();
    if !targets.is_empty() {
        let ids: Vec<Uuid> = targets.iter().map(|t| t.user_id).collect();
        let rows = sqlx::query!(
            r#"SELECT user_id, COUNT(*) AS "count!" FROM recovery_attempts
               WHERE user_id = ANY($1) AND attempted_at > NOW() - INTERVAL '1 hour'
               GROUP BY user_id"#,
            &ids,
        )
        .fetch_all(pool)
        .await
        .wrap_err("Failed to count recovery attempts by account")?;
        for row in rows {
            if let Some(user_id) = row.user_id {
                by_user.insert(user_id, row.count);
            }
        }
    }

    Ok(RecoveryAttemptCounts { by_ip, by_user })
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
    let pending = PendingRecovery {
        user_id,
        username: username.to_string(),
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(RECOVERY_SESSION_MINUTES),
    };
    let value = serde_json::to_value(&pending).wrap_err("Failed to serialize pending recovery")?;
    sqlx::query!(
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
    match serde_json::from_value::<PendingRecovery>(value) {
        Ok(pending) if pending.expires_at > chrono::Utc::now() => Ok(Some(pending)),
        _ => {
            clear_pending_recovery(pool, session_id).await?;
            Ok(None)
        }
    }
}

/// Abandon recovery (the cancel button, or the flow's terminal pages).
pub async fn clear_pending_recovery(pool: &sqlx::PgPool, session_id: Uuid) -> cja::Result<()> {
    sqlx::query!(
        "UPDATE sessions SET pending_recovery = NULL WHERE session_id = $1",
        session_id,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to clear pending recovery")?;
    Ok(())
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

    #[sqlx::test(migrations = "../migrations")]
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

    #[sqlx::test(migrations = "../migrations")]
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

    #[sqlx::test(migrations = "../migrations")]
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

    #[sqlx::test(migrations = "../migrations")]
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

    #[sqlx::test(migrations = "../migrations")]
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

    #[sqlx::test(migrations = "../migrations")]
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
        let mut ids: Vec<Uuid> = targets.iter().map(|t| t.user_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![a, b], "fan-out, not None");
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

    async fn attempt_row_counts(pool: &PgPool) -> cja::Result<(i64, i64)> {
        let ip_rows: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM recovery_attempts WHERE ip_hash IS NOT NULL"#
        )
        .fetch_one(pool)
        .await?;
        let user_rows: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM recovery_attempts WHERE user_id IS NOT NULL"#
        )
        .fetch_one(pool)
        .await?;
        Ok((ip_rows, user_rows))
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn attempts_charge_the_ip_once_per_request(pool: PgPool) -> cja::Result<()> {
        let a = recoverable_user(&pool, "charge-a", "charge-a@example.com").await?;
        let b = recoverable_user(&pool, "charge-b", "charge-b@example.com").await?;

        // One request, one target + ip.
        let targets = find_recovery_targets(&pool, "charge-a").await?;
        let counts =
            record_and_count_recovery_attempts(&pool, Some("203.0.113.10"), &targets).await?;
        assert_eq!(counts.by_ip, 1);
        assert_eq!(counts.by_user.get(&a).copied(), Some(1));
        assert_eq!(counts.by_user.len(), 1);

        // One request resolving to TWO accounts: by_ip charged ONCE.
        let shared_targets = vec![
            RecoveryTarget {
                user_id: a,
                username: "charge-a".into(),
                verified_email: "charge-a@example.com".into(),
            },
            RecoveryTarget {
                user_id: b,
                username: "charge-b".into(),
                verified_email: "charge-b@example.com".into(),
            },
        ];
        let counts =
            record_and_count_recovery_attempts(&pool, Some("203.0.113.10"), &shared_targets)
                .await?;
        assert_eq!(counts.by_ip, 2, "request count climbs, not 2x per request");
        assert_eq!(counts.by_user.get(&a).copied(), Some(2));
        assert_eq!(counts.by_user.get(&b).copied(), Some(1));
        // Exactly TWO rows carry ip_hash (one per request) and TWO+1 rows
        // carry user_id (one per resolved account).
        assert_eq!(attempt_row_counts(&pool).await?, (2, 3));

        // NULL ip: no ip row, by_ip stays 0, by_user still counts.
        let targets = find_recovery_targets(&pool, "charge-a").await?;
        let counts = record_and_count_recovery_attempts(&pool, None, &targets).await?;
        assert_eq!(counts.by_ip, 0);
        assert_eq!(counts.by_user.get(&a).copied(), Some(3));
        assert_eq!(attempt_row_counts(&pool).await?, (2, 4));

        // An identifier that resolves to nothing: only the ip row.
        let counts = record_and_count_recovery_attempts(&pool, Some("203.0.113.10"), &[]).await?;
        assert_eq!(counts.by_ip, 3);
        assert!(counts.by_user.is_empty());
        assert_eq!(attempt_row_counts(&pool).await?, (3, 4));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn attempts_isolate_by_ip_and_slide_the_window(pool: PgPool) -> cja::Result<()> {
        let a = recoverable_user(&pool, "slide-a", "slide-a@example.com").await?;

        // Distinct ips, same resolved user: by_user accumulates, by_ip
        // stays isolated.
        let targets = find_recovery_targets(&pool, "slide-a").await?;
        for (round, ip) in ["198.51.100.1", "198.51.100.2", "198.51.100.3"]
            .into_iter()
            .enumerate()
        {
            let counts = record_and_count_recovery_attempts(&pool, Some(ip), &targets).await?;
            assert_eq!(counts.by_ip, 1, "per-IP bucket isolated");
            assert_eq!(counts.by_user.get(&a).copied(), Some(round as i64 + 1));
        }

        // Backdated rows slide out: the first two rounds' by-user rows
        // (2 hours old) stop counting while the newest still counts
        // (drive expiry with data, never sleeps).
        sqlx::query!(
            "UPDATE recovery_attempts SET attempted_at = NOW() - INTERVAL '2 hours'
             WHERE recovery_attempt_id IN (
                 SELECT recovery_attempt_id FROM recovery_attempts
                 WHERE user_id = $1 AND ip_hash IS NULL
                 ORDER BY attempted_at
                 LIMIT 2
             )",
            a,
        )
        .execute(&pool)
        .await?;
        let counts = record_and_count_recovery_attempts(&pool, None, &targets).await?;
        assert_eq!(counts.by_user.get(&a).copied(), Some(2));

        // A NULL-user row never matches the by-user bucket; a NULL-ip row
        // never matches the by-IP bucket (bound NULL never equals).
        sqlx::query!("INSERT INTO recovery_attempts (ip_hash, user_id) VALUES (NULL, NULL)")
            .execute(&pool)
            .await?;
        // A backdated ip row slides out of the by-IP window (seeded with
        // the module's own digest so the salt policy is pinned).
        sqlx::query!(
            "INSERT INTO recovery_attempts (ip_hash, attempted_at)
             VALUES ($1, NOW() - INTERVAL '2 hours')",
            hash_ip("198.51.100.9"),
        )
        .execute(&pool)
        .await?;
        let counts =
            record_and_count_recovery_attempts(&pool, Some("198.51.100.9"), &targets).await?;
        assert_eq!(counts.by_ip, 1, "the backdated ip row slid out");
        assert_eq!(counts.by_user.get(&a).copied(), Some(3));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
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

    #[sqlx::test(migrations = "../migrations")]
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
}
