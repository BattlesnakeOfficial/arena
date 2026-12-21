//! Passkey login methods (DEV-2851): WebAuthn credentials owned by a user,
//! plus the server-side, single-use ceremony challenges that mint them and
//! sign in with them.
//!
//! A user's login methods are their `github_identities` row (0 or 1) and
//! their `passkey_credentials` rows (0+). A user always keeps at least one:
//! [`revoke`] refuses removing the last one under a users-row lock.

use color_eyre::eyre::Context as _;
#[cfg(test)]
use serde_json::Value;
use sqlx::{PgPool, Postgres};
use uuid::Uuid;
#[cfg(test)]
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
    pub name: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub last_used_at: Option<chrono::DateTime<chrono::Utc>>,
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

pub fn internal(_: cja_passkey::Error) -> color_eyre::Report {
    color_eyre::eyre::eyre!("Passkey operation failed")
}

pub async fn credentials_for_user(
    pool: &PgPool,
    user_id: Uuid,
) -> cja::Result<Vec<PasskeyCredential>> {
    cja_passkey::list(pool, user_id)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|row| {
            let date = |micros| {
                chrono::DateTime::from_timestamp_micros(micros)
                    .ok_or_else(|| color_eyre::eyre::eyre!("Invalid passkey timestamp"))
            };
            Ok(PasskeyCredential {
                passkey_id: row.passkey_id,
                name: row.name,
                created_at: date(row.created_at.as_microsecond())?,
                last_used_at: row
                    .last_used_at
                    .map(|t| date(t.as_microsecond()))
                    .transpose()?,
            })
        })
        .collect()
}

pub async fn lock_owner(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    owner: Uuid,
) -> cja::Result<bool> {
    Ok(
        sqlx::query("SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE")
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await?
            .is_some(),
    )
}

pub async fn discard(
    pool: &PgPool,
    id: Uuid,
    kind: &str,
    owner: Option<Uuid>,
) -> cja::Result<bool> {
    Ok(sqlx::query(
        "DELETE FROM webauthn_challenges
            WHERE session_id=$1
            AND kind=$2
            AND user_id IS NOT DISTINCT FROM $3
            AND expires_at>clock_timestamp()
            RETURNING 1",
    )
    .bind(id)
    .bind(kind)
    .bind(owner)
    .fetch_optional(pool)
    .await?
    .is_some())
}

