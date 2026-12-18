//! The scoring guide's Seasons schedule: the current and next season of
//! every enabled public leaderboard, read from `leaderboard_seasons` at
//! request time and rendered in ET with UTC alongside (DEV-3051), so the
//! guide never goes stale when the next season is scheduled or an admin
//! edits the current one. All ladders currently share season dates; when
//! they ever differ, the guide falls back to pointing players at each
//! ladder's season picker rather than printing a schedule true for no
//! ladder.
//!
//! The active slot's agreement rule is `(name, ends_at)` only: the
//! Preseason backfill stamps every ladder with its own start, so
//! `starts_at` is deliberately excluded from agreement and only rendered
//! when it is also unanimously equal. The model owns inclusive starts and
//! exclusive ends — an exact handoff immediately makes the successor
//! active — so raw instants are compared before any formatting.

use chrono::{DateTime, Utc};
use maud::{Markup, html};
use uuid::Uuid;

use crate::models::leaderboard_season::{LeaderboardSeason, SeasonPhase, SeasonSelection};

/// Read every enabled public leaderboard's seasons — one statement
/// timestamp for all of them — and render the schedule, or the neutral
/// picker fallback when no public board exists.
pub(super) async fn load(pool: &sqlx::PgPool) -> cja::Result<Markup> {
    let boards = crate::models::leaderboard::get_active_public_leaderboards(pool).await?;
    if boards.is_empty() {
        return Ok(fallback());
    }
    let ids: Vec<Uuid> = boards.iter().map(|board| board.leaderboard_id).collect();
    let mut selections = crate::models::leaderboard_season::default_selections(pool, &ids).await?;
    // Board order (created_at, then name), not HashMap order, so the
    // comparison below is deterministic. `default_selections` inserts an
    // entry for every requested id, including boards with no seasons.
    let ladders: Vec<SeasonSelection> = ids
        .into_iter()
        .map(|id| {
            selections
                .remove(&id)
                .expect("selection for every requested board")
        })
        .collect();
    Ok(render(&ladders))
}

/// The three player-visible season fields of one ladder's season, compared
/// across ladders. League-specific `season_id`s differ even when the
/// schedules agree, so they are not part of the comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window<'a> {
    name: &'a str,
    starts_at: DateTime<Utc>,
    ends_at: Option<DateTime<Utc>>,
}

impl<'a> From<&'a LeaderboardSeason> for Window<'a> {
    fn from(season: &'a LeaderboardSeason) -> Self {
        Window {
            name: &season.name,
            starts_at: season.starts_at,
            ends_at: season.ends_at,
        }
    }
}

/// What the ladders agree on in one season slot: unanimous absence,
/// unanimous equal presence, or disagreement (including partial absence).
/// Never classified by name, never assuming contiguous seasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot<'a> {
    Absent,
    Shared(Window<'a>),
    Differ,
}

/// The active slot's verdict. Agreement is judged on `(name, ends_at)`
/// only (see the module docs); `starts_at` is recorded separately so the
/// renderer can use it when the starts are also unanimously equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveSlot<'a> {
    Absent,
    Shared {
        name: &'a str,
        ends_at: Option<DateTime<Utc>>,
        /// The shared start, `Some` only when every ladder's active start
        /// is also equal; the normal Preseason case is `None`.
        starts_at: Option<DateTime<Utc>>,
    },
    Differ,
}

/// One ladder's active window, if any (`league_active`).
fn active_window(selection: &SeasonSelection) -> Option<Window<'_>> {
    selection
        .league_active()
        .map(|info| Window::from(&info.season))
}

/// One ladder's earliest upcoming window: the first `SeasonPhase::Upcoming`
/// row in the query's `starts_at, season_id` ordering. Later upcoming and
/// historical rows are ignored.
fn next_window(selection: &SeasonSelection) -> Option<Window<'_>> {
    selection
        .seasons
        .iter()
        .find(|info| info.phase == SeasonPhase::Upcoming)
        .map(|info| Window::from(&info.season))
}

fn active_slot(ladders: &[SeasonSelection]) -> ActiveSlot<'_> {
    let windows: Vec<Window<'_>> = ladders.iter().filter_map(active_window).collect();
    let Some(first) = windows.first().copied() else {
        return ActiveSlot::Absent;
    };
    if windows.len() != ladders.len()
        || windows
            .iter()
            .any(|window| window.name != first.name || window.ends_at != first.ends_at)
    {
        return ActiveSlot::Differ;
    }
    let starts_at = windows
        .iter()
        .all(|window| window.starts_at == first.starts_at)
        .then_some(first.starts_at);
    ActiveSlot::Shared {
        name: first.name,
        ends_at: first.ends_at,
        starts_at,
    }
}

