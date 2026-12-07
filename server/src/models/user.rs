use color_eyre::eyre::Context as _;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::github::auth::GitHubUser;
use crate::models::github_identity::{self, GithubIdentity};
use crate::models::username;
use crate::tournament_match::is_unique_violation;

// User model for our application
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct User {
    pub user_id: Uuid,
    /// The arena-owned handle: unique case-insensitively
    /// (`users_username_lower_unique`). Never follows GitHub renames.
    pub username: String,
    /// Effective avatar, LEFT JOINed from `github_identities`. `None`
    /// renders the initial-letter fallback in
    /// `components/avatar.rs::user_avatar`.
    pub avatar_url: Option<String>,
    pub display_name: Option<String>,
    pub pronouns: String,
    pub country: String,
    pub backstory: String,
    pub is_admin: bool,
    pub site_theme: String,
    pub theater_theme: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl User {
    /// Name shown publicly: the chosen display name when set, otherwise the
    /// username. SQL mirrors this with
    /// `COALESCE(NULLIF(display_name, ''), username)`.
    pub fn public_name(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.username)
    }
}

/// Valid values for `users.site_theme` (mirrors the DB CHECK constraint).
pub const SITE_THEMES: [&str; 3] = ["system", "light", "dark"];
/// Valid values for `users.theater_theme` (mirrors the DB CHECK constraint).
pub const THEATER_THEMES: [&str; 3] = ["match", "dark", "light"];

/// Name of the case-insensitive unique index on `users.username`.
pub(crate) const USERNAME_UNIQUE_INDEX: &str = "users_username_lower_unique";

// Database functions for user management
pub async fn get_user_by_id(pool: &PgPool, user_id: Uuid) -> cja::Result<Option<User>> {
    let user = sqlx::query_as!(
        User,
        r#"
        SELECT
            u.user_id,
            u.username,
            gi.github_avatar_url AS "avatar_url?",
            u.display_name,
            u.pronouns,
            u.country,
            u.backstory,
            u.is_admin,
            u.site_theme,
            u.theater_theme,
            u.created_at,
            u.updated_at
        FROM users u
        LEFT JOIN github_identities gi ON gi.user_id = u.user_id
        WHERE u.user_id = $1
        "#,
        user_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch user from database")?;

    Ok(user)
}

/// Look up a user for the public profile page. Usernames are unique
/// case-insensitively, so this matches at most one user.
pub async fn get_user_by_username(pool: &PgPool, username: &str) -> cja::Result<Option<User>> {
    let user = sqlx::query_as!(
        User,
        r#"
        SELECT
            u.user_id,
            u.username,
            gi.github_avatar_url AS "avatar_url?",
            u.display_name,
            u.pronouns,
            u.country,
            u.backstory,
            u.is_admin,
            u.site_theme,
            u.theater_theme,
            u.created_at,
            u.updated_at
        FROM users u
        LEFT JOIN github_identities gi ON gi.user_id = u.user_id
        WHERE LOWER(u.username) = LOWER($1)
        "#,
        username
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch user by username from database")?;

    Ok(user)
}

/// One row of the public `/players` directory.
///
/// Usernames are unique, but `user_id` stays in the row so directory links
/// keep resolving to exactly the player the row describes (profile URLs are
/// UUID-authoritative).
#[derive(Debug)]
pub struct PlayerDirectoryEntry {
    pub user_id: Uuid,
    pub username: String,
    pub public_name: String,
}

/// Count players matching a literal, case-insensitive login/display-name
/// substring (empty matches all). `active_only` restricts to players with at
/// least one in-rotation league registration — there is no snake-level
/// active flag, so pausing a snake (manually or via the health sweeper) is
/// expressed as `leaderboard_registrations.disabled_at`.
///
/// The two modes are separate statements rather than one query gated on a
/// bind parameter. Writing the filter as `NOT $1 OR EXISTS (...)` keeps the
/// sublink inside an `OR`, which stops Postgres pulling it up into a semi-join
/// — it stays a `SubPlan` costed as if it re-ran per user row, and past a few
/// thousand users that estimate crosses `jit_above_cost` and every request
/// pays for LLVM compilation. A bare top-level `EXISTS` plans as a hash
/// semi-join instead.
pub async fn count_players(pool: &PgPool, active_only: bool, search: &str) -> cja::Result<i64> {
    let count = if active_only {
        sqlx::query_scalar!(
            r#"
            SELECT COUNT(*) AS "count!"
            FROM users u
            WHERE EXISTS (
                SELECT 1
                FROM battlesnakes b
                JOIN leaderboard_registrations r
                  ON r.battlesnake_id = b.battlesnake_id
                WHERE b.user_id = u.user_id
                  AND r.disabled_at IS NULL
            )
            AND (strpos(lower(u.username), lower($1)) > 0
                 OR strpos(lower(COALESCE(u.display_name, '')), lower($1)) > 0)
            "#,
            search
        )
        .fetch_one(pool)
        .await
    } else {
        sqlx::query_scalar!(
            r#"
            SELECT COUNT(*) AS "count!"
            FROM users u
            WHERE strpos(lower(u.username), lower($1)) > 0
               OR strpos(lower(COALESCE(u.display_name, '')), lower($1)) > 0
            "#,
            search
        )
        .fetch_one(pool)
        .await
    }
    .wrap_err("Failed to count players in database")?;

    Ok(count)
}

/// One page of the player directory. Ordering is fixed (not user-facing sort):
/// displayed name, then username, both case-insensitive, with `user_id` as the
/// final tie-breaker so equal names can't shuffle rows between pages.
///
/// Split by mode for the same planner reason as [`count_players`].
pub async fn get_players_paginated(
    pool: &PgPool,
    active_only: bool,
    search: &str,
    page: i64,
    per_page: i64,
) -> cja::Result<Vec<PlayerDirectoryEntry>> {
    let offset = page * per_page;

    let players = if active_only {
        sqlx::query_as!(
            PlayerDirectoryEntry,
            r#"
            SELECT
                u.user_id,
                u.username,
                COALESCE(NULLIF(u.display_name, ''), u.username) AS "public_name!"
            FROM users u
            WHERE EXISTS (
                SELECT 1
                FROM battlesnakes b
                JOIN leaderboard_registrations r
                  ON r.battlesnake_id = b.battlesnake_id
                WHERE b.user_id = u.user_id
                  AND r.disabled_at IS NULL
            )
            AND (strpos(lower(u.username), lower($3)) > 0
                 OR strpos(lower(COALESCE(u.display_name, '')), lower($3)) > 0)
            ORDER BY
                LOWER(COALESCE(NULLIF(u.display_name, ''), u.username)) ASC,
                LOWER(u.username) ASC,
                u.user_id ASC
            LIMIT $1 OFFSET $2
            "#,
            per_page,
            offset,
            search
        )
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as!(
            PlayerDirectoryEntry,
            r#"
            SELECT
                u.user_id,
                u.username,
                COALESCE(NULLIF(u.display_name, ''), u.username) AS "public_name!"
            FROM users u
            WHERE (strpos(lower(u.username), lower($3)) > 0
                 OR strpos(lower(COALESCE(u.display_name, '')), lower($3)) > 0)
            ORDER BY
                LOWER(COALESCE(NULLIF(u.display_name, ''), u.username)) ASC,
                LOWER(u.username) ASC,
                u.user_id ASC
            LIMIT $1 OFFSET $2
            "#,
            per_page,
            offset,
            search
        )
        .fetch_all(pool)
        .await
    }
    .wrap_err("Failed to fetch paginated players from database")?;

    Ok(players)
}

/// The native-account gate predicate (DEV-2852): a user needs email
/// verification when they have NO confirmed notification email AND no
/// GitHub identity (whose sign-in is the trust anchor). The verified
/// email IS `users.notification_email` — one email serves notifications
/// AND recovery. Generic executor so routes pass `&state.db` and the
/// email job passes `&mut *tx` (never a pool connection while a tx holds
/// the users-row lock — it would block).
///
/// Write-route audit (DEV-2911):
/// - Gated: snake creation and ladder joins (web/API); user-owned game creation
///   via `game::create_game_with_snakes_for_user` (web builder, POST /api/games,
///   and solo challenge starts); tournament create/start/run_round/register_snake.
/// - Intentionally open: signup/login/recovery and security credential management;
///   notification preferences, inbox read/open actions, email verification and
///   unsubscribe; token management and OAuth; Play-account claim flows; profile
///   display-name/backstory edits (follow-up DEV-2913), appearance and customization
///   unlock/redemption; achievement/clear share actions and click telemetry;
///   saved games and game-builder/rematch/challenge flow setup (no game until the
///   shared model gate); owner-only snake updates/deletion/retirement/hosting,
///   health tests and reactivation, ladder leave, and tournament settings/status/
///   seeding/reset/unregister maintenance. Existing ownership/permission checks
///   still apply. Admin writes require admin authority separately.
/// - Read-only routes (including POST batch game status) remain open. The separate
///   play-host and engine-host routers have no authenticated writes; the studio
///   process POST is an anonymous, bounded image-processing tool.
///
/// Every new `CurrentUser`/`ApiUser` write handler must call this gate (directly
/// or through its shared model) or be added to the intentionally-open list.
/// `false` for a missing user.
pub async fn needs_email_verification<'e, E>(executor: E, user_id: Uuid) -> cja::Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let row = sqlx::query!(
        r#"
        SELECT (u.notification_email IS NULL)
               AND NOT EXISTS (
                   SELECT 1 FROM github_identities gi WHERE gi.user_id = u.user_id
               ) AS "needs!"
        FROM users u WHERE u.user_id = $1
        "#,
        user_id,
    )
    .fetch_optional(executor)
    .await
    .wrap_err("Failed to check email-verification gate")?;
    Ok(row.map(|row| row.needs).unwrap_or(false))
}

