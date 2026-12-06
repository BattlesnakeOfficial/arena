//! Go's castle-wall fixed-layout hazard maps
//! (maps/castle_wall.go at rules 87e094e): `hz_castle_wall` (11x11,
//! 1–8 players, max 2 food), `hz_castle_wall_lg` (19x19, 1–8, max 2)
//! and `hz_castle_wall_xl` (25x25, 1–12, max 4) — all three share the
//! family functions below.
//!
//! Setup = the map's own `BoardSizes.IsAllowable` size refusal (its
//! hand-written text, never `Meta().Validate`'s list text — Go never
//! calls `Validate` here) → `ErrorTooManySnakes` above the map's
//! `MaxPlayers` → snakes start on a `rand_for(0)`-shuffled fixed list
//! (group 0 always; group 1 at 5+ snakes; group 2 at 9+ on xl) with
//! 3-cell stacked bodies at full health → the fixed hazard wall. The
//! post hook is the map's own food rule — nothing before turn 10,
//! then at most one food per turn from a fixed candidate list, capped
//! — and `pre_update_board` is a no-op. The hazards are static. None
//! of `hazards.go`/`helpers.go`/`standard.go` runs for these maps.
//!
//! # The bridge stacks
//!
//! The hazard tables hold duplicates: 8/24/48 cells (the
//! "double hazards near passages") appear exactly twice each, because
//! Go's `editor.AddHazard` appends an entry per list element and
//! `damage_hazards` subtracts damage once per matching entry — a
//! snake crossing a bridge flank takes double damage. The tables keep
//! Go's exact order (wall entries first, doubled entries last):
//! hazard order is observable as the wire order of `board.hazards`.
//!
//! # The stateful-shuffle divergence (coordinator decision
//! 2026-12-02, reversible)
//!
//! Go passes the package-global food slice (`castleWallMediumFood`
//! etc.) to `rand.Shuffle`, which shuffles it **in place** — in one
//! Go process the candidate order carries over from every earlier
//! shuffling turn, and on Play's shared server it even carried across
//! games. Arena's `GameMap` hooks are stateless (DEV-2147 adds no
//! per-board map state), so this hook shuffles a **fresh copy of the
//! list on every call**. Under MinRand this is exact (Shuffle is a
//! no-op); under a seeded RNG it gives the same distribution (a
//! uniform shuffle of any order is uniform; Go-seed fixtures are not
//! Rust-reproducible anyway — ChaCha8 vs `math/rand`); under MaxRand
//! it differs from Go from the second shuffling call on (Go has
//! rotated k times, arena once — the first shuffling call is always
//! the turn-10 post hook, so the divergence can first appear in the
//! frame after the second shuffling hook). Min fixtures compare
//! exactly for the whole game; Max game fixtures compare exactly
//! through frame 11 and by invariants after it. Never add per-board
//! map state to the hook trait to "fix" this.

use crate::maps::meta::{
    BoardSizes, TAG_FOOD_PLACEMENT, TAG_HAZARD_PLACEMENT, TAG_SNAKE_PLACEMENT,
};
use crate::maps::{GameMap, MapMeta, MapSettings, shuffle_slice};
use crate::types::{
    BoardState, EliminationCause, Point, RulesError, SNAKE_MAX_HEALTH, SNAKE_START_SIZE, Snake,
};

/// `Point { x, y }` literal shorthand for the const tables below.
const fn p(x: i32, y: i32) -> Point {
    Point { x, y }
}

/// Go's `castleWallMediumStartPositions` — the 11x11 start points,
/// Go's exact order. Group 0 places snakes 1–4, group 1 (appended at
/// 5+ snakes) snakes 5–8.
const MEDIUM_START_POSITIONS: [&[Point]; 2] = [
    &[p(1, 1), p(1, 9), p(9, 1), p(9, 9)],
    &[p(1, 5), p(5, 1), p(5, 9), p(9, 5)],
];

/// Go's `castleWallLargeStartPositions` — the 19x19 start points,
/// Go's exact order.
const LARGE_START_POSITIONS: [&[Point]; 2] = [
    &[p(1, 1), p(1, 17), p(17, 1), p(17, 17)],
    &[p(1, 9), p(9, 1), p(9, 17), p(17, 9)],
];

/// Go's `castleWallExtraLargeStartPositions` — the 25x25 start
/// points, Go's exact order. Group 2 (appended at 9+ snakes) places
/// snakes 9–12.
const EXTRA_LARGE_START_POSITIONS: [&[Point]; 3] = [
    &[p(1, 5), p(1, 19), p(23, 5), p(23, 19)],
    &[p(5, 1), p(5, 23), p(19, 1), p(19, 23)],
    &[p(1, 12), p(12, 23), p(12, 1), p(23, 12)],
];

/// Go's `castleWallMediumFood` — the 4 food candidates, Go's order.
/// The candidates are the wall's passage cells (never hazards).
const MEDIUM_FOOD: &[Point] = &[p(2, 5), p(5, 2), p(5, 8), p(8, 5)];

/// Go's `castleWallLargeFood` — the 16 food candidates, Go's order.
const LARGE_FOOD: &[Point] = &[
    p(2, 8),
    p(2, 10),
    p(3, 8),
    p(3, 10),
    p(8, 2),
    p(8, 3),
    p(8, 15),
    p(8, 16),
    p(10, 2),
    p(10, 3),
    p(10, 15),
    p(10, 16),
    p(15, 8),
    p(15, 10),
    p(16, 8),
    p(16, 10),
];

/// Go's `castleWallExtraLargeFood` — the 24 food candidates, Go's
/// order.
const EXTRA_LARGE_FOOD: &[Point] = &[
    p(3, 8),
    p(3, 12),
    p(3, 16),
    p(4, 8),
    p(4, 12),
    p(4, 16),
    p(8, 3),
    p(8, 4),
    p(8, 20),
    p(8, 21),
    p(12, 3),
    p(12, 4),
    p(12, 20),
    p(12, 21),
    p(16, 3),
    p(16, 4),
    p(16, 20),
    p(16, 21),
    p(20, 8),
    p(20, 12),
    p(20, 16),
    p(21, 8),
    p(21, 12),
    p(21, 16),
];

/// Go's `castleWallMediumHazards` — 28 entries (20 unique), Go's
/// exact order: the wall cells, then the 8 "double hazards near
/// passages" entries (each bridge flank a second time; damage applies
/// per entry, so bridges cost double).
///
/// `#` = hazard, `B` = a doubled (bridge-flanking) hazard, `.` = open
/// (row `y = 10` first):
///
/// ```text
/// ...........  y=10
/// ...........  y=9
/// ..##B.B##..  y=8
/// ..#.....#..  y=7
/// ..B.....B..  y=6
/// ...........  y=5
/// ..B.....B..  y=4
/// ..#.....#..  y=3
/// ..##B.B##..  y=2
/// ...........  y=1
/// ...........  y=0
/// ```
const MEDIUM_HAZARDS: &[Point] = &[
    p(2, 2),
    p(2, 3),
    p(2, 4),
    p(2, 6),
    p(2, 7),
    p(2, 8),
    p(3, 2),
    p(3, 8),
    p(4, 2),
    p(4, 8),
    p(6, 2),
    p(6, 8),
    p(7, 2),
    p(7, 8),
    p(8, 2),
    p(8, 3),
    p(8, 4),
    p(8, 6),
    p(8, 7),
    p(8, 8),
    // double hazards near passages:
    p(2, 4),
    p(2, 6),
    p(4, 2),
    p(4, 8),
    p(6, 2),
    p(6, 8),
    p(8, 4),
    p(8, 6),
];

