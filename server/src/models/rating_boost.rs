use arena::rating_math::activation_end;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use color_eyre::eyre::ensure;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

#[derive(Debug, PartialEq)]
pub enum BoostOutcome {
    Applied,
    CoolingDown,
    AutoDisabled,
    NoEligibleEntries,
}
#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoostAction {
    Manual,
    EnableAuto,
    DisableAuto,
}

/// Caller holds FOR NO KEY UPDATE on the parent in a READ COMMITTED transaction.
pub(crate) async fn activate_locked(
    conn: &mut PgConnection,
    snake_id: Uuid,
    automatic: bool,
    required_entry: Option<Uuid>,
) -> cja::Result<BoostOutcome> {
    let snake = sqlx::query!(
        "SELECT auto_rating_boost,last_rating_boost_at FROM battlesnakes WHERE battlesnake_id=$1",
        snake_id
    )
    .fetch_one(&mut *conn)
    .await?;
    if automatic && !snake.auto_rating_boost {
        return Ok(BoostOutcome::AutoDisabled);
    }
    let at = sqlx::query_scalar!(r#"SELECT clock_timestamp() AS "at!""#)
        .fetch_one(&mut *conn)
        .await?;
    let locked=sqlx::query!(
        "SELECT le.leaderboard_entry_id,le.games_played
 FROM leaderboard_entries le JOIN leaderboard_seasons s USING(season_id)
 JOIN leaderboard_registrations r ON r.leaderboard_id=le.leaderboard_id AND r.battlesnake_id=le.battlesnake_id
 JOIN battlesnakes b ON b.battlesnake_id=le.battlesnake_id
 WHERE le.battlesnake_id=$1 AND s.starts_at<=$2 AND (s.ends_at IS NULL OR $2<s.ends_at)
 AND r.disabled_at IS NULL AND b.deleted_at IS NULL AND b.retired_at IS NULL
 ORDER BY le.leaderboard_entry_id FOR UPDATE OF le",
        snake_id,at
    ).fetch_all(&mut *conn).await?;
    let ids: Vec<_> = locked.iter().map(|e| e.leaderboard_entry_id).collect();
    // Registration and season may have changed while waiting on scoring.
    let entries=sqlx::query!(
        "SELECT le.leaderboard_entry_id,le.games_played
 FROM leaderboard_entries le JOIN leaderboard_seasons s USING(season_id)
 JOIN leaderboard_registrations r ON r.leaderboard_id=le.leaderboard_id AND r.battlesnake_id=le.battlesnake_id
 JOIN battlesnakes b ON b.battlesnake_id=le.battlesnake_id
 WHERE le.battlesnake_id=$1 AND s.starts_at<=$2 AND (s.ends_at IS NULL OR $2<s.ends_at)
 AND r.disabled_at IS NULL AND b.deleted_at IS NULL AND b.retired_at IS NULL
 AND le.leaderboard_entry_id=ANY($3)",
        snake_id,at,&ids
    ).fetch_all(&mut *conn).await?;
    if entries.is_empty()
        || required_entry.is_some_and(|id| !entries.iter().any(|e| e.leaderboard_entry_id == id))
    {
        return Ok(BoostOutcome::NoEligibleEntries);
    }
    let Some(ends) = entries
        .iter()
        .map(|e| activation_end(e.games_played, snake.last_rating_boost_at, at))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(BoostOutcome::CoolingDown);
    };
    let accepted = sqlx::query!(
        "UPDATE battlesnakes SET last_rating_boost_at=$2 WHERE battlesnake_id=$1 AND (NOT $3 OR auto_rating_boost) AND (last_rating_boost_at IS NULL OR last_rating_boost_at <= $2::timestamptz - interval '24 hours') RETURNING battlesnake_id",
        snake_id, at, automatic
    ).fetch_optional(&mut *conn).await?;
    if accepted.is_none() {
        return Ok(BoostOutcome::CoolingDown);
    }
    for (entry, end) in entries.iter().zip(ends) {
        let result = sqlx::query!(
            "UPDATE leaderboard_entries SET boost_until_sequence=$2 WHERE leaderboard_entry_id=$1",
            entry.leaderboard_entry_id,
            end
        )
        .execute(&mut *conn)
        .await?;
        ensure!(result.rows_affected() == 1, "missing locked boost entry");
    }
    Ok(BoostOutcome::Applied)
}

