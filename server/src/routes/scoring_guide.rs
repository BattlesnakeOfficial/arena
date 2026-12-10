//! `GET /leaderboards/scoring`: the player-facing explanation of arena
//! scoring — what μ and σ mean, the live score μ - 3σ, the smoothed score
//! every leaderboard ranks by, how τ keeps ratings moving, and how the
//! matchmaker pairs snakes. Every number is interpolated from the code
//! constant it describes, so the copy cannot drift from the
//! implementation (DEV-3021). Describes the post-DEV-3020 split: public
//! ranking (leaderboards, /rankings) follows the smoothed score; the
//! matchmaker follows the live score.

use axum::response::IntoResponse;
use maud::{Markup, html};
use skillratings::weng_lin::WengLinRating;

use crate::components::page_factory::PageFactory;
use crate::cron::{GAMES_PER_SNAKE_PER_DAY, MATCHMAKER_INTERVAL_SECS};
use crate::leaderboard_matchmaker::{DUEL_RANK_JITTER, RANK_JITTER};
use crate::models::leaderboard::{MIN_GAMES_FOR_RANKING, SMOOTHED_SCORE_WINDOW_DAYS};
use crate::scoring::weng_lin::DYNAMICS_FACTOR;

/// This page. A static segment, so matchit resolves it before
/// `/leaderboards/{id}` (same as `/games/new` vs `/games/{id}`).
pub const SCORING_GUIDE_PATH: &str = "/leaderboards/scoring";

/// GET /leaderboards/scoring — no auth, no DB.
pub async fn scoring_guide_page(page_factory: PageFactory) -> impl IntoResponse {
    page_factory
        .create_page(
            "How scoring works".to_string(),
            Box::new(scoring_guide_content()),
        )
        .with_description(
            "How Battlesnake arena ratings work: the skill estimate, the \
             uncertainty, and the smoothed score every ladder ranks by.",
        )
}

