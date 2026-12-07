//! Passkey login methods (DEV-2851): WebAuthn credentials owned by a user,
//! plus the server-side, single-use ceremony challenges that mint them and
//! sign in with them.
//!
//! A user's login methods are their `github_identities` row (0 or 1) and
//! their `passkey_credentials` rows (0+). A user always keeps at least one:
//! [`revoke`] refuses removing the last one under a users-row lock.

use color_eyre::eyre::Context as _;
use serde_json::Value;
use sqlx::{PgPool, Postgres};
use uuid::Uuid;
use webauthn_rs::prelude::Passkey;

/// WebAuthn challenge lifetime in seconds.
pub const CHALLENGE_TTL_SECS: f64 = 300.0;
/// Cap on exclude_credentials handed to registration (Chrome refuses
/// allow/exclude lists past 64 entries).
pub const EXCLUDE_CREDENTIALS_LIMIT: i64 = 20;
/// Max length of a user-chosen passkey name, in characters.
pub const MAX_PASSKEY_NAME_LEN: usize = 100;
/// The name a passkey gets when the user leaves it blank.
pub const DEFAULT_PASSKEY_NAME: &str = "Passkey";

#[derive(Debug, Clone)]
pub struct PasskeyCredential {
    pub passkey_id: Uuid,
    pub user_id: Uuid,
    pub credential_id: String,
    /// Serialized Passkey; decode with [`PasskeyCredential::passkey`].
    pub passkey: Value,
    pub name: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub last_used_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl PasskeyCredential {
    /// Decode the stored unit. Errors on corrupt JSON (a 500, not a 401).
    pub fn passkey(&self) -> cja::Result<Passkey> {
        serde_json::from_value(self.passkey.clone()).wrap_err_with(|| {
            format!(
                "Failed to decode stored passkey {} for user {}",
                self.passkey_id, self.user_id
            )
        })
    }
}

/// Shared name rule for add + rename (route handlers call this — never
/// hand-roll a second rule): trims; empty becomes "Passkey"; longer than
/// [`MAX_PASSKEY_NAME_LEN`] characters (post-trim) is rejected with the
/// message string the handler flashes.
pub(crate) fn normalize_passkey_name(input: &str) -> Result<String, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_PASSKEY_NAME.to_string());
    }
    if trimmed.chars().count() > MAX_PASSKEY_NAME_LEN {
        return Err("Passkey names can be at most 100 characters.");
    }
    Ok(trimmed.to_string())
}

pub struct ConsumedChallenge {
    pub state: String,
    pub is_cli_auth: bool,
}

/// A logged-out registration ceremony whose user row doesn't exist yet
/// (native signup, DEV-2852): the handle the user WILL get plus the form
/// state, stored as the `state` JSON of a `webauthn_challenges` row with
/// `kind='registration'`, `user_id IS NULL`. The NULL/non-NULL `user_id`
/// split keeps the signup consume path and the logged-in registration
/// consume path disjoint.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct SignupChallenge {
    /// The `Uuid::new_v4()` generated at start and inserted as
    /// `users.user_id` at finish — the handle baked into the credential
    /// matches the row's PK, exactly what `passkey_auth.rs::finish`
    /// checks at login.
    pub user_handle: Uuid,
    pub username: String,
    pub email: String,
    pub registration: webauthn_rs::prelude::PasskeyRegistration,
}

