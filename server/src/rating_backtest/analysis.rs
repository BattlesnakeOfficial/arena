//! Read-only per-ordinal boost analysis (DEV-3208): an observer over the
//! existing full-history sweep that compares the provisional (25, 0.03)
//! grid candidate against boost-disabled B for the DEV-3135 go/no-go.
//!
//! The observer never reads stored `public_tau`, recorded arm C,
//! `boost_until_sequence` or the production window constants: the candidate
//! is exactly one `boost_grid` slot simulated by the sweep, B is
//! `ratings[1]` with `PUBLIC_DYNAMICS_FACTOR`, and both arms replay the same
//! games from the same snapshot.

use super::metrics::{self, Input, Mean};
use super::sweep;
use super::{EntryState, Report, Scope, Season, SeatRow};
use arena::rating_math::{PUBLIC_DYNAMICS_FACTOR, boost_grid};
use chrono::NaiveDate;
use color_eyre::eyre::{ensure, eyre};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use uuid::Uuid;

/// The grid candidate under study: a 25-rated-game window at peak 0.03.
/// Deliberately a literal, not the production window constants.
const CANDIDATE: (i64, f64) = (25, 0.03);
/// Held-out focal accumulation starts after the 25-game label window.
const FOCAL_START: u64 = 26;
/// Multiplayer checkpoints for cumulative held-out focal snapshots.
const FOCAL_CHECKS: [u64; 3] = [50, 100, 200];
const DIRECTIONS: [&str; 4] = ["Improver", "Regressor", "Neutral", "Unclassified"];

type Rating = (f64, f64);

fn score((mu, sigma): Rating) -> f64 {
    mu - 3. * sigma
}

fn num(v: Option<f64>) -> String {
    v.map_or_else(|| "N/A".into(), |v| format!("{v:.12}"))
}

/// One paired observation of B and the candidate after a game. Singleton
/// games record points with `tau: None`: they consume boost duration (the
/// rated ordinal advances) without prediction or elevated multiplayer
/// exposure, so `mp` stays unchanged.
#[derive(Clone, Copy)]
pub(super) struct Point {
    pub(super) ordinal: i64,
    pub(super) local_rated: i64,
    pub(super) mp: u64,
    pub(super) tau: Option<f64>,
    b: Rating,
    c: Rating,
    pub(super) game: Uuid,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Termination {
    /// Replaced by a later dispatched change for the same entry.
    NextChange,
    /// Season end / end of data (after trailing fallback dispatch).
    SeasonEnd,
    /// Multiplayer follow-up reached the 200-game observation cap.
    Cap,
}

impl Termination {
    fn label(self) -> &'static str {
        match self {
            Termination::NextChange => "replacement by a later change",
            Termination::SeasonEnd => "end of data (season finished)",
            Termination::Cap => "multiplayer 200 cap",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Window {
    Complete,
    Interrupted,
    Censored,
}

impl Window {
    fn label(self) -> &'static str {
        match self {
            Window::Complete => "complete",
            Window::Interrupted => "interrupted",
            Window::Censored => "censored",
        }
    }
}

#[derive(Default, Clone, Copy)]
struct FocalArm {
    accuracy: Mean,
    loss: Mean,
}

#[derive(Default, Clone, Copy)]
struct FocalPair {
    b: FocalArm,
    candidate: FocalArm,
}

impl FocalPair {
    fn pairs(&self) -> u64 {
        self.b.loss.n
    }
}

/// One (entry, version) change observed from dispatch to close. Points are
/// consecutive: every game the entry plays while the trace is open adds
/// exactly one point with `local_rated == index + 1`.
pub(super) struct Trace {
    pub(super) entry: Uuid,
    pub(super) board: Uuid,
    pub(super) snake: Uuid,
    pub(super) version: Uuid,
    pub(super) start_ordinal: i64,
    start_b: Rating,
    start_c: Rating,
    pub(super) accepted: bool,
    pub(super) prior_multiplayer: bool,
    pub(super) points: Vec<Point>,
    pub(super) mp: u64,
    residual: f64,
    pub(super) elevated: u64,
    focal: FocalPair,
    focal_checkpoints: Vec<(u64, FocalPair)>,
    pub(super) termination: Termination,
}

impl Trace {
    fn primary(&self) -> bool {
        self.accepted && self.prior_multiplayer
    }
    fn label(&self) -> &'static str {
        if self.mp >= CANDIDATE.0 as u64 {
            sweep::direction(self.residual)
        } else {
            "Unclassified"
        }
    }
    fn window(&self) -> Option<Window> {
        if !self.accepted {
            return None;
        }
        if self.points.len() >= CANDIDATE.0 as usize {
            Some(Window::Complete)
        } else {
            match self.termination {
                Termination::NextChange => Some(Window::Interrupted),
                _ => Some(Window::Censored),
            }
        }
    }
    fn g0(&self) -> f64 {
        score(self.start_c) - score(self.start_b)
    }
    fn raw(&self, p: &Point) -> f64 {
        score(p.c) - score(p.b)
    }
    fn own(&self, p: &Point) -> f64 {
        score(p.c) - score(self.start_c)
    }
    fn adjusted(&self, p: &Point) -> f64 {
        self.raw(p) - self.g0()
    }
    fn points_through(&self, rated_limit: usize) -> &[Point] {
        // Every rated game contributes one point, including singletons.
        &self.points[..rated_limit.min(self.points.len())]
    }
}

/// Dip statistics for one scalar series over post-change points.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
struct Dip {
    first_negative: Option<i64>,
    max_deficit: Option<f64>,
    max_deficit_at: Option<i64>,
    first_recovery: Option<i64>,
    negative_at_last: bool,
}

type Series = fn(&Trace, &Point) -> f64;
const DIP_SERIES: [(&str, Series); 3] = [
    ("own ΔS candidate", Trace::own),
    ("raw gap G", Trace::raw),
    ("adjusted G−G0", Trace::adjusted),
];
const HORIZONS: [(&str, usize); 2] = [
    ("through rated 25", CANDIDATE.0 as usize),
    ("full follow-up", usize::MAX),
];

fn dip(points: &[Point], value: impl Fn(&Point) -> f64) -> Dip {
    let mut d = Dip::default();
    for p in points {
        let v = value(p);
        if v < 0. {
            d.first_negative.get_or_insert(p.local_rated);
            let deficit = -v;
            if d.max_deficit.is_none_or(|m| deficit > m) {
                d.max_deficit = Some(deficit);
                d.max_deficit_at = Some(p.local_rated);
            }
        }
        if d.first_negative.is_some() && d.first_recovery.is_none() && v >= 0. {
            d.first_recovery = Some(p.local_rated);
        }
    }
    d.negative_at_last = points.last().is_some_and(|p| value(p) < 0.);
    d
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.
    })
}

#[derive(Default, Clone, Copy)]
struct ArmMove {
    moved: u64,
    sum: f64,
    max: f64,
}

/// Daily rank movement between two closes, computed on the common field.
struct DayRow {
    day: NaiveDate,
    common: usize,
    arrivals: usize,
    exits: usize,
    arms: [ArmMove; 2],
    diff_sum: f64,
    partial: bool,
}

struct Snapshot {
    day: NaiveDate,
    /// entry id -> [B score, candidate score].
    scores: BTreeMap<Uuid, [f64; 2]>,
}

#[derive(Default)]
struct DailyScope {
    previous: Option<Snapshot>,
    days: Vec<DayRow>,
}