/// Go's `castleWallLargeHazards` — 112 entries (88 unique, 24
/// doubled), Go's exact order: the wall cells, then the doubled
/// bridge flanks.
///
/// ```text
/// ...................  y=18
/// ...................  y=17
/// ..#####B.B.B#####..  y=16
/// ..#####B.B.B#####..  y=15
/// ..##...........##..  y=14
/// ..##...........##..  y=13
/// ..##...........##..  y=12
/// ..BB...........BB..  y=11
/// ...................  y=10
/// ..BB...........BB..  y=9
/// ...................  y=8
/// ..BB...........BB..  y=7
/// ..##...........##..  y=6
/// ..##...........##..  y=5
/// ..##...........##..  y=4
/// ..#####B.B.B#####..  y=3
/// ..#####B.B.B#####..  y=2
/// ...................  y=1
/// ...................  y=0
/// ```
const LARGE_HAZARDS: &[Point] = &[
    p(2, 11),
    p(2, 12),
    p(2, 13),
    p(2, 14),
    p(2, 15),
    p(2, 16),
    p(2, 2),
    p(2, 3),
    p(2, 4),
    p(2, 5),
    p(2, 6),
    p(2, 7),
    p(2, 9),
    p(3, 11),
    p(3, 12),
    p(3, 13),
    p(3, 14),
    p(3, 15),
    p(3, 16),
    p(3, 2),
    p(3, 3),
    p(3, 4),
    p(3, 5),
    p(3, 6),
    p(3, 7),
    p(3, 9),
    p(4, 15),
    p(4, 16),
    p(4, 2),
    p(4, 3),
    p(5, 15),
    p(5, 16),
    p(5, 2),
    p(5, 3),
    p(6, 15),
    p(6, 16),
    p(6, 2),
    p(6, 3),
    p(7, 15),
    p(7, 16),
    p(7, 2),
    p(7, 3),
    p(9, 15),
    p(9, 16),
    p(9, 2),
    p(9, 3),
    p(11, 15),
    p(11, 16),
    p(11, 2),
    p(11, 3),
    p(12, 15),
    p(12, 16),
    p(12, 2),
    p(12, 3),
    p(13, 15),
    p(13, 16),
    p(13, 2),
    p(13, 3),
    p(14, 15),
    p(14, 16),
    p(14, 2),
    p(14, 3),
    p(15, 11),
    p(15, 12),
    p(15, 13),
    p(15, 14),
    p(15, 15),
    p(15, 16),
    p(15, 2),
    p(15, 3),
    p(15, 4),
    p(15, 5),
    p(15, 6),
    p(15, 7),
    p(15, 9),
    p(16, 11),
    p(16, 12),
    p(16, 13),
    p(16, 14),
    p(16, 15),
    p(16, 16),
    p(16, 2),
    p(16, 3),
    p(16, 4),
    p(16, 5),
    p(16, 6),
    p(16, 7),
    p(16, 9),
    // double hazards near passages:
    p(2, 7),
    p(2, 9),
    p(2, 11),
    p(3, 7),
    p(3, 9),
    p(3, 11),
    p(7, 2),
    p(7, 3),
    p(7, 15),
    p(7, 16),
    p(9, 2),
    p(9, 3),
    p(9, 15),
    p(9, 16),
    p(11, 2),
    p(11, 3),
    p(11, 15),
    p(11, 16),
    p(15, 7),
    p(15, 9),
    p(15, 11),
    p(16, 7),
    p(16, 9),
    p(16, 11),
];

/// Go's `castleWallExtraLargeHazards` — 160 entries (112 unique, 48
/// doubled), Go's exact order: the wall cells, then the doubled
/// bridge flanks.
///
/// ```text
/// .........................  y=24
/// .........................  y=23
/// .........................  y=22
/// ...####B.B#B.B#B.B####...  y=21
/// ...####B.B#B.B#B.B####...  y=20
/// ...##...............##...  y=19
/// ...##...............##...  y=18
/// ...BB...............BB...  y=17
/// .........................  y=16
/// ...BB...............BB...  y=15
/// ...##...............##...  y=14
/// ...BB...............BB...  y=13
/// .........................  y=12
/// ...BB...............BB...  y=11
/// ...##...............##...  y=10
/// ...BB...............BB...  y=9
/// .........................  y=8
/// ...BB...............BB...  y=7
/// ...##...............##...  y=6
/// ...##...............##...  y=5
/// ...####B.B#B.B#B.B####...  y=4
/// ...####B.B#B.B#B.B####...  y=3
/// .........................  y=2
/// .........................  y=1
/// .........................  y=0
/// ```
const EXTRA_LARGE_HAZARDS: &[Point] = &[
    p(3, 10),
    p(3, 11),
    p(3, 13),
    p(3, 14),
    p(3, 15),
    p(3, 17),
    p(3, 18),
    p(3, 19),
    p(3, 20),
    p(3, 21),
    p(3, 3),
    p(3, 4),
    p(3, 5),
    p(3, 6),
    p(3, 7),
    p(3, 9),
    p(4, 10),
    p(4, 11),
    p(4, 13),
    p(4, 14),
    p(4, 15),
    p(4, 17),
    p(4, 18),
    p(4, 19),
    p(4, 20),
    p(4, 21),
    p(4, 3),
    p(4, 4),
    p(4, 5),
    p(4, 6),
    p(4, 7),
    p(4, 9),
    p(5, 20),
    p(5, 21),
    p(5, 3),
    p(5, 4),
    p(6, 20),
    p(6, 21),
    p(6, 3),
    p(6, 4),
    p(7, 20),
    p(7, 21),
    p(7, 3),
    p(7, 4),
    p(9, 20),
    p(9, 21),
    p(9, 3),
    p(9, 4),
    p(10, 20),
    p(10, 21),
    p(10, 3),
    p(10, 4),
    p(11, 20),
    p(11, 21),
    p(11, 3),
    p(11, 4),
    p(13, 20),
    p(13, 21),
    p(13, 3),
    p(13, 4),
    p(14, 20),
    p(14, 21),
    p(14, 3),
    p(14, 4),
    p(15, 20),
    p(15, 21),
    p(15, 3),
    p(15, 4),
    p(17, 20),
    p(17, 21),
    p(17, 3),
    p(17, 4),
    p(18, 20),
    p(18, 21),
    p(18, 3),
    p(18, 4),
    p(19, 20),
    p(19, 21),
    p(19, 3),
    p(19, 4),
    p(20, 10),
    p(20, 11),
    p(20, 13),
    p(20, 14),
    p(20, 15),
    p(20, 17),
    p(20, 18),
    p(20, 19),
    p(20, 20),
    p(20, 21),
    p(20, 3),
    p(20, 4),
    p(20, 5),
    p(20, 6),
    p(20, 7),
    p(20, 9),
    p(21, 10),
    p(21, 11),
    p(21, 13),
    p(21, 14),
    p(21, 15),
    p(21, 17),
    p(21, 18),
    p(21, 19),
    p(21, 20),
    p(21, 21),
    p(21, 3),
    p(21, 4),
    p(21, 5),
    p(21, 6),
    p(21, 7),
    p(21, 9),
    // double hazards near passages:
    p(3, 7),
    p(3, 9),
    p(3, 11),
    p(3, 13),
    p(3, 15),
    p(3, 17),
    p(4, 7),
    p(4, 9),
    p(4, 11),
    p(4, 13),
    p(4, 15),
    p(4, 17),
    p(7, 3),
    p(7, 4),
    p(7, 20),
    p(7, 21),
    p(9, 3),
    p(9, 4),
    p(9, 20),
    p(9, 21),
    p(11, 3),
    p(11, 4),
    p(11, 20),
    p(11, 21),
    p(13, 3),
    p(13, 4),
    p(13, 20),
    p(13, 21),
    p(15, 3),
    p(15, 4),
    p(15, 20),
    p(15, 21),
    p(17, 3),
    p(17, 4),
    p(17, 20),
    p(17, 21),
    p(20, 7),
    p(20, 9),
    p(20, 11),
    p(20, 13),
    p(20, 15),
    p(20, 17),
    p(21, 7),
    p(21, 9),
    p(21, 11),
    p(21, 13),
    p(21, 15),
    p(21, 17),
];

