use super::*;
use crate::leaderboard_ratings::{tests::finished_game_with_lb_game_id, update_ratings};
use crate::models::leaderboard;
use chrono::Duration;
fn t0() -> Time {
    "2026-12-15T00:00:00Z".parse().unwrap()
}

async fn fixture(pool: &PgPool, n: u128) -> cja::Result<[Uuid; 5]> {
    let (state, board, ids) = replay::tests::setup(pool).await?;
    let [a, b, c, d, _] = ids;
    for k in 1..=n {
        let seats = if k == 351 {
            [(c, 1), (d, 2)]
        } else if k <= 300 && k.is_multiple_of(2) {
            [(a, 2), (b, 1)]
        } else {
            [(a, 1), (b, 2)]
        };
        let id = Uuid::from_u128(k);
        finished_game_with_lb_game_id(pool, board, id, &seats).await?;
        update_ratings(&state, id).await?;
    }
    date_history(pool, &[board]).await?;
    Ok(ids)
}

async fn date_history(pool: &PgPool, boards: &[Uuid]) -> cja::Result<()> {
    sqlx::query(
        "UPDATE leaderboard_seasons SET starts_at=$1,ends_at=NULL WHERE leaderboard_id=ANY($2)",
    )
    .bind(t0() - Duration::days(1))
    .bind(boards)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE leaderboard_entries SET created_at=$1 WHERE leaderboard_id=ANY($2)")
        .bind(t0() - Duration::hours(1))
        .bind(boards)
        .execute(pool)
        .await?;
    sqlx::query("WITH ordered AS (SELECT leaderboard_game_id,row_number() OVER(ORDER BY leaderboard_game_id) k FROM leaderboard_games)
 UPDATE leaderboard_games g SET public_apply_order=NULL,created_at=$1::timestamptz+k*interval '1 minute' FROM ordered o WHERE o.leaderboard_game_id=g.leaderboard_game_id").bind(t0()).execute(pool).await?;
    sqlx::query("UPDATE games g SET created_at=l.created_at FROM leaderboard_games l WHERE l.game_id=g.game_id").execute(pool).await?;
    sqlx::query("UPDATE leaderboard_game_results r SET created_at=g.created_at+interval '30 seconds' FROM leaderboard_games g WHERE g.leaderboard_game_id=r.leaderboard_game_id").execute(pool).await?;
    Ok(())
}
async fn version(
    pool: &PgPool,
    entry: Uuid,
    k: u128,
    offset: i64,
    linked: bool,
) -> cja::Result<()> {
    sqlx::query("INSERT INTO battlesnake_versions(battlesnake_id,version,first_seen_at,first_seen_game_id)
 SELECT e.battlesnake_id,$3,g.created_at+$4*interval '1 second',CASE WHEN $5 THEN g.game_id END FROM leaderboard_entries e CROSS JOIN leaderboard_games g WHERE e.leaderboard_entry_id=$1 AND g.leaderboard_game_id=$2")
 .bind(entry).bind(Uuid::from_u128(k)).bind(k.to_string()).bind(offset as f64).bind(linked).execute(pool).await?;
    Ok(())
}
async fn read(pool: &PgPool, size: i64) -> cja::Result<Report> {
    let mut tx = begin_snapshot(pool).await?;
    let r = simulate(&mut tx, size).await?;
    tx.rollback().await?;
    Ok(r)
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn strength_jump(pool: PgPool) -> cja::Result<()> {
    let [a, _, c, _, _] = fixture(&pool, 351).await?;
    // Keep 200 warm-up games in the priors but out of the recent cut.
    version(&pool, a, 201, 10, true).await?;
    version(&pool, c, 351, 10, true).await?;
    version(&pool, a, 301, 10, true).await?;
    check_states(&pool, Some(a)).await?;
    let report = read(&pool, 1).await?;
    let boosted = arena::rating_math::WINDOW_GAMES.min(50) as u64;
    report.sweep.assert_jump();
    assert_eq!(report.dispatch.linked, 1);
    assert_eq!(report.dispatch.fallback, 0);
    for ((cut, follow), pairs) in report
        .overall
        .cuts
        .iter()
        .zip(&report.follow)
        .zip([351, 151])
    {
        assert_eq!(cut.seats, [2 * pairs, 0]);
        assert_eq!(cut.boosted, [boosted, 0]);
        assert_eq!(follow.len(), 1);
        assert_eq!(cut.responses.len(), 1);
        let r = cut.responses.values().next().unwrap();
        assert_eq!(r.counts, [0, 0, 1]);
        assert_eq!(r.complete[0].n, 50);
        assert!(r.complete[1].sum < r.complete[0].sum);
        assert_eq!(r.hit[1].n, 1);
        for prediction in &cut.predictions {
            assert_eq!(prediction.loss.n, pairs);
        }
        assert!(
            (cut.predictions[2].loss.sum
                - cut.predictions[1].loss.sum
                - (r.complete[1].sum - r.complete[0].sum))
                .abs()
                < 1e-10
        );
    }
    let text = run(&pool).await?;
    assert_eq!(text, report.render()?);
    assert_eq!(text, run(&pool).await?);
    assert!(text.contains("| Pairs | 351 | 151 |"));
    assert!(text.contains(&format!(
        "| Boosted / rated seats | {boosted} / 702 | {boosted} / 302 |"
    )));
    let [full, recent] = &report.overall.cuts;
    let deltas = |cut: &Cut| {
        let [a, b, c] = cut
            .predictions
            .each_ref()
            .map(|p| p.loss.sum / p.loss.n as f64);
        [format!("{:.6}", c - b), format!("{:.6}", b - a)]
    };
    for ((label, all), since) in ["C−B", "B−A"]
        .into_iter()
        .zip(deltas(full))
        .zip(deltas(recent))
    {
        if label == "B−A" {
            assert_eq!((all.as_str(), since.as_str()), ("0.000000", "0.000000"));
        } else {
            assert_ne!(all, since);
        }
        assert!(text.contains(&format!("| {label} log-loss | {all} | {since} |")));
    }
    // Overall and the populated season both report the complete window.
    assert_eq!(
        text.matches("| Snake 1 complete / partial / zero | 1 / 0 / 0 | 1 / 0 / 0 |")
            .count(),
        2
    );
    assert!(!text.contains(&a.to_string()));
    // Game 350 has unequal pre-game means. The new opponents in 351 would
    // predict 50/50 for any stored τ, hiding its effect on C's log-loss.
    let game = Uuid::from_u128(350);
    sqlx::query("UPDATE leaderboard_games SET public_apply_order=1 WHERE leaderboard_game_id=$1")
        .bind(game)
        .execute(&pool)
        .await?;
    let baseline = read(&pool, 10).await?;
    sqlx::query("UPDATE leaderboard_game_results SET public_tau=0.07 WHERE leaderboard_game_id=$1")
        .bind(game)
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE leaderboard_entries SET boost_until_sequence = CASE
            WHEN leaderboard_entry_id = $1 THEN games_played + 1
            WHEN leaderboard_entry_id = $2 THEN games_played
            ELSE greatest(games_played - 1, 0) END",
    )
    .bind(a)
    .bind(c)
    .execute(&pool)
    .await?;
    let changed = read(&pool, 2000).await?;
    assert_eq!(changed.exposures, (2, 1));
    assert_eq!(baseline.exposures, (0, 0));
    assert_eq!(
        baseline.sweep.render((0, 0))?,
        changed.sweep.render((0, 0))?
    );
    let before = &baseline.overall.cuts[0].predictions;
    let after = &changed.overall.cuts[0].predictions;
    assert_eq!(before[0].loss.sum, before[1].loss.sum);
    assert_ne!(after[0].loss.sum, before[0].loss.sum);
    assert_eq!(before[1].loss.sum, after[1].loss.sum);
    assert!(after[2].loss.sum > before[2].loss.sum);
    Ok(())
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn snapshot_and_no_versions(pool: PgPool) -> cja::Result<()> {
    fixture(&pool, 4).await?;
    check_states(&pool, None).await?;
    let before = run(&pool).await?;
    let mut tx = begin_snapshot(&pool).await?;
    let mode: String = sqlx::query_scalar("SHOW transaction_read_only")
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(mode, "on");
    let r = simulate(&mut tx, 1).await?;
    assert_eq!(r.render()?, before);
    assert!(before.contains("Improver 200 — 0 samples, N/A"));
    assert!(before.contains("No in-lifetime version changes"));
    assert!(!before.contains("Snake 1 complete"));
    let [full, recent] = &r.overall.cuts;
    assert_eq!(full.predictions[1].loss.sum, full.predictions[2].loss.sum);
    assert_eq!(recent.predictions[2].loss.n, 0);
    let err = sqlx::query("UPDATE leaderboard_entries SET games_played=games_played WHERE false")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("25006")
    );
    tx.rollback().await?;
    assert_eq!(run(&pool).await?, before);
    Ok(())
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn stored_order_and_singleton(pool: PgPool) -> cja::Result<()> {
    let [a, _, _, _, _] = fixture(&pool, 5).await?;
    sqlx::query("UPDATE leaderboard_games SET created_at=$1,public_apply_order=CASE WHEN leaderboard_game_id=$2 THEN 2 WHEN leaderboard_game_id=$3 THEN 1 END").bind(t0()).bind(Uuid::from_u128(4)).bind(Uuid::from_u128(5)).execute(&pool).await?;
    sqlx::query("UPDATE leaderboard_game_results SET public_tau=0.07 WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2").bind(Uuid::from_u128(5)).bind(a).execute(&pool).await?;
    sqlx::query("DELETE FROM leaderboard_game_results WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2").bind(Uuid::from_u128(1)).bind(a).execute(&pool).await?;
    let mut tx = begin_snapshot(&pool).await?;
    let expected:Vec<Uuid>=sqlx::query_scalar("SELECT g.leaderboard_game_id FROM leaderboard_games g WHERE EXISTS (SELECT FROM leaderboard_game_results r WHERE r.leaderboard_game_id=g.leaderboard_game_id) ORDER BY g.season_id,g.public_apply_order NULLS FIRST,g.created_at,g.leaderboard_game_id").fetch_all(&mut *tx).await?;
    let mut after = None;
    for id in expected {
        let page = next_page(&mut tx, after, 1).await?;
        assert_eq!(page.groups().count(), 1);
        assert_eq!(page.0[0].leaderboard_game_id, id);
        after = Some(page.0[0].key());
    }
    assert!(next_page(&mut tx, after, 1).await?.is_empty());
    assert!(next_page(&mut tx, None, 2001).await.is_err());
    tx.rollback().await?;
    let r = read(&pool, 1).await?;
    assert_eq!(r.render()?, run(&pool).await?);
    assert_eq!(r.regressions, 1);
    assert_eq!(r.overall.drift.mismatches, 1);
    let cut = &r.overall.cuts[0];
    assert_eq!(cut.singletons, 1);
    assert_eq!(cut.seats, [4, 4]);
    assert_eq!(cut.boosted, [0, 1]);
    assert_ne!(cut.predictions[1].loss.sum, cut.predictions[2].loss.sum);
    Ok(())
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn linked_and_fallback_timing(pool: PgPool) -> cja::Result<()> {
    let [a, _, _, _, _] = fixture(&pool, 5).await?;
    version(&pool, a, 1, 10, true).await?;
    version(&pool, a, 3, 100, true).await?;
    for (linked, seconds, expected) in [
        (true, 100, 3),
        (true, -40, 3),
        (false, 30, 3),
        (false, 31, 2),
    ] {
        sqlx::query("UPDATE battlesnake_versions v SET first_seen_at=g.created_at+$1*interval '1 second',first_seen_game_id=CASE WHEN $2 THEN g.game_id END FROM leaderboard_games g WHERE v.version='3' AND g.leaderboard_game_id=$3").bind(f64::from(seconds)).bind(linked).bind(Uuid::from_u128(3)).execute(&pool).await?;
        let r = read(&pool, 1).await?;
        assert_eq!(r.dispatch.linked, u64::from(linked));
        assert_eq!(r.dispatch.fallback, u64::from(!linked));
        assert_eq!(r.overall.cuts[0].boosted, [expected, 0]);
    }
    version(&pool, a, 2, 200, true).await?;
    version(&pool, a, 4, 0, true).await?;
    let r = read(&pool, 1).await?;
    // g2 dispatches v2 (5:20). At 4:30, g4 dispatches linked v4 (4:00)
    // before fallback v3 (3:31), so both adjacent timestamps decrease.
    assert_eq!(r.dispatch.reversals, 2);
    assert_eq!(r.dispatch.reversed.len(), 1);
    assert_eq!(
        r.overall.cuts[0]
            .responses
            .values()
            .next()
            .unwrap()
            .available[0]
            .n,
        4 + 2 + 2
    );
    sqlx::query("UPDATE leaderboard_games SET public_apply_order=1 WHERE leaderboard_game_id=$1")
        .bind(Uuid::from_u128(5))
        .execute(&pool)
        .await?;
    let r = read(&pool, 1).await?;
    assert_eq!(r.overall.cuts[0].boosted, [3, 0]);
    Ok(())
}
pub(super) fn entry(snake: Uuid, ordinal: i64) -> EntryState {
    EntryState {
        snake,
        ordinal,
        start: t0(),
        end: None,
        played: 0,
        live: [0.; 2],
        ratings: [(25., 8.333); 3],
        until: 0,
        sweep: Default::default(),
        windows: Default::default(),
    }
}
#[test]
fn shared_decisions_and_cooldown() -> cja::Result<()> {
    let snake = Uuid::nil();
    let mut d = Dispatch::default();
    let mut a = Season::default();
    let mut b = Season::default();
    a.entries.insert(snake, entry(snake, 5));
    b.entries.insert(snake, entry(snake, 17));
    for (n, hours, eligible) in [(1, 0, false), (2, 1, true), (3, 24, true), (4, 25, true)] {
        let id = Uuid::from_u128(n);
        let at = t0() + Duration::hours(hours);
        d.changes.insert(
            id,
            Change {
                snake,
                at,
                eligible,
                registered: eligible,
                decision: Decision::Pending,
            },
        );
        d.apply(
            Event {
                id,
                entry: snake,
                eligible: n >= 3,
            },
            &mut a,
        )?;
        d.apply(
            Event {
                id,
                entry: snake,
                eligible,
            },
            &mut b,
        )?;
        assert_eq!(d.missing, 1);
        match n {
            1 => {
                assert!(d.last.is_empty());
                assert_eq!(b.entries[&snake].until, 0)
            }
            2 | 3 => {
                assert_eq!(a.entries[&snake].until, 0);
                assert_eq!(
                    b.entries[&snake].until,
                    activation_end(17, None, at).unwrap()
                );
                assert_eq!(d.last[&snake], t0() + Duration::hours(1))
            }
            _ => {
                assert_eq!(
                    a.entries[&snake].until,
                    activation_end(5, None, at).unwrap()
                );
                assert_eq!(
                    b.entries[&snake].until,
                    activation_end(20, None, at).unwrap()
                )
            }
        }
        b.entries.get_mut(&snake).unwrap().ordinal += i64::from(n >= 2);
        if n == 2 {
            b.entries.get_mut(&snake).unwrap().ordinal += 1
        }
    }
    Ok(())
}
#[test]
fn daily_cut_and_idle_days() {
    let mut daily = Daily::default();
    let mut stats = Stats::default();
    let mut overall = Stats::default();
    let entries = BTreeMap::from([
        (Uuid::nil(), entry(Uuid::nil(), 10)),
        (Uuid::from_u128(1), entry(Uuid::from_u128(1), 10)),
    ]);
    for i in 0..4 {
        daily.close(
            (t0() + Duration::days(i)).date_naive(),
            &entries,
            Some(t0() + Duration::seconds(1)),
            &mut stats,
            &mut overall,
        );
    }
    for s in [stats, overall] {
        assert_eq!(s.cuts[0].churn[0][0].delta.n, 6);
        assert_eq!(s.cuts[1].churn[2][1].delta.n, 4);
        assert_eq!(s.cuts[1].churn[2][1].rho.value(), Some(1.));
    }
}
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn shared_change_on_two_boards(pool: PgPool) -> cja::Result<()> {
    let (state, first, [a, b, ..]) = replay::tests::setup(&pool).await?;
    let second: Uuid = sqlx::query_scalar(
        "INSERT INTO leaderboards(name) VALUES ('Concurrent') RETURNING leaderboard_id",
    )
    .fetch_one(&pool)
    .await?;
    let original = leaderboard::get_entry_by_id(&pool, a).await?.unwrap();
    let snake = original.battlesnake_id;
    let other = leaderboard::get_or_create_entry(&pool, second, snake)
        .await?
        .unwrap();
    let opponent = leaderboard::get_entry_by_id(&pool, b).await?.unwrap();
    let rival = leaderboard::get_or_create_entry(&pool, second, opponent.battlesnake_id)
        .await?
        .unwrap();
    for (k, board, winner, loser) in [
        (1, first, a, b),
        (2, first, a, b),
        (
            3,
            second,
            other.leaderboard_entry_id,
            rival.leaderboard_entry_id,
        ),
    ] {
        let game = Uuid::from_u128(k);
        finished_game_with_lb_game_id(&pool, board, game, &[(winner, 1), (loser, 2)]).await?;
        update_ratings(&state, game).await?;
    }
    date_history(&pool, &[first, second]).await?;
    version(&pool, a, 1, 10, true).await?;
    version(&pool, a, 2, 10, true).await?;
    let change: Uuid = sqlx::query_scalar(
        "SELECT battlesnake_version_id FROM battlesnake_versions
         WHERE battlesnake_id=$1 AND version='2'",
    )
    .bind(snake)
    .fetch_one(&pool)
    .await?;

    // Drop the first registration in replay order so an ineligible dispatch
    // must still consider the other board when deciding the shared cooldown.
    let mut scopes = [(first, original.season_id), (second, other.season_id)];
    scopes.sort_by_key(|&(_, season)| season);
    for (remove_first, expected_boosts) in [(false, [1_u64, 1]), (true, [0, 1])] {
        if remove_first {
            sqlx::query(
                "DELETE FROM leaderboard_registrations WHERE leaderboard_id=$1 AND battlesnake_id=$2",
            )
            .bind(scopes[0].0)
            .bind(snake)
            .execute(&pool)
            .await?;
        }
        let report = read(&pool, 1).await?;
        let d = &report.dispatch;
        assert_eq!((d.linked, d.fallback), (1, 1));
        assert_eq!(d.changes.len(), 1);
        assert!(matches!(
            d.changes[&change].decision,
            Decision::Accepted(None)
        ));
        assert_eq!(
            d.last,
            BTreeMap::from([(snake, t0() + Duration::seconds(130))])
        );
        assert_eq!(d.missing, 0);
        for (i, cut) in report.overall.cuts.iter().enumerate() {
            assert_eq!(report.follow[i], BTreeSet::from([change]));
            assert_eq!(cut.responses[&snake].counts, [0, 2, 0]);
            assert_eq!(cut.responses[&snake].available[0].n, 2);
            assert_eq!(cut.boosted, [expected_boosts.iter().sum::<u64>(), 0]);
            for (scope, boosted) in scopes.into_iter().zip(expected_boosts) {
                let board = &report.boards[&scope].cuts[i];
                assert_eq!(board.responses[&snake].counts, [0, 1, 0]);
                assert_eq!(board.responses[&snake].available[0].n, 1);
                assert_eq!(board.boosted, [boosted, 0]);
            }
        }
        let text = report.render()?;
        assert!(text.contains("| Distinct changes with follow-up | 1 | 1 |"));
        assert!(text.contains(
            "| Estimated missing-registration skips / in-lifetime changes | 0 / 1 | 0 / 1 |"
        ));
    }
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn season_without_entries(pool: PgPool) -> cja::Result<()> {
    fixture(&pool, 1).await?;
    let board: Uuid = sqlx::query_scalar(
        "INSERT INTO leaderboards(name) VALUES ('Empty') RETURNING leaderboard_id",
    )
    .fetch_one(&pool)
    .await?;
    let season: Uuid =
        sqlx::query_scalar("SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id=$1")
            .bind(board)
            .fetch_one(&pool)
            .await?;
    let report = read(&pool, 1).await?;
    let index = report
        .boards
        .keys()
        .position(|&key| key == (board, season))
        .unwrap()
        + 1;
    let text = report.render()?;
    let (_, rest) = text
        .split_once(&format!("## Board season {index}\n"))
        .unwrap();
    let section = rest.split("\n## ").next().unwrap();
    assert!(section.contains("| Pairs / actual ties | 0 / 0 | 0 / 0 |"));
    assert!(section.contains("| C loss / accuracy | N/A / N/A | N/A / N/A |"));
    assert!(section.contains("0 entries, 0 game count mismatches"));
    assert!(section.contains("- A μ N/A / N/A"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn missing_registration_and_trailing_change(pool: PgPool) -> cja::Result<()> {
    let [a, _, _, _, _] = fixture(&pool, 3).await?;
    version(&pool, a, 1, 10, true).await?;
    version(&pool, a, 2, 10, true).await?;
    version(&pool, a, 3, 40, false).await?;
    sqlx::query("DELETE FROM leaderboard_registrations r USING leaderboard_entries e WHERE e.leaderboard_entry_id=$1 AND e.battlesnake_id=r.battlesnake_id").bind(a).execute(&pool).await?;
    let report = read(&pool, 1).await?;
    assert_eq!(report.dispatch.missing, 2);
    assert!(report.dispatch.last.is_empty());
    assert_eq!(report.overall.drift.errors[0].n, 5);
    for cut in &report.overall.cuts {
        assert_eq!(cut.boosted, [0, 0]);
        assert_eq!(cut.predictions[2].loss.n, 3);
        assert_eq!(cut.responses.values().next().unwrap().counts, [1, 1, 0]);
    }
    Ok(())
}

async fn check_states(pool: &PgPool, focus: Option<Uuid>) -> cja::Result<()> {
    let mut tx = begin_snapshot(pool).await?;
    let mut report = simulate(&mut tx, 2000).await?;
    report.dispatch = Dispatch::default();
    let mut seasons = load(&mut tx, &mut report.dispatch).await?;
    let page = next_page(&mut tx, None, 2000).await?;
    for rows in page.groups() {
        let season = seasons.get_mut(&rows[0].season_id).unwrap();
        let k = rows[0].leaderboard_game_id.as_u128();
        let inputs: Vec<_> = rows
            .iter()
            .map(|r| {
                let (mu, sigma) = season.entries[&r.leaderboard_entry_id].ratings[2];
                let boosted = Some(r.leaderboard_entry_id) == focus
                    && (301..=300 + arena::rating_math::WINDOW_GAMES as u128).contains(&k);
                (
                    mu,
                    sigma,
                    r.placement,
                    if boosted {
                        arena::rating_math::PEAK_TAU
                    } else {
                        PUBLIC_DYNAMICS_FACTOR
                    },
                )
            })
            .collect();
        report.game(season, rows)?;
        for (r, expected) in rows.iter().zip(rate_game(&inputs)) {
            let e = &season.entries[&r.leaderboard_entry_id];
            assert_eq!(e.ratings[2], (expected.rating, expected.uncertainty));
            if k == 1 || k == 351 {
                assert_eq!(e.ratings[2].0 > 25., r.placement == 1);
            }
            if focus.is_none() || k <= 300 || k == 351 {
                assert_eq!(e.ratings[1], e.ratings[2]);
            }
        }
    }
    tx.rollback().await?;
    Ok(())
}
