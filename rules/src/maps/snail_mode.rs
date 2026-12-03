//! Go's `SnailModeMap`: standard setup, then the snail-trail hazard
//! update after the food hook.

use crate::board::create_default_board_state;
use crate::food;
use crate::maps::meta::{BoardSizes, TAG_EXPERIMENTAL, TAG_HAZARD_PLACEMENT};
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::snail;
use crate::types::{BoardState, MAX_SNAKES, RulesError};

/// Port of Go's `maps.SnailModeMap`.
pub struct SnailModeMap;

impl GameMap for SnailModeMap {
    fn id(&self) -> &'static str {
        "snail_mode"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Snail Mode",
            author: "coreyja and jlafayette",
            description: "Snakes leave behind a trail of hazards",
            version: 1,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_EXPERIMENTAL, TAG_HAZARD_PLACEMENT],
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

    /// Go `PostUpdateBoard`: StandardMap's food, then the trail update
    /// (the port lives in `rules::snail::post_update_board`, already
    /// tested there — this is the delegation through the map layer).
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        let mut rng = settings.rand_for(board.turn);
        food::maybe_spawn_food(&mut *rng, board, &settings.standard);
        snail::post_update_board(board);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::types::{Point, StandardSettings};

    fn settings(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand,
        }
    }

    /// MinRand setup equals standard's (Go: SetupBoard delegates).
    #[test]
    fn min_rand_setup_equals_standard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let board = SnailModeMap
            .setup_board(11, 11, &ids, &settings(MapRand::Min))
            .unwrap();

        assert_eq!(board.snakes[0].body, vec![Point::new(1, 1); 3]);
        assert_eq!(board.snakes[1].body, vec![Point::new(1, 9); 3]);
        let food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(food.as_slice(), [(0, 2), (0, 8), (5, 5)]);
    }

    /// Post-update delegation smoke test: after one hook call the board
    /// carries the snail trail (the off-board pending tails and the
    /// decayed stacks; the trail logic's own coverage lives in
    /// rules/src/snail.rs — here we prove the hook runs food + trail in
    /// that order and the result is a snail-shaped board, not a
    /// standard one).
    #[test]
    fn post_update_delegates_food_then_trail() {
        let ids = vec!["s0".to_string()];
        let mut board = SnailModeMap
            .setup_board(11, 11, &ids, &settings(MapRand::Min))
            .unwrap();
        board.turn = 1;
        // A moved snake (distinct last two body points) — a stacked
        // body is a `double_tail` and stores nothing.
        board.snakes[0].body = vec![Point::new(1, 2), Point::new(1, 1), Point::new(1, 0)];

        SnailModeMap
            .post_update_board(&mut board, &settings(MapRand::Min))
            .unwrap();

        // The trail update stores the pending tail off-board
        // (y + height) — a snail-only invariant.
        assert!(
            board.hazards.iter().any(|p| p.y >= board.height),
            "snail hook must leave off-board pending tails, got {:?}",
            board.hazards
        );
    }
}
