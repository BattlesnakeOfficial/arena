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
