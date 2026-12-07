use color_eyre::eyre::Context as _;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::notifications::{
    self, EmailRecipient, NewEmail, NewNotification, NotificationKind, RecordResult,
};
pub struct EmailSettings {
    pub confirmed_email: Option<String>,
    pub pending_email: Option<String>,
}

/// Shape-check an email address for the notification-email form (moved
/// verbatim from `routes/settings.rs`, DEV-2852: native signup reuses it).
/// Length cap, no whitespace/control bytes, exactly one `@`, non-empty
/// local and domain parts, no list/angle-bracket characters.
pub fn valid_mailbox(email: &str) -> bool {
    if email.len() > 254
        || email
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return false;
    }
    let mut parts = email.split('@');
    matches!((parts.next(), parts.next(), parts.next()), (Some(local), Some(domain), None) if !local.is_empty() && !domain.is_empty() && !local.contains([',', '<', '>']) && !domain.contains([',', '<', '>']))
}

pub enum ConfirmationRequestResult {
    Requested {
        request_id: Uuid,
        receipt: RecordResult,
    },
    AlreadyPending,
    MatchesConfirmed,
    RateLimited,
    NothingPending,
}

pub async fn settings(pool: &PgPool, user_id: Uuid) -> cja::Result<EmailSettings> {
    let row = sqlx::query!(
        r#"SELECT u.notification_email, r.email AS "pending_email?"
           FROM users u LEFT JOIN notification_email_requests r
             ON r.request_id = u.pending_notification_email_request_id
           WHERE u.user_id = $1"#,
        user_id
    )
    .fetch_one(pool)
    .await?;
    Ok(EmailSettings {
        confirmed_email: row.notification_email,
        pending_email: row.pending_email,
    })
}

pub async fn resolved_recipient(
    connection: &mut PgConnection,
    user_id: Uuid,
) -> cja::Result<Option<String>> {
    let row = sqlx::query_scalar!(
        r#"SELECT COALESCE(NULLIF(btrim(u.notification_email), ''), NULLIF(btrim(gi.github_email), ''), ia.email) AS "email?"
           FROM users u
           LEFT JOIN github_identities gi ON gi.user_id = u.user_id
           LEFT JOIN LATERAL (
             SELECT email FROM imported_accounts
             WHERE claimed_by_user_id = u.user_id AND email IS NOT NULL AND btrim(email) <> ''
             ORDER BY is_email_verified DESC, imported_account_id LIMIT 1
           ) ia ON true
           WHERE u.user_id = $1"#,
        user_id
    ).fetch_optional(connection).await?.flatten();
    Ok(row)
}

