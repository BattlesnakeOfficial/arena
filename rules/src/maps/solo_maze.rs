//! Go's `SoloMazeMap` (maps/solo_maze.go at rules `87e094e`) —
//! `solo_maze`: a single-player map that generates a random maze
//! (recursive division), places the snake at the maze origin with a
//! stacked tail, one food at a distance, walls the outside of the maze
//! with hazards, and regenerates a BIGGER maze every time the food is
//! gone. Near the end the food runs away when the head gets close
//! ("evil mode").
//!
//! # The level, stored on the board
//!
//! The maze level lives as hazards in row `y = 0` (Go's
//! `WriteBitState`/`ReadBitState`): `level` in binary, MSB at `x = 0`,
//! left-padded with `0` bits to the board width. Row 0 is reserved —
//! the maze and the outer walls start at `y >= 1` (the centred square
//! always sits at least one row up, because `actual <= min(W, H-2)`) —
//! so the hooks stay stateless and the level survives export and
//! replays for free (the snail precedent: bookkeeping as points inside
//! `hazards`; the bit row is always on-board, so the wire view needs no
//! filtering).
//!
//! # Hazard order
//!
//! `create_maze` lays the board's hazards in a fixed order: the bit row
//! (x ascending, `1` bits only), then the de-duplicated maze walls,
//! then the outer walls (x outer loop `0..W`, y inner loop `1..H`).
//! The Go fixtures compare that order exactly.
//!
//! # Snapshot semantics
//!
//! Go's `PostUpdateBoard(lastBoardState, settings, editor)` reads the
//! incoming board and writes a separate clone (maps/helpers.go's
//! `nextBoardState := previousBoardState.Clone()`); arena's hook gets
//! one `&mut BoardState`. Every read of Go's `lastBoardState` here
//! reads a snapshot taken at hook entry, and every editor write
//! mutates the live board. `create_maze`'s temp board — the clone of
//! the input taken BEFORE the hazards are cleared — is the
//! load-bearing one: `place_food` rejects cells under the PREVIOUS
//! level's walls, ring and bit row, which is why a `MaxRand` level-up
//! sometimes places no food at all (the corner sits under the old ring).

use std::collections::HashSet;

use crate::maps::meta::{
    BoardSizes, TAG_EXPERIMENTAL, TAG_FOOD_PLACEMENT, TAG_HAZARD_PLACEMENT, TAG_SNAKE_PLACEMENT,
};
use crate::maps::{GameMap, MapMeta, MapRng, MapSettings};
use crate::types::{BoardState, EliminationCause, Point, RulesError, SNAKE_MAX_HEALTH, Snake};

/// Go's `INITIAL_MAZE_SIZE`: the maze at level 0 is 7x7 (the minimum
/// board size).
const INITIAL_MAZE_SIZE: i32 = 7;
/// Go's `TURNS_AT_MAX_SIZE`: evil mode starts this many levels past the
/// level whose maze fills the board.
const TURNS_AT_MAX_SIZE: i64 = 5;
/// Go's `EVIL_MODE_DISTANCE_TO_FOOD`: evil mode fires when the head is
/// closer than this to the food.
const EVIL_MODE_DISTANCE_TO_FOOD: i32 = 5;
/// Go's `MAX_TRIES`: food-placement attempts before giving up.
const MAX_TRIES: i32 = 100;

/// Go's `SoloMazeMap` — `solo_maze`.
pub struct SoloMazeMap;

impl GameMap for SoloMazeMap {
    fn id(&self) -> &'static str {
        "solo_maze"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Solo Maze",
            author: "coreyja",
            description: "Solo Maze where you need to find the food",
            version: 1,
            min_players: 1,
            max_players: 1,
            board_sizes: BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19), (19, 21), (25, 25)]),
            tags: &[
                TAG_EXPERIMENTAL,
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: the two refusals in Go's order and text (the
    /// snake count first, then the minimum size), then `CreateMaze` at
    /// level 0. The fixed size list in `meta` is NEVER consulted — Go
    /// runs any board of at least 7x7 (checked live against the Go CLI:
    /// 13x9 runs). The pre-built board is Go's `NewBoardState` +
    /// `InitializeSnakes` (one snake, empty body, health 100); the map
    /// reads the clone and writes the live board through the same
    /// `create_maze` path a level-up takes.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        // Go's first refusal: the count, before the size.
        let [id] = snake_ids else {
            return Err(RulesError::Ruleset(
                "This map requires exactly one snake".into(),
            ));
        };
        if width < INITIAL_MAZE_SIZE || height < INITIAL_MAZE_SIZE {
            return Err(RulesError::Ruleset(format!(
                "This map requires a board size of at least \
                 {INITIAL_MAZE_SIZE}x{INITIAL_MAZE_SIZE}"
            )));
        }

        let mut board = BoardState {
            turn: 0,
            width,
            height,
            food: Vec::new(),
            hazards: Vec::new(),
            snakes: vec![Snake {
                id: id.clone(),
                body: Vec::new(),
                health: SNAKE_MAX_HEALTH,
                eliminated_cause: EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            }],
        };
        let last = board.clone();
        create_maze(&last, &mut board, settings, 0)?;
        Ok(board)
    }

    /// Go `PostUpdateBoard`, in Go's order: read the level; no food →
    /// level up and regenerate the maze; food present and the game
    /// needs to end soon and the head is close → remove the food and
    /// re-place it ("evil mode"). Go's `PreUpdateBoard` is nil — the
    /// trait's default no-op.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        let last = board.clone();
        let mut level = read_bit_state(&last)?;

        if last.food.is_empty() {
            level += 1;
            // Go statement parity: PostUpdateBoard writes the new bit
            // row on the editor board right before CreateMaze, whose
            // ClearHazards then wipes it — create_maze re-writes the
            // row itself.
            write_bit_state(board, level);
            return create_maze(&last, board, settings, level);
        }

        let max = max_board_size(&last);
        let food = last
            .food
            .first()
            .copied()
            .expect("the food branch requires food; unreachable");
        let head = last.snakes.first().and_then(|s| s.body.first().copied());
        let Some(head) = head else {
            // Go would panic on Body[0]; unreachable after setup.
            return Ok(());
        };

        if game_needs_to_end_soon(max, level)
            && head.manhattan_distance(food) < EVIL_MODE_DISTANCE_TO_FOOD
        {
            // Go's RemoveFood: swap-remove. A solo maze board never
            // holds more than one food (setup adds at most one, a
            // level-up only runs with none, evil mode removes the one
            // before adding at most one), so Go's multi-match loop
            // quirks are unreachable and the single swap_remove is its
            // exact behaviour.
            if let Some(i) = board.food.iter().position(|&f| f == food) {
                board.food.swap_remove(i);
            }
            place_food(&last, board, settings, level)?;
        }
        Ok(())
    }

    // pre_update_board: Go returns nil — the trait's default no-op.
    // owns_player_and_size_refusals: false (the trait default) — the
    // coordinator decision: arena's pre-flight answers 0 snakes and
    // > 16 snakes with its own text, and solo_maze's setup answers
    // everything else with Go's.
}

