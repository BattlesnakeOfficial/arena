//! `GET /leaderboards/scoring`: the player-facing explanation of arena
//! scoring — the Weng-Lin rating model, the live score μ - 3σ, the smoothed
//! score every leaderboard ranks by, how τ keeps ratings moving, how the
//! matchmaker pairs snakes, and how seasons and the global player rankings
//! work. Every number is interpolated from the code constant it describes,
//! and the season schedule is read from `leaderboard_seasons` at request
//! time (DEV-3051, rendered by the `seasons` module), so the copy cannot
//! drift from the implementation (DEV-3021).
//! Describes the post-DEV-3020 split: public ranking (leaderboards,
//! /rankings grades) follows the smoothed score; the matchmaker follows the live
//! score. The chart description matches the entry page after #446: the
//! smoothed score is the Rating Trajectory chart's main line, the live
//! score the faint line behind it.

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

mod curves;
mod seasons;

/// GET /leaderboards/scoring — public, with optional live board charts.
pub async fn scoring_guide_page(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    page_factory: PageFactory,
) -> impl IntoResponse {
    let charts = curves::load(&state.db).await.unwrap_or_else(|error| {
        tracing::warn!(?error, "Scoring charts unavailable");
        html! {}
    });
    let schedule = seasons::load(&state.db).await.unwrap_or_else(|error| {
        // A failed read cannot establish a gap: fall back to the picker
        // guidance, never "between seasons".
        tracing::warn!(?error, "Scoring seasons unavailable");
        seasons::fallback()
    });
    page_factory
        .create_page(
            "How scoring works".to_string(),
            Box::new(scoring_guide_content(charts, schedule)),
        )
        .with_description(
            "How Battlesnake ratings work: the skill estimate, the \
             uncertainty, and the smoothed score every ladder ranks by.",
        )
}

