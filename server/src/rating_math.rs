use chrono::{DateTime, Duration, Utc};
use skillratings::MultiTeamOutcome;
use skillratings::weng_lin::{WengLinConfig, WengLinRating, weng_lin_multi_team};
/// TrueSkill's per-game dynamics factor τ, applied once to each participant
/// immediately before rating a game, independently of inactivity.
/// The 2026-10-11 production replay selected 0.05: Standard pairwise log-loss
/// improved from 0.5606 to 0.5520, with improvements on Duels and Royale too.
/// Recurring four-snake play approaches an equilibrium σ of about 0.96.
pub const DYNAMICS_FACTOR: f64 = 0.05;

/// The Weng-Lin configuration (including β) every rating update uses.
pub fn rating_config() -> WengLinConfig {
    WengLinConfig::new()
}

pub const PUBLIC_DYNAMICS_FACTOR: f64 = 0.01;
pub fn inflate(sigma: f64, tau: f64) -> f64 {
    (sigma.powi(2) + tau.powi(2)).sqrt()
}
/// Inputs are (mu, stored sigma, placement, tau) in seat order.
pub fn rate_game(inputs: &[(f64, f64, i32, f64)]) -> Vec<WengLinRating> {
    let ratings: Vec<_> = inputs
        .iter()
        .map(|&(rating, sigma, _, tau)| {
            [WengLinRating {
                rating,
                uncertainty: inflate(sigma, tau),
            }]
        })
        .collect();
    let teams: Vec<_> = ratings
        .iter()
        .zip(inputs)
        .map(|(team, &(_, _, rank, _))| (team.as_slice(), MultiTeamOutcome::new(rank as usize)))
        .collect();
    weng_lin_multi_team(&teams, &rating_config())
        .into_iter()
        .map(|team| team[0])
        .collect()
}