/// Presence is only a hint for refusal copy. The typed finish consumes and verifies.
pub async fn registration<T, F, Fut>(
    pool: &PgPool,
    id: Uuid,
    owner: Option<Uuid>,
    raw: &str,
    failed: &'static str,
    expired: &'static str,
    finish: F,
) -> cja::Result<Result<T, &'static str>>
where
    F: FnOnce(cja_passkey::RegisterPublicKeyCredential) -> Fut,
    Fut: std::future::Future<Output = cja_passkey::Result<T>>,
{
    let Ok(answer) = serde_json::from_str(raw) else {
        return Ok(Err(if discard(pool, id, "registration", owner).await? {
            failed
        } else {
            expired
        }));
    };
    let live = sqlx::query(
        "SELECT 1
            FROM webauthn_challenges
            WHERE session_id=$1
            AND kind='registration'
            AND user_id IS NOT DISTINCT FROM $2
            AND expires_at>clock_timestamp()",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(pool)
    .await?
    .is_some();
    match finish(answer).await {
        Ok(proof) => Ok(Ok(proof)),
        Err(cja_passkey::Error::Refused) => Ok(Err(if live { failed } else { expired })),
        Err(cja_passkey::Error::Internal(e)) if e.is::<serde_json::Error>() => Ok(Err(expired)),
        Err(e) => Err(internal(e)),
    }
}

#[cfg(test)]
pub enum InsertOutcome {
    Inserted { passkey_id: Uuid },
    AlreadyRegistered,
}

#[cfg(test)]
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

pub async fn rename(
    pool: &PgPool,
    user_id: Uuid,
    passkey_id: Uuid,
    name: &str,
) -> cja::Result<bool> {
    let mut tx = pool.begin().await?;
    if !lock_owner(&mut tx, user_id).await? {
        return Ok(false);
    }
    let renamed = cja_passkey::rename(&mut tx, user_id, passkey_id, name)
        .await
        .map_err(internal)?;
    tx.commit().await?;
    Ok(renamed)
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

    if !lock_owner(&mut tx, user_id).await? {
        return Ok(RevokeOutcome::NotFound);
    }
    let github: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM github_identities WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    use cja_passkey::RevokeOutcome as Shared;
    let outcome = match cja_passkey::revoke(&mut tx, user_id, passkey_id, |remaining| {
        remaining > 0 || github
    })
    .await
    .map_err(internal)?
    {
        Shared::Denied => RevokeOutcome::RefusedLastLoginMethod,
        Shared::NotFound => RevokeOutcome::NotFound,
        Shared::Revoked => RevokeOutcome::Revoked,
    };
    tx.commit().await?;
    Ok(outcome)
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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
    #[sqlx::test(migrator = "arena::MIGRATOR")]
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
    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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
    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn challenge_scope_replacement_expiry_and_logout(pool: PgPool) -> cja::Result<()> {
        use cja_passkey::Enrollment::{Add, Recovery};
        use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
        let sid = session(&pool).await?;
        let owner = user(&pool, "slot-owner").await?;
        let other = user(&pool, "slot-other").await?;
        let origin = url::Url::parse("http://localhost:3000")?;
        let keys = cja_passkey::Passkeys::new(
            "localhost",
            "Battlesnake",
            origin.clone(),
            cja_passkey::ResidentPolicy::Preferred,
        )?;
        for (start, finish) in [(Add, Recovery), (Recovery, Add), (Add, Add)] {
            let options = keys
                .start_enrollment(&pool, sid, owner, start, "name", "name")
                .await?;
            let mut device = WebauthnAuthenticator::new(SoftPasskey::new(true));
            let answer = device.do_registration(origin.clone(), options).unwrap();
            let json = serde_json::to_string(&answer)?;
            assert!(!discard(&pool, sid, "authentication", None).await?);
            assert!(!discard(&pool, sid, "registration", Some(other)).await?);
            let result = keys
                .finish_enrollment(&pool, sid, owner, finish, answer)
                .await;
            if start == finish {
                assert_eq!(result?.handle(), owner);
            } else {
                assert!(matches!(result, Err(cja_passkey::Error::Refused)));
            }
            assert!(matches!(
                keys.finish_enrollment(&pool, sid, owner, start, serde_json::from_str(&json)?)
                    .await,
                Err(cja_passkey::Error::Refused)
            ));
        }
        keys.start_signup(&pool, sid, other, "name", "name", serde_json::json!({}))
            .await?;
        keys.start_login(&pool, sid, true).await?;
        assert!(!discard(&pool, sid, "registration", None).await?);
        assert!(discard(&pool, sid, "authentication", None).await?);
        keys.start_login(&pool, sid, false).await?;
        backdate_challenge(&pool, sid).await?;
        assert!(!discard(&pool, sid, "authentication", None).await?);
        keys.start_enrollment(&pool, sid, owner, Add, "name", "name")
            .await?;
        crate::models::session::disassociate_user_from_session(&pool, sid).await?;
        assert!(!discard(&pool, sid, "registration", Some(owner)).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn newest_twenty_exclusions_for_both_purposes(pool: PgPool) -> cja::Result<()> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let owner = user(&pool, "many-keys").await?;
        let sid = session(&pool).await?;
        let keys = cja_passkey::Passkeys::new(
            "localhost",
            "Battlesnake",
            "http://localhost:3000".parse()?,
            cja_passkey::ResidentPolicy::Preferred,
        )?;
        for n in 0..65u8 {
            sqlx::query(
                "INSERT INTO passkey_credentials(user_id,credential_id,passkey,name,created_at)
                 VALUES($1,$2,'{}','Key',date '2026-01-01'+$3::int)",
            )
            .bind(owner)
            .bind(URL_SAFE_NO_PAD.encode([n]))
            .bind(i32::from(n))
            .execute(&pool)
            .await?;
        }
        let expected: Vec<_> = (45..65u8)
            .rev()
            .map(|n| URL_SAFE_NO_PAD.encode([n]))
            .collect();
        for purpose in [
            cja_passkey::Enrollment::Add,
            cja_passkey::Enrollment::Recovery,
        ] {
            let options = keys
                .start_enrollment(&pool, sid, owner, purpose, "many", "many")
                .await?;
            let actual: Vec<_> = options
                .public_key
                .exclude_credentials
                .unwrap()
                .into_iter()
                .map(|c| URL_SAFE_NO_PAD.encode(c.id.as_ref()))
                .collect();
            assert_eq!(actual, expected);
        }
        // Reproduce a restored key whose ID predates the newest twenty.
        use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
        let purpose = cja_passkey::Enrollment::Add;
        let options = keys
            .start_enrollment(&pool, sid, owner, purpose, "many", "many")
            .await?;
        let mut device = WebauthnAuthenticator::new(SoftPasskey::new(true));
        let answer = device
            .do_registration("http://localhost:3000".parse()?, options)
            .unwrap();
        let id = URL_SAFE_NO_PAD.encode(answer.raw_id.as_ref());
        sqlx::query("UPDATE passkey_credentials SET credential_id=$1 WHERE credential_id=$2")
            .bind(id)
            .bind(URL_SAFE_NO_PAD.encode([0]))
            .execute(&pool)
            .await?;
        let proof = keys
            .finish_enrollment(&pool, sid, owner, purpose, answer)
            .await?;
        let mut tx = pool.begin().await?;
        assert!(lock_owner(&mut tx, owner).await?);
        assert!(matches!(
            proof.insert(&mut tx, "Duplicate").await,
            Err(cja_passkey::Error::DuplicateCredential)
        ));
        tx.rollback().await?;
        assert_eq!(passkey_count(&pool, owner).await?, 65);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn waiting_revoke_sees_committed_github_removal(pool: PgPool) -> cja::Result<()> {
        let owner = user(&pool, "waiting-revoke").await?;
        link_github(&pool, owner, 3211005).await?;
        let key = passkey_row(&pool, owner, "AQID").await?;
        let mut tx = pool.begin().await?;
        assert!(lock_owner(&mut tx, owner).await?);
        sqlx::query("DELETE FROM github_identities WHERE user_id=$1")
            .bind(owner)
            .execute(&mut *tx)
            .await?;
        let db = pool.clone();
        let waiter = tokio::spawn(async move { revoke(&db, owner, key).await });
        wait_for_revoke_lock_waiters(&pool, 1).await?;
        tx.commit().await?;
        assert_eq!(waiter.await??, RevokeOutcome::RefusedLastLoginMethod);
        assert_eq!(passkey_count(&pool, owner).await?, 1);
        Ok(())
    }
}
