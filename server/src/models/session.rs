use color_eyre::eyre::{Context as _, eyre};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::github::auth::GitHubUser;
use crate::models::user::User;

/// Session model for the application
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Session {
    pub session_id: Uuid,
    pub user_id: Option<Uuid>,
    pub github_oauth_state: Option<String>,
    pub discord_oauth_state: Option<String>,
    pub flash_message: Option<String>,
    pub flash_type: Option<String>,
    pub is_cli_auth: bool,
    pub github_link_intent: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

// Constant for session cookie name
pub const SESSION_COOKIE_NAME: &str = "arena_session_id";
// Default session expiration in seconds (30 days)
pub const SESSION_EXPIRATION_SECONDS: i64 = 60 * 60 * 24 * 30;

/// Rows deleted per DELETE statement in [`clean_expired_sessions`]. Bounded
/// so no single statement locks a large slice of the expired backlog.
pub const SESSION_PRUNE_BATCH_ROWS: i64 = 10_000;
/// Batches per prune run. 50 × 10k = 500k rows/hour; the 1.02M-row prod
/// backlog drains in ~2–3 runs.
pub const SESSION_PRUNE_MAX_BATCHES: usize = 50;

// Flash message types as constants
pub const FLASH_TYPE_SUCCESS: &str = "success";
pub const FLASH_TYPE_ERROR: &str = "error";
pub const FLASH_TYPE_INFO: &str = "info";
pub const FLASH_TYPE_WARNING: &str = "warning";
pub const FLASH_TYPE_PRIMARY: &str = "primary";

impl Session {
    /// Get the CSS class for the flash message
    pub fn flash_class(&self) -> &'static str {
        match self.flash_type.as_deref() {
            Some(FLASH_TYPE_SUCCESS) => "alert alert-success",
            Some(FLASH_TYPE_ERROR) => "alert alert-danger",
            Some(FLASH_TYPE_INFO) => "alert alert-info",
            Some(FLASH_TYPE_WARNING) => "alert alert-warning",
            Some(FLASH_TYPE_PRIMARY) | Some(_) => "alert alert-primary",
            None => "",
        }
    }
}

/// Create a new session
///
/// Creates a new anonymous session with no user attached.
pub async fn create_session(pool: &PgPool) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        INSERT INTO sessions (github_oauth_state, flash_message, flash_type)
        VALUES (NULL, NULL, NULL)
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to create new session")?;

    Ok(session)
}