/// Go's `maxBoardSize`: `min(width, height - 2)`.
fn max_board_size(board: &BoardState) -> i32 {
    board.width.min(board.height - 2)
}

/// Go's `gameNeedsToEndSoon`:
/// `level - TURNS_AT_MAX_SIZE > maxBoardSize - INITIAL_MAZE_SIZE`
/// (Go compares the left side as int64).
fn game_needs_to_end_soon(max_board_size: i32, level: i64) -> bool {
    level - TURNS_AT_MAX_SIZE > i64::from(max_board_size - INITIAL_MAZE_SIZE)
}

/// The maze size at `level`: `INITIAL_MAZE_SIZE + level`, capped at
/// `max_board_size`. i64 math, then back to i32 (the result is <=
/// `max_board_size`, so it fits).
fn actual_maze_size(board: &BoardState, level: i64) -> i32 {
    let max = i64::from(max_board_size(board));
    (i64::from(INITIAL_MAZE_SIZE) + level).min(max) as i32
}

/// Go's `AdjustPosition`: centre a maze point on the board —
/// `(p.x + (width - actual) / 2, p.y + (height - actual) / 2)`
/// (integer division, truncating toward zero as Go's does).
fn adjust_position(p: Point, actual: i32, height: i32, width: i32) -> Point {
    let x_adjust = (width - actual) / 2;
    let y_adjust = (height - actual) / 2;
    Point::new(p.x + x_adjust, p.y + y_adjust)
}

/// Go's `ReadBitState`: row 0 read as a binary string, MSB at `x = 0`,
/// parsed as int64. Overflow (more than 63 significant bits) is Go's
/// `strconv.ParseInt` error text. Accumulated with checked arithmetic
/// rather than parsed from the string, so the error text is Go's.
fn read_bit_state(board: &BoardState) -> Result<i64, RulesError> {
    // The full bit string first — Go builds it before ParseInt, so the
    // error message carries every character.
    let mut bits = String::new();
    for x in 0..board.width {
        bits.push(if board.hazards.contains(&Point::new(x, 0)) {
            '1'
        } else {
            '0'
        });
    }

    let mut value: i64 = 0;
    for c in bits.chars() {
        value = value
            .checked_mul(2)
            .and_then(|v| v.checked_add(i64::from(c == '1')))
            .ok_or_else(|| {
                RulesError::Ruleset(format!(
                    "strconv.ParseInt: parsing {bits:?}: value out of range"
                ))
            })?;
    }
    Ok(value)
}

/// Go's `WriteBitState`: `level` in binary, left-padded with `0` to the
/// board width (Go's `%0*s`; the pad character can't matter — every
/// non-`1` character takes the remove branch). A `1` bit appends the
/// point; a `0` bit is Go's `RemoveHazard` — swap-remove the matching
/// point (row 0 carries only the bit row, so each point is present at
/// most once and the single swap_remove is Go's loop). A string longer
/// than the width writes `x >= width` too, as Go does (unreachable in
/// practice — see the module tests).
fn write_bit_state(board: &mut BoardState, level: i64) {
    let width = board.width.max(0) as usize;
    let bits = format!("{level:b}");
    // Go's `%0*s`: no truncation — a longer string writes every
    // character.
    let padded = format!("{bits:0>width$}");
    for (i, c) in padded.chars().enumerate() {
        let p = Point::new(i as i32, 0);
        if c == '1' {
            board.hazards.push(p);
        } else if let Some(i) = board.hazards.iter().position(|&h| h == p) {
            board.hazards.swap_remove(i);
        }
    }
}

/// Go's `CreateMaze`. `last` is Go's `initialBoardState` (read-only);
/// `board` is Go's editor target (mutated). One RNG
/// (`settings.rand_for(last.turn)` — Go's single `GetRand(Turn)`) drives
/// the whole subdivision.
fn create_maze(
    last: &BoardState,
    board: &mut BoardState,
    settings: &MapSettings,
    level: i64,
) -> Result<(), RulesError> {
    let mut rng = settings.rand_for(last.turn);
    let actual = actual_maze_size(last, level);

    let Some(me) = last.snakes.first() else {
        // Go would panic on Snakes[0]; unreachable after setup.
        return Err(RulesError::Ruleset(
            "solo_maze: the board has no snake".into(),
        ));
    };
    let me_id = me.id.clone();

    // Go's tempBoardState: a clone of the input board taken BEFORE the
    // hazards are cleared — it keeps the old maze, the old bit row and
    // the old outer walls, and gains the new maze and the new body.
    // place_food checks against it.
    let mut temp = last.clone();

    board.hazards.clear();
    write_bit_state(board, level);

    // The subdivision runs on an `actual`x`actual` scratch board —
    // here just its hazard accumulator.
    let mut walls = Vec::new();
    subdivide_room(
        &mut walls,
        &mut *rng,
        Point::new(0, 0),
        Point::new(actual - 1, actual - 1),
        &[],
        &[],
    );

    for p in remove_duplicate_values(&walls) {
        let adjusted = adjust_position(p, actual, last.height, last.width);
        board.hazards.push(adjusted);
        temp.hazards.push(adjusted);
    }

    // The head at maze (0,0) plus `level + 2` copies of maze (0,-1)
    // (Go's `i <= currentLevel+1` loop) — body length `level + 3`.
    let head = adjust_position(Point::new(0, 0), actual, last.height, last.width);
    let tail = adjust_position(Point::new(0, -1), actual, last.height, last.width);
    let mut body = vec![head];
    for _ in 0..=(level + 1) {
        body.push(tail);
    }
    // Go's PlaceSnake resets the body AND the health (a dead snake too)
    // and leaves the elimination fields alone.
    place_snake(board, &me_id, body.clone(), SNAKE_MAX_HEALTH);
    if let Some(snake) = temp.snakes.first_mut() {
        snake.body = body;
    }

    place_food(&temp, board, settings, level)?;

    // The outer walls: every cell in rows >= 1 outside the centred
    // square, x outer loop and y inner loop (Go's order — the fixture
    // comparison pins it).
    let x_adjust = (last.width - actual) / 2;
    let y_adjust = (last.height - actual) / 2;
    for x in 0..last.width {
        for y in 1..last.height {
            if x < x_adjust || y < y_adjust || x >= x_adjust + actual || y >= y_adjust + actual {
                board.hazards.push(Point::new(x, y));
            }
        }
    }

    Ok(())
}