fn scoring_guide_content() -> Markup {
    let tau = format!("{DYNAMICS_FACTOR:.2}");
    let initial = WengLinRating::default();
    let initial_mu = format!("{:.0}", initial.rating);
    let initial_sigma = format!("{:.2}", initial.uncertainty);
    // Rounded, not integer-divided: 864 s is 14.4 min, and a future constant
    // change must not silently understate the interval.
    let matchmaker_minutes = format!("{:.0}", MATCHMAKER_INTERVAL_SECS as f64 / 60.0);
    let games_per_day = GAMES_PER_SNAKE_PER_DAY;
    let min_games = MIN_GAMES_FOR_RANKING;
    let rank_band = format!("{:.0}", RANK_JITTER);
    let duel_rank_band = format!("{:.0}", DUEL_RANK_JITTER);
    let window_days = SMOOTHED_SCORE_WINDOW_DAYS;

    html! {
        div .guide data-testid="scoring-guide" {
            div class="page-head" {
                h1 { "How scoring works" }
                div class="sub" {
                    "What the Rating column means, why it moves, and how games get made."
                }
            }
            p class="guide-lede" {
                "Every ladder rates snakes with a statistical model — Weng-Lin, a cousin of "
                "TrueSkill. It keeps two numbers per snake: a skill estimate, and an "
                "uncertainty about it. The number a "
                a href="/leaderboards" { "leaderboard" }
                " ranks you on is a deliberately conservative read of those two numbers, "
                "smoothed so a single game barely swings it."
            }
            nav class="guide-toc" aria-label="On this page" {
                ul {
                    li { a href="#rating" { "What the rating means" } }
                    li { a href="#uncertainty" { "Why ratings keep moving" } }
                    li { a href="#matchmaking" { "How games get made" } }
                    li { a href="#leaderboard" { "Reading the ladder" } }
                }
            }

            section #rating class="guide-section" aria-labelledby="guide-rating" {
                h2 #guide-rating { "What the rating means" }
                p {
                    "Every snake on a ladder carries two numbers: μ (\"mu\") — its estimated "
                    "skill — and σ (\"sigma\") — how unsure the system is about that estimate. "
                    "Finish ahead of where the ratings expected and μ rises; finish behind and "
                    "it falls. The more surprising the result, the bigger the move."
                }
                p {
                    "New snakes start at μ = " (initial_mu) " and σ = " (initial_sigma) ". "
                    "The live score is μ - 3σ: the skill estimate minus three uncertainties. "
                    "The Rating column on a leaderboard shows that live score smoothed — "
                    "averaged over the games of the last " (window_days) " days. A brand-new "
                    "snake's score is therefore about zero — not because the system thinks "
                    "it's bad, but because it knows almost nothing about it yet."
                }
                p {
                    "Why subtract at all? The live score answers \"how good are we sure this "
                    "snake is?\" A snake the system knows well has a small σ and loses almost "
                    "nothing to the subtraction. The first games shrink σ fast, so a new "
                    "snake's score climbs quickly as the system gains confidence — and keeps "
                    "climbing as long as it keeps winning. While it climbs, the Rating column "
                    "lags a little: the trailing average rises slower than the score it "
                    "averages."
                }
            }

            section #uncertainty class="guide-section" aria-labelledby="guide-uncertainty" {
                h2 #guide-uncertainty { "Why ratings keep moving" }
                p {
                    "Before every game, a small amount of uncertainty is added back: "
                    "τ (\"tau\") = " (tau) " per game. Without it, a snake with thousands of "
                    "games would end up with an essentially certain rating — one that could "
                    "barely move, even if the code behind it got much better or much worse. "
                    "With τ, an active snake's uncertainty settles into a balance: each game "
                    "sharpens the estimate, τ blurs it back a little."
                }
                p {
                    "This is why the underlying score keeps drifting even when nobody changed "
                    "their code — and why a snake that really did improve (or break) will "
                    "move, given a handful of games."
                }
            }

            section #matchmaking class="guide-section" aria-labelledby="guide-matchmaking" {
                h2 #guide-matchmaking { "How games get made" }
                p {
                    "Roughly every " (matchmaker_minutes) " minutes, the matchmaker runs for "
                    "each ladder. It sorts the ladder by each snake's live score, gives each "
                    "snake's standing a small random shuffle — up to ±" (rank_band) " places "
                    "(" (duel_rank_band) " on Duels) — and cuts the result into games of the "
                    "ladder's mode size: 2–4 snakes. The shuffle keeps games local, so you "
                    "mostly meet snakes near you in the standings, without facing the exact "
                    "same opponents every game."
                }
                p {
                    "Two rules are hard. A game never contains two snakes owned by the same "
                    "account. And a snake that keeps failing health checks is paused out of "
                    "matchmaking on that ladder — it comes back automatically once it passes "
                    "health checks again."
                }
                p {
                    "A snake in the rotation plays about " (games_per_day) " games a day. New "
                    "snakes spend their first " (min_games) " games \"In Placement\": "
                    "they're playing and being rated the whole time, they just don't appear "
                    "in the ranked table yet."
                }
            }

            section #leaderboard class="guide-section" aria-labelledby="guide-leaderboard" {
                h2 #guide-leaderboard { "Reading the ladder" }
                p {
                    "The ranked table sorts by the smoothed score, and the Rating column "
                    "shows it: the average of each snake's live score over the games it "
                    "played in the last " (window_days) " days. Smoothing means one great or "
                    "one terrible game barely moves your rank — your position responds to "
                    "how you've been playing, not to your last moment. A snake with fewer "
                    "games in the window averages over what it has, so smoothing is weakest "
                    "while a snake is new."
                }
                p {
                    "Each snake's page shows its smoothed score as the big \"Rating\" number, "
                    "and its \"Rating Trajectory\" chart plots the live score game by game. "
                    "That is why your rating chart can move before your rank does: the chart "
                    "tracks every game, while the rank follows the " (window_days) "-day "
                    "average. The \"Scores by Algorithm\" section on that page shows the "
                    "pieces — μ, σ, and the live rating (the raw μ - 3σ)."
                }
                p {
                    "Food ladders can also be sorted by food eaten. The other columns are "
                    "plain counts: Win % is outright wins divided by games played, and Food "
                    "is food eaten this season. Every column in the table covers the current "
                    "season only — past seasons stay one click away in the season picker. "
                    "Finishing level with another snake in first place counts as a draw, not "
                    "a win."
                }
                p {
                    "The "
                    a href="/rankings" { "global player rankings" }
                    " work the same way: each player's score adds up their best snake's "
                    "smoothed score on every public leaderboard, counting the current season "
                    "only."
                }
                p {
                    "Ladders run in seasons. When a new season starts, every snake gets a "
                    "fresh entry at the starting rating — so early-season standings shuffle "
                    "heavily while everyone's σ settles."
                }
                p {
                    "The two numbers do different jobs: the leaderboard rank follows the "
                    "smoothed score, and matchmaking follows the live one — so games stay "
                    "evenly matched in the moment while standings move smoothly."
                }
                p { a class="btn solid" href="/leaderboards" { "See the leaderboards" } }
                p {
                    "Questions or wild ranking theories? Bring them to the "
                    a href="/discord" { "Battlesnake Discord" }
                    "."
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoring_guide_publishes_the_real_constants() {
        // Same bindings the content function interpolates from, so a number
        // hardcoded in the copy drifts off the page the moment its constant
        // changes, and a dropped interpolation fails here.
        let tau = format!("{DYNAMICS_FACTOR:.2}");
        let initial = WengLinRating::default();
        let initial_mu = format!("{:.0}", initial.rating);
        let initial_sigma = format!("{:.2}", initial.uncertainty);
        let matchmaker_minutes = format!("{:.0}", MATCHMAKER_INTERVAL_SECS as f64 / 60.0);
        let games_per_day = GAMES_PER_SNAKE_PER_DAY;
        let min_games = MIN_GAMES_FOR_RANKING;
        let rank_band = format!("{:.0}", RANK_JITTER);
        let duel_rank_band = format!("{:.0}", DUEL_RANK_JITTER);
        let window_days = SMOOTHED_SCORE_WINDOW_DAYS;

        let html = scoring_guide_content().into_string();
        // The surrounding words make each needle unique to the sentence it
        // came from, so a bare number elsewhere in the markup can never
        // satisfy it.
        for needle in [
            format!("μ = {initial_mu} and σ = {initial_sigma}"),
            format!("= {tau} per game"),
            format!("every {matchmaker_minutes} minutes"),
            format!("up to ±{rank_band} places"),
            format!("({duel_rank_band} on Duels)"),
            format!("about {games_per_day} games a day"),
            format!("first {min_games} games"),
            format!("last {window_days} days"),
        ] {
            assert!(html.contains(needle.as_str()), "missing {needle:?}");
        }
        // The μ−3σ multiplier stays literal copy — it is hardcoded in the
        // scoring code, not a named constant, and restating the formula is
        // the point of the page. Needles contain no `"` characters: Maud
        // escapes those in text nodes as `&quot;`.
        for needle in [
            "μ - 3σ",
            "What the rating means",
            "Why ratings keep moving",
            "How games get made",
            "Reading the ladder",
            r#"href="/leaderboards""#,
            r#"href="/discord""#,
            r#"href="/rankings""#,
            "Weng-Lin",
            "Food is food eaten this season",
            "covers the current season only",
            "Rating Trajectory",
            "comes back automatically once it passes health checks again",
            "the live rating",
            "matchmaking follows the live one",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
    }

    #[test]
    fn scoring_guide_toc_links_all_resolve() {
        let html = scoring_guide_content().into_string();
        for id in ["rating", "uncertainty", "matchmaking", "leaderboard"] {
            assert_eq!(
                html.matches(&format!(r#"id="{id}""#)).count(),
                1,
                "TOC target #{id} must resolve to exactly one element"
            );
        }
    }
}
