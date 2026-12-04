//! Go's rivers-and-bridges fixed-layout hazard maps
//! (maps/rivers_and_bridges.go at rules 87e094e): `hz_rivers_bridges`
//! (11x11, 1–8 players), `hz_rivers_bridges_lg` (19x19, 1–12) and
//! `hz_rivers_bridges_xl` (25x25, 1–12), plus the islands variants
//! `hz_islands_bridges` (11x11, 1–4) and `hz_islands_bridges_lg`
//! (19x19, 1–16) — all five share the family functions below.
//!
//! Setup = `Meta().Validate` → quadrant snake placement → fixed hazards
//! → `maps.PlaceFoodFixed`; post-update = standard food that never
//! spawns on a hazard (`GetUnoccupiedPoints(board, false, true)`); the
//! hazards are static.
//!
//! Hazard order is observable — it is the wire order of
//! `board.hazards` — so the tables below list the points in Go's exact
//! order, never sorted. Start-position order within each quadrant is
//! observable too: it decides which point `RandomPositionBucket::take`'s
//! index draw picks.

use crate::board::get_unoccupied_points;
use crate::food;
use crate::maps::helpers;
use crate::maps::meta::{
    BoardSizes, TAG_FOOD_PLACEMENT, TAG_HAZARD_PLACEMENT, TAG_SNAKE_PLACEMENT,
};
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{BoardState, Point, RulesError};

/// `Point { x, y }` literal shorthand for the const tables below.
const fn p(x: i32, y: i32) -> Point {
    Point { x, y }
}

/// Go's `setupRiverAndBridgesBoard`: validate, then — with the one
/// `settings.rand_for(0)` RNG, Go's `settings.GetRand(0)` — quadrant
/// placement, the fixed hazards, and `maps.PlaceFoodFixed`, in that
/// order (the shared RNG is load-bearing: placement and food draw from
/// the same stream).
pub(crate) fn setup_rivers_and_bridges_board(
    meta: &MapMeta,
    start_positions: &[&[Point]],
    hazards: &[Point],
    width: i32,
    height: i32,
    snake_ids: &[String],
    settings: &MapSettings,
) -> Result<BoardState, RulesError> {
    meta.validate(width, height, snake_ids.len())?;

    let mut board = BoardState {
        turn: 0,
        width,
        height,
        food: Vec::new(),
        snakes: Vec::new(),
        hazards: Vec::new(),
    };

    let mut rng = settings.rand_for(0);
    helpers::place_snakes_in_quadrants(&mut *rng, &mut board, snake_ids, start_positions)?;
    board.hazards.extend_from_slice(hazards);
    helpers::place_food_fixed(&mut *rng, &mut board)?;

    Ok(board)
}

/// Go's `placeRiverAndBridgesFood`: the standard per-turn food rule,
/// but over the hazard-excluding unoccupied set
/// (`get_unoccupied_points(board, false, true)` — Go's
/// `GetUnoccupiedPoints(lastBoardState, false, true)`), so food never
/// spawns on a river.
pub(crate) fn place_rivers_and_bridges_food(board: &mut BoardState, settings: &MapSettings) {
    let mut rng = settings.rand_for(board.turn);
    let n = food::food_needed(&mut *rng, board, &settings.standard);
    if n > 0 {
        let pts = get_unoccupied_points(board, false, true);
        food::place_food_randomly_at_positions(&mut *rng, board, n, pts);
    }
}

/// Go's `riversAndBridgesMediumStartPositions` — the 11x11 quadrant
/// start points, in Go's exact order.
const MEDIUM_START_POSITIONS: [&[Point]; 4] = [
    &[p(1, 1), p(3, 3)],
    &[p(9, 9), p(7, 7)],
    &[p(1, 9), p(3, 9)],
    &[p(9, 1), p(7, 3)],
];

/// Go's `riversAndBridgesMediumHazards` — 17 points, Go's exact order:
/// a lake of hazard at the centre with rivers in the cardinal
/// directions, bridges at (5,2), (5,8), (2,5) and (8,5).
///
/// ```text
/// .....#.....
/// .....#.....
/// ...........
/// .....#.....
/// .....#.....
/// ##.#####.##
/// .....#.....
/// .....#.....
/// ...........
/// .....#.....
/// .....#.....
/// ```
const MEDIUM_HAZARDS: &[Point] = &[
    p(5, 10),
    p(5, 9),
    p(5, 7),
    p(5, 6),
    p(5, 5),
    p(5, 4),
    p(5, 3),
    p(5, 0),
    p(5, 1),
    p(6, 5),
    p(7, 5),
    p(9, 5),
    p(10, 5),
    p(4, 5),
    p(3, 5),
    p(1, 5),
    p(0, 5),
];

/// Go's `riversAndBridgesLargeStartPositions` — the 19x19 quadrant
/// start points, in Go's exact order.
const LARGE_START_POSITIONS: [&[Point]; 4] = [
    &[p(1, 1), p(5, 1), p(1, 5), p(5, 5)],
    &[p(17, 1), p(17, 5), p(13, 5), p(13, 1)],
    &[p(1, 17), p(5, 17), p(1, 13), p(5, 13)],
    &[p(17, 17), p(17, 13), p(13, 17), p(13, 13)],
];

/// Go's `riversAndBridgesLargeHazards` — 37 points, Go's exact order:
/// bridges at (9,3), (9,15), (4,9) and (14,9).
///
/// ```text
/// .........#.........
/// .........#.........
/// .........#.........
/// ...................
/// .........#.........
/// .........#.........
/// .........#.........
/// .........#.........
/// ........###........
/// ####.#########.####
/// ........###........
/// .........#.........
/// .........#.........
/// .........#.........
/// .........#.........
/// ...................
/// .........#.........
/// .........#.........
/// .........#.........
/// ```
const LARGE_HAZARDS: &[Point] = &[
    p(9, 0),
    p(9, 1),
    p(9, 2),
    p(9, 5),
    p(9, 6),
    p(9, 7),
    p(9, 9),
    p(9, 8),
    p(9, 10),
    p(9, 12),
    p(9, 11),
    p(9, 13),
    p(9, 14),
    p(9, 16),
    p(9, 17),
    p(9, 18),
    p(0, 9),
    p(2, 9),
    p(1, 9),
    p(3, 9),
    p(5, 9),
    p(6, 9),
    p(7, 9),
    p(8, 9),
    p(10, 9),
    p(13, 9),
    p(12, 9),
    p(11, 9),
    p(15, 9),
    p(16, 9),
    p(17, 9),
    p(18, 9),
    p(9, 4),
    p(8, 10),
    p(8, 8),
    p(10, 8),
    p(10, 10),
];