#[derive(Default)]
struct SeasonData {
    traces: Vec<Trace>,
    days: Vec<DayRow>,
}

pub(super) struct Analysis {
    index: usize,
    /// Active traces keyed by entry UUID (one per entry, current season only).
    active: BTreeMap<Uuid, Trace>,
    /// Traces closed during the current season, resolved to a scope at finish.
    pending: Vec<Trace>,
    scopes: BTreeMap<Scope, SeasonData>,
    daily: BTreeMap<Scope, DailyScope>,
    replay_elevated: u64,
}

impl Analysis {
    pub(super) fn new() -> cja::Result<Self> {
        let grid = boost_grid();
        let found: Vec<usize> = grid
            .iter()
            .enumerate()
            .filter(|&(_, &policy)| policy == CANDIDATE)
            .map(|(i, _)| i)
            .collect();
        ensure!(
            found.len() == 1,
            "boost grid lacks a unique {CANDIDATE:?} candidate"
        );
        Ok(Self {
            index: found[0],
            active: BTreeMap::new(),
            pending: Vec::new(),
            scopes: BTreeMap::new(),
            daily: BTreeMap::new(),
            replay_elevated: 0,
        })
    }

    /// Hook in Dispatch::apply: start a trace for every dispatched change
    /// (including zero-game, skipped and cold cases), closing any previous
    /// trace for the entry as next-change even for skipped changes.
    pub(super) fn change(
        &mut self,
        id: Uuid,
        entry: Uuid,
        board: Uuid,
        e: &EntryState,
        accepted: bool,
    ) -> cja::Result<()> {
        if let Some(prev) = self.active.remove(&entry) {
            self.close_trace(prev, Termination::NextChange);
        }
        let start_b = e.ratings[1];
        let start_c = e.sweep.rating(self.index)?;
        ensure!(
            start_b.0.is_finite()
                && start_b.1.is_finite()
                && start_c.0.is_finite()
                && start_c.1.is_finite(),
            "invalid starting ratings for entry {entry}"
        );
        self.active.insert(
            entry,
            Trace {
                entry,
                board,
                snake: e.snake,
                version: id,
                start_ordinal: e.ordinal,
                start_b,
                start_c,
                accepted,
                prior_multiplayer: e.sweep.prior(),
                points: Vec::new(),
                mp: 0,
                residual: 0.,
                elevated: 0,
                focal: FocalPair::default(),
                focal_checkpoints: Vec::new(),
                // Placeholder until close_trace records the real cause.
                termination: Termination::SeasonEnd,
            },
        );
        Ok(())
    }

    fn close_trace(&mut self, mut trace: Trace, termination: Termination) {
        trace.termination = termination;
        self.pending.push(trace);
    }

    /// Pre-game capture for one multiplayer game: candidate inputs for all
    /// seats (including games without active traces), elevated-seat
    /// counting, placement residual accumulation over games 1–25 of each
    /// trace, and held-out focal metrics from game 26.
    pub(super) fn pre_game(
        &mut self,
        s: &Season,
        rows: &[SeatRow],
        b: &[Input],
    ) -> cja::Result<()> {
        let index = self.index;
        let mut candidate: Vec<Input> = Vec::with_capacity(rows.len());
        for r in rows {
            let e = s
                .entries
                .get(&r.leaderboard_entry_id)
                .ok_or_else(|| eyre!("unknown analysis entry {}", r.leaderboard_entry_id))?;
            candidate.push(
                e.sweep
                    .grid_input(index, CANDIDATE, e.ordinal, r.placement)?,
            );
        }
        for (input, r) in candidate.iter().zip(rows) {
            if input.3 > PUBLIC_DYNAMICS_FACTOR {
                // Replay-wide total: every seat, regardless of eligibility
                // or trace status, multiplayer games only.
                self.replay_elevated += 1;
                if let Some(trace) = self.active.get_mut(&r.leaderboard_entry_id) {
                    trace.elevated += 1;
                }
            }
        }
        for (i, r) in rows.iter().enumerate() {
            let Some(trace) = self.active.get_mut(&r.leaderboard_entry_id) else {
                continue;
            };
            if trace.mp < CANDIDATE.0 as u64 {
                let frozen = trace.start_b;
                trace.residual += sweep::residual(frozen, i, b);
                ensure!(trace.residual.is_finite(), "invalid analysis residual");
            }
        }
        let held_out = rows.iter().any(|r| {
            self.active
                .get(&r.leaderboard_entry_id)
                .is_some_and(|t| t.mp + 1 >= FOCAL_START)
        });
        if held_out {
            let by_candidate = metrics::focal(&candidate)?;
            let by_b = metrics::focal(b)?;
            for ((r, c), b_arm) in rows.iter().zip(by_candidate).zip(by_b) {
                let Some(trace) = self.active.get_mut(&r.leaderboard_entry_id) else {
                    continue;
                };
                let game = trace.mp + 1;
                if (FOCAL_START..=FOCAL_CHECKS[2]).contains(&game) {
                    ensure!(
                        c.accuracy.n == b_arm.accuracy.n && c.loss.n == b_arm.loss.n,
                        "unequal focal denominators"
                    );
                    // Sums and counts only: never average per-game means.
                    trace.focal.candidate.accuracy.merge(c.accuracy, 1);
                    trace.focal.candidate.loss.merge(c.loss, 1);
                    trace.focal.b.accuracy.merge(b_arm.accuracy, 1);
                    trace.focal.b.loss.merge(b_arm.loss, 1);
                }
            }
        }
        Ok(())
    }

    /// Post-game point recording after the sweep and all report rating
    /// updates, using e.ratings[1] and the candidate sweep rating even on
    /// game 200 where the sweep sample is cleared.
    pub(super) fn post_game(&mut self, s: &Season, rows: &[SeatRow]) -> cja::Result<()> {
        let index = self.index;
        for r in rows {
            let e = s
                .entries
                .get(&r.leaderboard_entry_id)
                .ok_or_else(|| eyre!("unknown analysis entry {}", r.leaderboard_entry_id))?;
            let tau = e
                .sweep
                .grid_input(index, CANDIDATE, e.ordinal, r.placement)?
                .3;
            let cap = {
                let Some(trace) = self.active.get_mut(&r.leaderboard_entry_id) else {
                    continue;
                };
                trace.mp += 1;
                let point = Point {
                    ordinal: e.ordinal,
                    local_rated: e.ordinal - trace.start_ordinal,
                    mp: trace.mp,
                    tau: Some(tau),
                    b: e.ratings[1],
                    c: e.sweep.rating(index)?,
                    game: r.leaderboard_game_id,
                };
                ensure!(
                    tau.is_finite()
                        && point.b.0.is_finite()
                        && point.b.1.is_finite()
                        && point.c.0.is_finite()
                        && point.c.1.is_finite(),
                    "invalid analysis point {}",
                    r.leaderboard_game_id
                );
                trace.points.push(point);
                if FOCAL_CHECKS.contains(&trace.mp) {
                    trace.focal_checkpoints.push((trace.mp, trace.focal));
                }
                trace.mp == FOCAL_CHECKS[2]
            };
            if cap && let Some(trace) = self.active.remove(&r.leaderboard_entry_id) {
                self.close_trace(trace, Termination::Cap);
            }
        }
        Ok(())
    }

