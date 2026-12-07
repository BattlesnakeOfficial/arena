//! Per-account rate-limit bookkeeping. Home for feature-level sliding
//! window limits; game creation lives here today, future per-feature
//! limits can sit alongside it.

use color_eyre::eyre::Context as _;
use sqlx::PgPool;
use uuid::Uuid;

use sha2::{Digest, Sha256};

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

/// Counts of signup attempts in the trailing windows (DEV-2852): the
/// global and per-IP 1-hour buckets and the per-email 24-hour bucket, each including
/// the just-recorded row.
#[derive(Debug)]
pub struct SignupAttemptCounts {
    pub by_ip: i64,
    pub by_email: i64,
    pub global: i64,
}

/// Signup starts per IP per hour (the plan's committed constant; not
/// config — the risk model is fixed).
pub const MAX_SIGNUPS_PER_IP_PER_HOUR: i64 = 10;
/// Signup starts per email per 24 hours. The by-IP bucket trusts the LB
/// only with INGRESS_TRAFFIC_INTERNAL_LOAD_BALANCER (infrastructure
/// gcp/terraform/arena.tf, DEV-2910); the global cap is the backstop if
/// ingress is widened and XFF becomes attacker-controlled again.
pub const MAX_SIGNUPS_PER_EMAIL_PER_DAY: i64 = 10;

/// Salt for the persisted signup-IP digest. Not a secret — a
/// discriminator that keeps the stored value from being a plain raw-IP
/// hash (matching arena's no-persisted-IPs policy: the row is a counting
/// key, pruned at 24h, never reversible to an address by table reads).
const IP_HASH_SALT: &[u8] = b"arena:signup_attempts:ip";

/// `hex(sha256(salt || ip))` — the stored form of a signup IP. Crate-visible
/// so route tests can compute seed digests.
pub(crate) fn hash_ip(ip: &str) -> String {
    let mut input = IP_HASH_SALT.to_vec();
    input.extend_from_slice(ip.as_bytes());
    hex::encode(Sha256::digest(&input))
}