/// Go's `riversAndBridgesExtraLargeStartPositions` — the 25x25 quadrant
/// start points, in Go's exact order.
const EXTRA_LARGE_START_POSITIONS: [&[Point]; 4] = [
    &[p(1, 1), p(9, 9), p(9, 1), p(1, 9)],
    &[p(23, 23), p(15, 15), p(23, 15), p(15, 23)],
    &[p(15, 1), p(15, 9), p(23, 9), p(23, 1)],
    &[p(9, 23), p(1, 23), p(9, 15), p(1, 15)],
];

/// Go's `riversAndBridgesExtraLargeHazards` — 53 points, Go's exact
/// order: bridges at (12,1), (12,7), (12,17), (12,23), (1,12), (7,12),
/// (17,12), (23,12).
///
/// ```text
/// ............#............
/// .........................
/// ............#............
/// ............#............
/// ............#............
/// ............#............
/// ............#............
/// .........................
/// ............#............
/// ............#............
/// ...........###...........
/// ..........#####..........
/// #.#####.#########.#####.#
/// ..........#####..........
/// ...........###...........
/// ............#............
/// ............#............
/// .........................
/// ............#............
/// ............#............
/// ............#............
/// ............#............
/// ............#............
/// .........................
/// ............#............
/// ```
const EXTRA_LARGE_HAZARDS: &[Point] = &[
    p(12, 24),
    p(12, 21),
    p(12, 20),
    p(12, 19),
    p(12, 18),
    p(12, 15),
    p(12, 14),
    p(12, 13),
    p(12, 12),
    p(12, 11),
    p(12, 10),
    p(12, 9),
    p(12, 5),
    p(12, 4),
    p(12, 3),
    p(12, 0),
    p(0, 12),
    p(3, 12),
    p(4, 12),
    p(5, 12),
    p(6, 12),
    p(9, 12),
    p(10, 12),
    p(11, 12),
    p(13, 12),
    p(14, 12),
    p(15, 12),
    p(18, 12),
    p(20, 12),
    p(19, 12),
    p(21, 12),
    p(24, 12),
    p(11, 14),
    p(10, 13),
    p(11, 13),
    p(10, 11),
    p(11, 11),
    p(11, 10),
    p(13, 10),
    p(14, 11),
    p(13, 11),
    p(13, 13),
    p(14, 13),
    p(13, 14),
    p(12, 6),
    p(12, 2),
    p(2, 12),
    p(22, 12),
    p(12, 22),
    p(16, 12),
    p(12, 8),
    p(8, 12),
    p(12, 16),
];

/// Go's `islandsAndBridgesMediumStartPositions` — the 11x11 quadrant
/// start points, in Go's exact order. Only 2 points per quadrant
/// (8 total) while `Meta().Validate` caps players at 4, so the buckets
/// never fill.
const ISLANDS_MEDIUM_START_POSITIONS: [&[Point]; 4] = [
    &[p(3, 1), p(1, 3)],
    &[p(9, 7), p(7, 9)],
    &[p(3, 9), p(1, 7)],
    &[p(7, 1), p(9, 3)],
];

/// Go's `islandsAndBridgesMediumHazards` — 37 points, Go's exact order:
/// the edge rivers plus centre lake of the rivers medium map, with the
/// corners blocked and 1-square bridges at (2,5) and (8,5) on the
/// horizontal river and (5,2) and (5,8) on the vertical one.
///
/// ```text
/// ##..###..##
/// #....#....#
/// ...........
/// .....#.....
/// #....#....#
/// ##.#####.##
/// #....#....#
/// .....#.....
/// ...........
/// #....#....#
/// ##..###..##
/// ```
const ISLANDS_MEDIUM_HAZARDS: &[Point] = &[
    p(5, 10),
    p(5, 9),
    p(5, 7),
    p(5, 6),
    p(5, 5),
    p(5, 4),
    p(5, 3),
    p(5, 0),
    p(5, 1),
    p(6, 5),
    p(7, 5),
    p(9, 5),
    p(10, 5),
    p(4, 5),
    p(3, 5),
    p(1, 5),
    p(0, 5),
    p(1, 10),
    p(9, 10),
    p(1, 0),
    p(9, 0),
    p(10, 1),
    p(10, 0),
    p(10, 10),
    p(10, 9),
    p(0, 10),
    p(0, 9),
    p(0, 1),
    p(0, 0),
    p(0, 6),
    p(0, 4),
    p(10, 6),
    p(10, 4),
    p(6, 10),
    p(4, 10),
    p(6, 0),
    p(4, 0),
];

/// Go's `islandsAndBridgesLargeStartPositions` — the 19x19 quadrant
/// start points, in Go's exact order (4 per quadrant, 16 total —
/// exactly the map's player cap, so a full 16-snake game uses the
/// map's own starts, never general placement).
const ISLANDS_LARGE_START_POSITIONS: [&[Point]; 4] = [
    &[p(2, 2), p(2, 6), p(6, 2), p(6, 6)],
    &[p(12, 2), p(16, 2), p(16, 6), p(12, 6)],
    &[p(16, 16), p(16, 12), p(12, 12), p(12, 16)],
    &[p(2, 16), p(6, 16), p(6, 12), p(2, 12)],
];

