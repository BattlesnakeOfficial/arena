use super::{EntryState, Time};
use arena::rating_math::{inflate, rating_config};
use chrono::NaiveDate;
use color_eyre::eyre::ensure;
use skillratings::weng_lin::{WengLinRating, expected_score};
use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Stats {
    pub cuts: [Cut; 2],
    pub drift: Drift,
}
#[derive(Default)]
pub(super) struct Cut {
    pub predictions: [Prediction; 3],
    pub churn: [[Churn; 2]; 3],
    pub responses: BTreeMap<Uuid, Response>,
    pub seats: [u64; 2],
    pub boosted: [u64; 2],
    pub singletons: u64,
}
#[derive(Default, Copy, Clone)]
pub(super) struct Mean {
    pub sum: f64,
    pub n: u64,
}
impl Mean {
    fn add(&mut self, v: f64) {
        self.merge(Self { sum: v, n: 1 }, 1)
    }
    pub(super) fn merge(&mut self, other: Self, weight: u64) {
        self.sum += other.sum * weight as f64;
        self.n += other.n * weight
    }
    pub fn value(self) -> Option<f64> {
        (self.n > 0).then_some(self.sum / self.n as f64)
    }
}
pub(super) struct Focal {
    pub accuracy: Mean,
    pub loss: Mean,
}
#[derive(Default)]
pub(super) struct Drift {
    pub errors: [Mean; 4],
    pub max: [f64; 4],
    pub mismatches: u64,
}
impl Drift {
    pub fn record(&mut self, e: &EntryState) {
        self.mismatches += u64::from(e.ordinal != i64::from(e.played));
        let [(a, b), (c, d), _] = e.ratings;
        for (i, v) in [a, b, c, d].into_iter().enumerate() {
            let error = (v - e.live[i]).abs();
            self.errors[i].add(error);
            self.max[i] = self.max[i].max(error);
        }
    }
}
pub(super) type Input = (f64, f64, i32, f64);
#[derive(Default)]
pub(super) struct Prediction {
    pub loss: Mean,
    pub accuracy: Mean,
    pub ties: u64,
}
impl Prediction {
    pub fn merge(&mut self, p: &Self) {
        self.loss.merge(p.loss, 1);
        self.accuracy.merge(p.accuracy, 1);
        self.ties += p.ties
    }
}
fn pair_loss(p: f64, y: f64) -> f64 {
    let p = p.clamp(1e-15, 1. - 1e-15);
    -y * p.ln() - (1. - y) * (-p).ln_1p()
}
fn pair_accuracy(p: f64, y: f64) -> f64 {
    if p == 0.5 || y == 0.5 {
        0.5
    } else if (p > 0.5) == (y > 0.5) {
        1.
    } else {
        0.
    }
}
pub(super) fn predict(input: &[Input]) -> cja::Result<(Prediction, Vec<Mean>)> {
    predict_with(input, None)
}
/// Per-seat incident accuracy and natural log-loss for focal-pair analysis.
/// The seat's own pairs carry the same half-credit rules as the pooled loss.
pub(super) fn focal(input: &[Input]) -> cja::Result<Vec<Focal>> {
    let mut accuracy = vec![Mean::default(); input.len()];
    let (_, loss) = predict_with(input, Some(&mut accuracy))?;
    Ok(accuracy
        .into_iter()
        .zip(loss)
        .map(|(accuracy, loss)| Focal { accuracy, loss })
        .collect())
}
fn predict_with(
    input: &[Input],
    mut accuracy: Option<&mut [Mean]>,
) -> cja::Result<(Prediction, Vec<Mean>)> {
    let ratings: Vec<_> = input
        .iter()
        .map(|&(rating, s, _, t)| WengLinRating {
            rating,
            uncertainty: inflate(s, t),
        })
        .collect();
    let mut totals = Prediction::default();
    let mut incident = vec![Mean::default(); input.len()];
    for (i, left) in ratings.iter().enumerate() {
        for (j, right) in ratings.iter().enumerate().skip(i + 1) {
            let p = expected_score(left, right, &rating_config()).0;
            ensure!(p.is_finite(), "invalid pair probability");
            let y = match input[i].2.cmp(&input[j].2) {
                std::cmp::Ordering::Less => 1.,
                std::cmp::Ordering::Greater => 0.,
                std::cmp::Ordering::Equal => {
                    totals.ties += 1;
                    0.5
                }
            };
            let loss = pair_loss(p, y);
            let hit = pair_accuracy(p, y);
            totals.loss.add(loss);
            totals.accuracy.add(hit);
            incident[i].add(loss);
            incident[j].add(loss);
            if let Some(acc) = accuracy.as_deref_mut() {
                acc[i].add(hit);
                acc[j].add(hit);
            }
        }
    }
    Ok((totals, incident))
}
#[derive(Default)]
pub(super) struct Churn {
    pub delta: Mean,
    pub rho: Mean,
}
fn spearman(ranks: &[usize]) -> Option<f64> {
    let n = ranks.len() as f64;
    if n < 2. {
        return None;
    }
    let mut indices: Vec<_> = (0..ranks.len()).collect();
    indices.sort_unstable_by_key(|&i| ranks[i]);
    let squares: f64 = indices
        .iter()
        .enumerate()
        .map(|(i, &j)| (i.abs_diff(j) as f64).powi(2))
        .sum();
    Some(1. - 6. * squares / (n * (n * n - 1.)))
}
fn churn(old: &[Uuid], new: &BTreeMap<Uuid, usize>) -> Churn {
    let mut result = Churn::default();
    let mut ranks = vec![];
    for (i, id) in old.iter().enumerate() {
        if let Some(&j) = new.get(id) {
            result.delta.add(i.abs_diff(j) as f64);
            ranks.push(j)
        }
    }
    if let Some(rho) = spearman(&ranks) {
        result.rho.add(rho)
    }
    result
}
#[derive(Default)]
pub(super) struct Daily {
    previous: [Vec<Uuid>; 3],
}
impl Daily {
    pub fn close(
        &mut self,
        day: NaiveDate,
        entries: &BTreeMap<Uuid, EntryState>,
        boundary: Option<Time>,
        season: &mut Stats,
        overall: &mut Stats,
    ) {
        let recent = boundary.is_some_and(|t| {
            day.pred_opt()
                .is_some_and(|prev| prev.and_hms_opt(0, 0, 0).unwrap().and_utc() >= t)
        });
        for (p, old) in self.previous.iter_mut().enumerate() {
            let mut ids: Vec<_> = entries
                .iter()
                .filter(|(_, e)| {
                    e.ordinal >= i64::from(crate::models::leaderboard::MIN_GAMES_FOR_RANKING)
                })
                .map(|(&id, e)| (id, e.scores()[p]))
                .collect();
            ids.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            let ranks = ids
                .iter()
                .enumerate()
                .map(|(i, &(id, _))| (id, i))
                .collect();
            for (i, subset) in [&old[..old.len().min(25)], old.as_slice()]
                .into_iter()
                .enumerate()
            {
                let c = churn(subset, &ranks);
                for stats in [&mut *season, &mut *overall] {
                    for cut in stats.cuts.iter_mut().take(1 + usize::from(recent)) {
                        let dest = &mut cut.churn[p][i];
                        dest.delta.merge(c.delta, 1);
                        dest.rho.merge(c.rho, 1);
                    }
                }
            }
            *old = ids.into_iter().map(|(id, _)| id).collect();
        }
    }
}
#[derive(Default)]
pub(super) struct Response {
    pub counts: [u64; 3],
    pub available: [Mean; 2],
    pub complete: [Mean; 2],
    pub signed: [Mean; 2],
    pub absolute: [Mean; 2],
    pub hit: [Mean; 2],
}
#[derive(Default)]
struct Bucket {
    pending: Vec<Uuid>,
    weight: u64,
    games: u64,
    baseline: [f64; 3],
    loss: [Mean; 2],
    delta: [f64; 2],
    hit: [Option<u64>; 2],
}
#[derive(Default)]
pub(super) struct Windows(VecDeque<Bucket>);
impl Windows {
    pub fn start(&mut self, id: Uuid, baseline: [f64; 3]) {
        if self.0.back().is_none_or(|b| b.games > 0) {
            self.0.push_back(Bucket {
                baseline,
                ..Default::default()
            })
        }
        let b = self.0.back_mut().unwrap();
        b.weight += 1;
        b.pending.push(id);
    }
    pub fn advance(&mut self, scores: [f64; 3], loss: [Mean; 2], follow: &mut BTreeSet<Uuid>) {
        for b in &mut self.0 {
            if b.games == 0 {
                follow.extend(std::mem::take(&mut b.pending))
            }
            b.games += 1;
            for (i, l) in loss.iter().enumerate() {
                b.loss[i].merge(*l, 1);
                b.delta[i] = scores[i + 1] - b.baseline[i + 1];
                if b.delta[i].abs() >= 1. {
                    b.hit[i].get_or_insert(b.games);
                }
            }
        }
    }
    pub fn flush(
        &mut self,
        end: bool,
        season: Entry<'_, Uuid, Response>,
        overall: Entry<'_, Uuid, Response>,
    ) {
        if self.0.front().is_none_or(|b| !end && b.games < 50) {
            return;
        }
        let season = season.or_default();
        let overall = overall.or_default();
        while self.0.front().is_some_and(|b| end || b.games == 50) {
            let b = self.0.pop_front().unwrap();
            for out in [&mut *season, &mut *overall] {
                out.counts[match b.games {
                    0 => 0,
                    50 => 2,
                    _ => 1,
                }] += b.weight;
                for i in 0..2 {
                    out.available[i].merge(b.loss[i], b.weight);
                    if b.games == 50 {
                        out.complete[i].merge(b.loss[i], b.weight);
                        out.signed[i].merge(
                            Mean {
                                sum: b.delta[i],
                                n: 1,
                            },
                            b.weight,
                        );
                        out.absolute[i].merge(
                            Mean {
                                sum: b.delta[i].abs(),
                                n: 1,
                            },
                            b.weight,
                        );
                        if let Some(hit) = b.hit[i] {
                            out.hit[i].merge(
                                Mean {
                                    sum: hit as f64,
                                    n: 1,
                                },
                                b.weight,
                            )
                        }
                    }
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pair_metrics() {
        assert_eq!(pair_loss(0.5, 1.), std::f64::consts::LN_2);
        assert!(pair_loss(1., 0.) > 34. && pair_loss(1., 0.).is_finite());
        assert!(pair_loss(0., 1.).is_finite() && pair_loss(0.99, 1.) < 0.011);
        assert!((pair_loss(0.8, 1.) - pair_loss(0.2, 0.)).abs() < 1e-14);
        assert_eq!(pair_accuracy(0.9, 1.), 1.);
        assert_eq!(pair_accuracy(0.1, 1.), 0.);
        assert_eq!(pair_accuracy(0.5, 0.), 0.5);
        assert_eq!(pair_accuracy(0.1, 0.5), 0.5);
        let mut seats = [
            (29., 2., 1, 0.07),
            (20., 3., 2, 0.01),
            (22., 4., 2, 0.01),
            (30., 1., 4, 0.01),
        ];
        let denom = (2. * rating_config().beta.powi(2) + 4. + 9. + 0.0049 + 0.0001).sqrt();
        let expected = (1. + (-9. / denom).exp()).ln();
        let (totals, incident) = predict(&seats).unwrap();
        assert_eq!((totals.loss.n, totals.ties), (6, 1));
        assert!(incident.iter().all(|m| m.n == 3));
        for other in [15., 50.] {
            seats[2].0 = other;
            seats[3].0 = other + 1.;
            let (_, incident) = predict(&seats).unwrap();
            let rest = predict(&[seats[0], seats[2], seats[3]]).unwrap().1;
            assert!((incident[0].sum - rest[0].sum - expected).abs() < 1e-12);
        }
    }
    #[test]
    fn ranks() {
        assert_eq!(spearman(&[2]), None);
        assert_eq!(spearman(&[2, 3, 9]), Some(1.));
        assert_eq!(spearman(&[9, 3, 2]), Some(-1.));
        assert_eq!(spearman(&[4, 9, 6]), Some(0.5));
        let ids: Vec<_> = (1..=26).map(Uuid::from_u128).collect();
        let mut new: BTreeMap<_, _> = ids.iter().enumerate().map(|(i, &id)| (id, i + 1)).collect();
        new.insert(Uuid::nil(), 0);
        new.insert(ids[24], 26);
        new.insert(ids[25], 25);
        let top = churn(&ids[..25], &new);
        assert_eq!(
            (top.delta.n, top.delta.sum, top.rho.value()),
            (25, 26., Some(1.))
        );
        assert!(churn(&ids, &new).rho.value().unwrap() < 1.);
    }
    #[test]
    fn overlapping_windows() {
        let mut w = Windows::default();
        let mut follow = BTreeSet::new();
        let mut season = BTreeMap::new();
        let mut all = BTreeMap::new();
        let id = Uuid::nil();
        for n in 1..=2 {
            w.start(Uuid::from_u128(n), [0.; 3])
        }
        for i in 1..=50 {
            if i == 2 {
                w.start(Uuid::from_u128(3), [0.; 3])
            }
            w.advance(
                [0., i as f64, -0.5],
                [Mean { sum: 2., n: 3 }; 2],
                &mut follow,
            );
            w.flush(false, season.entry(id), all.entry(id));
        }
        w.start(Uuid::from_u128(4), [0.; 3]);
        w.flush(true, season.entry(id), all.entry(id));
        let r = &all[&id];
        assert_eq!(follow.len(), 3);
        assert_eq!(r.counts, [1, 1, 2]);
        assert_eq!(r.available[0].n, 149 * 3);
        assert_eq!(r.complete[1].n, 300);
        assert_eq!(r.hit[0].value(), Some(1.));
        assert_eq!(r.hit[1].value(), None);
        assert_eq!(r.signed[1].value(), Some(-0.5));
        assert_eq!(r.absolute[1].value(), Some(0.5));
    }
}
