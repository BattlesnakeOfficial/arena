//! Go's `RoyaleHazardsMap`: standard setup, then per-turn shrinking
//! hazards after the food hook.

use crate::board::create_default_board_state;
use crate::food;
use crate::maps::meta::{BoardSizes, TAG_HAZARD_PLACEMENT};
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::royale;
use crate::types::{BoardState, MAX_SNAKES, RulesError};

/// Port of Go's `maps.RoyaleHazardsMap`.
pub struct RoyaleMap;

impl GameMap for RoyaleMap {
    fn id(&self) -> &'static str {
        "royale"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Royale",
            author: "Battlesnake",
            description: "A map where hazards are generated every N turns",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: delegates to `StandardMap` (its
    /// `MaxPlayers = 16` refusal, then `CreateDefaultBoardState`).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        if snake_ids.len() > MAX_SNAKES {
            return Err(RulesError::TooManySnakes);
        }
        let mut rng = settings.rand_for(0);
        create_default_board_state(&mut *rng, width, height, snake_ids)
    }

    /// Go `PostUpdateBoard`: StandardMap's food first (a stream derived
    /// from the turn), then the shrinking hazards (a stream derived from
    /// turn 0 — regenerated identically every call, which is what makes
    /// the hazard region grow monotonically under real seeds).
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        let mut food_rng = settings.rand_for(board.turn);
        food::maybe_spawn_food(&mut *food_rng, board, &settings.standard);
        let mut hazard_rng = settings.rand_for(0);
        royale::populate_hazards(&mut *hazard_rng, board, settings.shrink_every_n_turns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::types::{Point, StandardSettings};
    use std::collections::BTreeSet;

    fn settings(rand: MapRand, shrink: i32) -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: shrink,
            rand,
        }
    }

    /// MinRand setup equals standard's (Go: SetupBoard delegates to
    /// StandardMap): snakes at `(1,1)`/`(1,9)`, food `{(0,2),(0,8),(5,5)}`.
    #[test]
    fn min_rand_setup_equals_standard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let board = RoyaleMap
            .setup_board(11, 11, &ids, &settings(MapRand::Min, 25))
            .unwrap();

        assert_eq!(board.snakes[0].body, vec![Point::new(1, 1); 3]);
        assert_eq!(board.snakes[1].body, vec![Point::new(1, 9); 3]);
        let food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(food.as_slice(), [(0, 2), (0, 8), (5, 5)]);
    }

    /// Royale-hook monotonicity, the core property: under
    /// `MapRand::Seeded(7)`, 100 successive `post_update_board` calls on
    /// an 11x11 board (chance 0, minimum 1) keep the ON-BOARD hazard set
    /// monotonically growing. Hazards stay empty while
    /// `board.turn + 1 < shrink_every_n_turns` (through
    /// `board.turn == shrink − 2`); the first non-empty set appears at
    /// `board.turn == shrink − 1`.
    #[test]
    fn royale_hook_hazards_grow_monotonically() {
        let shrink = 25;
        let mut board = BoardState {
            turn: 0,
            width: 11,
            height: 11,
            food: vec![Point::new(5, 5)],
            snakes: vec![],
            hazards: vec![],
        };
        let mut s = settings(MapRand::Seeded(7), shrink);
        s.standard.food_spawn_chance = 0;
        s.standard.minimum_food = 1;

        let on_board = |b: &BoardState| -> BTreeSet<(i32, i32)> {
            b.on_board_hazards().map(|p| (p.x, p.y)).collect()
        };

        let mut previous = on_board(&board);
        for turn in 0..100 {
            board.turn = turn;
            RoyaleMap.post_update_board(&mut board, &s).unwrap();
            let current = on_board(&board);

            // Empty through board.turn == shrink - 2; first non-empty at
            // board.turn == shrink - 1.
            if turn < shrink - 1 {
                assert!(
                    current.is_empty(),
                    "turn {turn}: hazards before first shrink"
                );
            } else if turn == shrink - 1 {
                assert!(!current.is_empty(), "turn {turn}: first shrink must land");
            }

            assert!(
                current.is_superset(&previous),
                "turn {turn}: hazard set shrank — monotonicity broken"
            );
            previous = current;
        }
    }

    /// The hook's `rand_for(0)` reaches the same stream the engine
    /// constructs: the hazard sets at the shrink turns equal
    /// `royale_hazard_stream_pinned`'s values for seed 7 (the pin lives
    /// in rules/src/royale.rs; its seed-7 anchors are the x=10 column at
    /// turn 25 and that plus the x=0 column at turn 50).
    #[test]
    fn royale_hook_matches_the_pinned_engine_stream() {
        let shrink = 25;
        for &(turn, expected_len) in &[(25usize, 11), (50, 22)] {
            let mut board = BoardState {
                turn: turn as i32 - 1,
                width: 11,
                height: 11,
                food: vec![],
                snakes: vec![],
                hazards: vec![],
            };
            let mut s = settings(MapRand::Seeded(7), shrink);
            s.standard.food_spawn_chance = 0;
            s.standard.minimum_food = 0;

            RoyaleMap.post_update_board(&mut board, &s).unwrap();

            let on_board: BTreeSet<(i32, i32)> =
                board.on_board_hazards().map(|p| (p.x, p.y)).collect();
            assert_eq!(
                on_board.len(),
                expected_len,
                "resolving turn {turn}: hazard count"
            );
            if turn == 25 {
                assert_eq!(
                    on_board,
                    (0..11).map(|y| (10, y)).collect::<BTreeSet<_>>(),
                    "turn 25: the x=10 column (the pin's seed-7 anchor)"
                );
            } else {
                // x=0 column + x=10 column.
                let expected: BTreeSet<(i32, i32)> =
                    (0..11).flat_map(|y| [(0, y), (10, y)]).collect();
                assert_eq!(on_board, expected, "turn 50: both edge columns");
            }
        }
    }
}
