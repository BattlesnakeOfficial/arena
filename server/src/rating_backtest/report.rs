use super::*;
use arena::rating_math::{PEAK_TAU, WINDOW_GAMES};
use std::fmt::Write;
fn number(v: Option<f64>) -> String {
    v.map_or_else(|| "N/A".into(), |v| format!("{v:.6}"))
}
fn delta(a: Mean, b: Mean) -> String {
    number(a.value().zip(b.value()).map(|(x, y)| x - y))
}
const TABLE: &str = "| Measure | Full history | Since recording |\n|---|---:|---:|\n";
fn row(out: &mut String, label: &str, cuts: &[Cut; 2], f: impl Fn(&Cut) -> String) {
    writeln!(out, "| {label} | {} | {} |", f(&cuts[0]), f(&cuts[1])).unwrap()
}
impl Report {
    pub(super) fn render(&self) -> cja::Result<String> {
        let mut out = String::from("# Rating backtest\n\n");
        out.push_str(TABLE);
        let cuts = &self.overall.cuts;
        let d = &self.dispatch;
        row(&mut out, "Pairs", cuts, |c| {
            c.predictions[0].loss.n.to_string()
        });
        for (i, label) in [(2, "C−B log-loss"), (1, "B−A log-loss")] {
            row(&mut out, label, cuts, |c| {
                delta(c.predictions[i].loss, c.predictions[i - 1].loss)
            });
        }
        writeln!(
            out,
            "| Distinct changes with follow-up | {} | {} |",
            self.follow[0].len(),
            self.follow[1].len()
        )
        .unwrap();
        row(&mut out, "Boosted / rated seats", cuts, |c| {
            format!(
                "{} / {}",
                c.boosted.iter().sum::<u64>(),
                c.seats.iter().sum::<u64>()
            )
        });
        for (i, label) in ["Simulated", "Stored"].iter().enumerate() {
            row(&mut out, &format!("{label} boosted / seats"), cuts, |c| {
                format!("{} / {}", c.boosted[i], c.seats[i])
            });
        }
        let skips = format!("{} / {}", d.missing, d.changes.len());
        writeln!(
            out,
            "| Estimated missing-registration skips / in-lifetime changes | {skips} | {skips} |"
        )
        .unwrap();
        let range = self
            .range
            .map_or_else(|| "N/A".into(), |(a, b)| format!("{a} through {b}"));
        let cutoff = self
            .boundary
            .map_or_else(|| "N/A (empty recent cut)".into(), |t| t.to_string());
        let inv = &self.inventory;
        let snakes: BTreeMap<_, _> = cuts[0]
            .responses
            .keys()
            .enumerate()
            .map(|(i, &id)| (id, i + 1))
            .collect();
        writeln!(out,"
Observed result times span {range}. First version observation (deployment proxy) is {cutoff}. The inclusive recent cut retains full priors. Negative loss deltas favor the first policy. N/A indicates insufficient data.

A applies τ={DYNAMICS_FACTOR} even before #418 when dynamics were zero. B uses τ={PUBLIC_DYNAMICS_FACTOR}. C uses B plus simulated version boosts (peak {PEAK_TAU}, {WINDOW_GAMES} games, auto on, 24h cooldown, restart) from recording until stored application order takes over. For original C, stored τ always wins, including manual boosts and baseline. Matching early games dilute differences. Fixed historical opponents cannot predict rematching.

## Coverage and anomalies

Surviving groups include {} complete, {} depleted, {} singleton and {} with missing or insufficient original seats. Singletons only advance ordinals. Entry dispatches include {} linked and {} timestamp fallbacks. {} result-time regressions were clamped within seasons. Result time uses the earliest seat as a proxy for rating time. Linked observations fire first regardless of timestamps. {} adjacent dispatch reversals affected {} snakes. Dispatch order determines shared cooldown and can change which observation receives a boost. Missing registrations are estimated from current rows for simulation only. Removed registrations and past re-enables are unknowable.

Pre-game pairwise natural log-loss and accuracy give ties half weight per direction. Accuracy gives half credit for either tie. Raw μ−3σ ranks include all surviving qualifiers after {} games, even inactive ones. The live board uses seven-day smoothing and hides paused registrations in active seasons. UTC snapshots carry across idle days and include the final observed day, possibly partial. Recent comparisons require two days starting after or at the cutoff. Absolute movement pools entry-days using full ranks for yesterday’s cohort. Spearman reranks common entries and pools valid season-days.

Response covers the next 50 multi-seat games per change and season entry, including overlapping windows and cooldown skips. Available loss pools all observed focal pairs. Movement and first game reaching one point in either direction use complete windows only. First-hit means include hits only. Overall snake rows pool boards.

Final absolute drift includes zero-game entries and applies to both cuts. A compares to live μ/σ and B to public μ/σ. The shadow rebuild was held and public ratings may include boosts. Historical double increments can leave one result row. Matching counters alone cannot validate ratings.",inv.complete,inv.depleted,inv.singletons,inv.missing_or_insufficient_seats,d.linked,d.fallback,self.regressions,d.reversals,d.reversed.len(),crate::models::leaderboard::MIN_GAMES_FOR_RANKING).unwrap();
        self.overall.write(&mut out, "Overall", &snakes);
        for (i, stats) in self.boards.values().enumerate() {
            stats.write(&mut out, &format!("Board season {}", i + 1), &snakes)
        }
        out.push_str(&self.sweep.render(self.exposures)?);
        Ok(out)
    }
}
impl Stats {
    fn write(&self, out: &mut String, name: &str, snakes: &BTreeMap<Uuid, usize>) {
        writeln!(out, "\n## {name}\n").unwrap();
        out.push_str(TABLE);
        let cuts = &self.cuts;
        row(out, "Singletons", cuts, |c| c.singletons.to_string());
        row(out, "Pairs / actual ties", cuts, |c| {
            format!("{} / {}", c.predictions[0].loss.n, c.predictions[0].ties)
        });
        for (p, name) in ["A", "B", "C"].iter().enumerate() {
            row(out, &format!("{name} loss / accuracy"), cuts, |c| {
                let t = &c.predictions[p];
                format!(
                    "{} / {}",
                    number(t.loss.value()),
                    number(t.accuracy.value())
                )
            });
            for (i, set) in ["top 25", "all"].iter().enumerate() {
                row(
                    out,
                    &format!("{name} {set} mean change (entry-days) / ρ (days)"),
                    cuts,
                    |c| {
                        let t = &c.churn[p][i];
                        format!(
                            "{} ({}) / {} ({})",
                            number(t.delta.value()),
                            t.delta.n,
                            number(t.rho.value()),
                            t.rho.n
                        )
                    },
                );
            }
        }
        let d = &self.drift;
        writeln!(
            out,
            "\n{} entries, {} game count mismatches. Mean / max absolute drift\n",
            d.errors[0].n, d.mismatches
        )
        .unwrap();
        for (i, label) in ["A μ", "A σ", "B μ", "B σ"].iter().enumerate() {
            writeln!(
                out,
                "- {label} {} / {}",
                number(d.errors[i].value()),
                number(d.errors[i].value().map(|_| d.max[i]))
            )
            .unwrap();
        }
        if cuts[0].responses.is_empty() {
            out.push_str("\nNo in-lifetime version changes to measure.\n");
            return;
        }
        out.push('\n');
        out.push_str(TABLE);
        for id in cuts[0].responses.keys() {
            let label = format!("Snake {}", snakes[id]);
            row(
                out,
                &format!("{label} complete / partial / zero"),
                cuts,
                |c| {
                    let [z, p, n] = c.responses[id].counts;
                    format!("{n} / {p} / {z}")
                },
            );
            for complete in [false, true] {
                let kind = if complete { "complete" } else { "available" };
                row(
                    out,
                    &format!("{label} {kind} pairs / B loss / C loss / C−B"),
                    cuts,
                    |c| {
                        let r = &c.responses[id];
                        let [b, a] = if complete { r.complete } else { r.available };
                        format!(
                            "{} / {} / {} / {}",
                            b.n,
                            number(b.value()),
                            number(a.value()),
                            delta(a, b)
                        )
                    },
                );
            }
            for (i, p) in ["B", "C"].iter().enumerate() {
                row(
                    out,
                    &format!("{label} {p} signed / absolute at 50 / first hit / hit fraction"),
                    cuts,
                    |c| {
                        let r = &c.responses[id];
                        format!(
                            "{} / {} / {} / {}",
                            number(r.signed[i].value()),
                            number(r.absolute[i].value()),
                            number(r.hit[i].value()),
                            number(
                                (r.counts[2] > 0).then(|| r.hit[i].n as f64 / r.counts[2] as f64)
                            )
                        )
                    },
                );
            }
        }
    }
}