/// Go's `islandsAndBridgesLargeHazards` — 101 points, Go's exact order:
/// the rivers large map's shape with every corner region blocked as
/// hazard, 1-square bridges at (9,4)/(9,14) on the vertical river and
/// (4,9)/(14,9) on the horizontal one.
///
/// ```text
/// ####..#######..####
/// ##......###......##
/// #........#........#
/// #........#........#
/// ...................
/// .........#.........
/// #........#........#
/// #........#........#
/// ##......###......##
/// ####.#########.####
/// ##......###......##
/// #........#........#
/// #........#........#
/// .........#.........
/// ...................
/// #........#........#
/// #........#........#
/// ##......###......##
/// ####..#######..####
/// ```
const ISLANDS_LARGE_HAZARDS: &[Point] = &[
    p(9, 18),
    p(9, 0),
    p(9, 1),
    p(9, 2),
    p(9, 3),
    p(9, 5),
    p(9, 6),
    p(9, 8),
    p(9, 7),
    p(9, 9),
    p(9, 10),
    p(9, 11),
    p(9, 12),
    p(9, 13),
    p(9, 15),
    p(9, 16),
    p(9, 17),
    p(2, 9),
    p(1, 9),
    p(0, 9),
    p(3, 9),
    p(5, 9),
    p(6, 9),
    p(7, 9),
    p(8, 9),
    p(10, 9),
    p(16, 9),
    p(15, 9),
    p(13, 9),
    p(12, 9),
    p(11, 9),
    p(17, 9),
    p(18, 9),
    p(10, 8),
    p(8, 8),
    p(8, 10),
    p(10, 10),
    p(18, 8),
    p(18, 7),
    p(18, 6),
    p(18, 10),
    p(18, 11),
    p(18, 12),
    p(0, 10),
    p(0, 11),
    p(0, 12),
    p(0, 8),
    p(0, 7),
    p(0, 6),
    p(6, 0),
    p(7, 0),
    p(8, 0),
    p(10, 0),
    p(11, 0),
    p(12, 0),
    p(10, 18),
    p(11, 18),
    p(12, 18),
    p(8, 18),
    p(7, 18),
    p(6, 18),
    p(0, 18),
    p(0, 17),
    p(0, 16),
    p(0, 15),
    p(1, 18),
    p(2, 18),
    p(3, 18),
    p(1, 17),
    p(15, 18),
    p(16, 18),
    p(17, 18),
    p(18, 18),
    p(18, 17),
    p(18, 16),
    p(18, 15),
    p(17, 17),
    p(18, 3),
    p(18, 2),
    p(18, 1),
    p(18, 0),
    p(17, 0),
    p(16, 0),
    p(15, 0),
    p(17, 1),
    p(0, 0),
    p(1, 0),
    p(2, 0),
    p(3, 0),
    p(0, 1),
    p(0, 2),
    p(0, 3),
    p(1, 1),
    p(10, 1),
    p(8, 1),
    p(8, 17),
    p(10, 17),
    p(17, 10),
    p(17, 8),
    p(1, 8),
    p(1, 10),
];

/// Go's `RiverAndBridgesMediumHazardsMap` — `hz_rivers_bridges`.
pub struct RiverAndBridgesMediumHazardsMap;

/// Go's `RiverAndBridgesLargeHazardsMap` — `hz_rivers_bridges_lg`.
pub struct RiverAndBridgesLargeHazardsMap;

/// Go's `RiverAndBridgesExtraLargeHazardsMap` — `hz_rivers_bridges_xl`.
pub struct RiverAndBridgesExtraLargeHazardsMap;

/// Go's `IslandsAndBridgesMediumHazardsMap` — `hz_islands_bridges`.
pub struct IslandsAndBridgesMediumHazardsMap;

/// Go's `IslandsAndBridgesLargeHazardsMap` — `hz_islands_bridges_lg`.
pub struct IslandsAndBridgesLargeHazardsMap;

impl GameMap for RiverAndBridgesMediumHazardsMap {
    fn id(&self) -> &'static str {
        "hz_rivers_bridges"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_rivers_bridges",
            author: "Battlesnake",
            description: "Creates fixed maps that have a lake of hazard in the middle with \
                rivers going in the cardinal directions.\nEach river has one or two 1-square \
                \"bridges\" over them",
            version: 1,
            min_players: 1,
            max_players: 8,
            board_sizes: BoardSizes::Fixed(&[(11, 11)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: `Meta().Validate` first (size, then players),
    /// then the family setup.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_rivers_and_bridges_board(
            &self.meta(),
            &MEDIUM_START_POSITIONS,
            MEDIUM_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        place_rivers_and_bridges_food(board, settings);
        Ok(())
    }

    /// Go's `SetupBoard` begins with `Meta().Validate` — this map owns
    /// its size/player refusals, with Go's text.
    fn owns_player_and_size_refusals(&self) -> bool {
        true
    }
}

impl GameMap for RiverAndBridgesLargeHazardsMap {
    fn id(&self) -> &'static str {
        "hz_rivers_bridges_lg"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_rivers_bridges_lg",
            author: "Battlesnake",
            description: "Creates fixed maps that have a lake of hazard in the middle with \
                rivers going in the cardinal directions.\nEach river has one or two 1-square \
                \"bridges\" over them",
            version: 1,
            min_players: 1,
            max_players: 12,
            board_sizes: BoardSizes::Fixed(&[(19, 19)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: `Meta().Validate` first (size, then players),
    /// then the family setup.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_rivers_and_bridges_board(
            &self.meta(),
            &LARGE_START_POSITIONS,
            LARGE_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        place_rivers_and_bridges_food(board, settings);
        Ok(())
    }

    /// Go's `SetupBoard` begins with `Meta().Validate` — this map owns
    /// its size/player refusals, with Go's text.
    fn owns_player_and_size_refusals(&self) -> bool {
        true
    }
}

impl GameMap for RiverAndBridgesExtraLargeHazardsMap {
    fn id(&self) -> &'static str {
        "hz_rivers_bridges_xl"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_rivers_bridges_xl",
            author: "Battlesnake",
            description: "Creates fixed maps that have a lake of hazard in the middle with \
                rivers going in the cardinal directions.\nEach river has one or two 1-square \
                \"bridges\" over them",
            version: 1,
            min_players: 1,
            max_players: 12,
            board_sizes: BoardSizes::Fixed(&[(25, 25)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: `Meta().Validate` first (size, then players),
    /// then the family setup.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_rivers_and_bridges_board(
            &self.meta(),
            &EXTRA_LARGE_START_POSITIONS,
            EXTRA_LARGE_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        place_rivers_and_bridges_food(board, settings);
        Ok(())
    }

    /// Go's `SetupBoard` begins with `Meta().Validate` — this map owns
    /// its size/player refusals, with Go's text.
    fn owns_player_and_size_refusals(&self) -> bool {
        true
    }
}

impl GameMap for IslandsAndBridgesMediumHazardsMap {
    fn id(&self) -> &'static str {
        "hz_islands_bridges"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_islands_bridges",
            author: "Battlesnake",
            description: "Creates fixed maps that have a lake of hazard in the middle \
                with rivers going in the cardinal directions and around the edges of \
                the map. Bridges across the rivers are provided at key points",
            version: 1,
            min_players: 1,
            max_players: 4,
            board_sizes: BoardSizes::Fixed(&[(11, 11)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: `Meta().Validate` first (size, then players),
    /// then the family setup (the islands tables).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_rivers_and_bridges_board(
            &self.meta(),
            &ISLANDS_MEDIUM_START_POSITIONS,
            ISLANDS_MEDIUM_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        place_rivers_and_bridges_food(board, settings);
        Ok(())
    }

    /// Go's `SetupBoard` begins with `Meta().Validate` — this map owns
    /// its size/player refusals, with Go's text.
    fn owns_player_and_size_refusals(&self) -> bool {
        true
    }
}

impl GameMap for IslandsAndBridgesLargeHazardsMap {
    fn id(&self) -> &'static str {
        "hz_islands_bridges_lg"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_islands_bridges_lg",
            author: "Battlesnake",
            description: "Creates fixed maps that have a lake of hazard in the middle \
                with rivers going in the cardinal directions and around the edges of \
                the map. Bridges across the rivers are provided at key points",
            version: 1,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Fixed(&[(19, 19)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: `Meta().Validate` first (size, then players),
    /// then the family setup (the islands tables).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_rivers_and_bridges_board(
            &self.meta(),
            &ISLANDS_LARGE_START_POSITIONS,
            ISLANDS_LARGE_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        place_rivers_and_bridges_food(board, settings);
        Ok(())
    }

    /// Go's `SetupBoard` begins with `Meta().Validate` — this map owns
    /// its size/player refusals, with Go's text.
    fn owns_player_and_size_refusals(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings, get_map};
    use crate::types::{SNAKE_MAX_HEALTH, SNAKE_START_SIZE, StandardSettings};
    use std::collections::HashSet;

    fn settings(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand,
        }
    }

