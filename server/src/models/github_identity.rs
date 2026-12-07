//! GitHub profile lookup and login-method attachment/removal (DEV-2854).
//! Removal preserves the last-login-method invariant shared with passkeys.

use color_eyre::eyre::Context as _;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

/// A user's linked GitHub account. Mirrors GitHub's current view of the
/// user (login/avatar/name/email refresh on every login); `users.username`
/// is the arena-owned handle and never follows it (decision 5).
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GithubIdentity {
    pub user_id: Uuid,
    pub github_id: i64,
    pub github_login: String,
    pub github_avatar_url: Option<String>,
    pub github_name: Option<String>,
    pub github_email: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

pub async fn get_by_user_id(pool: &PgPool, user_id: Uuid) -> cja::Result<Option<GithubIdentity>> {
    sqlx::query_as!(
        GithubIdentity,
        r#"
        SELECT
            user_id,
            github_id,
            github_login,
            github_avatar_url,
            github_name,
            github_email,
            created_at,
            updated_at
        FROM github_identities
        WHERE user_id = $1
        "#,
        user_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch GitHub identity by user id")
}

pub async fn get_by_github_id(
    pool: &PgPool,
    github_id: i64,
) -> cja::Result<Option<GithubIdentity>> {
    sqlx::query_as!(
        GithubIdentity,
        r#"
        SELECT
            user_id,
            github_id,
            github_login,
            github_avatar_url,
            github_name,
            github_email,
            created_at,
            updated_at
        FROM github_identities
        WHERE github_id = $1
        "#,
        github_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch GitHub identity by GitHub id")
}

/// Result of attaching an OAuth-verified identity; no account merging.
#[derive(Debug)]
pub enum LinkOutcome {
    /// Newly attached or refreshed for the same owner.
    Linked { identity: GithubIdentity },
    /// Another arena account owns this GitHub id; nothing was written.
    OwnedByAnother,
}

/// Result of removing GitHub, under the last-method and email guards.
#[derive(Debug, PartialEq, Eq)]
pub enum UnlinkOutcome {
    /// Deleted identity; retain the handle for its security notice.
    Unlinked { github_login: String },
    /// No passkeys remain; GitHub is the last login method.
    RefusedLastLoginMethod,
    /// Decision 4: dropping GitHub needs a verified recovery email too.
    RefusedNoVerifiedEmail,
    /// No identity (or no user) exists.
    NotFound,
}

/// Attach or refresh in the caller's transaction so the security notice is
/// atomic with the addition. The unique index arbitrates concurrent links:
/// empty RETURNING detects another owner. A different identity already held
/// by this user raises github_identities_pkey for the route to classify.
pub async fn link_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    github_user: &crate::github::auth::GitHubUser,
) -> cja::Result<LinkOutcome> {
    let identity = sqlx::query_as!(
        GithubIdentity,
        r#"
        INSERT INTO github_identities (user_id, github_id, github_login,
                                       github_avatar_url, github_name, github_email)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (github_id) DO UPDATE SET
            github_login = EXCLUDED.github_login,
            github_avatar_url = EXCLUDED.github_avatar_url,
            github_name = EXCLUDED.github_name,
            github_email = EXCLUDED.github_email
        WHERE github_identities.user_id = $1
        RETURNING user_id, github_id, github_login, github_avatar_url,
                  github_name, github_email, created_at, updated_at
        "#,
        user_id,
        github_user.id,
        github_user.login,
        github_user.avatar_url,
        github_user.name,
        github_user.email,
    )
    .fetch_optional(&mut **tx)
    .await
    .wrap_err("Failed to link GitHub identity")?;
    Ok(match identity {
        Some(identity) => LinkOutcome::Linked { identity },
        None => LinkOutcome::OwnedByAnother,
    })
}

/// Remove GitHub in a model-owned transaction. Like passkey::revoke, lock
/// the users row FIRST and ALONE, then read every guard in separate statements.
/// This preserves lock order and gives guards post-wait READ COMMITTED
/// snapshots (a subquery fused into the lock would retain a stale snapshot).
pub async fn unlink(pool: &PgPool, user_id: Uuid) -> cja::Result<UnlinkOutcome> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin GitHub unlink")?;
    let locked = sqlx::query_scalar!(
        "SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE",
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock user for GitHub unlink")?;
    if locked.is_none() {
        return Ok(UnlinkOutcome::NotFound);
    }
    let Some(github_login) = sqlx::query_scalar!(
        "SELECT github_login FROM github_identities WHERE user_id = $1",
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to fetch GitHub identity for unlink")?
    else {
        return Ok(UnlinkOutcome::NotFound);
    };
    let verified = sqlx::query_scalar!(
        "SELECT notification_email FROM users WHERE user_id = $1",
        user_id
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to fetch verified email for unlink")?;
    let passkeys = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "passkeys!" FROM passkey_credentials WHERE user_id = $1"#,
        user_id
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to count passkeys for unlink")?;
    if passkeys == 0 {
        return Ok(UnlinkOutcome::RefusedLastLoginMethod);
    }
    if verified.is_none() {
        return Ok(UnlinkOutcome::RefusedNoVerifiedEmail);
    }
    sqlx::query!("DELETE FROM github_identities WHERE user_id = $1", user_id)
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to unlink GitHub identity")?;
    tx.commit()
        .await
        .wrap_err("Failed to commit GitHub unlink")?;
    Ok(UnlinkOutcome::Unlinked { github_login })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{github::auth::GitHubUser, models::passkey};

    async fn user(pool: &PgPool, name: &str) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
            name
        )
        .fetch_one(pool)
        .await?)
    }

    async fn link_row(pool: &PgPool, uid: Uuid, id: i64) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, $3)",
            uid,
            id,
            format!("gh-{id}")
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn passkey_row(pool: &PgPool, uid: Uuid) -> cja::Result<()> {
        assert!(matches!(
            passkey::insert_credential(pool, uid, "cred", &serde_json::json!({}), "Key").await?,
            passkey::InsertOutcome::Inserted { .. }
        ));
        Ok(())
    }

    async fn set_email(pool: &PgPool, uid: Uuid, email: Option<&str>) -> cja::Result<()> {
        sqlx::query!(
            "UPDATE users SET notification_email = $2 WHERE user_id = $1",
            uid,
            email
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    fn github_user(id: i64, login: &str) -> GitHubUser {
        GitHubUser {
            id,
            login: login.into(),
            avatar_url: "https://example.com/avatar.png".into(),
            name: Some("Name".into()),
            email: Some("github@example.com".into()),
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_tx_attaches_a_new_identity(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        let mut tx = pool.begin().await?;
        let LinkOutcome::Linked { identity } =
            link_tx(&mut tx, uid, &github_user(101, "new-login")).await?
        else {
            panic!("link refused")
        };
        assert_eq!(identity.user_id, uid);
        tx.commit().await?;
        let stored = get_by_user_id(&pool, uid).await?.unwrap();
        assert_eq!(stored.github_id, 101);
        assert_eq!(stored.github_login, "new-login");
        assert_eq!(
            stored.github_avatar_url.as_deref(),
            Some("https://example.com/avatar.png")
        );
        assert_eq!(stored.github_name.as_deref(), Some("Name"));
        assert_eq!(stored.github_email.as_deref(), Some("github@example.com"));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_tx_refreshes_when_already_linked_to_the_same_user(
        pool: PgPool,
    ) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        link_row(&pool, uid, 101).await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            link_tx(&mut tx, uid, &github_user(101, "refreshed")).await?,
            LinkOutcome::Linked { .. }
        ));
        tx.commit().await?;
        let identity = get_by_user_id(&pool, uid).await?.unwrap();
        assert_eq!(identity.github_login, "refreshed");
        assert_eq!(identity.github_name.as_deref(), Some("Name"));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_tx_refuses_when_the_github_id_belongs_to_another_user(
        pool: PgPool,
    ) -> cja::Result<()> {
        let a = user(&pool, "a").await?;
        let b = user(&pool, "b").await?;
        link_row(&pool, b, 101).await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            link_tx(&mut tx, a, &github_user(101, "changed")).await?,
            LinkOutcome::OwnedByAnother
        ));
        tx.commit().await?;
        assert!(get_by_user_id(&pool, a).await?.is_none());
        assert_eq!(
            get_by_user_id(&pool, b).await?.unwrap().github_login,
            "gh-101"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_tx_pkey_conflict_when_the_user_already_holds_a_different_identity(
        pool: PgPool,
    ) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        link_row(&pool, uid, 101).await?;
        let mut tx = pool.begin().await?;
        let error = link_tx(&mut tx, uid, &github_user(102, "second"))
            .await
            .unwrap_err();
        assert!(crate::tournament_match::is_unique_violation(
            &error,
            "github_identities_pkey"
        ));
        tx.rollback().await?;
        assert_eq!(get_by_user_id(&pool, uid).await?.unwrap().github_id, 101);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unlink_round_trip(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        link_row(&pool, uid, 101).await?;
        passkey_row(&pool, uid).await?;
        set_email(&pool, uid, Some("verified@example.com")).await?;
        assert_eq!(
            unlink(&pool, uid).await?,
            UnlinkOutcome::Unlinked {
                github_login: "gh-101".into()
            }
        );
        assert!(get_by_user_id(&pool, uid).await?.is_none());
        assert_eq!(passkey::credentials_for_user(&pool, uid).await?.len(), 1);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unlink_refuses_the_last_login_method(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        link_row(&pool, uid, 101).await?;
        set_email(&pool, uid, Some("verified@example.com")).await?;
        assert_eq!(
            unlink(&pool, uid).await?,
            UnlinkOutcome::RefusedLastLoginMethod
        );
        assert!(get_by_user_id(&pool, uid).await?.is_some());
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unlink_refuses_without_a_verified_email(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        link_row(&pool, uid, 101).await?;
        passkey_row(&pool, uid).await?;
        set_email(&pool, uid, None).await?;
        assert_eq!(
            unlink(&pool, uid).await?,
            UnlinkOutcome::RefusedNoVerifiedEmail
        );
        assert!(get_by_user_id(&pool, uid).await?.is_some());
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unlink_not_found_without_an_identity(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        passkey_row(&pool, uid).await?;
        set_email(&pool, uid, Some("verified@example.com")).await?;
        assert_eq!(unlink(&pool, uid).await?, UnlinkOutcome::NotFound);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unlink_refusal_precedence_is_last_method_first(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        link_row(&pool, uid, 101).await?;
        assert_eq!(
            unlink(&pool, uid).await?,
            UnlinkOutcome::RefusedLastLoginMethod
        );
        assert!(get_by_user_id(&pool, uid).await?.is_some());
        Ok(())
    }
}
