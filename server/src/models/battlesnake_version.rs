use chrono::{DateTime, Utc};
use color_eyre::eyre::Context as _;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug)]
pub struct BattlesnakeVersion {
    pub battlesnake_version_id: Uuid,
    pub battlesnake_id: Uuid,
    pub version: String,
    pub first_seen_at: DateTime<Utc>,
    pub first_seen_game_id: Option<Uuid>,
}

const VERSION_RECORD_LOCK_TIMEOUT_SQL: &str = "SET LOCAL lock_timeout = '1s'";
pub async fn record_battlesnake_version(
    pool: &PgPool,
    battlesnake_id: Uuid,
    game_id: Uuid,
    version: Option<&str>,
) -> cja::Result<()> {
    let Some(version) = version else {
        return Ok(());
    };
    let capped: String = version.trim().chars().take(64).collect();
    let version = capped.trim_end();
    if matches!(version, "" | "(not set)") || version.contains('\0') {
        return Ok(());
    }

    let mut tx = pool.begin().await.wrap_err("Begin version observation")?;
    sqlx::query(VERSION_RECORD_LOCK_TIMEOUT_SQL)
        .execute(&mut *tx)
        .await?;
    // Lock the parent even for the first observation. A separate SELECT gets
    // a fresh READ COMMITTED snapshot after waiting for another recorder.
    sqlx::query!(
        "SELECT battlesnake_id FROM battlesnakes WHERE battlesnake_id = $1 FOR NO KEY UPDATE",
        battlesnake_id
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Lock battlesnake for version observation")?;

    let latest = sqlx::query!(
        "SELECT version, first_seen_at FROM battlesnake_versions
         WHERE battlesnake_id = $1 ORDER BY first_seen_at DESC LIMIT 1",
        battlesnake_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Read latest battlesnake version")?;

    if latest.as_ref().is_none_or(|row| row.version != version) {
        // Preserve observation order even if the clock moves backwards.
        sqlx::query!(
            "INSERT INTO battlesnake_versions (battlesnake_id, version, first_seen_game_id, first_seen_at)
             VALUES ($1, $2, $3, GREATEST(clock_timestamp(), $4::timestamptz + interval '1 microsecond'))",
            battlesnake_id,
            version,
            game_id,
            latest.as_ref().map(|row| row.first_seen_at)
        )
        .execute(&mut *tx)
        .await
        .wrap_err("Insert battlesnake version")?;
        if latest.is_some() {
            super::rating_boost::activate_locked(&mut tx, battlesnake_id, true, None).await?;
        }
    }
    tx.commit().await.wrap_err("Commit version observation")?;
    Ok(())
}

/// Returns observations in chronological order, including the lower bound.
/// Charts and boost triggers must distinguish the snake's earliest-ever row
/// (a baseline observation) from later changes, even in a filtered window.
pub async fn get_versions_for_battlesnake(
    pool: &PgPool,
    battlesnake_id: Uuid,
    since: DateTime<Utc>,
) -> cja::Result<Vec<BattlesnakeVersion>> {
    sqlx::query_as!(
        BattlesnakeVersion,
        "SELECT battlesnake_version_id, battlesnake_id, version, first_seen_at, first_seen_game_id
         FROM battlesnake_versions
         WHERE battlesnake_id = $1 AND first_seen_at >= $2 ORDER BY first_seen_at ASC",
        battlesnake_id,
        since
    )
    .fetch_all(pool)
    .await
    .wrap_err("Read battlesnake version history")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;
    use std::time::Duration;

    async fn fixture(pool: &PgPool) -> cja::Result<(Uuid, Uuid, Uuid, Uuid)> {
        let user: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username) VALUES ('versions') RETURNING user_id",
        )
        .fetch_one(pool)
        .await?;
        let snakes: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, 'one', 'https://one.example'), ($1, 'two', 'https://two.example')
             RETURNING battlesnake_id",
        )
        .bind(user)
        .fetch_all(pool)
        .await?;
        let games: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'Standard', 'waiting'), ('11x11', 'Standard', 'waiting')
             RETURNING game_id",
        )
        .fetch_all(pool)
        .await?;
        Ok((snakes[0], snakes[1], games[0], games[1]))
    }

    async fn history(pool: &PgPool, snake: Uuid) -> cja::Result<Vec<BattlesnakeVersion>> {
        get_versions_for_battlesnake(pool, snake, DateTime::UNIX_EPOCH).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn records_only_transitions(pool: PgPool) -> cja::Result<()> {
        let (snake, other, game, second) = fixture(&pool).await?;
        let unset = [
            None,
            Some(""),
            Some("  "),
            Some("(not set)"),
            Some(" (not set) "),
            Some("a\0b"),
        ];
        for value in unset {
            record_battlesnake_version(&pool, snake, game, value).await?;
            assert!(history(&pool, snake).await?.is_empty());
        }
        record_battlesnake_version(&pool, snake, game, Some("\u{2003}A ")).await?;
        let first = history(&pool, snake).await?;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].battlesnake_id, snake);
        assert_eq!(first[0].first_seen_game_id, Some(game));
        for value in [Some("A")].into_iter().chain(unset) {
            record_battlesnake_version(&pool, snake, second, value).await?;
            let rows = history(&pool, snake).await?;
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].battlesnake_version_id,
                first[0].battlesnake_version_id
            );
            assert_eq!(rows[0].first_seen_at, first[0].first_seen_at);
            assert_eq!(rows[0].first_seen_game_id, Some(game));
        }
        record_battlesnake_version(&pool, snake, second, Some("B")).await?;
        assert_eq!(history(&pool, snake).await?.len(), 2);
        record_battlesnake_version(&pool, snake, game, Some("A")).await?;
        let rows = history(&pool, snake).await?;
        assert_eq!(
            rows.iter().map(|r| r.version.as_str()).collect::<Vec<_>>(),
            ["A", "B", "A"]
        );
        assert!(
            rows.windows(2)
                .all(|w| w[0].first_seen_at < w[1].first_seen_at)
        );
        let recent = get_versions_for_battlesnake(&pool, snake, rows[1].first_seen_at).await?;
        assert_eq!(
            recent
                .iter()
                .map(|r| r.version.as_str())
                .collect::<Vec<_>>(),
            ["B", "A"]
        );
        assert!(history(&pool, other).await?.is_empty());

        sqlx::query("DELETE FROM games WHERE game_id = $1")
            .bind(game)
            .execute(&pool)
            .await?;
        let rows = history(&pool, snake).await?;
        assert_eq!(
            rows.iter()
                .map(|r| r.first_seen_game_id)
                .collect::<Vec<_>>(),
            [None, Some(second), None]
        );
        sqlx::query("DELETE FROM battlesnakes WHERE battlesnake_id = $1")
            .bind(snake)
            .execute(&pool)
            .await?;
        assert!(history(&pool, snake).await?.is_empty());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn compares_capped_unicode_labels(pool: PgPool) -> cja::Result<()> {
        let (snake, _, game, _) = fixture(&pool).await?;
        let max = "蛇".repeat(64);
        let prefix = "蛇".repeat(63);
        for value in [max.clone(), format!("{max}x"), format!("{prefix} x")] {
            record_battlesnake_version(&pool, snake, game, Some(&value)).await?;
        }
        let rows = history(&pool, snake).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].version, max);
        assert_eq!(rows[1].version, prefix);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn simultaneous_observations_serialize(pool: PgPool) -> cja::Result<()> {
        let (snake, _, game, second) = fixture(&pool).await?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(pool.connect_options().as_ref().clone())
            .await?;
        for (index, version) in ["A", "B"].into_iter().enumerate() {
            let mut holder = pool.begin().await?;
            sqlx::query("SELECT battlesnake_id FROM battlesnakes WHERE battlesnake_id = $1 FOR NO KEY UPDATE")
                .bind(snake).fetch_one(&mut *holder).await?;
            let release = async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()
                         AND wait_event_type = 'Lock'
                         AND query LIKE 'SELECT battlesnake_id FROM battlesnakes%FOR NO KEY UPDATE%'")
                        .fetch_one(&pool).await?;
                    if waiting == 2 {
                        return holder.rollback().await;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let (a, b, unlocked) = tokio::time::timeout(Duration::from_secs(30), async {
                tokio::join!(
                    record_battlesnake_version(&pool, snake, game, Some(version)),
                    record_battlesnake_version(&pool, snake, second, Some(version)),
                    release
                )
            })
            .await?;
            unlocked?;
            a?;
            b?;
            let rows = history(&pool, snake).await?;
            assert_eq!(rows.len(), index + 1);
            assert_eq!(rows[0].version, "A");
            assert_eq!(rows[index].version, version);
            assert!([Some(game), Some(second)].contains(&rows[index].first_seen_game_id));
        }
        pool.close().await;
        Ok(())
    }
    use crate::models::{
        leaderboard,
        rating_boost::{BoostAction, owner_action},
    };
    use arena::rating_math::WINDOW_GAMES;
    async fn active(pool: &PgPool, snake: Uuid) -> cja::Result<(Uuid, Uuid, Uuid)> {
        let board: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards(name) VALUES ('Version test') RETURNING leaderboard_id",
        )
        .fetch_one(pool)
        .await?;
        let user: Uuid =
            sqlx::query_scalar("SELECT user_id FROM battlesnakes WHERE battlesnake_id=$1")
                .bind(snake)
                .fetch_one(pool)
                .await?;
        let entry = leaderboard::get_or_create_entry(pool, board, snake)
            .await?
            .unwrap()
            .leaderboard_entry_id;
        Ok((user, board, entry))
    }
    async fn snapshot(pool: &PgPool, entry: Uuid) -> cja::Result<(Option<DateTime<Utc>>, i64)> {
        Ok(sqlx::query_as("SELECT last_rating_boost_at,boost_until_sequence FROM battlesnakes JOIN leaderboard_entries USING(battlesnake_id) WHERE leaderboard_entry_id=$1").bind(entry).fetch_one(pool).await?)
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn transitions_and_rollback(pool: PgPool) -> cja::Result<()> {
        let (snake, _, game, _) = fixture(&pool).await?;
        let (user, board, id) = active(&pool, snake).await?;
        for v in [None, Some("(not set)"), Some("A"), Some(" A ")] {
            record_battlesnake_version(&pool, snake, game, v).await?;
            assert_eq!(snapshot(&pool, id).await?, (None, 0));
        }
        sqlx::query("ALTER TABLE leaderboard_entries ADD CONSTRAINT reject_boost CHECK(boost_until_sequence=0)").execute(&pool).await?;
        let observe = |v: &'static str| record_battlesnake_version(&pool, snake, game, Some(v));
        assert!(observe("B").await.is_err());
        assert_eq!(snapshot(&pool, id).await?, (None, 0));
        assert_eq!(history(&pool, snake).await?.len(), 1);
        sqlx::query("ALTER TABLE leaderboard_entries DROP CONSTRAINT reject_boost")
            .execute(&pool)
            .await?;
        observe("B").await?;
        let accepted = snapshot(&pool, id).await?;
        assert!(accepted.0.is_some());
        assert_eq!(accepted.1, WINDOW_GAMES);
        observe("C").await?;
        assert_eq!(snapshot(&pool, id).await?, accepted);
        sqlx::query("UPDATE battlesnakes SET last_rating_boost_at=now()-interval '25 hours' WHERE battlesnake_id=$1").bind(snake).execute(&pool).await?;
        let aged = snapshot(&pool, id).await?;
        owner_action(&pool, user, board, id, BoostAction::DisableAuto).await?;
        observe("D").await?;
        owner_action(&pool, user, board, id, BoostAction::EnableAuto).await?;
        observe("D").await?;
        assert_eq!(snapshot(&pool, id).await?, aged);
        observe("E").await?;
        assert!(snapshot(&pool, id).await?.0 > aged.0);
        assert_eq!(
            history(&pool, snake)
                .await?
                .into_iter()
                .map(|r| r.version)
                .collect::<Vec<_>>(),
            ["A", "B", "C", "D", "E"]
        );
        Ok(())
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_timeout_retries_observation(pool: PgPool) -> cja::Result<()> {
        let (snake, _, game, _) = fixture(&pool).await?;
        let (_, _, id) = active(&pool, snake).await?;
        record_battlesnake_version(&pool, snake, game, Some("A")).await?;
        let before = snapshot(&pool, id).await?;
        let mut holder = pool.begin().await?;
        sqlx::query("SELECT 1 FROM leaderboard_entries WHERE leaderboard_entry_id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *holder)
            .await?;
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            record_battlesnake_version(&pool, snake, game, Some("B")),
        )
        .await?
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<sqlx::Error>()
                .unwrap()
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some("55P03")
        );
        assert_eq!(snapshot(&pool, id).await?, before);
        assert_eq!(history(&pool, snake).await?.len(), 1);
        holder.rollback().await?;
        record_battlesnake_version(&pool, snake, game, Some("B")).await?;
        let rows = history(&pool, snake).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].version, "B");
        let after = snapshot(&pool, id).await?;
        assert!(after.0.is_some());
        assert_eq!(after.1, WINDOW_GAMES);
        Ok(())
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn manual_and_observers_share_one_cap(pool: PgPool) -> cja::Result<()> {
        let (snake, _, game, second) = fixture(&pool).await?;
        let (user, board, id) = active(&pool, snake).await?;
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .connect_with(pool.connect_options().as_ref().clone())
            .await?;
        record_battlesnake_version(&pool, snake, game, Some("A")).await?;
        sqlx::raw_sql("CREATE TABLE accepted(at timestamptz);
CREATE FUNCTION log_boost() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO accepted VALUES(NEW.last_rating_boost_at); RETURN NEW; END $$;
CREATE TRIGGER accepted_boost AFTER UPDATE OF last_rating_boost_at ON battlesnakes FOR EACH ROW EXECUTE FUNCTION log_boost()").execute(&pool).await?;
        let mut holder = pool.begin().await?;
        sqlx::query("SELECT 1 FROM battlesnakes WHERE battlesnake_id=$1 FOR NO KEY UPDATE")
            .bind(snake)
            .fetch_one(&mut *holder)
            .await?;
        let release = async {
            loop {
                let n:i64=sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock'").fetch_one(&pool).await?;
                if n >= 3 {
                    return holder.rollback().await;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let (a, b, m, r) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                record_battlesnake_version(&pool, snake, game, Some("B")),
                record_battlesnake_version(&pool, snake, second, Some("B")),
                owner_action(&pool, user, board, id, BoostAction::Manual),
                release
            )
        })
        .await?;
        r?;
        a?;
        b?;
        assert_eq!(m?, None);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accepted")
                .fetch_one(&pool)
                .await?,
            1
        );
        assert_eq!(snapshot(&pool, id).await?.1, WINDOW_GAMES);
        assert_eq!(
            history(&pool, snake)
                .await?
                .into_iter()
                .map(|r| r.version)
                .collect::<Vec<_>>(),
            ["A", "B"]
        );
        pool.close().await;
        Ok(())
    }
}
