//! Discord account linking (DEV-3011): identity only, not a login method.
//! One row per arena user; a link lets the #social-feed follower resolve
//! the user to a Discord id for @-mentions.

use color_eyre::eyre::Context as _;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DiscordIdentity {
    pub user_id: Uuid,
    pub discord_user_id: i64,
    pub discord_username: String,
    pub linked_at: chrono::DateTime<chrono::Utc>,
}

/// Result of attaching an OAuth-verified Discord identity.
#[derive(Debug)]
pub enum DiscordLinkOutcome {
    /// Newly linked, or the user's own row replaced (re-connect).
    Linked { identity: DiscordIdentity },
    /// Another arena account owns this Discord user id; nothing was written.
    OwnedByAnother,
}

/// Entry returned by the admin batch lookup.
#[derive(Debug)]
pub struct DiscordLinkLookupEntry {
    pub user_id: Uuid,
    pub username: String,
    pub discord_user_id: i64,
}

pub async fn get_by_user_id(pool: &PgPool, user_id: Uuid) -> cja::Result<Option<DiscordIdentity>> {
    sqlx::query_as!(
        DiscordIdentity,
        r#"
        SELECT
            user_id,
            discord_user_id,
            discord_username,
            linked_at
        FROM discord_identities
        WHERE user_id = $1
        "#,
        user_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch Discord identity by user id")
}

/// Attach or replace the user's link. `ON CONFLICT (user_id) DO UPDATE`
/// handles re-connect (including a different Discord id); a violation of
/// the *other* unique index (`discord_identities_discord_user_id_key`)
/// raises as an error instead of firing the DO UPDATE, which is how the
/// taken-id case surfaces as [`DiscordLinkOutcome::OwnedByAnother`].
pub async fn link(
    pool: &PgPool,
    user_id: Uuid,
    discord_user_id: i64,
    discord_username: &str,
) -> cja::Result<DiscordLinkOutcome> {
    let result = sqlx::query_as!(
        DiscordIdentity,
        r#"
        INSERT INTO discord_identities (user_id, discord_user_id, discord_username)
        VALUES ($1, $2, $3)
        ON CONFLICT (user_id) DO UPDATE SET
            discord_user_id = EXCLUDED.discord_user_id,
            discord_username = EXCLUDED.discord_username,
            linked_at = NOW()
        RETURNING user_id, discord_user_id, discord_username, linked_at
        "#,
        user_id,
        discord_user_id,
        discord_username,
    )
    .fetch_one(pool)
    .await;

    match result {
        Ok(identity) => Ok(DiscordLinkOutcome::Linked { identity }),
        Err(err) => {
            let report = cja::color_eyre::eyre::Report::new(err);
            if crate::tournament_match::is_unique_violation(
                &report,
                "discord_identities_discord_user_id_key",
            ) {
                Ok(DiscordLinkOutcome::OwnedByAnother)
            } else {
                Err(report.wrap_err("Failed to link Discord identity"))
            }
        }
    }
}

/// Delete the user's row; true if one existed.
pub async fn unlink(pool: &PgPool, user_id: Uuid) -> cja::Result<bool> {
    let result = sqlx::query!("DELETE FROM discord_identities WHERE user_id = $1", user_id)
        .execute(pool)
        .await
        .wrap_err("Failed to unlink Discord identity")?;
    Ok(result.rows_affected() > 0)
}

/// Case-insensitive batch lookup by arena username. Unlinked/unknown names
/// are absent.
pub async fn lookup_by_usernames(
    pool: &PgPool,
    usernames: &[String],
) -> cja::Result<Vec<DiscordLinkLookupEntry>> {
    // Case-fold the INPUT side here, not just the DB column: the contract is
    // case-insensitive on both sides, and a caller must not have to know the
    // SQL lowercases only `u.username`. Caught by the in-file test on the
    // first CI run that ever completed (PR #439 review r3) — mixed-case
    // input silently matched nothing.
    let usernames: Vec<String> = usernames.iter().map(|u| u.to_lowercase()).collect();
    sqlx::query_as!(
        DiscordLinkLookupEntry,
        r#"
        SELECT u.user_id, u.username, d.discord_user_id
        FROM users u
        JOIN discord_identities d ON d.user_id = u.user_id
        WHERE LOWER(u.username) = ANY($1::text[])
        ORDER BY u.username
        "#,
        &usernames
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to look up Discord links by usernames")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test helpers use the function forms (sqlx::query*/bind) on purpose:
    // local `cargo sqlx prepare` runs only --lib --bins, so macro queries
    // inside #[cfg(test)] would need test-only .sqlx entries CI can't get.
    async fn user(pool: &PgPool, name: &str) -> cja::Result<Uuid> {
        Ok(
            sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
                .bind(name)
                .fetch_one(pool)
                .await?,
        )
    }

    async fn discord_row(
        pool: &PgPool,
        uid: Uuid,
        discord_id: i64,
        username: &str,
    ) -> cja::Result<()> {
        sqlx::query(
            "INSERT INTO discord_identities (user_id, discord_user_id, discord_username) VALUES ($1, $2, $3)",
        )
        .bind(uid)
        .bind(discord_id)
        .bind(username)
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn count_identities(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM discord_identities")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_attaches_a_new_identity(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        let DiscordLinkOutcome::Linked { identity } = link(&pool, uid, 424_242, "mockuser").await?
        else {
            panic!("link refused")
        };
        assert_eq!(identity.user_id, uid);
        assert_eq!(identity.discord_user_id, 424_242);
        assert_eq!(identity.discord_username, "mockuser");
        let stored = get_by_user_id(&pool, uid).await?.unwrap();
        assert_eq!(stored.discord_user_id, 424_242);
        assert_eq!(stored.discord_username, "mockuser");
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_replaces_the_users_own_row_same_id(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        discord_row(&pool, uid, 424_242, "old").await?;
        let DiscordLinkOutcome::Linked { identity } = link(&pool, uid, 424_242, "new").await?
        else {
            panic!("link refused")
        };
        assert_eq!(identity.discord_username, "new");
        let stored = get_by_user_id(&pool, uid).await?.unwrap();
        assert_eq!(stored.discord_user_id, 424_242);
        assert_eq!(stored.discord_username, "new");
        assert_eq!(count_identities(&pool).await, 1);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_replaces_the_users_own_row_different_id(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        discord_row(&pool, uid, 424_242, "old").await?;
        let DiscordLinkOutcome::Linked { identity } = link(&pool, uid, 999_999, "other").await?
        else {
            panic!("link refused")
        };
        assert_eq!(identity.discord_user_id, 999_999);
        let stored = get_by_user_id(&pool, uid).await?.unwrap();
        assert_eq!(stored.discord_user_id, 999_999);
        assert_eq!(stored.discord_username, "other");
        assert_eq!(count_identities(&pool).await, 1);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_refuses_when_the_discord_id_belongs_to_another_user(
        pool: PgPool,
    ) -> cja::Result<()> {
        let a = user(&pool, "a").await?;
        let b = user(&pool, "b").await?;
        discord_row(&pool, b, 424_242, "b-user").await?;
        assert!(matches!(
            link(&pool, a, 424_242, "a-user").await?,
            DiscordLinkOutcome::OwnedByAnother
        ));
        assert!(get_by_user_id(&pool, a).await?.is_none());
        assert_eq!(
            get_by_user_id(&pool, b).await?.unwrap().discord_username,
            "b-user"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn link_replacing_onto_a_taken_id_is_owned_by_another(pool: PgPool) -> cja::Result<()> {
        // The user's UPDATE lands on a discord id another account owns.
        let a = user(&pool, "a").await?;
        let b = user(&pool, "b").await?;
        discord_row(&pool, a, 111_111, "a-old").await?;
        discord_row(&pool, b, 222_222, "b-old").await?;
        assert!(matches!(
            link(&pool, a, 222_222, "a-new").await?,
            DiscordLinkOutcome::OwnedByAnother
        ));
        // a's row is unchanged.
        assert_eq!(
            get_by_user_id(&pool, a).await?.unwrap().discord_user_id,
            111_111
        );
        assert_eq!(
            get_by_user_id(&pool, b).await?.unwrap().discord_user_id,
            222_222
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unlink_true_then_false(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "native").await?;
        assert!(!unlink(&pool, uid).await?);
        discord_row(&pool, uid, 424_242, "mockuser").await?;
        assert!(unlink(&pool, uid).await?);
        assert!(get_by_user_id(&pool, uid).await?.is_none());
        assert!(!unlink(&pool, uid).await?);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn lookup_by_usernames_is_case_insensitive_and_omits_unlinked(
        pool: PgPool,
    ) -> cja::Result<()> {
        let linked = user(&pool, "linkeduser").await?;
        let unlinked = user(&pool, "unlinkeduser").await?;
        discord_row(&pool, linked, 424_242, "linked-discord").await?;
        let another = user(&pool, "aaauser").await?;
        discord_row(&pool, another, 111_111, "aaa-discord").await?;
        let _ = unlinked;

        let entries = lookup_by_usernames(
            &pool,
            &[
                "linkeduser".to_string(),
                "UNLINKEDUSER".to_string(),
                "ghost".to_string(),
            ],
        )
        .await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].user_id, linked);
        assert_eq!(entries[0].username, "linkeduser");
        assert_eq!(entries[0].discord_user_id, 424_242);

        // Case-insensitive.
        let entries = lookup_by_usernames(&pool, &["LINKEDUSER".to_string()]).await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].user_id, linked);

        // Ordered by username.
        let entries =
            lookup_by_usernames(&pool, &["linkeduser".to_string(), "aaauser".to_string()]).await?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].username, "aaauser");
        assert_eq!(entries[1].username, "linkeduser");
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn lookup_omits_users_unlinked_after_linking(pool: PgPool) -> cja::Result<()> {
        let uid = user(&pool, "waslinked").await?;
        discord_row(&pool, uid, 424_242, "mockuser").await?;
        unlink(&pool, uid).await?;
        let entries = lookup_by_usernames(&pool, &["waslinked".to_string()]).await?;
        assert!(entries.is_empty());
        Ok(())
    }
}
