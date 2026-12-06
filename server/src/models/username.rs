//! Arena username rules (DEV-2852): the single shared shape for native
//! signup and the future rename feature. Existing usernames were all
//! backfilled from `github_login`, so the rules mirror GitHub's: 1–39
//! ASCII alphanumerics + hyphens, no leading/trailing hyphen, no `--`,
//! and never a reserved name. Uniqueness is the DB's
//! `users_username_lower_unique` index; `username_available` is the
//! pre-check, the index is the backstop.

use color_eyre::eyre::Context as _;
use sqlx::PgPool;

/// Max username length in characters (GitHub's limit; the backfilled
/// corpus respects it).
pub const MAX_USERNAME_LEN: usize = 39;

/// Names no account may take (case-insensitive): service/system words a
/// legitimate user should never need, reserved against future routes.
pub const RESERVED_USERNAMES: &[&str] = &[
    "abuse",
    "admin",
    "administrator",
    "api",
    "arena",
    "battlesnake",
    "battlesnakeofficial",
    "billing",
    "help",
    "legal",
    "login",
    "logout",
    "me",
    "mod",
    "moderator",
    "noreply",
    "no-reply",
    "null",
    "official",
    "play",
    "postmaster",
    "privacy",
    "root",
    "security",
    "self",
    "staff",
    "support",
    "system",
    "undefined",
    "webmaster",
];

/// Case-insensitive reserved-name check, shared by `validate_username`
/// and the GitHub login path (a GitHub signup whose login IS a reserved
/// name must be sent to the pick-a-username prompt, not created).
pub fn is_reserved(username: &str) -> bool {
    RESERVED_USERNAMES
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(username))
}

/// Trim, shape-check (GitHub rules), reserved-list check
/// (case-insensitive). `Ok(trimmed)` or `Err(user-facing message)`.
pub fn validate_username(input: &str) -> Result<String, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Choose a username.");
    }
    if trimmed.chars().count() > MAX_USERNAME_LEN {
        return Err("Usernames are at most 39 characters.");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err("Use letters, numbers, and hyphens.");
    }
    if trimmed.starts_with('-') || trimmed.ends_with('-') {
        return Err("Usernames can't start or end with a hyphen.");
    }
    if trimmed.contains("--") {
        return Err("Usernames can't contain two hyphens in a row.");
    }
    if is_reserved(trimmed) {
        return Err("That username is reserved.");
    }
    Ok(trimmed.to_string())
}

/// `lower(username)` not taken (`users_username_lower_unique` as
/// backstop).
pub async fn username_available(pool: &PgPool, username: &str) -> cja::Result<bool> {
    let available = sqlx::query!(
        "SELECT NOT EXISTS(SELECT 1 FROM users WHERE LOWER(username) = LOWER($1)) AS \"available!\"",
        username,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to check username availability")?;
    Ok(available.available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrations = "../migrations")]
    async fn availability_is_case_insensitive_and_fresh_names_are_free(
        pool: PgPool,
    ) -> cja::Result<()> {
        sqlx::query!("INSERT INTO users (username) VALUES ('alice')")
            .execute(&pool)
            .await?;
        assert!(!username_available(&pool, "alice").await?);
        assert!(!username_available(&pool, "ALICE").await?);
        assert!(!username_available(&pool, "Alice").await?);
        assert!(username_available(&pool, "alice-2").await?);
        Ok(())
    }

    #[test]
    fn is_reserved_is_case_insensitive() {
        assert!(is_reserved("admin"));
        assert!(is_reserved("Support"));
        assert!(is_reserved("STAFF"));
        assert!(!is_reserved("admin-2"));
        assert!(!is_reserved(""));
    }

    #[test]
    fn validate_username_rules() {
        assert_eq!(validate_username(" Alice-1 "), Ok("Alice-1".to_string()));
        assert_eq!(validate_username("a"), Ok("a".to_string()));
        assert_eq!(validate_username("a1"), Ok("a1".to_string()));
        let max = "a".repeat(MAX_USERNAME_LEN);
        assert_eq!(validate_username(&max), Ok(max.clone()));
        assert_eq!(validate_username("a-b-c"), Ok("a-b-c".to_string()));

        assert_eq!(validate_username(""), Err("Choose a username."));
        assert_eq!(validate_username("   "), Err("Choose a username."));
        assert_eq!(
            validate_username(&"a".repeat(MAX_USERNAME_LEN + 1)),
            Err("Usernames are at most 39 characters.")
        );

        assert_eq!(
            validate_username("no spaces"),
            Err("Use letters, numbers, and hyphens.")
        );
        assert_eq!(
            validate_username("ümlaut"),
            Err("Use letters, numbers, and hyphens.")
        );
        assert_eq!(
            validate_username("snake_1"),
            Err("Use letters, numbers, and hyphens.")
        );

        assert_eq!(
            validate_username("-lead"),
            Err("Usernames can't start or end with a hyphen.")
        );
        assert_eq!(
            validate_username("trail-"),
            Err("Usernames can't start or end with a hyphen.")
        );

        assert_eq!(
            validate_username("double--hyphen"),
            Err("Usernames can't contain two hyphens in a row.")
        );

        assert_eq!(
            validate_username("admin"),
            Err("That username is reserved.")
        );
        assert_eq!(
            validate_username("ADMIN"),
            Err("That username is reserved.")
        );
        assert_eq!(
            validate_username("Admin"),
            Err("That username is reserved.")
        );
        assert_eq!(validate_username("mod"), Err("That username is reserved."));
        assert_eq!(
            validate_username("webmaster"),
            Err("That username is reserved.")
        );
        // A reserved word with a suffix is fine.
        assert!(validate_username("admin-2").is_ok());
    }
}