/// Get a session by ID
#[allow(dead_code)]
pub async fn get_active_session_by_id(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<Session>> {
    let session = sqlx::query_as!(
        Session,
        r#"
        SELECT
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        FROM sessions
        WHERE
            session_id = $1
            AND expires_at > NOW()
        "#,
        session_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch session from database")?;

    Ok(session)
}

/// Set a flash message on a session
pub async fn set_flash_message(
    pool: &PgPool,
    session_id: Uuid,
    message: String,
    flash_type: &str,
) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            flash_message = $2,
            flash_type = $3
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id,
        message,
        flash_type
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to set flash message for session")?;

    Ok(session)
}

/// Set an error flash and its associated form draft atomically.
pub async fn set_error_flash_with_form_data(
    pool: &PgPool,
    session_id: Uuid,
    message: String,
    form_data: serde_json::Value,
) -> cja::Result<()> {
    let result = sqlx::query!(
        r#"
        UPDATE sessions
        SET flash_message = $2,
            flash_type = $3,
            pending_form_data = $4
        WHERE session_id = $1
        "#,
        session_id,
        message,
        FLASH_TYPE_ERROR,
        form_data
    )
    .execute(pool)
    .await
    .wrap_err("Failed to set error flash and form data for session")?;

    if result.rows_affected() == 0 {
        return Err(eyre!("Session {session_id} not found"));
    }

    Ok(())
}

/// Take and clear a pending form draft in one locked update.
pub async fn take_pending_form_data(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<serde_json::Value>> {
    let row = sqlx::query_scalar!(
        r#"
        WITH pending AS (
            SELECT pending_form_data
            FROM sessions
            WHERE session_id = $1
            FOR UPDATE
        )
        UPDATE sessions s
        SET pending_form_data = NULL
        FROM pending
        WHERE s.session_id = $1
        RETURNING pending.pending_form_data AS "pending_form_data?"
        "#,
        session_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to take pending form data for session")?;

    Ok(row.flatten())
}

/// Remember where to send the user after a successful login.
/// Only "/oauth/authorize" paths, "/welcome-back", "/challenges/{slug}" paths
/// (a guest's sign-in CTA on a Challenge run page stores the canonical
/// registry slug), unlisted tournament pages, and
/// "/settings/notification-email/confirm?token=…" (the emailed verification
/// link, DEV-2971) may be stored; login completion checks the same allowlist
/// before redirecting.
pub async fn set_post_login_redirect(
    pool: &PgPool,
    session_id: Uuid,
    path: String,
) -> cja::Result<()> {
    let result = sqlx::query!(
        r#"
        UPDATE sessions
        SET post_login_redirect = $2
        WHERE session_id = $1
        "#,
        session_id,
        path
    )
    .execute(pool)
    .await
    .wrap_err("Failed to set post-login redirect for session")?;

    if result.rows_affected() == 0 {
        return Err(eyre!("Session {session_id} not found"));
    }

    Ok(())
}

/// Atomically read-and-clear the saved post-login path (`None` when unset).
pub async fn take_post_login_redirect(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<String>> {
    let row = sqlx::query_scalar!(
        r#"
        WITH pending AS (
            SELECT post_login_redirect
            FROM sessions
            WHERE session_id = $1
            FOR UPDATE
        )
        UPDATE sessions s
        SET post_login_redirect = NULL
        FROM pending
        WHERE s.session_id = $1
        RETURNING pending.post_login_redirect AS "post_login_redirect?"
        "#,
        session_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to take post-login redirect for session")?;

    Ok(row.flatten())
}

/// Drop any saved post-login path (called by the login initiator when the
/// login was NOT started by /oauth/authorize, so stale consents can't hijack
/// a later login).
pub async fn clear_post_login_redirect(pool: &PgPool, session_id: Uuid) -> cja::Result<()> {
    sqlx::query!(
        r#"
        UPDATE sessions
        SET post_login_redirect = NULL
        WHERE session_id = $1
        "#,
        session_id
    )
    .execute(pool)
    .await
    .wrap_err("Failed to clear post-login redirect for session")?;

    Ok(())
}

/// The verified GitHub identity of an anonymous signup whose login collided
/// with an existing username (DEV-2852), stashed on the session between the
/// OAuth callback redirect and the pick-a-username prompt's POST. Carries
/// the five `GitHubUser` fields plus `is_cli_auth` — the callback captures
/// that bit before `clear_github_oauth_state` resets it on the session row,
/// so the ceremony's CLI-ness survives the stash. This is ceremony state,
/// not account state (same home as `github_oauth_state`,
/// `post_login_redirect`, `pending_form_data`); `rotate_session` never
/// carries it (the pending is consumed before rotation) and logout clears
/// it (see [`disassociate_user_from_session`]).
#[derive(Debug, Serialize, Deserialize)]
pub struct PendingGithubSignup {
    pub github_id: i64,
    pub github_login: String,
    pub github_name: Option<String>,
    pub github_email: Option<String>,
    pub github_avatar_url: String,
    /// The login ceremony was a CLI auth: completing the prompt must still
    /// mint the `arena-cli` token (the callback's `is_cli_auth` bit,
    /// captured before `clear_github_oauth_state` reset it).
    pub is_cli_auth: bool,
}

impl From<&PendingGithubSignup> for GitHubUser {
    fn from(pending: &PendingGithubSignup) -> Self {
        // `is_cli_auth` is dropped in this direction: it belongs to the
        // session ceremony, not the GitHub identity. (`GitHubUser` isn't
        // Clone, hence the explicit reverse mapping — the callback builds
        // the pending BEFORE `login_with_github` consumes the GitHubUser.)
        GitHubUser {
            id: pending.github_id,
            login: pending.github_login.clone(),
            name: pending.github_name.clone(),
            email: pending.github_email.clone(),
            avatar_url: pending.github_avatar_url.clone(),
        }
    }
}

/// Store a pending GitHub signup on the session (replaces any existing one).
pub async fn set_pending_github_signup(
    pool: &PgPool,
    session_id: Uuid,
    pending: &PendingGithubSignup,
) -> cja::Result<()> {
    let value =
        serde_json::to_value(pending).wrap_err("Failed to serialize pending GitHub signup")?;
    sqlx::query!(
        "UPDATE sessions SET pending_github_signup = $2 WHERE session_id = $1",
        session_id,
        value,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to set pending GitHub signup")?;
    Ok(())
}

/// Read the pending GitHub signup without consuming it (`None` when unset
/// or the JSON is corrupt — corrupt JSON renders the prompt's "expired"
/// path, the safest outcome).
pub async fn get_pending_github_signup(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<PendingGithubSignup>> {
    let row = sqlx::query_scalar!(
        r#"SELECT pending_github_signup AS "pending?" FROM sessions WHERE session_id = $1"#,
        session_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch pending GitHub signup")?;
    Ok(row
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok()))
}

/// Atomically read-and-clear the pending GitHub signup (`None` when unset),
/// the same locked-update shape as [`take_post_login_redirect`]: a
/// double-POST resolves to exactly one completion. Corrupt JSON is
/// consumed-and-dropped (`None`) — the prompt's "expired" path.
pub async fn take_pending_github_signup(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<PendingGithubSignup>> {
    let row = sqlx::query_scalar!(
        r#"
        WITH pending AS (
            SELECT pending_github_signup
            FROM sessions
            WHERE session_id = $1
            FOR UPDATE
        )
        UPDATE sessions s
        SET pending_github_signup = NULL
        FROM pending
        WHERE s.session_id = $1
        RETURNING pending.pending_github_signup AS "pending?"
        "#,
        session_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to take pending GitHub signup")?;
    Ok(row
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok()))
}

/// Clear a flash message from a session
pub async fn clear_flash_message(pool: &PgPool, session_id: Uuid) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            flash_message = NULL,
            flash_type = NULL
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to clear flash message for session")?;

    Ok(session)
}

/// Get a session with the user data
pub async fn get_session_with_user(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Option<(Session, Option<User>)>> {
    let result = sqlx::query!(
        r#"
        SELECT
            s.session_id,
            s.user_id,
            s.github_oauth_state,
            s.discord_oauth_state,
            s.flash_message,
            s.flash_type,
            s.is_cli_auth,
            s.github_link_intent,
            s.created_at,
            s.updated_at,
            s.expires_at,
            u.user_id as "user_user_id?",
            u.username as "username?",
            gi.github_avatar_url as "avatar_url?",
            u.display_name as "display_name?",
            u.pronouns as "pronouns?",
            u.country as "country?",
            u.backstory as "backstory?",
            u.is_admin as "is_admin?",
            u.site_theme as "site_theme?",
            u.theater_theme as "theater_theme?",
            u.created_at as "user_created_at?",
            u.updated_at as "user_updated_at?"
        FROM sessions s
        LEFT JOIN users u ON s.user_id = u.user_id
        LEFT JOIN github_identities gi ON gi.user_id = u.user_id
        WHERE
            s.session_id = $1
            AND s.expires_at > NOW()
        "#,
        session_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch session with user from database")?;

    match result {
        Some(row) => {
            let session = Session {
                session_id: row.session_id,
                user_id: row.user_id,
                github_oauth_state: row.github_oauth_state,
                discord_oauth_state: row.discord_oauth_state,
                flash_message: row.flash_message,
                flash_type: row.flash_type,
                is_cli_auth: row.is_cli_auth,
                github_link_intent: row.github_link_intent,
                created_at: row.created_at,
                updated_at: row.updated_at,
                expires_at: row.expires_at,
            };

            let user = if let Some(user_id) = row.user_user_id {
                // Check that we have the required fields to construct a user
                let username = row
                    .username
                    .ok_or_else(|| eyre!("Username is missing for user"))?;
                let user_created_at = row
                    .user_created_at
                    .ok_or_else(|| eyre!("User created_at timestamp is missing"))?;
                let user_updated_at = row
                    .user_updated_at
                    .ok_or_else(|| eyre!("User updated_at timestamp is missing"))?;

                Some(User {
                    user_id,
                    username,
                    avatar_url: row.avatar_url,
                    display_name: row.display_name,
                    pronouns: row.pronouns.unwrap_or_default(),
                    country: row.country.unwrap_or_default(),
                    backstory: row.backstory.unwrap_or_default(),
                    is_admin: row.is_admin.unwrap_or(false),
                    site_theme: row.site_theme.unwrap_or_else(|| "system".to_string()),
                    theater_theme: row.theater_theme.unwrap_or_else(|| "dark".to_string()),
                    created_at: user_created_at,
                    updated_at: user_updated_at,
                })
            } else {
                None
            };

            Ok(Some((session, user)))
        }
        None => Ok(None),
    }
}

/// Set GitHub OAuth state and CLI auth flag for a session.
/// A login ceremony always resets any link intent.
pub async fn set_github_oauth_state_with_cli(
    pool: &PgPool,
    session_id: Uuid,
    oauth_state: String,
    is_cli_auth: bool,
) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            github_oauth_state = $2,
            is_cli_auth = $3,
            github_link_intent = FALSE
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id,
        oauth_state,
        is_cli_auth
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to set GitHub OAuth state for session")?;

    Ok(session)
}

/// Set OAuth state for a link ceremony: attach to the signed-in user.
/// Forces CLI auth off; login and clear always reset the link bit so it
/// cannot outlive its OAuth state.
pub async fn set_github_oauth_state_for_link(
    pool: &PgPool,
    session_id: Uuid,
    oauth_state: String,
) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            github_oauth_state = $2,
            is_cli_auth = FALSE,
            github_link_intent = TRUE
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id,
        oauth_state
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to set GitHub OAuth state for session")?;

    Ok(session)
}

/// Clear GitHub OAuth state and both ceremony flags for a session.
pub async fn clear_github_oauth_state(pool: &PgPool, session_id: Uuid) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            github_oauth_state = NULL,
            github_link_intent = FALSE,
            is_cli_auth = FALSE
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to clear GitHub OAuth state for session")?;

    Ok(session)
}

/// Set the CSRF state for a Discord connect ceremony (DEV-3011). The
/// ceremony is always a link ceremony (attach to the signed-in user), so
/// there is no intent bit: the callback requires a signed-in session.
pub async fn set_discord_oauth_state(
    pool: &PgPool,
    session_id: Uuid,
    oauth_state: String,
) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            discord_oauth_state = $2
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id,
        oauth_state
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to set Discord OAuth state for session")?;

    Ok(session)
}

/// Clear the Discord OAuth state (single use).
pub async fn clear_discord_oauth_state(pool: &PgPool, session_id: Uuid) -> cja::Result<Session> {
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            discord_oauth_state = NULL
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to clear Discord OAuth state for session")?;

    Ok(session)
}

/// Rotate the session at login (DEV-2185): insert a fresh row for `user_id`
/// carrying over the old session's post-login redirect, then delete the old
/// row — one transaction, so the old session id dies with the request and
/// the carried state can't be stranded.
///
/// `pending_form_data` is deliberately NOT carried: the draft belongs to
/// whoever was signed in on the old row (its only writer is the
/// authenticated battlesnake form), and today's login clears it so a
/// shared browser can't leak one user's draft to the next. The new row
/// starts with NULL, preserving that. The caller must set the session
/// cookie to the returned session in the same response (see
/// [`crate::routes::auth::build_session_cookie`]).
pub async fn rotate_session(
    pool: &PgPool,
    old_session_id: Uuid,
    user_id: Uuid,
) -> cja::Result<Session> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin session rotation tx")?;

    let session = rotate_session_in_tx(&mut tx, old_session_id, user_id, RotationSource::Provider)
        .await?
        .ok_or_else(|| eyre!("Session {old_session_id} not found for rotation"))?;
    tx.commit().await?;
    Ok(session)
}

pub enum RotationSource {
    Provider,
    Passkey { expected_user_id: Option<Uuid> },
}

/// Caller must roll back on None, including expiry after the insert.
pub async fn rotate_session_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    old_session_id: Uuid,
    user_id: Uuid,
    source: RotationSource,
) -> cja::Result<Option<Session>> {
    let carried = sqlx::query!(
        "SELECT post_login_redirect FROM sessions WHERE session_id = $1 FOR UPDATE",
        old_session_id
    )
    .fetch_optional(&mut **tx)
    .await
    .wrap_err("Failed to read old session for rotation")?;

    let Some(carried) = carried else {
        return Ok(None);
    };

    if let RotationSource::Passkey { expected_user_id } = source
        && !sqlx::query_scalar::<_, bool>(
            "SELECT user_id IS NOT DISTINCT FROM $2
            AND expires_at>clock_timestamp()
            FROM sessions
            WHERE session_id=$1",
        )
        .bind(old_session_id)
        .bind(expected_user_id)
        .fetch_one(&mut **tx)
        .await?
    {
        return Ok(None);
    }
    let session = sqlx::query_as!(
        Session,
        r#"
        INSERT INTO sessions (user_id, post_login_redirect, expires_at)
        VALUES ($1, $2, NOW() + make_interval(secs => $3))
        RETURNING
            session_id, user_id, github_oauth_state, discord_oauth_state,
            flash_message, flash_type,
            is_cli_auth, github_link_intent, created_at, updated_at, expires_at
        "#,
        user_id,
        carried.post_login_redirect,
        SESSION_EXPIRATION_SECONDS as f64,
    )
    .fetch_one(&mut **tx)
    .await
    .wrap_err("Failed to create rotated session")?;

    let deleted = match source {
        RotationSource::Provider => {
            sqlx::query!("DELETE FROM sessions WHERE session_id = $1", old_session_id)
                .execute(&mut **tx)
                .await?
        }
        RotationSource::Passkey { expected_user_id } => {
            sqlx::query(
                "DELETE FROM sessions
            WHERE session_id=$1
            AND user_id IS NOT DISTINCT FROM $2
            AND expires_at>clock_timestamp()",
            )
            .bind(old_session_id)
            .bind(expected_user_id)
            .execute(&mut **tx)
            .await?
        }
    };
    Ok((deleted.rows_affected() == 1).then_some(session))
}

pub async fn passkey_flash(pool: &PgPool, id: Uuid, message: &str, kind: &str) -> cja::Result<()> {
    sqlx::query(
        "UPDATE sessions
            SET flash_message=$2, flash_type=$3
            WHERE session_id=$1
            RETURNING session_id",
    )
    .bind(id)
    .bind(message)
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(())
}

/// Disassociate a user from a session (logout)
pub async fn disassociate_user_from_session(
    pool: &PgPool,
    session_id: Uuid,
) -> cja::Result<Session> {
    let mut tx = pool.begin().await?;
    let session = sqlx::query_as!(
        Session,
        r#"
        UPDATE sessions
        SET
            user_id = NULL,
            github_oauth_state = NULL,
            discord_oauth_state = NULL,
            pending_form_data = NULL,
            pending_github_signup = NULL,
            pending_recovery = NULL,
            post_login_redirect = NULL,
            github_link_intent = FALSE,
            is_cli_auth = FALSE,
            expires_at = NOW() + INTERVAL '1 hour'
        WHERE session_id = $1
        RETURNING
            session_id,
            user_id,
            github_oauth_state,
            discord_oauth_state,
            flash_message,
            flash_type,
            is_cli_auth,
            github_link_intent,
            created_at,
            updated_at,
            expires_at
        "#,
        session_id
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to disassociate user from session")?;

    sqlx::query("DELETE FROM webauthn_challenges WHERE session_id=$1")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(session)
}

/// Delete expired sessions in bounded batches. `ORDER BY expires_at` keeps
/// the subselect an index scan that touches only the rows it deletes
/// (ORDER BY ctid here forces a seq scan + sort of the whole expired set
/// per batch); `FOR UPDATE SKIP LOCKED` makes concurrent prune instances
/// partition the backlog instead of contending.
pub async fn clean_expired_sessions(
    pool: &PgPool,
    batch_rows: i64,
    max_batches: usize,
) -> cja::Result<u64> {
    let mut total = 0u64;
    for _ in 0..max_batches {
        let result = sqlx::query!(
            r#"
            DELETE FROM sessions
            WHERE ctid IN (
                SELECT ctid FROM sessions
                WHERE expires_at < NOW()
                ORDER BY expires_at
                LIMIT $1
                FOR UPDATE SKIP LOCKED
            )
            "#,
            batch_rows
        )
        .execute(pool)
        .await
        .wrap_err("Failed to clean expired sessions")?;
        let deleted = result.rows_affected();
        total += deleted;
        // Short batch = backlog empty OR another prune instance is holding
        // rows (SKIP LOCKED). Either way this run is done; the concurrent
        // instance or the next hourly run finishes the work.
        if deleted < batch_rows as u64 {
            break;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod pending_form_data_tests {
    use super::{
        clean_expired_sessions, create_session, disassociate_user_from_session,
        get_active_session_by_id, rotate_session, set_error_flash_with_form_data,
        set_github_oauth_state_for_link, take_pending_form_data,
    };
    use sqlx::PgPool;
    use uuid::Uuid;

    /// Logout must destroy the state that binds a link to its starting user.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn logout_clears_github_ceremony_state(pool: PgPool) -> cja::Result<()> {
        let uid = seed_user(&pool, "logout-link").await?;
        let anonymous = create_session(&pool).await?;
        set_github_oauth_state_for_link(&pool, anonymous.session_id, "old-link-state".into())
            .await?;
        let signed_in = rotate_session(&pool, anonymous.session_id, uid).await?;
        assert!(signed_in.github_oauth_state.is_none());
        assert!(!signed_in.github_link_intent);
        assert!(!signed_in.is_cli_auth);
        set_github_oauth_state_for_link(&pool, signed_in.session_id, "link-state".into()).await?;
        disassociate_user_from_session(&pool, signed_in.session_id).await?;
        let session = get_active_session_by_id(&pool, signed_in.session_id)
            .await?
            .expect("row survives logout");
        assert!(session.user_id.is_none());
        assert!(session.github_oauth_state.is_none());
        assert!(!session.is_cli_auth);
        assert!(!session.github_link_intent);
        assert!(
            get_active_session_by_id(&pool, anonymous.session_id)
                .await?
                .is_none()
        );
        Ok(())
    }

    async fn seed_user(pool: &PgPool, login: &str) -> cja::Result<Uuid> {
        let user_id: Uuid =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
                .bind(login)
                .fetch_one(pool)
                .await?;

        Ok(user_id)
    }

    /// A logout does not delete the session row or the session cookie: it only
    /// nulls `user_id`, and the next login rotates to a fresh row. A form
    /// draft written by the user who just logged out must therefore not survive
    /// into the next user's session, or a shared browser hands one person's
    /// unsaved snake name/URL to the next person who signs in.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn logout_clears_the_previous_users_form_draft(pool: PgPool) -> cja::Result<()> {
        let alice = seed_user(&pool, "alice").await?;
        let bob = seed_user(&pool, "bob").await?;

        let anon = create_session(&pool).await?;
        let alice_session = rotate_session(&pool, anon.session_id, alice).await?;

        // Alice's create form fails validation, so her input is parked on the session.
        set_error_flash_with_form_data(
            &pool,
            alice_session.session_id,
            "You already have a battlesnake named Secret Snake".to_string(),
            serde_json::json!({
                "target": "New",
                "form": {
                    "name": "Secret Snake",
                    "url": "https://alice-private.example.com",
                    "visibility": "private",
                    "tag_ids": []
                }
            }),
        )
        .await?;

        // Alice logs out without ever revisiting the form, then Bob signs in on
        // the same browser: logout keeps the row anonymous and Bob's login
        // rotates it to a fresh session row.
        disassociate_user_from_session(&pool, alice_session.session_id).await?;
        let bob_session = rotate_session(&pool, alice_session.session_id, bob).await?;

        let leaked = take_pending_form_data(&pool, bob_session.session_id).await?;

        assert_eq!(
            leaked, None,
            "login rotation must not carry the previous user's battlesnake form \
             draft onto the new session row; it would prefill the next \
             user's /battlesnakes/new form"
        );

        Ok(())
    }

    /// DEV-2185: the prune deletes in bounded batches and stops after a
    /// short batch, so a run never locks the whole expired backlog and the
    /// per-run cap bounds total work.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn prune_respects_batch_and_run_caps(pool: PgPool) -> cja::Result<()> {
        // Non-macro on purpose: the macro can't infer the generate_series
        // overload. Ten expired rows in one statement.
        sqlx::query(
            "INSERT INTO sessions (expires_at) \
             SELECT NOW() - INTERVAL '1 day' FROM generate_series(1, 10)",
        )
        .execute(&pool)
        .await?;
        let fresh = create_session(&pool).await?;

        // Two full batches of 3, then the cap (2 batches) stops the run.
        let deleted = clean_expired_sessions(&pool, 3, 2).await?;
        assert_eq!(deleted, 6);
        let remaining: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM sessions WHERE expires_at < NOW()"#
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(remaining, 4);
        assert!(
            get_active_session_by_id(&pool, fresh.session_id)
                .await?
                .is_some()
        );

        // A full batch of 3 then a short batch of 1 exits early; 0 remain.
        let deleted = clean_expired_sessions(&pool, 3, 2).await?;
        assert_eq!(deleted, 4);
        let remaining: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM sessions WHERE expires_at < NOW()"#
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(remaining, 0);

        // Nothing left to do.
        let deleted = clean_expired_sessions(&pool, 3, 2).await?;
        assert_eq!(deleted, 0);

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn passkey_rotation_rechecks_source_after_wait(pool: PgPool) -> cja::Result<()> {
        use super::{RotationSource, rotate_session_in_tx};
        let owner = seed_user(&pool, "rotation-owner").await?;
        let sid = create_session(&pool).await?.session_id;
        let mut holder = pool.begin().await?;
        sqlx::query("SELECT 1 FROM sessions WHERE session_id=$1 FOR UPDATE")
            .bind(sid)
            .execute(&mut *holder)
            .await?;
        let db = pool.clone();
        let waiter = tokio::spawn(async move {
            let mut tx = db.begin().await?;
            let fresh = rotate_session_in_tx(
                &mut tx,
                sid,
                owner,
                RotationSource::Passkey {
                    expected_user_id: None,
                },
            )
            .await?;
            tx.rollback().await?;
            Ok::<_, color_eyre::Report>(fresh.is_none())
        });
        tokio::time::timeout(std::time::Duration::from_secs(5),async{
            while !sqlx::query_scalar::<_,bool>(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database()
                 AND wait_event_type='Lock' AND query LIKE '%SELECT post_login_redirect FROM sessions%')"
            ).fetch_one(&pool).await?{tokio::task::yield_now().await;}
            Ok::<_,sqlx::Error>(())
        }).await??;
        sqlx::query("UPDATE sessions SET expires_at=clock_timestamp()-interval '1 second' WHERE session_id=$1").bind(sid).execute(&mut *holder).await?;
        holder.commit().await?;
        assert!(waiter.await??);
        let missing = Uuid::new_v4();
        assert!(rotate_session(&pool, missing, owner).await.is_err());
        super::passkey_flash(&pool, missing, "retry", "error").await?;
        sqlx::query(
            "ALTER TABLE sessions ADD CONSTRAINT refuse_flash CHECK (flash_message IS NULL)",
        )
        .execute(&pool)
        .await?;
        assert!(
            super::passkey_flash(&pool, sid, "retry", "error")
                .await
                .is_err()
        );
        Ok(())
    }
}