fn next_slot(ladders: &[SeasonSelection]) -> Slot<'_> {
    let windows: Vec<Window<'_>> = ladders.iter().filter_map(next_window).collect();
    let Some(first) = windows.first().copied() else {
        return Slot::Absent;
    };
    if windows.len() != ladders.len() || windows.iter().any(|window| *window != first) {
        return Slot::Differ;
    }
    Slot::Shared(first)
}

/// Render the schedule paragraphs for these ladders: the active season's
/// start and end (or the between-seasons / no-active line during a gap, or
/// the upcoming season before the first one starts), then the next
/// season. Every name and time reaches the page through Maud's escaped
/// interpolation.
fn render(ladders: &[SeasonSelection]) -> Markup {
    if ladders.is_empty() {
        // No schedule to compare: the same neutral guidance a failed read
        // falls back to, never a universal-gap claim.
        return fallback();
    }
    let active = active_slot(ladders);
    let next = next_slot(ladders);
    let all_have_ended = ladders.iter().all(|ladder| {
        ladder
            .seasons
            .iter()
            .any(|info| info.phase == SeasonPhase::Ended)
    });
    let mut paragraphs: Vec<Markup> = Vec::new();

    match active {
        ActiveSlot::Shared {
            name,
            starts_at: Some(start),
            ends_at: Some(end),
        } => paragraphs.push(html! {
            p { (name) " runs from " (format_time(start)) " to " (format_time(end)) "." }
        }),
        ActiveSlot::Shared {
            name,
            starts_at: Some(start),
            ends_at: None,
        } => paragraphs.push(html! {
            p { (name) " started on " (format_time(start)) " and has no scheduled end." }
        }),
        ActiveSlot::Shared {
            name,
            starts_at: None,
            ends_at: Some(end),
        } => paragraphs.push(html! {
            p { (name) " is running and ends on " (format_time(end)) "." }
        }),
        ActiveSlot::Shared {
            name,
            starts_at: None,
            ends_at: None,
        } => paragraphs.push(html! {
            p { (name) " is running and has no scheduled end." }
        }),
        // Omitted: the vary line below covers this slot's disagreement.
        ActiveSlot::Differ => {}
        ActiveSlot::Absent => {
            if all_have_ended {
                paragraphs.push(html! { p { "Ladders are between seasons." } });
            } else {
                paragraphs.push(html! { p { "No season is active." } });
            }
            if matches!(next, Slot::Absent) {
                paragraphs.push(html! { p { "No next season is scheduled." } });
            }
        }
    }

    // The next season is shown even alongside an active one; an absent
    // next slot is omitted during active play (a gap states it above).
    if let Slot::Shared(window) = next {
        match window.ends_at {
            Some(end) => paragraphs.push(html! {
                p {
                    (window.name) " starts on " (format_time(window.starts_at))
                    " and ends on " (format_time(end)) "."
                }
            }),
            None => paragraphs.push(html! {
                p {
                    (window.name) " starts on " (format_time(window.starts_at))
                    " and has no scheduled end."
                }
            }),
        }
    }

    if matches!(active, ActiveSlot::Differ) || matches!(next, Slot::Differ) {
        paragraphs.push(html! {
            p { "Season schedules vary. See each ladder’s season picker for available seasons." }
        });
    }

    html! { @for paragraph in &paragraphs { (paragraph) } }
}

/// Format one instant as ET with UTC alongside, the shape of the approved
/// copy: `January 1, 2027 at 12:00 ET (17:00 UTC)`. The parenthetical
/// carries the UTC date too only when the UTC calendar day differs from
/// the ET one (`June 15, 2027 at 23:30 ET (June 16, 2027 at 03:30 UTC)`),
/// and is always formatted from the original UTC instant. DST resolves per
/// instant; never a fixed Eastern offset.
fn format_time(at: DateTime<Utc>) -> String {
    let eastern = at.with_timezone(&chrono_tz::America::New_York);
    let utc_parenthetical = if eastern.date_naive() == at.date_naive() {
        at.format("%H:%M UTC")
    } else {
        at.format("%B %-d, %Y at %H:%M UTC")
    };
    format!(
        "{} ({})",
        eastern.format("%B %-d, %Y at %H:%M ET"),
        utc_parenthetical
    )
}

