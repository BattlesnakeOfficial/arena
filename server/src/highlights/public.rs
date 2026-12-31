//! The player view of the latest stored digest, served by
//! `GET /api/highlights` (DEV-3456).
//!
//! The stored item `text` and `subject` are never served. They name snakes
//! as they were when the digest was stored, so a deleted or renamed snake
//! would still show up; they can name a snake that was not in the linked
//! game; and they carry admin wording (Markdown, `(house)` tags, raw model
//! odds). Each sentence is written here instead, from the stored kind, game
//! and value plus the game's live roster.
//!
//! `text` is therefore written on each request and can change between two
//! reads of the same digest: names follow renames, and the "on turn" part
//! of `fumes` goes away once turn rows are pruned after 30 days.
//!
//! Visibility is also checked on each request: an item whose ladder is no
//! longer public, or whose game lost a seat to an account deletion, is
//! dropped.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use color_eyre::eyre::Context as _;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::types::SectionKind;
use crate::game_clips::GAME_CLIP_DEFAULT_TURNS;
use crate::placement::outright_winner;

/// The latest digest as players see it. Every key is always present; the
/// window is null only when no digest has been stored yet.
#[derive(Debug, Serialize)]
pub struct PublicHighlights {
    pub window_start: Option<DateTime<Utc>>,
    pub window_end: Option<DateTime<Utc>>,
    pub items: Vec<PublicHighlight>,
}

/// One watchable story. `(kind, game_id)` identifies it: a game can appear
/// under two kinds.
#[derive(Debug, Serialize)]
pub struct PublicHighlight {
    pub kind: &'static str,
    pub heading: &'static str,
    /// The ladder the game was played on.
    pub leaderboard_id: Uuid,
    pub leaderboard_name: String,
    pub game_id: Uuid,
    pub text: String,
    pub value: Option<f64>,
    /// The turn to start the replay from; null once turn rows are pruned.
    pub start_turn: Option<i32>,
}

/// One seat of a highlighted game. `name` is None for a deleted snake.
struct Seat {
    name: Option<String>,
    placement: Option<i32>,
    /// Had an entry on a (currently) public ladder before the window.
    on_public_ladder_before: bool,
}