    /// The RNG set the invariant tests run under: Go's Min/Max doubles
    /// plus arena's seeded streams.
    fn rand_sources() -> Vec<MapRand> {
        let mut sources: Vec<MapRand> = vec![MapRand::Min, MapRand::Max];
        sources.extend((1..=20).map(MapRand::Seeded));
        sources
    }

    /// Port of Go's `TestRiversAndBridgesHazardsMap`
    /// (maps/rivers_and_bridges_test.go) — **invariant** (checked
    /// under Min, Max and Seeded(1..=20); the food multiset claim is
    /// the Go fixtures' job). The table covers all five maps: Go's
    /// five rows (three rivers, two islands) each assert `Ok`, a
    /// non-empty hazard list, exactly 1 food, and that food not on a
    /// hazard; the expected hazard counts (17/37/53/37/101) are
    /// documented in each map's own doc comment.
    #[test]
    fn rivers_and_bridges_hazards_map_matches_go() {
        // Error for an unsupported board size (size is checked first,
        // so the player count doesn't matter).
        let err = RiverAndBridgesMediumHazardsMap
            .setup_board(9, 9, &["1".to_string()], &settings(MapRand::Min))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: 11x11"
        );

        for rand in rand_sources() {
            for (map, size, hazard_count) in [
                (
                    &RiverAndBridgesMediumHazardsMap as &dyn GameMap,
                    11,
                    17usize,
                ),
                (&RiverAndBridgesLargeHazardsMap as &dyn GameMap, 19, 37),
                (&RiverAndBridgesExtraLargeHazardsMap as &dyn GameMap, 25, 53),
                (&IslandsAndBridgesMediumHazardsMap as &dyn GameMap, 11, 37),
                (&IslandsAndBridgesLargeHazardsMap as &dyn GameMap, 19, 101),
            ] {
                let board = map
                    .setup_board(size, size, &["1".to_string()], &settings(rand))
                    .unwrap_or_else(|e| panic!("{}: {e}", map.id()));
                assert!(!board.hazards.is_empty(), "{}: hazards", map.id());
                assert_eq!(board.hazards.len(), hazard_count, "{}: hazards", map.id());
                assert_eq!(board.food.len(), 1, "{}: food", map.id());
                assert!(
                    !board.hazards.contains(&board.food[0]),
                    "{}: food spawned on a hazard",
                    map.id()
                );
            }
        }
    }

    /// Port of Go's `TestRiversAndBridgesSnakePlacement`
    /// (maps/rivers_and_bridges_internal_test.go) — **invariant**:
    /// medium with 4 snakes (Go's row), plus 8 on medium and 12 on
    /// lg/xl (the plan's additions, at the other capacity edges).
    #[test]
    fn rivers_and_bridges_snake_placement_matches_go() {
        for rand in rand_sources() {
            for (map, size, count) in [
                (&RiverAndBridgesMediumHazardsMap as &dyn GameMap, 11, 4usize),
                (&RiverAndBridgesMediumHazardsMap as &dyn GameMap, 11, 8),
                (&RiverAndBridgesLargeHazardsMap as &dyn GameMap, 19, 12),
                (&RiverAndBridgesExtraLargeHazardsMap as &dyn GameMap, 25, 12),
            ] {
                let ids: Vec<String> = (0..count).map(|i| i.to_string()).collect();
                let board = map
                    .setup_board(size, size, &ids, &settings(rand))
                    .unwrap_or_else(|e| panic!("{}: {e}", map.id()));
                assert_eq!(board.snakes.len(), count, "{}", map.id());
                for snake in &board.snakes {
                    assert_eq!(
                        snake.body.len(),
                        SNAKE_START_SIZE,
                        "{}: placed snakes should have the right length",
                        map.id()
                    );
                    assert_eq!(
                        snake.health,
                        SNAKE_MAX_HEALTH,
                        "{}: placed snakes should have the right health",
                        map.id()
                    );
                    assert!(!snake.id.is_empty(), "{}: snake ID", map.id());
                }

                let start_positions = match map.id() {
                    "hz_rivers_bridges" => &MEDIUM_START_POSITIONS,
                    "hz_rivers_bridges_lg" => &LARGE_START_POSITIONS,
                    _ => &EXTRA_LARGE_START_POSITIONS,
                };
                let valid: HashSet<(i32, i32)> = start_positions
                    .iter()
                    .flat_map(|q| q.iter())
                    .map(|p| (p.x, p.y))
                    .collect();
                for snake in &board.snakes {
                    assert!(
                        valid.contains(&(snake.head().x, snake.head().y)),
                        "{}: snake {} at {:?} isn't in a start position",
                        map.id(),
                        snake.id,
                        snake.head()
                    );
                }
            }
        }
    }