pub struct Status {
    pub auto: bool,
    pub remaining: i64,
    pub next: Option<DateTime<Utc>>,
    pub eligible: bool,
}
pub async fn status(pool: &PgPool, id: Uuid) -> cja::Result<Status> {
    Ok(sqlx::query_as!(Status,r#"SELECT b.auto_rating_boost AS auto,
GREATEST(0,e.boost_until_sequence-e.games_played) AS "remaining!",
b.last_rating_boost_at+interval '24 hours' AS next,
EXISTS(SELECT FROM leaderboard_seasons s JOIN leaderboard_registrations r ON r.leaderboard_id=e.leaderboard_id AND r.battlesnake_id=e.battlesnake_id WHERE s.season_id=e.season_id AND s.starts_at<=statement_timestamp() AND (s.ends_at IS NULL OR statement_timestamp()<s.ends_at) AND r.disabled_at IS NULL AND b.deleted_at IS NULL AND b.retired_at IS NULL) AS "eligible!"
FROM leaderboard_entries e JOIN battlesnakes b USING(battlesnake_id) WHERE e.leaderboard_entry_id=$1"#,id).fetch_one(pool).await?)
}

pub async fn owner_action(
    pool: &PgPool,
    user: Uuid,
    board: Uuid,
    entry: Uuid,
    action: BoostAction,
) -> cja::Result<Option<StatusCode>> {
    let mut tx = pool.begin().await?;
    let Some(snake)=sqlx::query!(
        "SELECT b.battlesnake_id,b.user_id FROM battlesnakes b JOIN leaderboard_entries e USING(battlesnake_id) WHERE e.leaderboard_id=$1 AND e.leaderboard_entry_id=$2 FOR NO KEY UPDATE OF b",
        board,entry
    ).fetch_optional(&mut *tx).await? else{return Ok(Some(StatusCode::NOT_FOUND));};
    if snake.user_id != user {
        return Ok(Some(StatusCode::FORBIDDEN));
    }
    match action {
        BoostAction::Manual => {
            if activate_locked(&mut tx, snake.battlesnake_id, false, Some(entry)).await?
                == BoostOutcome::NoEligibleEntries
            {
                return Ok(Some(StatusCode::CONFLICT));
            }
        }
        BoostAction::EnableAuto | BoostAction::DisableAuto => {
            sqlx::query!(
                "UPDATE battlesnakes SET auto_rating_boost=$2 WHERE battlesnake_id=$1",
                snake.battlesnake_id,
                matches!(action, BoostAction::EnableAuto)
            )
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        leaderboard_ratings::tests::{create_snake, create_user},
        models::leaderboard,
    };
    use arena::rating_math::WINDOW_GAMES;
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn activates_only_current_entries_without_rating_edits(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, 3132).await?;
        let snake = create_snake(&pool, owner, "active").await?;
        let other = create_snake(&pool, owner, "other").await?;
        let mut boards = vec![];
        let mut ids = vec![];
        for i in 0..5 {
            let board: Uuid = sqlx::query_scalar(
                "INSERT INTO leaderboards(name) VALUES($1) RETURNING leaderboard_id",
            )
            .bind(format!("Boost {i}"))
            .fetch_one(&pool)
            .await?;
            boards.push(board);
            let id = leaderboard::get_or_create_entry(&pool, board, snake)
                .await?
                .unwrap()
                .leaderboard_entry_id;
            ids.push(id);
            sqlx::query(
                "UPDATE leaderboard_entries SET games_played=$2 WHERE leaderboard_entry_id=$1",
            )
            .bind(id)
            .bind(i + 3)
            .execute(&pool)
            .await?;
        }
        sqlx::query("UPDATE leaderboard_seasons SET starts_at=now()-interval '2 days',ends_at=now()+interval '1 hour' WHERE leaderboard_id=$1").bind(boards[1]).execute(&pool).await?;
        sqlx::query("UPDATE leaderboard_seasons SET starts_at=now()+interval '1 day',ends_at=NULL WHERE leaderboard_id=$1").bind(boards[2]).execute(&pool).await?;
        sqlx::query("UPDATE leaderboard_seasons SET starts_at=now()-interval '2 days',ends_at=now()-interval '1 day' WHERE leaderboard_id=$1").bind(boards[3]).execute(&pool).await?;
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at=now() WHERE leaderboard_id=$1",
        )
        .bind(boards[4])
        .execute(&pool)
        .await?;
        let unrelated = leaderboard::get_or_create_entry(&pool, boards[0], other)
            .await?
            .unwrap();
        let ratings = || {
            sqlx::query_scalar::<_,String>("SELECT ROW(public_mu,public_sigma,public_score,games_played)::text FROM leaderboard_entries ORDER BY leaderboard_entry_id").fetch_all(&pool)
        };
        let before = ratings().await?;
        sqlx::query("UPDATE leaderboard_registrations SET disabled_at=now() WHERE battlesnake_id=$1 AND leaderboard_id=$2").bind(other).bind(boards[0]).execute(&pool).await?;
        assert_eq!(
            owner_action(
                &pool,
                owner,
                boards[0],
                unrelated.leaderboard_entry_id,
                BoostAction::Manual
            )
            .await?,
            Some(StatusCode::CONFLICT)
        );
        assert!(
            status(&pool, unrelated.leaderboard_entry_id)
                .await?
                .next
                .is_none()
        );
        assert_eq!(
            owner_action(&pool, owner, boards[2], ids[2], BoostAction::Manual).await?,
            Some(StatusCode::CONFLICT)
        );
        assert!(status(&pool, ids[0]).await?.next.is_none());
        assert_eq!(
            owner_action(&pool, owner, boards[0], ids[0], BoostAction::Manual).await?,
            None
        );
        assert_eq!(ratings().await?, before);
        for (i, id) in ids.iter().enumerate() {
            let s = status(&pool, *id).await?;
            assert_eq!(s.eligible, i < 2);
            assert_eq!(s.remaining, if i < 2 { WINDOW_GAMES } else { 0 });
        }
        assert_eq!(
            status(&pool, unrelated.leaderboard_entry_id)
                .await?
                .remaining,
            0
        );
        let later: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards(name) VALUES('Later') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await?;
        let joined = leaderboard::get_or_create_entry(&pool, later, snake)
            .await?
            .unwrap();
        assert_eq!(
            status(&pool, joined.leaderboard_entry_id).await?.remaining,
            0
        );
        Ok(())
    }
}