    /// Singleton games advance the rated ordinal (boost duration) but leave
    /// the multiplayer count, prediction and exposure untouched.
    pub(super) fn singleton(&mut self, s: &Season, r: &SeatRow) -> cja::Result<()> {
        let index = self.index;
        let e = s
            .entries
            .get(&r.leaderboard_entry_id)
            .ok_or_else(|| eyre!("unknown analysis entry {}", r.leaderboard_entry_id))?;
        let Some(trace) = self.active.get_mut(&r.leaderboard_entry_id) else {
            return Ok(());
        };
        let point = Point {
            ordinal: e.ordinal,
            local_rated: e.ordinal - trace.start_ordinal,
            mp: trace.mp,
            tau: None,
            b: e.ratings[1],
            c: e.sweep.rating(index)?,
            game: r.leaderboard_game_id,
        };
        ensure!(
            point.b.0.is_finite()
                && point.b.1.is_finite()
                && point.c.0.is_finite()
                && point.c.1.is_finite(),
            "invalid singleton point {}",
            r.leaderboard_game_id
        );
        trace.points.push(point);
        Ok(())
    }

    /// Independent daily close: both simulated scores on the same UTC day
    /// the report's Daily closes, intersected before ranking.
    pub(super) fn daily_close(
        &mut self,
        day: NaiveDate,
        entries: &BTreeMap<Uuid, EntryState>,
        board: Uuid,
        season: Uuid,
        partial: bool,
    ) -> cja::Result<()> {
        let index = self.index;
        let mut today: BTreeMap<Uuid, [f64; 2]> = BTreeMap::new();
        for (&id, e) in entries {
            if e.ordinal >= i64::from(crate::models::leaderboard::MIN_GAMES_FOR_RANKING) {
                let b = score(e.ratings[1]);
                let candidate = score(e.sweep.rating(index)?);
                ensure!(
                    b.is_finite() && candidate.is_finite(),
                    "invalid daily score for {id}"
                );
                today.insert(id, [b, candidate]);
            }
        }
        let scope = self.daily.entry((board, season)).or_default();
        if let Some(prev) = scope.previous.take() {
            scope
                .days
                .push(movement(day, &prev.scores, &today, partial));
        }
        scope.previous = Some(Snapshot { day, scores: today });
        Ok(())
    }

    /// Season finish: close remaining traces as end of data, resolve the
    /// season scope, and reset the daily-close state for it.
    pub(super) fn finish(&mut self, id: Uuid, board: Uuid) {
        for (_, trace) in std::mem::take(&mut self.active) {
            self.close_trace(trace, Termination::SeasonEnd);
        }
        let scope = self.scopes.entry((board, id)).or_default();
        scope.traces = std::mem::take(&mut self.pending);
        if let Some(daily) = self.daily.remove(&(board, id)) {
            scope.days = daily.days;
        }
    }

    fn all_traces(&self) -> impl Iterator<Item = &Trace> {
        self.scopes.values().flat_map(|s| s.traces.iter())
    }

    fn primary(&self) -> Vec<&Trace> {
        self.all_traces().filter(|t| t.primary()).collect()
    }

    pub(super) fn render(&self, report: &Report) -> cja::Result<String> {
        let mut out = String::from("# Rating boost analysis\n\n");
        writeln!(
            out,
            "Read-only companion to `backtest-ratings` for the DEV-3135 go/no-go (DEV-3208), built from {}. \
             B replays every game with τ={PUBLIC_DYNAMICS_FACTOR} and no boost. The candidate is exactly the \
             {:?} `boost_grid` slot simulated on the same games under the sweep's activation, eligibility, \
             cooldown and restart rules. This analysis never reads stored τ, manual boosts, recorded arm C, \
             `boost_until_sequence` or the production window constants. The snapshot's stored boosts and \
             unexpired entries are invisible to both arms.\n",
            env!("VERGEN_GIT_SHA"),
            CANDIDATE
        )?;
        self.render_replay(&mut out, report)?;
        self.render_focal(&mut out)?;
        self.render_ordinal_gap(&mut out)?;
        self.render_summaries(&mut out)?;
        self.render_traces(&mut out)?;
        self.render_daily(&mut out)?;
        Ok(out)
    }

    fn render_replay(&self, out: &mut String, report: &Report) -> cja::Result<()> {
        let d = &report.dispatch;
        let range = report
            .range
            .map_or_else(|| "N/A".into(), |(a, b)| format!("{a} through {b}"));
        writeln!(
            out,
            "## Replay diagnostics\n\nObserved result times span {range}. {} result-time regressions were \
             clamped within seasons. Entry dispatches include {} linked and {} timestamp fallbacks. {} of {} \
             in-lifetime changes had no current registration row (estimates only: removed registrations and \
             past re-enables are unknowable). {} adjacent dispatch order reversals affected {} snakes; \
             dispatch order determines which changes can consume the shared snake cooldown.\n",
            report.regressions,
            d.linked,
            d.fallback,
            d.missing,
            d.changes.len(),
            d.reversals,
            d.reversed.len()
        )?;
        writeln!(
            out,
            "Replay-wide elevated multiplayer seats: {} (every seat whose simulated candidate τ exceeds \
             {PUBLIC_DYNAMICS_FACTOR}, including cold and skipped traces with inherited activations). \
             Elevated seats count multiplayer games only; the boost window itself spans rated ordinals, and \
             singleton games consume duration without multiplayer exposure.\n",
            self.replay_elevated
        )?;
        Ok(())
    }

    fn render_focal(&self, out: &mut String) -> cja::Result<()> {
        out.push_str("\n## Held-out focal pair accuracy (multiplayer 26–200)\n\n");
        out.push_str(
            "Sequential pre-game predictions from each trace's multiplayer game 26 onward, split by the \
             direction label (ties half credit, both directions weighted). Incident pairs weight accuracy \
             and loss per seat; a pair counts twice when both perspectives qualify. Sums and counts are \
             pooled, never per-game means. Accuracy is higher-is-better, natural log-loss lower-is-better. \
             Fixed opponents, correlated observations, shrinking cohorts and the in-sample 25-game label \
             window limit inference; older 50-game measurements used a different policy and provide no \
             expected sign or depth for this candidate.\n\n\
             | direction | games | pairs | B accuracy | B log-loss | candidate accuracy | candidate log-loss | Δ accuracy | Δ log-loss |\n\
             |---|---|---:|---:|---:|---:|---:|---:|---:|\n",
        );
        let primary = self.primary();
        for label in DIRECTIONS {
            let traces: Vec<&Trace> = primary
                .iter()
                .copied()
                .filter(|t| t.label() == label)
                .collect();
            let scopes = FOCAL_CHECKS
                .into_iter()
                .map(|c| (c, format!("26–{c}")))
                .chain(std::iter::once((0, "26–last (all observed)".into())));
            for (check, scope) in scopes {
                let mut b_acc = 0.;
                let mut b_loss = 0.;
                let mut c_acc = 0.;
                let mut c_loss = 0.;
                let mut pairs = 0;
                for t in &traces {
                    let snapshot = if check == 0 {
                        Some(&t.focal)
                    } else {
                        t.focal_checkpoints
                            .iter()
                            .find(|(at, _)| *at == check)
                            .map(|(_, f)| f)
                    };
                    if let Some(f) = snapshot {
                        ensure!(
                            f.b.loss.n == f.candidate.loss.n
                                && f.b.loss.n == f.b.accuracy.n
                                && f.b.accuracy.n == f.candidate.accuracy.n,
                            "unequal focal denominators for {label} {scope}"
                        );
                        pairs += f.pairs();
                        b_acc += f.b.accuracy.sum;
                        b_loss += f.b.loss.sum;
                        c_acc += f.candidate.accuracy.sum;
                        c_loss += f.candidate.loss.sum;
                    }
                }
                if pairs == 0 {
                    writeln!(out, "|{label}|{scope}|0|N/A|N/A|N/A|N/A|N/A|N/A|")?;
                    continue;
                }
                let n = pairs as f64;
                writeln!(
                    out,
                    "|{label}|{scope}|{pairs}|{:.12}|{:.12}|{:.12}|{:.12}|{:.12}|{:.12}|",
                    b_acc / n,
                    b_loss / n,
                    c_acc / n,
                    c_loss / n,
                    (c_acc - b_acc) / n,
                    (c_loss - b_loss) / n
                )?;
            }
        }
        // docs/public-rating-cutover.md: ten distinct snakes and ten
        // versions at 50 games, and again among improvers completing 200
        // with held-out pairs. Below either threshold the evidence is thin
        // and the enabled choice provisional.
        for (cohort, checkpoint, improvers_only) in [
            ("multiplayer 50", FOCAL_CHECKS[0], false),
            (
                "Improvers completing 200 with held-out pairs",
                FOCAL_CHECKS[2],
                true,
            ),
        ] {
            let mut snakes = BTreeSet::new();
            let mut versions = BTreeSet::new();
            for t in &primary {
                if (!improvers_only || t.label() == "Improver")
                    && t.focal_checkpoints
                        .iter()
                        .any(|(at, f)| *at == checkpoint && f.pairs() > 0)
                {
                    snakes.insert(t.snake);
                    versions.insert(t.version);
                }
            }
            let (snakes, versions) = (snakes.len(), versions.len());
            if snakes < 10 || versions < 10 {
                writeln!(
                    out,
                    "\nThin coverage for {cohort} ({snakes} distinct snakes, {versions} versions). \
                     The minimum is ten of each (docs/public-rating-cutover.md). Treat the comparison as provisional."
                )?;
            }
        }
        Ok(())
    }