/// The food candidate list for a castle_wall map id — the public
/// accessor the fixture tests' invariant checks use (so nothing
/// re-lists the points).
pub fn food_positions(map_id: &str) -> Option<&'static [Point]> {
    match map_id {
        "hz_castle_wall" => Some(MEDIUM_FOOD),
        "hz_castle_wall_lg" => Some(LARGE_FOOD),
        "hz_castle_wall_xl" => Some(EXTRA_LARGE_FOOD),
        _ => None,
    }
}

/// The hazard table for a castle_wall map id, in Go's exact order
/// with duplicates included (the fixture tests' ordered-hazards pin
/// uses this).
pub fn hazards(map_id: &str) -> Option<&'static [Point]> {
    match map_id {
        "hz_castle_wall" => Some(MEDIUM_HAZARDS),
        "hz_castle_wall_lg" => Some(LARGE_HAZARDS),
        "hz_castle_wall_xl" => Some(EXTRA_LARGE_HAZARDS),
        _ => None,
    }
}

/// Go's `setupCastleWallBoard` plus the per-map `SetupBoard`
/// preamble (the `BoardSizes.IsAllowable` refusal and the start-group
/// append). `meta` supplies max players and the single fixed board
/// size; the refusal text is the map's own hand-written one — NOT
/// `MapMeta::validate`'s list text (Go never calls `Validate` for
/// castle_wall). Derives the RNG via `settings.rand_for(0)` (Go's
/// `settings.GetRand(initialBoardState.Turn)` — turn 0 at setup).
pub(crate) fn setup_castle_wall_board(
    meta: &MapMeta,
    start_groups: &[&[Point]],
    hazards: &[Point],
    width: i32,
    height: i32,
    snake_ids: &[String],
    settings: &MapSettings,
) -> Result<BoardState, RulesError> {
    // The size check first, Go's order: each castle_wall map has
    // exactly one fixed size and its own hand-written text
    // ("... on a 11x11 board", singular, lowercase "x"). The fixed
    // size is extracted up front so the impossible non-Fixed arm is
    // an error, not a panic: all three callers are `Fixed`, but the
    // `pub(crate)` family function must not take down the process on
    // a future caller's metadata.
    let (expected_w, expected_h) = match meta.board_sizes {
        BoardSizes::Fixed(sizes) => sizes[0],
        BoardSizes::Any | BoardSizes::Odd { .. } => {
            return Err(RulesError::Ruleset(
                "castle_wall maps have a single fixed board size".to_string(),
            ));
        }
    };
    if !meta.board_sizes.is_allowable(width, height) {
        return Err(RulesError::Ruleset(format!(
            "This map can only be played on a {expected_w}x{expected_h} board"
        )));
    }

    // The start-group append (Go's per-map preamble): group 0 always,
    // group 1 at 5+ snakes, group 2 (xl only) at 9+ snakes. A fresh
    // Vec — Go's `append` copies, so the const tables are never
    // mutated and setup is exact and repeatable.
    let mut positions: Vec<Point> = Vec::with_capacity(start_groups.len() * 4);
    positions.extend_from_slice(start_groups[0]);
    if snake_ids.len() >= 5 && start_groups.len() > 1 {
        positions.extend_from_slice(start_groups[1]);
    }
    if snake_ids.len() > 8 && start_groups.len() > 2 {
        positions.extend_from_slice(start_groups[2]);
    }

    // Go acquires the RNG before the count check (an order that is
    // unobservable — the count refusal never consumes RNG).
    let mut rng = settings.rand_for(0);

    if snake_ids.len() > meta.max_players {
        return Err(RulesError::TooManySnakes);
    }

    // Shuffle the whole appended list; snakes take positions in
    // `snake_ids` order, each a 3-cell stack of its head at full
    // health (Go's `editor.PlaceSnake` appends in iteration order).
    shuffle_slice(&mut *rng, &mut positions);
    let snakes = snake_ids
        .iter()
        .zip(&positions)
        .map(|(id, &head)| Snake {
            id: id.clone(),
            body: vec![head; SNAKE_START_SIZE],
            health: SNAKE_MAX_HEALTH,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        })
        .collect();

    // No food at setup; the hazards in Go's list order, duplicates
    // included.
    Ok(BoardState {
        turn: 0,
        width,
        height,
        food: Vec::new(),
        snakes,
        hazards: hazards.to_vec(),
    })
}

/// Go's `updateCastleWallBoard`: no food before turn 10 (the board
/// turn as-is, no `+1`); skip when `board.food.len() == max_food`
/// (equality, not `>=` — a hand-built board above the cap still
/// spawns); shuffle a FRESH COPY of `food_candidates` via
/// `settings.rand_for(board.turn)` (Go shuffles the package-global
/// slice in place — the documented divergence, see the module doc);
/// add the first candidate that is not on any snake body cell (all
/// snakes, eliminated ones included), not 4-adjacent to any snake
/// head, not on existing food and not 4-adjacent to existing food —
/// at most one per turn. Hazards are ignored; no error path.
pub(crate) fn update_castle_wall_board(
    max_food: usize,
    food_candidates: &[Point],
    board: &mut BoardState,
    settings: &MapSettings,
) {
    // No food spawning for the first 10 turns.
    if board.turn < 10 {
        return;
    }

    // Skip food spawn when max food is present — the equality check
    // runs before the shuffle, so the hook stops consuming RNG once
    // food is at the cap.
    if board.food.len() == max_food {
        return;
    }

    let mut candidates = food_candidates.to_vec();
    let mut rng = settings.rand_for(board.turn);
    shuffle_slice(&mut *rng, &mut candidates);

    // Find-then-push: every test below reads the pre-hook board
    // immutably (Go's hook sees `lastBoardState` plus an editor over
    // a clone; castle_wall never reads after its single write).
    let candidate = candidates.iter().copied().find(|&f| {
        !board.snakes.iter().any(|s| s.body.contains(&f))
            && !board
                .snakes
                .iter()
                .any(|s| s.head().manhattan_distance(f) == 1)
            && !board.food.contains(&f)
            && !board.food.iter().any(|&e| e.manhattan_distance(f) == 1)
    });
    if let Some(f) = candidate {
        board.food.push(f);
    }
}