/// The neutral, no-schedule guidance: one paragraph, used for a failed
/// read and for zero public boards. Points only at the released season
/// picker (`season_picker` in `leaderboard.rs`), which lists every
/// season's name with no dates.
pub(super) fn fallback() -> Markup {
    html! { p { "See each ladder’s season picker for available seasons." } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::leaderboard_season::SeasonInfo;
    use chrono::TimeZone as _;

    fn at(y: i32, m: u32, d: u32, hour: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hour, min, 0).unwrap()
    }

    /// One season row: distinct `season_id`, explicit UTC timestamps, and
    /// a phase consistent with them.
    fn info(
        name: &str,
        starts_at: DateTime<Utc>,
        ends_at: Option<DateTime<Utc>>,
        phase: SeasonPhase,
    ) -> SeasonInfo {
        SeasonInfo {
            season: LeaderboardSeason {
                season_id: Uuid::new_v4(),
                leaderboard_id: Uuid::nil(),
                name: name.to_string(),
                starts_at,
                ends_at,
            },
            phase,
        }
    }

    fn ladder(seasons: Vec<SeasonInfo>) -> SeasonSelection {
        SeasonSelection {
            seasons,
            selected: None,
            next_season_starts_at: None,
        }
    }

    #[test]
    fn format_time_resolves_dst_and_rollover() {
        // Jan 1 noon ET is 17:00 UTC (EST, UTC-5)…
        assert_eq!(
            format_time(at(2027, 1, 1, 17, 0)),
            "January 1, 2027 at 12:00 ET (17:00 UTC)"
        );
        // …Apr 1 noon ET is 16:00 UTC (EDT, UTC-4).
        assert_eq!(
            format_time(at(2027, 4, 1, 16, 0)),
            "April 1, 2027 at 12:00 ET (16:00 UTC)"
        );
        // A UTC date rollover: the ET day and UTC day differ, so the
        // parenthetical carries the UTC date, formatted from the original
        // UTC instant.
        assert_eq!(
            format_time(at(2027, 6, 16, 3, 30)),
            "June 15, 2027 at 23:30 ET (June 16, 2027 at 03:30 UTC)"
        );
    }

    #[test]
    fn bounded_active_with_next_renders_dates() {
        // The DEV-3021 copy's literal Season 1 dates, now derived.
        let active = info(
            "Season 1",
            at(2027, 1, 1, 17, 0),
            Some(at(2027, 4, 1, 16, 0)),
            SeasonPhase::Active,
        );
        let next = info(
            "Season 2",
            at(2027, 4, 1, 16, 0),
            None,
            SeasonPhase::Upcoming,
        );
        let html = render(&[ladder(vec![active, next])]).into_string();
        assert!(html.contains(
            "Season 1 runs from January 1, 2027 at 12:00 ET (17:00 UTC) to \
             April 1, 2027 at 12:00 ET (16:00 UTC)."
        ));
        assert!(html.contains(
            "Season 2 starts on April 1, 2027 at 12:00 ET (16:00 UTC) and \
             has no scheduled end."
        ));
        assert!(!html.contains("No season is active"));
        assert!(!html.contains("Ladders are between seasons"));
        assert!(!html.contains("No next season is scheduled"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn open_active_renders_no_invented_end() {
        let active = info(
            "Endless Cup",
            at(2027, 6, 16, 3, 30),
            None,
            SeasonPhase::Active,
        );
        let html = render(&[ladder(vec![active])]).into_string();
        assert!(html.contains(
            "Endless Cup started on June 15, 2027 at 23:30 ET \
             (June 16, 2027 at 03:30 UTC) and has no scheduled end."
        ));
        assert!(!html.contains("ends on"));
        assert!(!html.contains("No next season is scheduled"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn ended_only_gap_states_no_next() {
        let ended = info(
            "Old Season",
            at(2026, 1, 1, 17, 0),
            Some(at(2026, 4, 1, 16, 0)),
            SeasonPhase::Ended,
        );
        let html = render(&[ladder(vec![ended])]).into_string();
        assert!(html.contains("Ladders are between seasons."));
        assert!(html.contains("No next season is scheduled."));
        assert!(!html.contains("No season is active"));
        assert!(!html.contains("starts on"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn gap_with_two_upcoming_shows_only_the_first() {
        let ended = info(
            "Old Season",
            at(2026, 1, 1, 17, 0),
            Some(at(2026, 4, 1, 16, 0)),
            SeasonPhase::Ended,
        );
        let first = info(
            "Spring 2027",
            at(2027, 3, 1, 17, 0),
            Some(at(2027, 6, 1, 16, 0)),
            SeasonPhase::Upcoming,
        );
        let later = info(
            "Summer 2027",
            at(2027, 6, 1, 16, 0),
            None,
            SeasonPhase::Upcoming,
        );
        let html = render(&[ladder(vec![ended, first, later])]).into_string();
        assert!(html.contains("Ladders are between seasons."));
        assert!(html.contains(
            "Spring 2027 starts on March 1, 2027 at 12:00 ET (17:00 UTC) \
             and ends on June 1, 2027 at 12:00 ET (16:00 UTC)."
        ));
        assert!(!html.contains("Summer 2027"));
        assert!(!html.contains("No next season is scheduled"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn upcoming_only_before_first_play() {
        let upcoming = info(
            "Season 1",
            at(2027, 1, 1, 17, 0),
            Some(at(2027, 4, 1, 16, 0)),
            SeasonPhase::Upcoming,
        );
        let html = render(&[ladder(vec![upcoming])]).into_string();
        assert!(html.contains("No season is active."));
        assert!(html.contains(
            "Season 1 starts on January 1, 2027 at 12:00 ET (17:00 UTC) \
             and ends on April 1, 2027 at 12:00 ET (16:00 UTC)."
        ));
        assert!(!html.contains("Ladders are between seasons"));
        assert!(!html.contains("No next season is scheduled"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn identical_bounded_active_renders_once() {
        // Identical windows across distinct league rows render one
        // sentence, not one per ladder.
        let make = || {
            ladder(vec![info(
                "Season 1",
                at(2027, 1, 1, 17, 0),
                Some(at(2027, 4, 1, 16, 0)),
                SeasonPhase::Active,
            )])
        };
        let html = render(&[make(), make()]).into_string();
        assert_eq!(html.matches("runs from").count(), 1);
        assert!(html.contains("Season 1 runs from"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn identical_open_active_renders_once() {
        let make = || {
            ladder(vec![info(
                "Preseason",
                at(2026, 6, 1, 12, 0),
                None,
                SeasonPhase::Active,
            )])
        };
        let html = render(&[make(), make()]).into_string();
        assert_eq!(html.matches("started on").count(), 1);
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn differing_active_starts_render_end_only_with_next() {
        // The normal Preseason case: same name and end, per-ladder
        // backfilled starts.
        let open = |start: DateTime<Utc>| {
            ladder(vec![info("Preseason", start, None, SeasonPhase::Active)])
        };
        let html =
            render(&[open(at(2026, 6, 1, 12, 0)), open(at(2026, 8, 1, 12, 0))]).into_string();
        assert!(html.contains("Preseason is running and has no scheduled end."));
        assert!(!html.contains("runs from"));
        assert!(!html.contains("started on"));
        assert!(!html.contains("Season schedules vary"));

        // Bounded variant plus a shared next season renders both slots.
        let bounded = |start: DateTime<Utc>| {
            ladder(vec![
                info(
                    "Preseason",
                    start,
                    Some(at(2027, 1, 1, 17, 0)),
                    SeasonPhase::Active,
                ),
                info(
                    "Season 1",
                    at(2027, 1, 1, 17, 0),
                    None,
                    SeasonPhase::Upcoming,
                ),
            ])
        };
        let html = render(&[
            bounded(at(2026, 6, 1, 12, 0)),
            bounded(at(2026, 8, 1, 12, 0)),
        ])
        .into_string();
        assert!(
            html.contains(
                "Preseason is running and ends on January 1, 2027 at 12:00 ET (17:00 UTC)."
            )
        );
        assert!(html.contains(
            "Season 1 starts on January 1, 2027 at 12:00 ET (17:00 UTC) and \
             has no scheduled end."
        ));
        assert!(!html.contains("runs from"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn differing_next_keeps_shared_active_with_picker_guidance() {
        let ladder_with = |next: Option<SeasonInfo>| {
            let mut seasons = vec![info(
                "Season 1",
                at(2027, 1, 1, 17, 0),
                Some(at(2027, 4, 1, 16, 0)),
                SeasonPhase::Active,
            )];
            seasons.extend(next);
            ladder(seasons)
        };
        // Differing next names.
        let html = render(&[
            ladder_with(Some(info(
                "Season 2",
                at(2027, 4, 1, 16, 0),
                None,
                SeasonPhase::Upcoming,
            ))),
            ladder_with(Some(info(
                "League Two S2",
                at(2027, 4, 1, 16, 0),
                None,
                SeasonPhase::Upcoming,
            ))),
        ])
        .into_string();
        assert!(html.contains("Season 1 runs from"));
        assert!(html.contains(
            "Season schedules vary. See each ladder’s season picker for available seasons."
        ));
        assert!(!html.contains("starts on"));

        // Differing next ends.
        let html = render(&[
            ladder_with(Some(info(
                "Season 2",
                at(2027, 4, 1, 16, 0),
                None,
                SeasonPhase::Upcoming,
            ))),
            ladder_with(Some(info(
                "Season 2",
                at(2027, 4, 1, 16, 0),
                Some(at(2027, 7, 1, 16, 0)),
                SeasonPhase::Upcoming,
            ))),
        ])
        .into_string();
        assert!(html.contains("Season 1 runs from"));
        assert!(html.contains("Season schedules vary"));
        assert!(!html.contains("starts on"));

        // Missing next on one ladder: partial presence is disagreement.
        let html = render(&[
            ladder_with(Some(info(
                "Season 2",
                at(2027, 4, 1, 16, 0),
                None,
                SeasonPhase::Upcoming,
            ))),
            ladder_with(None),
        ])
        .into_string();
        assert!(html.contains("Season 1 runs from"));
        assert!(html.contains("Season schedules vary"));
        assert!(!html.contains("starts on"));
        assert!(!html.contains("No next season is scheduled"));
    }

    #[test]
    fn mixed_activity_never_claims_a_universal_gap() {
        let active = ladder(vec![info(
            "Season 1",
            at(2027, 1, 1, 17, 0),
            None,
            SeasonPhase::Active,
        )]);
        let gap = ladder(vec![info(
            "Old Season",
            at(2026, 1, 1, 17, 0),
            Some(at(2026, 4, 1, 16, 0)),
            SeasonPhase::Ended,
        )]);
        let html = render(&[active, gap]).into_string();
        assert!(!html.contains("Ladders are between seasons"));
        assert!(!html.contains("No season is active"));
        assert!(!html.contains("No next season is scheduled"));
        assert!(html.contains("Season schedules vary"));
    }

    #[test]
    fn zero_ladders_render_the_picker_fallback() {
        let html = render(&[]).into_string();
        assert!(html.contains("See each ladder’s season picker for available seasons."));
        assert!(!html.contains("Ladders are between seasons"));
        assert!(!html.contains("No season is active"));
        assert!(!html.contains("No next season is scheduled"));
        assert!(!html.contains("Season schedules vary"));
    }

    #[test]
    fn fallback_and_vary_copy_are_verbatim() {
        // The fallback is one paragraph with no preceding sentence…
        assert_eq!(
            fallback().into_string(),
            "<p>See each ladder’s season picker for available seasons.</p>"
        );
        // …and the disagreement line is the same guidance, prefixed.
        let html = render(&[
            ladder(vec![info(
                "Season 1",
                at(2027, 1, 1, 17, 0),
                None,
                SeasonPhase::Active,
            )]),
            ladder(vec![info(
                "League Two S1",
                at(2027, 1, 1, 17, 0),
                None,
                SeasonPhase::Active,
            )]),
        ])
        .into_string();
        assert!(html.contains(
            "<p>Season schedules vary. See each ladder’s season picker for available seasons.</p>"
        ));
    }

    #[test]
    fn names_and_fallback_are_html_escaped() {
        // Season names are admin-entered data: Maud's interpolation escapes
        // them, so the raw name never reaches the page.
        let sneaky = "<script>alert('x')</script> & \"quoted\"";
        let active = ladder(vec![info(
            sneaky,
            at(2027, 1, 1, 17, 0),
            None,
            SeasonPhase::Active,
        )]);
        let html = render(&[active]).into_string();
        assert!(!html.contains("<script>"));
        assert!(!html.contains("\"quoted\""));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("&amp;"));
        // The fallback carries no admin-entered data at all: it is
        // exactly the fixed paragraph (pinned verbatim above), so no raw
        // name or attribute value can be injected through it.
        let fallback = fallback().into_string();
        assert!(!fallback.contains("<script>"));
        assert!(!fallback.contains('&'));
    }

    #[test]
    fn seasons_schedule_copy_is_branding_safe() {
        // The schedule copy joins the copy the DEV-1751 guards cover on the
        // served page; keep it free of the banned word here too.
        let html = render(&[ladder(vec![info(
            "Season 1",
            at(2027, 1, 1, 17, 0),
            None,
            SeasonPhase::Active,
        )])])
        .into_string();
        assert!(!html.contains("Arena"));
        assert!(!fallback().into_string().contains("Arena"));
    }
}