/// DEV-3163 provisional enabled interior choice by +5 conservative gap error.
/// Disabled ranked ahead after edge exclusions. Reassess with held-out version history.
pub const WINDOW_GAMES: i64 = 25;
pub const PEAK_TAU: f64 = 0.03;
pub fn boost_grid() -> Vec<(i64, f64)> {
    [10, 25, 50, 100]
        .into_iter()
        .flat_map(|n| [0., 0.02, 0.03, 0.05, 0.07, 0.10].map(|p| (n, p)))
        .collect()
}
/// Return the extra window and peak required by a boundary winner.
pub fn extension((n, p): (i64, f64)) -> (Option<i64>, Option<f64>) {
    if p == 0. {
        return (None, None);
    }
    (
        match n {
            25 => Some(10),
            100 => Some(150),
            _ => None,
        },
        if p == 0.03 {
            Some(0.02)
        } else if p == 0.10 {
            Some(0.15)
        } else {
            None
        },
    )
}
pub fn outer(grid: &[(i64, f64)], (n, p): (i64, f64)) -> bool {
    p > 0.
        && [true, false].into_iter().any(|lower| {
            let side = |a: f64, b: f64| if lower { a < b } else { a > b };
            !grid.iter().any(|&(m, _)| side(m as f64, n as f64))
                || !grid.iter().any(|&(_, q)| q > 0. && side(q, p))
        })
}
/// Sort unrounded errors or losses, collapsing only redundant disabled controls.
pub fn ranked(grid: &[(i64, f64)], values: &[f64]) -> Vec<usize> {
    assert_eq!(grid.len(), values.len());
    let mut order: Vec<_> = (0..grid.len())
        .filter(|&i| grid[i].1 != 0. || grid[i].0 == 50)
        .collect();
    order.sort_by(|&i, &j| {
        values[i]
            .total_cmp(&values[j])
            .then(grid[i].1.total_cmp(&grid[j].1))
            .then(grid[i].0.cmp(&grid[j].0))
    });
    order
}
pub fn step(next: i64, until: i64, peak: f64) -> f64 {
    if peak > 0. && (1..=until).contains(&next) {
        peak
    } else {
        PUBLIC_DYNAMICS_FACTOR
    }
}
pub fn tau_for(next: i64, until: i64) -> f64 {
    step(next, until, PEAK_TAU)
}
pub fn activation_end(played: i32, last: Option<DateTime<Utc>>, at: DateTime<Utc>) -> Option<i64> {
    last.is_none_or(|t| at - t >= Duration::hours(24))
        .then_some(i64::from(played) + WINDOW_GAMES)
}
#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng, seq::index};
    #[test]
    fn ranking() {
        let arms = [(25, 0.), (50, 0.), (50, 0.03), (100, 0.03)];
        assert_eq!(ranked(&arms, &[1.; 4]), [1, 2, 3]);
        assert_eq!(ranked(&arms, &[1., 1., 0.9, 0.8]), [3, 2, 1]);
    }
    #[test]
    fn boundaries() {
        assert_eq!((WINDOW_GAMES, PEAK_TAU), (25, 0.03));
        let grid = boost_grid();
        assert_eq!(grid.len(), 24);
        for n in [10, 25, 50, 100] {
            for p in [0., 0.02, 0.03, 0.05, 0.07, 0.10] {
                assert!(grid.contains(&(n, p)));
                for i in 0..=n + 1 {
                    assert_eq!(
                        step(i, n, p),
                        if p > 0. && (1..=n).contains(&i) {
                            p
                        } else {
                            0.01
                        }
                    );
                    assert_eq!(step(i, n, 0.01), 0.01);
                }
            }
        }
        assert_eq!(extension((50, 0.10)), (None, Some(0.15)));
        assert_eq!(extension((100, 0.07)), (Some(150), None));
        assert_eq!(extension((25, 0.03)), (Some(10), Some(0.02)));
        assert!(!outer(&grid, (25, 0.)));
        let initial: Vec<_> = grid
            .iter()
            .copied()
            .filter(|&(n, p)| n != 10 && p != 0.02)
            .collect();
        assert!(outer(&initial, (25, 0.03)));
        assert!(!outer(&grid, (25, 0.03)));
        assert!(outer(&grid, (10, 0.02)));
        assert_eq!(tau_for(123, 123), PEAK_TAU);
        assert_eq!(tau_for(124, 123), 0.01);
        let t = Utc::now();
        let end = activation_end(4, None, t).unwrap();
        assert_eq!(end, 4 + WINDOW_GAMES);
        for next in 0..=end + 1 {
            let tau = tau_for(next, end);
            assert!(tau.is_finite() && (PUBLIC_DYNAMICS_FACTOR..=PEAK_TAU).contains(&tau));
            assert_eq!(
                tau,
                if next == 0 || next > end {
                    0.01
                } else {
                    PEAK_TAU
                }
            );
        }

        for delta in [
            -Duration::seconds(1),
            Duration::hours(24) - Duration::microseconds(1),
        ] {
            assert_eq!(activation_end(8, Some(t), t + delta), None);
        }
        assert_eq!(
            activation_end(8, Some(t), t + Duration::hours(24)),
            Some(end + 4)
        );
    }
    // Each field holds (mu, sigma) for the focal snake and eleven opponents.
    type Field = [(f64, f64); 12];
    fn seats(rng: &mut StdRng, shift: f64) -> Vec<usize> {
        // Exponential race gives Plackett-Luce order.
        let mut v = index::sample(rng, 12, 4)
            .into_vec()
            .into_iter()
            .map(|i| {
                (
                    i,
                    -rng.gen_range(0.0_f64..1.).ln() / if i == 0 { (shift / 6.).exp() } else { 1. },
                )
            })
            .collect::<Vec<_>>();
        v.sort_by(|a, b| a.1.total_cmp(&b.1));
        v.into_iter().map(|x| x.0).collect()
    }
    fn score(x: (f64, f64)) -> f64 {
        x.0 - 3. * x.1
    }
    fn play(f: &mut Field, ids: &[usize], tau: f64, other: f64, motion: &mut [f64; 4]) {
        let inputs: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(j, &i)| {
                (
                    f[i].0,
                    f[i].1,
                    j as i32 + 1,
                    if i == 0 { tau } else { other },
                )
            })
            .collect();
        for (&i, x) in ids.iter().zip(rate_game(&inputs)) {
            let before = score(f[i]);
            f[i] = (x.rating, x.uncertainty);
            let k = if i == 0 { 0 } else { 2 };
            motion[k] += (score(f[i]) - before).powi(2);
            motion[k + 1] += 1.;
        }
    }
    fn gap(f: &Field, metric: fn((f64, f64)) -> f64) -> f64 {
        metric(f[0]) - f[1..].iter().copied().map(metric).sum::<f64>() / 11.
    }
    #[test]
    #[ignore]
    fn boost_simulation() {
        let mut rng = StdRng::seed_from_u64(3132);
        // The second arm uses 0.05 for every seat and is report-only.
        let mut arms = vec![(0, 0.01), (0, 0.05)];
        let grid = boost_grid();
        arms.extend_from_slice(&grid);
        let mut errors = vec![0.; arms.len()];
        let mut ok = vec![true; arms.len()];
        println!(
            "window/peak; checkpoints 25 50 100 200 each score error / μ error / score error reduction / μ error reduction / signed score gap vs B / focal RMS / opponent RMS"
        );
        for shift in [5., 0., -5.] {
            // Per arm and checkpoint: score error, mean error, paired gap,
            // focal and opponent sums of squares and appearance counts.
            let mut stats = vec![[[0.; 7]; 4]; arms.len()];
            let mut warm = 0.;
            let mut wins = 0.;
            for _ in 0..1000 {
                let mut base = [(25., 8.333); 12];
                for _ in 0..1000 {
                    play(&mut base, &seats(&mut rng, 0.), 0.01, 0.01, &mut [0.; 4]);
                }
                warm += base[0].1 / 1000.;
                let mut fields = vec![base; arms.len()];
                let mut moves = vec![[0.; 4]; arms.len()];
                let mut count = 0;
                while count < 200 {
                    let ids = seats(&mut rng, shift);
                    let focal = ids.iter().position(|&i| i == 0);
                    if let Some(rank) = focal {
                        count += 1;
                        wins += (3 - rank) as f64 / 600000.;
                    }
                    for (a, &(n, p)) in arms.iter().enumerate() {
                        let other = if a == 1 { 0.05 } else { 0.01 };
                        play(
                            &mut fields[a],
                            &ids,
                            if a == 1 { other } else { step(count, n, p) },
                            other,
                            &mut moves[a],
                        );
                    }
                    if focal.is_some()
                        && let Some(j) = [25, 50, 100, 200].iter().position(|&x| x == count)
                    {
                        for (a, f) in fields.iter().enumerate() {
                            let g = gap(f, score);
                            let s = &mut stats[a][j];
                            s[0] += (g - shift).abs() / 1000.;
                            s[1] += (gap(f, |x| x.0) - shift).abs() / 1000.;
                            s[2] += (g - gap(&fields[0], score)) / 1000.;
                            for (x, y) in s[3..].iter_mut().zip(moves[a]) {
                                *x += y;
                            }
                        }
                    }
                }
            }
            println!("shift {shift} warm sigma {warm:.5} pair win {wins:.5}");
            if shift == 5. {
                assert!((wins - 0.697).abs() < 0.005);
            }
            for (a, arm) in arms.iter().enumerate() {
                if arm.1 == 0. {
                    assert_eq!(stats[a], stats[0]);
                }
                print!("{arm:?} ");
                for (j, s) in stats[a].iter().enumerate() {
                    let diff = stats[0][j][0] - s[0];
                    if shift == 0. {
                        ok[a] &= diff >= -0.5 && s[2].abs() <= 0.5;
                    } else if shift == 5. {
                        errors[a] += s[0] / 4.;
                    }
                    print!(
                        "{:.5}/{:.5}/{diff:.5}/{:.5}/{:.5}/{:.5}/{:.5} ",
                        s[0],
                        s[1],
                        stats[0][j][1] - s[1],
                        s[2],
                        (s[3] / s[4]).sqrt(),
                        (s[5] / s[6]).sqrt()
                    );
                }
                println!();
            }
        }

        let order = ranked(&grid, &errors[2..]);
        let expanded = grid.len() > 15;
        let mut leader = None;
        let mut enabled = None;
        for index in order {
            let i = index + 2;
            let edge = outer(&grid, arms[i]);
            println!(
                "{:?} error {:.10} reduction {:.10} budget {} edge {}",
                arms[i],
                errors[i],
                errors[0] - errors[i],
                ok[i],
                edge
            );
            if ok[i] && !(expanded && edge) {
                leader.get_or_insert(i);
                if arms[i].1 > 0. {
                    enabled.get_or_insert(arms[i]);
                }
            }
        }
        let pick = arms[leader.unwrap()];
        println!("leader {pick:?}, eligible enabled {enabled:?}");
        if let Some(arm) = enabled
            && !expanded
            && outer(&grid, arm)
        {
            println!("pending enabled extension {:?}", extension(arm))
        }
        if !expanded && outer(&grid, pick) {
            println!("pending extension {:?}", extension(pick))
        }
        assert!(
            arms.iter()
                .enumerate()
                .any(|(i, &arm)| arm == (WINDOW_GAMES, PEAK_TAU) && ok[i])
        );
    }
}
