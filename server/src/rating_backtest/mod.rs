mod analysis;
mod metrics;
mod report;
mod sweep;
#[cfg(test)]
mod tests;

use crate::public_rating_replay as replay;
use arena::rating_math::{
    DYNAMICS_FACTOR, PUBLIC_DYNAMICS_FACTOR, activation_end, rate_game, tau_for,
};
use chrono::{DateTime, Utc};
use color_eyre::eyre::{ensure, eyre};
use metrics::*;
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;
type Time = DateTime<Utc>;
type Scope = (Uuid, Uuid);
type GameKey = (Uuid, Option<i64>, Time, Uuid);

struct SeatRow {
    season_id: Uuid,
    public_apply_order: Option<i64>,
    created_at: Time,
    leaderboard_game_id: Uuid,
    game_id: Uuid,
    leaderboard_game_result_id: Uuid,
    leaderboard_entry_id: Uuid,
    placement: i32,
    public_tau: f64,
    rated_at: Time,
}
impl SeatRow {
    fn key(&self) -> GameKey {
        (
            self.season_id,
            self.public_apply_order,
            self.created_at,
            self.leaderboard_game_id,
        )
    }
}
struct GamePage(Vec<SeatRow>);
impl GamePage {
    fn groups(&self) -> impl Iterator<Item = &[SeatRow]> {
        replay::groups(&self.0, |r| r.leaderboard_game_id)
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
async fn next_page(
    conn: &mut PgConnection,
    after: Option<GameKey>,
    page_size: i64,
) -> cja::Result<GamePage> {
    ensure!((1..=2000).contains(&page_size), "invalid game page size");
    let (season, order, created, id) =
        after.unwrap_or((Uuid::nil(), None, Time::UNIX_EPOCH, Uuid::nil()));
    // Keep both orders identical to public_rating_replay::rebuild. Seek only between whole games.
    Ok(GamePage(sqlx::query_as!(SeatRow,r#"
 WITH page AS (
 SELECT g.season_id,g.public_apply_order,g.created_at,g.leaderboard_game_id,g.game_id
 FROM leaderboard_games g
 WHERE EXISTS (SELECT FROM leaderboard_game_results r WHERE r.leaderboard_game_id=g.leaderboard_game_id)
 AND ($1 OR (g.season_id,g.public_apply_order IS NOT NULL,COALESCE(g.public_apply_order,0),g.created_at,g.leaderboard_game_id)
 > ($2::uuid,$3::bigint IS NOT NULL,COALESCE($3,0),$4::timestamptz,$5::uuid))
 ORDER BY g.season_id,g.public_apply_order NULLS FIRST,g.created_at,g.leaderboard_game_id LIMIT $6)
 SELECT g.season_id AS "season_id!",g.public_apply_order,g.created_at,g.leaderboard_game_id,g.game_id,
 r.leaderboard_game_result_id,r.leaderboard_entry_id,r.placement,r.public_tau,r.created_at AS rated_at
 FROM page g JOIN leaderboard_game_results r USING(leaderboard_game_id)
 ORDER BY g.season_id,g.public_apply_order NULLS FIRST,g.created_at,g.leaderboard_game_id,r.leaderboard_entry_id"#,
 after.is_none(),season,order,created,id,page_size).fetch_all(conn).await?))
}
async fn begin_snapshot(pool: &PgPool) -> cja::Result<sqlx::Transaction<'_, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
pub(crate) async fn run(pool: &PgPool) -> cja::Result<String> {
    let mut tx = begin_snapshot(pool).await?;
    let report = simulate(&mut tx, 2000).await?;
    tx.rollback().await?;
    report.render()
}
/// Read-only per-ordinal boost analysis (DEV-3208): the same snapshot and
/// replay as `run`, observed by the analysis and rendered from this branch
/// for the DEV-3135 go/no-go. Explicit rollback precedes rendering.
pub(crate) async fn analyze(pool: &PgPool) -> cja::Result<String> {
    let mut tx = begin_snapshot(pool).await?;
    let mut report = simulate_with(&mut tx, 2000, Some(analysis::Analysis::new()?)).await?;
    tx.rollback().await?;
    let observer = report
        .dispatch
        .analysis
        .take()
        .ok_or_else(|| eyre!("missing rating analysis observer"))?;
    observer.render(&report)
}
struct EntryState {
    sweep: sweep::State,
    snake: Uuid,
    start: Time,
    end: Option<Time>,
    live: [f64; 4],
    played: i32,
    ratings: [(f64, f64); 3],
    ordinal: i64,
    until: i64,
    windows: [Windows; 2],
}
impl EntryState {
    fn scores(&self) -> [f64; 3] {
        self.ratings.map(|(m, s)| m - 3. * s)
    }
}
struct Observation {
    season_id: Option<Uuid>,
    leaderboard_entry_id: Uuid,
    battlesnake_version_id: Uuid,
    battlesnake_id: Uuid,
    first_seen_at: Time,
    first_seen_game_id: Option<Uuid>,
    linked: bool,
}
enum Decision {
    Pending,
    Skipped,
    Accepted(Option<Time>),
}
struct Change {
    at: Time,
    snake: Uuid,
    registered: bool,
    eligible: bool,
    decision: Decision,
}
struct Event {
    id: Uuid,
    entry: Uuid,
    eligible: bool,
}
#[derive(Default)]
struct Season {
    board: Uuid,
    entries: BTreeMap<Uuid, EntryState>,
    linked: BTreeMap<Uuid, Vec<Event>>,
    fallback: VecDeque<Event>,
    clock: Option<Time>,
    daily: Daily,
    stats: Stats,
}
#[derive(Default)]
struct Dispatch {
    changes: BTreeMap<Uuid, Change>,
    last: BTreeMap<Uuid, Time>,
    previous: BTreeMap<Uuid, (Time, Uuid)>,
    reversed: BTreeSet<Uuid>,
    reversals: u64,
    missing: u64,
    linked: u64,
    fallback: u64,
    analysis: Option<analysis::Analysis>,
}
struct Report {
    sweep: sweep::Totals,
    exposures: (i64, i64),
    inventory: replay::Inventory,
    boundary: Option<Time>,
    range: Option<(Time, Time)>,
    regressions: u64,
    dispatch: Dispatch,
    overall: Stats,
    boards: BTreeMap<Scope, Stats>,
    follow: [BTreeSet<Uuid>; 2],
}
async fn load(
    conn: &mut PgConnection,
    dispatch: &mut Dispatch,
) -> cja::Result<BTreeMap<Uuid, Season>> {
    // A season can exist before its first entry. Give it a report scope too.
    let mut seasons = BTreeMap::new();
    for row in sqlx::query!("SELECT season_id, leaderboard_id FROM leaderboard_seasons")
        .fetch_all(&mut *conn)
        .await?
    {
        seasons.insert(
            row.season_id,
            Season {
                board: row.leaderboard_id,
                ..Season::default()
            },
        );
    }
    let entries = sqlx::query!(
        r#"SELECT e.leaderboard_entry_id,e.leaderboard_id,e.season_id,e.battlesnake_id,e.created_at,e.games_played,
 e.mu,e.sigma,e.public_mu,e.public_sigma,s.starts_at AS "starts_at?",s.ends_at
 FROM leaderboard_entries e LEFT JOIN leaderboard_seasons s ON s.season_id=e.season_id ORDER BY e.leaderboard_entry_id"#
    )
    .fetch_all(&mut *conn)
    .await?;
    for e in entries {
        let entry = e.leaderboard_entry_id;
        let (Some(id), Some(start)) = (e.season_id, e.starts_at) else {
            return Err(eyre!("missing season for {entry}"));
        };
        let season = seasons
            .get_mut(&id)
            .filter(|s| s.board == e.leaderboard_id)
            .ok_or_else(|| eyre!("invalid season {id} for entry {entry}"))?;
        let live = [e.mu, e.sigma, e.public_mu, e.public_sigma];
        ensure!(live.iter().all(|n| n.is_finite()), "invalid anchor {entry}");
        season.entries.insert(
            entry,
            EntryState {
                snake: e.battlesnake_id,
                start: start.max(e.created_at),
                end: e.ends_at,
                live,
                played: e.games_played,
                ratings: [(25., 8.333); 3],
                ordinal: 0,
                until: 0,
                sweep: Default::default(),
                windows: Default::default(),
            },
        );
    }
    let registrations:BTreeMap<_,_>=sqlx::query!("SELECT e.leaderboard_entry_id,r.disabled_at,b.retired_at,b.deleted_at FROM leaderboard_entries e
 JOIN leaderboard_registrations r ON r.leaderboard_id=e.leaderboard_id AND r.battlesnake_id=e.battlesnake_id
 JOIN battlesnakes b ON b.battlesnake_id=e.battlesnake_id").fetch_all(&mut *conn).await?.into_iter()
 .map(|r|(r.leaderboard_entry_id,[r.disabled_at,r.retired_at,r.deleted_at])).collect();
    let observations=sqlx::query_as!(Observation,r#"WITH observations AS (
 SELECT battlesnake_version_id,battlesnake_id,first_seen_at,first_seen_game_id,version,
 lag(version) OVER (PARTITION BY battlesnake_id ORDER BY first_seen_at,battlesnake_version_id) AS previous
 FROM battlesnake_versions)
 SELECT e.season_id,e.leaderboard_entry_id,v.battlesnake_version_id,v.battlesnake_id,v.first_seen_at,v.first_seen_game_id,
 EXISTS (SELECT FROM leaderboard_games g WHERE g.game_id=v.first_seen_game_id AND g.season_id=e.season_id
 AND EXISTS (SELECT FROM leaderboard_game_results r WHERE r.leaderboard_game_id=g.leaderboard_game_id)) AS "linked!"
 FROM observations v JOIN leaderboard_entries e USING (battlesnake_id)
 WHERE v.previous IS NOT NULL AND v.previous <> v.version
 ORDER BY e.season_id,v.first_seen_at,v.battlesnake_version_id,e.leaderboard_entry_id"#).fetch_all(conn).await?;
    for v in observations {
        let season = seasons
            .get_mut(&v.season_id.ok_or_else(|| eyre!("missing version season"))?)
            .ok_or_else(|| eyre!("unknown season"))?;
        let entry = v.leaderboard_entry_id;
        let e = &season.entries[&entry];
        let at = v.first_seen_at;
        if at < e.start || e.end.is_some_and(|end| at >= end) {
            continue;
        }
        let id = v.battlesnake_version_id;
        let registration = registrations.get(&entry);
        let eligible = registration.is_some_and(|dates| dates.iter().flatten().all(|t| *t > at));
        let change = dispatch.changes.entry(id).or_insert(Change {
            at,
            snake: v.battlesnake_id,
            registered: false,
            eligible: false,
            decision: Decision::Pending,
        });
        change.registered |= registration.is_some();
        change.eligible |= eligible;
        let event = Event {
            id,
            entry,
            eligible,
        };
        if let Some(game) = v.first_seen_game_id.filter(|_| v.linked) {
            season.linked.entry(game).or_default().push(event)
        } else {
            season.fallback.push_back(event)
        }
    }
    Ok(seasons)
}
impl Dispatch {
    fn apply(&mut self, event: Event, season: &mut Season) -> cja::Result<()> {
        let Event {
            id,
            entry,
            eligible,
        } = event;
        let e = season
            .entries
            .get_mut(&entry)
            .ok_or_else(|| eyre!("unknown entry {entry}"))?;
        let played = i32::try_from(e.ordinal)?;
        let c = self
            .changes
            .get_mut(&id)
            .ok_or_else(|| eyre!("unknown change {id}"))?;
        let (at, snake) = (c.at, c.snake);
        if matches!(c.decision, Decision::Pending) {
            if self
                .previous
                .insert(snake, (at, id))
                .is_some_and(|prev| prev > (at, id))
            {
                self.reversals += 1;
                self.reversed.insert(snake);
            }
            self.missing += u64::from(!c.registered);
            let last = self.last.get(&snake).copied();
            c.decision = if c.eligible && activation_end(played, last, at).is_some() {
                self.last.insert(snake, at);
                Decision::Accepted(last)
            } else {
                Decision::Skipped
            };
        }
        if eligible && let Decision::Accepted(last) = c.decision {
            e.until = activation_end(played, last, at)
                .ok_or_else(|| eyre!("inconsistent activation {id}"))?;
        }
        let accepted = eligible && matches!(c.decision, Decision::Accepted(_));
        if let Some(a) = self.analysis.as_mut() {
            a.change(id, entry, season.board, e, accepted)?;
        }
        e.sweep.change(id, e.snake, e.ordinal, e.ratings, accepted);
        // Every change follows the first observation, so both cuts start a window.
        let scores = e.scores();
        for windows in &mut e.windows {
            windows.start(id, scores)
        }
        Ok(())
    }
}
impl Report {
    fn game(&mut self, s: &mut Season, rows: &[SeatRow]) -> cja::Result<()> {
        let first = &rows[0];
        let raw = rows.iter().map(|r| r.rated_at).min().unwrap();
        let range = self.range.get_or_insert((raw, raw));
        range.0 = range.0.min(raw);
        range.1 = range.1.max(raw);
        let now = raw.max(s.clock.unwrap_or(raw));
        self.regressions += u64::from(raw < now);
        if let Some(prev) = s.clock {
            let mut day = prev.date_naive();
            while day < now.date_naive() {
                if let Some(a) = self.dispatch.analysis.as_mut() {
                    a.daily_close(day, &s.entries, s.board, first.season_id, false)?;
                }
                s.daily.close(
                    day,
                    &s.entries,
                    self.boundary,
                    &mut s.stats,
                    &mut self.overall,
                );
                day = day.succ_opt().ok_or_else(|| eyre!("invalid date"))?;
            }
        }
        s.clock = Some(now);
        for event in s.linked.remove(&first.game_id).unwrap_or_default() {
            self.dispatch.linked += 1;
            self.dispatch.apply(event, s)?;
        }
        while s
            .fallback
            .front()
            .is_some_and(|ev| self.dispatch.changes[&ev.id].at <= now)
        {
            self.dispatch.fallback += 1;
            self.dispatch.apply(s.fallback.pop_front().unwrap(), s)?;
        }
        let cuts = if self.boundary.is_some_and(|t| now >= t) {
            2
        } else {
            1
        };
        let stored = first.public_apply_order.is_some();
        let mut inputs: [Vec<Input>; 3] = Default::default();
        let mut boosted = 0;
        for r in rows {
            let e = s
                .entries
                .get_mut(&r.leaderboard_entry_id)
                .ok_or_else(|| eyre!("unknown entry {}", r.leaderboard_entry_id))?;
            e.ordinal += 1;
            if rows.len() == 1 {
                continue;
            }
            let tau = if stored {
                r.public_tau
            } else if cuts == 2 {
                tau_for(e.ordinal, e.until)
            } else {
                PUBLIC_DYNAMICS_FACTOR
            };
            ensure!(
                tau.is_finite(),
                "invalid tau {}",
                r.leaderboard_game_result_id
            );
            boosted += u64::from(tau > PUBLIC_DYNAMICS_FACTOR);
            for ((input, (mu, sigma)), t) in
                inputs
                    .iter_mut()
                    .zip(e.ratings)
                    .zip([DYNAMICS_FACTOR, PUBLIC_DYNAMICS_FACTOR, tau])
            {
                input.push((mu, sigma, r.placement, t));
            }
        }
        if rows.len() > 1
            && let Some(a) = self.dispatch.analysis.as_mut()
        {
            a.pre_game(s, rows, &inputs[1])?;
        }
        for stats in [&mut s.stats, &mut self.overall] {
            for cut in &mut stats.cuts[..cuts] {
                if rows.len() == 1 {
                    cut.singletons += 1
                } else {
                    cut.seats[usize::from(stored)] += rows.len() as u64;
                    cut.boosted[usize::from(stored)] += boosted;
                }
            }
        }
        if rows.len() == 1 {
            if let Some(a) = self.dispatch.analysis.as_mut() {
                a.singleton(s, &rows[0])?;
            }
            return Ok(());
        }
        self.sweep.game(s, rows, &inputs[0], &inputs[1])?;
        let mut focal = vec![[Mean::default(); 2]; rows.len()];
        for (policy, input) in inputs.iter().enumerate() {
            let (prediction, incident) = predict(input)?;
            for stats in [&mut s.stats, &mut self.overall] {
                for cut in &mut stats.cuts[..cuts] {
                    cut.predictions[policy].merge(&prediction)
                }
            }
            let updates = rate_game(input);
            ensure!(
                updates.len() == rows.len(),
                "incomplete update {}",
                first.leaderboard_game_id
            );
            for (i, (r, u)) in rows.iter().zip(updates).enumerate() {
                ensure!(
                    u.rating.is_finite() && u.uncertainty.is_finite(),
                    "invalid update {}",
                    r.leaderboard_game_result_id
                );
                s.entries.get_mut(&r.leaderboard_entry_id).unwrap().ratings[policy] =
                    (u.rating, u.uncertainty);
                if policy > 0 {
                    focal[i][policy - 1] = incident[i]
                }
            }
        }
        for (r, loss) in rows.iter().zip(focal) {
            let e = s.entries.get_mut(&r.leaderboard_entry_id).unwrap();
            let scores = e.scores();
            for (i, w) in e.windows[..cuts].iter_mut().enumerate() {
                w.advance(scores, loss, &mut self.follow[i]);
                w.flush(
                    false,
                    s.stats.cuts[i].responses.entry(e.snake),
                    self.overall.cuts[i].responses.entry(e.snake),
                );
            }
        }
        if let Some(a) = self.dispatch.analysis.as_mut() {
            a.post_game(s, rows)?;
        }
        Ok(())
    }
    fn finish(&mut self, id: Uuid, mut s: Season) -> cja::Result<()> {
        ensure!(s.linked.is_empty(), "unconsumed links in season {id}");
        while let Some(ev) = s.fallback.pop_front() {
            self.dispatch.fallback += 1;
            self.dispatch.apply(ev, &mut s)?
        }
        if let Some(clock) = s.clock {
            if let Some(a) = self.dispatch.analysis.as_mut() {
                a.daily_close(clock.date_naive(), &s.entries, s.board, id, true)?;
            }
            s.daily.close(
                clock.date_naive(),
                &s.entries,
                self.boundary,
                &mut s.stats,
                &mut self.overall,
            )
        }
        if let Some(a) = self.dispatch.analysis.as_mut() {
            a.finish(id, s.board);
        }
        for e in s.entries.values_mut() {
            self.sweep.finish(&mut e.sweep);
            for stats in [&mut s.stats, &mut self.overall] {
                stats.drift.record(e)
            }
            for (i, w) in e.windows.iter_mut().enumerate() {
                w.flush(
                    true,
                    s.stats.cuts[i].responses.entry(e.snake),
                    self.overall.cuts[i].responses.entry(e.snake),
                );
            }
        }
        self.boards.insert((s.board, id), s.stats);
        Ok(())
    }
}
async fn simulate(conn: &mut PgConnection, page_size: i64) -> cja::Result<Report> {
    simulate_with(conn, page_size, None).await
}
async fn simulate_with(
    conn: &mut PgConnection,
    page_size: i64,
    analysis: Option<analysis::Analysis>,
) -> cja::Result<Report> {
    replay::validate_participants(conn).await?;
    let stored =
        sqlx::query_scalar("SELECT count(*) FROM leaderboard_game_results WHERE public_tau > 0.01")
            .fetch_one(&mut *conn)
            .await?;
    let active = sqlx::query_scalar(
        "SELECT count(*) FROM leaderboard_entries WHERE boost_until_sequence > games_played",
    )
    .fetch_one(&mut *conn)
    .await?;
    let mut report = Report {
        sweep: Default::default(),
        exposures: (stored, active),
        inventory: replay::inventory(conn).await?,
        boundary: sqlx::query_scalar!("SELECT min(first_seen_at) FROM battlesnake_versions")
            .fetch_one(&mut *conn)
            .await?,
        range: None,
        regressions: 0,
        dispatch: Dispatch {
            analysis,
            ..Dispatch::default()
        },
        overall: Default::default(),
        boards: BTreeMap::new(),
        follow: Default::default(),
    };
    let mut seasons = load(conn, &mut report.dispatch).await?;
    let mut after = None;
    loop {
        let page = next_page(conn, after, page_size).await?;
        if page.is_empty() {
            break;
        }
        for group in page.groups() {
            let key = group[0].key();
            ensure!(
                after.is_none_or(|prev| prev < key),
                "invalid order at {}",
                key.3
            );
            while seasons.first_key_value().is_some_and(|(&id, _)| id < key.0) {
                let (id, s) = seasons.pop_first().unwrap();
                report.finish(id, s)?;
            }
            report.game(
                seasons
                    .get_mut(&key.0)
                    .ok_or_else(|| eyre!("unknown season {}", key.0))?,
                group,
            )?;
            after = Some(key);
        }
    }
    for (id, s) in seasons {
        report.finish(id, s)?
    }
    Ok(report)
}