/// Go's `PlaceFood`. `source` is the board Go passes (the temp board at
/// create time, `lastBoardState` in evil mode); at most one food is
/// pushed onto `board`. Each try takes a FRESH
/// `settings.rand_for(source.turn + tries)` (Go's `GetRand(Turn +
/// tries)`), draws X then Y, and accepts the point only when it is not
/// on `source`'s hazards, not on the snake's body and at least
/// `min(5, actual / 2)` from the head. No food when every try fails —
/// under `MinRand` every try draws the head, and under `MaxRand` a
/// level-up can draw the corner under the previous level's outer ring
/// (still in `source`).
fn place_food(
    source: &BoardState,
    board: &mut BoardState,
    settings: &MapSettings,
    level: i64,
) -> Result<(), RulesError> {
    let actual = actual_maze_size(source, level);
    let Some(me) = source.snakes.first() else {
        // Go would panic on Snakes[0]; unreachable after setup.
        return Ok(());
    };
    let body = &me.body;
    let Some(&head) = body.first() else {
        // Go would panic on Body[0]; unreachable after setup.
        return Ok(());
    };
    let min_distance = EVIL_MODE_DISTANCE_TO_FOOD.min(actual / 2);

    for tries in 1..=MAX_TRIES {
        let mut rng = settings.rand_for(source.turn + tries);
        // X first, then Y — Go's draw order.
        let x = rng.intn(actual as usize) as i32;
        let y = rng.intn(actual as usize) as i32;
        let p = adjust_position(Point::new(x, y), actual, source.height, source.width);
        if !source.hazards.contains(&p)
            && !body.contains(&p)
            && p.manhattan_distance(head) >= min_distance
        {
            board.food.push(p);
            break;
        }
    }
    Ok(())
}

/// Go's `SubdivideRoom` (minus the debug branches, the unused `bool`
/// return and the depth parameter — only the debug log read it):
/// recursive division — one vertical wall and one horizontal wall at
/// random non-disallowed positions, holes cut so the rooms stay
/// connected, then recursion into the 4 quadrants (or the 2 halves).
///
/// `walls` is Go's scratch `mazeBoardState.Hazards` accumulator. The
/// disallowed lists arrive as `&[i32]` and are copied: Go passes the
/// slices "by value" in effect (the recursion is sequential, so each
/// append lands past the parent's length).
fn subdivide_room(
    walls: &mut Vec<Point>,
    rng: &mut dyn MapRng,
    low: Point,
    high: Point,
    disallowed_horizontal: &[i32],
    disallowed_vertical: &[i32],
) {
    let mut disallowed_horizontal = disallowed_horizontal.to_vec();
    let mut disallowed_vertical = disallowed_vertical.to_vec();

    if high.x - low.x <= 2 && high.y - low.y <= 2 {
        return;
    }

    // The vertical wall — its position is drawn BEFORE the horizontal
    // one (Go's order). Choices: `low.x+1 ..= high.x-2` minus the
    // disallowed list.
    let mut vpos: Option<i32> = None;
    let mut vertical: Vec<Point> = Vec::new();
    let vertical_choices: Vec<i32> = (low.x + 1..high.x - 1)
        .filter(|i| !disallowed_vertical.contains(i))
        .collect();
    if !vertical_choices.is_empty() {
        let v = vertical_choices[rng.intn(vertical_choices.len())];
        vpos = Some(v);
        vertical = (low.y..=high.y).map(|y| Point::new(v, y)).collect();
    }

    // The horizontal wall, after the vertical one.
    let mut hpos: Option<i32> = None;
    let mut horizontal: Vec<Point> = Vec::new();
    let horizontal_choices: Vec<i32> = (low.y + 1..high.y - 1)
        .filter(|i| !disallowed_horizontal.contains(i))
        .collect();
    if !horizontal_choices.is_empty() {
        let h = horizontal_choices[rng.intn(horizontal_choices.len())];
        hpos = Some(h);
        horizontal = (low.x..=high.x).map(|x| Point::new(x, h)).collect();
    }

    cut_walls(
        &mut vertical,
        &mut horizontal,
        vpos,
        hpos,
        rng,
        &mut disallowed_horizontal,
        &mut disallowed_vertical,
    );

    // Vertical first, then horizontal — Go's append order.
    walls.extend(vertical);
    walls.extend(horizontal);

    // Recursion keyed on the positions (Go's -1 sentinels), in Go's
    // argument order, each call carrying the (possibly extended) local
    // disallowed lists.
    match (vpos, hpos) {
        (Some(v), Some(h)) => {
            subdivide_room(
                walls,
                rng,
                low,
                Point::new(v, h),
                &disallowed_horizontal,
                &disallowed_vertical,
            );
            subdivide_room(
                walls,
                rng,
                Point::new(v + 1, low.y),
                Point::new(high.x, h),
                &disallowed_horizontal,
                &disallowed_vertical,
            );
            subdivide_room(
                walls,
                rng,
                Point::new(low.x, h + 1),
                Point::new(v, high.y),
                &disallowed_horizontal,
                &disallowed_vertical,
            );
            subdivide_room(
                walls,
                rng,
                Point::new(v + 1, h + 1),
                high,
                &disallowed_horizontal,
                &disallowed_vertical,
            );
        }
        (Some(v), None) => {
            subdivide_room(
                walls,
                rng,
                low,
                Point::new(v, high.y),
                &disallowed_horizontal,
                &disallowed_vertical,
            );
            subdivide_room(
                walls,
                rng,
                Point::new(v + 1, low.y),
                high,
                &disallowed_horizontal,
                &disallowed_vertical,
            );
        }
        (None, Some(h)) => {
            subdivide_room(
                walls,
                rng,
                low,
                Point::new(high.x, h),
                &disallowed_horizontal,
                &disallowed_vertical,
            );
            subdivide_room(
                walls,
                rng,
                Point::new(low.x, h + 1),
                high,
                &disallowed_horizontal,
                &disallowed_vertical,
            );
        }
        (None, None) => {}
    }
}

/// Go's wall-cutting block: both walls cut around their intersection
/// (up to two holes in the vertical wall, one in the horizontal one),
/// or a single random hole in the one wall that exists. The single-wall
/// branches draw `Intn(len - 1)`. Mutates the walls in place and
/// appends the holes' coordinates to the disallowed lists.
fn cut_walls(
    vertical: &mut Vec<Point>,
    horizontal: &mut Vec<Point>,
    vpos: Option<i32>,
    hpos: Option<i32>,
    rng: &mut dyn MapRng,
    disallowed_horizontal: &mut Vec<i32>,
    disallowed_vertical: &mut Vec<i32>,
) {
    if vertical.len() > 1 && horizontal.len() > 1 {
        let (Some(v), Some(h)) = (vpos, hpos) else {
            // Unreachable: a wall exists only when its position was
            // drawn. Go would build the intersection from the -1
            // sentinels and panic in `Intn`; here the cut is skipped.
            return;
        };
        let intersection = Point::new(v, h);
        for hole in cut_holes(vertical, intersection, rng) {
            disallowed_horizontal.push(hole.y);
        }
        for hole in cut_hole_single(horizontal, intersection, rng) {
            disallowed_vertical.push(hole.x);
        }
    } else if vertical.len() > 1 {
        let seg = rng.intn(vertical.len() - 1);
        let hole = vertical[seg];
        // Go's remove: swap-remove (s[i] = s[len-1]; s[:len-1]).
        vertical.swap_remove(seg);
        disallowed_horizontal.push(hole.y);
    } else if horizontal.len() > 1 {
        let seg = rng.intn(horizontal.len() - 1);
        let hole = horizontal[seg];
        horizontal.swap_remove(seg);
        disallowed_vertical.push(hole.x);
    }
}