    /// The `Meta().Validate` refusals, Go's texts verbatim through
    /// `setup_board`'s Display: size first, then the player bounds, at
    /// both edges of each.
    #[test]
    fn validate_refusals_match_go_text() {
        let one = vec!["s0".to_string()];
        let s = settings(MapRand::Min);

        // Sizes (checked before players — the last row proves it).
        let err = RiverAndBridgesMediumHazardsMap
            .setup_board(19, 19, &one, &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: 11x11"
        );
        let err = RiverAndBridgesLargeHazardsMap
            .setup_board(11, 11, &one, &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: 19x19"
        );
        let err = RiverAndBridgesExtraLargeHazardsMap
            .setup_board(19, 25, &one, &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: 25x25"
        );

        // Players: 0, max+1 — both edges of both bounds.
        let ids = |n: usize| (0..n).map(|i| format!("s{i}")).collect::<Vec<String>>();

        let err = RiverAndBridgesMediumHazardsMap
            .setup_board(11, 11, &ids(9), &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played with 1-8 players"
        );

        let err = RiverAndBridgesMediumHazardsMap
            .setup_board(11, 11, &ids(0), &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played with 1-8 players"
        );

        for count in [13usize, 17] {
            let err = RiverAndBridgesExtraLargeHazardsMap
                .setup_board(25, 25, &ids(count), &s)
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "This map can only be played with 1-12 players"
            );
        }

        // Size before players: 9x9 with 9 snakes reports the size text.
        let err = RiverAndBridgesMediumHazardsMap
            .setup_board(9, 9, &ids(9), &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: 11x11"
        );
    }

    /// Every metadata field matches Go's, including the description's
    /// embedded newline and the tag order; the flag is true; the
    /// registry resolves each ID.
    #[test]
    fn meta_matches_go() {
        let description = "Creates fixed maps that have a lake of hazard in the middle with \
            rivers going in the cardinal directions.\nEach river has one or two 1-square \
            \"bridges\" over them";
        for (map, id, max_players, size) in [
            (
                &RiverAndBridgesMediumHazardsMap as &dyn GameMap,
                "hz_rivers_bridges",
                8usize,
                (11, 11),
            ),
            (
                &RiverAndBridgesLargeHazardsMap as &dyn GameMap,
                "hz_rivers_bridges_lg",
                12,
                (19, 19),
            ),
            (
                &RiverAndBridgesExtraLargeHazardsMap as &dyn GameMap,
                "hz_rivers_bridges_xl",
                12,
                (25, 25),
            ),
        ] {
            let m = map.meta();
            assert_eq!(map.id(), id);
            assert_eq!(m.name, id);
            assert_eq!(m.author, "Battlesnake");
            assert_eq!(m.description, description, "{id}: description");
            assert_eq!(m.version, 1);
            assert_eq!(m.min_players, 1);
            assert_eq!(m.max_players, max_players);
            assert_eq!(
                m.board_sizes.display_list(),
                vec![format!("{}x{}", size.0, size.1)],
                "{id}: board_sizes"
            );
            assert!(m.board_sizes.is_allowable(size.0, size.1), "{id}");
            assert_eq!(
                m.tags,
                &[
                    TAG_FOOD_PLACEMENT,
                    TAG_HAZARD_PLACEMENT,
                    TAG_SNAKE_PLACEMENT
                ]
            );
            assert!(map.owns_player_and_size_refusals(), "{id}");
            assert_eq!(get_map(id).unwrap().id(), id, "{id}: registry");
        }
    }

    /// The hazard tables render to the documented ASCII pictures, and
    /// satisfy the invariants the pictures imply: no duplicates, all
    /// points on-board, and the exact counts 17/37/53. The expected
    /// pictures are hand-copied from the doc comments above
    /// (`EXPECTED_*`, never reusing a parent const's name — a same-named
    /// local const would shadow the glob import with no warning and
    /// compare the fixture against itself).
    #[test]
    fn hazard_tables_render_to_the_documented_pictures() {
        const EXPECTED_MEDIUM_PICTURE: &str = "\
.....#.....
.....#.....
...........
.....#.....
.....#.....
##.#####.##
.....#.....
.....#.....
...........
.....#.....
.....#.....
";
        const EXPECTED_LARGE_PICTURE: &str = "\
.........#.........
.........#.........
.........#.........
...................
.........#.........
.........#.........
.........#.........
.........#.........
........###........
####.#########.####
........###........
.........#.........
.........#.........
.........#.........
.........#.........
...................
.........#.........
.........#.........
.........#.........
";
        const EXPECTED_EXTRA_LARGE_PICTURE: &str = "\
............#............
.........................
............#............
............#............
............#............
............#............
............#............
.........................
............#............
............#............
...........###...........
..........#####..........
#.#####.#########.#####.#
..........#####..........
...........###...........
............#............
............#............
.........................
............#............
............#............
............#............
............#............
............#............
.........................
............#............
";

        fn render(hazards: &[Point], width: i32, height: i32) -> String {
            let mut out = String::new();
            for y in (0..height).rev() {
                for x in 0..width {
                    out.push(if hazards.contains(&Point::new(x, y)) {
                        '#'
                    } else {
                        '.'
                    });
                }
                out.push('\n');
            }
            out
        }

        for (hazards, width, height, expected, count) in [
            (MEDIUM_HAZARDS, 11, 11, EXPECTED_MEDIUM_PICTURE, 17usize),
            (LARGE_HAZARDS, 19, 19, EXPECTED_LARGE_PICTURE, 37),
            (
                EXTRA_LARGE_HAZARDS,
                25,
                25,
                EXPECTED_EXTRA_LARGE_PICTURE,
                53,
            ),
        ] {
            assert_eq!(render(hazards, width, height), expected);
            assert_eq!(hazards.len(), count);
            let unique: HashSet<(i32, i32)> = hazards.iter().map(|p| (p.x, p.y)).collect();
            assert_eq!(unique.len(), count, "duplicates in the hazard table");
            assert!(
                hazards
                    .iter()
                    .all(|p| p.x >= 0 && p.x < width && p.y >= 0 && p.y < height),
                "off-board point in the hazard table"
            );
        }
    }