/// Replace any in-flight challenge with a SIGNUP registration challenge
/// (`user_id NULL`, so the logged-in consume path never sees it).
pub async fn store_signup_challenge(
    pool: &PgPool,
    session_id: Uuid,
    challenge: &SignupChallenge,
) -> cja::Result<()> {
    let state =
        serde_json::to_string(challenge).wrap_err("Failed to serialize signup challenge")?;
    sqlx::query!(
        r#"
        INSERT INTO webauthn_challenges (session_id, user_id, state, kind, is_cli_auth, expires_at)
        VALUES ($1, NULL, $2, 'registration', FALSE, NOW() + make_interval(secs => $3))
        ON CONFLICT (session_id) DO UPDATE
          SET state = EXCLUDED.state, kind = EXCLUDED.kind,
              is_cli_auth = FALSE, user_id = NULL,
              expires_at = EXCLUDED.expires_at, created_at = NOW()
        "#,
        session_id,
        state,
        CHALLENGE_TTL_SECS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to store signup WebAuthn challenge")?;
    Ok(())
}

/// Atomically consume (single use) a signup challenge — only a
/// `kind='registration'` row whose `user_id IS NULL` and which hasn't
/// expired. `None` = absent, expired, wrong kind, a logged-in
/// registration, or already consumed. Corrupt JSON is a 500 (`wrap_err`),
/// not a silent `None`.
pub async fn consume_signup_challenge(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<SignupChallenge>> {
    let row = sqlx::query_scalar!(
        r#"
        DELETE FROM webauthn_challenges
        WHERE session_id = $1 AND kind = 'registration' AND user_id IS NULL AND expires_at > NOW()
        RETURNING state
        "#,
        session_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to consume signup WebAuthn challenge")?;
    row.map(|state| {
        serde_json::from_str(&state)
            .wrap_err_with(|| format!("Corrupt signup challenge for session {session_id}"))
    })
    .transpose()
}

/// Insert a verified credential INSIDE a caller-owned transaction (native
/// signup: the user row and the verification request share the tx).
/// Returns `cja::Result<()>` — any error (including the
/// `passkey_credentials_credential_id_key` unique violation) propagates
/// for the caller to classify.
pub async fn insert_credential_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    user_id: Uuid,
    credential_id: &str,
    passkey: &Value,
    name: &str,
) -> cja::Result<()> {
    sqlx::query!(
        r#"
        INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
        VALUES ($1, $2, $3, $4)
        "#,
        user_id,
        credential_id,
        passkey,
        name,
    )
    .execute(&mut **tx)
    .await
    .wrap_err("Failed to insert passkey")?;
    Ok(())
}

/// Replace any in-flight challenge (either kind) for this session with a
/// login challenge. user_id stays NULL — the signer isn't known until the
/// assertion verifies.
pub async fn store_authentication_challenge(
    pool: &PgPool,
    session_id: Uuid,
    state: &str,
    is_cli_auth: bool,
) -> cja::Result<()> {
    sqlx::query!(
        r#"
        INSERT INTO webauthn_challenges (session_id, user_id, state, kind, is_cli_auth, expires_at)
        VALUES ($1, NULL, $2, 'authentication', $3, NOW() + make_interval(secs => $4))
        ON CONFLICT (session_id) DO UPDATE
          SET state = EXCLUDED.state, kind = EXCLUDED.kind,
              is_cli_auth = EXCLUDED.is_cli_auth, user_id = NULL,
              expires_at = EXCLUDED.expires_at, created_at = NOW()
        "#,
        session_id,
        state,
        is_cli_auth,
        CHALLENGE_TTL_SECS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to store WebAuthn authentication challenge")?;
    Ok(())
}

/// Replace any in-flight challenge with a registration challenge BOUND to
/// `user_id`: [`consume_registration_challenge`] only ever returns it for
/// that account.
pub async fn store_registration_challenge(
    pool: &PgPool,
    session_id: Uuid,
    user_id: Uuid,
    state: &str,
) -> cja::Result<()> {
    sqlx::query!(
        r#"
        INSERT INTO webauthn_challenges (session_id, user_id, state, kind, is_cli_auth, expires_at)
        VALUES ($1, $2, $3, 'registration', FALSE, NOW() + make_interval(secs => $4))
        ON CONFLICT (session_id) DO UPDATE
          SET state = EXCLUDED.state, kind = EXCLUDED.kind,
              is_cli_auth = EXCLUDED.is_cli_auth, user_id = EXCLUDED.user_id,
              expires_at = EXCLUDED.expires_at, created_at = NOW()
        "#,
        session_id,
        user_id,
        state,
        CHALLENGE_TTL_SECS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to store WebAuthn registration challenge")?;
    Ok(())
}

/// Atomically consume (single use). `None` = absent, expired, wrong kind,
/// or already consumed. This one statement is the single-use guarantee.
pub async fn consume_authentication_challenge(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<ConsumedChallenge>> {
    let row = sqlx::query!(
        r#"
        DELETE FROM webauthn_challenges
        WHERE session_id = $1 AND kind = 'authentication' AND expires_at > NOW()
        RETURNING state, is_cli_auth
        "#,
        session_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to consume WebAuthn authentication challenge")?;
    Ok(row.map(|row| ConsumedChallenge {
        state: row.state,
        is_cli_auth: row.is_cli_auth,
    }))
}

/// Atomically consume a registration challenge, only for the account that
/// started it. `None` = absent, expired, started by a different user,
/// wrong kind, or already consumed.
pub async fn consume_registration_challenge(
    pool: &PgPool,
    session_id: Uuid,
    user_id: Uuid,
) -> cja::Result<Option<String>> {
    sqlx::query_scalar!(
        r#"
        DELETE FROM webauthn_challenges
        WHERE session_id = $1 AND kind = 'registration' AND user_id = $2 AND expires_at > NOW()
        RETURNING state
        "#,
        session_id,
        user_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to consume WebAuthn registration challenge")
}

/// All of a user's passkeys, newest first (Security page).
pub async fn credentials_for_user(
    pool: &PgPool,
    user_id: Uuid,
) -> cja::Result<Vec<PasskeyCredential>> {
    sqlx::query_as!(
        PasskeyCredential,
        r#"
        SELECT passkey_id, user_id, credential_id, passkey, name, created_at, last_used_at
        FROM passkey_credentials
        WHERE user_id = $1
        ORDER BY created_at DESC, passkey_id
        "#,
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to list passkeys")
}

/// The newest `limit` credential ids, for exclude_credentials.
pub async fn credential_ids_for_user(
    pool: &PgPool,
    user_id: Uuid,
    limit: i64,
) -> cja::Result<Vec<String>> {
    sqlx::query_scalar!(
        r#"
        SELECT credential_id
        FROM passkey_credentials
        WHERE user_id = $1
        ORDER BY created_at DESC, passkey_id
        LIMIT $2
        "#,
        user_id,
        limit,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to list passkey credential ids")
}

/// Look up one credential by base64url credential id (login identification).
pub async fn find_by_credential_id(
    pool: &PgPool,
    credential_id: &str,
) -> cja::Result<Option<PasskeyCredential>> {
    sqlx::query_as!(
        PasskeyCredential,
        r#"
        SELECT passkey_id, user_id, credential_id, passkey, name, created_at, last_used_at
        FROM passkey_credentials
        WHERE credential_id = $1
        "#,
        credential_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to look up passkey by credential id")
}

pub enum InsertOutcome {
    Inserted { passkey_id: Uuid },
    AlreadyRegistered,
}

/// Insert a verified credential. The UNIQUE constraint on credential_id is
/// the cross-account duplicate guard webauthn-rs's docs require.
pub async fn insert_credential(
    pool: &PgPool,
    user_id: Uuid,
    credential_id: &str,
    passkey: &Value,
    name: &str,
) -> cja::Result<InsertOutcome> {
    let result = sqlx::query_scalar!(
        r#"
        INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
        VALUES ($1, $2, $3, $4)
        RETURNING passkey_id
        "#,
        user_id,
        credential_id,
        passkey,
        name,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to insert passkey");
    match result {
        Ok(passkey_id) => Ok(InsertOutcome::Inserted { passkey_id }),
        Err(err)
            if crate::tournament_match::is_unique_violation(
                &err,
                "passkey_credentials_credential_id_key",
            ) =>
        {
            Ok(InsertOutcome::AlreadyRegistered)
        }
        Err(err) => Err(err),
    }
}

/// Persist the post-authentication credential (counter/backup updates) and
/// stamp last_used_at. Returns `false` when the update affected no rows —
/// a concurrent revoke deleted the credential between the login path's
/// lookup and this update — so the caller can treat that as a refused
/// login (revocation wins the race).
pub async fn record_use(
    pool: &PgPool,
    user_id: Uuid,
    passkey_id: Uuid,
    passkey: &Value,
) -> cja::Result<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE passkey_credentials SET passkey = $3, last_used_at = NOW()
        WHERE passkey_id = $2 AND user_id = $1
        "#,
        user_id,
        passkey_id,
        passkey,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to record passkey use")?;
    Ok(result.rows_affected() == 1)
}

/// Rename. `false` = not found / not owned.
pub async fn rename(
    pool: &PgPool,
    user_id: Uuid,
    passkey_id: Uuid,
    name: &str,
) -> cja::Result<bool> {
    let result = sqlx::query!(
        "UPDATE passkey_credentials SET name = $3 WHERE passkey_id = $2 AND user_id = $1",
        user_id,
        passkey_id,
        name,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to rename passkey")?;
    Ok(result.rows_affected() == 1)
}

#[derive(Debug, PartialEq, Eq)]
pub enum RevokeOutcome {
    Revoked,
    RefusedLastLoginMethod,
    NotFound,
}

/// Revoke one passkey. Refuses when it would leave the user with zero login
/// methods (no github_identities row AND this is the last passkey), under a
/// users-row `FOR NO KEY UPDATE` lock so concurrent removals serialize.
///
/// Lock order: every login-method removal path takes the `users` row lock
/// FIRST. DEV-2854 (GitHub unlink) must take this same lock, in the same
/// order, or the two paths trade the race for a deadlock. A concurrent
/// add-passkey INSERT takes only `FOR KEY SHARE` on the users row (its FK),
/// which doesn't conflict — safe, since either way the user keeps a method.
///
/// Caveat for DEV-2854: this counts every passkey as a login method, even a
/// non-discoverable one that can't drive `/login` (registration only asks
/// for `residentKey: "preferred"`). The stored Passkey unit can't tell the
/// two apart; the registration-time credProps warning is the only honest
/// signal, so "drop GitHub once you have a passkey" must weigh it before
/// letting such a passkey become the last login method.
pub async fn revoke(pool: &PgPool, user_id: Uuid, passkey_id: Uuid) -> cja::Result<RevokeOutcome> {
    let mut tx = pool.begin().await.wrap_err("Failed to begin revoke")?;

    let locked = sqlx::query_scalar!(
        "SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE",
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock user for passkey revoke")?;
    if locked.is_none() {
        return Ok(RevokeOutcome::NotFound);
    }

    let owned = sqlx::query_scalar!(
        "SELECT passkey_id FROM passkey_credentials WHERE passkey_id = $2 AND user_id = $1",
        user_id,
        passkey_id,
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to fetch passkey for revoke")?;
    if owned.is_none() {
        return Ok(RevokeOutcome::NotFound);
    }

    let methods = sqlx::query!(
        r#"
        SELECT EXISTS(SELECT 1 FROM github_identities WHERE user_id = $1) AS "has_github!",
               COUNT(*) AS "remaining!"
        FROM passkey_credentials WHERE user_id = $1
        "#,
        user_id,
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to count login methods")?;
    if !methods.has_github && methods.remaining <= 1 {
        return Ok(RevokeOutcome::RefusedLastLoginMethod);
    }

    sqlx::query!(
        "DELETE FROM passkey_credentials WHERE passkey_id = $2 AND user_id = $1",
        user_id,
        passkey_id,
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to delete passkey")?;
    tx.commit().await.wrap_err("Failed to commit revoke")?;
    Ok(RevokeOutcome::Revoked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::models::github_identity::{self, UnlinkOutcome};

    async fn set_email(pool: &PgPool, user_id: Uuid, email: Option<&str>) -> cja::Result<()> {
        sqlx::query!(
            "UPDATE users SET notification_email = $2 WHERE user_id = $1",
            user_id,
            email
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn user(pool: &PgPool, name: &str) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
            name
        )
        .fetch_one(pool)
        .await?)
    }

    async fn session(pool: &PgPool) -> cja::Result<Uuid> {
        Ok(crate::models::session::create_session(pool)
            .await?
            .session_id)
    }

    async fn passkey_row(pool: &PgPool, user_id: Uuid, credential_id: &str) -> cja::Result<Uuid> {
        match insert_credential(pool, user_id, credential_id, &serde_json::json!({}), "Key").await?
        {
            InsertOutcome::Inserted { passkey_id } => Ok(passkey_id),
            InsertOutcome::AlreadyRegistered => panic!("unexpected duplicate {credential_id}"),
        }
    }

    async fn passkey_count(pool: &PgPool, user_id: Uuid) -> cja::Result<i64> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM passkey_credentials WHERE user_id = $1"#,
            user_id
        )
        .fetch_one(pool)
        .await?)
    }

    async fn link_github(pool: &PgPool, user_id: Uuid, github_id: i64) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, $3)",
            user_id,
            github_id,
            format!("gh-{github_id}"),
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn backdate_challenge(pool: &PgPool, session_id: Uuid) -> cja::Result<()> {
        sqlx::query!(
            "UPDATE webauthn_challenges SET expires_at = NOW() - INTERVAL '1 second' WHERE session_id = $1",
            session_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Poll until `expected` sessions in THIS test database are blocked on
    /// the revoke's users-row lock (deadline-bounded; a one-shot snapshot
    /// flakes).
    async fn wait_for_revoke_lock_waiters(pool: &PgPool, expected: i64) -> cja::Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let count = sqlx::query_scalar!(
                    r#"SELECT COUNT(*) AS "count!" FROM pg_stat_activity
                       WHERE datname = current_database() AND wait_event_type = 'Lock'
                         AND query LIKE '%SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE%'"#
                )
                .fetch_one(pool)
                .await?;
                if count >= expected {
                    return Ok::<_, color_eyre::Report>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn signup_challenge_round_trip_and_single_use(pool: PgPool) -> cja::Result<()> {
        let sid = session(&pool).await?;
        let state = crate::state::AppState::test_from_pool(pool.clone());
        let (_, reg_state) = state
            .webauthn
            .start_passkey_registration(Uuid::new_v4(), "signup-rs", "Signup RS", None)
            .map_err(|e| color_eyre::eyre::eyre!("start failed: {e:?}"))?;
        let challenge = SignupChallenge {
            user_handle: Uuid::new_v4(),
            username: "signup-rs".to_string(),
            email: "signup-rs@example.com".to_string(),
            registration: reg_state,
        };
        let expected = serde_json::to_value(&challenge).unwrap();

        store_signup_challenge(&pool, sid, &challenge).await?;
        let consumed = consume_signup_challenge(&pool, sid)
            .await?
            .expect("fresh signup challenge consumes");
        assert_eq!(serde_json::to_value(&consumed).unwrap(), expected);
        assert!(consume_signup_challenge(&pool, sid).await?.is_none());

        // Expiry: backdate then consume → None.
        store_signup_challenge(&pool, sid, &challenge).await?;
        backdate_challenge(&pool, sid).await?;
        assert!(consume_signup_challenge(&pool, sid).await?.is_none());

        // An authentication challenge in the slot is the wrong kind.
        store_authentication_challenge(&pool, sid, "auth", false).await?;
        assert!(consume_signup_challenge(&pool, sid).await?.is_none());
        Ok(())
    }

    /// The NULL/non-NULL `user_id` split: a logged-in registration
    /// challenge is invisible to the signup consume path, and a signup
    /// challenge is invisible to the logged-in consume path (the refused
    /// consume must not burn it).
    #[sqlx::test(migrations = "../migrations")]
    async fn signup_and_logged_in_challenges_never_cross_consume(pool: PgPool) -> cja::Result<()> {
        let sid = session(&pool).await?;
        let uid = user(&pool, "cross-consume").await?;
        let state = crate::state::AppState::test_from_pool(pool.clone());
        let (_, reg_state) = state
            .webauthn
            .start_passkey_registration(uid, "cross", "Cross", None)
            .map_err(|e| color_eyre::eyre::eyre!("start failed: {e:?}"))?;
        let challenge = SignupChallenge {
            user_handle: Uuid::new_v4(),
            username: "cross".to_string(),
            email: "cross@example.com".to_string(),
            registration: reg_state,
        };

        // A logged-in registration challenge is NOT consumed by the signup path.
        store_registration_challenge(&pool, sid, uid, "reg").await?;
        assert!(consume_signup_challenge(&pool, sid).await?.is_none());
        // ...and it's still there for its own path.
        assert_eq!(
            consume_registration_challenge(&pool, sid, uid).await?,
            Some("reg".to_string())
        );

        // A signup challenge is NOT consumed by the logged-in path.
        store_signup_challenge(&pool, sid, &challenge).await?;
        assert_eq!(consume_registration_challenge(&pool, sid, uid).await?, None);
        // ...and it survives for the signup path (not burned).
        let consumed = consume_signup_challenge(&pool, sid).await?;
        assert!(consumed.is_some());
        assert_eq!(consumed.unwrap().username, "cross");
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn insert_credential_tx_inserts_and_propagates_duplicates(
        pool: PgPool,
    ) -> cja::Result<()> {
        let alice = user(&pool, "tx-alice").await?;
        let bob = user(&pool, "tx-bob").await?;

        let mut tx = pool.begin().await?;
        insert_credential_tx(&mut tx, alice, "cred-tx", &serde_json::json!({}), "Key").await?;
        tx.commit().await?;
        assert_eq!(passkey_count(&pool, alice).await?, 1);

        // A duplicate credential id (any owner) propagates as an error the
        // caller classifies — the tx aborts, so nothing else lands.
        let mut tx = pool.begin().await?;
        let result =
            insert_credential_tx(&mut tx, bob, "cred-tx", &serde_json::json!({}), "Again").await;
        assert!(result.is_err(), "duplicate must propagate");
        drop(tx);
        assert_eq!(passkey_count(&pool, bob).await?, 0);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn authentication_challenge_is_single_use_and_expires(pool: PgPool) -> cja::Result<()> {
        let sid = session(&pool).await?;

        store_authentication_challenge(&pool, sid, "state-1", true).await?;
        let consumed = consume_authentication_challenge(&pool, sid)
            .await?
            .expect("fresh challenge consumes");
        assert_eq!(consumed.state, "state-1");
        assert!(consumed.is_cli_auth);
        assert!(
            consume_authentication_challenge(&pool, sid)
                .await?
                .is_none()
        );

        store_authentication_challenge(&pool, sid, "state-2", false).await?;
        backdate_challenge(&pool, sid).await?;
        assert!(
            consume_authentication_challenge(&pool, sid)
                .await?
                .is_none()
        );

        // A registration challenge in the slot is the wrong kind.
        let uid = user(&pool, "auth-kind").await?;
        store_registration_challenge(&pool, sid, uid, "reg").await?;
        assert!(
            consume_authentication_challenge(&pool, sid)
                .await?
                .is_none()
        );

        store_authentication_challenge(&pool, sid, "state-3", false).await?;
        let (a, b) = tokio::join!(
            consume_authentication_challenge(&pool, sid),
            consume_authentication_challenge(&pool, sid)
        );
        assert_eq!(
            usize::from(a?.is_some()) + usize::from(b?.is_some()),
            1,
            "exactly one concurrent consume wins"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn registration_challenge_is_bound_to_its_user(pool: PgPool) -> cja::Result<()> {
        let sid = session(&pool).await?;
        let alice = user(&pool, "bound-alice").await?;
        let bob = user(&pool, "bound-bob").await?;

        store_registration_challenge(&pool, sid, alice, "reg-a").await?;
        assert_eq!(
            consume_registration_challenge(&pool, sid, alice).await?,
            Some("reg-a".to_string())
        );

        store_registration_challenge(&pool, sid, alice, "reg-a2").await?;
        assert_eq!(consume_registration_challenge(&pool, sid, bob).await?, None);
        // The refused consume did not burn alice's ceremony.
        assert_eq!(
            consume_registration_challenge(&pool, sid, alice).await?,
            Some("reg-a2".to_string())
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn registration_challenge_single_use_and_expiry(pool: PgPool) -> cja::Result<()> {
        let sid = session(&pool).await?;
        let uid = user(&pool, "reg-single").await?;

        store_registration_challenge(&pool, sid, uid, "reg-1").await?;
        assert_eq!(
            consume_registration_challenge(&pool, sid, uid).await?,
            Some("reg-1".to_string())
        );
        assert_eq!(consume_registration_challenge(&pool, sid, uid).await?, None);

        store_registration_challenge(&pool, sid, uid, "reg-2").await?;
        backdate_challenge(&pool, sid).await?;
        assert_eq!(consume_registration_challenge(&pool, sid, uid).await?, None);

        // An authentication challenge in the slot is the wrong kind.
        store_authentication_challenge(&pool, sid, "auth", false).await?;
        assert_eq!(consume_registration_challenge(&pool, sid, uid).await?, None);

        store_registration_challenge(&pool, sid, uid, "reg-3").await?;
        let (a, b) = tokio::join!(
            consume_registration_challenge(&pool, sid, uid),
            consume_registration_challenge(&pool, sid, uid)
        );
        assert_eq!(usize::from(a?.is_some()) + usize::from(b?.is_some()), 1);
        Ok(())
    }

    #[test]
    fn normalize_passkey_name_rule() {
        assert_eq!(
            normalize_passkey_name("  YubiKey 5 "),
            Ok("YubiKey 5".to_string())
        );
        assert_eq!(normalize_passkey_name(""), Ok("Passkey".to_string()));
        assert_eq!(normalize_passkey_name("   "), Ok("Passkey".to_string()));
        let max = "x".repeat(MAX_PASSKEY_NAME_LEN);
        assert_eq!(normalize_passkey_name(&max), Ok(max.clone()));
        assert!(normalize_passkey_name(&"x".repeat(MAX_PASSKEY_NAME_LEN + 1)).is_err());
        // Characters, not bytes: 100 three-byte chars fit, 101 don't.
        let multi = "é".repeat(MAX_PASSKEY_NAME_LEN);
        assert!(multi.len() > MAX_PASSKEY_NAME_LEN);
        assert_eq!(normalize_passkey_name(&multi), Ok(multi.clone()));
        assert!(normalize_passkey_name(&"é".repeat(MAX_PASSKEY_NAME_LEN + 1)).is_err());
        // Padding doesn't count toward the limit (post-trim rule).
        assert_eq!(normalize_passkey_name(&format!("  {max}  ")), Ok(max));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn insert_credential_rejects_duplicate_credential_id(pool: PgPool) -> cja::Result<()> {
        let alice = user(&pool, "dup-alice").await?;
        let bob = user(&pool, "dup-bob").await?;
        passkey_row(&pool, alice, "cred-dup").await?;
        for owner in [alice, bob] {
            let outcome =
                insert_credential(&pool, owner, "cred-dup", &serde_json::json!({}), "Again")
                    .await?;
            assert!(matches!(outcome, InsertOutcome::AlreadyRegistered));
        }
        assert_eq!(passkey_count(&pool, alice).await?, 1);
        assert_eq!(passkey_count(&pool, bob).await?, 0);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn revoke_refuses_the_last_login_method(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "last-method").await?;
        let pk = passkey_row(&pool, uid, "cred-last").await?;

        assert_eq!(
            revoke(&pool, uid, pk).await?,
            RevokeOutcome::RefusedLastLoginMethod
        );
        assert_eq!(passkey_count(&pool, uid).await?, 1);

        link_github(&pool, uid, 2_851_001).await?;
        assert_eq!(revoke(&pool, uid, pk).await?, RevokeOutcome::Revoked);
        assert_eq!(passkey_count(&pool, uid).await?, 0);
        assert_eq!(revoke(&pool, uid, pk).await?, RevokeOutcome::NotFound);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn revoke_with_two_passkeys_and_no_github_removes_one(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "two-keys").await?;
        let first = passkey_row(&pool, uid, "cred-two-a").await?;
        let second = passkey_row(&pool, uid, "cred-two-b").await?;
        assert_eq!(revoke(&pool, uid, first).await?, RevokeOutcome::Revoked);
        assert_eq!(
            revoke(&pool, uid, second).await?,
            RevokeOutcome::RefusedLastLoginMethod
        );
        assert_eq!(passkey_count(&pool, uid).await?, 1);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn revoke_of_another_users_passkey_is_not_found(pool: PgPool) -> cja::Result<()> {
        let alice = user(&pool, "owner-alice").await?;
        let bob = user(&pool, "owner-bob").await?;
        link_github(&pool, bob, 2_851_002).await?;
        let pk = passkey_row(&pool, alice, "cred-owner").await?;
        passkey_row(&pool, alice, "cred-owner-2").await?;
        assert_eq!(revoke(&pool, bob, pk).await?, RevokeOutcome::NotFound);
        assert_eq!(passkey_count(&pool, alice).await?, 2);
        Ok(())
    }

    /// The race the users-row lock exists for: two concurrent revokes of a
    /// GitHub-less user's two passkeys. Made deterministic by holding the
    /// users-row lock until BOTH revokes are observed blocked on it.
    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_revokes_keep_one_method(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "race").await?;
        let first = passkey_row(&pool, uid, "cred-race-a").await?;
        let second = passkey_row(&pool, uid, "cred-race-b").await?;

        let mut holder = pool.begin().await?;
        sqlx::query!(
            "SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE",
            uid
        )
        .fetch_one(&mut *holder)
        .await?;

        let first_pool = pool.clone();
        let a = tokio::spawn(async move { revoke(&first_pool, uid, first).await });
        // The holder's own statement is idle-in-transaction, not waiting,
        // so only the revokes count.
        wait_for_revoke_lock_waiters(&pool, 1).await?;
        let second_pool = pool.clone();
        let b = tokio::spawn(async move { revoke(&second_pool, uid, second).await });
        wait_for_revoke_lock_waiters(&pool, 2).await?;
        holder.commit().await?;

        let outcomes = [a.await??, b.await??];
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| **o == RevokeOutcome::Revoked)
                .count(),
            1,
            "{outcomes:?}"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| **o == RevokeOutcome::RefusedLastLoginMethod)
                .count(),
            1,
            "{outcomes:?}"
        );
        assert_eq!(passkey_count(&pool, uid).await?, 1);
        Ok(())
    }

    /// Both removal paths must wait on the same lock before counting methods.
    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_unlink_and_revoke_keep_one_method(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "unlink-race").await?;
        link_github(&pool, uid, 285400).await?;
        let pk = passkey_row(&pool, uid, "cred-unlink-race").await?;
        // Load-bearing: without email, unlink never reaches its delete.
        set_email(&pool, uid, Some("race@example.com")).await?;
        let mut holder = pool.begin().await?;
        sqlx::query!(
            "SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE",
            uid
        )
        .fetch_one(&mut *holder)
        .await?;
        let unlink_pool = pool.clone();
        let a = tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_secs(30),
                github_identity::unlink(&unlink_pool, uid),
            )
            .await
        });
        wait_for_revoke_lock_waiters(&pool, 1).await?;
        let revoke_pool = pool.clone();
        let b = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(30), revoke(&revoke_pool, uid, pk)).await
        });
        wait_for_revoke_lock_waiters(&pool, 2).await?;
        holder.commit().await?;
        let unlink_outcome = a.await???;
        let revoke_outcome = b.await???;
        let unlinked = matches!(unlink_outcome, UnlinkOutcome::Unlinked { .. });
        assert!(
            unlinked ^ (revoke_outcome == RevokeOutcome::Revoked),
            "{unlink_outcome:?}, {revoke_outcome:?}"
        );
        if unlinked {
            assert_eq!(revoke_outcome, RevokeOutcome::RefusedLastLoginMethod);
            assert_eq!(passkey_count(&pool, uid).await?, 1);
            assert!(github_identity::get_by_user_id(&pool, uid).await?.is_none());
        } else {
            assert_eq!(unlink_outcome, UnlinkOutcome::RefusedLastLoginMethod);
            assert_eq!(passkey_count(&pool, uid).await?, 0);
            assert!(github_identity::get_by_user_id(&pool, uid).await?.is_some());
        }
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn revoke_refuses_after_unlink_commits(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "unlink-first").await?;
        link_github(&pool, uid, 285401).await?;
        let pk = passkey_row(&pool, uid, "cred-unlink-first").await?;
        set_email(&pool, uid, Some("first@example.com")).await?;
        assert!(matches!(
            github_identity::unlink(&pool, uid).await?,
            UnlinkOutcome::Unlinked { .. }
        ));
        assert_eq!(
            revoke(&pool, uid, pk).await?,
            RevokeOutcome::RefusedLastLoginMethod
        );
        assert_eq!(passkey_count(&pool, uid).await?, 1);
        assert!(github_identity::get_by_user_id(&pool, uid).await?.is_none());
        Ok(())
    }

    /// Pins the NO KEY UPDATE choice: a child INSERT's FK check takes only
    /// FOR KEY SHARE, so adding a passkey isn't blocked by a revoke's lock.
    #[sqlx::test(migrations = "../migrations")]
    async fn users_row_lock_does_not_block_passkey_inserts(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "lock-insert").await?;
        let mut holder = pool.begin().await?;
        sqlx::query!(
            "SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE",
            uid
        )
        .fetch_one(&mut *holder)
        .await?;
        tokio::time::timeout(
            Duration::from_secs(2),
            passkey_row(&pool, uid, "cred-under-lock"),
        )
        .await??;
        holder.commit().await?;
        assert_eq!(passkey_count(&pool, uid).await?, 1);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn record_use_reports_a_deleted_row(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "record-use").await?;
        let pk = passkey_row(&pool, uid, "cred-record-use").await?;

        assert!(
            record_use(&pool, uid, pk, &serde_json::json!({})).await?,
            "existing row reports true"
        );

        // A concurrent revoke deleting the credential mid-login: the next
        // update must report the row is gone so the login is refused.
        sqlx::query!("DELETE FROM passkey_credentials WHERE passkey_id = $1", pk)
            .execute(&pool)
            .await?;
        assert!(
            !record_use(&pool, uid, pk, &serde_json::json!({})).await?,
            "deleted row reports false"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn rename_requires_ownership(pool: PgPool) -> cja::Result<()> {
        let alice = user(&pool, "rename-alice").await?;
        let bob = user(&pool, "rename-bob").await?;
        let pk = passkey_row(&pool, alice, "cred-rename").await?;
        assert!(rename(&pool, alice, pk, "Laptop").await?);
        assert!(!rename(&pool, bob, pk, "Stolen").await?);
        let names: Vec<String> = credentials_for_user(&pool, alice)
            .await?
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["Laptop".to_string()]);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn credential_ids_for_user_is_newest_first_and_capped(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "ids").await?;
        for n in 0..3 {
            let pk = passkey_row(&pool, uid, &format!("cred-ids-{n}")).await?;
            sqlx::query!(
                "UPDATE passkey_credentials SET created_at = NOW() - make_interval(mins => $2) WHERE passkey_id = $1",
                pk,
                10 - n
            )
            .execute(&pool)
            .await?;
        }
        assert_eq!(
            credential_ids_for_user(&pool, uid, 2).await?,
            vec!["cred-ids-2".to_string(), "cred-ids-1".to_string()]
        );
        Ok(())
    }
}