    fn render_ordinal_gap(&self, out: &mut String) -> cja::Result<()> {
        out.push_str("\n## Ordinal-wise paired mean gap (primary entry-changes)\n\n");
        out.push_str(
            "Paired score gap G = candidate μ−3σ minus B μ−3σ and its change from the pre-change gap G0, \
             averaged over accepted warm entry-changes that still observe the rated ordinal: censored traces \
             are not carried forward, and singleton points carry their unchanged values. Singletons consume \
             rated ordinals without multiplayer exposure.\n\n\
             | rated ordinal since change | entry-changes | mean G | mean G−G0 |\n\
             |---:|---:|---:|---:|\n",
        );
        let primary = self.primary();
        let max = primary.iter().map(|t| t.points.len()).max().unwrap_or(0);
        let mut written = false;
        for k in 1..=max {
            let mut gap = 0.;
            let mut change = 0.;
            let mut count = 0;
            for t in &primary {
                if let Some(p) = t.points.get(k - 1) {
                    ensure!(p.local_rated == k as i64, "non-consecutive analysis points");
                    gap += t.raw(p);
                    change += t.adjusted(p);
                    count += 1;
                }
            }
            if count > 0 {
                writeln!(
                    out,
                    "|{k}|{count}|{:.12}|{:.12}|",
                    gap / count as f64,
                    change / count as f64
                )?;
                written = true;
            }
        }
        if !written {
            out.push_str("|—|0|N/A|N/A|\n");
        }
        Ok(())
    }

    fn render_summaries(&self, out: &mut String) -> cja::Result<()> {
        out.push_str("\n## Primary summaries (accepted warm entry-changes)\n\n");
        out.push_str(
            "Incidence counts dips among traces with at least one post-change point. Zero-game traces \
             are counted separately. Depth is the maximum deficit below zero for each trace that dipped. \
             Recovery is the first nonnegative rated ordinal after a dip. Its median and maximum include \
             only recovered traces. Unresolved counts traces negative at the end of the stated horizon, \
             including relapses. A rounded zero difference with little exposure is inconclusive.\n\n\
             | direction | window | horizon | series | entry-changes | observed | zero-game | dipped/observed | median depth | max depth | recovered | median recovery ordinal | max recovery ordinal | unresolved | snakes | versions | elevated seats |\n\
             |---|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
        );
        let mut written = false;
        for label in DIRECTIONS {
            for window in [Window::Complete, Window::Interrupted, Window::Censored] {
                let traces: Vec<&Trace> = self
                    .all_traces()
                    .filter(|t| t.primary() && t.label() == label && t.window() == Some(window))
                    .collect();
                if traces.is_empty() {
                    continue;
                }
                written = true;
                let observed = traces.iter().filter(|t| !t.points.is_empty()).count();
                let zero_game = traces.len() - observed;
                let snakes: BTreeSet<Uuid> = traces.iter().map(|t| t.snake).collect();
                let versions: BTreeSet<Uuid> = traces.iter().map(|t| t.version).collect();
                let elevated: u64 = traces.iter().map(|t| t.elevated).sum();
                for (horizon, limit) in HORIZONS {
                    for (name, value) in DIP_SERIES {
                        let mut depths = Vec::new();
                        let mut recoveries = Vec::new();
                        let mut unresolved = 0;
                        for t in &traces {
                            let d = dip(t.points_through(limit), |p| value(t, p));
                            if let Some(depth) = d.max_deficit {
                                depths.push(depth);
                            }
                            if let Some(ordinal) = d.first_recovery {
                                recoveries.push(ordinal as f64);
                            }
                            unresolved += usize::from(d.negative_at_last);
                        }
                        let incidence = if observed == 0 {
                            "N/A".into()
                        } else {
                            format!("{}/{observed}", depths.len())
                        };
                        let max_depth = depths.iter().copied().reduce(f64::max);
                        let max_recovery = recoveries.iter().copied().reduce(f64::max);
                        writeln!(
                            out,
                            "|{label}|{}|{horizon}|{name}|{}|{observed}|{zero_game}|{incidence}|{}|{}|{}|{}|{}|{unresolved}|{}|{}|{elevated}|",
                            window.label(),
                            traces.len(),
                            num(median(depths)),
                            num(max_depth),
                            recoveries.len(),
                            num(median(recoveries)),
                            num(max_recovery),
                            snakes.len(),
                            versions.len()
                        )?;
                    }
                }
            }
        }
        if !written {
            out.push_str("|—|—|—|—|0|0|0|N/A|N/A|N/A|0|N/A|N/A|0|0|0|0|\n");
        }
        writeln!(
            out,
            "\nReplay-wide elevated multiplayer seat total: {} including cold and skipped traces.",
            self.replay_elevated
        )?;
        Ok(())
    }

    fn render_traces(&self, out: &mut String) -> cja::Result<()> {
        out.push_str("\n## Per-trace paired trajectories\n\n");
        out.push_str(
            "Ordinal zero is the pre-change baseline; each row is one game in replay order. τ is the actual \
             simulated candidate dynamics factor for that multiplayer game (— for singletons, which consume \
             rated ordinals without multiplayer exposure). S = μ−3σ, own-start changes are per arm, \
             G = S_candidate−S_B and G0 is the inherited pre-change gap. Rated ordinal 25 and the last \
             point are marked explicitly.\n",
        );
        if self.scopes.values().all(|s| s.traces.is_empty()) {
            out.push_str("\nNo in-lifetime version changes to observe.\n");
            return Ok(());
        }
        for ((board, season), data) in &self.scopes {
            if data.traces.is_empty() {
                writeln!(
                    out,
                    "\n### board {board} · season {season} — 0 entry-changes, no traces\n"
                )?;
                continue;
            }
            writeln!(
                out,
                "\n### board {board} · season {season} — {} entry-changes\n",
                data.traces.len()
            )?;
            for t in &data.traces {
                write_trace(out, t)?;
            }
        }
        Ok(())
    }

