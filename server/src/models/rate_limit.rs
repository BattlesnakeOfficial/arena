//! Per-account rate-limit bookkeeping. Home for feature-level sliding
//! window limits; game creation lives here today, future per-feature
//! limits can sit alongside it.

use color_eyre::eyre::Context as _;
use sqlx::PgPool;
use uuid::Uuid;

/// Record one game-creation attempt without checking anything. Used
/// directly by paths that create games inside a job (tournament matches):
/// they charge the responsible user's budget but must never fail a match
/// mid-flight, so enforcement happens at the user-triggerable entry points
/// instead (`run_round`, the web flow, the API).
pub async fn record_game_creation_attempt<'e, E>(
    executor: E,
    user_id: Uuid,
    source: &str,
) -> cja::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query!(
        "INSERT INTO game_creation_attempts (user_id, source) VALUES ($1, $2)",
        user_id,
        source,
    )
    .execute(executor)
    .await
    .wrap_err("Failed to record game creation attempt")?;

    Ok(())
}

/// How many game-creation attempts `user_id` has in the trailing window.
pub async fn count_recent_game_creation_attempts(
    pool: &PgPool,
    user_id: Uuid,
    window_minutes: i32,
) -> cja::Result<i64> {
    let row = sqlx::query!(
        r#"
        SELECT COUNT(*) as "count!"
        FROM game_creation_attempts
        WHERE user_id = $1
          AND attempted_at > NOW() - make_interval(mins => $2)
        "#,
        user_id,
        window_minutes,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count game creation attempts")?;

    Ok(row.count)
}

/// Record a game-creation attempt for `user_id` from `source` (`"web"` or
/// `"api"`), then return how many attempts that user has made within the
/// trailing `window_minutes` — including the just-recorded row, so callers
/// reject when the count is strictly greater than the limit.
///
/// Recording before the count (rather than after a separate check) makes
/// the rate limit race-safe: concurrent attempts each insert first, so the
/// count every request sees reflects the others instead of all reading a
/// stale count and sailing past the gate. Rejected attempts still count,
/// so hammering the endpoint never earns extra games.
///
/// The window is shared per account across all entry points — web, API,
/// and tournament-triggered games all spend the same budget.
pub async fn record_and_count_game_creation_attempts(
    pool: &PgPool,
    user_id: Uuid,
    source: &str,
    window_minutes: i32,
) -> cja::Result<i64> {
    record_game_creation_attempt(pool, user_id, source).await?;
    count_recent_game_creation_attempts(pool, user_id, window_minutes).await
}

/// Seconds until the user's game-creation budget frees up enough for the
/// next attempt: the expiry of the attempt whose expiration is the
/// binding one. A retry succeeds only when the in-window count *before*
/// recording is <= limit - 1; with `N` attempts in window (including the
/// just-rejected one), the oldest `N - limit + 1` attempts must expire,
/// so the binding row is the one at 0-based index `N - limit` in
/// ascending `attempted_at` order. `excess` is that offset — the caller
/// passes `attempts.saturating_sub(limit)` from the count it already
/// has. With N=41/limit=40 that's the *second*-oldest attempt, not the
/// oldest — a `MIN(attempted_at)` hint understates the wait whenever the
/// window holds more than `limit` attempts.
///
/// Computed DB-side so app/DB clock skew can't mislead the hint. `None`
/// when no such row exists (nothing in window, or the offset runs past
/// the rows — e.g. pruned between count and hint); callers fall back to
/// the window. Used only on the rate-limited path, for the "try again"
/// message.
pub async fn game_creation_retry_seconds(
    pool: &PgPool,
    user_id: Uuid,
    window_minutes: i32,
    excess: i64,
) -> cja::Result<Option<i64>> {
    let row = sqlx::query!(
        r#"SELECT CEIL(EXTRACT(EPOCH FROM (
                   attempted_at + make_interval(mins => $2) - NOW()
               )))::bigint AS "retry_seconds?"
           FROM game_creation_attempts
           WHERE user_id = $1
             AND attempted_at > NOW() - make_interval(mins => $2)
           ORDER BY attempted_at ASC
           OFFSET $3
           LIMIT 1"#,
        user_id,
        window_minutes,
        excess,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to compute game-creation retry hint")?;
    Ok(row.and_then(|row| row.retry_seconds))
}