/// The latest stored digest reduced to its publicly watchable games.
pub async fn latest_public_highlights(db: &PgPool) -> cja::Result<PublicHighlights> {
    let digest = sqlx::query!(
        r#"
        SELECT digest_id, window_start, window_end
        FROM highlight_digests
        ORDER BY window_end DESC
        LIMIT 1
        "#
    )
    .fetch_optional(db)
    .await
    .wrap_err("highlights: failed to load the latest digest")?;
    let Some(digest) = digest else {
        return Ok(PublicHighlights {
            window_start: None,
            window_end: None,
            items: Vec::new(),
        });
    };

    let rows = sqlx::query!(
        r#"
        SELECT s.kind, i.game_id AS "game_id!", i.value,
               l.leaderboard_id, l.name AS leaderboard_name, l.match_size,
               last.turn_number AS "last_turn?"
        FROM highlight_sections s
        JOIN highlight_items i USING (section_id)
        JOIN games g ON g.game_id = i.game_id AND g.status = 'finished'
        JOIN leaderboard_games lg ON lg.game_id = g.game_id
        JOIN leaderboards l
          ON l.leaderboard_id = lg.leaderboard_id AND l.visibility = 'public'
        LEFT JOIN LATERAL (
            SELECT t.turn_number FROM turns t
            WHERE t.game_id = g.game_id AND t.frame_data IS NOT NULL
            ORDER BY t.turn_number DESC LIMIT 1
        ) last ON TRUE
        WHERE s.digest_id = $1
        ORDER BY s.position, i.position
        "#,
        digest.digest_id
    )
    .fetch_all(db)
    .await
    .wrap_err("highlights: failed to load public items")?;

    let mut seats_by_game: HashMap<Uuid, Vec<Seat>> = HashMap::new();
    if !rows.is_empty() {
        let game_ids: Vec<Uuid> = rows.iter().map(|row| row.game_id).collect();
        let seat_rows = sqlx::query!(
            r#"
            SELECT gb.game_id, gb.placement,
                   CASE WHEN b.deleted_at IS NULL THEN b.name END AS "name?",
                   (b.battlesnake_id IN (
                       SELECT older.battlesnake_id FROM leaderboard_entries older
                       JOIN leaderboards older_l
                         ON older_l.leaderboard_id = older.leaderboard_id
                        AND older_l.visibility = 'public'
                       WHERE older.created_at < $2
                   )) AS "on_public_ladder_before!"
            FROM game_battlesnakes gb
            LEFT JOIN leaderboard_entries le
              ON le.leaderboard_entry_id = gb.leaderboard_entry_id
            JOIN battlesnakes b
              ON b.battlesnake_id = COALESCE(gb.battlesnake_id, le.battlesnake_id)
            WHERE gb.game_id = ANY($1)
            ORDER BY gb.game_id, gb.created_at, gb.game_battlesnake_id
            "#,
            &game_ids,
            digest.window_start
        )
        .fetch_all(db)
        .await
        .wrap_err("highlights: failed to load seats")?;
        for row in seat_rows {
            seats_by_game.entry(row.game_id).or_default().push(Seat {
                name: row.name,
                placement: row.placement,
                on_public_ladder_before: row.on_public_ladder_before,
            });
        }
    }

    let mut served: HashSet<(&'static str, Uuid)> = HashSet::new();
    let mut items = Vec::new();
    for row in rows {
        let Some(kind) = SectionKind::parse(&row.kind) else {
            tracing::warn!(kind = %row.kind, "highlights: unknown section kind in storage");
            continue;
        };
        // By reference: one game can serve items of two kinds.
        let Some(seats) = seats_by_game.get(&row.game_id) else {
            continue;
        };
        // Deleting an account deletes its seats, so a short roster means a
        // player is gone and the sentence could misdescribe the game.
        if !usize::try_from(row.match_size).is_ok_and(|size| seats.len() >= size) {
            continue;
        }
        let Some(text) = public_text(kind, row.value, row.last_turn, seats) else {
            continue;
        };
        // The photo finish detector stores one row per loser, so a game can
        // be stored twice under one kind.
        if !served.insert((kind.as_str(), row.game_id)) {
            continue;
        }
        items.push(PublicHighlight {
            kind: kind.as_str(),
            heading: kind.heading(),
            leaderboard_id: row.leaderboard_id,
            leaderboard_name: row.leaderboard_name,
            game_id: row.game_id,
            text,
            value: match kind {
                SectionKind::Throne | SectionKind::Newcomers => None,
                _ => row.value,
            },
            start_turn: row
                .last_turn
                .map(|turn| (turn - (GAME_CLIP_DEFAULT_TURNS - 1)).max(0)),
        });
    }

    Ok(PublicHighlights {
        window_start: Some(digest.window_start),
        window_end: Some(digest.window_end),
        items,
    })
}

/// The player sentence, or None when this item is not public.
///
/// No `_` arm: a new kind must not compile until someone decides whether
/// players may see it.
fn public_text(
    kind: SectionKind,
    value: Option<f64>,
    last_turn: Option<i32>,
    seats: &[Seat],
) -> Option<String> {
    let winner = outright_winner(seats, |seat| seat.placement);
    // Everyone placed first, shared or not. Two or more is a draw, so this
    // never means "won"; that is `outright_winner`'s job.
    let placed_first: Vec<&str> = seats
        .iter()
        .filter(|seat| seat.placement == Some(1))
        .map(display_name)
        .collect();

    match kind {
        // Always nameless: the digest stores the new #1's name, not its ID.
        // Names are not unique across players, and the new #1 may not have
        // played in the linked game.
        SectionKind::Throne => Some("The ladder had a new #1 after this game.".to_string()),
        SectionKind::Newcomers => {
            let winner = winner?;
            let name = winner.name.as_deref()?;
            (!winner.on_public_ladder_before).then(|| {
                format!("{name} is new on the public ladders. This was its first win there.")
            })
        }
        SectionKind::Upsets => {
            let winner = display_name(winner?);
            let others: Vec<&str> = seats
                .iter()
                .filter(|seat| seat.placement != Some(1))
                .map(display_name)
                .collect();
            let chance = chance(value?);
            Some(format!(
                "{winner} beat {} with {} {chance} chance of winning.",
                join_names(&others),
                article(&chance)
            ))
        }
        SectionKind::PhotoFinishes => Some(format!(
            "{} won a last-turn head-to-head on turn {:.0}, longer by one.",
            display_name(winner?),
            value?
        )),
        SectionKind::MutualDestruction => {
            let turn = value?;
            (placed_first.len() >= 2).then(|| {
                format!(
                    "Nobody survived: {} went out together on turn {turn:.0}.",
                    join_names(&placed_first)
                )
            })
        }
        SectionKind::Fumes => {
            let name = display_name(winner?);
            let health = value?;
            Some(match last_turn {
                Some(turn) => format!("{name} won on turn {turn} with {health:.0} health left."),
                None => format!("{name} won with {health:.0} health left."),
            })
        }
        SectionKind::HatTricks => {
            let name = display_name(winner?);
            // The detector stores 0 when it doesn't know the final turn.
            let turns = value.filter(|turns| *turns > 0.0)?;
            Some(format!(
                "{name} eliminated all three opponents in a {turns:.0}-turn game."
            ))
        }
        SectionKind::Marathons => {
            let turns = value?;
            match winner {
                Some(winner) => Some(format!(
                    "{} won after {turns:.0} turns.",
                    display_name(winner)
                )),
                None => (placed_first.len() >= 2)
                    .then(|| format!("{} drew after {turns:.0} turns.", join_names(&placed_first))),
            }
        }
        // Summaries of many games: these items link to no single game, so
        // there is no sentence to write about one.
        SectionKind::Movers
        | SectionKind::Chicken
        | SectionKind::Streaks
        | SectionKind::Rivalries => None,
        // Admin-only: lists snakes that crash at the start, and an internal
        // model constant.
        SectionKind::OpsFootnote | SectionKind::Calibration => None,
    }
}

/// The seat's current name, or the site's wording for a deleted snake.
fn display_name(seat: &Seat) -> &str {
    seat.name.as_deref().unwrap_or("Deleted snake")
}

/// `A`, `A and B`, `A, B and C`.
fn join_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_string(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

/// A 0 to 1 probability as a player reads it.
fn chance(p: f64) -> String {
    if p < 0.001 {
        "less than 0.1%".to_string()
    } else {
        format!("{:.1}%", p * 100.0)
    }
}

/// "a" or "an" for a formatted [`chance`]: "an 8.0%", "an 11.3%", "a 5.0%".
fn article(chance: &str) -> &'static str {
    if ["8", "11.", "18."]
        .iter()
        .any(|spoken_vowel| chance.starts_with(spoken_vowel))
    {
        "an"
    } else {
        "a"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(name: &str, placement: i32) -> Seat {
        Seat {
            name: Some(name.to_string()),
            placement: Some(placement),
            on_public_ladder_before: false,
        }
    }

    fn deleted(placement: i32) -> Seat {
        Seat {
            name: None,
            placement: Some(placement),
            on_public_ladder_before: false,
        }
    }

    fn duel() -> Vec<Seat> {
        vec![seat("Loser", 2), seat("Winner", 1)]
    }

    fn four() -> Vec<Seat> {
        vec![
            seat("Bee", 2),
            seat("Winner", 1),
            seat("Cat", 3),
            seat("Dog", 4),
        ]
    }

    fn draw() -> Vec<Seat> {
        vec![seat("Ant", 1), seat("Bee", 1)]
    }

    const SERVED: [SectionKind; 8] = [
        SectionKind::Throne,
        SectionKind::Newcomers,
        SectionKind::Upsets,
        SectionKind::PhotoFinishes,
        SectionKind::MutualDestruction,
        SectionKind::Fumes,
        SectionKind::HatTricks,
        SectionKind::Marathons,
    ];

    #[test]
    fn each_served_kind_has_its_exact_sentence() {
        for (kind, value, last_turn, seats, want) in [
            (
                SectionKind::Throne,
                None,
                Some(90),
                duel(),
                "The ladder had a new #1 after this game.",
            ),
            (
                SectionKind::Newcomers,
                None,
                Some(90),
                duel(),
                "Winner is new on the public ladders. This was its first win there.",
            ),
            (
                SectionKind::Upsets,
                Some(0.0498),
                Some(90),
                duel(),
                "Winner beat Loser with a 5.0% chance of winning.",
            ),
            (
                SectionKind::Upsets,
                Some(0.0801),
                Some(90),
                four(),
                "Winner beat Bee, Cat and Dog with an 8.0% chance of winning.",
            ),
            (
                SectionKind::Upsets,
                Some(0.0004),
                Some(90),
                duel(),
                "Winner beat Loser with a less than 0.1% chance of winning.",
            ),
            (
                SectionKind::PhotoFinishes,
                Some(853.0),
                Some(853),
                duel(),
                "Winner won a last-turn head-to-head on turn 853, longer by one.",
            ),
            (
                SectionKind::MutualDestruction,
                Some(412.0),
                Some(412),
                draw(),
                "Nobody survived: Ant and Bee went out together on turn 412.",
            ),
            (
                SectionKind::Fumes,
                Some(2.0),
                Some(310),
                duel(),
                "Winner won on turn 310 with 2 health left.",
            ),
            (
                SectionKind::Fumes,
                Some(2.0),
                None,
                duel(),
                "Winner won with 2 health left.",
            ),
            (
                SectionKind::HatTricks,
                Some(275.0),
                Some(275),
                four(),
                "Winner eliminated all three opponents in a 275-turn game.",
            ),
            (
                SectionKind::Marathons,
                Some(1204.0),
                Some(1204),
                duel(),
                "Winner won after 1204 turns.",
            ),
            (
                SectionKind::Marathons,
                Some(1204.0),
                Some(1204),
                draw(),
                "Ant and Bee drew after 1204 turns.",
            ),
        ] {
            let text = public_text(kind, value, last_turn, &seats);
            assert_eq!(text.as_deref(), Some(want), "{kind:?}");
        }
    }

    #[test]
    fn served_sentences_carry_no_admin_wording() {
        for kind in SERVED {
            for seats in [duel(), four(), draw()] {
                let Some(text) = public_text(kind, Some(0.5), Some(90), &seats) else {
                    continue;
                };
                for admin in ["**", "(house)", "raw model", "timed out"] {
                    assert!(!text.contains(admin), "{kind:?}: {text}");
                }
            }
        }
    }

    #[test]
    fn unserved_kinds_have_no_sentence_even_with_a_full_roster() {
        for kind in [
            SectionKind::OpsFootnote,
            SectionKind::Calibration,
            SectionKind::Movers,
            SectionKind::Chicken,
            SectionKind::Streaks,
            SectionKind::Rivalries,
        ] {
            assert_eq!(
                public_text(kind, Some(12.0), Some(90), &four()),
                None,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn throne_is_the_same_nameless_sentence_for_every_roster() {
        for seats in [duel(), vec![deleted(1), seat("Loser", 2)], draw()] {
            assert_eq!(
                public_text(SectionKind::Throne, None, Some(90), &seats).as_deref(),
                Some("The ladder had a new #1 after this game.")
            );
        }
    }

    #[test]
    fn newcomers_need_a_live_winner_with_no_earlier_entry() {
        let gone = [deleted(1), seat("Loser", 2)];
        assert_eq!(public_text(SectionKind::Newcomers, None, None, &gone), None);

        let mut returning = duel();
        returning[1].on_public_ladder_before = true;
        assert_eq!(
            public_text(SectionKind::Newcomers, None, None, &returning),
            None
        );

        // Only the winner's history counts.
        let mut veteran_loser = duel();
        veteran_loser[0].on_public_ladder_before = true;
        assert!(public_text(SectionKind::Newcomers, None, None, &veteran_loser).is_some());
    }

    #[test]
    fn deleted_snakes_are_named_deleted_snake() {
        assert_eq!(
            public_text(
                SectionKind::Upsets,
                Some(0.25),
                None,
                &[seat("Winner", 1), deleted(2)]
            )
            .as_deref(),
            Some("Winner beat Deleted snake with a 25.0% chance of winning.")
        );
    }

    #[test]
    fn a_missing_winner_or_value_drops_the_item() {
        for kind in [
            SectionKind::Newcomers,
            SectionKind::Upsets,
            SectionKind::PhotoFinishes,
            SectionKind::Fumes,
            SectionKind::HatTricks,
        ] {
            assert_eq!(
                public_text(kind, Some(3.0), Some(90), &draw()),
                None,
                "{kind:?} without an outright winner"
            );
        }
        for kind in [
            SectionKind::Upsets,
            SectionKind::PhotoFinishes,
            SectionKind::Fumes,
            SectionKind::HatTricks,
            SectionKind::Marathons,
        ] {
            assert_eq!(
                public_text(kind, None, Some(90), &duel()),
                None,
                "{kind:?} without a value"
            );
        }
        // Mutual destruction needs a shared first place and a turn.
        assert_eq!(
            public_text(SectionKind::MutualDestruction, None, Some(90), &draw()),
            None
        );
        assert_eq!(
            public_text(SectionKind::MutualDestruction, Some(9.0), Some(90), &duel()),
            None
        );
        // Nobody placed at all.
        let unplaced = [Seat {
            name: Some("Ant".to_string()),
            placement: None,
            on_public_ladder_before: false,
        }];
        assert_eq!(
            public_text(SectionKind::Marathons, Some(9.0), Some(90), &unplaced),
            None
        );
    }

    #[test]
    fn hat_trick_with_an_unknown_turn_is_dropped() {
        assert_eq!(
            public_text(SectionKind::HatTricks, Some(0.0), None, &four()),
            None
        );
        assert!(public_text(SectionKind::HatTricks, Some(1.0), None, &four()).is_some());
    }

    #[test]
    fn names_join_as_a_sentence() {
        assert_eq!(join_names(&["A"]), "A");
        assert_eq!(join_names(&["A", "B"]), "A and B");
        assert_eq!(join_names(&["A", "B", "C"]), "A, B and C");
    }

    #[test]
    fn chance_formats_and_picks_its_article() {
        for (p, text, a) in [
            (0.0498, "5.0%", "a"),
            (0.0004, "less than 0.1%", "a"),
            (0.001, "0.1%", "a"),
            (0.011, "1.1%", "a"),
            (0.018, "1.8%", "a"),
            (0.08, "8.0%", "an"),
            (0.113, "11.3%", "an"),
            (0.181, "18.1%", "an"),
            (0.81, "81.0%", "an"),
        ] {
            assert_eq!(chance(p), text);
            assert_eq!(article(&chance(p)), a, "{text}");
        }
    }
}