/// Go's `pos`: the index of `e` in `s`, or -1 — here `Option<usize>`.
fn pos(wall: &[Point], e: Point) -> Option<usize> {
    wall.iter().position(|&p| p == e)
}

/// Go's `cutHoles`: up to two holes around the intersection — one
/// before it (skipped when the intersection is the wall's first cell),
/// one after it (skipped when it is the last), with the index
/// RE-COMPUTED after the first removal (Go's `pos` re-assignment — a
/// swap-remove can move the intersection itself). Returns the holes;
/// the wall is cut in place. A missing intersection (Go's `pos`
/// returns -1, `Intn(-1)` panics) is unreachable — the intersection is
/// on both walls by construction — so the wall returns uncut.
fn cut_holes(wall: &mut Vec<Point>, intersection: Point, rng: &mut dyn MapRng) -> Vec<Point> {
    let mut holes = Vec::new();

    let index = pos(wall, intersection);
    if let Some(index) = index.filter(|&i| i != 0) {
        let first = rng.intn(index);
        holes.push(wall[first]);
        // Go's remove: swap-remove.
        wall.swap_remove(first);
    }

    let index = pos(wall, intersection);
    if let Some(index) = index.filter(|&i| i != wall.len() - 1) {
        let second = rng.intn(wall.len() - index - 1) + index + 1;
        holes.push(wall[second]);
        wall.swap_remove(second);
    }

    holes
}

/// Go's `cutHoleSingle`: the same first cut as `cutHoles`, but it
/// returns right after the first branch fires (so a missing
/// intersection behaves as in `cut_holes`; the second branch runs only
/// when the intersection IS the wall's first cell).
fn cut_hole_single(wall: &mut Vec<Point>, intersection: Point, rng: &mut dyn MapRng) -> Vec<Point> {
    let mut holes = Vec::new();

    let index = pos(wall, intersection);
    if let Some(index) = index.filter(|&i| i != 0) {
        let first = rng.intn(index);
        holes.push(wall[first]);
        wall.swap_remove(first);
        return holes;
    }

    let index = pos(wall, intersection);
    if let Some(index) = index.filter(|&i| i != wall.len() - 1) {
        let second = rng.intn(wall.len() - index - 1) + index + 1;
        holes.push(wall[second]);
        wall.swap_remove(second);
    }

    holes
}

/// Go's `removeDuplicateValues`: each first occurrence, in order (a
/// seen-set filter over the slice).
fn remove_duplicate_values(points: &[Point]) -> Vec<Point> {
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for &p in points {
        if seen.insert(p) {
            unique.push(p);
        }
    }
    unique
}