/// Record one signup start `(ip_hash, email)` then count the windows,
/// including the just-recorded row, so callers reject when a count is strictly greater than the limit. Record-before-check makes
/// the limit race-safe (same pattern as the other attempt tables);
/// rejected attempts still count. A NULL ip (no XFF, tests/dev) never
/// matches the by-IP bucket, so those requests still count globally and by email.
pub async fn record_and_count_signup_attempts(
    pool: &PgPool,
    ip: Option<&str>,
    email: &str,
) -> cja::Result<SignupAttemptCounts> {
    let ip_hash = ip.map(hash_ip);
    sqlx::query!(
        "INSERT INTO signup_attempts (ip_hash, email) VALUES ($1, $2)",
        ip_hash,
        email,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to record signup attempt")?;

    let row = sqlx::query!(
        r#"
        SELECT COUNT(*) FILTER (WHERE ip_hash = $2 AND attempted_at > NOW() - INTERVAL '1 hour') AS "by_ip!",
               COUNT(*) FILTER (WHERE lower(email) = lower($1) AND attempted_at > NOW() - INTERVAL '24 hours') AS "by_email!"
        FROM signup_attempts
        WHERE attempted_at > NOW() - INTERVAL '24 hours'
          AND (ip_hash = $2 OR lower(email) = lower($1))
        "#,
        email,
        ip_hash,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count signup attempts")?;

    let global = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "global!" FROM signup_attempts
           WHERE attempted_at > NOW() - INTERVAL '1 hour'"#,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count global signup attempts")?;

    Ok(SignupAttemptCounts {
        by_ip: row.by_ip,
        by_email: row.by_email,
        global,
    })
}

/// Atomically claim this kind's alert for the current clock hour across
/// instances. Claim before sending: a failed send still consumes the window.
pub async fn claim_global_cap_alert(pool: &PgPool, kind: &str) -> cja::Result<bool> {
    let result = sqlx::query!(
        "INSERT INTO global_cap_alerts (kind, window_start)
         VALUES ($1, date_trunc('hour', NOW())) ON CONFLICT DO NOTHING",
        kind,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to claim global cap alert")?;
    Ok(result.rows_affected() == 1)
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

    let signups = sqlx::query!(
        "DELETE FROM signup_attempts WHERE attempted_at < NOW() - make_interval(hours => $1)",
        PRUNE_RETENTION_HOURS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to prune signup attempts")?;

    let recoveries = sqlx::query!(
        "DELETE FROM recovery_attempts WHERE attempted_at < NOW() - make_interval(hours => $1)",
        PRUNE_RETENTION_HOURS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to prune recovery attempts")?;

    let alerts = sqlx::query!(
        "DELETE FROM global_cap_alerts WHERE window_start < NOW() - make_interval(hours => $1)",
        PRUNE_RETENTION_HOURS,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to prune global cap alerts")?;

    tracing::info!(
        global_cap_alerts = alerts.rows_affected(),
        customization_code_failed_attempts = codes.rows_affected(),
        game_creation_attempts = games.rows_affected(),
        claim_attempts = claims.rows_affected(),
        signup_attempts = signups.rows_affected(),
        recovery_attempts = recoveries.rows_affected(),
        "Pruned rate-limit bookkeeping"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn create_user(pool: &PgPool, github_id: i64) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO users (username)
             VALUES ($1)
             RETURNING user_id",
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
    async fn signup_attempts_count_both_windows_and_slide(pool: PgPool) -> cja::Result<()> {
        // A fresh insert counts itself in both buckets.
        let counts =
            record_and_count_signup_attempts(&pool, Some("203.0.113.10"), "a@example.com").await?;
        assert_eq!((counts.by_ip, counts.by_email), (1, 1));

        // Another email from the same IP: by_ip climbs, by_email isolated.
        let counts =
            record_and_count_signup_attempts(&pool, Some("203.0.113.10"), "b@example.com").await?;
        assert_eq!((counts.by_ip, counts.by_email), (2, 1));

        // Same email from a different IP: by_email climbs, by_ip isolated.
        let counts =
            record_and_count_signup_attempts(&pool, Some("198.51.100.7"), "a@example.com").await?;
        assert_eq!((counts.by_ip, counts.by_email), (1, 2));

        // Case-insensitive email matching.
        let counts =
            record_and_count_signup_attempts(&pool, Some("198.51.100.8"), "A@Example.com").await?;
        assert_eq!(counts.by_email, 3, "emails match case-insensitively");

        // NULL-ip rows never count by IP but do count by email.
        let counts = record_and_count_signup_attempts(&pool, None, "a@example.com").await?;
        assert_eq!((counts.by_ip, counts.by_email), (0, 4));

        // Backdated rows slide out of their windows: a 2-hour-old row
        // leaves the 1-hour by-IP bucket; a 25-hour-old row leaves both.
        sqlx::query!(
            "INSERT INTO signup_attempts (ip_hash, email, attempted_at)
             VALUES ($1, 'old@example.com', NOW() - INTERVAL '2 hours'),
                    ($1, 'veryold@example.com', NOW() - INTERVAL '25 hours')",
            hash_ip("203.0.113.10"),
        )
        .execute(&pool)
        .await?;
        let counts = record_and_count_signup_attempts(&pool, None, "a@example.com").await?;
        // The seeded rows share the IP but a different email: by_ip for a
        // NULL-hash request never matches; by_email still counts a's rows.
        assert_eq!((counts.by_ip, counts.by_email), (0, 5));
        let counts =
            record_and_count_signup_attempts(&pool, Some("203.0.113.10"), "fresh@example.com")
                .await?;
        // by_ip: rows with this ip_hash in the last hour. The 2h and 25h-old
        // seeded rows are outside; the 2 earlier same-IP rows from this test
        // are still inside 1h, plus this one = 3. The 25h-old row also fell
        // out of the 24h WHERE scope entirely.
        assert_eq!(
            counts.by_ip, 3,
            "backdated rows slide out of the by-IP window"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn signup_global_count_includes_every_caller_and_slides(pool: PgPool) -> cja::Result<()> {
        let first =
            record_and_count_signup_attempts(&pool, Some("203.0.113.1"), "one@example.com").await?;
        assert_eq!(first.global, 1);
        let second =
            record_and_count_signup_attempts(&pool, Some("198.51.100.2"), "two@example.com")
                .await?;
        assert_eq!((second.global, second.by_ip, second.by_email), (2, 1, 1));
        sqlx::query("UPDATE signup_attempts SET attempted_at = NOW() - INTERVAL '2 hours' WHERE email = 'one@example.com'")
            .execute(&pool).await?;
        let third = record_and_count_signup_attempts(&pool, None, "three@example.com").await?;
        assert_eq!((third.global, third.by_ip, third.by_email), (2, 0, 1));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn global_cap_alert_claim_is_per_kind_and_clock_hour(pool: PgPool) -> cja::Result<()> {
        sqlx::query("INSERT INTO global_cap_alerts (kind, window_start) VALUES ('signup', '2000-01-01T00:00:00Z')")
            .execute(&pool).await?;
        assert!(claim_global_cap_alert(&pool, "signup").await?);
        assert!(!claim_global_cap_alert(&pool, "signup").await?);
        assert!(claim_global_cap_alert(&pool, "recovery").await?);
        assert!(!claim_global_cap_alert(&pool, "recovery").await?);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM global_cap_alerts")
            .fetch_one(&pool)
            .await?;
        assert_eq!(rows, 3);
        Ok(())
    }

    #[test]
    fn hash_ip_is_stable_and_discriminating() {
        assert_eq!(hash_ip("203.0.113.10"), hash_ip("203.0.113.10"));
        assert_ne!(hash_ip("203.0.113.10"), hash_ip("198.51.100.7"));
        // Distinct from a plain unsalted sha256 of the same input.
        let plain = hex::encode(Sha256::digest(b"203.0.113.10"));
        assert_ne!(hash_ip("203.0.113.10"), plain);
        // Two different IPs hash to different digests.
        assert_ne!(hash_ip("a"), hash_ip("b"));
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
        sqlx::query!(
            "INSERT INTO signup_attempts (ip_hash, email, attempted_at)
             VALUES ($1, 'prune@example.com', NOW() - INTERVAL '25 hours'),
                    ($1, 'prune@example.com', NOW())",
            hash_ip("203.0.113.99"),
        )
        .execute(&pool)
        .await?;
        sqlx::query!(
            "INSERT INTO recovery_attempts (kind, ip_hash, attempted_at)
             VALUES ('request', $1, NOW() - INTERVAL '25 hours'),
                    ('request', $1, NOW())",
            hash_ip("203.0.113.99"),
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            "INSERT INTO global_cap_alerts (kind, window_start)
             VALUES ('signup', NOW() - INTERVAL '25 hours'), ('signup', NOW())",
        )
        .execute(&pool)
        .await?;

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
        let signups: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "c!" FROM signup_attempts"#)
            .fetch_one(&pool)
            .await?;
        let recoveries: i64 =
            sqlx::query_scalar!(r#"SELECT COUNT(*) AS "c!" FROM recovery_attempts"#)
                .fetch_one(&pool)
                .await?;
        let alerts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM global_cap_alerts")
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            (games, claims, codes, signups, recoveries, alerts),
            (1, 1, 1, 1, 1, 1)
        );
        let fresh_alert: bool = sqlx::query_scalar(
            "SELECT window_start > NOW() - INTERVAL '1 hour' FROM global_cap_alerts",
        )
        .fetch_one(&pool)
        .await?;
        assert!(fresh_alert);

        Ok(())
    }
}
