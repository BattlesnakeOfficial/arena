//! Rebuild only the public track, in canonical game order.
use crate::scoring::weng_lin::rate_game;
use color_eyre::eyre::{Context, ensure, eyre};
use sqlx::{Connection, PgConnection, PgPool};
use std::{collections::HashMap, time::Duration};
use tokio::time::{Instant, sleep, timeout_at};
use uuid::Uuid;

struct Settings {
    work: Duration,
    reserve: Duration,
    lock_ms: i32,
    backoff: Duration,
    page_size: i64,
}

const PRODUCTION: Settings = Settings {
    work: Duration::from_secs(540),
    reserve: Duration::from_secs(60),
    lock_ms: 10000,
    backoff: Duration::from_secs(5),
    page_size: 2000,
};

pub(crate) async fn replay(pool: &PgPool) -> cja::Result<()> {
    run(pool, PRODUCTION).await
}

async fn run(pool: &PgPool, settings: Settings) -> cja::Result<()> {
    let deadline = Instant::now() + settings.work;
    let finish = deadline + settings.reserve;
    // Never return a session with an uncertain transaction to the pool.
    let mut conn = timeout_at(deadline, pool.acquire()).await??.detach();
    let pid = timeout_at(
        deadline,
        sqlx::query_scalar!("SELECT pg_backend_pid()").fetch_one(&mut conn),
    )
    .await??;
    eprintln!(
        "Replay backend {pid:?}. Confirm release and persisted state if completion is uncertain."
    );
    let mut attempt = 1;
    loop {
        let mut tx = timeout_at(deadline, conn.begin()).await??;
        let mut retry = false;
        let work = timeout_at(deadline, async {
            sqlx::query!("SET LOCAL statement_timeout = '30s'")
                .execute(&mut *tx).await?;
            sqlx::query!("SET LOCAL idle_in_transaction_session_timeout = '30s'")
                .execute(&mut *tx).await?;
            sqlx::query!("SELECT set_config('lock_timeout', $1, true)", format!("{}ms", settings.lock_ms))
                .fetch_one(&mut *tx).await?;
            if let Err(err) = sqlx::query!("LOCK TABLE leaderboard_games, leaderboard_entries, leaderboard_game_results IN EXCLUSIVE MODE")
                .execute(&mut *tx).await
            {
                retry = err.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03");
                return Err(err.into());
            }
            rebuild(&mut tx, deadline, settings.page_size).await
        }).await;
        let error = match work {
            Ok(Ok(())) if Instant::now() < deadline => {
                timeout_at(finish, tx.commit())
                    .await
                    .wrap_err("commit timeout, verify backend and persisted state")??;
                return Ok(());
            }
            Ok(Err(err)) => err,
            _ => {
                retry = false;
                eyre!("replay work deadline exceeded")
            }
        };
        timeout_at(finish, tx.rollback())
            .await
            .wrap_err("rollback timeout, verify backend and persisted state")??;
        if !retry || attempt == 3 {
            return Err(error.wrap_err(format!("replay attempt {attempt}")));
        }
        timeout_at(deadline, sleep(settings.backoff * attempt)).await?;
        attempt += 1;
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Inventory {
    pub(crate) singletons: i64,
    pub(crate) depleted: i64,
    pub(crate) complete: i64,
    pub(crate) missing_or_insufficient_seats: i64,
}

pub(crate) async fn inventory(conn: &mut PgConnection) -> cja::Result<Inventory> {
    Ok(sqlx::query_as!(
        Inventory,
        r#"
        WITH survivors AS (
            SELECT leaderboard_game_id, count(*) n FROM leaderboard_game_results GROUP BY 1
        ), seats AS (
            SELECT game_id, count(*) n FROM game_battlesnakes GROUP BY 1
        )
        SELECT count(*) FILTER (WHERE s.n=1 AND b.n IS NOT NULL) AS "singletons!",
               count(*) FILTER (WHERE s.n>=2 AND s.n<b.n) AS "depleted!",
               count(*) FILTER (WHERE s.n>=2 AND s.n=b.n) AS "complete!",
               count(*) FILTER (WHERE b.n IS NULL OR s.n>b.n) AS "missing_or_insufficient_seats!"
        FROM survivors s JOIN leaderboard_games g USING (leaderboard_game_id)
        LEFT JOIN seats b USING (game_id)"#
    )
    .fetch_one(conn)
    .await?)
}

struct Prior {
    mu: f64,
    sigma: f64,
    ordinal: i64,
}

pub(crate) fn groups<T>(rows: &[T], id: fn(&T) -> Uuid) -> impl Iterator<Item = &[T]> {
    rows.chunk_by(move |a, b| id(a) == id(b))
}

pub(crate) async fn validate_participants(conn: &mut PgConnection) -> cja::Result<()> {
    if let Some(row) = sqlx::query!(r#"
        SELECT r.leaderboard_game_id,r.leaderboard_entry_id,min(r.placement) placement,count(*) n
        FROM leaderboard_game_results r JOIN leaderboard_games g USING (leaderboard_game_id)
        JOIN leaderboard_entries e USING (leaderboard_entry_id)
        GROUP BY r.leaderboard_game_id,r.leaderboard_entry_id,g.season_id,e.season_id,g.leaderboard_id,e.leaderboard_id
        HAVING count(*)<>1 OR min(r.placement)<=0 OR g.season_id IS NULL OR e.season_id IS NULL
            OR g.season_id IS DISTINCT FROM e.season_id OR g.leaderboard_id IS DISTINCT FROM e.leaderboard_id
        LIMIT 1"#)
    .fetch_optional(&mut *conn).await? {
        return Err(eyre!("invalid participant game {} entry {} count {:?} placement {:?}",
            row.leaderboard_game_id, row.leaderboard_entry_id, row.n, row.placement));
    }
    Ok(())
}

async fn rebuild(conn: &mut PgConnection, deadline: Instant, page_size: i64) -> cja::Result<()> {
    eprintln!("{:?}", inventory(conn).await?);
    validate_participants(conn).await?;
    let entries = sqlx::query!(r#"
        SELECT e.leaderboard_entry_id,e.season_id,e.games_played,count(r.leaderboard_game_result_id) AS "n!"
        FROM leaderboard_entries e LEFT JOIN leaderboard_game_results r USING (leaderboard_entry_id)
        GROUP BY e.leaderboard_entry_id"#)
    .fetch_all(&mut *conn).await?;
    let mut priors = HashMap::new();
    for entry in &entries {
        ensure!(
            entry.season_id.is_some() && entry.n == i64::from(entry.games_played),
            "entry {} season {:?} has {} results vs {} games",
            entry.leaderboard_entry_id,
            entry.season_id,
            entry.n,
            entry.games_played
        );
        priors.insert(
            entry.leaderboard_entry_id,
            Prior {
                mu: 25.,
                sigma: 8.333,
                ordinal: 0,
            },
        );
    }
    ensure!(page_size > 0, "invalid replay page size");
    let games=sqlx::query_scalar!("SELECT g.leaderboard_game_id FROM leaderboard_games g WHERE EXISTS (SELECT FROM leaderboard_game_results r WHERE r.leaderboard_game_id=g.leaderboard_game_id) ORDER BY g.season_id,g.public_apply_order NULLS FIRST,g.created_at,g.leaderboard_game_id").fetch_all(&mut *conn).await?;
    for (page, chunk) in games.chunks(page_size as usize).enumerate() {
        ensure!(Instant::now() < deadline, "page deadline exceeded");
        let rows=sqlx::query!("SELECT r.leaderboard_game_id,r.leaderboard_game_result_id,r.leaderboard_entry_id,r.placement,r.public_tau
FROM unnest($1::uuid[]) WITH ORDINALITY AS p(leaderboard_game_id,ord)
JOIN leaderboard_game_results r USING(leaderboard_game_id)
ORDER BY p.ord,r.leaderboard_entry_id",chunk).fetch_all(&mut *conn).await?;
        let (mut ids, mut scores, mut sequences) = (Vec::new(), Vec::new(), Vec::new());
        let (mut mu_before, mut sigma_before) = (Vec::new(), Vec::new());
        let (mut mu_after, mut sigma_after) = (Vec::new(), Vec::new());
        for group in groups(&rows, |r| r.leaderboard_game_id) {
            let mut inputs = Vec::with_capacity(group.len());
            for r in group {
                let prior = priors
                    .get(&r.leaderboard_entry_id)
                    .ok_or_else(|| eyre!("unknown entry {}", r.leaderboard_entry_id))?;
                inputs.push((prior.mu, prior.sigma, r.placement, r.public_tau));
            }
            // A lone survivor advances history without even inflating sigma.
            let updates = (group.len() > 1).then(|| rate_game(&inputs));
            for (i, r) in group.iter().enumerate() {
                let prior = priors
                    .get_mut(&r.leaderboard_entry_id)
                    .ok_or_else(|| eyre!("unknown entry {}", r.leaderboard_entry_id))?;
                mu_before.push(prior.mu);
                sigma_before.push(prior.sigma);
                if let Some(ref updated) = updates {
                    let rating = updated.get(i).ok_or_else(|| {
                        eyre!("missing rating for result {}", r.leaderboard_game_result_id)
                    })?;
                    prior.mu = rating.rating;
                    prior.sigma = rating.uncertainty;
                }
                prior.ordinal += 1;
                ids.push(r.leaderboard_game_result_id);
                scores.push(prior.mu - 3. * prior.sigma);
                sequences.push(prior.ordinal);
                mu_after.push(prior.mu);
                sigma_after.push(prior.sigma);
            }
        }
        let written = sqlx::query!("UPDATE leaderboard_game_results r SET public_score_after=u.score, public_sequence=u.seq,
                public_mu_before=u.mu0, public_sigma_before=u.s0, public_mu_after=u.mu1, public_sigma_after=u.s1
            FROM unnest($1::uuid[],$2::float8[],$3::bigint[],$4::float8[],$5::float8[],$6::float8[],$7::float8[])
                u(id,score,seq,mu0,s0,mu1,s1)
            WHERE r.leaderboard_game_result_id=u.id",
            &ids[..], &scores[..], &sequences[..],
            &mu_before[..], &sigma_before[..], &mu_after[..], &sigma_after[..]
        )
        .execute(&mut *conn).await?;
        ensure!(
            written.rows_affected() == ids.len() as u64,
            "incomplete page at {page}"
        );
    }
    for batch in entries.chunks(2000) {
        ensure!(Instant::now() < deadline, "entry deadline exceeded");
        let (mut ids, mut mus, mut sigmas) = (Vec::new(), Vec::new(), Vec::new());
        for entry in batch {
            let id = entry.leaderboard_entry_id;
            let prior = priors.get(&id).ok_or_else(|| eyre!("unknown entry {id}"))?;
            ensure!(
                prior.ordinal == entry.n,
                "entry {id} replayed {} of {}",
                prior.ordinal,
                entry.n
            );
            ids.push(id);
            mus.push(prior.mu);
            sigmas.push(prior.sigma);
        }
        let written = sqlx::query!(
            "UPDATE leaderboard_entries e SET public_mu=u.mu, public_sigma=u.sigma
            FROM unnest($1::uuid[],$2::float8[],$3::float8[]) u(id,mu,sigma)
            WHERE e.leaderboard_entry_id=u.id",
            &ids[..],
            &mus[..],
            &sigmas[..]
        )
        .execute(&mut *conn)
        .await?;
        ensure!(
            written.rows_affected() == ids.len() as u64,
            "incomplete entry batch"
        );
    }
    verify(conn).await
}

/// Check the persisted public track: per-entry scalar history, then the
/// μ/σ audit pairs (finite, consistent with the score, continuous across
/// `public_sequence`, and ending at the entry's terminal pair).
pub(crate) async fn verify(conn: &mut PgConnection) -> cja::Result<()> {
    if let Some(id) = sqlx::query_scalar!(r#"
        SELECT e.leaderboard_entry_id FROM leaderboard_entries e
        LEFT JOIN leaderboard_game_results r USING (leaderboard_entry_id)
        GROUP BY e.leaderboard_entry_id
        HAVING NOT (abs(e.public_score) < 'Infinity'::float8)
            OR count(r.leaderboard_game_result_id)<>e.games_played
            OR count(DISTINCT r.public_sequence)<>e.games_played
            OR count(r.public_score_after)<>e.games_played
            OR max(abs(r.public_score_after)) >= 'Infinity'::float8
            OR min(r.public_sequence)<>1 OR max(r.public_sequence)<>e.games_played
            OR abs(max(r.public_score_after) FILTER (WHERE r.public_sequence=e.games_played)-e.public_score)>1e-9
        LIMIT 1"#)
    .fetch_optional(&mut *conn).await?{
        return Err(eyre!("public verification failed for entry {id}"));
    }
    if let Some(row) = sqlx::query!(
        r#"
        SELECT leaderboard_entry_id AS "id!", public_sequence AS "seq?" FROM (
          SELECT r.leaderboard_entry_id, r.public_sequence, r.public_score_after,
                 r.public_mu_before, r.public_sigma_before, r.public_mu_after, r.public_sigma_after,
                 lag(r.public_mu_after)    OVER w AS prev_mu,
                 lag(r.public_sigma_after) OVER w AS prev_sigma,
                 row_number() OVER w AS n,
                 count(*) OVER (PARTITION BY r.leaderboard_entry_id) AS total,
                 e.public_mu AS entry_mu, e.public_sigma AS entry_sigma
          FROM leaderboard_game_results r JOIN leaderboard_entries e USING (leaderboard_entry_id)
          WINDOW w AS (PARTITION BY r.leaderboard_entry_id ORDER BY r.public_sequence)
        ) x
        WHERE NOT coalesce(abs(public_mu_before)    < 'Infinity'::float8, false)
           OR NOT coalesce(abs(public_sigma_before) < 'Infinity'::float8, false)
           OR NOT coalesce(abs(public_mu_after)     < 'Infinity'::float8, false)
           OR NOT coalesce(abs(public_sigma_after)  < 'Infinity'::float8, false)
           OR NOT coalesce(public_sigma_before > 0 AND public_sigma_after > 0, false)
           OR abs(public_score_after - (public_mu_after - 3 * public_sigma_after)) > 1e-9
           OR (n = 1 AND (abs(public_mu_before - 25) > 1e-9 OR abs(public_sigma_before - 8.333) > 1e-9))
           OR (n > 1 AND (abs(public_mu_before - prev_mu) > 1e-9 OR abs(public_sigma_before - prev_sigma) > 1e-9))
           OR (n = total AND (abs(entry_mu - public_mu_after) > 1e-9 OR abs(entry_sigma - public_sigma_after) > 1e-9))
        LIMIT 1"#
    )
    .fetch_optional(&mut *conn)
    .await?
    {
        return Err(eyre!(
            "public audit verification failed for entry {} sequence {:?}",
            row.id,
            row.seq
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        leaderboard_ratings::{tests::*, update_ratings},
        models::leaderboard,
        scoring::{
            ScoringRegistry, food_eaten::FoodEatenScoring, weng_lin::WengLinScoring,
            win_rate::WinRateScoring,
        },
        state::AppState,
    };

    pub(crate) async fn setup(pool: &PgPool) -> cja::Result<(AppState, Uuid, [Uuid; 5])> {
        let user = create_user(pool, 3110).await?;
        let board = sqlx::query_scalar(
            "INSERT INTO leaderboards(name) VALUES ('Replay') RETURNING leaderboard_id",
        )
        .fetch_one(pool)
        .await?;
        let mut ids = [Uuid::nil(); 5];
        for (i, id) in ids.iter_mut().enumerate() {
            let snake = create_snake(pool, user, &format!("snake-{i}")).await?;
            *id = leaderboard::get_or_create_entry(pool, board, snake)
                .await?
                .unwrap()
                .leaderboard_entry_id;
        }
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        Ok((state, board, ids))
    }

    async fn capture(pool: &PgPool) -> cja::Result<Vec<(String, String)>> {
        Ok(sqlx::query_as("SELECT ROW(e.public_mu,e.public_sigma,e.public_score,r.public_score_after,r.public_sequence,
            r.public_mu_before,r.public_sigma_before,r.public_mu_after,r.public_sigma_after)::text,
        ROW(e.leaderboard_entry_id,e.games_played,e.first_place_finishes,e.non_first_finishes,
            r.leaderboard_game_result_id,r.public_tau,r.placement,r.food_eaten)::text
        FROM leaderboard_entries e LEFT JOIN leaderboard_game_results r USING(leaderboard_entry_id)
        ORDER BY e.leaderboard_entry_id,r.leaderboard_game_result_id").fetch_all(pool).await?)
    }

    async fn assert_history(pool: &PgPool, games: &[(Uuid, Vec<(Uuid, i32)>)]) -> cja::Result<()> {
        let mut state = HashMap::new();
        let mut total = 0_i64;
        for (game, participants) in games {
            let inputs: Vec<_> = participants
                .iter()
                .map(|&(id, rank)| {
                    let &(mu, sigma, _) = state.get(&id).unwrap_or(&(25., 8.333, 0_i64));
                    (mu, sigma, rank, 0.01)
                })
                .collect();
            let outputs = (inputs.len() > 1).then(|| rate_game(&inputs));
            for (i, &(id, _)) in participants.iter().enumerate() {
                let (mu, sigma, n) = state.entry(id).or_insert((25., 8.333, 0_i64));
                let (mu0, sigma0) = (*mu, *sigma);
                if let Some(ref ratings) = outputs {
                    *mu = ratings[i].rating;
                    *sigma = ratings[i].uncertainty;
                }
                *n += 1;
                total += 1;
                let (score, seq, pair): (f64, i64, [f64; 4]) = {
                    let row: (f64, i64, f64, f64, f64, f64) = sqlx::query_as(
                        "SELECT public_score_after, public_sequence, public_mu_before,
                            public_sigma_before, public_mu_after, public_sigma_after
                         FROM leaderboard_game_results
                         WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2",
                    )
                    .bind(game)
                    .bind(id)
                    .fetch_one(pool)
                    .await?;
                    (row.0, row.1, [row.2, row.3, row.4, row.5])
                };
                assert_eq!(seq, *n);
                assert!((score - (*mu - 3. * *sigma)).abs() < 1e-9);
                for (stored, expected) in pair.into_iter().zip([mu0, sigma0, *mu, *sigma]) {
                    assert!((stored - expected).abs() < 1e-9);
                }
            }
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM leaderboard_game_results")
                .fetch_one(pool)
                .await?,
            total
        );
        for (id,m,s,n) in sqlx::query_as::<_,(Uuid,f64,f64,i32)>("SELECT leaderboard_entry_id,public_mu,public_sigma,games_played FROM leaderboard_entries").fetch_all(pool).await?{
            let (mu,sigma,count)=state.remove(&id).unwrap_or((25.,8.333,0));
            assert!((mu-m).abs()<1e-9 && (sigma-s).abs()<1e-9);
            assert_eq!(count,i64::from(n));
        }
        assert!(state.is_empty());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rebuilds_canonical_history(pool: PgPool) -> cja::Result<()> {
        let (state, board, [a, b, c, d, _]) = setup(&pool).await?;
        let mut games = vec![
            (Uuid::from_u128(1), vec![(a, 1), (b, 2)]),
            (Uuid::from_u128(2), vec![(a, 1), (d, 2)]),
            (Uuid::from_u128(3), vec![(d, 1), (a, 2), (b, 2), (c, 4)]),
            (Uuid::from_u128(4), vec![(a, 1), (c, 1)]),
        ];
        for (game, seats) in games.iter().rev() {
            finished_game_with_lb_game_id(&pool, board, *game, seats).await?;
            update_ratings(&state, *game).await?;
        }
        sqlx::query("UPDATE leaderboard_games SET public_apply_order=NULL,created_at=now()")
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE game_battlesnakes SET leaderboard_entry_id=NULL,battlesnake_id=(SELECT battlesnake_id FROM leaderboard_entries WHERE leaderboard_entry_id=$1) WHERE leaderboard_entry_id=$1").bind(d).execute(&pool).await?;
        sqlx::query("DELETE FROM leaderboard_entries WHERE leaderboard_entry_id=$1")
            .bind(d)
            .execute(&pool)
            .await?;
        for (_, seats) in &mut games {
            seats.retain(|&(id, _)| id != d);
        }
        assert_eq!(
            inventory(&mut *pool.acquire().await?).await?,
            Inventory {
                singletons: 1,
                depleted: 1,
                complete: 2,
                missing_or_insufficient_seats: 0,
            }
        );
        sqlx::query("UPDATE leaderboard_entries SET public_mu=-10,public_sigma=1")
            .execute(&pool)
            .await?;
        sqlx::query(
            "UPDATE leaderboard_game_results SET public_sequence=NULL,public_score_after=NULL,
             public_mu_before=NULL,public_sigma_before=NULL,public_mu_after=NULL,public_sigma_after=NULL",
        )
        .execute(&pool)
        .await?;
        let before = capture(&pool).await?;
        run(
            &pool,
            Settings {
                page_size: 2,
                ..PRODUCTION
            },
        )
        .await?;
        assert_history(&pool, &games).await?;
        let after = capture(&pool).await?;
        assert!(before.iter().map(|x| &x.1).eq(after.iter().map(|x| &x.1)));
        replay(&pool).await?;
        assert_eq!(after, capture(&pool).await?);
        let seats = vec![(a, 2), (b, 1)];
        let late = finished_game(&pool, board, &seats).await?;
        sqlx::query("UPDATE leaderboard_games SET created_at=now()-interval '1 day' WHERE leaderboard_game_id=$1").bind(late).execute(&pool).await?;
        update_ratings(&state, late).await?;
        sqlx::query("UPDATE leaderboard_games SET public_apply_order=NULL")
            .execute(&pool)
            .await?;
        games.insert(0, (late, seats));
        // Reuse the same snakes in a different season with an independent draw.
        let draw = finished_game(&pool, board, &[(a, 1), (b, 1)]).await?;
        let season:Uuid = sqlx::query_scalar("INSERT INTO leaderboard_seasons(leaderboard_id,name,starts_at,ends_at) VALUES ($1,'Earlier',now()-interval '5 days',now()-interval '4 days') RETURNING season_id").bind(board).fetch_one(&pool).await?;
        let mut fresh = vec![];
        for old in [a, b] {
            let id:Uuid = sqlx::query_scalar("INSERT INTO leaderboard_entries(leaderboard_id,battlesnake_id,season_id) SELECT leaderboard_id,battlesnake_id,$2 FROM leaderboard_entries WHERE leaderboard_entry_id=$1 RETURNING leaderboard_entry_id").bind(old).bind(season).fetch_one(&pool).await?;
            sqlx::query("UPDATE game_battlesnakes SET leaderboard_entry_id=$1 WHERE leaderboard_entry_id=$2 AND game_id=(SELECT game_id FROM leaderboard_games WHERE leaderboard_game_id=$3)").bind(id).bind(old).bind(draw).execute(&pool).await?;
            fresh.push((id, 1));
        }
        sqlx::query("UPDATE leaderboard_games SET season_id=$1 WHERE leaderboard_game_id=$2")
            .bind(season)
            .bind(draw)
            .execute(&pool)
            .await?;
        update_ratings(&state, draw).await?;
        games.push((draw, fresh));
        replay(&pool).await?;
        assert_history(&pool, &games).await?;
        let repaired = capture(&pool).await?;
        replay(&pool).await?;
        assert_eq!(repaired, capture(&pool).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn inventory_counts_missing_and_insufficient_seats_once(pool: PgPool) -> cja::Result<()> {
        let (state, board, [a, b, ..]) = setup(&pool).await?;
        let missing = finished_game(&pool, board, &[(a, 1), (b, 2)]).await?;
        let short = finished_game(&pool, board, &[(a, 2), (b, 1)]).await?;
        update_ratings(&state, missing).await?;
        update_ratings(&state, short).await?;
        // Leave one result with no seats in the first game and two results with one seat in the second.
        sqlx::query(
            "DELETE FROM leaderboard_game_results
             WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2",
        )
        .bind(missing)
        .bind(b)
        .execute(&pool)
        .await?;
        sqlx::query(
            "DELETE FROM game_battlesnakes s USING leaderboard_games g
             WHERE s.game_id=g.game_id AND (g.leaderboard_game_id=$1
                OR (g.leaderboard_game_id=$2 AND s.leaderboard_entry_id=$3))",
        )
        .bind(missing)
        .bind(short)
        .bind(b)
        .execute(&pool)
        .await?;
        assert_eq!(
            inventory(&mut *pool.acquire().await?).await?,
            Inventory {
                singletons: 0,
                depleted: 0,
                complete: 0,
                missing_or_insufficient_seats: 2,
            }
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retries_only_lock_acquisition(pool: PgPool) -> cja::Result<()> {
        setup(&pool).await?;
        let before = capture(&pool).await?;
        let mut holder = pool.begin().await?;
        sqlx::query("LOCK TABLE leaderboard_entries IN ROW SHARE MODE")
            .execute(&mut *holder)
            .await?;
        let err = run(
            &pool,
            Settings {
                lock_ms: 30,
                backoff: Duration::from_millis(5),
                work: Duration::from_secs(3),
                ..PRODUCTION
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("attempt 3"));
        assert_eq!(before, capture(&pool).await?);
        holder.rollback().await?;
        replay(&pool).await
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn invalid_history_and_late_page_failures_roll_back(pool: PgPool) -> cja::Result<()> {
        let (state, board, [a, b, ..]) = setup(&pool).await?;
        for n in 1..=2 {
            let id = Uuid::from_u128(n);
            finished_game_with_lb_game_id(&pool, board, id, &[(a, 1), (b, 2)]).await?;
            update_ratings(&state, id).await?;
        }
        sqlx::query(
            "UPDATE leaderboard_game_results SET public_sequence=NULL,public_score_after=NULL,
             public_mu_before=NULL,public_sigma_before=NULL,public_mu_after=NULL,public_sigma_after=NULL",
        )
        .execute(&pool)
        .await?;
        let second = Uuid::from_u128(2);
        sqlx::query("UPDATE leaderboard_game_results SET placement=0 WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2").bind(second).bind(a).execute(&pool).await?;
        let invalid = capture(&pool).await?;
        assert!(format!("{:#}", replay(&pool).await.unwrap_err()).contains(&second.to_string()));
        assert_eq!(invalid, capture(&pool).await?);
        sqlx::query("UPDATE leaderboard_game_results SET placement=1 WHERE placement=0")
            .execute(&pool)
            .await?;
        let before = capture(&pool).await?;
        // Sequence advances survive rollback, proving page one completed.
        sqlx::raw_sql("CREATE SEQUENCE pages;
        CREATE FUNCTION fail_page() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          IF nextval('pages')=2 THEN RAISE EXCEPTION 'second page'; END IF;
          IF currval('pages')=4 THEN PERFORM pg_sleep(1); END IF;
          RETURN NULL;
        END $$;
        CREATE TRIGGER check_page AFTER UPDATE ON leaderboard_game_results FOR EACH STATEMENT EXECUTE FUNCTION fail_page()").execute(&pool).await?;
        for (seconds, expected, count) in [(5.0, "second page", 2_i64), (0.5, "deadline", 4)] {
            let err = run(
                &pool,
                Settings {
                    page_size: 1,
                    work: Duration::from_secs_f64(seconds),
                    ..PRODUCTION
                },
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains(expected));
            let mut check = pool.begin().await?;
            sqlx::query("LOCK TABLE leaderboard_games,leaderboard_entries,leaderboard_game_results IN EXCLUSIVE MODE NOWAIT").execute(&mut *check).await?;
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT last_value FROM pages")
                    .fetch_one(&mut *check)
                    .await?,
                count
            );
            check.rollback().await?;
            assert_eq!(before, capture(&pool).await?);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn waiting_worker_uses_rebuilt_priors(pool: PgPool) -> cja::Result<()> {
        let (state, board, [a, b, ..]) = setup(&pool).await?;
        let first = finished_game(&pool, board, &[(a, 1), (b, 2)]).await?;
        update_ratings(&state, first).await?;
        let next = finished_game(&pool, board, &[(a, 2), (b, 1)]).await?;
        sqlx::query("UPDATE leaderboard_entries SET public_mu=-10")
            .execute(&pool)
            .await?;
        let mut holder = pool.begin().await?;
        sqlx::query("LOCK TABLE leaderboard_games,leaderboard_entries,leaderboard_game_results IN EXCLUSIVE MODE").execute(&mut *holder).await?;
        let worker = tokio::spawn(async move { update_ratings(&state, next).await });
        wait_for_lock_waiters(&pool, 1).await?;
        rebuild(&mut holder, Instant::now() + Duration::from_secs(10), 1).await?;
        holder.commit().await?;
        tokio::time::timeout(Duration::from_secs(10), worker).await???;
        assert_history(
            &pool,
            &[(first, vec![(a, 1), (b, 2)]), (next, vec![(a, 2), (b, 1)])],
        )
        .await
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn replay_uses_applied_order_and_seat_tau(pool: PgPool) -> cja::Result<()> {
        let (state, board, [a, b, ..]) = setup(&pool).await?;
        let legacy = finished_game(&pool, board, &[(a, 1), (b, 2)]).await?;
        update_ratings(&state, legacy).await?;
        sqlx::query("UPDATE leaderboard_games SET public_apply_order=NULL")
            .execute(&pool)
            .await?;
        let slow = finished_game(&pool, board, &[(a, 2), (b, 1)]).await?;
        let fast = finished_game(&pool, board, &[(a, 1), (b, 1)]).await?;
        let last = finished_game(&pool, board, &[(a, 1), (b, 2)]).await?;
        for (game, end) in [(fast, 2_i64), (slow, 3), (last, 3)] {
            sqlx::query("UPDATE leaderboard_entries SET boost_until_sequence=$2 WHERE leaderboard_entry_id=$1").bind(a).bind(end).execute(&pool).await?;
            update_ratings(&state, game).await?;
        }
        let live = capture(&pool).await?;
        assert_eq!(live.len(), 11);
        sqlx::raw_sql("UPDATE battlesnakes SET auto_rating_boost=false; UPDATE leaderboard_entries SET boost_until_sequence=99,public_mu=5,public_sigma=3; UPDATE leaderboard_game_results SET public_score_after=NULL,public_sequence=NULL,public_mu_before=NULL,public_sigma_before=NULL,public_mu_after=NULL,public_sigma_after=NULL").execute(&pool).await?;
        for _ in 0..2 {
            run(
                &pool,
                Settings {
                    page_size: 1,
                    ..PRODUCTION
                },
            )
            .await?;
            assert_eq!(capture(&pool).await?, live);
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM leaderboard_entries JOIN battlesnakes USING(battlesnake_id) WHERE NOT auto_rating_boost AND boost_until_sequence=99").fetch_one(&pool).await?,5);
        }
        Ok(())
    }

    const PUBLIC_AUDIT_MIGRATION: i64 = 20_261_222_000_100;
    /// The arena migration immediately below the audit expansion.
    const PUBLIC_AUDIT_PREDECESSOR: i64 = 20_261_220_190_000;
    /// First DEV-3112 migration: from here on the old rating columns are gone.
    const RETIRED_RATINGS_DROP: i64 = 20_270_107_120_000;
    /// The newest migration production had applied before DEV-3326. Fixed.
    const MAIN_NEWEST: i64 = 20_261_220_190_000;
    const AUDIT_COLUMNS: [&str; 4] = [
        "public_mu_before",
        "public_sigma_before",
        "public_mu_after",
        "public_sigma_after",
    ];
    const RETIRED_RELATIONS: [&str; 3] = [
        "weng_lin_ratings",
        "idx_leaderboard_entries_season_smoothed",
        "idx_leaderboard_entries_ranking",
    ];
    /// `create_game_result`'s INSERT as of main 6202d70, before DEV-3326.
    const OLD_WRITER_INSERT: &str = r#"INSERT INTO leaderboard_game_results (
            leaderboard_game_id, leaderboard_entry_id, placement,
            mu_before, mu_after, sigma_before, sigma_after, display_score_change, public_score_after, public_sequence, public_tau
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10,$11)
         ON CONFLICT (leaderboard_game_id, leaderboard_entry_id) DO NOTHING
         RETURNING
            leaderboard_game_result_id, leaderboard_game_id, leaderboard_entry_id,
            placement, mu_before, mu_after, sigma_before, sigma_after,
            display_score_change, food_eaten, created_at"#;

    #[test]
    fn public_audit_migration_sorts_after_main() {
        let ups: Vec<i64> = arena::MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .map(|m| m.version)
            .collect();
        const { assert!(PUBLIC_AUDIT_MIGRATION > MAIN_NEWEST) };
        assert!(
            ups.windows(2)
                .any(|w| w == [20_261_222_000_101, 20_261_222_000_102])
        );
        assert!(ups.contains(&PUBLIC_AUDIT_MIGRATION));
        assert_eq!(
            ups.iter()
                .copied()
                .filter(|&v| v < PUBLIC_AUDIT_MIGRATION)
                .max(),
            Some(PUBLIC_AUDIT_PREDECESSOR)
        );
        assert!(
            arena::MIGRATOR.iter().any(
                |m| m.migration_type.is_down_migration() && m.version == PUBLIC_AUDIT_MIGRATION
            )
        );
    }

    async fn audit_columns(pool: &PgPool) -> cja::Result<Vec<(String, String, String, bool)>> {
        Ok(sqlx::query_as(
            "SELECT column_name::text, data_type::text, is_nullable::text, column_default IS NULL
             FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = 'leaderboard_game_results'
               AND column_name::text = ANY($1)
             ORDER BY column_name",
        )
        .bind(&AUDIT_COLUMNS[..])
        .fetch_all(pool)
        .await?)
    }

    async fn old_writer_insert(
        pool: &PgPool,
        game: Uuid,
        entry: Uuid,
        placement: i32,
        sequence: i64,
    ) -> cja::Result<Uuid> {
        use sqlx::Row;
        let row = sqlx::query(OLD_WRITER_INSERT)
            .bind(game)
            .bind(entry)
            .bind(placement)
            .bind(25.0_f64)
            .bind(26.0_f64)
            .bind(8.333_f64)
            .bind(8.0_f64)
            .bind(1.0_f64)
            .bind(2.5_f64)
            .bind(sequence)
            .bind(0.01_f64)
            .fetch_one(pool)
            .await?;
        Ok(row.try_get("leaderboard_game_result_id")?)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn public_audit_migration_is_reversible_and_old_writer_compatible(
        pool: PgPool,
    ) -> cja::Result<()> {
        let mut expected: Vec<_> = AUDIT_COLUMNS
            .iter()
            .map(|c| {
                (
                    c.to_string(),
                    "double precision".to_string(),
                    "YES".to_string(),
                    true,
                )
            })
            .collect();
        expected.sort();
        assert_eq!(audit_columns(&pool).await?, expected);

        let (state, board, [a, b, ..]) = setup(&pool).await?;
        let duel = Uuid::from_u128(1);
        finished_game_with_lb_game_id(&pool, board, duel, &[(a, 1), (b, 2)]).await?;
        update_ratings(&state, duel).await?;
        // The old columns exist only below DEV-3112's drops, so undo those
        // first. Their down migrations restore the schema, not the data.
        arena::MIGRATOR
            .undo(&pool, RETIRED_RATINGS_DROP - 1)
            .await?;
        let restored: Vec<bool> = sqlx::query_scalar(
            "SELECT to_regclass('public.' || name) IS NOT NULL FROM unnest($1::text[]) name",
        )
        .bind(&RETIRED_RELATIONS[..])
        .fetch_all(&pool)
        .await?;
        assert_eq!(restored, [true; 3]);
        let nullable: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM information_schema.columns
             WHERE table_schema = 'public' AND table_name = 'leaderboard_game_results'
               AND column_name IN ('mu_before', 'mu_after', 'sigma_before', 'sigma_after',
                                   'display_score_change')
               AND is_nullable = 'YES'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(nullable, 5);
        // A public-only result makes recovery forward-only. Exercise the
        // guard in a transaction so the migration ledger stays untouched.
        let mut tx = pool.begin().await?;
        let err = sqlx::raw_sql(include_str!(
            "../../migrations/20261222000102_retire_rating_audit_writes.down.sql"
        ))
        .execute(&mut *tx)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Public-only results exist"));
        tx.rollback().await?;
        // Model a dual-written game for the older expansion rollback test.
        sqlx::query(
            "UPDATE leaderboard_game_results SET mu_before=25, sigma_before=8.333,
            mu_after=26, sigma_after=8, display_score_change=1 WHERE leaderboard_game_id=$1",
        )
        .bind(duel)
        .execute(&pool)
        .await?;
        let legacy = |pool: PgPool| async move {
            sqlx::query_scalar::<_, String>(
                "SELECT ROW(leaderboard_game_result_id,leaderboard_entry_id,placement,mu_before,mu_after,
                    sigma_before,sigma_after,display_score_change,public_score_after,public_sequence,public_tau)::text
                 FROM leaderboard_game_results WHERE leaderboard_game_id=$1 ORDER BY leaderboard_entry_id",
            )
            .bind(duel)
            .fetch_all(&pool)
            .await
        };
        let seeded = legacy(pool.clone()).await?;
        assert_eq!(seeded.len(), 2);
        let filled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM leaderboard_game_results
             WHERE public_mu_before IS NOT NULL AND public_sigma_before IS NOT NULL
               AND public_mu_after IS NOT NULL AND public_sigma_after IS NOT NULL",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(filled, 2);

        arena::MIGRATOR
            .undo(&pool, PUBLIC_AUDIT_PREDECESSOR)
            .await?;
        assert!(audit_columns(&pool).await?.is_empty());
        let recorded: i64 =
            sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = $1")
                .bind(PUBLIC_AUDIT_MIGRATION)
                .fetch_one(&pool)
                .await?;
        assert_eq!(recorded, 0);
        assert_eq!(legacy(pool.clone()).await?, seeded);

        let pre = Uuid::from_u128(2);
        finished_game_with_lb_game_id(&pool, board, pre, &[(a, 1), (b, 2)]).await?;
        let pre_id = old_writer_insert(&pool, pre, a, 1, 2).await?;

        arena::MIGRATOR
            .run_to(RETIRED_RATINGS_DROP - 1, &pool)
            .await?;
        let success: bool =
            sqlx::query_scalar("SELECT success FROM _sqlx_migrations WHERE version = $1")
                .bind(PUBLIC_AUDIT_MIGRATION)
                .fetch_one(&pool)
                .await?;
        assert!(success);
        assert_eq!(audit_columns(&pool).await?, expected);
        // Reapplying the expansion lost no seeded row.
        assert_eq!(legacy(pool.clone()).await?, seeded);

        // The old writer cannot insert at head, so it runs before the drops.
        let post = Uuid::from_u128(3);
        finished_game_with_lb_game_id(&pool, board, post, &[(a, 1), (b, 2)]).await?;
        let post_id = old_writer_insert(&pool, post, a, 1, 3).await?;
        let nulls: Vec<(Uuid, bool)> = sqlx::query_as(
            "SELECT leaderboard_game_result_id,
                public_mu_before IS NULL AND public_sigma_before IS NULL
                AND public_mu_after IS NULL AND public_sigma_after IS NULL
             FROM leaderboard_game_results WHERE leaderboard_game_result_id = ANY($1)
             ORDER BY leaderboard_game_result_id",
        )
        .bind(vec![pre_id, post_id])
        .fetch_all(&pool)
        .await?;
        let mut ids = vec![pre_id, post_id];
        ids.sort();
        assert_eq!(
            nulls,
            ids.into_iter().map(|id| (id, true)).collect::<Vec<_>>()
        );

        arena::MIGRATOR.run(&pool).await?;
        let dropped: bool =
            sqlx::query_scalar("SELECT to_regclass('public.weng_lin_ratings') IS NULL")
                .fetch_one(&pool)
                .await?;
        assert!(dropped);
        assert_eq!(audit_columns(&pool).await?, expected);
        // Two from the duel, plus one each from the old writer before and after.
        let results: i64 = sqlx::query_scalar("SELECT count(*) FROM leaderboard_game_results")
            .fetch_one(&pool)
            .await?;
        assert_eq!(results, 4);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn verify_rejects_tampered_pairs(pool: PgPool) -> cja::Result<()> {
        let (state, board, [a, b, ..]) = setup(&pool).await?;
        for n in 1..=3 {
            let id = Uuid::from_u128(n);
            let seats = if n == 2 {
                [(a, 2), (b, 1)]
            } else {
                [(a, 1), (b, 2)]
            };
            finished_game_with_lb_game_id(&pool, board, id, &seats).await?;
            update_ratings(&state, id).await?;
        }
        replay(&pool).await?;
        verify(&mut *pool.acquire().await?).await?;
        // Each case violates exactly one new pair check; every statement
        // targets one of `a`'s rows by public_sequence.
        let tampers: [&[(i64, &str)]; 8] = [
            &[(2, "public_score_after = public_score_after + 0.5")],
            &[(2, "public_mu_before = public_mu_before + 0.5")],
            &[(2, "public_sigma_before = 'NaN'")],
            &[(1, "public_mu_after = 'Infinity'")],
            &[(1, "public_sigma_after = NULL")],
            &[(
                3,
                "public_mu_after = public_mu_after + 3, public_sigma_after = public_sigma_after + 1",
            )],
            // Initial prior only: sequence one has no predecessor to compare.
            &[(1, "public_mu_before = public_mu_before + 0.5")],
            // Positive sigma only: finite zero keeps continuity and score.
            &[
                (
                    1,
                    "public_sigma_after = 0, public_score_after = public_mu_after",
                ),
                (2, "public_sigma_before = 0"),
            ],
        ];
        for statements in tampers {
            let mut tx = pool.begin().await?;
            for &(sequence, set) in statements {
                let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE leaderboard_game_results SET {set}
                     WHERE leaderboard_entry_id = $1 AND public_sequence = $2"
                )))
                .bind(a)
                .bind(sequence)
                .execute(&mut *tx)
                .await?;
                assert_eq!(changed.rows_affected(), 1, "{set}");
            }
            let err = verify(&mut tx).await.unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.contains("public audit verification failed"),
                "{statements:?}: {message}"
            );
            assert!(
                message.contains(&a.to_string()),
                "{statements:?}: {message}"
            );
            tx.rollback().await?;
            verify(&mut *pool.acquire().await?).await?;
        }
        verify(&mut *pool.acquire().await?).await?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rebuild_rolls_back_when_written_pairs_fail_verification(
        pool: PgPool,
    ) -> cja::Result<()> {
        let (state, board, [a, b, ..]) = setup(&pool).await?;
        for n in 1..=2 {
            let id = Uuid::from_u128(n);
            finished_game_with_lb_game_id(&pool, board, id, &[(a, 1), (b, 2)]).await?;
            update_ratings(&state, id).await?;
        }
        sqlx::query(
            "UPDATE leaderboard_game_results SET public_sequence=NULL,public_score_after=NULL,
             public_mu_before=NULL,public_sigma_before=NULL,public_mu_after=NULL,public_sigma_after=NULL",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "UPDATE leaderboard_entries SET public_mu = public_mu + 1 WHERE leaderboard_entry_id = $1",
        )
        .bind(a)
        .execute(&pool)
        .await?;
        let before = capture(&pool).await?;
        sqlx::raw_sql(
            "CREATE FUNCTION poison_pair() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
              IF NEW.public_sequence = 2 THEN NEW.public_sigma_after := 'NaN'; END IF;
              RETURN NEW;
            END $$;
            CREATE TRIGGER poison_pair BEFORE UPDATE ON leaderboard_game_results
              FOR EACH ROW EXECUTE FUNCTION poison_pair();",
        )
        .execute(&pool)
        .await?;
        let err = run(
            &pool,
            Settings {
                backoff: Duration::from_millis(10),
                ..PRODUCTION
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("public audit verification failed"));
        assert_eq!(before, capture(&pool).await?);
        Ok(())
    }
}