    /// Per-turn food never spawns on a hazard — **invariant**, checked
    /// under Seeded(1..=10) with `food_spawn_chance: 100` (a spawn
    /// attempt every turn) over 200 turns per map. Control in the same
    /// test: on a board whose every non-hazard cell is occupied by
    /// food, the family hook (hazards occupied) places nothing while
    /// `maybe_spawn_food` on a clone (hazards unoccupied) places food
    /// on a hazard — proving the test discriminates.
    #[test]
    fn post_update_food_never_spawns_on_hazard() {
        let maps: [&dyn GameMap; 5] = [
            &RiverAndBridgesMediumHazardsMap,
            &RiverAndBridgesLargeHazardsMap,
            &RiverAndBridgesExtraLargeHazardsMap,
            &IslandsAndBridgesMediumHazardsMap,
            &IslandsAndBridgesLargeHazardsMap,
        ];

        for map in maps {
            for k in 1..=10u64 {
                let mut s = settings(MapRand::Seeded(k));
                s.standard.food_spawn_chance = 100;
                s.standard.minimum_food = 0;

                let ids = vec!["s0".to_string(), "s1".to_string()];
                let size = map.meta().board_sizes.display_list()[0]
                    .split_once('x')
                    .map(|(w, _)| w.parse::<i32>().unwrap())
                    .unwrap();
                let mut board = map.setup_board(size, size, &ids, &s).unwrap();
                for _ in 0..200 {
                    map.post_update_board(&mut board, &s).unwrap();
                    board.turn += 1;
                    assert!(
                        board.food.iter().all(|f| !board.hazards.contains(f)),
                        "{} seed {k}: food spawned on a hazard",
                        map.id()
                    );
                }
            }
        }

        // Control: every non-hazard cell occupied by food — the family
        // hook's hazard-excluding unoccupied set is empty (nothing
        // placed), while the engine rule sees the hazard cells as free.
        let mut board = BoardState {
            turn: 0,
            width: 5,
            height: 5,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: vec![Point::new(0, 0), Point::new(4, 4)],
        };
        for x in 0..5 {
            for y in 0..5 {
                let p = Point::new(x, y);
                if !board.hazards.contains(&p) {
                    board.food.push(p);
                }
            }
        }
        let mut s = settings(MapRand::Min);
        s.standard.minimum_food = 30; // forces the shortfall branch
        s.standard.food_spawn_chance = 0;

        let mut map_side = board.clone();
        place_rivers_and_bridges_food(&mut map_side, &s);
        assert_eq!(map_side.food.len(), 23, "the map hook must place nothing");
        assert!(
            map_side.food.iter().all(|f| !map_side.hazards.contains(f)),
            "no food on a hazard"
        );

        let mut engine_side = board.clone();
        let mut rng = crate::maps::MinRand;
        food::maybe_spawn_food(&mut rng, &mut engine_side, &s.standard);
        assert!(
            engine_side.food.len() > 23,
            "the engine rule must place food here (on the hazards)"
        );
        assert!(
            engine_side
                .food
                .iter()
                .any(|f| engine_side.hazards.contains(f)),
            "the engine rule's food landed on a hazard — the control discriminates"
        );
    }

    /// Same seed → identical board; different seeds differ (non-vacuity
    /// over 1..=20).
    #[test]
    fn setup_is_deterministic_per_seed() {
        for map in [
            &RiverAndBridgesMediumHazardsMap as &dyn GameMap,
            &RiverAndBridgesLargeHazardsMap,
            &RiverAndBridgesExtraLargeHazardsMap,
            &IslandsAndBridgesMediumHazardsMap,
            &IslandsAndBridgesLargeHazardsMap,
        ] {
            let size = map.meta().board_sizes.display_list()[0]
                .split_once('x')
                .map(|(w, _)| w.parse::<i32>().unwrap())
                .unwrap();
            let ids = vec!["s0".to_string(), "s1".to_string()];
            let board = |k| {
                map.setup_board(size, size, &ids, &settings(MapRand::Seeded(k)))
                    .unwrap()
            };

            for k in 1..=20u64 {
                assert_eq!(board(k), board(k), "{} seed {k}", map.id());
            }
            assert!(
                (1..20u64).any(|k| board(k) != board(k + 1)),
                "{}: no two seeds in 1..=20 differ",
                map.id()
            );
        }
    }

    // -----------------------------------------------------------------
    // The islands maps (DEV-2798): hz_islands_bridges (11x11, 1–4)
    // and hz_islands_bridges_lg (19x19, 1–16) — same family functions,
    // islands tables.
    // -----------------------------------------------------------------

    /// The islands maps' `Meta().Validate` refusals, Go's texts verbatim
    /// through `setup_board`'s Display: size first, then the player
    /// bounds, at both edges of each — including the exactly-max edge
    /// (16 on lg is `Ok` with all 16 placed).
    #[test]
    fn islands_refusals_match_go_text() {
        let one = vec!["s0".to_string()];
        let s = settings(MapRand::Min);
        let ids = |n: usize| (0..n).map(|i| format!("s{i}")).collect::<Vec<String>>();

        // Sizes (medium: only 11x11; lg: only 19x19).
        for (w, h) in [(19, 19), (9, 9)] {
            let err = IslandsAndBridgesMediumHazardsMap
                .setup_board(w, h, &one, &s)
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "This map can only be played on these board sizes: 11x11",
                "{w}x{h}"
            );
        }
        let err = IslandsAndBridgesLargeHazardsMap
            .setup_board(11, 11, &one, &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: 19x19"
        );

        // Size is checked before players: 9x9 with 5 snakes reports the
        // size text, not the players text.
        let err = IslandsAndBridgesMediumHazardsMap
            .setup_board(9, 9, &ids(5), &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: 11x11"
        );

        // Players: 0 and max+1 — both edges of both bounds. Medium caps
        // at 4, lg at 16.
        let err = IslandsAndBridgesMediumHazardsMap
            .setup_board(11, 11, &ids(5), &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played with 1-4 players"
        );

        let err = IslandsAndBridgesMediumHazardsMap
            .setup_board(11, 11, &ids(0), &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played with 1-4 players"
        );

        let err = IslandsAndBridgesLargeHazardsMap
            .setup_board(19, 19, &ids(17), &s)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played with 1-16 players"
        );

        // The exactly-max edge: 16 on lg places every snake.
        let board = IslandsAndBridgesLargeHazardsMap
            .setup_board(19, 19, &ids(16), &s)
            .unwrap();
        assert_eq!(board.snakes.len(), 16);
    }