/// Go's `BoardStateEditor.PlaceSnake`: find the snake by ID and set its
/// body and health (leaving the elimination fields alone — Go resets a
/// dead snake's body and health too); if no snake has that ID, append a
/// new one (unreachable after setup, ported anyway).
fn place_snake(board: &mut BoardState, id: &str, body: Vec<Point>, health: i32) {
    if let Some(snake) = board.snakes.iter_mut().find(|s| s.id == id) {
        snake.body = body;
        snake.health = health;
    } else {
        board.snakes.push(Snake {
            id: id.to_string(),
            body,
            health,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, get_map};
    use crate::test_utils::{make_board, make_snake};
    use crate::types::StandardSettings;
    use std::collections::VecDeque;

    /// The test settings: default standard settings, shrink 25 (the
    /// shrink cadence never matters for this map — no royale arm).
    fn settings(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand,
        }
    }

    /// One hooks-only turn with the food cleared: a level-up every
    /// call (the same shape the `-clearFood` generator mode drives).
    fn level_up(board: &mut BoardState, settings: &MapSettings) {
        board.food.clear();
        SoloMazeMap.post_update_board(board, settings).unwrap();
        board.turn += 1;
    }

    fn one_snake() -> Vec<String> {
        vec!["s0".to_string()]
    }

    fn points(pairs: &[(i32, i32)]) -> Vec<Point> {
        pairs.iter().map(|&(x, y)| Point::new(x, y)).collect()
    }

    /// The board's hazards split by position: the row-0 points (the bit
    /// row), the in-square points (the maze — the centred square always
    /// starts at `y >= 1`), and the rest (the outer walls).
    fn split_hazards(board: &BoardState, actual: i32) -> (Vec<Point>, Vec<Point>, Vec<Point>) {
        let x_adjust = (board.width - actual) / 2;
        let y_adjust = (board.height - actual) / 2;
        let mut bit_row = Vec::new();
        let mut maze = Vec::new();
        let mut walls = Vec::new();
        for &p in &board.hazards {
            if p.y == 0 {
                bit_row.push(p);
            } else if p.x >= x_adjust
                && p.x < x_adjust + actual
                && p.y >= y_adjust
                && p.y < y_adjust + actual
            {
                maze.push(p);
            } else {
                walls.push(p);
            }
        }
        (bit_row, maze, walls)
    }

    /// BFS from `start` through non-hazard cells inside the centred
    /// square: the set of reachable in-square non-hazard cells.
    fn reachable_cells(board: &BoardState, actual: i32, start: Point) -> HashSet<Point> {
        let x_adjust = (board.width - actual) / 2;
        let y_adjust = (board.height - actual) / 2;
        let in_square = |p: &Point| {
            p.x >= x_adjust && p.x < x_adjust + actual && p.y >= y_adjust && p.y < y_adjust + actual
        };
        let hazards: HashSet<Point> = board.hazards.iter().copied().collect();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        if in_square(&start) && !hazards.contains(&start) {
            seen.insert(start);
            queue.push_back(start);
        }
        while let Some(p) = queue.pop_front() {
            for (dx, dy) in [(0, 1), (0, -1), (1, 0), (-1, 0)] {
                let next = Point::new(p.x + dx, p.y + dy);
                if in_square(&next) && !hazards.contains(&next) && seen.insert(next) {
                    queue.push_back(next);
                }
            }
        }
        seen
    }

    /// [Go-verified: the `map info` capture at `87e094e` (242 bytes)] —
    /// every metadata field, including the size order and the tag order.
    #[test]
    fn meta_matches_go() {
        let meta = SoloMazeMap.meta();
        assert_eq!(meta.name, "Solo Maze");
        assert_eq!(meta.author, "coreyja");
        assert_eq!(
            meta.description,
            "Solo Maze where you need to find the food"
        );
        assert_eq!(meta.version, 1);
        assert_eq!(meta.min_players, 1);
        assert_eq!(meta.max_players, 1);
        assert_eq!(
            meta.board_sizes,
            BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19), (19, 21), (25, 25)])
        );
        assert_eq!(
            meta.tags,
            &[
                TAG_EXPERIMENTAL,
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ][..]
        );
    }

    /// Go's `SetupBoard` refusals, in Go's order and text — the count
    /// first (2 snakes on 5x5 report the snake text), then the minimum
    /// size. Both sides of each guard.
    #[test]
    fn setup_refusals_are_go_s_text_in_go_s_order() {
        let s = settings(MapRand::Min);
        for count in [0usize, 2, 16] {
            let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
            let err = SoloMazeMap
                .setup_board(11, 11, &ids, &s)
                .unwrap_err()
                .to_string();
            assert_eq!(err, "This map requires exactly one snake", "{count} snakes");
        }
        // The count is checked before the size.
        let ids = vec!["a".to_string(), "b".to_string()];
        let err = SoloMazeMap
            .setup_board(5, 5, &ids, &s)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "This map requires exactly one snake");

        for (w, h) in [(5, 5), (6, 7), (7, 6)] {
            let err = SoloMazeMap
                .setup_board(w, h, &one_snake(), &s)
                .unwrap_err()
                .to_string();
            assert_eq!(
                err, "This map requires a board size of at least 7x7",
                "{w}x{h}"
            );
        }
    }

    /// Setup runs on every board Go runs (checked live against the Go
    /// CLI at `87e094e`: 13x9 ran 9 turns) — the fixed size list in
    /// `meta` is never consulted. The "no CLI gate" premise at the
    /// rules level: `validate` refuses 13x9 while setup is `Ok`.
    #[test]
    fn setup_runs_on_sizes_go_runs() {
        let s = settings(MapRand::Min);
        for (w, h) in [(7, 7), (13, 9), (8, 8), (30, 12), (9, 40)] {
            let board = SoloMazeMap
                .setup_board(w, h, &one_snake(), &s)
                .unwrap_or_else(|e| panic!("{w}x{h}: {e}"));
            assert_eq!((board.width, board.height), (w, h));
            assert!(!board.snakes[0].body.is_empty());
        }
        assert!(SoloMazeMap.meta().validate(13, 9, 1).is_err());
        assert!(SoloMazeMap.setup_board(13, 9, &one_snake(), &s).is_ok());
    }

    /// [Port of Go's `maps/registry_test.go::TestRegisteredMaps`, for
    /// this map only] — the registry contract Go's test pins: the ID
    /// round-trip, a positive version, declared max players, at least
    /// one board size, every listed size sets up with `max_players`
    /// snakes, the width/height scan (with one snake, the first
    /// height that sets up is 7 exactly when the width is at least 7 —
    /// Go's break keeps only the inner loop going, so the LAST success
    /// is 25x7), and Go's final `PostUpdateBoard` block: an 11x11
    /// board with two food, four hazards (Go's
    /// `append(previousBoardState.Food, ...)` quirk) and one snake is
    /// left unchanged by the post hook. Go's player loop
    /// `MinPlayers..MaxPlayers` is empty for 1..1 — nothing to port.
    #[test]
    fn go_registered_maps_contract_holds() {
        let s = settings(MapRand::Min);

        assert_eq!(get_map("solo_maze").unwrap().id(), "solo_maze");
        let meta = SoloMazeMap.meta();
        assert!(meta.version > 0);
        assert_ne!(meta.max_players, 0);
        assert_ne!(meta.board_sizes, BoardSizes::Any);

        // Every listed size sets up with max_players (1) snakes.
        for (w, h) in [(7, 7), (11, 11), (19, 19), (19, 21), (25, 25)] {
            assert!(
                SoloMazeMap.setup_board(w, h, &one_snake(), &s).is_ok(),
                "{w}x{h}: a listed size must set up"
            );
        }

        // The scan: for every width 0..=25 the first height that sets
        // up is 7 iff the width is at least 7 (Go retries every width,
        // so the kept board is the last success: 25x7).
        let mut last_board = None;
        for width in 0..=25 {
            let first_height = (0..=25).find(|&height| {
                SoloMazeMap
                    .setup_board(width, height, &one_snake(), &s)
                    .is_ok()
            });
            if width >= INITIAL_MAZE_SIZE {
                assert_eq!(
                    first_height,
                    Some(INITIAL_MAZE_SIZE),
                    "width {width}: the first height that sets up"
                );
            } else {
                assert_eq!(first_height, None, "width {width}: nothing sets up");
            }
            if first_height.is_some() {
                last_board = Some(
                    SoloMazeMap
                        .setup_board(width, INITIAL_MAZE_SIZE, &one_snake(), &s)
                        .unwrap(),
                );
            }
        }
        let board = last_board.expect("at least one width sets up");
        assert_eq!((board.width, board.height), (25, 7));
        assert!(!board.snakes[0].body.is_empty(), "the snake has a body");
        assert!(!board.hazards.is_empty(), "the board has hazards");

        // Go's final block: the post hook leaves this board unchanged
        // (level 0 — an empty row 0; food present and
        // gameNeedsToEndSoon(9, 0) is false, so nothing changes).
        let mut board = BoardState {
            turn: 0,
            width: 11,
            height: 11,
            food: points(&[(1, 2), (3, 4)]),
            // Go's append(previousBoardState.Food, ...) quirk: the
            // hazards start with the food points.
            hazards: points(&[(1, 2), (3, 4), (4, 3), (2, 1)]),
            snakes: vec![Snake {
                id: "1".to_string(),
                body: points(&[(5, 5), (5, 4), (5, 3)]),
                health: 100,
                eliminated_cause: EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            }],
        };
        let before = board.clone();
        SoloMazeMap.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board, before, "the post hook leaves the board unchanged");
    }

    /// The bit row round-trips MSB-first; a `0` bit is a remove; row
    /// 0 is the only row `read_bit_state` looks at; 64 significant
    /// bits overflow with Go's `strconv.ParseInt` error text.
    #[test]
    fn bit_state_round_trips_msb_first() {
        let mut board = make_board(7, 7, vec![]);
        write_bit_state(&mut board, 5);
        assert_eq!(board.hazards, points(&[(4, 0), (6, 0)]));
        assert_eq!(read_bit_state(&board).unwrap(), 5);

        // Level 0: every bit is a remove.
        write_bit_state(&mut board, 0);
        assert!(board.hazards.is_empty());
        assert_eq!(read_bit_state(&board).unwrap(), 0);

        // Level 127 fills the whole row.
        write_bit_state(&mut board, 127);
        assert_eq!(
            board.hazards,
            points(&(0..=6).map(|x| (x, 0)).collect::<Vec<_>>())
        );
        assert_eq!(read_bit_state(&board).unwrap(), 127);

        // Hazards in rows >= 1 are ignored.
        let board = make_board(7, 7, vec![make_snake("s", &[(3, 5), (3, 4), (3, 3)], 100)]);
        let mut board = board;
        board.hazards.push(Point::new(3, 5));
        assert_eq!(read_bit_state(&board).unwrap(), 0);

        // 64 significant bits: Go's ParseInt overflow, verbatim.
        let mut board = make_board(64, 7, vec![]);
        for x in 0..64 {
            board.hazards.push(Point::new(x, 0));
        }
        let err = read_bit_state(&board).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "strconv.ParseInt: parsing {:?}: value out of range",
                "1".repeat(64)
            )
        );
    }

    /// [Go-verified: Go's `cutHoles`/`cutHoleSingle`/`remove`/`pos`
    /// copied verbatim and run under `MinRand`/`MaxRand` at
    /// `87e094e`]. The wall `[(3,0)..(3,4)]`; each row gives the
    /// intersection y, then `cut_holes` -> (wall, holes), then
    /// `cut_hole_single` -> (wall, holes). The Min/y=4 row pins the
    /// recomputed `pos` after the first swap-remove.
    #[test]
    fn cut_holes_match_go() {
        /// One row of the Go-verified cut table: (max, intersection y,
        /// cut_holes wall, cut_holes holes, cut_hole_single wall,
        /// cut_hole_single holes).
        type CutCase = (bool, i32, Vec<Point>, Vec<Point>, Vec<Point>, Vec<Point>);

        let base = || points(&[(3, 0), (3, 1), (3, 2), (3, 3), (3, 4)]);
        let cases: Vec<CutCase> = vec![
            (
                false,
                0,
                points(&[(3, 0), (3, 4), (3, 2), (3, 3)]),
                points(&[(3, 1)]),
                points(&[(3, 0), (3, 4), (3, 2), (3, 3)]),
                points(&[(3, 1)]),
            ),
            (
                false,
                2,
                points(&[(3, 4), (3, 1), (3, 2)]),
                points(&[(3, 0), (3, 3)]),
                points(&[(3, 4), (3, 1), (3, 2), (3, 3)]),
                points(&[(3, 0)]),
            ),
            (
                false,
                4,
                points(&[(3, 4), (3, 3), (3, 2)]),
                points(&[(3, 0), (3, 1)]),
                points(&[(3, 4), (3, 1), (3, 2), (3, 3)]),
                points(&[(3, 0)]),
            ),
            (
                true,
                0,
                points(&[(3, 0), (3, 1), (3, 2), (3, 3)]),
                points(&[(3, 4)]),
                points(&[(3, 0), (3, 1), (3, 2), (3, 3)]),
                points(&[(3, 4)]),
            ),
            (
                true,
                2,
                points(&[(3, 0), (3, 4), (3, 2)]),
                points(&[(3, 1), (3, 3)]),
                points(&[(3, 0), (3, 4), (3, 2), (3, 3)]),
                points(&[(3, 1)]),
            ),
            (
                true,
                4,
                points(&[(3, 0), (3, 1), (3, 2), (3, 4)]),
                points(&[(3, 3)]),
                points(&[(3, 0), (3, 1), (3, 2), (3, 4)]),
                points(&[(3, 3)]),
            ),
        ];

        for (max, iy, exp_wall, exp_holes, exp_s_wall, exp_s_holes) in cases {
            let intersection = Point::new(3, iy);
            let label = format!("{} y={iy}", if max { "max" } else { "min" });

            let mut rng: Box<dyn MapRng> = if max {
                Box::new(crate::maps::MaxRand)
            } else {
                Box::new(crate::maps::MinRand)
            };
            let mut wall = base();
            let holes = cut_holes(&mut wall, intersection, &mut *rng);
            assert_eq!(wall, exp_wall, "{label}: cut_holes wall");
            assert_eq!(holes, exp_holes, "{label}: cut_holes holes");

            let mut rng: Box<dyn MapRng> = if max {
                Box::new(crate::maps::MaxRand)
            } else {
                Box::new(crate::maps::MinRand)
            };
            let mut wall = base();
            let holes = cut_hole_single(&mut wall, intersection, &mut *rng);
            assert_eq!(wall, exp_s_wall, "{label}: cut_hole_single wall");
            assert_eq!(holes, exp_s_holes, "{label}: cut_hole_single holes");
        }
    }

    /// [Go-verified] Go's "evil mode": once
    /// `gameNeedsToEndSoon` holds, a head within 4 of the food makes
    /// the food run away. At level 7 the gate is off; at level 8 the
    /// removed food is re-placed only when the corner clears the
    /// distance check against the NEW head — head (9,6) leaves the
    /// board foodless, (9,5) re-places at (9,9), and (9,4) never trips
    /// evil mode at all (manhattan 5 is not < 5). Under Min at level 8
    /// with no food the hook takes the level-up branch, not evil mode.
    #[test]
    fn evil_mode_matches_go() {
        let s = settings(MapRand::Max);
        for (level_ups, head, expected_food) in [
            (7usize, (9, 6), &[(9, 9)][..]),
            (7, (9, 5), &[(9, 9)][..]),
            (7, (9, 4), &[(9, 9)][..]),
            (8, (9, 6), &[][..]),
            (8, (9, 5), &[(9, 9)][..]),
            (8, (9, 4), &[(9, 9)][..]),
        ] {
            let mut board = SoloMazeMap.setup_board(11, 11, &one_snake(), &s).unwrap();
            for _ in 0..level_ups {
                level_up(&mut board, &s);
            }
            // The precondition: the corner food survived the level-ups.
            assert_eq!(
                board.food,
                points(&[(9, 9)]),
                "{level_ups} level-ups: the precondition"
            );

            let hazards_before = board.hazards.clone();
            let (hx, hy) = head;
            board.snakes[0].body = points(&[(hx, hy), (hx, hy - 1), (hx, hy - 2)]);
            SoloMazeMap.post_update_board(&mut board, &s).unwrap();
            assert_eq!(
                board.food,
                points(expected_food),
                "{level_ups} level-ups, head {head:?}"
            );
            assert_eq!(
                board.hazards, hazards_before,
                "evil mode never touches hazards"
            );
        }

        // Min at level 8 with no food: the level-up branch, not evil
        // mode — the level becomes 9.
        let s = settings(MapRand::Min);
        let mut board = SoloMazeMap.setup_board(11, 11, &one_snake(), &s).unwrap();
        for _ in 0..8 {
            level_up(&mut board, &s);
        }
        board.food.clear();
        SoloMazeMap.post_update_board(&mut board, &s).unwrap();
        assert_eq!(read_bit_state(&board).unwrap(), 9);
    }

    /// [invariant, statement-level restatement of Go's `GetRand`
    /// calls] on 11x11 with `MapRand::Seeded(1)`: the setup maze is
    /// the de-duplicated, offset output of `subdivide_room` driven by
    /// ONE `rand_for(0)`, and the food is the first point accepted over
    /// `tries` 1..=100, each try on a FRESH `rand_for(tries)` (X then
    /// Y), rejected by the same three tests against the setup's temp
    /// board (bit row empty, new maze, new body). A level-up at turn
    /// T = 5: the maze uses `rand_for(5)`, the food a fresh
    /// `rand_for(5 + tries)` per try, checked against the temp board
    /// (the previous board plus the new maze and body). Seeded(1)
    /// places food at both points AND discriminates a `+ 1` turn
    /// offset in the food tries (the first accepted point moves) —
    /// several seeds (7 among them) place the SAME point under both
    /// turn offsets, so this seed is load-bearing for that mutation.
    #[test]
    fn seeded_get_rand_turns_match_go() {
        let s = settings(MapRand::Seeded(1));
        let mut board = SoloMazeMap.setup_board(11, 11, &one_snake(), &s).unwrap();

        // --- Setup (level 0, turn 0). ---
        let expected_food = restated_food(&s, 0, 7, &restated_maze(&s, 0, 7), &restated_body(0));
        let (_, maze, _) = split_hazards(&board, 7);
        assert_eq!(
            maze,
            restated_maze(&s, 0, 7),
            "setup: the maze from one rand_for(0)"
        );
        let expected_body = restated_body(0);
        assert_eq!(board.snakes[0].body, expected_body);
        assert_eq!(
            board.food,
            match expected_food {
                Some(p) => vec![p],
                None => vec![],
            },
            "setup: the food from fresh rand_for(tries)"
        );

        // --- A level-up at turn T = 5. ---
        board.turn = 5;
        board.food.clear();
        let previous_hazards = board.hazards.clone();
        SoloMazeMap.post_update_board(&mut board, &s).unwrap();

        // Level 1: actual 8, maze from rand_for(5).
        let expected_maze = restated_maze(&s, 5, 8);
        let expected_body = restated_body(1);
        // temp = the previous board (turn 5) plus the new maze and body.
        let mut temp_hazards = previous_hazards;
        temp_hazards.extend_from_slice(&expected_maze);
        let expected_food = restated_food(&s, 5, 8, &temp_hazards, &expected_body);

        assert_eq!(read_bit_state(&board).unwrap(), 1);
        let (_, maze, _) = split_hazards(&board, 8);
        assert_eq!(
            maze, expected_maze,
            "level-up: the maze from one rand_for(5)"
        );
        assert_eq!(board.snakes[0].body, expected_body);
        assert_eq!(
            board.food,
            match expected_food {
                Some(p) => vec![p],
                None => vec![],
            },
            "level-up: the food from fresh rand_for(5 + tries)"
        );
    }

    /// The restated maze for a level-up at `turn` on 11x11: Go's
    /// subdivision driven by one `rand_for(turn)`, de-duplicated and
    /// offset.
    fn restated_maze(s: &MapSettings, turn: i32, actual: i32) -> Vec<Point> {
        let mut rng = s.rand_for(turn);
        let mut walls = Vec::new();
        subdivide_room(
            &mut walls,
            &mut *rng,
            Point::new(0, 0),
            Point::new(actual - 1, actual - 1),
            &[],
            &[],
        );
        remove_duplicate_values(&walls)
            .into_iter()
            .map(|p| adjust_position(p, actual, 11, 11))
            .collect()
    }

    /// The restated body for `level` on 11x11: the head at maze (0,0)
    /// plus `level + 2` copies of maze (0,-1), offset.
    fn restated_body(level: i64) -> Vec<Point> {
        let actual = (INITIAL_MAZE_SIZE as i64 + level).min(9) as i32;
        let head = adjust_position(Point::new(0, 0), actual, 11, 11);
        let tail = adjust_position(Point::new(0, -1), actual, 11, 11);
        let mut body = vec![head];
        for _ in 0..=(level + 1) {
            body.push(tail);
        }
        body
    }

    /// The restated food placement (Go's `PlaceFood` statements, with
    /// the RNG turns spelled out): a fresh `rand_for(turn + tries)`
    /// per try, X then Y, the same three acceptance tests.
    fn restated_food(
        s: &MapSettings,
        turn: i32,
        actual: i32,
        hazards: &[Point],
        body: &[Point],
    ) -> Option<Point> {
        let head = body[0];
        let min_distance = EVIL_MODE_DISTANCE_TO_FOOD.min(actual / 2);
        for tries in 1..=MAX_TRIES {
            let mut rng = s.rand_for(turn + tries);
            let x = rng.intn(actual as usize) as i32;
            let y = rng.intn(actual as usize) as i32;
            let p = adjust_position(Point::new(x, y), actual, 11, 11);
            if !hazards.contains(&p)
                && !body.contains(&p)
                && p.manhattan_distance(head) >= min_distance
            {
                return Some(p);
            }
        }
        None
    }

    /// [invariant] Go's documented properties, on seeds
    /// `MapRand::Seeded(1..=40)` x eight sizes (the five listed sizes
    /// plus 13x9, 8x8 and 30x12), setup plus 20 level-ups each (health
    /// 37 set before every level-up, proving the reset to 100):
    ///
    /// 1. the bit row decodes to the level and is exactly its `1`
    ///    bits, padded to the width;
    /// 2. the hazards in rows >= 1 outside the centred square are
    ///    exactly all cells outside it (the outer walls);
    /// 3. there are no duplicate hazards;
    /// 4. a BFS from the head through non-hazard cells inside the
    ///    square reaches every non-hazard cell in the square;
    /// 5. at most one food; when present: inside the square, not a
    ///    hazard, not on the body, `manhattan(food, head) >= min(5,
    ///    actual / 2)`, and reached by the BFS;
    /// 6. body length `level + 3`, head at maze (0,0) offset, the rest
    ///    maze (0,-1) offset, health 100.
    ///
    /// Non-vacuity, in the same test: food on at least 90% of boards;
    /// the 25x25 runs see more than 10 distinct `actual` values; every
    /// board has at least one maze hazard. If invariant 4 ever fails,
    /// it is either a port bug or Go's algorithm (Go produced zero
    /// disconnected mazes in 45,000 boards) — check the Min/Max
    /// fixtures first, keep the exact port, and report it.
    #[test]
    fn seeded_mazes_hold_go_s_invariants() {
        let sizes = [
            (7, 7),
            (11, 11),
            (19, 19),
            (19, 21),
            (25, 25),
            (13, 9),
            (8, 8),
            (30, 12),
        ];
        let mut boards_with_food = 0usize;
        let mut boards = 0usize;
        let mut actuals_25 = std::collections::BTreeSet::new();

        for seed in 1..=40u64 {
            for (w, h) in sizes {
                let s = settings(MapRand::Seeded(seed));
                let mut board = SoloMazeMap.setup_board(w, h, &one_snake(), &s).unwrap();
                for level in 0..=20i64 {
                    if level > 0 {
                        board.snakes[0].health = 37;
                        level_up(&mut board, &s);
                    }
                    boards += 1;
                    if assert_go_invariants(&board, level) {
                        boards_with_food += 1;
                    }
                    if w == 25 {
                        actuals_25.insert(actual_maze_size(&board, level));
                    }
                }
            }
        }

        // Non-vacuity: Go places food on 100% of boards; ChaCha8
        // allows the occasional 100-try miss, so the bar is 90%.
        assert!(
            boards_with_food * 10 >= boards * 9,
            "food placed on only {boards_with_food}/{boards} boards"
        );
        assert!(
            actuals_25.len() > 10,
            "the 25x25 runs saw only {} distinct actual values",
            actuals_25.len()
        );
    }

    /// One board's invariant checks (the list above); returns whether
    /// food was placed.
    fn assert_go_invariants(board: &BoardState, level: i64) -> bool {
        let width = board.width;
        let height = board.height;
        let actual = actual_maze_size(board, level);
        let x_adjust = (width - actual) / 2;
        let y_adjust = (height - actual) / 2;
        let label = format!("{width}x{height} level {level}");

        // 1. The bit row.
        assert_eq!(
            read_bit_state(board).unwrap(),
            level,
            "{label}: the bit row decodes to the level"
        );
        let bits = format!("{level:b}");
        let padded = format!("{bits:0>width$}", width = width.max(0) as usize);
        let expected_row: Vec<Point> = padded
            .chars()
            .enumerate()
            .filter(|(_, c)| *c == '1')
            .map(|(i, _)| Point::new(i as i32, 0))
            .collect();
        let row: Vec<Point> = board.hazards.iter().copied().filter(|p| p.y == 0).collect();
        assert_eq!(row, expected_row, "{label}: the row-0 hazards");

        // 2. The outer walls cover exactly the cells outside the
        // square in rows >= 1 (a positional partition — the maze walls
        // are the in-square hazards).
        let in_square = |p: &Point| {
            p.x >= x_adjust && p.x < x_adjust + actual && p.y >= y_adjust && p.y < y_adjust + actual
        };
        let mut expected_walls: HashSet<Point> = HashSet::new();
        for x in 0..width {
            for y in 1..height {
                if !in_square(&Point::new(x, y)) {
                    expected_walls.insert(Point::new(x, y));
                }
            }
        }
        let laid_walls: HashSet<Point> = board
            .hazards
            .iter()
            .copied()
            .filter(|p| p.y >= 1 && !in_square(p))
            .collect();
        assert_eq!(
            laid_walls, expected_walls,
            "{label}: the outer walls cover the outside of the square"
        );

        // 3. No duplicates.
        let unique: HashSet<Point> = board.hazards.iter().copied().collect();
        assert_eq!(
            unique.len(),
            board.hazards.len(),
            "{label}: duplicate hazards"
        );

        // The maze partition (in-square hazards, rows >= 1) is
        // non-empty — Go's subdivision always leaves walls.
        let maze: Vec<Point> = board
            .hazards
            .iter()
            .copied()
            .filter(|p| p.y >= 1 && in_square(p))
            .collect();
        assert!(
            actual < 5 || !maze.is_empty(),
            "{label}: no maze hazards at actual {actual}"
        );

        let snake = &board.snakes[0];

        // 6. The body and health (also holds at setup: level 0).
        assert_eq!(
            snake.body.len(),
            (level + 3) as usize,
            "{label}: body length level + 3"
        );
        let head = adjust_position(Point::new(0, 0), actual, height, width);
        let tail = adjust_position(Point::new(0, -1), actual, height, width);
        assert_eq!(snake.body[0], head, "{label}: the head at maze (0,0)");
        assert!(
            snake.body[1..].iter().all(|&p| p == tail),
            "{label}: the stacked tail"
        );
        assert_eq!(snake.health, SNAKE_MAX_HEALTH, "{label}: health 100");

        // 4. Reachability from the head.
        let reachable = reachable_cells(board, actual, head);
        let open: HashSet<Point> = (x_adjust..x_adjust + actual)
            .flat_map(|x| (y_adjust..y_adjust + actual).map(move |y| Point::new(x, y)))
            .filter(|p| !board.hazards.contains(p))
            .collect();
        assert!(
            reachable.is_superset(&open),
            "{label}: {} open cells unreachable from the head",
            open.difference(&reachable).count()
        );

        // 5. At most one food, with its properties.
        assert!(board.food.len() <= 1, "{label}: more than one food");
        if let Some(&food) = board.food.first() {
            assert!(
                in_square(&food),
                "{label}: food {food:?} outside the square"
            );
            assert!(
                !board.hazards.contains(&food),
                "{label}: food {food:?} on a hazard"
            );
            assert!(
                !snake.body.contains(&food),
                "{label}: food {food:?} on the body"
            );
            assert!(
                food.manhattan_distance(head) >= EVIL_MODE_DISTANCE_TO_FOOD.min(actual / 2),
                "{label}: food {food:?} too close to the head"
            );
            assert!(
                reachable.contains(&food),
                "{label}: food {food:?} unreachable from the head"
            );
            return true;
        }
        false
    }

    /// [invariant] A level-up regenerates a BIGGER maze: on 11x11 with
    /// `Seeded(42)`, `actual` goes 7 -> 8 -> 9 -> 9 across three
    /// level-ups, and the maze hazards differ between consecutive
    /// levels.
    #[test]
    fn seeded_level_up_regenerates_a_bigger_maze() {
        let s = settings(MapRand::Seeded(42));
        let mut board = SoloMazeMap.setup_board(11, 11, &one_snake(), &s).unwrap();

        let mut previous_maze: Option<HashSet<Point>> = None;
        for (level, expected_actual) in [(0i64, 7i32), (1, 8), (2, 9), (3, 9)] {
            assert_eq!(actual_maze_size(&board, level), expected_actual);
            let (_, maze, _) = split_hazards(&board, expected_actual);
            if let Some(previous) = &previous_maze {
                let current: HashSet<Point> = maze.iter().copied().collect();
                assert_ne!(
                    &current, previous,
                    "level {level}: the maze must change on every level-up"
                );
            }
            previous_maze = Some(maze.iter().copied().collect());
            if level < 3 {
                level_up(&mut board, &s);
            }
        }
    }

    /// [Go fixture cross-check, kept as a readable unit test]
    /// `solo_maze_11x11_levelups_max.json` frames 0..=4 carry food
    /// `(8,8), (8,8), none, (9,9), (9,9)` — the reason is the temp
    /// board (porting rule 2): at level 2 the Max corner (9,9) sits
    /// under level 1's outer ring, which is still in `temp`, so all
    /// 100 tries fail. The fixture test is the authority; this one
    /// names the reason.
    #[test]
    fn max_level_up_food_respects_the_previous_ring() {
        let s = settings(MapRand::Max);
        let mut board = SoloMazeMap.setup_board(11, 11, &one_snake(), &s).unwrap();
        let expected = [
            (0i64, &[(8, 8)][..]),
            (1, &[(8, 8)][..]),
            (2, &[][..]),
            (3, &[(9, 9)][..]),
            (4, &[(9, 9)][..]),
        ];
        for (level, food) in expected {
            assert_eq!(
                read_bit_state(&board).unwrap(),
                level,
                "level {level}: the precondition"
            );
            assert_eq!(board.food, points(food), "level {level}: food");
            if level < 4 {
                level_up(&mut board, &s);
            }
        }
    }

    /// [invariant] The hazard order after `create_maze` is strictly
    /// the bit row, then the maze, then the outer walls — on 11x11
    /// `Seeded(7)` after 3 level-ups (level 3 = `11`, two row-0
    /// hazards).
    #[test]
    fn setup_hazard_order_is_bit_row_then_maze_then_walls() {
        let s = settings(MapRand::Seeded(7));
        let mut board = SoloMazeMap.setup_board(11, 11, &one_snake(), &s).unwrap();
        for _ in 0..3 {
            level_up(&mut board, &s);
        }
        assert_eq!(read_bit_state(&board).unwrap(), 3);

        let (bit_row, maze, walls) = split_hazards(&board, actual_maze_size(&board, 3));
        assert_eq!(bit_row, points(&[(9, 0), (10, 0)]));
        assert!(!maze.is_empty());
        assert!(!walls.is_empty());
        let mut expected = bit_row;
        expected.extend(maze);
        expected.extend(walls);
        assert_eq!(
            board.hazards, expected,
            "the hazard order is bit row, then maze, then outer walls"
        );
    }
}