/// Outcome of a GitHub OAuth login.
#[derive(Debug)]
pub enum GithubLoginOutcome {
    /// First login: user + identity created; username = GitHub login.
    Created {
        user: User,
        identity: GithubIdentity,
    },
    /// Returning user: identity refreshed; username untouched (decision 5).
    Existing {
        user: User,
        identity: GithubIdentity,
    },
    /// The GitHub login can't become this user's username: it collides
    /// with an existing arena username, or it's a reserved name
    /// (`RESERVED_USERNAMES`, case-insensitive). Anonymous sessions get
    /// the pick-a-username prompt; signed-in ones keep the refusal.
    UsernameUnavailable { login: String },
}

/// Unique constraints a concurrent first login can trip; the losing attempt
/// rolls back and retries once, where the identity lookup finds the twin.
const LOGIN_RACE_CONSTRAINTS: [&str; 3] = [
    USERNAME_UNIQUE_INDEX,
    "github_identities_github_id_key",
    "github_identities_pkey",
];

fn is_login_race(err: &color_eyre::eyre::Report) -> bool {
    LOGIN_RACE_CONSTRAINTS
        .iter()
        .any(|constraint| is_unique_violation(err, constraint))
}

/// Log a user in via GitHub: find (or create) the arena user linked to the
/// GitHub account and refresh the identity's GitHub-owned profile data.
///
/// `username`: `None` means a new user takes `github_user.login` (the only
/// behavior pre-DEV-2852); `Some(name)` means the username-prompt chose
/// the name (a new GitHub signup whose login collides with an existing
/// arena username or is reserved). An existing user's username never
/// moves either way.
///
/// Each attempt is its own transaction. A unique violation aborts the
/// transaction, so the loser of a concurrent first login rolls back and
/// retries once from the top (where the identity lookup now finds the
/// winner's row). A second violation is resolved by a fresh out-of-tx
/// identity read — never a loop.
pub async fn login_with_github(
    pool: &PgPool,
    github_user: GitHubUser,
    username: Option<&str>,
) -> cja::Result<GithubLoginOutcome> {
    let username = username.unwrap_or(&github_user.login);
    match login_with_github_attempt(pool, &github_user, username).await {
        Ok(outcome) => return Ok(outcome),
        Err(err) if is_login_race(&err) => {}
        Err(err) => return Err(err),
    }

    match login_with_github_attempt(pool, &github_user, username).await {
        Ok(outcome) => Ok(outcome),
        Err(err) if is_login_race(&err) => {
            if let Some(identity) = github_identity::get_by_github_id(pool, github_user.id).await? {
                let user = get_user_by_id(pool, identity.user_id)
                    .await?
                    .ok_or_else(|| color_eyre::eyre::eyre!("identity's user vanished"))?;
                return Ok(GithubLoginOutcome::Existing { user, identity });
            }
            if is_unique_violation(&err, USERNAME_UNIQUE_INDEX) {
                return Ok(GithubLoginOutcome::UsernameUnavailable {
                    login: username.to_string(),
                });
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

/// Which branch of a login attempt committed.
enum AttemptKind {
    Created,
    Existing,
}

async fn login_with_github_attempt(
    pool: &PgPool,
    github_user: &GitHubUser,
    username: &str,
) -> cja::Result<GithubLoginOutcome> {
    let mut tx = pool.begin().await.wrap_err("Failed to begin login")?;

    let identity_user_id = sqlx::query_scalar!(
        "SELECT user_id FROM github_identities WHERE github_id = $1",
        github_user.id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to look up GitHub identity")?;

    let (user_id, kind) = if let Some(user_id) = identity_user_id {
        sqlx::query!(
            r#"
            UPDATE github_identities
            SET github_login = $2,
                github_avatar_url = $3,
                github_name = $4,
                github_email = $5
            WHERE github_id = $1
            "#,
            github_user.id,
            github_user.login,
            github_user.avatar_url,
            github_user.name,
            github_user.email
        )
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to refresh GitHub identity")?;
        (user_id, AttemptKind::Existing)
    } else {
        // A brand-new GitHub signup may not take a reserved name (DEV-2852
        // round-1 follow-up): GitHub logins arrive unvalidated, so without
        // this check a GitHub user named `support` or `staff` would become
        // the arena user of that name. Existing users are unaffected —
        // the identity lookup above already returned `Existing` — and the
        // `Some(chosen)` prompt path is pre-validated by
        // `validate_username`.
        if username::is_reserved(username) {
            return Ok(GithubLoginOutcome::UsernameUnavailable {
                login: username.to_string(),
            });
        }
        // New users carry only the arena handle; GitHub data lives on the
        // identity row (`users` has no GitHub columns).
        let user_id = sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
            username
        )
        .fetch_one(&mut *tx)
        .await
        .wrap_err("Failed to create user")?;
        insert_identity(&mut tx, user_id, github_user).await?;
        (user_id, AttemptKind::Created)
    };

    tx.commit().await.wrap_err("Failed to commit login")?;

    let user = get_user_by_id(pool, user_id)
        .await?
        .ok_or_else(|| color_eyre::eyre::eyre!("user {user_id} missing right after login"))?;
    let identity = github_identity::get_by_user_id(pool, user_id)
        .await?
        .ok_or_else(|| {
            color_eyre::eyre::eyre!("identity for {user_id} missing right after login")
        })?;

    Ok(match kind {
        AttemptKind::Created => GithubLoginOutcome::Created { user, identity },
        AttemptKind::Existing => GithubLoginOutcome::Existing { user, identity },
    })
}

async fn insert_identity(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    github_user: &GitHubUser,
) -> cja::Result<()> {
    sqlx::query!(
        r#"
        INSERT INTO github_identities (
            user_id, github_id, github_login, github_avatar_url, github_name, github_email
        )
        VALUES ($1, $2, $3, $4, $5, $6)
        "#,
        user_id,
        github_user.id,
        github_user.login,
        github_user.avatar_url,
        github_user.name,
        github_user.email
    )
    .execute(&mut **tx)
    .await
    .wrap_err("Failed to link GitHub identity")?;
    Ok(())
}

pub const MAX_DISPLAY_NAME_LEN: usize = 100;
pub const MAX_PRONOUNS_LEN: usize = 50;
pub const MAX_BACKSTORY_LEN: usize = 2000;

/// Validate profile field lengths. Call after trimming.
/// Returns `Err(message)` on the first field that exceeds its limit.
pub fn validate_profile_fields(
    display_name: &str,
    pronouns: &str,
    country: &str,
    backstory: &str,
) -> Result<(), String> {
    if display_name.chars().count() > MAX_DISPLAY_NAME_LEN {
        return Err(format!(
            "Display name must be {MAX_DISPLAY_NAME_LEN} characters or fewer"
        ));
    }
    if pronouns.chars().count() > MAX_PRONOUNS_LEN {
        return Err(format!(
            "Pronouns must be {MAX_PRONOUNS_LEN} characters or fewer"
        ));
    }
    if !crate::countries::is_valid_code(country) {
        return Err("Country must be chosen from the list".to_string());
    }
    if backstory.chars().count() > MAX_BACKSTORY_LEN {
        return Err(format!(
            "Backstory must be {MAX_BACKSTORY_LEN} characters or fewer"
        ));
    }
    Ok(())
}

/// Update the user's editable profile fields. All values should be
/// trimmed before calling. Empty `display_name` sets the column to NULL
/// (clearing); empty pronouns/country/backstory store empty string
/// (matching the NOT NULL DEFAULT '' convention).
pub async fn update_profile_fields(
    pool: &PgPool,
    user_id: Uuid,
    display_name: &str,
    pronouns: &str,
    country: &str,
    backstory: &str,
) -> cja::Result<()> {
    sqlx::query!(
        r#"
        UPDATE users
        SET display_name = NULLIF($2, ''),
            pronouns = $3,
            country = $4,
            backstory = $5
        WHERE user_id = $1
        "#,
        user_id,
        display_name,
        pronouns,
        country,
        backstory,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to update profile fields")?;

    Ok(())
}

/// Persist the two-axis appearance preference. Values must already be
/// validated against `SITE_THEMES` / `THEATER_THEMES` (the DB CHECK
/// constraint is the backstop).
pub async fn update_theme_preferences(
    pool: &PgPool,
    user_id: Uuid,
    site_theme: &str,
    theater_theme: &str,
) -> cja::Result<()> {
    sqlx::query!(
        r#"
        UPDATE users
        SET site_theme = $2,
            theater_theme = $3
        WHERE user_id = $1
        "#,
        user_id,
        site_theme,
        theater_theme,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to update theme preferences")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The drop migration's rollback, for rewinding to the relax state.
    const DROP_DOWN: &str =
        include_str!("../../../migrations/20261204171242_split_github_identity_drop.down.sql");
    /// The relax migration's rollback, for rewinding to the expand state.
    const RELAX_DOWN: &str =
        include_str!("../../../migrations/20261204153255_split_github_identity_relax.down.sql");

    async fn create_user(pool: &PgPool, github_id: i64) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO users (username)
             VALUES ($1)
             RETURNING user_id",
            format!("gh-user-{github_id}"),
        )
        .fetch_one(pool)
        .await?;
        link_identity(
            pool,
            row.user_id,
            github_id,
            &format!("gh-user-{github_id}"),
        )
        .await?;
        Ok(row.user_id)
    }

    /// Link the seeded user to its GitHub account (`github_identities`).
    async fn link_identity(
        pool: &PgPool,
        user_id: Uuid,
        github_id: i64,
        login: &str,
    ) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, $3)",
            user_id,
            github_id,
            login,
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Named variant of `create_user` for directory tests, which care about
    /// the login and display name that drive labels and ordering.
    async fn create_named_user(
        pool: &PgPool,
        github_id: i64,
        login: &str,
        display_name: Option<&str>,
    ) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO users (username, display_name)
             VALUES ($1, $2)
             RETURNING user_id",
            login,
            display_name,
        )
        .fetch_one(pool)
        .await?;
        link_identity(pool, row.user_id, github_id, login).await?;
        Ok(row.user_id)
    }

    async fn create_snake(pool: &PgPool, user_id: Uuid, name: &str) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'https://example.com/snake')
             RETURNING battlesnake_id",
            user_id,
            name,
        )
        .fetch_one(pool)
        .await?;
        Ok(row.battlesnake_id)
    }

    async fn create_private_snake(pool: &PgPool, user_id: Uuid, name: &str) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO battlesnakes (user_id, name, url, visibility)
             VALUES ($1, $2, 'https://example.com/snake', 'private')
             RETURNING battlesnake_id",
            user_id,
            name,
        )
        .fetch_one(pool)
        .await?;
        Ok(row.battlesnake_id)
    }

    /// Create a leaderboard entry on the migration-seeded `Standard 11x11`
    /// board. `disabled` mirrors a paused/health-disabled snake.
    async fn create_entry(pool: &PgPool, battlesnake_id: Uuid, disabled: bool) -> cja::Result<()> {
        create_entry_on(pool, battlesnake_id, "Standard 11x11", disabled).await
    }

    async fn create_entry_on(
        pool: &PgPool,
        battlesnake_id: Uuid,
        leaderboard_name: &str,
        disabled: bool,
    ) -> cja::Result<()> {
        let disabled_at = disabled.then(chrono::Utc::now);
        sqlx::query!(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, disabled_at)
             SELECT leaderboard_id, (SELECT season_id FROM leaderboard_seasons s WHERE s.leaderboard_id = leaderboards.leaderboard_id), $2, $3
             FROM leaderboards WHERE name = $1",
            leaderboard_name,
            battlesnake_id,
            disabled_at,
        )
        .execute(pool)
        .await?;
        crate::routes::test_support::register_snake_entries(pool, battlesnake_id).await;
        Ok(())
    }

    async fn player_logins(pool: &PgPool, active_only: bool) -> cja::Result<Vec<String>> {
        Ok(get_players_paginated(pool, active_only, "", 0, 50)
            .await?
            .into_iter()
            .map(|p| p.username)
            .collect())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn directory_is_empty_on_a_fresh_database(pool: PgPool) -> cja::Result<()> {
        assert_eq!(count_players(&pool, false, "").await?, 0);
        assert_eq!(count_players(&pool, true, "").await?, 0);
        assert!(
            get_players_paginated(&pool, false, "", 0, 50)
                .await?
                .is_empty()
        );
        assert!(
            get_players_paginated(&pool, true, "", 0, 50)
                .await?
                .is_empty()
        );

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn active_filter_keys_off_enabled_leaderboard_entries(pool: PgPool) -> cja::Result<()> {
        // No snakes at all.
        create_named_user(&pool, 7001, "no-snakes", None).await?;

        // A snake, but never entered on a leaderboard.
        let unentered = create_named_user(&pool, 7002, "no-entries", None).await?;
        create_snake(&pool, unentered, "Unentered").await?;

        // A snake whose only entry is disabled.
        let paused = create_named_user(&pool, 7003, "only-disabled", None).await?;
        let paused_snake = create_snake(&pool, paused, "Paused").await?;
        create_entry(&pool, paused_snake, true).await?;

        // A snake with an enabled entry.
        let active = create_named_user(&pool, 7004, "has-enabled", None).await?;
        let active_snake = create_snake(&pool, active, "Active").await?;
        create_entry(&pool, active_snake, false).await?;

        assert_eq!(count_players(&pool, false, "").await?, 4);
        assert_eq!(
            player_logins(&pool, false).await?,
            vec!["has-enabled", "no-entries", "no-snakes", "only-disabled"]
        );

        assert_eq!(count_players(&pool, true, "").await?, 1);
        assert_eq!(player_logins(&pool, true).await?, vec!["has-enabled"]);

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn active_filter_never_duplicates_a_player(pool: PgPool) -> cja::Result<()> {
        let user_id = create_named_user(&pool, 7101, "many-entries", None).await?;

        // Two snakes, and one of them on two boards — four qualifying rows in
        // the join, but the player must appear exactly once.
        sqlx::query!("INSERT INTO leaderboards (name) VALUES ('Duplicated Board')")
            .execute(&pool)
            .await?;
        let first = create_snake(&pool, user_id, "First").await?;
        let second = create_snake(&pool, user_id, "Second").await?;
        create_entry(&pool, first, false).await?;
        create_entry_on(&pool, first, "Duplicated Board", false).await?;
        create_entry(&pool, second, false).await?;
        create_entry_on(&pool, second, "Duplicated Board", false).await?;

        assert_eq!(count_players(&pool, true, "").await?, 1);
        assert_eq!(player_logins(&pool, true).await?, vec!["many-entries"]);

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn active_filter_ignores_visibility_and_parent_leaderboard_state(
        pool: PgPool,
    ) -> cja::Result<()> {
        // A private snake still makes its owner active — visibility only
        // gates matchmaking, not the directory.
        let private_owner = create_named_user(&pool, 7201, "private-owner", None).await?;
        let private_snake = create_private_snake(&pool, private_owner, "Hidden").await?;
        create_entry(&pool, private_snake, false).await?;

        // So does an enabled entry on a disabled leaderboard — only the
        // entry's own `disabled_at` is part of the definition.
        sqlx::query!(
            "INSERT INTO leaderboards (name, disabled_at) VALUES ('Retired Board', NOW())"
        )
        .execute(&pool)
        .await?;
        let retired_owner = create_named_user(&pool, 7202, "retired-board-owner", None).await?;
        let retired_snake = create_snake(&pool, retired_owner, "OnRetiredBoard").await?;
        create_entry_on(&pool, retired_snake, "Retired Board", false).await?;

        assert_eq!(
            player_logins(&pool, true).await?,
            vec!["private-owner", "retired-board-owner"]
        );

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn public_name_falls_back_to_login(pool: PgPool) -> cja::Result<()> {
        create_named_user(&pool, 7301, "zeta-null", None).await?;
        create_named_user(&pool, 7302, "zeta-empty", Some("")).await?;
        create_named_user(&pool, 7303, "zeta-named", Some("Aardvark")).await?;

        let names: Vec<(String, String)> = get_players_paginated(&pool, false, "", 0, 50)
            .await?
            .into_iter()
            .map(|p| (p.username, p.public_name))
            .collect();

        // "Aardvark" sorts ahead of the two logins it beats alphabetically.
        assert_eq!(
            names,
            vec![
                ("zeta-named".to_string(), "Aardvark".to_string()),
                ("zeta-empty".to_string(), "zeta-empty".to_string()),
                ("zeta-null".to_string(), "zeta-null".to_string()),
            ]
        );

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn pagination_partitions_the_directory_deterministically(
        pool: PgPool,
    ) -> cja::Result<()> {
        for i in 0..5 {
            create_named_user(&pool, 7400 + i, &format!("player-{i:02}"), None).await?;
        }

        assert_eq!(count_players(&pool, false, "").await?, 5);

        let logins = |players: Vec<PlayerDirectoryEntry>| {
            players.into_iter().map(|p| p.username).collect::<Vec<_>>()
        };
        assert_eq!(
            logins(get_players_paginated(&pool, false, "", 0, 2).await?),
            vec!["player-00", "player-01"]
        );
        assert_eq!(
            logins(get_players_paginated(&pool, false, "", 1, 2).await?),
            vec!["player-02", "player-03"]
        );
        assert_eq!(
            logins(get_players_paginated(&pool, false, "", 2, 2).await?),
            vec!["player-04"]
        );
        // Past the end there is simply nothing left.
        assert!(
            get_players_paginated(&pool, false, "", 3, 2)
                .await?
                .is_empty()
        );

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn usernames_are_unique_case_insensitively(pool: PgPool) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO users (username)
             VALUES ('twin')"
        )
        .execute(&pool)
        .await?;

        let err = sqlx::query!(
            "INSERT INTO users (username)
             VALUES ('TWIN')"
        )
        .execute(&pool)
        .await
        .expect_err("a case-insensitively equal username must be refused");
        let report = color_eyre::eyre::Report::from(err);
        assert!(is_unique_violation(&report, USERNAME_UNIQUE_INDEX));

        // A distinct username is accepted.
        sqlx::query!(
            "INSERT INTO users (username)
             VALUES ('twin-other')"
        )
        .execute(&pool)
        .await?;

        Ok(())
    }

    /// Replays the expand migration against pre-expand rows, loading the SQL
    /// from the migration files themselves so the test cannot drift from what
    /// runs in production.
    #[sqlx::test(migrations = "../migrations")]
    async fn expand_migration_backfills_identities_and_dedupes_usernames(
        pool: PgPool,
    ) -> cja::Result<()> {
        let up =
            include_str!("../../../migrations/20261204133133_split_github_identity_expand.up.sql");
        let down = include_str!(
            "../../../migrations/20261204133133_split_github_identity_expand.down.sql"
        );

        // Rewind to the pre-expand shape: drop -> relax -> expand.
        sqlx::raw_sql(DROP_DOWN).execute(&pool).await?;
        sqlx::raw_sql(RELAX_DOWN).execute(&pool).await?;
        sqlx::raw_sql(down).execute(&pool).await?;
        let pre_columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns WHERE table_name = 'users'",
        )
        .fetch_all(&pool)
        .await?;
        assert!(!pre_columns.iter().any(|c| c == "username"));

        // (github_id, login, created_at offset days, avatar, name, email)
        type Seed = (
            i64,
            &'static str,
            i32,
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
        );
        let seeds: &[Seed] = &[
            (
                8101,
                "twin",
                0,
                Some("https://a/twin.png"),
                Some("Twin One"),
                Some("t1@example.com"),
            ),
            (8102, "TWIN", 1, None, Some("Twin Two"), None),
            (
                8103,
                "twin-2",
                2,
                Some("https://a/t2.png"),
                None,
                Some("t2@example.com"),
            ),
            (8104, "solo", 3, None, None, None),
        ];
        let mut ids = Vec::new();
        for (github_id, login, days, avatar, name, email) in seeds {
            let user_id: Uuid = sqlx::query_scalar(
                "INSERT INTO users (external_github_id, github_login, github_avatar_url,
                                    github_name, github_email, created_at)
                 VALUES ($1, $2, $3, $4, $5, '2020-01-01'::timestamptz + make_interval(days => $6))
                 RETURNING user_id",
            )
            .bind(github_id)
            .bind(login)
            .bind(avatar)
            .bind(name)
            .bind(email)
            .bind(days)
            .fetch_one(&pool)
            .await?;
            ids.push(user_id);
        }

        sqlx::raw_sql(up).execute(&pool).await?;

        let username_of = |user_id: Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT username FROM users WHERE user_id = $1")
                    .bind(user_id)
                    .fetch_one(&pool)
                    .await
            }
        };
        // Earliest `twin` keeps its login; later colliders are suffixed per
        // iteration of the fixed-point loop (TWIN-2 is older than the organic
        // twin-2, so the organic one becomes twin-2-2).
        assert_eq!(username_of(ids[0]).await?, "twin");
        assert_eq!(username_of(ids[1]).await?, "TWIN-2");
        assert_eq!(username_of(ids[2]).await?, "twin-2-2");
        assert_eq!(username_of(ids[3]).await?, "solo");

        let distinct: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT LOWER(username)) FROM users")
            .fetch_one(&pool)
            .await?;
        assert_eq!(distinct, 4);

        // Every user got an identity carrying the copied GitHub data.
        let identity_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_identities")
            .fetch_one(&pool)
            .await?;
        assert_eq!(identity_count, 4);
        for ((github_id, login, _, avatar, name, email), user_id) in seeds.iter().zip(&ids) {
            let identity = github_identity::get_by_user_id(&pool, *user_id)
                .await?
                .expect("backfilled identity");
            assert_eq!(identity.github_id, *github_id);
            assert_eq!(identity.github_login, *login);
            assert_eq!(identity.github_avatar_url.as_deref(), *avatar);
            assert_eq!(identity.github_name.as_deref(), *name);
            assert_eq!(identity.github_email.as_deref(), *email);
        }

        // The fill trigger names rollout-window inserts with the same scheme.
        let filled: String = sqlx::query_scalar(
            "INSERT INTO users (external_github_id, github_login) VALUES (8105, 'Twin')
             RETURNING username",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(filled, "Twin-3");
        let fresh: String = sqlx::query_scalar(
            "INSERT INTO users (external_github_id, github_login) VALUES (8106, 'fresh')
             RETURNING username",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(fresh, "fresh");

        Ok(())
    }

    fn github_user(id: i64, login: &str) -> GitHubUser {
        GitHubUser {
            id,
            login: login.to_string(),
            name: Some(format!("{login} name")),
            email: Some(format!("{login}@example.com")),
            avatar_url: format!("https://avatars.example/{login}.png"),
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn first_login_creates_user_and_identity_and_relogin_never_renames(
        pool: PgPool,
    ) -> cja::Result<()> {
        let GithubLoginOutcome::Created { user, identity } =
            login_with_github(&pool, github_user(8201, "octo"), None).await?
        else {
            panic!("first login must create");
        };
        assert_eq!(user.username, "octo");
        assert_eq!(
            user.avatar_url.as_deref(),
            Some("https://avatars.example/octo.png")
        );
        assert_eq!(identity.github_id, 8201);
        assert_eq!(identity.user_id, user.user_id);

        let GithubLoginOutcome::Existing {
            user: again,
            identity,
        } = login_with_github(&pool, github_user(8201, "octo-renamed"), None).await?
        else {
            panic!("second login must be Existing");
        };
        assert_eq!(again.user_id, user.user_id);
        assert_eq!(
            again.username, "octo",
            "a GitHub rename never renames the arena user"
        );
        assert_eq!(identity.github_login, "octo-renamed");
        assert_eq!(
            identity.github_email.as_deref(),
            Some("octo-renamed@example.com")
        );
        assert_eq!(
            again.avatar_url.as_deref(),
            Some("https://avatars.example/octo-renamed.png")
        );

        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await?;
        assert_eq!(users, 1);
        Ok(())
    }

    /// Replays the relax migration's catch-up against a rollout-window user
    /// (legacy columns, trigger-filled username, no identity row), loading the
    /// SQL from the migration file itself. The drop migration is rewound
    /// first so the legacy columns and fill trigger exist; in that relax
    /// state the ALTERs are no-ops and the NOT EXISTS guard makes the INSERT
    /// idempotent.
    #[sqlx::test(migrations = "../migrations")]
    async fn relax_migration_catches_up_identities_for_rollout_window_users(
        pool: PgPool,
    ) -> cja::Result<()> {
        let up =
            include_str!("../../../migrations/20261204153255_split_github_identity_relax.up.sql");
        sqlx::raw_sql(DROP_DOWN).execute(&pool).await?;

        let orphan_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (external_github_id, github_login, github_avatar_url,
                                github_name, github_email)
             VALUES (8301, 'orphan', 'https://a/orphan.png', 'Orphan', 'o@example.com')
             RETURNING user_id",
        )
        .fetch_one(&pool)
        .await?;
        let linked_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (external_github_id, github_login) VALUES (8302, 'linked')
             RETURNING user_id",
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO github_identities (user_id, github_id, github_login)
             VALUES ($1, 8302, 'linked-current')",
        )
        .bind(linked_id)
        .execute(&pool)
        .await?;
        // A post-relax user has no legacy columns; the catch-up must skip it
        // rather than feed a NULL github_id.
        let fresh_id: Uuid =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ('fresh') RETURNING user_id")
                .fetch_one(&pool)
                .await?;

        sqlx::raw_sql(up).execute(&pool).await?;
        // Idempotent: a second replay inserts nothing more.
        sqlx::raw_sql(up).execute(&pool).await?;

        let orphan = github_identity::get_by_user_id(&pool, orphan_id)
            .await?
            .expect("catch-up identity for the rollout-window user");
        assert_eq!(orphan.user_id, orphan_id);
        assert_eq!(orphan.github_id, 8301);
        assert_eq!(orphan.github_login, "orphan");
        assert_eq!(
            orphan.github_avatar_url.as_deref(),
            Some("https://a/orphan.png")
        );
        assert_eq!(orphan.github_name.as_deref(), Some("Orphan"));
        assert_eq!(orphan.github_email.as_deref(), Some("o@example.com"));

        let linked = github_identity::get_by_user_id(&pool, linked_id)
            .await?
            .expect("existing identity");
        assert_eq!(linked.github_id, 8302);
        assert_eq!(
            linked.github_login, "linked-current",
            "an existing identity row is left alone"
        );

        assert!(
            github_identity::get_by_user_id(&pool, fresh_id)
                .await?
                .is_none()
        );
        let per_user: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT user_id, COUNT(*) FROM github_identities GROUP BY user_id ORDER BY user_id",
        )
        .fetch_all(&pool)
        .await?;
        let mut expected = vec![(orphan_id, 1), (linked_id, 1)];
        expected.sort();
        assert_eq!(per_user, expected);

        // The catch-up user now logs in as Existing, with no new user row.
        let GithubLoginOutcome::Existing { user, .. } =
            login_with_github(&pool, github_user(8301, "orphan"), None).await?
        else {
            panic!("caught-up user must log in as Existing");
        };
        assert_eq!(user.user_id, orphan_id);
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await?;
        assert_eq!(users, 3);
        Ok(())
    }

    /// Decision 5: a GitHub rename refreshes only the identity row;
    /// `users.username` never moves.
    #[sqlx::test(migrations = "../migrations")]
    async fn github_rename_refreshes_identity_only(pool: PgPool) -> cja::Result<()> {
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ('before')
             RETURNING user_id",
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO github_identities (user_id, github_id, github_login)
             VALUES ($1, 8351, 'before')",
        )
        .bind(user_id)
        .execute(&pool)
        .await?;

        let GithubLoginOutcome::Existing { user, identity } =
            login_with_github(&pool, github_user(8351, "after"), None).await?
        else {
            panic!("linked user must log in as Existing");
        };
        assert_eq!(user.user_id, user_id);
        assert_eq!(user.username, "before");
        assert_eq!(identity.github_login, "after");
        assert_eq!(identity.github_email.as_deref(), Some("after@example.com"));
        assert_eq!(
            user.avatar_url.as_deref(),
            Some("https://avatars.example/after.png")
        );

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn login_whose_username_is_taken_is_refused(pool: PgPool) -> cja::Result<()> {
        create_named_user(&pool, 8401, "Taken", None).await?;

        let outcome = login_with_github(&pool, github_user(8402, "taken"), None).await?;
        let GithubLoginOutcome::UsernameUnavailable { login } = outcome else {
            panic!("expected UsernameUnavailable, got {outcome:?}");
        };
        assert_eq!(login, "taken");

        let identities: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM github_identities WHERE github_id = 8402")
                .fetch_one(&pool)
                .await?;
        assert_eq!(identities, 0);
        // Only the pre-existing "Taken" user remains.
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await?;
        assert_eq!(users, 1);
        Ok(())
    }

    /// A brand-new GitHub signup whose login is a RESERVED name is sent
    /// the same `UsernameUnavailable` way as a collision (DEV-2852
    /// round-1 follow-up): nothing is inserted. A pre-existing identity
    /// is unaffected — the identity lookup wins first.
    #[sqlx::test(migrations = "../migrations")]
    async fn login_whose_username_is_reserved_is_refused(pool: PgPool) -> cja::Result<()> {
        // Mixed case: the reserved check is case-insensitive.
        let outcome = login_with_github(&pool, github_user(8411, "Admin"), None).await?;
        let GithubLoginOutcome::UsernameUnavailable { login } = outcome else {
            panic!("expected UsernameUnavailable, got {outcome:?}");
        };
        assert_eq!(login, "Admin");
        let identities: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM github_identities WHERE github_id = 8411")
                .fetch_one(&pool)
                .await?;
        assert_eq!(identities, 0);
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await?;
        assert_eq!(users, 0);

        // A returning identity whose arena user happens to hold a reserved
        // name still logs in (the CREATE branch never runs).
        let legacy: Uuid =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ('staff') RETURNING user_id")
                .fetch_one(&pool)
                .await?;
        sqlx::query(
            "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, 8411, 'Admin')",
        )
        .bind(legacy)
        .execute(&pool)
        .await?;
        let GithubLoginOutcome::Existing { user, .. } =
            login_with_github(&pool, github_user(8411, "Admin"), None).await?
        else {
            panic!("existing reserved-named user must log in");
        };
        assert_eq!(user.username, "staff");
        Ok(())
    }

    /// DEV-2852: `Some(username)` creates the user under the chosen name
    /// (identity still linked to `github_user.id`); a colliding `Some`
    /// resolves to `UsernameUnavailable { login }` naming the TRIED
    /// username.
    #[sqlx::test(migrations = "../migrations")]
    async fn chosen_username_creates_and_collides(pool: PgPool) -> cja::Result<()> {
        let GithubLoginOutcome::Created { user, identity } =
            login_with_github(&pool, github_user(8601, "gh-login"), Some("chosen-name")).await?
        else {
            panic!("first login with a chosen name must create");
        };
        assert_eq!(user.username, "chosen-name");
        assert_eq!(identity.github_id, 8601);
        assert_eq!(identity.github_login, "gh-login");
        assert_eq!(identity.user_id, user.user_id);

        // A `Some` colliding with a seeded username: refused, nothing created.
        create_named_user(&pool, 8602, "Seeded-Name", None).await?;
        let outcome =
            login_with_github(&pool, github_user(8603, "anything"), Some("seeded-name")).await?;
        let GithubLoginOutcome::UsernameUnavailable { login } = outcome else {
            panic!("expected UsernameUnavailable, got {outcome:?}");
        };
        assert_eq!(login, "seeded-name");
        let identities: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM github_identities WHERE github_id = 8603"#
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(identities, 0);
        let users: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM users"#)
            .fetch_one(&pool)
            .await?;
        assert_eq!(users, 2, "only chosen-name and Seeded-Name exist");
        Ok(())
    }

    /// Truth table over (notification_email NULL?) × (github identity?)
    /// plus the missing-user case → false.
    #[sqlx::test(migrations = "../migrations")]
    async fn needs_email_verification_truth_table(pool: PgPool) -> cja::Result<()> {
        // Native user, no email: needs verification.
        let native: Uuid = sqlx::query_scalar!(
            "INSERT INTO users (username) VALUES ('gate-native') RETURNING user_id"
        )
        .fetch_one(&pool)
        .await?;
        assert!(needs_email_verification(&pool, native).await?);

        // Native user, confirmed email: no.
        sqlx::query!(
            "UPDATE users SET notification_email = 'native@example.com' WHERE user_id = $1",
            native,
        )
        .execute(&pool)
        .await?;
        assert!(!needs_email_verification(&pool, native).await?);

        // A pending (unconfirmed) request alone doesn't count.
        sqlx::query!(
            "UPDATE users SET notification_email = NULL WHERE user_id = $1",
            native
        )
        .execute(&pool)
        .await?;
        let request: Uuid = sqlx::query_scalar!(
            "INSERT INTO notification_email_requests (user_id, email) VALUES ($1, 'pending@example.com') RETURNING request_id",
            native,
        )
        .fetch_one(&pool)
        .await?;
        sqlx::query!(
            "UPDATE users SET pending_notification_email_request_id = $2 WHERE user_id = $1",
            native,
            request,
        )
        .execute(&pool)
        .await?;
        assert!(needs_email_verification(&pool, native).await?);

        // GitHub user, no email: no (their sign-in is the trust anchor).
        let github_id = create_user(&pool, 8604).await?;
        assert!(!needs_email_verification(&pool, github_id).await?);

        // Missing user: false.
        assert!(!needs_email_verification(&pool, Uuid::new_v4()).await?);
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_first_logins_create_exactly_one_user(pool: PgPool) -> cja::Result<()> {
        let (a, b) = tokio::join!(
            login_with_github(&pool, github_user(8501, "racer"), None),
            login_with_github(&pool, github_user(8501, "racer"), None),
        );
        let outcomes = [a?, b?];
        let created = outcomes
            .iter()
            .filter(|o| matches!(o, GithubLoginOutcome::Created { .. }))
            .count();
        let existing = outcomes
            .iter()
            .filter(|o| matches!(o, GithubLoginOutcome::Existing { .. }))
            .count();
        assert_eq!((created, existing), (1, 1));

        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await?;
        let identities: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_identities")
            .fetch_one(&pool)
            .await?;
        assert_eq!((users, identities), (1, 1));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn update_profile_fields_writes_and_clears(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 9001).await?;

        // Write values.
        update_profile_fields(
            &pool,
            user_id,
            "My Name",
            "they/them",
            "CA",
            "Snake fighter",
        )
        .await?;

        let user = get_user_by_id(&pool, user_id).await?.unwrap();
        assert_eq!(user.display_name.as_deref(), Some("My Name"));
        assert_eq!(user.pronouns, "they/them");
        assert_eq!(user.country, "CA");
        assert_eq!(user.backstory, "Snake fighter");

        // Clear by setting to empty string.
        update_profile_fields(&pool, user_id, "", "", "", "").await?;

        let user = get_user_by_id(&pool, user_id).await?.unwrap();
        assert_eq!(user.display_name, None); // NULLIF('', '') -> NULL
        assert_eq!(user.pronouns, "");
        assert_eq!(user.country, "");
        assert_eq!(user.backstory, "");

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn theme_preferences_default_and_update(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 9002).await?;

        let user = get_user_by_id(&pool, user_id).await?.unwrap();
        assert_eq!(user.site_theme, "system");
        assert_eq!(user.theater_theme, "dark");

        update_theme_preferences(&pool, user_id, "dark", "match").await?;

        let user = get_user_by_id(&pool, user_id).await?.unwrap();
        assert_eq!(user.site_theme, "dark");
        assert_eq!(user.theater_theme, "match");

        // The CHECK constraint rejects values outside the allowed sets.
        assert!(
            update_theme_preferences(&pool, user_id, "hotdog", "match")
                .await
                .is_err()
        );

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn country_check_rejects_non_codes(pool: PgPool) -> cja::Result<()> {
        let user_id = create_user(&pool, 9003).await?;

        // The DB CHECK enforces shape ('' or ^[A-Z]{2}$), backstopping the
        // app-level ISO membership check (validate_profile_fields).
        // 'XX' is shape-valid: the DB accepts it, the app rejects it —
        // that layering is the design.
        for bad in ["ca", "Canada", "X", "XYZ", " C"] {
            let result = sqlx::query!(
                "UPDATE users SET country = $2 WHERE user_id = $1",
                user_id,
                bad
            )
            .execute(&pool)
            .await;
            assert!(result.is_err(), "country '{bad}' should violate the CHECK");
        }

        for good in ["CA", "GB", "", "XX"] {
            sqlx::query!(
                "UPDATE users SET country = $2 WHERE user_id = $1",
                user_id,
                good
            )
            .execute(&pool)
            .await?;
            let user = get_user_by_id(&pool, user_id).await?.unwrap();
            assert_eq!(user.country, good);
        }

        Ok(())
    }

    /// The up migration's normalization is replayed against pre-migration
    /// free-text values, loading every statement from the migration files
    /// themselves — nothing is hand-copied, so the test cannot drift from
    /// the SQL that actually runs in production.
    #[sqlx::test(migrations = "../migrations")]
    async fn country_migration_normalization_maps_codes_names_aliases_and_junk(
        pool: PgPool,
    ) -> cja::Result<()> {
        let up =
            include_str!("../../../migrations/20261023130000_users_country_iso3166_alpha2.up.sql");
        let down = include_str!(
            "../../../migrations/20261023130000_users_country_iso3166_alpha2.down.sql"
        );
        let drop_check = down[down.find("ALTER TABLE").expect("down drops the CHECK")..].trim();
        let alter_at = up.find("ALTER TABLE").expect("up adds the CHECK");
        let normalize = up[up.find("WITH norm").expect("up has the norm CTE")..alter_at].trim();
        let add_check = up[alter_at..].trim();

        // The test DB is fully migrated, so the CHECK is live and blocks
        // seeding free-text values. Drop it exactly as the down migration
        // does, seed the pre-migration shapes, then replay the up
        // migration's normalization UPDATE.
        sqlx::raw_sql(drop_check).execute(&pool).await?;

        // (seeded free text, expected post-normalization value)
        let cases: &[(&str, &str)] = &[
            ("ca", "CA"),
            (" ca ", "CA"),
            ("Canada", "CA"),
            ("United Kingdom", "GB"),
            ("England", "GB"),
            ("Narnia", ""),
            ("", ""),
        ];
        let mut seeded: Vec<(Uuid, &str, &str)> = Vec::new();
        for (i, (raw, expected)) in cases.iter().enumerate() {
            let user_id = create_user(&pool, 9100 + i as i64).await?;
            sqlx::query!(
                "UPDATE users SET country = $2 WHERE user_id = $1",
                user_id,
                raw,
            )
            .execute(&pool)
            .await?;
            seeded.push((user_id, raw, expected));
        }

        sqlx::raw_sql(normalize).execute(&pool).await?;

        for (user_id, raw, expected) in &seeded {
            let user = get_user_by_id(&pool, *user_id).await?.unwrap();
            assert_eq!(user.country, *expected, "normalization of {raw:?}");
        }

        // Re-adding the CHECK succeeds only if the UPDATE left every row
        // '' or a two-letter uppercase code — residual junk fails here.
        sqlx::raw_sql(add_check).execute(&pool).await?;

        Ok(())
    }

    #[test]
    fn validation_rejects_over_limit() {
        assert!(validate_profile_fields("ok", "ok", "", "ok").is_ok());

        let long_pronouns = "x".repeat(51);
        assert!(validate_profile_fields("ok", &long_pronouns, "", "ok").is_err());

        // Country accepts '' or known alpha-2 codes only — names and junk
        // are both rejected at the form boundary.
        assert!(validate_profile_fields("ok", "ok", "Canada", "ok").is_err());
        assert!(validate_profile_fields("ok", "ok", "XX", "ok").is_err());

        let long_backstory = "x".repeat(2001);
        assert!(validate_profile_fields("ok", "ok", "", &long_backstory).is_err());

        let long_display = "x".repeat(101);
        assert!(validate_profile_fields(&long_display, "ok", "", "ok").is_err());
    }

    #[test]
    fn validation_counts_characters_not_bytes() {
        // 40 emoji = 160 bytes but only 40 chars — under the 50-char
        // pronouns limit; byte-based validation would wrongly reject it.
        let emoji_pronouns = "\u{1F40D}".repeat(40);
        assert!(validate_profile_fields("ok", &emoji_pronouns, "", "ok").is_ok());

        let too_many = "\u{1F40D}".repeat(51);
        assert!(validate_profile_fields("ok", &too_many, "ok", "ok").is_err());
    }

    #[test]
    fn validation_accepts_at_limit() {
        let max_pronouns = "x".repeat(50);
        let max_country = "CA";
        let max_backstory = "x".repeat(2000);
        let max_display = "x".repeat(100);
        assert!(
            validate_profile_fields(&max_display, &max_pronouns, max_country, &max_backstory)
                .is_ok()
        );
    }

    /// DEV-2206: the leaked-credential columns (DEV-2165) are gone from the
    /// schema after migrations run, and `users` remains writable.
    #[sqlx::test(migrations = "../migrations")]
    async fn users_has_no_github_columns(pool: PgPool) -> cja::Result<()> {
        // INSERT via RETURNING proves the table still accepts the
        // post-DEV-2185 / post-DEV-2850 column set.
        create_user(&pool, 7326).await?;

        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns WHERE table_name = 'users'",
        )
        .fetch_all(&pool)
        .await?;
        assert!(
            !columns.iter().any(|name| name == "github_access_token"
                || name == "github_refresh_token"
                || name == "github_token_expires_at"),
            "users still carries a leaked-credential column: {columns:?}"
        );
        // DEV-2850: GitHub data lives only on `github_identities`.
        for legacy in [
            "external_github_id",
            "github_login",
            "github_avatar_url",
            "github_name",
            "github_email",
        ] {
            assert!(
                !columns.iter().any(|name| name == legacy),
                "users still carries legacy column {legacy}: {columns:?}"
            );
        }
        assert!(columns.iter().any(|name| name == "username"));
        Ok(())
    }
}