    /// The islands maps' metadata matches Go's, including the tag order
    /// and the one-line description (Go's raw string has no `\n`, unlike
    /// the rivers maps'); the flag is true; the registry resolves each
    /// ID.
    #[test]
    fn islands_meta_matches_go() {
        let description = "Creates fixed maps that have a lake of hazard in the middle \
            with rivers going in the cardinal directions and around the edges of the \
            map. Bridges across the rivers are provided at key points";
        for (map, id, max_players, size) in [
            (
                &IslandsAndBridgesMediumHazardsMap as &dyn GameMap,
                "hz_islands_bridges",
                4usize,
                (11, 11),
            ),
            (
                &IslandsAndBridgesLargeHazardsMap as &dyn GameMap,
                "hz_islands_bridges_lg",
                16,
                (19, 19),
            ),
        ] {
            let m = map.meta();
            assert_eq!(map.id(), id);
            assert_eq!(m.name, id);
            assert_eq!(m.author, "Battlesnake");
            assert_eq!(m.description, description, "{id}: description");
            assert!(!m.description.contains('\n'), "{id}: one line");
            assert_eq!(m.version, 1);
            assert_eq!(m.min_players, 1);
            assert_eq!(m.max_players, max_players);
            assert_eq!(
                m.board_sizes.display_list(),
                vec![format!("{}x{}", size.0, size.1)],
                "{id}: board_sizes"
            );
            assert!(m.board_sizes.is_allowable(size.0, size.1), "{id}");
            assert_eq!(
                m.tags,
                &[
                    TAG_FOOD_PLACEMENT,
                    TAG_HAZARD_PLACEMENT,
                    TAG_SNAKE_PLACEMENT
                ]
            );
            assert!(map.owns_player_and_size_refusals(), "{id}");
            assert_eq!(get_map(id).unwrap().id(), id, "{id}: registry");
        }
    }

    /// The islands hazard tables render to the documented ASCII
    /// pictures, and satisfy the invariants the pictures imply: no
    /// duplicates, all points on-board, the exact counts 37/101, and
    /// the centre point is a hazard (so `maps.PlaceFoodFixed`'s
    /// centre branch never fires on these maps). The expected pictures
    /// are hand-copied from the doc comments above
    /// (`EXPECTED_*`, never reusing a parent const's name — a same-named
    /// local const would shadow the glob import with no warning and
    /// compare the fixture against itself).
    #[test]
    fn islands_hazard_tables_render_to_the_documented_pictures() {
        const EXPECTED_ISLANDS_MEDIUM_PICTURE: &str = "\
##..###..##
#....#....#
...........
.....#.....
#....#....#
##.#####.##
#....#....#
.....#.....
...........
#....#....#
##..###..##
";
        const EXPECTED_ISLANDS_LARGE_PICTURE: &str = "\
####..#######..####
##......###......##
#........#........#
#........#........#
...................
.........#.........
#........#........#
#........#........#
##......###......##
####.#########.####
##......###......##
#........#........#
#........#........#
.........#.........
...................
#........#........#
#........#........#
##......###......##
####..#######..####
";

        fn render(hazards: &[Point], width: i32, height: i32) -> String {
            let mut out = String::new();
            for y in (0..height).rev() {
                for x in 0..width {
                    out.push(if hazards.contains(&Point::new(x, y)) {
                        '#'
                    } else {
                        '.'
                    });
                }
                out.push('\n');
            }
            out
        }

        for (hazards, width, height, expected, count, center) in [
            (
                ISLANDS_MEDIUM_HAZARDS,
                11,
                11,
                EXPECTED_ISLANDS_MEDIUM_PICTURE,
                37usize,
                (5, 5),
            ),
            (
                ISLANDS_LARGE_HAZARDS,
                19,
                19,
                EXPECTED_ISLANDS_LARGE_PICTURE,
                101,
                (9, 9),
            ),
        ] {
            assert_eq!(render(hazards, width, height), expected);
            assert_eq!(hazards.len(), count);
            let unique: HashSet<(i32, i32)> = hazards.iter().map(|p| (p.x, p.y)).collect();
            assert_eq!(unique.len(), count, "duplicates in the hazard table");
            assert!(
                hazards
                    .iter()
                    .all(|p| p.x >= 0 && p.x < width && p.y >= 0 && p.y < height),
                "off-board point in the hazard table"
            );
            assert!(
                hazards.contains(&Point::new(center.0, center.1)),
                "the centre point is a hazard"
            );
        }
    }

