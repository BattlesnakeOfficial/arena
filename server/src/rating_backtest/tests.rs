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
        assert_ne!(all, since);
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
    let isolation: String = sqlx::query_scalar("SHOW transaction_isolation")
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(isolation, "repeatable read");
    let r = simulate(&mut tx, 1).await?;
    assert_eq!(r.render()?, before);
    assert!(before.contains("Improver 200 — 0 samples, N/A"));
    assert!(before.contains("No in-lifetime version changes"));
    assert!(!before.contains("Snake 1 complete"));
    let no_versions = analysis_snapshot(&pool, 1).await?;
    assert!(no_versions.contains("No in-lifetime version changes to observe."));
    assert!(no_versions.contains("Replay-wide elevated multiplayer seats: 0"));
    assert_eq!(no_versions, analysis_snapshot(&pool, 2000).await?);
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
    // The analysis render carries the dispatch diagnostics for this
    // two-reversal snapshot.
    let text = analysis_snapshot(&pool, 1).await?;
    assert!(text.contains("2 adjacent dispatch order reversals affected 1 snake"));
    assert!(text.contains("dispatch order determines which changes"));
    Ok(())
}
pub(super) fn entry(snake: Uuid, ordinal: i64) -> EntryState {
    EntryState {
        snake,
        ordinal,
        start: t0(),
        end: None,
        played: 0,
        live: [0.; 4],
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

// ---------------------------------------------------------------------------
// DEV-3208: read-only per-ordinal boost analysis
// ---------------------------------------------------------------------------

/// Analysis text from one snapshot at a chosen page size.
async fn analysis_snapshot(pool: &PgPool, size: i64) -> cja::Result<String> {
    let mut tx = begin_snapshot(pool).await?;
    let text = analysis_text(&mut tx, size).await?;
    tx.rollback().await?;
    Ok(text)
}

async fn analysis_text(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    size: i64,
) -> cja::Result<String> {
    let mut report = simulate_with(tx, size, Some(analysis::Analysis::new()?)).await?;
    let observer = report
        .dispatch
        .analysis
        .take()
        .ok_or_else(|| eyre!("missing rating analysis observer"))?;
    observer.render(&report)
}

fn analysis_report(boundary: Option<Time>) -> Report {
    Report {
        sweep: Default::default(),
        exposures: (0, 0),
        inventory: replay::Inventory {
            singletons: 0,
            depleted: 0,
            complete: 0,
            missing_or_insufficient_seats: 0,
        },
        boundary,
        range: None,
        regressions: 0,
        dispatch: Dispatch {
            analysis: Some(analysis::Analysis::new().unwrap()),
            ..Dispatch::default()
        },
        overall: Default::default(),
        boards: Default::default(),
        follow: Default::default(),
    }
}

fn seat(entry: Uuid, placement: i32, at: Time, game: Uuid, season: Uuid) -> SeatRow {
    SeatRow {
        season_id: season,
        public_apply_order: None,
        created_at: at,
        leaderboard_game_id: game,
        game_id: game,
        leaderboard_game_result_id: game,
        leaderboard_entry_id: entry,
        placement,
        public_tau: 0.01,
        rated_at: at,
    }
}

fn cells(line: &str) -> Vec<&str> {
    line.split('|').collect()
}

/// Restore unique ascending stored application orders (date_history clears
/// them) with the default public_tau, then split result times from game 326
/// one day later to force two daily closes.
async fn stored_orders_and_two_days(pool: &PgPool) -> cja::Result<()> {
    sqlx::query("WITH ordered AS (SELECT leaderboard_game_id,row_number() OVER(ORDER BY leaderboard_game_id) k FROM leaderboard_games)
     UPDATE leaderboard_games g SET public_apply_order=o.k FROM ordered o WHERE o.leaderboard_game_id=g.leaderboard_game_id")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE leaderboard_game_results SET public_tau=0.01")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE leaderboard_game_results r SET created_at=r.created_at+interval '1 day'
     FROM leaderboard_games g WHERE g.leaderboard_game_id=r.leaderboard_game_id AND g.leaderboard_game_id >= $1")
        .bind(Uuid::from_u128(326))
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn analysis_provisional_boost(pool: PgPool) -> cja::Result<()> {
    let [a, _, c, _, _] = fixture(&pool, 351).await?;
    version(&pool, a, 201, 10, true).await?;
    // Baseline sighting before the season start, so c's game-351 version is
    // a real change: cold start, zero multiplayer before dispatch.
    version(&pool, c, 42, -86_400, false).await?;
    version(&pool, c, 351, 10, true).await?;
    version(&pool, a, 301, 10, true).await?;
    stored_orders_and_two_days(&pool).await?;

    // Observer on/off and page sizes agree within one snapshot.
    let mut tx = begin_snapshot(&pool).await?;
    let with_observer = simulate_with(&mut tx, 1, Some(analysis::Analysis::new()?)).await?;
    let plain = simulate(&mut tx, 1).await?;
    let a1 = analysis_text(&mut tx, 1).await?;
    let a2000 = analysis_text(&mut tx, 2000).await?;
    tx.rollback().await?;
    assert_eq!(with_observer.render()?, plain.render()?);
    assert_eq!(a1, a2000);
    assert_eq!(analyze(&pool).await?, a2000);
    // The ordinary run still equals the observed report for this data.
    assert_eq!(run(&pool).await?, with_observer.render()?);

    let mut tx = begin_snapshot(&pool).await?;
    let report = simulate_with(&mut tx, 2000, Some(analysis::Analysis::new()?)).await?;
    tx.rollback().await?;
    let observer = report.dispatch.analysis.as_ref().unwrap();
    // Nonzero candidate exposure: 25 boosted games for a plus c's cold-start
    // change covering game 351 (its pre-season baseline sighting is a load
    // baseline, never dispatched).
    assert_eq!(observer.replay_elevated(), 26);
    let text = observer.render(&report)?;
    // The focal entry plays games 301–350. Compare each simulated arm with
    // its own sweep slot, both for games 326–350 and for total score change.
    let [b, candidate] = report.sweep.boost_checkpoint("Improver", 50);
    assert_ne!(b.0.value(), candidate.0.value());
    assert!((b.1 - candidate.1).abs() > 1e-10);
    let focal = cells(
        text.lines()
            .find(|l| l.starts_with("|Improver|26–50|"))
            .unwrap(),
    );
    let last = cells(
        text.lines()
            .find(|l| l.starts_with("|350 (last)|50|50|"))
            .unwrap(),
    );
    assert_eq!(focal[3], "25");
    for ((loss, score), loss_col, score_col) in [(b, 5, 9), (candidate, 7, 10)] {
        assert_eq!(loss.n, 25);
        assert_eq!(focal[loss_col], format!("{:.12}", loss.value().unwrap()));
        assert!((last[score_col].parse::<f64>()? - score).abs() < 1e-10);
    }
    assert_ne!(focal[5], focal[7]);
    // Populated common ranks: day two keeps both warm qualifiers.
    let day2 = text
        .lines()
        .find(|l| l.starts_with("|2026-12-16|"))
        .ok_or_else(|| eyre!("missing day two movement row"))?;
    let day2 = cells(day2);
    assert_eq!(day2[2], "2");
    assert_eq!((day2[5], day2[9]), ("0", "0"));

    // A stored manual boost on game 330 moves recorded arm C alone: the
    // analysis — trajectories, accuracy and daily rows — stays identical.
    let before_c = report.overall.cuts[1].predictions[2].loss.sum;
    let before_ab = (
        report.overall.cuts[1].predictions[0].loss.sum,
        report.overall.cuts[1].predictions[1].loss.sum,
    );
    let updated = sqlx::query(
        "UPDATE leaderboard_game_results SET public_tau=0.03 WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2",
    )
    .bind(Uuid::from_u128(330))
    .bind(a)
    .execute(&pool)
    .await?;
    assert_eq!(updated.rows_affected(), 1);
    let mut tx = begin_snapshot(&pool).await?;
    let changed = simulate_with(&mut tx, 2000, Some(analysis::Analysis::new()?)).await?;
    let after = analysis_text(&mut tx, 2000).await?;
    tx.rollback().await?;
    // The stored τ change moves C's recorded prediction loss (direction
    // depends on the candidate's σ after the game; the plan requires a
    // change, not a sign).
    assert_ne!(changed.overall.cuts[1].predictions[2].loss.sum, before_c);
    assert_eq!(
        (
            changed.overall.cuts[1].predictions[0].loss.sum,
            changed.overall.cuts[1].predictions[1].loss.sum
        ),
        before_ab
    );
    assert_eq!(after, text);
    assert!(text.contains(&format!("entry {a}")));
    // c's cold-start trace is a labeled diagnostic, not a primary summary.
    assert!(text.contains("accepted (cold start, no prior multiplayer)"));
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn analysis_singleton_fixture_stays_deterministic(pool: PgPool) -> cja::Result<()> {
    let [a, _, _, _, _] = fixture(&pool, 5).await?;
    version(&pool, a, 1, 10, true).await?;
    sqlx::query("DELETE FROM leaderboard_game_results WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2")
        .bind(Uuid::from_u128(1))
        .bind(a)
        .execute(&pool)
        .await?;
    assert_eq!(
        analysis_snapshot(&pool, 1).await?,
        analysis_snapshot(&pool, 2000).await?
    );
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn analysis_trailing_change_closes_at_season_end(pool: PgPool) -> cja::Result<()> {
    let [a, _, _, _, _] = fixture(&pool, 3).await?;
    version(&pool, a, 1, 10, true).await?;
    version(&pool, a, 2, 10, true).await?;
    version(&pool, a, 3, 40, false).await?;
    let v3: Uuid = sqlx::query_scalar(
        "SELECT battlesnake_version_id FROM battlesnake_versions WHERE version='3'",
    )
    .fetch_one(&pool)
    .await?;
    let mut tx = begin_snapshot(&pool).await?;
    let report = simulate_with(&mut tx, 1, Some(analysis::Analysis::new()?)).await?;
    tx.rollback().await?;
    let observer = report.dispatch.analysis.as_ref().unwrap();
    // The trailing fallback change dispatches at finish and its trace closes
    // as end of data with zero post-change games.
    let trace = observer
        .trace(a, v3)
        .ok_or_else(|| eyre!("missing trailing trace"))?;
    assert_eq!(trace.termination, analysis::Termination::SeasonEnd);
    assert!(trace.points.is_empty());
    Ok(())
}

/// A warm accepted activation, five games, then a replacement within the
/// 24-hour cooldown: the primary trace is interrupted with five elevated
/// seats, the skipped trace inherits twenty, and the replay total is 25.
#[tokio::test]
async fn analysis_skipped_change_inherits_exposure() -> cja::Result<()> {
    let season = Uuid::from_u128(500);
    let board = Uuid::from_u128(501);
    let focal = Uuid::from_u128(1);
    let opp = Uuid::from_u128(2);
    let mut report = analysis_report(None);
    let mut s = Season {
        board,
        ..Season::default()
    };
    s.entries.insert(focal, entry(focal, 0));
    s.entries.insert(opp, entry(opp, 0));
    let rows = |k: u128, winner: Uuid, at: Time| {
        let loser = if winner == focal { opp } else { focal };
        let game = Uuid::from_u128(k);
        [
            seat(winner, 1, at, game, season),
            seat(loser, 2, at, game, season),
        ]
    };
    // Warm both entries past qualification with alternating wins.
    for k in 1..=10u128 {
        let winner = if k.is_multiple_of(2) { opp } else { focal };
        report.game(&mut s, &rows(k, winner, t0() + Duration::minutes(k as i64)))?;
    }
    let v1 = Uuid::from_u128(100);
    report.dispatch.changes.insert(
        v1,
        Change {
            at: t0(),
            snake: focal,
            registered: true,
            eligible: true,
            decision: Decision::Pending,
        },
    );
    report.dispatch.apply(
        Event {
            id: v1,
            entry: focal,
            eligible: true,
        },
        &mut s,
    )?;
    // Five multiplayer games inside the accepted window.
    for k in 11..=15u128 {
        report.game(&mut s, &rows(k, focal, t0() + Duration::minutes(k as i64)))?;
    }
    // Replacement within 24 hours: skipped by the shared cooldown.
    let v2 = Uuid::from_u128(101);
    let late = t0() + Duration::hours(23);
    report.dispatch.changes.insert(
        v2,
        Change {
            at: late,
            snake: focal,
            registered: true,
            eligible: true,
            decision: Decision::Pending,
        },
    );
    report.dispatch.apply(
        Event {
            id: v2,
            entry: focal,
            eligible: true,
        },
        &mut s,
    )?;
    assert!(matches!(
        report.dispatch.changes[&v2].decision,
        Decision::Skipped
    ));
    // Twenty-one multiplayer games, one singleton, one more multiplayer game.
    for k in 16..=36u128 {
        let at = late + Duration::minutes(k as i64 - 15);
        report.game(&mut s, &rows(k, focal, at))?;
    }
    let singleton = [seat(
        focal,
        1,
        late + Duration::minutes(22),
        Uuid::from_u128(37),
        season,
    )];
    report.game(&mut s, &singleton)?;
    report.game(&mut s, &rows(38, focal, late + Duration::minutes(23)))?;
    report.finish(season, s)?;

    let observer = report.dispatch.analysis.as_ref().unwrap();
    assert_eq!(observer.replay_elevated(), 25);
    let primary = observer.trace(focal, v1).unwrap();
    assert_eq!(
        (
            primary.termination,
            primary.elevated,
            primary.points.len(),
            primary.mp
        ),
        (analysis::Termination::NextChange, 5, 5, 5)
    );
    let skipped = observer.trace(focal, v2).unwrap();
    assert!(!skipped.accepted);
    assert_eq!(
        (
            skipped.termination,
            skipped.elevated,
            skipped.points.len(),
            skipped.mp
        ),
        (analysis::Termination::SeasonEnd, 20, 23, 22)
    );
    // The inherited activation keeps τ=0.03 through the original rated
    // ordinal 25 (absolute ordinal 35) and base τ at 26.
    let tau_at = |ordinal: i64| {
        skipped
            .points
            .iter()
            .find(|p| p.ordinal == ordinal)
            .unwrap()
            .tau
    };
    assert_eq!(tau_at(35), Some(0.03));
    assert_eq!(tau_at(36), Some(0.01));
    // The singleton consumes a rated ordinal without multiplayer exposure.
    let point = skipped.points.iter().find(|p| p.ordinal == 37).unwrap();
    assert_eq!((point.tau, point.mp), (None, 21));
    let text = observer.render(&report)?;
    assert!(text.contains("skipped (no new activation; cooldown or eligibility)"));
    assert!(text.contains("Replay-wide elevated multiplayer seats: 25"));
    Ok(())
}

/// Seeding only arm C's ratings around the day-two game proves the analysis
/// reads B and the candidate — never C — for both focal accuracy and daily
/// ranks. Each arm is asserted directly.
#[tokio::test]
async fn analysis_arms_isolated_from_c() -> cja::Result<()> {
    let season = Uuid::from_u128(500);
    let board = Uuid::from_u128(501);
    let focal = Uuid::from_u128(1);
    let opp = Uuid::from_u128(2);
    let mut report = analysis_report(None);
    let mut s = Season {
        board,
        ..Season::default()
    };
    s.entries.insert(focal, entry(focal, 0));
    s.entries.insert(opp, entry(opp, 0));
    let rows = |k: u128, winner: Uuid, at: Time| {
        let loser = if winner == focal { opp } else { focal };
        let game = Uuid::from_u128(k);
        [
            seat(winner, 1, at, game, season),
            seat(loser, 2, at, game, season),
        ]
    };
    // Day one: warm both past qualification with alternating wins, dispatch
    // one accepted change for the focal entry, then 25 straight wins.
    for k in 1..=10u128 {
        let winner = if k.is_multiple_of(2) { opp } else { focal };
        report.game(&mut s, &rows(k, winner, t0() + Duration::minutes(k as i64)))?;
    }
    let version = Uuid::from_u128(99);
    report.dispatch.changes.insert(
        version,
        Change {
            at: t0() + Duration::minutes(10),
            snake: focal,
            registered: true,
            eligible: true,
            decision: Decision::Pending,
        },
    );
    report.dispatch.apply(
        Event {
            id: version,
            entry: focal,
            eligible: true,
        },
        &mut s,
    )?;
    for k in 11..=35u128 {
        report.game(&mut s, &rows(k, focal, t0() + Duration::minutes(k as i64)))?;
    }
    let candidate = arena::rating_math::boost_grid()
        .iter()
        .position(|&p| p == (25, 0.03))
        .unwrap();
    let (fb, ob) = (s.entries[&focal].ratings[1], s.entries[&opp].ratings[1]);
    let fc = s.entries[&focal].sweep.rating(candidate)?;
    let oc = s.entries[&opp].sweep.rating(candidate)?;
    // B and the candidate both favor the focal entry in μ and raw score.
    assert!(fb.0 > ob.0 && fb.0 - 3. * fb.1 > ob.0 - 3. * ob.1);
    assert!(fc.0 > oc.0 && fc.0 - 3. * fc.1 > oc.0 - 3. * oc.1);

    // Before crossing midnight, seed only C's ratings for the two seats.
    s.entries.get_mut(&focal).unwrap().ratings[2] = (24.99, 3.);
    s.entries.get_mut(&opp).unwrap().ratings[2] = (25., 3.);
    let c_f_pre = 24.99 - 9.;
    let c_o_pre = 25. - 9.;
    let (b_f_pre, b_o_pre) = (fb.0 - 3. * fb.1, ob.0 - 3. * ob.1);
    let (cand_f_pre, cand_o_pre) = (fc.0 - 3. * fc.1, oc.0 - 3. * oc.1);
    // C predicts the loser from the seeded pregame inputs: credit 0.
    let seeded = [
        (24.99, 3., 1, PUBLIC_DYNAMICS_FACTOR),
        (25., 3., 2, PUBLIC_DYNAMICS_FACTOR),
    ];
    let (prediction, _) = predict(&seeded)?;
    assert_eq!(prediction.accuracy.value(), Some(0.));

    // Day two: exactly one game, the focal entry winning at multiplayer 26.
    // This closes day one before the updates.
    report.game(&mut s, &rows(36, focal, t0() + Duration::days(1)))?;
    let c_f_post = s.entries[&focal].ratings[2].0 - 3. * s.entries[&focal].ratings[2].1;
    let c_o_post = s.entries[&opp].ratings[2].0 - 3. * s.entries[&opp].ratings[2].1;
    let rank = |focal_score: f64, opp_score: f64| {
        let mut order = [(focal, focal_score), (opp, opp_score)];
        order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        order.iter().position(|&(id, _)| id == focal).unwrap()
    };
    // C's μ−3σ order actually reverses: two moved, absolute sum two.
    assert!(c_f_pre < c_o_pre && c_f_post > c_o_post);
    let c_pre = rank(c_f_pre, c_o_pre);
    let c_post = rank(c_f_post, c_o_post);
    let (d_focal, d_opp) = (c_pre.abs_diff(c_post), (1 - c_pre).abs_diff(1 - c_post));
    // Both C ranks change: two moved, absolute displacement sum two.
    assert_eq!((d_focal, d_opp, d_focal + d_opp), (1, 1, 2));
    // B and the candidate retain their order across the day-two game.
    let (b_f_post, b_o_post) = {
        let (f, o) = (&s.entries[&focal].ratings[1], &s.entries[&opp].ratings[1]);
        (f.0 - 3. * f.1, o.0 - 3. * o.1)
    };
    let (cand_f_post, cand_o_post) = {
        let (f, o) = (
            s.entries[&focal].sweep.rating(candidate)?,
            s.entries[&opp].sweep.rating(candidate)?,
        );
        (f.0 - 3. * f.1, o.0 - 3. * o.1)
    };
    assert_eq!(rank(b_f_pre, b_o_pre), rank(b_f_post, b_o_post));
    assert_eq!(rank(cand_f_pre, cand_o_pre), rank(cand_f_post, cand_o_post));

    report.finish(season, s)?;
    let observer = report.dispatch.analysis.as_ref().unwrap();
    assert_eq!(observer.replay_elevated(), 25);
    let text = observer.render(&report)?;
    // The all-observed held-out row has one pair and full credit for each
    // arm — C seeded to predict the loser would have scored zero.
    let row = text
        .lines()
        .find(|l| l.starts_with("|Improver|26–last (all observed)|"))
        .ok_or_else(|| eyre!("missing all-observed focal row"))?;
    let row = cells(row);
    assert_eq!(row[3], "1");
    assert_eq!(row[4], "1.000000000000");
    assert_eq!(row[6], "1.000000000000");
    // The day-two row: two common IDs, zero moved and zero absolute sum for
    // each arm — substituting C's scores would show two moved and sum two.
    let day2 = text
        .lines()
        .find(|l| l.starts_with("|2026-12-16|"))
        .ok_or_else(|| eyre!("missing day two movement row"))?;
    let day2 = cells(day2);
    assert_eq!(day2[2], "2");
    assert_eq!(day2[5], "0");
    assert_eq!(day2[6], "0.000000000000");
    assert_eq!(day2[9], "0");
    assert_eq!(day2[10], "0.000000000000");
    assert_eq!(day2[14], "yes");
    Ok(())
}

/// Ten drawn duels keep both means equal before a warm activation.
fn warm_duels(
    focal: Uuid,
    opp: Uuid,
    season: Uuid,
    version: Uuid,
) -> cja::Result<(Report, Season)> {
    let mut report = analysis_report(None);
    let mut s = Season {
        board: Uuid::from_u128(501),
        ..Season::default()
    };
    for id in [focal, opp] {
        s.entries.insert(id, entry(id, 0));
    }
    for k in 1..=10 {
        let at = t0() + Duration::minutes(k);
        let game = Uuid::from_u128(k as u128);
        report.game(
            &mut s,
            &[
                seat(focal, 1, at, game, season),
                seat(opp, 1, at, game, season),
            ],
        )?;
    }
    report.dispatch.changes.insert(
        version,
        Change {
            at: t0() + Duration::minutes(10),
            snake: focal,
            registered: true,
            eligible: true,
            decision: Decision::Pending,
        },
    );
    report.dispatch.apply(
        Event {
            id: version,
            entry: focal,
            eligible: true,
        },
        &mut s,
    )?;
    Ok((report, s))
}

#[test]
fn analysis_candidate_only_rank_reversal() -> cja::Result<()> {
    let [focal, opp, season, version] = [1, 2, 500, 99].map(Uuid::from_u128);
    let (mut report, mut s) = warm_duels(focal, opp, season, version)?;
    // Draws preserve the candidate's tied means. The focal boost increases
    // uncertainty, putting its conservative score below the opponent's.
    for k in 11..=35 {
        let at = t0() + Duration::minutes(k);
        let game = Uuid::from_u128(k as u128);
        report.game(
            &mut s,
            &[
                seat(focal, 1, at, game, season),
                seat(opp, 1, at, game, season),
            ],
        )?;
    }
    let index = arena::rating_math::boost_grid()
        .iter()
        .position(|&p| p == (25, 0.03))
        .unwrap();
    let score = |(mu, sigma): (f64, f64)| mu - 3. * sigma;
    let f = s.entries[&focal].sweep.rating(index)?;
    let o = s.entries[&opp].sweep.rating(index)?;
    assert_eq!(f.0, o.0);
    assert!(score(f) < score(o));

    // Give B an unambiguous favorite before midnight. The win on day two
    // changes only the candidate's order and earns it half prediction credit.
    s.entries.get_mut(&focal).unwrap().ratings[1] = (30., 3.);
    s.entries.get_mut(&opp).unwrap().ratings[1] = (25., 3.);
    let at = t0() + Duration::days(1);
    let game = Uuid::from_u128(36);
    report.game(
        &mut s,
        &[
            seat(focal, 1, at, game, season),
            seat(opp, 2, at, game, season),
        ],
    )?;
    assert!(score(s.entries[&focal].ratings[1]) > score(s.entries[&opp].ratings[1]));
    assert!(
        score(s.entries[&focal].sweep.rating(index)?) > score(s.entries[&opp].sweep.rating(index)?)
    );
    report.finish(season, s)?;
    let text = report.dispatch.analysis.as_ref().unwrap().render(&report)?;
    let held = cells(
        text.lines()
            .find(|l| l.starts_with("|Neutral|26–last (all observed)|"))
            .unwrap(),
    );
    assert_eq!(
        (held[3], held[4], held[6]),
        ("1", "1.000000000000", "0.500000000000")
    );
    let daily: Vec<_> = text
        .lines()
        .skip_while(|l| !l.starts_with("| day |"))
        .take_while(|l| l.starts_with('|'))
        .collect();
    assert_eq!(daily.len(), 3);
    assert!(daily.iter().all(|line| line.matches('|').count() == 15));
    let row = cells(daily[2]);
    assert_eq!((row[1], row[2]), ("2026-12-16", "2"));
    assert_eq!((row[5], row[6]), ("0", "0.000000000000"));
    assert_eq!((row[9], row[10]), ("2", "2.000000000000"));
    assert_eq!(row[13], "1.000000000000");
    Ok(())
}

#[test]
fn analysis_caps_follow_up_at_multiplayer_200() -> cja::Result<()> {
    let [focal, opp, season, version] = [1, 2, 500, 99].map(Uuid::from_u128);
    let (mut report, mut s) = warm_duels(focal, opp, season, version)?;
    for k in 11..=211 {
        let at = t0() + Duration::minutes(k);
        let game = Uuid::from_u128(k as u128);
        report.game(
            &mut s,
            &[
                seat(focal, 1, at, game, season),
                seat(opp, 2, at, game, season),
            ],
        )?;
    }
    assert_eq!(s.entries[&focal].ordinal, 211);
    report.finish(season, s)?;
    let observer = report.dispatch.analysis.as_ref().unwrap();
    let trace = observer.trace(focal, version).unwrap();
    assert_eq!(trace.termination, analysis::Termination::Cap);
    assert_eq!((trace.mp, trace.points.len()), (200, 200));
    let last = trace.points.last().unwrap();
    assert_eq!(
        (last.mp, last.local_rated, last.game),
        (200, 200, Uuid::from_u128(210))
    );
    let text = observer.render(&report)?;
    assert!(text.contains("|Improver|26–200|175|"));
    assert!(text.contains("|Improver|26–last (all observed)|175|"));
    Ok(())
}