/// Retention for attempt rows, comfortably past any plausible window
/// setting so the sliding-window counts are never affected.
const PRUNE_RETENTION_HOURS: i32 = 24;

/// Delete rate-limit bookkeeping older than the retention period. The
/// tables grow with every request (including rejected ones — that's what
/// makes the limits race-safe), so a cron job calls this to keep them from
/// growing without bound.
pub async fn prune_old_attempts(pool: &PgPool) -> cja::Result<()> {
    let games = sqlx::query!(
        "DELETE FROM game_creation_attempts
         WHERE attempted_at < NOW() - make_interval(hours => $1)",
        PRUNE_RETENTION_HOURS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to prune game creation attempts")?;

    let claims = sqlx::query!(
        "DELETE FROM claim_attempts
         WHERE attempted_at < NOW() - make_interval(hours => $1)",
        PRUNE_RETENTION_HOURS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to prune claim attempts")?;

    let codes = sqlx::query!(
        "DELETE FROM customization_code_failed_attempts WHERE attempted_at < NOW() - make_interval(hours => $1)",
        PRUNE_RETENTION_HOURS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to prune code attempts")?;

    tracing::info!(
        customization_code_failed_attempts = codes.rows_affected(),
        game_creation_attempts = games.rows_affected(),
        claim_attempts = claims.rows_affected(),
        "Pruned rate-limit bookkeeping"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn create_user(pool: &PgPool, github_id: i64) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO users (external_github_id, github_login)
             VALUES ($1, $2)
             RETURNING user_id",
            github_id,
            format!("gh-user-{github_id}"),
        )
        .fetch_one(pool)
        .await?;
        Ok(row.user_id)
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn count_includes_just_recorded_attempt_and_climbs(pool: PgPool) -> cja::Result<()> {
        let user = create_user(&pool, 9001).await?;

        // The very first attempt already counts itself.
        let count = record_and_count_game_creation_attempts(&pool, user, "api", 10).await?;
        assert_eq!(count, 1);

        // Web and API attempts share the same per-account window.
        let count = record_and_count_game_creation_attempts(&pool, user, "web", 10).await?;
        assert_eq!(count, 2);

        let count = record_and_count_game_creation_attempts(&pool, user, "api", 10).await?;
        assert_eq!(count, 3);

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn attempts_are_isolated_per_user(pool: PgPool) -> cja::Result<()> {
        let user_a = create_user(&pool, 9002).await?;
        let user_b = create_user(&pool, 9003).await?;

        record_and_count_game_creation_attempts(&pool, user_a, "api", 10).await?;
        record_and_count_game_creation_attempts(&pool, user_a, "api", 10).await?;

        // User A's attempts don't count against user B.
        let count = record_and_count_game_creation_attempts(&pool, user_b, "api", 10).await?;
        assert_eq!(count, 1);

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn attempts_outside_window_do_not_count(pool: PgPool) -> cja::Result<()> {
        let user = create_user(&pool, 9004).await?;

        // Backdate an attempt to just outside a 10-minute window.
        sqlx::query!(
            "INSERT INTO game_creation_attempts (user_id, source, attempted_at)
             VALUES ($1, 'api', NOW() - INTERVAL '11 minutes')",
            user,
        )
        .execute(&pool)
        .await?;

        // And one just inside it.
        sqlx::query!(
            "INSERT INTO game_creation_attempts (user_id, source, attempted_at)
             VALUES ($1, 'api', NOW() - INTERVAL '9 minutes')",
            user,
        )
        .execute(&pool)
        .await?;

        // Fresh attempt + the 9-minute-old one; the 11-minute-old one has
        // slid out of the window.
        let count = record_and_count_game_creation_attempts(&pool, user, "api", 10).await?;
        assert_eq!(count, 2);

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn game_creation_retry_seconds_returns_binding_attempt_expiry(
        pool: PgPool,
    ) -> cja::Result<()> {
        let user = create_user(&pool, 9006).await?;

        // Staggered attempts in a 10-minute window: one at -8 min, two
        // at -2 min. (Runtime form: test-only SQL doesn't add .sqlx
        // cache entries.)
        sqlx::query(
            "INSERT INTO game_creation_attempts (user_id, source, attempted_at)
             VALUES ($1, 'api', NOW() - INTERVAL '8 minutes'),
                    ($1, 'web', NOW() - INTERVAL '2 minutes'),
                    ($1, 'api', NOW() - INTERVAL '2 minutes')",
        )
        .bind(user)
        .execute(&pool)
        .await?;

        // excess = 0 -> the oldest (-8 min) is binding: its expiry is
        // ~2 minutes away.
        let retry = game_creation_retry_seconds(&pool, user, 10, 0)
            .await?
            .expect("binding row at offset 0");
        assert!((60..=180).contains(&retry), "retry={retry}");

        // excess = 1 -> the SECOND-oldest (-2 min): expiry ~8 minutes
        // away. The discriminating case: a MIN(attempted_at) hint always
        // returns the oldest (~2 min) and fails this assertion.
        let retry = game_creation_retry_seconds(&pool, user, 10, 1)
            .await?
            .expect("binding row at offset 1");
        assert!((7 * 60..=9 * 60).contains(&retry), "retry={retry}");

        // Offset past the row count: None.
        assert!(
            game_creation_retry_seconds(&pool, user, 10, 5)
                .await?
                .is_none()
        );

        // No attempts at all: None.
        let fresh = create_user(&pool, 9007).await?;
        assert!(
            game_creation_retry_seconds(&pool, fresh, 10, 0)
                .await?
                .is_none()
        );

        // A row outside the window is never selected: one in-window row
        // with an out-of-window older row keeps offset 0 on the
        // in-window one.
        let other = create_user(&pool, 9008).await?;
        // Runtime form — same no-cache-entry rule as above.
        sqlx::query(
            "INSERT INTO game_creation_attempts (user_id, source, attempted_at)
             VALUES ($1, 'api', NOW() - INTERVAL '30 minutes'),
                    ($1, 'api', NOW() - INTERVAL '2 minutes')",
        )
        .bind(other)
        .execute(&pool)
        .await?;
        let retry = game_creation_retry_seconds(&pool, other, 10, 0)
            .await?
            .expect("in-window row only");
        assert!((7 * 60..=9 * 60).contains(&retry), "retry={retry}");

        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn prune_deletes_only_rows_past_retention(pool: PgPool) -> cja::Result<()> {
        let user = create_user(&pool, 9005).await?;

        // One row past the 24h retention, one fresh, in each table.
        sqlx::query!(
            "INSERT INTO game_creation_attempts (user_id, source, attempted_at)
             VALUES ($1, 'api', NOW() - INTERVAL '25 hours'), ($1, 'api', NOW())",
            user,
        )
        .execute(&pool)
        .await?;
        sqlx::query!(
            "INSERT INTO claim_attempts (user_id, email, attempted_at)
             VALUES ($1, 'p@example.com', NOW() - INTERVAL '25 hours'),
                    ($1, 'p@example.com', NOW())",
            user,
        )
        .execute(&pool)
        .await?;

        sqlx::query!(
            "INSERT INTO customization_code_failed_attempts (user_id, attempted_at) VALUES ($1, NOW() - INTERVAL '25 hours'), ($1, NOW())",
            user,
        ).execute(&pool).await?;

        prune_old_attempts(&pool).await?;

        let codes: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "c!" FROM customization_code_failed_attempts"#
        )
        .fetch_one(&pool)
        .await?;
        let games: i64 =
            sqlx::query_scalar!(r#"SELECT COUNT(*) as "c!" FROM game_creation_attempts"#)
                .fetch_one(&pool)
                .await?;
        let claims: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) as "c!" FROM claim_attempts"#)
            .fetch_one(&pool)
            .await?;
        assert_eq!((games, claims, codes), (1, 1, 1));

        Ok(())
    }
}