    /// The islands maps' setup output under Min/Max rand — **exact**
    /// (Go-observed at 87e094e, re-verified via the fixture generator):
    /// heads in snake order, every body `[h, h, h]`, health 100, and
    /// food compared as a multiset (Go randomizes initial food order —
    /// `SnakeBodies` iterates a Go map).
    #[test]
    fn islands_setup_min_max_match_go() {
        let four: Vec<String> = (0..4).map(|i| format!("s{i}")).collect();
        let sixteen: Vec<String> = (0..16).map(|i| format!("s{i}")).collect();
        let one = vec!["s0".to_string()];

        // medium, 4 snakes, MinRand.
        let board = IslandsAndBridgesMediumHazardsMap
            .setup_board(11, 11, &four, &settings(MapRand::Min))
            .unwrap();
        assert_eq!(
            board
                .snakes
                .iter()
                .map(|s| (s.head().x, s.head().y))
                .collect::<Vec<_>>(),
            [(3, 1), (9, 7), (3, 9), (7, 1)]
        );
        let mut food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        food.sort_unstable();
        assert_eq!(food, [(2, 0), (2, 8), (8, 0), (8, 8)]);

        // medium, 4 snakes, MaxRand.
        let board = IslandsAndBridgesMediumHazardsMap
            .setup_board(11, 11, &four, &settings(MapRand::Max))
            .unwrap();
        assert_eq!(
            board
                .snakes
                .iter()
                .map(|s| (s.head().x, s.head().y))
                .collect::<Vec<_>>(),
            [(9, 3), (1, 3), (7, 9), (1, 7)]
        );
        let mut food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        food.sort_unstable();
        assert_eq!(food, [(2, 2), (2, 8), (8, 10), (10, 2)]);

        // medium, 1 snake, MinRand (single food: exact, not just a
        // multiset).
        let board = IslandsAndBridgesMediumHazardsMap
            .setup_board(11, 11, &one, &settings(MapRand::Min))
            .unwrap();
        assert_eq!((board.snakes[0].head().x, board.snakes[0].head().y), (3, 1));
        assert_eq!(
            board.food.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>(),
            [(2, 0)]
        );

        // lg, 16 snakes, MinRand.
        let board = IslandsAndBridgesLargeHazardsMap
            .setup_board(19, 19, &sixteen, &settings(MapRand::Min))
            .unwrap();
        assert_eq!(
            board
                .snakes
                .iter()
                .map(|s| (s.head().x, s.head().y))
                .collect::<Vec<_>>(),
            [
                (2, 2),
                (12, 2),
                (16, 16),
                (2, 16),
                (6, 6),
                (12, 6),
                (12, 16),
                (2, 12),
                (6, 2),
                (16, 6),
                (12, 12),
                (6, 12),
                (2, 6),
                (16, 2),
                (16, 12),
                (6, 16),
            ]
        );
        let mut food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        food.sort_unstable();
        assert_eq!(
            food,
            [
                (1, 3),
                (1, 5),
                (1, 11),
                (1, 15),
                (5, 1),
                (5, 5),
                (5, 11),
                (5, 15),
                (11, 1),
                (11, 5),
                (11, 13),
                (11, 17),
                (15, 1),
                (15, 5),
                (15, 13),
                (15, 17),
            ]
        );

        // lg, 16 snakes, MaxRand.
        let board = IslandsAndBridgesLargeHazardsMap
            .setup_board(19, 19, &sixteen, &settings(MapRand::Max))
            .unwrap();
        assert_eq!(
            board
                .snakes
                .iter()
                .map(|s| (s.head().x, s.head().y))
                .collect::<Vec<_>>(),
            [
                (2, 12),
                (6, 6),
                (12, 6),
                (12, 16),
                (6, 12),
                (6, 2),
                (16, 6),
                (12, 12),
                (6, 16),
                (2, 6),
                (16, 2),
                (16, 12),
                (2, 16),
                (2, 2),
                (12, 2),
                (16, 16),
            ]
        );
        let mut food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        food.sort_unstable();
        assert_eq!(
            food,
            [
                (3, 1),
                (3, 5),
                (3, 13),
                (3, 17),
                (7, 1),
                (7, 5),
                (7, 13),
                (7, 17),
                (13, 3),
                (13, 7),
                (13, 13),
                (13, 17),
                (17, 3),
                (17, 7),
                (17, 13),
                (17, 15),
            ]
        );

        // lg, 1 snake, MinRand.
        let board = IslandsAndBridgesLargeHazardsMap
            .setup_board(19, 19, &one, &settings(MapRand::Min))
            .unwrap();
        assert_eq!((board.snakes[0].head().x, board.snakes[0].head().y), (2, 2));
        assert_eq!(
            board.food.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>(),
            [(1, 3)]
        );

        // Bodies and health on every checked board above (Go's
        // `TestRiversAndBridgesSnakePlacement` invariants).
        for board in [
            IslandsAndBridgesMediumHazardsMap
                .setup_board(11, 11, &four, &settings(MapRand::Min))
                .unwrap(),
            IslandsAndBridgesLargeHazardsMap
                .setup_board(19, 19, &sixteen, &settings(MapRand::Max))
                .unwrap(),
        ] {
            for snake in &board.snakes {
                let head = snake.head();
                assert_eq!(snake.body.len(), SNAKE_START_SIZE);
                assert_eq!(snake.body[1], head);
                assert_eq!(snake.body[2], head);
                assert_eq!(snake.health, SNAKE_MAX_HEALTH);
            }
        }
    }

    /// 16 snakes on lg use the map's own start positions, never general
    /// placement (the analog of Go's internal
    /// `TestRiversAndBridgesSnakePlacement`): 16 IDs give 16 distinct
    /// heads inside the start-position union under Min and Max, 17 IDs
    /// are refused with the players text, and a 4-snake medium game
    /// pins the same "not general placement" on the medium map.
    #[test]
    fn islands_sixteen_snakes_use_the_map_start_positions() {
        let sixteen: Vec<String> = (0..16).map(|i| format!("s{i}")).collect();
        let valid: HashSet<(i32, i32)> = ISLANDS_LARGE_START_POSITIONS
            .iter()
            .flat_map(|q| q.iter())
            .map(|p| (p.x, p.y))
            .collect();
        assert_eq!(valid.len(), 16, "the lg union is exactly the 16 starts");

        for rand in [MapRand::Min, MapRand::Max] {
            let board = IslandsAndBridgesLargeHazardsMap
                .setup_board(19, 19, &sixteen, &settings(rand))
                .unwrap();
            assert_eq!(board.snakes.len(), 16, "{rand:?}");
            let heads: Vec<(i32, i32)> = board
                .snakes
                .iter()
                .map(|s| (s.head().x, s.head().y))
                .collect();
            let distinct: HashSet<(i32, i32)> = heads.iter().copied().collect();
            assert_eq!(distinct.len(), 16, "{rand:?}: heads not distinct");
            for head in &heads {
                assert!(valid.contains(head), "{rand:?}: head {head:?} not a start");
            }
            for snake in &board.snakes {
                assert_eq!(snake.body.len(), SNAKE_START_SIZE);
                assert_eq!(snake.health, SNAKE_MAX_HEALTH);
            }
        }

        // 17 IDs: `Validate` refuses before the quadrant buckets run.
        let seventeen: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
        let err = IslandsAndBridgesLargeHazardsMap
            .setup_board(19, 19, &seventeen, &settings(MapRand::Min))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played with 1-16 players"
        );

        // Medium: 4 snakes (its cap) place inside the medium union.
        let four: Vec<String> = (0..4).map(|i| format!("s{i}")).collect();
        let valid: HashSet<(i32, i32)> = ISLANDS_MEDIUM_START_POSITIONS
            .iter()
            .flat_map(|q| q.iter())
            .map(|p| (p.x, p.y))
            .collect();
        let board = IslandsAndBridgesMediumHazardsMap
            .setup_board(11, 11, &four, &settings(MapRand::Min))
            .unwrap();
        for snake in &board.snakes {
            assert!(
                valid.contains(&(snake.head().x, snake.head().y)),
                "medium head {:?} not a start position",
                snake.head()
            );
        }
    }
}