/// Go's `CastleWallMediumHazardsMap` — `hz_castle_wall`.
pub struct CastleWallMediumHazardsMap;

impl GameMap for CastleWallMediumHazardsMap {
    fn id(&self) -> &'static str {
        "hz_castle_wall"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_castle_wall",
            author: "bcambl",
            description: "Wall of hazards around the board with dangerous bridges",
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

    /// Go `SetupBoard`: the size refusal, the start-group append, then
    /// the family setup. The refusal order is size before count, as in
    /// Go.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_castle_wall_board(
            &self.meta(),
            &MEDIUM_START_POSITIONS,
            MEDIUM_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook, cap 2.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        update_castle_wall_board(2, MEDIUM_FOOD, board, settings);
        Ok(())
    }
}

/// Go's `CastleWallLargeHazardsMap` — `hz_castle_wall_lg`.
pub struct CastleWallLargeHazardsMap;

impl GameMap for CastleWallLargeHazardsMap {
    fn id(&self) -> &'static str {
        "hz_castle_wall_lg"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_castle_wall_lg",
            author: "bcambl",
            description: "Wall of hazards around the board with dangerous bridges",
            version: 1,
            min_players: 1,
            max_players: 8,
            board_sizes: BoardSizes::Fixed(&[(19, 19)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: the size refusal, the start-group append, then
    /// the family setup.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_castle_wall_board(
            &self.meta(),
            &LARGE_START_POSITIONS,
            LARGE_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook, cap 2.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        update_castle_wall_board(2, LARGE_FOOD, board, settings);
        Ok(())
    }
}

/// Go's `CastleWallExtraLargeHazardsMap` — `hz_castle_wall_xl`.
pub struct CastleWallExtraLargeHazardsMap;

impl GameMap for CastleWallExtraLargeHazardsMap {
    fn id(&self) -> &'static str {
        "hz_castle_wall_xl"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_castle_wall_xl",
            author: "bcambl",
            description: "Wall of hazards around the board with dangerous bridges",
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