async fn lock_user(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> cja::Result<(Option<String>, Option<Uuid>)> {
    let row = sqlx::query!("SELECT notification_email, pending_notification_email_request_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE", user_id).fetch_one(&mut **tx).await?;
    Ok((
        row.notification_email,
        row.pending_notification_email_request_id,
    ))
}

async fn enqueue(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    email: &str,
) -> cja::Result<ConfirmationRequestResult> {
    let count = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notification_email_requests WHERE user_id = $1 AND created_at > NOW() - INTERVAL '24 hours'", user_id).fetch_one(&mut **tx).await?;
    if count >= 5 {
        return Ok(ConfirmationRequestResult::RateLimited);
    }
    let request_id = sqlx::query_scalar!("INSERT INTO notification_email_requests (user_id, email) VALUES ($1, $2) RETURNING request_id", user_id, email).fetch_one(&mut **tx).await?;
    sqlx::query!(
        "UPDATE users SET pending_notification_email_request_id = $2 WHERE user_id = $1",
        user_id,
        request_id
    )
    .execute(&mut **tx)
    .await?;
    // The in-app notification copy mirrors the email-body choice
    // (`SendNotificationEmailJob`): for a gated native signup the address
    // is verification, not optional updates — "optional email updates"
    // would mislead a user whose snakes depend on it. Same predicate, same
    // tx.
    let needs_signup_copy =
        crate::models::user::needs_email_verification(&mut **tx, user_id).await?;
    let (title, body) = if needs_signup_copy {
        (
            "Verify your email".to_string(),
            "Verify your email address to create snakes, start games, and join ladders and tournaments.".to_string(),
        )
    } else {
        (
            "Confirm notification email".to_string(),
            "Confirm your notification email address to receive optional email updates."
                .to_string(),
        )
    };
    let receipt = notifications::record_in_tx(
        tx,
        NewNotification {
            user_id,
            kind: NotificationKind::NotificationEmailConfirmation,
            title,
            body,
            link: Some("/me".into()),
            email: Some(NewEmail {
                subject: None,
                text: None,
                html_body: None,
                recipient: EmailRecipient::Override(email.into()),
                claim_imported_account_id: None,
                notification_email_request_id: Some(request_id),
                recovery_user_id: None,
            }),
        },
    )
    .await?;
    Ok(ConfirmationRequestResult::Requested {
        request_id,
        receipt,
    })
}

pub async fn request_confirmation(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    email: &str,
) -> cja::Result<ConfirmationRequestResult> {
    let (confirmed, pending_id) = lock_user(tx, user_id).await?;
    if confirmed
        .as_deref()
        .is_some_and(|old| old.eq_ignore_ascii_case(email))
    {
        sqlx::query!(
            "UPDATE users SET pending_notification_email_request_id = NULL WHERE user_id = $1",
            user_id
        )
        .execute(&mut **tx)
        .await?;
        return Ok(ConfirmationRequestResult::MatchesConfirmed);
    }
    if let Some(pending_id) = pending_id {
        let pending = sqlx::query_scalar!(
            "SELECT email FROM notification_email_requests WHERE request_id = $1",
            pending_id
        )
        .fetch_one(&mut **tx)
        .await?;
        if pending.eq_ignore_ascii_case(email) {
            return Ok(ConfirmationRequestResult::AlreadyPending);
        }
    }
    enqueue(tx, user_id, email).await
}

pub async fn resend(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> cja::Result<ConfirmationRequestResult> {
    let (_, pending_id) = lock_user(tx, user_id).await?;
    let Some(pending_id) = pending_id else {
        return Ok(ConfirmationRequestResult::NothingPending);
    };
    let email = sqlx::query_scalar!(
        "SELECT email FROM notification_email_requests WHERE request_id = $1",
        pending_id
    )
    .fetch_one(&mut **tx)
    .await?;
    enqueue(tx, user_id, &email).await
}

/// The outcome of a clear request: refused (passkey-only anchor kept),
/// cleared (nothing to notify), or cleared with the old address notified.
pub enum ClearOutcome {
    /// Passkey-only account: the confirmed email is the verification +
    /// recovery anchor and stays.
    Refused,
    /// Cleared; no confirmed address existed, so there is nothing to notify.
    Cleared,
    /// Cleared; the old confirmed address was sent a `SecurityEmailChanged`
    /// notice in the same transaction. Log with `receipt.log_enqueued()`
    /// after the caller's commit (the `ConfirmationRequestResult::Requested`
    /// precedent).
    ClearedNotified { receipt: RecordResult },
}

/// The locked clear guard for passkey-only accounts (DEV-2852): refuse to
/// clear the user's ONLY verified email when they have no GitHub identity,
/// because for a native account that email is their verification AND
/// recovery anchor — clearing it would re-gate them out of snake creation
/// and ladders with no way back except verifying again.
///
/// Runs entirely under the users-row lock (never check-then-act outside
/// it). When the clear happens, the old confirmed address gets a
/// `SecurityEmailChanged` notice (the removal copy) and every outstanding
/// recovery token for the account is retired (links minted for the removed
/// address die with it) — both in the same transaction (DEV-2853).
pub async fn clear_unless_sole_verified_email(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> cja::Result<ClearOutcome> {
    let (old_email, _) = lock_user(tx, user_id).await?;
    let sole = sqlx::query!(
        r#"
        SELECT (notification_email IS NOT NULL)
               AND NOT EXISTS (
                   SELECT 1 FROM github_identities WHERE user_id = $1
               ) AS "sole!"
        FROM users WHERE user_id = $1
        "#,
        user_id,
    )
    .fetch_one(&mut **tx)
    .await
    .wrap_err("Failed to check sole-verified-email guard")?;
    if sole.sole {
        return Ok(ClearOutcome::Refused);
    }
    sqlx::query!("UPDATE users SET notification_email = NULL, pending_notification_email_request_id = NULL WHERE user_id = $1", user_id).execute(&mut **tx).await?;
    match old_email {
        Some(old) => {
            // Same retirement rule as the swap: links minted for the
            // removed address die with it, in this tx, under the
            // users-row lock `start_recovery` also takes before consuming.
            crate::models::recovery::invalidate_outstanding_tokens(tx, user_id).await?;
            let receipt = notifications::record_security_notice_in_tx(
                tx,
                user_id,
                NotificationKind::SecurityEmailChanged,
                format!("Your notification email address {old} was removed."),
                crate::email::messages::security_email_removed(&old),
                &old,
            )
            .await?;
            Ok(ClearOutcome::ClearedNotified { receipt })
        }
        None => Ok(ClearOutcome::Cleared),
    }
}

pub fn new_secret() -> String {
    let mut bytes = [0_u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn hash_secret(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

pub async fn consume(pool: &PgPool, user_id: Uuid, secret: &str) -> cja::Result<bool> {
    if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    let (old_email, pending_id) = lock_user(&mut tx, user_id).await?;
    let Some(pending_id) = pending_id else {
        return Ok(false);
    };
    let email = sqlx::query_scalar!(
        "UPDATE notification_email_requests SET used_at = NOW() WHERE request_id = $1 AND user_id = $2 AND token_hash = $3 AND used_at IS NULL AND expires_at > NOW() RETURNING email",
        pending_id, user_id, hash_secret(secret)
    ).fetch_optional(&mut *tx).await?;
    let Some(email) = email else {
        return Ok(false);
    };
    sqlx::query!("UPDATE users SET notification_email = $2, pending_notification_email_request_id = NULL WHERE user_id = $1", user_id, email).execute(&mut *tx).await?;
    // DEV-2853: a swap to a NEW confirmed address notifies the old one
    // (same tx — a change must never land without its notice). First-time
    // verification (old = None) and a same-address re-confirmation (a
    // no-op) record nothing.
    let receipt = match old_email {
        Some(old) if !old.eq_ignore_ascii_case(&email) => {
            // A delivered recovery link is bound to the address it was
            // minted for: retire outstanding tokens in the SAME tx as the
            // swap (under the users-row lock), so a link sent to the old
            // inbox can never be redeemed after the address changes —
            // `start_recovery` takes this same lock before consuming.
            crate::models::recovery::invalidate_outstanding_tokens(&mut tx, user_id).await?;
            let receipt = notifications::record_security_notice_in_tx(
                &mut tx,
                user_id,
                NotificationKind::SecurityEmailChanged,
                format!("Your notification email was changed from {old} to {email}."),
                crate::email::messages::security_email_changed(&old, &email),
                &old,
            )
            .await?;
            Some(receipt)
        }
        _ => None,
    };
    tx.commit().await?;
    if let Some(receipt) = receipt {
        receipt.log_enqueued();
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn user(pool: &PgPool, n: i64) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
            format!("notification-{n}")
        )
        .fetch_one(pool)
        .await?)
    }

    async fn save(
        pool: &PgPool,
        user_id: Uuid,
        email: &str,
    ) -> cja::Result<ConfirmationRequestResult> {
        let mut tx = pool.begin().await?;
        let result = request_confirmation(&mut tx, user_id, email).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Override the PENDING request's token with a known secret. Scoped to
    /// `users.pending_notification_email_request_id`: a user can carry
    /// several request rows (used ones stay behind), and a user_id-wide
    /// UPDATE would collide on token_hash's unique key.
    async fn set_pending_token(pool: &PgPool, user_id: Uuid, secret: &str) -> cja::Result<()> {
        sqlx::query!(
            "UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours'
             WHERE request_id = (SELECT pending_notification_email_request_id FROM users WHERE user_id = $1)",
            user_id,
            hash_secret(secret)
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn recipient(pool: &PgPool, user_id: Uuid) -> cja::Result<Option<String>> {
        let mut connection = pool.acquire().await?;
        resolved_recipient(&mut connection, user_id).await
    }

    async fn wait_for_user_lock_waiters(pool: &PgPool, expected: i64) -> cja::Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let count = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%FROM users WHERE user_id = $1 FOR NO KEY UPDATE%'").fetch_one(pool).await?;
                if count >= expected { return Ok::<_, color_eyre::Report>(()); }
                tokio::task::yield_now().await;
            }
        }).await??;
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn user_lock_allows_foreign_key_inserts(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, 1674008).await?;
        let mut holder = pool.begin().await?;
        lock_user(&mut holder, id).await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            sqlx::query!(
                "INSERT INTO customization_active_weeks (user_id, week_start) VALUES ($1, date_trunc('week', now())::date)",
                id
            )
            .execute(&pool)
            .await
        })
        .await??;
        holder.commit().await?;
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn pending_never_resolves_and_confirmation_preserves_old_until_consumed(
        pool: PgPool,
    ) -> cja::Result<()> {
        let id = user(&pool, 1674001).await?;
        assert!(recipient(&pool, id).await?.is_none());
        let first = save(&pool, id, "first@example.com").await?;
        assert!(matches!(first, ConfirmationRequestResult::Requested { .. }));
        assert!(recipient(&pool, id).await?.is_none());
        let first_id = settings(&pool, id).await?.pending_email.unwrap();
        assert_eq!(first_id, "first@example.com");
        let secret = new_secret();
        let other_id = user(&pool, 1674005).await?;
        sqlx::query!("UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours' WHERE user_id = $1", id, hash_secret(&secret)).execute(&pool).await?;
        assert!(!consume(&pool, other_id, &secret).await?);
        assert!(!consume(&pool, id, &"f".repeat(64)).await?);
        assert!(consume(&pool, id, &secret).await?);
        assert!(!consume(&pool, id, &secret).await?);
        assert_eq!(
            recipient(&pool, id).await?.as_deref(),
            Some("first@example.com")
        );
        save(&pool, id, "second@example.com").await?;
        assert_eq!(
            recipient(&pool, id).await?.as_deref(),
            Some("first@example.com")
        );
        assert!(matches!(
            save(&pool, id, "SECOND@example.com").await?,
            ConfirmationRequestResult::AlreadyPending
        ));
        assert!(matches!(
            save(&pool, id, "first@example.com").await?,
            ConfirmationRequestResult::MatchesConfirmed
        ));
        assert!(settings(&pool, id).await?.pending_email.is_none());
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn fallbacks_skip_blank_claimed_accounts(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, 1674002).await?;
        crate::routes::test_support::set_github_email(&pool, id, Some("public@example.com")).await;
        sqlx::query!("INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, claimed_by_user_id, is_email_verified) VALUES ('p1','a1',' ','one',$1,true), ('p2','a2','play@example.com','two',$1,false)", id).execute(&pool).await?;
        assert_eq!(
            recipient(&pool, id).await?.as_deref(),
            Some("public@example.com")
        );
        crate::routes::test_support::set_github_email(&pool, id, Some(" ")).await;
        assert_eq!(
            recipient(&pool, id).await?.as_deref(),
            Some("play@example.com")
        );
        sqlx::query!(
            "UPDATE users SET notification_email = 'confirmed@example.com' WHERE user_id = $1",
            id
        )
        .execute(&pool)
        .await?;
        assert_eq!(
            recipient(&pool, id).await?.as_deref(),
            Some("confirmed@example.com")
        );
        let mut tx = pool.begin().await?;
        assert!(matches!(
            clear_unless_sole_verified_email(&mut tx, id).await?,
            ClearOutcome::Cleared | ClearOutcome::ClearedNotified { .. }
        ));
        tx.commit().await?;
        assert_eq!(
            recipient(&pool, id).await?.as_deref(),
            Some("play@example.com")
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn rolling_request_budget_and_resend(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, 1674003).await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            resend(&mut tx, id).await?,
            ConfirmationRequestResult::NothingPending
        ));
        tx.commit().await?;
        for n in 0..5 {
            assert!(matches!(
                save(&pool, id, &format!("user{n}@example.com")).await?,
                ConfirmationRequestResult::Requested { .. }
            ));
        }
        assert!(matches!(
            save(&pool, id, "sixth@example.com").await?,
            ConfirmationRequestResult::RateLimited
        ));
        let before = settings(&pool, id).await?.pending_email;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            resend(&mut tx, id).await?,
            ConfirmationRequestResult::RateLimited
        ));
        tx.commit().await?;
        assert_eq!(settings(&pool, id).await?.pending_email, before);
        sqlx::query!("UPDATE notification_email_requests SET created_at = NOW() - INTERVAL '25 hours' WHERE user_id = $1", id).execute(&pool).await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            resend(&mut tx, id).await?,
            ConfirmationRequestResult::Requested { .. }
        ));
        tx.commit().await?;
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn expired_and_stale_links_change_nothing(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, 1674004).await?;
        save(&pool, id, "old@example.com").await?;
        let secret = new_secret();
        sqlx::query!("UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() - INTERVAL '1 second' WHERE user_id = $1", id, hash_secret(&secret)).execute(&pool).await?;
        assert!(!consume(&pool, id, &secret).await?);
        sqlx::query!("UPDATE notification_email_requests SET expires_at = NOW() + INTERVAL '24 hours' WHERE user_id = $1", id).execute(&pool).await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            resend(&mut tx, id).await?,
            ConfirmationRequestResult::Requested { .. }
        ));
        tx.commit().await?;
        assert!(!consume(&pool, id, &secret).await?);
        save(&pool, id, "new@example.com").await?;
        assert!(!consume(&pool, id, &secret).await?);
        assert_eq!(
            settings(&pool, id).await?.pending_email.as_deref(),
            Some("new@example.com")
        );
        assert!(settings(&pool, id).await?.confirmed_email.is_none());
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn clear_guard_refuses_passkey_only_and_allows_linked_or_pending_only(
        pool: PgPool,
    ) -> cja::Result<()> {
        // Passkey-only user with a confirmed email: refused, unchanged.
        let native = user(&pool, 1674100).await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'native@example.com' WHERE user_id = $1",
            native,
        )
        .execute(&pool)
        .await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            clear_unless_sole_verified_email(&mut tx, native).await?,
            ClearOutcome::Refused
        ));
        tx.commit().await?;
        let after = settings(&pool, native).await?;
        assert_eq!(after.confirmed_email.as_deref(), Some("native@example.com"));

        // GitHub-linked user with a confirmed email: cleared.
        crate::routes::test_support::set_github_email(&pool, native, Some("gh@example.com")).await;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            clear_unless_sole_verified_email(&mut tx, native).await?,
            ClearOutcome::Cleared | ClearOutcome::ClearedNotified { .. }
        ));
        tx.commit().await?;
        assert_eq!(settings(&pool, native).await?.confirmed_email, None);

        // Passkey-only user with ONLY a pending request: cleared (it just
        // cancels a link they can re-request).
        let pending_only = user(&pool, 1674101).await?;
        save(&pool, pending_only, "pending-only@example.com").await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            clear_unless_sole_verified_email(&mut tx, pending_only).await?,
            ClearOutcome::Cleared | ClearOutcome::ClearedNotified { .. }
        ));
        tx.commit().await?;
        let pending_after = settings(&pool, pending_only).await?;
        assert_eq!(pending_after.confirmed_email, None);
        assert_eq!(pending_after.pending_email, None);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_requests_share_the_five_per_day_budget(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, 1674006).await?;
        for n in 0..4 {
            save(&pool, id, &format!("address{n}@example.com")).await?;
        }
        let mut holder = pool.begin().await?;
        sqlx::query!(
            "SELECT user_id FROM users WHERE user_id = $1 FOR UPDATE",
            id
        )
        .fetch_one(&mut *holder)
        .await?;
        let first_pool = pool.clone();
        let first = tokio::spawn(async move { save(&first_pool, id, "fifth@example.com").await });
        wait_for_user_lock_waiters(&pool, 1).await?;
        let second_pool = pool.clone();
        let second = tokio::spawn(async move { save(&second_pool, id, "sixth@example.com").await });
        wait_for_user_lock_waiters(&pool, 2).await?;
        holder.commit().await?;
        let results = [first.await??, second.await??];
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, ConfirmationRequestResult::Requested { .. }))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, ConfirmationRequestResult::RateLimited))
                .count(),
            1
        );
        assert_eq!(
            sqlx::query_scalar!(
                "SELECT COUNT(*) AS \"count!\" FROM notification_email_requests WHERE user_id = $1",
                id
            )
            .fetch_one(&pool)
            .await?,
            5
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_consumption_succeeds_once(pool: PgPool) -> cja::Result<()> {
        let id = user(&pool, 1674007).await?;
        save(&pool, id, "winner@example.com").await?;
        let secret = new_secret();
        sqlx::query!("UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours' WHERE user_id = $1", id, hash_secret(&secret)).execute(&pool).await?;
        let mut holder = pool.begin().await?;
        sqlx::query!(
            "SELECT user_id FROM users WHERE user_id = $1 FOR UPDATE",
            id
        )
        .fetch_one(&mut *holder)
        .await?;
        let first_pool = pool.clone();
        let first_secret = secret.clone();
        let first = tokio::spawn(async move { consume(&first_pool, id, &first_secret).await });
        wait_for_user_lock_waiters(&pool, 1).await?;
        let second_pool = pool.clone();
        let second = tokio::spawn(async move { consume(&second_pool, id, &secret).await });
        wait_for_user_lock_waiters(&pool, 2).await?;
        holder.commit().await?;
        assert_eq!(u8::from(first.await??) + u8::from(second.await??), 1);
        assert_eq!(
            settings(&pool, id).await?.confirmed_email.as_deref(),
            Some("winner@example.com")
        );
        Ok(())
    }

    /// DEV-2853: confirming a NEW address notifies the old one (same tx);
    /// first-time verification and a same-address re-confirmation do not.
    #[sqlx::test(migrations = "../migrations")]
    async fn consume_notifies_the_old_address(pool: PgPool) -> cja::Result<()> {
        // First-time verification: no old address, no notice.
        let first_time = user(&pool, 1674110).await?;
        save(&pool, first_time, "first@example.com").await?;
        let secret = new_secret();
        set_pending_token(&pool, first_time, &secret).await?;
        assert!(consume(&pool, first_time, &secret).await?);
        let rows: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM notifications
               WHERE user_id = $1 AND kind = 'security_email_changed'"#,
            first_time,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(rows, 0, "first-time verification sends nothing");

        // A swap to a new address: the OLD address gets the notice.
        save(&pool, first_time, "second@example.com").await?;
        let swap_secret = new_secret();
        set_pending_token(&pool, first_time, &swap_secret).await?;
        assert!(consume(&pool, first_time, &swap_secret).await?);
        assert_eq!(
            settings(&pool, first_time)
                .await?
                .confirmed_email
                .as_deref(),
            Some("second@example.com")
        );
        let row = sqlx::query!(
            "SELECT e.text, e.recipient_override FROM notifications n
             JOIN notification_emails e USING (notification_id)
             WHERE n.user_id = $1 AND n.kind = 'security_email_changed'",
            first_time,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(row.recipient_override.as_deref(), Some("first@example.com"));
        assert!(
            row.text
                .as_deref()
                .is_some_and(|text| text.contains("first@example.com")
                    && text.contains("second@example.com")),
            "{:?}",
            row.text
        );

        // A same-address re-confirmation: a no-op, no notice. The
        // hand-set confirmed address is a CASE variant of the pending
        // one, so this also proves consume compares case-insensitively
        // (old == new modulo case sends nothing).
        save(&pool, first_time, "third@example.com").await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'THIRD@example.com' WHERE user_id = $1",
            first_time,
        )
        .execute(&pool)
        .await?;
        let noop_secret = new_secret();
        set_pending_token(&pool, first_time, &noop_secret).await?;
        assert!(consume(&pool, first_time, &noop_secret).await?);
        let rows: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM notifications
               WHERE user_id = $1 AND kind = 'security_email_changed'"#,
            first_time,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(rows, 1, "the same-address no-op sends nothing");
        Ok(())
    }

    /// DEV-2853: clearing a confirmed address notifies it (removal copy);
    /// a clear with no confirmed address notifies nothing; the passkey-only
    /// refusal notifies nothing.
    #[sqlx::test(migrations = "../migrations")]
    async fn clear_notifies_the_old_address(pool: PgPool) -> cja::Result<()> {
        // GitHub-linked user with a confirmed email: ClearedNotified.
        let linked = user(&pool, 1674111).await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'linked@example.com' WHERE user_id = $1",
            linked,
        )
        .execute(&pool)
        .await?;
        crate::routes::test_support::set_github_email(&pool, linked, Some("gh@example.com")).await;
        let mut tx = pool.begin().await?;
        let outcome = clear_unless_sole_verified_email(&mut tx, linked).await?;
        tx.commit().await?;
        assert!(matches!(outcome, ClearOutcome::ClearedNotified { .. }));
        assert_eq!(settings(&pool, linked).await?.confirmed_email, None);
        let row = sqlx::query!(
            "SELECT e.text, e.recipient_override FROM notifications n
             JOIN notification_emails e USING (notification_id)
             WHERE n.user_id = $1 AND n.kind = 'security_email_changed'",
            linked,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            row.recipient_override.as_deref(),
            Some("linked@example.com")
        );
        assert!(
            row.text
                .as_deref()
                .is_some_and(|text| text.contains("linked@example.com")
                    && text.contains("removed")),
            "{:?}",
            row.text
        );

        // Only a pending request: Cleared, no row.
        let pending_only = user(&pool, 1674112).await?;
        save(&pool, pending_only, "pending-notice@example.com").await?;
        let mut tx = pool.begin().await?;
        let outcome = clear_unless_sole_verified_email(&mut tx, pending_only).await?;
        tx.commit().await?;
        assert!(matches!(outcome, ClearOutcome::Cleared));
        let rows: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM notifications
               WHERE user_id = $1 AND kind = 'security_email_changed'"#,
            pending_only,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(rows, 0);

        // Passkey-only refusal: Refused, email unchanged, no row.
        let native = user(&pool, 1674113).await?;
        sqlx::query!(
            "UPDATE users SET notification_email = 'native-notice@example.com' WHERE user_id = $1",
            native,
        )
        .execute(&pool)
        .await?;
        let mut tx = pool.begin().await?;
        let outcome = clear_unless_sole_verified_email(&mut tx, native).await?;
        tx.commit().await?;
        assert!(matches!(outcome, ClearOutcome::Refused));
        assert_eq!(
            settings(&pool, native).await?.confirmed_email.as_deref(),
            Some("native-notice@example.com")
        );
        let rows: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM notifications
               WHERE user_id = $1 AND kind = 'security_email_changed'"#,
            native,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(rows, 0);
        Ok(())
    }
}