fn scoring_guide_content(charts: Markup, schedule: Markup) -> Markup {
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
                    "How Battlesnake rates snakes, matches games, and ranks players \
                     across ladders."
                }
            }
            nav class="guide-toc" aria-label="On this page" {
                ul {
                    li { a href="#rating-model" { "The rating model" } }
                    li { a href="#ratings-move" { "Why ratings keep moving" } }
                    li { a href="#live-and-smoothed" { "Live score and smoothed score" } }
                    li { a href="#leaderboard-pages" { "Leaderboard pages" } }
                    li { a href="#snake-page" { "A snake's ladder page" } }
                    li { a href="#matchmaking" { "Matchmaking" } }
                    li { a href="#seasons" { "Seasons" } }
                    li { a href="#global-rankings" { "Global player rankings" } }
                }
            }

            section #rating-model class="guide-section" aria-labelledby="guide-rating-model" {
                h2 #guide-rating-model { "The rating model" }
                p {
                    "Battlesnake uses Weng-Lin, a Bayesian rating model related to "
                    "TrueSkill. Each ladder (leaderboard) rates its snakes separately, so a "
                    "snake entered on two ladders has two separate ratings."
                }
                p {
                    "For each ladder it plays on, a snake has two rating numbers: μ (mu), its "
                    "estimated skill, and σ (sigma), the uncertainty in that estimate. After "
                    "every game, μ goes up if the snake placed better than the ratings "
                    "predicted and down if it placed worse. The more unexpected the result, "
                    "the bigger the change. A snake's σ drops as it plays, fastest over its "
                    "first games, and then levels off."
                }
                p {
                    "A new snake on a ladder starts at μ = " (initial_mu) " and σ = "
                    (initial_sigma) ". From those two numbers, the system calculates a live "
                    "score using the formula μ - 3σ. For a new snake, that works out to "
                    "about 0 (" (initial_mu) " - 3 × " (initial_sigma) "). The starting "
                    "score is low because σ is high when there is little data, not because "
                    "the system judges the snake to be weak. Subtracting 3σ produces a "
                    "conservative estimate that counts only the skill the system is "
                    "confident of. Once a snake has played many games, its σ is small and "
                    "its live score sits close to its μ. A new snake that keeps winning sees "
                    "its live score rise fast, because μ goes up while σ drops at the same "
                    "time."
                }
            }

            section #ratings-move class="guide-section" aria-labelledby="guide-ratings-move" {
                h2 #guide-ratings-move { "Why ratings keep moving" }
                p {
                    "Before each game, the system adds τ (tau) = " (tau) " of uncertainty to "
                    "each player's σ. Without τ, after thousands of games σ would approach 0 "
                    "and the rating would almost stop changing, even if the snake's code got "
                    "much better or much worse."
                }
                p {
                    "With τ in place, an active snake's σ levels off at a steady value "
                    "instead of shrinking toward 0. As a result, a snake's live score keeps "
                    "moving a little even when its code does not change, and a snake whose "
                    "code genuinely got better or broke moves to its new level within a "
                    "handful of games."
                }
            }

            section #live-and-smoothed class="guide-section" aria-labelledby="guide-live-and-smoothed" {
                h2 #guide-live-and-smoothed { "Live score and smoothed score" }
                p {
                    "Alongside the live score, each snake on a ladder has a smoothed score. "
                    "The smoothed score is the mean of the snake's live score after each of "
                    "its games on that ladder in the last " (window_days) " days. It is "
                    "recalculated after every game the snake plays, and a snake that plays "
                    "no games keeps its last smoothed score."
                }
                p {
                    "Because it averages recent games, one unusually good or bad game moves "
                    "the smoothed score only slightly. Fewer games in the window means the "
                    "average covers fewer games, so smoothing is weakest for new snakes. "
                    "Because it is a trailing average, the smoothed score lags behind "
                    "changes in the live score; while a snake's live score is rising, its "
                    "smoothed score sits below it."
                }
                p {
                    "The site splits the two scores so that standings change gradually while "
                    "games are matched on current strength:"
                }
                ul {
                    li {
                        "The smoothed score is used for leaderboard rank order, the Rating "
                        "column on a leaderboard, the big rating number on a snake's page, "
                        "the main line of the snake's chart, and the grades on the "
                        a href="/rankings" { "global player rankings" }
                        "."
                    }
                    li {
                        "The live score is used for matchmaking and the faint second line of "
                        "the snake's chart."
                    }
                }
            }

            section #leaderboard-pages class="guide-section" aria-labelledby="guide-leaderboard-pages" {
                h2 #guide-leaderboard-pages { "Leaderboard pages" }
                p {
                    "Each "
                    a href="/leaderboards" { "leaderboard" }
                    " shows a ranked table sorted by smoothed score, highest first, with the "
                    "smoothed score displayed in the Rating column. Snakes with fewer than "
                    (min_games) " games on the ladder this season are \"In Placement\". They "
                    "play and get rated normally, but they are listed apart from the ranked "
                    "table until they reach " (min_games) " games."
                }
                p {
                    "The Win % column shows games won outright divided by games played. A "
                    "tie for first place counts as a draw, not a win. Ladders that have food "
                    "include a Food column showing food eaten this season, and those ladders "
                    "can also be sorted by food eaten. Every column in the table covers the "
                    "current season only; past seasons can be viewed with the season picker."
                }
            }

            section #snake-page class="guide-section" aria-labelledby="guide-snake-page" {
                h2 #guide-snake-page { "A snake's ladder page" }
                p {
                    "On a snake's page for a ladder, the big number labelled \"Rating ("
                    (window_days)
                    "-day avg)\" shows the smoothed score."
                }
                p {
                    "The chart titled \"Rating Trajectory\" plots two lines with one point "
                    "per game:"
                }
                ul {
                    li {
                        "The main line shows the smoothed score after each game, labelled \""
                        (window_days)
                        "-day average (ranks by this)\"."
                    }
                    li {
                        "The faint line shows the live score after each game, labelled "
                        "\"Live rating after each game\"."
                    }
                }
                p {
                    "The main line trails the faint line, so for a climbing snake the main "
                    "line sits below the faint line. The \"Scores by Algorithm\" section "
                    "shows μ, σ, and the live rating (μ - 3σ)."
                }
            }

            section #matchmaking class="guide-section" aria-labelledby="guide-matchmaking" {
                h2 #guide-matchmaking { "Matchmaking" }
                p {
                    "The matchmaker runs about every " (matchmaker_minutes) " minutes for "
                    "each ladder and uses the live score rather than the smoothed score. On "
                    "each run, it sorts the ladder's snakes by live score, moves each "
                    "snake's position by a random amount of up to ±" (rank_band) " places "
                    "(±" (duel_rank_band) " on Duels), and splits the shuffled list into "
                    "games of the ladder's size (2 to 4 snakes, depending on the ladder). "
                    "This keeps opponents usually near you in the standings without matching "
                    "you against the same opponents every round."
                }
                p {
                    "A game never contains two snakes owned by the same account. If a snake "
                    "keeps failing health checks, it is paused from matchmaking on that "
                    "ladder only, and it returns automatically once it passes health checks "
                    "again. A snake in rotation plays about " (games_per_day) " games per "
                    "day."
                }
            }

            section #seasons class="guide-section" aria-labelledby="guide-seasons" {
                h2 #guide-seasons { "Seasons" }
                p {
                    "Ladders run in seasons. Seasons can be different lengths."
                }
                (schedule)
                p {
                    "A scheduled season appears in the season picker before it starts, and selecting it shows when it starts."
                }
                p {
                    "When a season starts, every snake registered on the ladder moves into "
                    "it automatically, so you do not need to re-join. Here is what starts "
                    "over in a new season:"
                }
                ul {
                    li {
                        "Each snake gets a new entry at μ = " (initial_mu) ", σ = "
                        (initial_sigma) ", so its live score starts at about 0."
                    }
                    li { "Games played, wins, Win %, and food eaten count from zero." }
                    li { "The smoothed score averages only the new season's games." }
                    li {
                        "Every snake is \"In Placement\" until it plays " (min_games) " "
                        "games in the new season."
                    }
                    li { "The global player rankings count only the current season." }
                }
                p {
                    "Expect big rank changes early in a season while σ values come down."
                }
                p {
                    "When a season ends, no new games start in it. A game already in "
                    "progress when the season ends still counts toward that season, and "
                    "after that, the season's standings are final. If one season ends before "
                    "the next one starts, no ladder games are played in between. Once the "
                    "next season is scheduled, the leaderboard page shows when it starts."
                }
                p {
                    "Past seasons stay viewable with the season picker and show their "
                    "final standings. Ratings from past seasons are kept; a new season "
                    "does not delete them."
                }
            }

            section #global-rankings class="guide-section" aria-labelledby="guide-global-rankings" {
                h2 #guide-global-rankings { "Global player rankings" }
                p {
                    "On the "
                    a href="/rankings" { "global player rankings" }
                    " page, each board is graded on a curve. The typical snake (the median) gets 50 and the top-10% line gets 90, with the same scale everywhere in between. Run away with a board and you can go past 100. Grades never go below 0. Your global score adds up your grades across every board you're ranked on."
                }
                p {
                    "Each board's curve uses every player's best snake on that board. Only the current season counts, and only snakes with at least " (min_games) " games on that board. If you have no qualifying snake on a board, it shows as Unranked and adds nothing. If a board's median and top-10% line are the same, everyone on that board gets 50."
                }
                (charts)
                p { a class="btn solid" href="/leaderboards" { "See the leaderboards" } }
                p {
                    "If you have questions, ask in the "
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

        let html = scoring_guide_content(html! {}, seasons::fallback()).into_string();
        assert!(html.contains(" page, each board is graded on a curve. The typical snake (the median) gets 50 and the top-10% line gets 90, with the same scale everywhere in between. Run away with a board and you can go past 100. Grades never go below 0. Your global score adds up your grades across every board you're ranked on."));
        assert!(html.contains(&format!("Each board's curve uses every player's best snake on that board. Only the current season counts, and only snakes with at least {min_games} games on that board. If you have no qualifying snake on a board, it shows as Unranked and adds nothing. If a board's median and top-10% line are the same, everyone on that board gets 50.")));
        assert!(!html.contains("the sum, over every public ladder"));
        // The surrounding words make each needle unique to the sentence it
        // came from, so a bare number elsewhere in the markup can never
        // satisfy it. "about 0" and the "3 ×" in the worked formula are
        // literal copy, per the chosen text; the season dates are not —
        // they are server-rendered by the `seasons` module (DEV-3051).
        for needle in [
            format!("μ = {initial_mu} and σ = {initial_sigma}"),
            format!("= {tau} of uncertainty"),
            format!("every {matchmaker_minutes} minutes"),
            format!("up to ±{rank_band} places"),
            format!("(±{duel_rank_band} on Duels)"),
            format!("about {games_per_day} games per day"),
            format!("fewer than {min_games} games"),
            format!("last {window_days} days"),
            format!("Rating ({window_days}-day avg)"),
        ] {
            assert!(html.contains(needle.as_str()), "missing {needle:?}");
        }
        // The μ−3σ multiplier stays literal copy — it is hardcoded in the
        // scoring code, not a named constant, and restating the formula is
        // the point of the page. Needles contain no `"` characters: Maud
        // escapes those in text nodes as `&quot;`.
        for needle in [
            "μ - 3σ",
            "The rating model",
            "Why ratings keep moving",
            "Live score and smoothed score",
            "Leaderboard pages",
            "A snake's ladder page",
            "Matchmaking",
            "Seasons",
            "Global player rankings",
            r#"href="/leaderboards""#,
            r#"href="/discord""#,
            r#"href="/rankings""#,
            "Weng-Lin",
            "fastest over its first games, and then levels off",
            "Food column showing food eaten this season",
            "covers the current season only",
            "Rating Trajectory",
            "returns automatically once it passes health checks again",
            "the live rating",
            "The live score is used for matchmaking",
            "Live rating after each game",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
        // Red-first (DEV-3051): the Seasons section must render dates from
        // `leaderboard_seasons` at request time, so no literal Season 1
        // dates or names may survive in the served copy.
        assert!(!html.contains("January 1, 2027"));
        assert!(!html.contains("April 1, 2027"));
        assert!(!html.contains("Season 1"));
        // The schedule placeholder used by these inline tests is the
        // fallback copy, and it lands inside the Seasons section.
        let seasons_section = html
            .split_once(r#"id="seasons""#)
            .expect("seasons section")
            .1
            .split_once(r#"id="global-rankings""#)
            .expect("seasons section ends before global rankings")
            .0;
        assert!(
            seasons_section.contains("See each ladder’s season picker for available seasons."),
            "fallback schedule copy must render inside the Seasons section"
        );
        // Red-first by inspection: before the DEV-1751 name fix, the sub and
        // the first paragraph rendered "Battlesnake Arena", so this failed.
        assert!(
            !html.contains("Arena"),
            "DEV-1751: the product is \"Battlesnake\", never \"Battlesnake Arena\""
        );
        // Red-first by inspection: the old copy claimed every game lowers σ,
        // but a veteran below the τ equilibrium σ grows after a game
        // (weng_lin.rs test_dynamics_bump_and_audit_for_every_participant),
        // so both this and the levels-off needle above failed on it.
        assert!(
            !html.contains("Each game a snake plays also lowers its σ"),
            "each game lowering σ is false for veterans below the τ equilibrium"
        );
    }

    #[test]
    fn scoring_guide_toc_links_all_resolve() {
        let html = scoring_guide_content(html! {}, seasons::fallback()).into_string();
        for id in [
            "rating-model",
            "ratings-move",
            "live-and-smoothed",
            "leaderboard-pages",
            "snake-page",
            "matchmaking",
            "seasons",
            "global-rankings",
        ] {
            assert_eq!(
                html.matches(&format!(r#"id="{id}""#)).count(),
                1,
                "TOC target #{id} must resolve to exactly one element"
            );
        }
    }
}