    /// Go `SetupBoard`: the size refusal, the start-group append
    /// (three groups here — group 2 at 9+ snakes), then the family
    /// setup.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        setup_castle_wall_board(
            &self.meta(),
            &EXTRA_LARGE_START_POSITIONS,
            EXTRA_LARGE_HAZARDS,
            width,
            height,
            snake_ids,
            settings,
        )
    }

    /// Go `PostUpdateBoard`: the family food hook, cap 4.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        update_castle_wall_board(4, EXTRA_LARGE_FOOD, board, settings);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, get_map};
    use crate::types::StandardSettings;

    /// The Go-test settings shape: every food/hazard param 0 and
    /// shrink 0 — Go's empty `rules.Settings{}`.
    fn go_test_settings() -> MapSettings {
        MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 0,
            },
            shrink_every_n_turns: 0,
            rand: MapRand::Min,
        }
    }

    fn settings_with(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 0,
            },
            shrink_every_n_turns: 0,
            rand,
        }
    }

    fn ids(count: usize) -> Vec<String> {
        (0..count).map(|i| i.to_string()).collect()
    }

    fn heads(board: &BoardState) -> Vec<(i32, i32)> {
        board
            .snakes
            .iter()
            .map(|s| (s.head().x, s.head().y))
            .collect()
    }

    /// The whole appended start list for a snake count, in Go's
    /// group-append order.
    fn appended_starts(start_groups: &[&[Point]], count: usize) -> Vec<(i32, i32)> {
        let mut positions: Vec<(i32, i32)> = start_groups[0].iter().map(|p| (p.x, p.y)).collect();
        if count >= 5 && start_groups.len() > 1 {
            positions.extend(start_groups[1].iter().map(|p| (p.x, p.y)));
        }
        if count > 8 && start_groups.len() > 2 {
            positions.extend(start_groups[2].iter().map(|p| (p.x, p.y)));
        }
        positions
    }

    /// Port of Go's `TestCastleWallHazardsMap`
    /// (`maps/castle_wall_test.go`; rand is irrelevant to a refusal).
    #[test]
    fn go_test_castle_wall_hazards_map() {
        let settings = go_test_settings();

        // The 7x7 refusal (the port asserts the exact Display text).
        let err = CastleWallMediumHazardsMap
            .setup_board(7, 7, &ids(1), &settings)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on a 11x11 board"
        );

        // All the supported sizes: setup is `Ok`, hazards non-empty —
        // the port pins the exact entry counts (duplicates included)
        // and that frame-0 food is empty.
        for (map, size, entries) in [
            (&CastleWallMediumHazardsMap as &dyn GameMap, 11, 28),
            (&CastleWallLargeHazardsMap as &dyn GameMap, 19, 112),
            (&CastleWallExtraLargeHazardsMap as &dyn GameMap, 25, 160),
        ] {
            let board = map
                .setup_board(size, size, &ids(1), &settings)
                .unwrap_or_else(|e| panic!("{}x{} setup: {e}", size, size));
            assert!(
                !board.hazards.is_empty(),
                "{size}x{size}: hazards must be non-empty"
            );
            assert_eq!(
                board.hazards.len(),
                entries,
                "{size}x{size}: the hazard entry count (duplicates included)"
            );
            assert!(board.food.is_empty(), "{size}x{size}: no food at setup");
        }
    }

    /// Port of Go's `TestCastleWallMaps`
    /// (`maps/castle_wall_internal_test.go`; Min — Go iterates
    /// `Meta().BoardSizes` with `MaxPlayers` snakes). The port adds
    /// the stronger Min check: the heads are pairwise distinct and
    /// exactly the first N entries of the appended group list
    /// (MinRand's no-op shuffle).
    #[test]
    fn go_test_castle_wall_maps() {
        let settings = go_test_settings();
        let cases = [
            (
                &CastleWallMediumHazardsMap as &dyn GameMap,
                &MEDIUM_START_POSITIONS[..],
            ),
            (
                &CastleWallLargeHazardsMap as &dyn GameMap,
                &LARGE_START_POSITIONS[..],
            ),
            (
                &CastleWallExtraLargeHazardsMap as &dyn GameMap,
                &EXTRA_LARGE_START_POSITIONS[..],
            ),
        ];

        for (map, start_groups) in cases {
            let meta = map.meta();
            let (width, height) = match meta.board_sizes {
                BoardSizes::Fixed(sizes) => sizes[0],
                _ => panic!("{}: a single fixed size", map.id()),
            };
            let count = meta.max_players;
            let board = map
                .setup_board(width, height, &ids(count), &settings)
                .unwrap();

            let starts = appended_starts(start_groups, count);
            for (i, snake) in board.snakes.iter().enumerate() {
                assert_eq!(
                    snake.body.len(),
                    SNAKE_START_SIZE,
                    "{}: snake {i} length",
                    map.id()
                );
                assert_eq!(
                    snake.health,
                    SNAKE_MAX_HEALTH,
                    "{}: snake {i} health",
                    map.id()
                );
                assert!(!snake.id.is_empty(), "{}: snake {i} id", map.id());
                let head = (snake.head().x, snake.head().y);
                // Go's check: the head is one of the start positions.
                assert!(
                    starts.contains(&head),
                    "{}: snake {i} head {head:?} must be a start position",
                    map.id()
                );
                // The port's stronger check: MinRand's no-op shuffle
                // gives snake i exactly the i-th appended start.
                assert_eq!(
                    head,
                    starts[i],
                    "{}: snake {i} takes the {i}-th start in list order",
                    map.id()
                );
            }
            assert_eq!(heads(&board), starts, "{}: the head order", map.id());
        }
    }

    /// MinRand leaves the appended list untouched, so snake i takes
    /// the i-th entry of the appended group list (rand: Min).
    #[test]
    fn setup_min_rand_head_orders() {
        let settings = settings_with(MapRand::Min);

        let board = CastleWallMediumHazardsMap
            .setup_board(11, 11, &ids(2), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 1), (1, 9)]);

        let board = CastleWallLargeHazardsMap
            .setup_board(19, 19, &ids(2), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 1), (1, 17)]);

        let board = CastleWallExtraLargeHazardsMap
            .setup_board(25, 25, &ids(2), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 5), (1, 19)]);

        // 5 snakes: group 0 + group 1, list order.
        let board = CastleWallMediumHazardsMap
            .setup_board(11, 11, &ids(5), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 1), (1, 9), (9, 1), (9, 9), (1, 5)]);

        // xl 9 snakes: the 12-long list's first 9; xl 12: all 12.
        let board = CastleWallExtraLargeHazardsMap
            .setup_board(25, 25, &ids(9), &settings)
            .unwrap();
        assert_eq!(
            heads(&board),
            vec![
                (1, 5),
                (1, 19),
                (23, 5),
                (23, 19),
                (5, 1),
                (5, 23),
                (19, 1),
                (19, 23),
                (1, 12),
            ]
        );
        let board = CastleWallExtraLargeHazardsMap
            .setup_board(25, 25, &ids(12), &settings)
            .unwrap();
        assert_eq!(
            heads(&board),
            appended_starts(&EXTRA_LARGE_START_POSITIONS, 12)
        );
    }

    /// MaxRand's Shuffle rotates the appended list left by one, so
    /// snake i takes entry `(i + 1) % n` (rand: Max — derived from
    /// MaxRand's rotate; if a Go fixture ever disagrees, Go wins).
    #[test]
    fn setup_max_rand_rotates_by_one() {
        let settings = settings_with(MapRand::Max);

        let board = CastleWallMediumHazardsMap
            .setup_board(11, 11, &ids(2), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 9), (9, 1)]);

        let board = CastleWallLargeHazardsMap
            .setup_board(19, 19, &ids(2), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 17), (17, 1)]);

        let board = CastleWallExtraLargeHazardsMap
            .setup_board(25, 25, &ids(2), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 19), (23, 5)]);

        // 5 snakes (8-long list rotated left by one).
        let board = CastleWallMediumHazardsMap
            .setup_board(11, 11, &ids(5), &settings)
            .unwrap();
        assert_eq!(heads(&board), vec![(1, 9), (9, 1), (9, 9), (1, 5), (5, 1)]);

        // xl 9 snakes (12-long list rotated left by one).
        let board = CastleWallExtraLargeHazardsMap
            .setup_board(25, 25, &ids(9), &settings)
            .unwrap();
        assert_eq!(
            heads(&board),
            vec![
                (1, 19),
                (23, 5),
                (23, 19),
                (5, 1),
                (5, 23),
                (19, 1),
                (19, 23),
                (1, 12),
                (12, 23),
            ]
        );
    }

    /// The map's own size text, exactly, on every refused shape (the
    /// text is the map's hand-written `RulesetError`, never
    /// `Validate`'s list text; rand unused).
    #[test]
    fn setup_refuses_wrong_size_with_go_text() {
        let settings = go_test_settings();
        let one = ids(1);

        for (width, height, text) in [
            (19, 11, "This map can only be played on a 11x11 board"),
            (19, 19, "This map can only be played on a 11x11 board"),
            (25, 25, "This map can only be played on a 11x11 board"),
            (11, 19, "This map can only be played on a 11x11 board"),
            (7, 7, "This map can only be played on a 11x11 board"),
        ] {
            let err = CastleWallMediumHazardsMap
                .setup_board(width, height, &one, &settings)
                .unwrap_err();
            assert_eq!(err.to_string(), text, "{width}x{height} on medium");
        }

        for (width, height, text) in [
            (11, 11, "This map can only be played on a 19x19 board"),
            (19, 11, "This map can only be played on a 19x19 board"),
            (11, 19, "This map can only be played on a 19x19 board"),
        ] {
            let err = CastleWallLargeHazardsMap
                .setup_board(width, height, &one, &settings)
                .unwrap_err();
            assert_eq!(err.to_string(), text, "{width}x{height} on lg");
        }

        for (width, height, text) in [
            (19, 19, "This map can only be played on a 25x25 board"),
            (11, 11, "This map can only be played on a 25x25 board"),
        ] {
            let err = CastleWallExtraLargeHazardsMap
                .setup_board(width, height, &one, &settings)
                .unwrap_err();
            assert_eq!(err.to_string(), text, "{width}x{height} on xl");
        }
    }

    /// `ErrorTooManySnakes` with Go's Display text, checked after the
    /// size refusal (Go's order); exactly max is `Ok` (rand: Min).
    #[test]
    fn setup_refuses_too_many_snakes_after_the_size_check() {
        let settings = go_test_settings();

        for (map, size, max, invalid_size) in [
            (&CastleWallMediumHazardsMap as &dyn GameMap, 11, 8, 19),
            (&CastleWallLargeHazardsMap as &dyn GameMap, 19, 8, 11),
            (&CastleWallExtraLargeHazardsMap as &dyn GameMap, 25, 12, 19),
        ] {
            // Exactly max is Ok (the boundary).
            map.setup_board(size, size, &ids(max), &settings)
                .unwrap_or_else(|e| panic!("{}: {max} snakes must be Ok: {e}", map.id()));

            let err = map
                .setup_board(size, size, &ids(max + 1), &settings)
                .unwrap_err();
            assert_eq!(err, RulesError::TooManySnakes, "{}", map.id());
            assert_eq!(
                err.to_string(),
                "too many snakes for fixed start positions",
                "{}",
                map.id()
            );

            // Size and count both invalid: the size text (Go checks
            // size first).
            let err = map
                .setup_board(invalid_size, invalid_size, &ids(max + 1), &settings)
                .unwrap_err();
            assert!(
                err.to_string()
                    .starts_with("This map can only be played on a "),
                "{}: the size refusal must win over the count: {err}",
                map.id()
            );
            assert_ne!(err, RulesError::TooManySnakes, "{}", map.id());
        }
    }

    /// Zero snakes is `Ok` with an empty board (Go runs the game to
    /// completion; arena's CLI pre-flight refuses 0 earlier — the
    /// pre-existing divergence, not this map's).
    #[test]
    fn setup_accepts_zero_snakes() {
        let settings = go_test_settings();
        let board = CastleWallMediumHazardsMap
            .setup_board(11, 11, &[], &settings)
            .unwrap();
        assert_eq!(board.snakes.len(), 0);
        assert_eq!(board.hazards.len(), 28);
        assert_eq!(board.food.len(), 0);
    }

    /// The setup is deterministic and repeatable: the const tables
    /// are never mutated (the shuffle runs on a fresh copy), so the
    /// same settings give identical boards (Min and Seeded; the
    /// Seeded non-vacuity check finds two seeds that differ).
    #[test]
    fn setup_is_deterministic_and_repeatable() {
        for rand in [MapRand::Min, MapRand::Seeded(7)] {
            let settings = settings_with(rand);
            let a = CastleWallMediumHazardsMap
                .setup_board(11, 11, &ids(5), &settings)
                .unwrap();
            let b = CastleWallMediumHazardsMap
                .setup_board(11, 11, &ids(5), &settings)
                .unwrap();
            assert_eq!(a, b, "{rand:?}: the same settings twice");
        }

        // Non-vacuity: some pair of seeds in 1..=20 shuffles 8 start
        // positions differently.
        let differ = (1..=20).any(|k| {
            let a = CastleWallMediumHazardsMap
                .setup_board(11, 11, &ids(5), &settings_with(MapRand::Seeded(k)))
                .unwrap();
            let b = CastleWallMediumHazardsMap
                .setup_board(11, 11, &ids(5), &settings_with(MapRand::Seeded(k + 1)))
                .unwrap();
            a != b
        });
        assert!(differ, "two adjacent seeds must disagree somewhere");
    }

    /// The expected pictures (row y = height-1 first; `#` = hazard,
    /// `B` = a doubled bridge-flank hazard, `.` = open) — the unique
    /// sets of the tables render to exactly these. `EXPECTED_*`
    /// names, never the parent const names (a same-named local const
    /// would shadow the glob import with no warning).
    const EXPECTED_MEDIUM_PICTURE: [&str; 11] = [
        "...........", // y=10
        "...........", // y=9
        "..##B.B##..", // y=8
        "..#.....#..", // y=7
        "..B.....B..", // y=6
        "...........", // y=5
        "..B.....B..", // y=4
        "..#.....#..", // y=3
        "..##B.B##..", // y=2
        "...........", // y=1
        "...........", // y=0
    ];

    const EXPECTED_LARGE_PICTURE: [&str; 19] = [
        "...................", // y=18
        "...................", // y=17
        "..#####B.B.B#####..", // y=16
        "..#####B.B.B#####..", // y=15
        "..##...........##..", // y=14
        "..##...........##..", // y=13
        "..##...........##..", // y=12
        "..BB...........BB..", // y=11
        "...................", // y=10
        "..BB...........BB..", // y=9
        "...................", // y=8
        "..BB...........BB..", // y=7
        "..##...........##..", // y=6
        "..##...........##..", // y=5
        "..##...........##..", // y=4
        "..#####B.B.B#####..", // y=3
        "..#####B.B.B#####..", // y=2
        "...................", // y=1
        "...................", // y=0
    ];

    const EXPECTED_EXTRA_LARGE_PICTURE: [&str; 25] = [
        ".........................", // y=24
        ".........................", // y=23
        ".........................", // y=22
        "...####B.B#B.B#B.B####...", // y=21
        "...####B.B#B.B#B.B####...", // y=20
        "...##...............##...", // y=19
        "...##...............##...", // y=18
        "...BB...............BB...", // y=17
        ".........................", // y=16
        "...BB...............BB...", // y=15
        "...##...............##...", // y=14
        "...BB...............BB...", // y=13
        ".........................", // y=12
        "...BB...............BB...", // y=11
        "...##...............##...", // y=10
        "...BB...............BB...", // y=9
        ".........................", // y=8
        "...BB...............BB...", // y=7
        "...##...............##...", // y=6
        "...##...............##...", // y=5
        "...####B.B#B.B#B.B####...", // y=4
        "...####B.B#B.B#B.B####...", // y=3
        ".........................", // y=2
        ".........................", // y=1
        ".........................", // y=0
    ];

    /// Render a hazard table's unique set as the doc picture (`B` for
    /// cells that appear exactly twice, `#` once, `.` never).
    fn render_picture(table: &[Point], size: i32) -> Vec<String> {
        let rows: Vec<String> = (0..size)
            .rev()
            .map(|y| {
                (0..size)
                    .map(|x| {
                        let count = table.iter().filter(|p| p.x == x && p.y == y).count();
                        match count {
                            0 => '.',
                            1 => '#',
                            2 => 'B',
                            _ => panic!("a cell stacked more than twice: ({x},{y}) x{count}"),
                        }
                    })
                    .collect()
            })
            .collect();
        rows
    }

    /// The data tables match Go's pins: entry counts 28/112/160,
    /// unique counts 20/88/112, every entry on-board, the doubled
    /// cells are exactly Go's lists (each twice), and the unique sets
    /// render to the doc pictures.
    #[test]
    fn hazards_tables_match_go_counts() {
        let medium_doubled = [
            (2, 4),
            (2, 6),
            (4, 2),
            (4, 8),
            (6, 2),
            (6, 8),
            (8, 4),
            (8, 6),
        ];
        let large_doubled = [
            (2, 7),
            (2, 9),
            (2, 11),
            (3, 7),
            (3, 9),
            (3, 11),
            (7, 2),
            (7, 3),
            (7, 15),
            (7, 16),
            (9, 2),
            (9, 3),
            (9, 15),
            (9, 16),
            (11, 2),
            (11, 3),
            (11, 15),
            (11, 16),
            (15, 7),
            (15, 9),
            (15, 11),
            (16, 7),
            (16, 9),
            (16, 11),
        ];
        let extra_large_doubled = [
            (3, 7),
            (3, 9),
            (3, 11),
            (3, 13),
            (3, 15),
            (3, 17),
            (4, 7),
            (4, 9),
            (4, 11),
            (4, 13),
            (4, 15),
            (4, 17),
            (7, 3),
            (7, 4),
            (7, 20),
            (7, 21),
            (9, 3),
            (9, 4),
            (9, 20),
            (9, 21),
            (11, 3),
            (11, 4),
            (11, 20),
            (11, 21),
            (13, 3),
            (13, 4),
            (13, 20),
            (13, 21),
            (15, 3),
            (15, 4),
            (15, 20),
            (15, 21),
            (17, 3),
            (17, 4),
            (17, 20),
            (17, 21),
            (20, 7),
            (20, 9),
            (20, 11),
            (20, 13),
            (20, 15),
            (20, 17),
            (21, 7),
            (21, 9),
            (21, 11),
            (21, 13),
            (21, 15),
            (21, 17),
        ];

        for (id, table, size, entries, unique, doubled, picture) in [
            (
                "hz_castle_wall",
                MEDIUM_HAZARDS,
                11,
                28,
                20,
                &medium_doubled[..],
                &EXPECTED_MEDIUM_PICTURE[..],
            ),
            (
                "hz_castle_wall_lg",
                LARGE_HAZARDS,
                19,
                112,
                88,
                &large_doubled[..],
                &EXPECTED_LARGE_PICTURE[..],
            ),
            (
                "hz_castle_wall_xl",
                EXTRA_LARGE_HAZARDS,
                25,
                160,
                112,
                &extra_large_doubled[..],
                &EXPECTED_EXTRA_LARGE_PICTURE[..],
            ),
        ] {
            assert_eq!(table.len(), entries, "{id}: entry count");
            let unique_set: std::collections::BTreeSet<(i32, i32)> =
                table.iter().map(|p| (p.x, p.y)).collect();
            assert_eq!(unique_set.len(), unique, "{id}: unique count");

            for p in table {
                assert!(
                    p.x >= 0 && p.x < size && p.y >= 0 && p.y < size,
                    "{id}: hazard {p:?} off the {size}x{size} board"
                );
            }

            // Every doubled cell appears exactly twice, and the
            // doubled set is exactly Go's list.
            let actual_doubled: Vec<(i32, i32)> = unique_set
                .iter()
                .copied()
                .filter(|&c| table.iter().filter(|p| (p.x, p.y) == c).count() == 2)
                .collect();
            let expected_doubled: std::collections::BTreeSet<(i32, i32)> =
                doubled.iter().copied().collect();
            assert_eq!(
                actual_doubled
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>(),
                expected_doubled,
                "{id}: the doubled (bridge) cells"
            );
            for cell in doubled {
                assert_eq!(
                    table.iter().filter(|p| (p.x, p.y) == *cell).count(),
                    2,
                    "{id}: {cell:?} must appear exactly twice"
                );
            }

            let rendered = render_picture(table, size);
            assert_eq!(rendered.as_slice(), picture, "{id}: the picture");
        }
    }

    /// A hand-built board at the given turn.
    fn board_at(width: i32, height: i32, turn: i32) -> BoardState {
        BoardState {
            turn,
            width,
            height,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        }
    }

    /// No food before turn 10, and the board is otherwise unchanged
    /// (rand: Min).
    #[test]
    fn post_update_no_food_before_turn_10() {
        let settings = go_test_settings();
        for turn in 0..=9 {
            let mut board = board_at(11, 11, turn);
            CastleWallMediumHazardsMap
                .post_update_board(&mut board, &settings)
                .unwrap();
            assert!(board.food.is_empty(), "turn {turn}: no food before turn 10");
            assert_eq!(board, board_at(11, 11, turn), "turn {turn}: unchanged");
        }
    }

    /// The cap check is equality: at the cap nothing is added; ABOVE
    /// the cap (a hand-built board) the hook still spawns — Go's
    /// exact `len(food) == maxFood` semantics (rand: Min).
    #[test]
    fn post_update_food_cap_is_equality() {
        let settings = go_test_settings();

        // At the cap: no add.
        let mut board = board_at(11, 11, 20);
        board.food = vec![Point::new(2, 5), Point::new(5, 2)];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![Point::new(2, 5), Point::new(5, 2)],
            "at the cap: nothing is added"
        );

        // Above the cap (3 with maxFood 2): the hook still adds one
        // (the first candidate, (2,5) under Min).
        let mut board = board_at(11, 11, 20);
        board.food = vec![Point::new(0, 0), Point::new(0, 1), Point::new(0, 2)];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![
                Point::new(0, 0),
                Point::new(0, 1),
                Point::new(0, 2),
                Point::new(2, 5)
            ],
            "above the cap: the hook still tries to add (equality, not >=)"
        );
    }

    /// MinRand's no-op shuffle walks the candidate list in order, one
    /// per turn, until the cap (rand: Min).
    #[test]
    fn post_update_min_rand_walks_the_candidate_list() {
        let settings = go_test_settings();

        // The empty board: turn 10 adds (2,5), turn 11 adds (5,2),
        // turn 12 nothing (cap 2).
        let mut board = board_at(11, 11, 10);
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board.food, vec![Point::new(2, 5)]);

        board.turn = 11;
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board.food, vec![Point::new(2, 5), Point::new(5, 2)]);

        board.turn = 12;
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![Point::new(2, 5), Point::new(5, 2)],
            "the cap stops the adds"
        );

        // With two snakes placed away from the candidates, the same
        // order (the bodies and heads never interfere).
        let mut board = board_at(11, 11, 10);
        board.snakes = vec![
            crate::test_utils::make_snake("s0", &[(1, 1), (1, 1), (1, 1)], 100),
            crate::test_utils::make_snake("s1", &[(9, 9), (9, 9), (9, 9)], 100),
        ];
        board.turn = 10;
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board.food, vec![Point::new(2, 5)]);
        board.turn = 11;
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board.food, vec![Point::new(2, 5), Point::new(5, 2)]);

        // xl's cap is 4: turns 10..=13 add four candidates, then
        // stop. The fourth is (8,3), not the list's (4,8): the
        // "same passage" rule skips (4,8)/(4,12)/(4,16), each
        // manhattan-1 from existing food (Go's fixture agrees).
        let settings_xl = go_test_settings();
        let mut board = board_at(25, 25, 10);
        for turn in 10..=14 {
            board.turn = turn;
            CastleWallExtraLargeHazardsMap
                .post_update_board(&mut board, &settings_xl)
                .unwrap();
        }
        assert_eq!(
            board.food.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>(),
            vec![(3, 8), (3, 12), (3, 16), (8, 3)],
            "xl: four candidates, then the cap"
        );
    }

    /// MaxRand's rotate puts the second list entry first, so the
    /// turn-10 add on an empty board is (5,2) (rand: Max).
    #[test]
    fn post_update_max_rand_rotates_the_candidate_list() {
        let settings = settings_with(MapRand::Max);
        let mut board = board_at(11, 11, 10);
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![Point::new(5, 2)],
            "MaxRand rotates [(2,5),(5,2),(5,8),(8,5)] to [(5,2),...]"
        );
    }

    /// An eliminated snake's body still blocks a candidate cell — Go
    /// iterates all snakes with no elimination filter (rand: Min).
    #[test]
    fn post_update_skips_eliminated_snake_bodies() {
        let settings = go_test_settings();
        let mut board = board_at(11, 11, 10);
        let mut dead = crate::test_utils::make_snake("s0", &[(2, 5), (2, 5), (2, 5)], 0);
        dead.eliminated_cause = EliminationCause::Hazard;
        dead.eliminated_on_turn = 9;
        board.snakes = vec![dead];

        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![Point::new(5, 2)],
            "the eliminated body blocks (2,5); the next candidate is chosen"
        );
    }

    /// One rule per row: a candidate 4-adjacent to a live head is
    /// skipped; the adjacency looks at the HEAD only (a non-head body
    /// cell next to a candidate does not block); an eliminated
    /// snake's head still blocks; a candidate on existing food is
    /// skipped; 4-adjacent to existing food is skipped; ON a stacked
    /// hazard is NOT skipped (hazards are ignored) (rand: Min).
    #[test]
    fn post_update_avoids_heads_and_food() {
        let settings = go_test_settings();

        // A head 4-adjacent to (2,5) skips it.
        let mut board = board_at(11, 11, 10);
        board.snakes = vec![crate::test_utils::make_snake(
            "s0",
            &[(2, 4), (2, 4), (2, 4)],
            100,
        )];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board.food, vec![Point::new(5, 2)]);

        // Adjacency is head-only: the head (1,4) sits at manhattan 2
        // from (2,5), so the non-head body cell (2,4) next to (2,5)
        // must NOT block it (Go tests `i == 0` only).
        let mut board = board_at(11, 11, 10);
        board.snakes = vec![crate::test_utils::make_snake(
            "s0",
            &[(1, 4), (2, 4), (3, 4)],
            100,
        )];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![Point::new(2, 5)],
            "a non-head body cell adjacent to (2,5) does not block it"
        );

        // An eliminated snake's head still blocks: (2,4) is
        // 4-adjacent to (2,5) and the body never covers (2,5), so
        // only the dead head's adjacency rejects it (Go iterates all
        // snakes with no elimination filter).
        let mut board = board_at(11, 11, 10);
        let mut dead = crate::test_utils::make_snake("s0", &[(2, 4), (2, 3), (2, 2)], 0);
        dead.eliminated_cause = EliminationCause::Hazard;
        dead.eliminated_on_turn = 9;
        board.snakes = vec![dead];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![Point::new(5, 2)],
            "the eliminated head (2,4) blocks (2,5); the next candidate is chosen"
        );

        // A candidate on existing food is skipped.
        let mut board = board_at(11, 11, 10);
        board.food = vec![Point::new(2, 5)];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board.food, vec![Point::new(2, 5), Point::new(5, 2)]);

        // A candidate 4-adjacent to existing food is skipped ("same
        // passage").
        let mut board = board_at(11, 11, 10);
        board.food = vec![Point::new(2, 4)];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board.food, vec![Point::new(2, 4), Point::new(5, 2)]);

        // A candidate sitting on a stacked hazard is NOT skipped.
        let mut board = board_at(11, 11, 10);
        board.hazards = vec![Point::new(2, 5), Point::new(2, 5)];
        CastleWallMediumHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food,
            vec![Point::new(2, 5)],
            "hazards are ignored by the food rule"
        );
    }

    /// At most one food per turn even when many candidates pass
    /// (rand: Min).
    #[test]
    fn post_update_adds_at_most_one_per_turn() {
        let settings = go_test_settings();
        let mut board = board_at(19, 19, 10);
        CastleWallLargeHazardsMap
            .post_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(
            board.food.len(),
            1,
            "16 candidates pass on an empty board — exactly one is added"
        );
    }

    /// Seeded invariants: for seeds 1..=50 and turns 10..=30, on the
    /// setup board, every call adds 0 or 1 food from the map's
    /// candidate list; the count never exceeds maxFood; no food ever
    /// sits on a body, manhattan-1 from a head, on existing food or
    /// manhattan-1 from existing food (rand: Seeded invariants).
    #[test]
    fn post_update_seeded_invariants() {
        for (map, max_food) in [
            (&CastleWallMediumHazardsMap as &dyn GameMap, 2usize),
            (&CastleWallLargeHazardsMap as &dyn GameMap, 2),
            (&CastleWallExtraLargeHazardsMap as &dyn GameMap, 4),
        ] {
            let size = match map.meta().board_sizes {
                BoardSizes::Fixed(sizes) => sizes[0].0,
                _ => panic!("{}: a single fixed square size", map.id()),
            };
            let candidates = food_positions(map.id()).unwrap();
            for count in [2usize, map.meta().max_players] {
                let snake_ids = ids(count);
                for seed in 1..=50u64 {
                    let settings = settings_with(MapRand::Seeded(seed));
                    let mut board = map.setup_board(size, size, &snake_ids, &settings).unwrap();

                    for turn in 10..=30 {
                        board.turn = turn;
                        let before = board.food.len();
                        map.post_update_board(&mut board, &settings).unwrap();
                        assert!(
                            board.food.len() <= before + 1,
                            "{} {count} snakes seed {seed} turn {turn}: at most one add",
                            map.id()
                        );
                        assert!(
                            board.food.len() <= max_food,
                            "{} {count} snakes seed {seed} turn {turn}: the cap",
                            map.id()
                        );
                        for f in &board.food {
                            assert!(
                                candidates.contains(f),
                                "{}: {f:?} is not a candidate",
                                map.id()
                            );
                            assert!(
                                !board.snakes.iter().any(|s| s.body.contains(f)),
                                "{}: {f:?} sits on a body",
                                map.id()
                            );
                            assert!(
                                !board
                                    .snakes
                                    .iter()
                                    .any(|s| s.head().manhattan_distance(*f) == 1),
                                "{}: {f:?} sits next to a head",
                                map.id()
                            );
                        }
                        for (i, a) in board.food.iter().enumerate() {
                            for b in &board.food[i + 1..] {
                                assert!(
                                    a.manhattan_distance(*b) != 1,
                                    "{}: food {a:?} and {b:?} are adjacent",
                                    map.id()
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// The pre hook is the trait default: a no-op.
    #[test]
    fn pre_update_is_a_no_op() {
        let settings = go_test_settings();
        let mut board = CastleWallMediumHazardsMap
            .setup_board(11, 11, &ids(2), &settings)
            .unwrap();
        let before = board.clone();
        CastleWallMediumHazardsMap
            .pre_update_board(&mut board, &settings)
            .unwrap();
        assert_eq!(board, before);
    }

    /// Every metadata field, verbatim from Go (the name is the ID
    /// string itself).
    #[test]
    fn meta_matches_go() {
        for (map, id, max_players, sizes) in [
            (
                &CastleWallMediumHazardsMap as &dyn GameMap,
                "hz_castle_wall",
                8usize,
                &[(11, 11)][..],
            ),
            (
                &CastleWallLargeHazardsMap as &dyn GameMap,
                "hz_castle_wall_lg",
                8,
                &[(19, 19)][..],
            ),
            (
                &CastleWallExtraLargeHazardsMap as &dyn GameMap,
                "hz_castle_wall_xl",
                12,
                &[(25, 25)][..],
            ),
        ] {
            let m = map.meta();
            assert_eq!(m.name, id, "{id}: name");
            assert_eq!(m.author, "bcambl", "{id}: author");
            assert_eq!(
                m.description, "Wall of hazards around the board with dangerous bridges",
                "{id}: description"
            );
            assert_eq!(m.version, 1, "{id}: version");
            assert_eq!(m.min_players, 1, "{id}: min_players");
            assert_eq!(m.max_players, max_players, "{id}: max_players");
            assert_eq!(m.board_sizes, BoardSizes::Fixed(sizes), "{id}: board_sizes");
            assert_eq!(
                m.tags,
                &[
                    TAG_FOOD_PLACEMENT,
                    TAG_HAZARD_PLACEMENT,
                    TAG_SNAKE_PLACEMENT
                ],
                "{id}: tags (Go's order)"
            );
            assert!(
                !map.owns_player_and_size_refusals(),
                "{id}: the flag stays false (Go never calls Validate here)"
            );
        }

        // The registry resolves each id (with the registry commit).
        for id in ["hz_castle_wall", "hz_castle_wall_lg", "hz_castle_wall_xl"] {
            let map = get_map(id).unwrap_or_else(|| panic!("'{id}' missing from the registry"));
            assert_eq!(map.id(), id);
        }
    }

    /// The accessors: the three lists for the three ids, `None`
    /// otherwise (nothing re-lists the points).
    #[test]
    fn food_positions_accessor() {
        assert_eq!(food_positions("hz_castle_wall"), Some(MEDIUM_FOOD));
        assert_eq!(food_positions("hz_castle_wall_lg"), Some(LARGE_FOOD));
        assert_eq!(food_positions("hz_castle_wall_xl"), Some(EXTRA_LARGE_FOOD));
        assert_eq!(food_positions("sinkholes"), None);
        assert_eq!(food_positions(""), None);

        assert_eq!(hazards("hz_castle_wall"), Some(MEDIUM_HAZARDS));
        assert_eq!(hazards("hz_castle_wall_lg"), Some(LARGE_HAZARDS));
        assert_eq!(hazards("hz_castle_wall_xl"), Some(EXTRA_LARGE_HAZARDS));
        assert_eq!(hazards("sinkholes"), None);
        assert_eq!(hazards(""), None);
    }
}
