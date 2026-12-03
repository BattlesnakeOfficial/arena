//! Go's `StandardMap`: standard placement (through DEV-2788's dispatch)
//! plus the per-turn food hook.

use crate::board::create_default_board_state;
use crate::food;
use crate::maps::meta::BoardSizes;
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{BoardState, MAX_SNAKES, RulesError};

/// Port of Go's `maps.StandardMap`.
pub struct StandardMap;

impl GameMap for StandardMap {
    fn id(&self) -> &'static str {
        "standard"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Standard",
            author: "Battlesnake",
            description: "Standard snake placement and food spawning",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[],
        }
    }

    /// Go `SetupBoard`: `settings.GetRand(0)` then
    /// `CreateDefaultBoardState` (snakes through the placement dispatch,
    /// then automatic food). More than `MaxPlayers` (16) snakes is
    /// Go's `ErrorTooManySnakes`, checked before any RNG use.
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

    /// Go `PostUpdateBoard`: `settings.GetRand(turn)` then
    /// `checkFoodNeedingPlacement` + `placeFoodRandomly` — the same
    /// algorithm arena's `rules::food::maybe_spawn_food` already ports
    /// (same `(100 − intn(100)) < chance` roll, same unoccupied shuffle).
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        let mut rng = settings.rand_for(board.turn);
        food::maybe_spawn_food(&mut *rng, board, &settings.standard);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::shuffle_slice;
    use crate::maps::{MapRand, MapSettings};
    use crate::types::StandardSettings;

    fn settings(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand,
        }
    }

    /// MinRand setup on 11x11 with 2 snakes: corners-first placement at
    /// `(1,1)`/`(1,9)` (Go's `rand.Intn(2) == 0` → corners first,
    /// MinRand's intn → 0 → first corner and first cardinal), 3 stacked
    /// body segments, and Go's fixed food `{(0,2),(0,8),(5,5)}`.
    #[test]
    fn min_rand_setup_board() {
        let map = StandardMap;
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let board = map
            .setup_board(11, 11, &ids, &settings(MapRand::Min))
            .unwrap();

        assert_eq!(board.snakes.len(), 2);
        let s0 = &board.snakes[0];
        assert_eq!(s0.id, "s0");
        assert_eq!(s0.body, vec![crate::types::Point::new(1, 1); 3]);
        assert_eq!(s0.health, 100);
        let s1 = &board.snakes[1];
        assert_eq!(s1.id, "s1");
        assert_eq!(s1.body, vec![crate::types::Point::new(1, 9); 3]);

        let food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(food.as_slice(), [(0, 2), (0, 8), (5, 5)]);
    }

    /// `post_update_board` with `minimum_food: 3` on an empty-food board
    /// spawns 3 (the column-major first-free cells under MinRand: no
    /// shuffle, first three unoccupied points in enumeration order).
    #[test]
    fn min_rand_post_update_spawns_minimum_food() {
        let map = StandardMap;
        let mut board = BoardState {
            turn: 3,
            width: 11,
            height: 11,
            food: vec![],
            snakes: vec![],
            hazards: vec![],
        };
        let mut s = settings(MapRand::Min);
        s.standard.minimum_food = 3;

        map.post_update_board(&mut board, &s).unwrap();

        // Column-major enumeration of an empty 11x11 board: (0,0), (0,1),
        // (0,2) — the first three free cells.
        let food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(food.as_slice(), [(0, 0), (0, 1), (0, 2)]);
    }

    /// `post_update_board` at minimum and chance 0 is a no-op.
    #[test]
    fn min_rand_post_update_at_minimum_is_noop() {
        let map = StandardMap;
        let mut board = BoardState {
            turn: 1,
            width: 11,
            height: 11,
            food: vec![crate::types::Point::new(5, 5)],
            snakes: vec![],
            hazards: vec![],
        };
        let mut s = settings(MapRand::Min);
        s.standard.minimum_food = 1;
        s.standard.food_spawn_chance = 0;

        map.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.food, vec![crate::types::Point::new(5, 5)]);
    }

    /// MinRand's chance roll never fires (100 − 0 = 100 < chance is
    /// false for any chance ≤ 100); MaxRand's fires every turn
    /// (100 − 99 = 1 < 15).
    #[test]
    fn chance_roll_extremes() {
        let map = StandardMap;
        let board = || BoardState {
            turn: 0,
            width: 11,
            height: 11,
            food: vec![],
            snakes: vec![],
            hazards: vec![],
        };

        let mut b = board();
        let mut s = settings(MapRand::Min);
        s.standard.minimum_food = 0;
        s.standard.food_spawn_chance = 15;
        map.post_update_board(&mut b, &s).unwrap();
        assert!(b.food.is_empty(), "MinRand: roll must never fire");

        let mut b = board();
        let mut s = settings(MapRand::Max);
        s.standard.minimum_food = 0;
        s.standard.food_spawn_chance = 15;
        map.post_update_board(&mut b, &s).unwrap();
        assert_eq!(b.food.len(), 1, "MaxRand: roll must fire");
    }

    /// The hook derives its RNG from the turn (Go's
    /// `settings.GetRand(turn)`): under MinRand both turns behave the
    /// same (the same double answers every call), and the frame-0 setup
    /// RNG (`rand_for(0)`) is distinct from a seeded turn-N stream —
    /// exercised via the integration fixtures.
    #[test]
    fn setup_uses_rand_for_zero() {
        // A sanity echo of the dispatch path: 12 snakes on 11x11 place
        // through the distributed arm (coverage of the dispatch itself
        // lives in board.rs).
        let map = StandardMap;
        let ids: Vec<String> = (0..12).map(|i| format!("s{i}")).collect();
        let board = map
            .setup_board(11, 11, &ids, &settings(MapRand::Min))
            .unwrap();
        assert_eq!(board.snakes.len(), 12);
        // 12 per-snake food + center = 13 (11x11 is not a small board).
        assert_eq!(board.food.len(), 13);
    }

    /// shuffle_slice is exercised via the map layer here only as an
    /// import sanity; its stream tests live in rng.rs.
    #[test]
    fn rng_import_sanity() {
        let mut items = [1, 2, 3];
        let mut rng = crate::maps::MinRand;
        shuffle_slice(&mut rng, &mut items);
        assert_eq!(items, [1, 2, 3]);
    }
}