    fn render_daily(&self, out: &mut String) -> cja::Result<()> {
        out.push_str("\n## Daily rank movement — simulated raw μ−3σ ranks\n\n");
        writeln!(
            out,
            "Simulated raw μ−3σ ranks over all qualifiers ({}+ games by ordinal, including singletons and \
             inactive qualifiers), not public standings: arena #442 smooths with a seven-day per-game mean \
             and hides paused registrations during live seasons, and applying today's pause filter \
             retrospectively would bias the common field. Both arms' ranks use the two days' common \
             eligible IDs, intersected before either date is ranked (descending score, ascending UUID \
             tiebreak). Arrivals and exits are reported separately from movement. Activation eligibility \
             uses current registration-history estimates; removed registrations and past re-enables are \
             unknowable. UTC snapshots carry across idle days and include the final observed day, possibly \
             partial. Mean difference is the per-entry candidate minus B absolute rank displacement \
             averaged over the common field. An empty intersection gives N/A.\n",
            crate::models::leaderboard::MIN_GAMES_FOR_RANKING
        )?;
        for ((board, season), data) in &self.scopes {
            if data.days.is_empty() {
                writeln!(
                    out,
                    "\n### board {board} · season {season} — no daily comparison (first close is the \
                     baseline or no closes)\n"
                )?;
                continue;
            }
            writeln!(
                out,
                "\n### board {board} · season {season} — {} comparison days\n\n\
                 | day | common | arrivals | exits | B moved | B absolute sum | B mean | B max | candidate moved | candidate absolute sum | candidate mean | candidate max | mean difference | partial |\n\
                 |---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|",
                data.days.len()
            )?;
            let mut totals = [ArmMove::default(); 2];
            let mut diff_sum = 0.;
            let mut common_days = 0;
            for row in &data.days {
                for (a, arm) in row.arms.iter().enumerate() {
                    totals[a].moved += arm.moved;
                    totals[a].sum += arm.sum;
                    totals[a].max = totals[a].max.max(arm.max);
                }
                diff_sum += row.diff_sum;
                common_days += row.common;
                let empty = row.common == 0;
                writeln!(
                    out,
                    "|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|",
                    row.day,
                    row.common,
                    row.arrivals,
                    row.exits,
                    row.arms[0].moved,
                    num((!empty).then(|| row.arms[0].sum)),
                    num((!empty).then(|| row.arms[0].sum / row.common as f64)),
                    num((!empty).then(|| row.arms[0].max)),
                    row.arms[1].moved,
                    num((!empty).then(|| row.arms[1].sum)),
                    num((!empty).then(|| row.arms[1].sum / row.common as f64)),
                    num((!empty).then(|| row.arms[1].max)),
                    num((!empty).then(|| row.diff_sum / row.common as f64)),
                    if row.partial { "yes" } else { "no" }
                )?;
            }
            writeln!(
                out,
                "\nSeason totals (common-entry-day weighted): B {} moved, Σ|Δrank| {} (weighted mean {}), \
                 max {}; candidate {} moved, Σ|Δrank| {} (weighted mean {}), max {}; weighted mean \
                 difference {}.",
                totals[0].moved,
                num((common_days > 0).then(|| totals[0].sum)),
                num((common_days > 0).then(|| totals[0].sum / common_days as f64)),
                num((common_days > 0).then(|| totals[0].max)),
                totals[1].moved,
                num((common_days > 0).then(|| totals[1].sum)),
                num((common_days > 0).then(|| totals[1].sum / common_days as f64)),
                num((common_days > 0).then(|| totals[1].max)),
                num((common_days > 0).then(|| diff_sum / common_days as f64))
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn trace(&self, entry: Uuid, version: Uuid) -> Option<&Trace> {
        self.active
            .values()
            .chain(self.pending.iter())
            .chain(self.all_traces())
            .find(|t| t.entry == entry && t.version == version)
    }

    #[cfg(test)]
    pub(super) fn replay_elevated(&self) -> u64 {
        self.replay_elevated
    }
}

fn write_trace(out: &mut String, t: &Trace) -> cja::Result<()> {
    let g0 = t.g0();
    let label = t.label();
    let window_text = match t.window() {
        Some(w) => format!("window {}", w.label()),
        None => "no new activation".into(),
    };
    let kind: String = if t.accepted {
        if t.prior_multiplayer {
            "accepted (warm)".into()
        } else {
            "accepted (cold start, no prior multiplayer)".into()
        }
    } else {
        "skipped (no new activation; cooldown or eligibility)".into()
    };
    let mut follow = format!("follow-up ends at {}", t.termination.label());
    if t.points.is_empty() {
        follow.push_str(" · zero observations");
    }
    writeln!(
        out,
        "\n#### entry {} · snake {} · version {}\n\n{} · {} · {} · direction {} · start ordinal {} · \
         start B ({:.12},{:.12}) · start candidate ({:.12},{:.12}) · inherited G0 {:.12} · elevated \
         multiplayer seats {} · held-out focal pairs {}.\n",
        t.entry,
        t.snake,
        t.version,
        kind,
        window_text,
        follow,
        label,
        t.start_ordinal,
        t.start_b.0,
        t.start_b.1,
        t.start_c.0,
        t.start_c.1,
        g0,
        t.elevated,
        t.focal.pairs()
    )?;
    out.push_str(
        "\n| rated ordinal | local rated | mp | τ candidate | μ B | S B | μ candidate | S candidate | \
         ΔS B | ΔS candidate | G | G−G0 |\n\
         |---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    let row = |ordinal: i64,
               local: i64,
               mp: u64,
               tau: Option<f64>,
               b: Rating,
               c: Rating,
               mark: &str| {
        let (s_b, s_c) = (score(b), score(c));
        format!(
            "|{ordinal}{mark}|{local}|{mp}|{}|{:.12}|{:.12}|{:.12}|{:.12}|{:.12}|{:.12}|{:.12}|{:.12}|\n",
            tau.map_or_else(|| "—".into(), |t| format!("{t:.12}")),
            b.0,
            s_b,
            c.0,
            s_c,
            s_b - score(t.start_b),
            s_c - score(t.start_c),
            s_c - s_b,
            s_c - s_b - g0
        )
    };
    write!(
        out,
        "{}",
        row(t.start_ordinal, 0, 0, None, t.start_b, t.start_c, "")
    )?;
    let last = t.points.len().saturating_sub(1);
    for (i, p) in t.points.iter().enumerate() {
        let mark = if p.local_rated == CANDIDATE.0 {
            " (window end)"
        } else if i == last {
            " (last)"
        } else {
            ""
        };
        write!(
            out,
            "{}",
            row(p.ordinal, p.local_rated, p.mp, p.tau, p.b, p.c, mark)
        )?;
    }
    for (name, value) in DIP_SERIES {
        write!(out, "\n- {name}:")?;
        for (scope, limit) in HORIZONS {
            let points = t.points_through(limit);
            let d = dip(points, |p| value(t, p));
            if points.is_empty() {
                write!(out, " {scope}: no data.")?;
            } else if d.first_negative.is_none() {
                write!(out, " {scope}: never dipped.")?;
            } else {
                write!(
                    out,
                    " {scope}: first <0 at {}, max deficit {} (ordinal {}), first recovery {}, \
                     negative at last {}.",
                    d.first_negative.unwrap(),
                    num(d.max_deficit),
                    d.max_deficit_at
                        .map_or_else(|| "N/A".into(), |o| o.to_string()),
                    num(d.first_recovery.map(|r| r as f64)),
                    if d.negative_at_last { "yes" } else { "no" }
                )?;
            }
        }
        writeln!(out)?;
    }
    if matches!(label, "Improver" | "Regressor")
        && let Some(p) = t.points_through(CANDIDATE.0 as usize).last()
    {
        writeln!(
            out,
            "\n- window end (local rated {}): Δμ B {:.12}, ΔS B {:.12}, Δμ candidate {:.12}, ΔS \
             candidate {:.12} — increased uncertainty can outweigh a mean gain.",
            p.local_rated,
            p.b.0 - t.start_b.0,
            score(p.b) - score(t.start_b),
            p.c.0 - t.start_c.0,
            score(p.c) - score(t.start_c)
        )?;
    }
    Ok(())
}

fn movement(
    day: NaiveDate,
    prev: &BTreeMap<Uuid, [f64; 2]>,
    today: &BTreeMap<Uuid, [f64; 2]>,
    partial: bool,
) -> DayRow {
    // Intersect the two days' eligible IDs before ranking either one.
    let common: Vec<Uuid> = prev
        .keys()
        .filter(|id| today.contains_key(id))
        .copied()
        .collect();
    let mut row = DayRow {
        day,
        common: common.len(),
        arrivals: today.len() - common.len(),
        exits: prev.len() - common.len(),
        arms: [ArmMove::default(); 2],
        diff_sum: 0.,
        partial,
    };
    let mut displacements: [BTreeMap<Uuid, usize>; 2] = [BTreeMap::new(), BTreeMap::new()];
    for arm in 0..2 {
        let mut yesterday: Vec<&Uuid> = common.iter().collect();
        yesterday.sort_by(|&a, &b| prev[b][arm].total_cmp(&prev[a][arm]).then_with(|| a.cmp(b)));
        let ranks: BTreeMap<Uuid, usize> = yesterday
            .iter()
            .enumerate()
            .map(|(i, &id)| (*id, i))
            .collect();
        let mut todays: Vec<&Uuid> = common.iter().collect();
        todays.sort_by(|&a, &b| {
            today[b][arm]
                .total_cmp(&today[a][arm])
                .then_with(|| a.cmp(b))
        });
        for (rank, &id) in todays.iter().enumerate() {
            displacements[arm].insert(*id, rank.abs_diff(ranks[id]));
        }
    }
    for (id, b) in &displacements[0] {
        let candidate = displacements[1].get(id).copied().unwrap_or_default();
        if *b > 0 {
            row.arms[0].moved += 1;
        }
        row.arms[0].sum += *b as f64;
        row.arms[0].max = row.arms[0].max.max(*b as f64);
        if candidate > 0 {
            row.arms[1].moved += 1;
        }
        row.arms[1].sum += candidate as f64;
        row.arms[1].max = row.arms[1].max.max(candidate as f64);
        row.diff_sum += candidate as f64 - *b as f64;
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(k: i64, mp: u64, s_b: f64, s_c: f64) -> Point {
        Point {
            ordinal: k,
            local_rated: k,
            mp,
            tau: Some(0.03),
            b: (s_b, 0.),
            c: (s_c, 0.),
            game: Uuid::nil(),
        }
    }

    fn trace(start_b: f64, start_c: f64, points: Vec<Point>) -> Trace {
        Trace {
            entry: Uuid::nil(),
            board: Uuid::nil(),
            snake: Uuid::nil(),
            version: Uuid::nil(),
            start_ordinal: 0,
            start_b: (start_b, 0.),
            start_c: (start_c, 0.),
            accepted: true,
            prior_multiplayer: true,
            mp: points.iter().map(|p| p.mp).max().unwrap_or(0),
            residual: 0.,
            elevated: 0,
            points,
            focal: FocalPair::default(),
            focal_checkpoints: Vec::new(),
            termination: Termination::SeasonEnd,
        }
    }

    /// B fixed at 30, candidate starting at 31, dipping to 29 at rated 3,
    /// recovering to 30 at 4 and 31 at 7, flat through 25. The first
    /// checkpoint at 25 games alone shows zero change and would hide the
    /// dip that begins and recovers entirely before game 25.
    fn synthetic() -> Trace {
        let points = (1..=25)
            .map(|k| {
                let s = match k {
                    1..=2 => 31.,
                    3 => 29.,
                    4..=6 => 30.,
                    _ => 31.,
                };
                point(k, k as u64, 30., s)
            })
            .collect();
        trace(30., 31., points)
    }

    #[test]
    fn dip_statistics() {
        let t = synthetic();
        let raw = dip(&t.points, |p| t.raw(p));
        assert_eq!(
            (
                raw.first_negative,
                raw.max_deficit,
                raw.max_deficit_at,
                raw.first_recovery,
                raw.negative_at_last
            ),
            (Some(3), Some(1.), Some(3), Some(4), false)
        );
        let own = dip(&t.points, |p| t.own(p));
        assert_eq!(
            (own.first_negative, own.max_deficit, own.first_recovery),
            (Some(3), Some(2.), Some(7))
        );
        let adjusted = dip(&t.points, |p| t.adjusted(p));
        assert_eq!(
            (
                adjusted.first_negative,
                adjusted.max_deficit,
                adjusted.first_recovery
            ),
            (Some(3), Some(2.), Some(7))
        );
        // Checkpoint-only aggregation at game 25 shows zero change.
        let last = t.points.last().unwrap();
        assert_eq!((t.own(last), t.adjusted(last)), (0., 0.));
        // Relapse: recovery at 7 followed by a negative last observation.
        let mut relapse = synthetic();
        relapse.points.push(point(26, 26, 30., 29.));
        let points = &relapse.points;
        let d = dip(points, |p| relapse.adjusted(p));
        assert!(d.first_recovery.is_some() && d.negative_at_last);
        // Inherited negative gap: raw G dips from ordinal 1 while the
        // adjusted change never does.
        let inherited = trace(
            30.,
            29.,
            (1..=25).map(|k| point(k, k as u64, 30., 29.)).collect(),
        );
        let points = &inherited.points;
        let raw = dip(points, |p| inherited.raw(p));
        assert_eq!(raw.first_negative, Some(1));
        let adjusted = dip(points, |p| inherited.adjusted(p));
        assert_eq!(adjusted.first_negative, None);
    }

    #[test]
    fn focal_coverage_requires_both_cohorts() -> cja::Result<()> {
        let mut analysis = Analysis::new()?;
        let mut text = String::new();
        analysis.render_focal(&mut text)?;
        assert_eq!(text.matches("Thin coverage").count(), 2);
        assert!(text.contains("|Improver|26–50|0|N/A|N/A|N/A|N/A|N/A|N/A|"));

        let scope = (Uuid::nil(), Uuid::nil());
        for completed in [0, 9, 10] {
            let traces = &mut analysis.scopes.entry(scope).or_default().traces;
            traces.clear();
            for i in 0..10 {
                let mut t = synthetic();
                t.snake = Uuid::from_u128(i);
                t.version = Uuid::from_u128(100 + i);
                t.residual = 1.;
                t.mp = if i < completed { 200 } else { 50 };
                for checkpoint in FOCAL_CHECKS.into_iter().filter(|&k| k <= t.mp) {
                    let metric = Mean {
                        n: checkpoint - 25,
                        sum: 0.,
                    };
                    let arm = FocalArm {
                        accuracy: metric,
                        loss: metric,
                    };
                    t.focal = FocalPair {
                        b: arm,
                        candidate: arm,
                    };
                    t.focal_checkpoints.push((checkpoint, t.focal));
                }
                traces.push(t);
            }
            text.clear();
            analysis.render_focal(&mut text)?;
            assert!(text.contains("|Improver|26–50|250|"));
            assert!(!text.contains("Thin coverage for multiplayer 50"));
            assert_eq!(text.contains("Thin coverage for Improvers"), completed < 10);
            if completed == 0 {
                assert!(text.contains("|Improver|26–200|0|N/A|N/A|N/A|N/A|N/A|N/A|"));
            }
        }
        // Ten traces alone cannot substitute for ten distinct snakes or versions.
        for duplicate_snake in [true, false] {
            let traces = &mut analysis.scopes.get_mut(&scope).unwrap().traces;
            traces[0].snake = Uuid::from_u128(if duplicate_snake { 1 } else { 0 });
            traces[0].version = Uuid::from_u128(if duplicate_snake { 100 } else { 101 });
            text.clear();
            analysis.render_focal(&mut text)?;
            assert_eq!(text.matches("Thin coverage").count(), 2);
        }
        Ok(())
    }

    #[test]
    fn summary_separates_window_and_follow_up_recoveries() -> cja::Result<()> {
        let late = trace(
            30.,
            31.,
            (1..=100)
                .map(|k| {
                    let score = if (26..100).contains(&k) { 29. } else { 31. };
                    point(k, k as u64, 30., score)
                })
                .collect(),
        );
        let mut analysis = Analysis::new()?;
        analysis.pending = vec![synthetic(), late, trace(30., 31., vec![])];
        analysis.finish(Uuid::nil(), Uuid::nil());
        let mut text = String::new();
        analysis.render_summaries(&mut text)?;
        let table: Vec<_> = text
            .lines()
            .skip_while(|l| !l.starts_with('|'))
            .take_while(|l| l.starts_with('|'))
            .collect();
        assert_eq!(table.len(), 2 + 2 * 2 * 3);
        assert!(table.iter().all(|row| row.matches('|').count() == 18));
        for (series, early) in [
            ("raw gap G", 4.),
            ("own ΔS candidate", 7.),
            ("adjusted G−G0", 7.),
        ] {
            for (horizon, incidence, recovered, median, max) in [
                ("through rated 25", "1/2", "1", early, early),
                ("full follow-up", "2/2", "2", (early + 100.) / 2., 100.),
            ] {
                let prefix = format!("|Neutral|complete|{horizon}|{series}|");
                let row = table.iter().find(|r| r.starts_with(&prefix)).unwrap();
                let cells: Vec<_> = row.split('|').collect();
                assert_eq!((cells[8], cells[11]), (incidence, recovered));
                assert_eq!(cells[12], format!("{median:.12}"));
                assert_eq!(cells[13], format!("{max:.12}"));
            }
        }
        assert!(text.contains(
            "|Unclassified|censored|full follow-up|raw gap G|1|0|1|N/A|N/A|N/A|0|N/A|N/A|0|"
        ));
        Ok(())
    }

    #[test]
    fn skipped_changes_without_games_show_why_follow_up_ended() -> cja::Result<()> {
        use super::super::tests::entry;
        let mut analysis = Analysis::new()?;
        let board = Uuid::from_u128(90);
        let id = Uuid::from_u128(1);
        let state = entry(id, 10);
        for version in [2, 3] {
            analysis.change(Uuid::from_u128(version), id, board, &state, false)?;
        }
        analysis.finish(Uuid::from_u128(91), board);
        let mut text = String::new();
        analysis.render_traces(&mut text)?;
        let mut lines = text.lines().filter(|line| line.starts_with("skipped"));
        assert!(
            lines
                .next()
                .unwrap()
                .contains("follow-up ends at replacement by a later change · zero observations")
        );
        assert!(
            lines
                .next()
                .unwrap()
                .contains("follow-up ends at end of data (season finished) · zero observations")
        );
        Ok(())
    }

    #[test]
    fn window_and_label_classification() {
        // Interruption at rated 24: replaced before 25 rated games.
        let points: Vec<_> = (1..=24).map(|k| point(k, k as u64, 30., 31.)).collect();
        let mut interrupted = trace(30., 31., points);
        interrupted.termination = Termination::NextChange;
        assert_eq!(interrupted.window(), Some(Window::Interrupted));
        // Censoring at 0: history ends with no post-change games.
        let censored = trace(30., 31., Vec::new());
        assert_eq!(censored.window(), Some(Window::Censored));
        // Completion exactly at 25 rated games.
        let complete = synthetic();
        assert_eq!(complete.window(), Some(Window::Complete));
        // Skipped changes carry no window classification.
        let mut skipped = synthetic();
        skipped.accepted = false;
        assert_eq!(skipped.window(), None);
        // Singleton games delay the 25-multiplayer label: 25 rated points
        // with only 20 multiplayer observations stay Unclassified.
        let mut delayed = synthetic();
        for (i, p) in delayed.points.iter_mut().enumerate() {
            if i >= 20 {
                p.mp = 20;
                p.tau = None;
            }
        }
        delayed.mp = 20;
        assert_eq!(delayed.label(), "Unclassified");
        delayed.mp = 25;
        delayed.residual = 0.5;
        assert_eq!(delayed.label(), "Improver");
        delayed.residual = -0.5;
        assert_eq!(delayed.label(), "Regressor");
        delayed.residual = 0.;
        assert_eq!(delayed.label(), "Neutral");
    }

    fn scores(map: &[(u128, [f64; 2])]) -> BTreeMap<Uuid, [f64; 2]> {
        map.iter()
            .map(|&(id, s)| (Uuid::from_u128(id), s))
            .collect()
    }

    #[test]
    fn daily_movement_arrivals_and_swaps() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        let d2 = d1.succ_opt().unwrap();
        // Two unchanged qualifiers; a newly eligible leader enters above both.
        let before = scores(&[(1, [10., 10.]), (2, [9., 9.])]);
        let after = scores(&[(3, [50., 50.]), (1, [10., 10.]), (2, [9., 9.])]);
        let row = movement(d2, &before, &after, false);
        assert_eq!((row.common, row.arrivals, row.exits), (2, 1, 0));
        // The leader is an arrival, not movement for the unchanged pair.
        assert_eq!(
            (row.arms[0].moved, row.arms[0].sum, row.arms[1].moved),
            (0, 0., 0)
        );
        // Candidate-only swap: two moved, absolute sum two, B unchanged.
        let swapped = scores(&[(1, [10., 9.]), (2, [9., 10.])]);
        let row = movement(d2, &before, &swapped, false);
        assert_eq!((row.arms[0].moved, row.arms[0].sum), (0, 0.));
        assert_eq!((row.arms[1].moved, row.arms[1].sum), (2, 2.));
        assert_eq!(row.diff_sum, 2.);
        // Ties break by ascending UUID within an arm.
        let tied = scores(&[(1, [9., 9.]), (2, [9., 9.])]);
        let row = movement(d2, &before, &tied, false);
        assert_eq!((row.arms[0].moved, row.arms[0].sum), (0, 0.));
        let untied = scores(&[(1, [8., 8.]), (2, [10., 10.])]);
        let row = movement(d2, &tied, &untied, false);
        assert_eq!((row.arms[0].moved, row.arms[0].sum), (2, 2.));
        // Empty overlap: exits and arrivals with no common field.
        let empty = scores(&[(4, [1., 1.])]);
        let row = movement(d2, &before, &empty, false);
        assert_eq!((row.common, row.exits, row.arrivals), (0, 2, 1));
        assert_eq!(row.arms[0].sum, 0.);
        // Idle date: identical scores produce zero movement, not N/A.
        let row = movement(d2, &before, &before, false);
        assert_eq!(
            (row.common, row.arms[0].moved, row.arms[1].moved),
            (2, 0, 0)
        );
    }

    #[test]
    fn season_totals_weight_each_common_entry_day_equally() -> cja::Result<()> {
        let mut analysis = Analysis::new()?;
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let d3 = d2.succ_opt().unwrap();
        let before = scores(&[(1, [10., 10.]), (2, [9., 9.])]);
        let after = scores(&[(1, [10., 9.]), (2, [9., 10.]), (3, [50., 50.])]);
        let scope = analysis
            .scopes
            .entry((Uuid::nil(), Uuid::nil()))
            .or_default();
        scope.days = vec![
            movement(d2, &before, &after, false),
            movement(d3, &after, &after, true),
        ];

        // Only the candidate swaps two ranks. The new leader joins the
        // common field on day three, so the season mean is 2 / (2 + 3).
        let mut text = String::new();
        analysis.render_daily(&mut text)?;
        let totals = text
            .lines()
            .find(|l| l.starts_with("Season totals"))
            .unwrap();
        assert!(
            totals.contains("B 0 moved, Σ|Δrank| 0.000000000000 (weighted mean 0.000000000000)")
        );
        assert!(
            totals.contains(
                "candidate 2 moved, Σ|Δrank| 2.000000000000 (weighted mean 0.400000000000)"
            )
        );
        assert!(totals.contains("weighted mean difference 0.400000000000"));
        Ok(())
    }

    #[test]
    fn daily_close_sequencing_and_reset() -> cja::Result<()> {
        use super::super::tests::entry;
        let mut analysis = Analysis::new()?;
        let board = Uuid::from_u128(90);
        let season = Uuid::from_u128(91);
        let mut entries = BTreeMap::new();
        for i in 1..=3u128 {
            entries.insert(Uuid::from_u128(i), entry(Uuid::from_u128(i), 10));
        }
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        let d2 = d1.succ_opt().unwrap();
        // First close is the baseline.
        analysis.daily_close(d1, &entries, board, season, false)?;
        // Candidate scores stay at the initial sweep prior before any
        // multiplayer game, so only B moves here.
        for e in entries.values_mut() {
            e.ratings[1] = (30., 1.);
        }
        analysis.daily_close(d2, &entries, board, season, false)?;
        let scope = analysis.daily.get(&(board, season)).unwrap();
        assert_eq!(scope.days.len(), 1);
        assert_eq!(scope.days[0].common, 3);
        assert!(!scope.days[0].partial);
        // Reset at finish: the scope resolves and the next close restarts.
        analysis.finish(season, board);
        assert!(analysis.daily.is_empty());
        let resolved = analysis.scopes.get(&(board, season)).unwrap();
        assert_eq!(resolved.days.len(), 1);
        assert_eq!(resolved.traces.len(), 0);
        analysis.daily_close(d2, &entries, board, season, true)?;
        assert!(analysis.daily[&(board, season)].days.is_empty());
        Ok(())
    }

    #[test]
    fn focal_accuracy_per_seat() {
        // Strong winner and two equal tied losers: the tied pair earns half
        // credit and per-seat incident accuracy differs from the pooled one.
        let seats = [(40., 2., 1, 0.01), (25., 2., 3, 0.01), (25., 2., 3, 0.01)];
        let focal = metrics::focal(&seats).unwrap();
        let (global, incident) = metrics::predict(&seats).unwrap();
        for (i, f) in focal.iter().enumerate() {
            assert_eq!((f.accuracy.n, f.loss.n), (2, 2));
            assert_eq!(f.loss.sum, incident[i].sum);
        }
        assert_eq!(focal[0].accuracy.value(), Some(1.));
        assert_eq!(focal[1].accuracy.value(), Some(0.75));
        assert_eq!(focal[2].accuracy.value(), Some(0.75));
        assert_ne!(focal[1].accuracy.value(), global.accuracy.value());
        // Predicted tie: equal ratings give p = 0.5 → half credit.
        let tied = [(25., 2., 1, 0.01), (25., 2., 2, 0.01)];
        let focal = metrics::focal(&tied).unwrap();
        assert_eq!(focal[0].accuracy.value(), Some(0.5));
        assert_eq!(focal[1].accuracy.value(), Some(0.5));
        // Placement tie: y = 0.5 → half credit regardless of p.
        let placement = [(30., 2., 2, 0.01), (25., 2., 2, 0.01)];
        let focal = metrics::focal(&placement).unwrap();
        assert_eq!(focal[0].accuracy.value(), Some(0.5));
        assert_eq!(focal[1].accuracy.value(), Some(0.5));
    }

    #[test]
    fn focal_permuted_rosters_match_by_id() {
        // Unequal μ and placements (1, 3, 3): every seat has two incident
        // pairs, the tied pair earns half credit, and results are by seat
        // ID rather than roster position.
        let seats: [(u128, f64, f64, i32); 3] = [(1, 40., 2., 1), (2, 25., 2., 3), (3, 25., 2., 3)];
        let mut results: BTreeMap<u128, (f64, f64, u64)> = BTreeMap::new();
        for order in [[0usize, 1, 2], [2, 0, 1], [1, 2, 0]] {
            let input: Vec<Input> = order
                .iter()
                .map(|&i| (seats[i].1, seats[i].2, seats[i].3, 0.01))
                .collect();
            let focal = metrics::focal(&input).unwrap();
            let (_, incident) = metrics::predict(&input).unwrap();
            for (pos, &i) in order.iter().enumerate() {
                let seat = &focal[pos];
                assert_eq!((seat.accuracy.n, seat.loss.n), (2, 2));
                assert_eq!(seat.loss.sum, incident[pos].sum);
                let entry = results.entry(seats[i].0).or_insert((
                    seat.accuracy.sum,
                    seat.loss.sum,
                    seat.accuracy.n,
                ));
                assert_eq!(entry.0, seat.accuracy.sum);
                // Roster order changes the pair summation order, so losses
                // match by ID within tolerance, not bit-exactly.
                assert!((entry.1 - seat.loss.sum).abs() < 1e-12);
                assert_eq!(entry.2, 2);
            }
        }
        assert_eq!(results.len(), 3);
        // The winner predicts both pairs; each tied loser gets one correct
        // pair against the winner plus half credit for the tied pair.
        assert_eq!(results[&1].0, 2.);
        assert_eq!(results[&2].0, 1.5);
        assert_eq!(results[&3].0, 1.5);
    }
}
