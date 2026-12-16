use super::*;
use arena::rating_math::{boost_grid, inflate, outer, ranked, rating_config, step};
use skillratings::weng_lin::{WengLinRating, expected_score};
use std::fmt::Write;

type Rating = (f64, f64);
const CHECKS: [usize; 4] = [25, 50, 100, 200];
struct Sample {
    version: Uuid,
    snake: Uuid,
    before: Vec<Rating>,
    loss: Vec<Mean>,
    games: usize,
    residual: f64,
}
impl Sample {
    fn direction(&self) -> &'static str {
        direction(self.residual)
    }
}
pub(super) fn direction(residual: f64) -> &'static str {
    if residual > 1e-12 {
        "Improver"
    } else if residual < -1e-12 {
        "Regressor"
    } else {
        "Neutral"
    }
}
#[derive(Default)]
pub(super) struct State {
    ratings: Vec<Rating>,
    activated: Option<i64>,
    current: Option<Sample>,
    prior: bool,
    skipped: u64,
    cold: u64,
    censored: [u64; 5],
}
impl State {
    pub(super) fn prior(&self) -> bool {
        self.prior
    }
    /// Candidate-grid rating: initial prior before the first multiplayer game,
    /// an error once initialized slots are missing.
    pub(super) fn rating(&self, index: usize) -> cja::Result<Rating> {
        if !self.prior {
            Ok((25., 8.333))
        } else {
            self.ratings
                .get(index)
                .copied()
                .ok_or_else(|| eyre!("uninitialized sweep rating slot {index}"))
        }
    }
    /// Shared grid-arm input construction: the sweep loop and the boost
    /// analysis build identical (μ, σ, placement, τ) rows from this method.
    pub(super) fn grid_input(
        &self,
        index: usize,
        (window, peak): (i64, f64),
        ordinal: i64,
        placement: i32,
    ) -> cja::Result<Input> {
        let (mu, sigma) = self.rating(index)?;
        let end = match self.activated {
            None => 0,
            Some(start) => start
                .checked_add(window)
                .ok_or_else(|| eyre!("boost overflow"))?,
        };
        Ok((mu, sigma, placement, step(ordinal, end, peak)))
    }
    fn close(&mut self) {
        if let Some(x) = self.current.take() {
            self.censored[if x.games == 0 {
                0
            } else {
                1 + CHECKS.partition_point(|&n| n <= x.games)
            }] += 1;
        }
    }
    pub(super) fn change(
        &mut self,
        version: Uuid,
        snake: Uuid,
        ordinal: i64,
        ratings: [Rating; 3],
        accepted: bool,
    ) {
        self.close();
        if !accepted {
            self.skipped += 1;
            return;
        }
        self.activated = Some(ordinal);
        if !self.prior {
            self.cold += 1;
            return;
        }
        let mut before = ratings[..2].to_vec();
        before.extend_from_slice(&self.ratings);
        self.current = Some(Sample {
            version,
            snake,
            loss: vec![Mean::default(); before.len()],
            before,
            games: 0,
            residual: 0.,
        });
    }
}
#[derive(Default, Clone)]
struct Sums {
    mu: f64,
    score: f64,
    loss: Mean,
}
#[derive(Default)]
struct Group {
    snakes: BTreeSet<Uuid>,
    versions: BTreeSet<Uuid>,
    samples: u64,
    arms: Vec<Sums>,
}
#[derive(Default)]
pub(super) struct Totals {
    groups: BTreeMap<(&'static str, usize), Group>,
    grid: Vec<(i64, f64)>,
    skipped: u64,
    cold: u64,
    censored: [u64; 5],
    snakes: BTreeSet<Uuid>,
    versions: BTreeSet<Uuid>,
}
pub(super) fn residual(frozen: Rating, i: usize, b: &[Input]) -> f64 {
    let rating = |(rating, s)| WengLinRating {
        rating,
        uncertainty: inflate(s, PUBLIC_DYNAMICS_FACTOR),
    };
    b.iter()
        .enumerate()
        .filter(|&(j, _)| j != i)
        .map(|(_, &(m, s, r, _))| {
            let actual = match b[i].2.cmp(&r) {
                std::cmp::Ordering::Less => 1.,
                std::cmp::Ordering::Equal => 0.5,
                std::cmp::Ordering::Greater => 0.,
            };
            actual - expected_score(&rating(frozen), &rating((m, s)), &rating_config()).0
        })
        .sum()
}
impl Totals {
    pub(super) fn finish(&mut self, s: &mut State) {
        s.close();
        self.skipped += s.skipped;
        self.cold += s.cold;
        for (a, b) in self.censored.iter_mut().zip(s.censored) {
            *a += b
        }
    }
    pub(super) fn game(
        &mut self,
        s: &mut Season,
        rows: &[SeatRow],
        a: &[Input],
        b: &[Input],
    ) -> cja::Result<()> {
        if self.grid.is_empty() {
            self.grid = boost_grid()
        }
        let mut late = false;
        for (i, r) in rows.iter().enumerate() {
            let state = &mut s
                .entries
                .get_mut(&r.leaderboard_entry_id)
                .ok_or_else(|| eyre!("unknown sweep entry {}", r.leaderboard_entry_id))?
                .sweep;
            if !state.prior {
                state.ratings = vec![(25., 8.333); self.grid.len()];
                state.prior = true
            }
            if let Some(x) = &mut state.current {
                x.games += 1;
                if x.games <= 25 {
                    x.residual += residual(x.before[1], i, b);
                    ensure!(x.residual.is_finite(), "invalid placement residual")
                } else {
                    late = true
                }
                if x.games == 50 {
                    self.snakes.insert(x.snake);
                    self.versions.insert(x.version);
                }
                if CHECKS.contains(&x.games) {
                    let group = self.groups.entry((x.direction(), x.games)).or_default();
                    group.samples += 1;
                    group.snakes.insert(x.snake);
                    group.versions.insert(x.version);
                    group.arms.resize(x.before.len(), Sums::default());
                }
            }
        }
        let mut inputs = Vec::with_capacity(rows.len());
        for k in 0..self.grid.len() + 2 {
            let input = match k {
                0 => a,
                1 => b,
                _ => {
                    inputs.clear();
                    for r in rows {
                        let e = s.entries.get(&r.leaderboard_entry_id).ok_or_else(|| {
                            eyre!("unknown sweep entry {}", r.leaderboard_entry_id)
                        })?;
                        inputs.push(e.sweep.grid_input(
                            k - 2,
                            self.grid[k - 2],
                            e.ordinal,
                            r.placement,
                        )?);
                    }
                    &inputs
                }
            };
            let losses = if late { predict(input)?.1 } else { Vec::new() };
            let updates = rate_game(input);
            ensure!(updates.len() == rows.len(), "missing sweep updates");
            for (i, (r, u)) in rows.iter().zip(updates).enumerate() {
                ensure!(
                    u.rating.is_finite() && u.uncertainty.is_finite(),
                    "invalid sweep update"
                );
                let state = &mut s
                    .entries
                    .get_mut(&r.leaderboard_entry_id)
                    .ok_or_else(|| eyre!("unknown sweep entry {}", r.leaderboard_entry_id))?
                    .sweep;
                if k >= 2 {
                    state.ratings[k - 2] = (u.rating, u.uncertainty)
                }
                let Some(x) = &mut state.current else {
                    continue;
                };
                if x.games > 25 {
                    x.loss[k].sum += losses[i].sum;
                    x.loss[k].n += losses[i].n
                }
                if CHECKS.contains(&x.games) {
                    let arm = self
                        .groups
                        .get_mut(&(x.direction(), x.games))
                        .and_then(|group| group.arms.get_mut(k))
                        .ok_or_else(|| eyre!("missing sweep checkpoint arm {k}"))?;
                    let (m, sigma) = x.before[k];
                    arm.mu += u.rating - m;
                    arm.score += u.rating - m - 3. * (u.uncertainty - sigma);
                    arm.loss.sum += x.loss[k].sum;
                    arm.loss.n += x.loss[k].n;
                }
                if x.games == 200 && k == self.grid.len() + 1 {
                    state.current = None
                }
            }
        }
        Ok(())
    }
    fn supported(&self) -> Option<&Group> {
        self.groups.get(&("Improver", 200)).filter(|g| {
            self.snakes.len() >= 10
                && self.versions.len() >= 10
                && g.snakes.len() >= 10
                && g.versions.len() >= 10
                && g.arms.get(1).is_some_and(|b| b.loss.n > 0)
        })
    }
    pub(super) fn render(&self, (stored, active): (i64, i64)) -> cja::Result<String> {
        let mut out = format!(
            "\n## Counterfactual version sweep\n\nSnapshot including manual boosts — {stored} stored elevated rows, {active} unexpired entries. Sweep ignores stored τ and manual actions.\n\nSkipped {} · no prior multiplayer {} · censored at 0/1–24/25–49/50–99/100–199 games {:?}. At 50 games {} snakes and {} versions.\n\n",
            self.skipped,
            self.cold,
            self.censored,
            self.snakes.len(),
            self.versions.len()
        );
        out.push_str("Direction uses first 25 multiplayer placement residuals against frozen pre-change B and evolving opponents. Game 25 movement is in-sample (label window). Later cumulative movement overlaps classification. Positive movement favors improvers and negative favors regressors. Held-out natural log-loss uses sequential pre-game predictions from 26 through each checkpoint, lower is better. Each entry-change weighs equally for movement. Incident pairs weight loss and count both changed perspectives. Pairs are correlated, boards overlap, opponents are fixed and cohorts shrink at version changes. Outcome selection and opponent drift limit inference. Δ means arm minus B.\n\n");
        if let Some(group) = self.supported() {
            let losses: Vec<_> = group.arms[2..]
                .iter()
                .map(|a| {
                    a.loss
                        .value()
                        .ok_or_else(|| eyre!("missing held-out sweep loss"))
                })
                .collect::<cja::Result<_>>()?;
            out.push_str("Coverage screen passed. Improver 26–200 loss order before simulation budgets. Extend an eligible enabled edge leader once, then exclude residual edges.\n");
            for i in ranked(&self.grid, &losses)? {
                let policy = self.grid[i];
                writeln!(
                    out,
                    "- {:?} loss {} edge {}",
                    policy,
                    losses[i],
                    outer(&self.grid, policy)
                )?;
            }
        } else {
            out.push_str("Insufficient coverage for ranking. Use provisional split simulation.\n")
        }
        for label in ["Improver", "Regressor", "Neutral"] {
            for n in CHECKS {
                let Some(g) = self.groups.get(&(label, n)) else {
                    writeln!(out, "\n{label} {n} — 0 samples, N/A")?;
                    continue;
                };
                ensure!(
                    g.arms.len() == self.grid.len() + 2,
                    "incomplete sweep checkpoint"
                );
                let b = &g.arms[1];
                writeln!(
                    out,
                    "\n### {label} {n} — {} samples, {} snakes, {} versions, {} focal pairs\n\n\
                     |peak/window|μ movement|Δμ|μ−3σ movement|Δscore|−3Δσ|held-out loss|Δloss|\n\
                     |---|---|---|---|---|---|---|---|",
                    g.samples,
                    g.snakes.len(),
                    g.versions.len(),
                    b.loss.n
                )?;
                let count = g.samples as f64;
                for (k, a) in g.arms.iter().enumerate() {
                    let name = match k {
                        0 => "A".to_owned(),
                        1 => "B".to_owned(),
                        _ => {
                            let (w, p) = self.grid[k - 2];
                            format!("{p}/{w}")
                        }
                    };
                    let dm = (a.mu - b.mu) / count;
                    let ds = (a.score - b.score) / count;
                    let loss = match (a.loss.value(), b.loss.value()) {
                        (Some(x), Some(y)) => format!("{x:.12}|{:.12}", x - y),
                        _ => "N/A|N/A".into(),
                    };
                    writeln!(
                        out,
                        "|{name}|{:.7}|{dm:.7}|{:.7}|{ds:.7}|{:.7}|{loss}|",
                        a.mu / count,
                        a.score / count,
                        ds - dm
                    )?;
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
impl Totals {
    pub(super) fn assert_jump(&self) {
        let g = &self.groups[&("Improver", 50)];
        assert_eq!((g.samples, g.arms[1].loss.n), (1, 25));
        assert_eq!(self.groups[&("Improver", 25)].arms[1].loss.n, 0);
        for (arm, &policy) in g.arms[2..].iter().zip(&self.grid) {
            if policy == (50, 0.07) {
                assert!(arm.score < g.arms[1].score)
            }
            if policy.1 == 0. {
                assert_eq!(
                    (arm.score, arm.mu, arm.loss.sum),
                    (g.arms[1].score, g.arms[1].mu, g.arms[1].loss.sum)
                )
            }
        }
        assert!(self.supported().is_none());
    }
    /// Independent checkpoint values for a single-change replay. Sweep groups
    /// store A and B before the grid slots.
    pub(super) fn boost_checkpoint(&self, label: &'static str, games: usize) -> [(Mean, f64); 2] {
        let group = &self.groups[&(label, games)];
        assert_eq!(group.samples, 1);
        let candidate = self.grid.iter().position(|&p| p == (25, 0.03)).unwrap();
        [1, candidate + 2].map(|i| (group.arms[i].loss, group.arms[i].score))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frozen_placement() {
        let mut duel = [(40., 1., 1, 0.07), (25., 2., 2, 0.01)];
        for (rank, want) in [(1, 0.5), (2, 0.), (3, -0.5)] {
            duel[0].2 = rank;
            assert_eq!(residual((25., 2.), 0, &duel), want);
        }
        duel[1].0 = 30.;
        assert!(residual((25., 2.), 0, &duel) > -0.5);
        let c = (2. * rating_config().beta.powi(2) + 1. + 4. + 0.07_f64.powi(2) + 0.01_f64.powi(2))
            .sqrt();
        let loss = (1. + (10. / c).exp()).ln();
        let (_, incident) = predict(&duel).unwrap();
        for x in incident {
            assert_eq!(x.n, 1);
            assert!((x.sum - loss).abs() < 1e-12)
        }
    }
    #[test]
    fn tied_seats() {
        for ranks in [[1, 2, 2, 4], [2, 4, 1, 2]] {
            let input = ranks.map(|r| (25., 8.333, r, 0.01));
            let (p, incident) = predict(&input).unwrap();
            assert_eq!(p.ties, 1);
            let updates = rate_game(&input);
            for (i, r) in ranks.into_iter().enumerate() {
                assert_eq!(incident[i].n, 3);
                if r == 1 {
                    assert!(updates[i].rating > 25.)
                }
                if r == 2 {
                    assert!((updates[i].rating - 25.).abs() < 1e-10)
                }
            }
        }
    }
    #[test]
    fn censor_and_restart() {
        let mut state = State {
            prior: true,
            ..Default::default()
        };
        let change =
            |s: &mut State, n, ok| s.change(Uuid::nil(), Uuid::nil(), n, [(25., 2.); 3], ok);
        change(&mut state, 1, true);
        for n in [0, 24, 25, 50, 100] {
            state.current.as_mut().unwrap().games = n;
            change(&mut state, 2, false);
            assert!(state.current.is_none());
            assert_ne!(state.activated, Some(2));
            change(&mut state, 3, true);
            assert_eq!(state.activated, Some(3));
        }
        assert_eq!(state.censored, [1, 1, 1, 1, 1]);
        assert_eq!(state.skipped, 5);
    }
}

#[cfg(test)]
mod follow_up {
    use super::*;
    fn duel(season: &mut Season) -> [SeatRow; 2] {
        [1, 2].map(|placement| {
            let id = Uuid::from_u128(placement as u128);
            season.entries.insert(id, super::super::tests::entry(id, 0));
            SeatRow {
                season_id: id,
                public_apply_order: Some(1),
                created_at: Time::UNIX_EPOCH,
                leaderboard_game_id: id,
                game_id: id,
                leaderboard_game_result_id: id,
                leaderboard_entry_id: id,
                placement,
                public_tau: 0.15,
                rated_at: Time::UNIX_EPOCH,
            }
        })
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn singleton_consumes_ordinal_without_completing_checkpoint(
        pool: PgPool,
    ) -> cja::Result<()> {
        let mut tx = begin_snapshot(&pool).await?;
        let mut report = simulate(&mut tx, 1).await?;
        tx.rollback().await?;
        let mut season = Season::default();
        let rows = duel(&mut season);
        let id = rows[0].leaderboard_entry_id;
        report.game(&mut season, &rows)?;
        let e = season.entries.get_mut(&id).unwrap();
        e.sweep.change(id, id, e.ordinal, e.ratings, true);
        for _ in 0..49 {
            report.game(&mut season, &rows)?;
        }
        // Only the focal result survives deletion of the opponent.
        report.game(&mut season, &rows[..1])?;
        let e = &season.entries[&id];
        let sample = e.sweep.current.as_ref().unwrap();
        assert_eq!(e.ordinal, 51);
        assert_eq!(sample.games, 49);
        assert!(sample.loss.iter().all(|loss| loss.n == 24));
        assert_eq!(report.overall.cuts[0].predictions[1].loss.n, 50);
        assert_eq!(report.sweep.groups.len(), 1);
        assert!(report.sweep.groups.contains_key(&("Improver", 25)));
        report.game(&mut season, &rows)?;
        let group = &report.sweep.groups[&("Improver", 50)];
        assert_eq!((group.samples, group.arms[1].loss.n), (1, 25));
        Ok(())
    }

    #[test]
    fn sequential_cohort() -> cja::Result<()> {
        let mut season = Season::default();
        let mut totals = Totals::default();
        let rows = duel(&mut season);
        let a = [(25., 8.333, 1, 0.05), (25., 8.333, 2, 0.05)];
        let b = a.map(|(m, s, r, _)| (m, s, r, 0.01));
        for n in 0..=201 {
            for e in season.entries.values_mut() {
                if n == 1 {
                    e.sweep.change(e.snake, e.snake, e.ordinal, e.ratings, true)
                }
                e.ordinal += 1;
            }
            totals.game(&mut season, &rows, &a, &b)?;
            if n == 24 {
                assert!(totals.groups.is_empty())
            }
        }
        for label in ["Improver", "Regressor"] {
            for n in CHECKS {
                let g = &totals.groups[&(label, n)];
                assert_eq!(g.samples, 1);
                let loss = g.arms[1].loss;
                assert_eq!(loss.n, (n - 25) as u64);
                assert!((loss.sum - (n - 25) as f64 * std::f64::consts::LN_2).abs() < 1e-10);
                let post = rate_game(&b)[usize::from(label == "Regressor")];
                assert!(
                    (g.arms[1].score - (post.rating - 25. - 3. * (post.uncertainty - 8.333))).abs()
                        < 1e-12
                );
            }
        }
        assert!(season.entries.values().all(|e| e.sweep.current.is_none()));
        for i in 1..=10 {
            let id = Uuid::from_u128(i);
            totals.snakes.insert(id);
            totals.versions.insert(id);
        }
        assert!(totals.supported().is_none());
        assert!(
            totals
                .render((0, 0))?
                .contains("Use provisional split simulation")
        );
        for i in 1..=10 {
            let id = Uuid::from_u128(i);
            let g = totals.groups.get_mut(&("Improver", 200)).unwrap();
            g.snakes.insert(id);
            g.versions.insert(id);
            assert_eq!(totals.supported().is_some(), i == 10);
        }
        // Same peak and identical losses through 50. Only later predictions
        // distinguish these windows, before any exclusion of grid edges.
        let arm = |window| {
            2 + totals
                .grid
                .iter()
                .position(|&p| p == (window, 0.03))
                .unwrap()
        };
        let (short, long) = (arm(50), arm(100));
        let early = &totals.groups[&("Improver", 50)].arms;
        assert_eq!(early[short].loss.sum, early[long].loss.sum);
        let late = &mut totals.groups.get_mut(&("Improver", 200)).unwrap().arms;
        late[long].loss.sum = late[short].loss.sum - 1.;
        let before = totals.render((0, 0))?;
        assert!(
            before.find("- (100, 0.03) loss").unwrap() < before.find("- (50, 0.03) loss").unwrap()
        );
        totals.groups.get_mut(&("Improver", 25)).unwrap().arms[2].score += 100.;
        let after = totals.render((0, 0))?;
        assert_eq!(before.split("###").next(), after.split("###").next());
        assert_ne!(before, after);
        Ok(())
    }
}
