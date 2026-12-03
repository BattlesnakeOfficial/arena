//! Go's `EmptyMap`: default snake placement, no food, no hooks.

use crate::board::place_snakes_automatically;
use crate::maps::meta::BoardSizes;
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{BoardState, MAX_SNAKES, RulesError};

/// Port of Go's `maps.EmptyMap`.
pub struct EmptyMap;

impl GameMap for EmptyMap {
    fn id(&self) -> &'static str {
        "empty"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Empty",
            author: "Battlesnake",
            description: "Default snake placement with no food",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[],
        }
    }

    /// Go `SetupBoard` = `NewBoardState` + `PlaceSnakesAutomatically` —
    /// the dispatch, so 9–16 snakes work through the layer — and NO
    /// food. More than `MaxPlayers` (16) snakes is Go's
    /// `ErrorTooManySnakes`, checked before any RNG use.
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
        let mut board = BoardState {
            turn: 0,
            width,
            height,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        };
        let mut rng = settings.rand_for(0);
        place_snakes_automatically(&mut *rng, &mut board, snake_ids)?;
        Ok(board)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::types::StandardSettings;

    fn settings() -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand: MapRand::Min,
        }
    }

    /// MinRand setup gives the same snakes as standard's (corners-first
    /// `(1,1)`/`(1,9)`, 3 segments) and NO food — in every frame
    /// forever, since both hooks are no-ops (Go's `EmptyMap` has no
    /// `PostUpdateBoard`).
    #[test]
    fn min_rand_setup_places_snakes_without_food() {
        let map = EmptyMap;
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let board = map.setup_board(11, 11, &ids, &settings()).unwrap();

        assert_eq!(board.snakes.len(), 2);
        assert_eq!(
            board.snakes[0].body,
            vec![crate::types::Point::new(1, 1); 3]
        );
        assert_eq!(
            board.snakes[1].body,
            vec![crate::types::Point::new(1, 9); 3]
        );
        assert!(board.food.is_empty());
        assert!(board.hazards.is_empty());
    }

    /// The default hooks are no-ops (inherited from the trait): food
    /// stays empty after a post-update call.
    #[test]
    fn default_hooks_are_noops() {
        let map = EmptyMap;
        let ids = vec!["s0".to_string()];
        let mut board = map.setup_board(11, 11, &ids, &settings()).unwrap();
        let s = settings();

        map.pre_update_board(&mut board, &s).unwrap();
        map.post_update_board(&mut board, &s).unwrap();

        assert!(board.food.is_empty());
        // Go's EmptyMap SetupBoard runs the dispatch too: 12 snakes on
        // 11x11 place (distributed arm), unlike place_snakes_fixed's 8.
        let ids: Vec<String> = (0..12).map(|i| format!("s{i}")).collect();
        let board = map.setup_board(11, 11, &ids, &settings()).unwrap();
        assert_eq!(board.snakes.len(), 12);
        assert!(board.food.is_empty());
    }
}
