//! Go's static hazard maps (maps/hazards.go): `hz_inner_wall`,
//! `hz_rings` and `hz_columns` — the standard setup plus hazards laid
//! once at setup and never changed (DEV-2791). Per-turn behavior is
//! `StandardMap`'s food hook (delegated), and hazard damage flows
//! through the shared `damage_hazards` stage, not the map.
//!
//! The dynamic hazard maps (DEV-2792): `hz_spiral` and `hz_scatter` —
//! same delegated standard setup, hazards appended by the post hook on
//! a turn schedule. Notes that keep the port honest:
//!
//! * The spiral's spawn offsets are `(w as f64 * 0.3).floor() as i32`,
//!   bit-identical to Go's `int(math.Floor(float64(w) * 0.3))` (both
//!   sides are an IEEE 754 f64 multiply + floor; the double `0.3` is
//!   `0.3·(1−ε)`, so the product's deficit from the integer is under
//!   half an ulp and always rounds back up — empirically equal to
//!   `(w * 3) / 10` for every board size 7–25). Port the literal
//!   expression; don't "simplify" it into the integer form.
//! * The scatter's `positions[(current_turn - 2) / 2]` runs past the
//!   end on turn 2·W·H + 2. Go panics (`runtime error: index out of
//!   range`); this port returns the same text (minus the `runtime
//!   error: ` prefix, per DEV-2792's plan) as a `RulesError` at the
//!   same turn — panics are forbidden in production rules code, so the
//!   failure mode diverges deliberately while the turn and text stay
//!   Go's. No guard: a guard would diverge from Go.
//! * Both maps' `PreUpdateBoard` bodies are `return nil` in Go — the
//!   trait's default no-op is the port, and it runs live in CLI games
//!   anyway (DEV-2806's loop, Go's position before the `/move`
//!   requests).
//! * The spiral's ring walk is bounded by `max_int(start_x, &[start_y,
//!   W - start_x, H - start_y])` — distances INCLUDING off-board reach
//!   (`W - start_x`, not `W - 1 - start_x`) — so the walk always covers
//!   the whole board; off-board squares are skipped silently (no
//!   hazard that spawn turn, `turn_ctr` still advances). Game fixtures
//!   can't reach rings 3+ (the CYCLE move rule starves snakes by
//!   ~turn 103), so those rings are pinned by the 1000-turn fill test
//!   and the hooks-only fixtures instead.

use crate::maps::meta::{BoardSizes, TAG_HAZARD_PLACEMENT};
use crate::maps::rng::{MapRng, shuffle_slice};
use crate::maps::standard::StandardMap;
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{BoardState, Point, RulesError};

/// Go's `InnerBorderHazardsMap` (maps/hazards.go) — `hz_inner_wall`.
/// Standard setup plus one hazard ring inset 2 squares from the border,
/// laid once at setup and never changed.
pub struct InnerBorderHazardsMap;

/// Go's `ConcentricRingsHazardsMap` — `hz_rings`.
/// Standard setup plus concentric hazard rings at offsets 2, 4, … < width/2.
pub struct ConcentricRingsHazardsMap;

/// Go's `ColumnsHazardsMap` — `hz_columns`.
/// Standard setup plus hazards on every odd-x/odd-y square.
pub struct ColumnsHazardsMap;

/// Go's `DirectionalExpandingBoxMap` (maps/hazards.go) — `hz_grow_box`.
/// From a random start point (turn 1), one random side of the hazard
/// box grows by one row/column every 12 turns until the board is full.
pub struct DirectionalExpandingBoxMap;

/// Go's `ExpandingBoxMap` — `hz_expand_box`. A random start point
/// (turn 1), then one full concentric ring every 20 turns.
pub struct ExpandingBoxMap;

/// Go's `ExpandingScatterMap` — `hz_expand_scatter`. A random start
/// point (turn 1), then one cell every 2 turns, ring by ring, each
/// ring's cells in shuffled order.
pub struct ExpandingScatterMap;

impl GameMap for InnerBorderHazardsMap {
    fn id(&self) -> &'static str {
        "hz_inner_wall"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_inner_wall",
            author: "Battlesnake",
            description: "Creates a static map on turn 0 that is a 1-square wall of \
             hazard that is inset 2 squares from the edge of the board",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, then the single hazard ring.
    /// Hazards are appended after placement, so they never displace
    /// snakes or food — a snake can *start* standing on a hazard.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = StandardMap.setup_board(width, height, snake_ids, settings)?;
        let ring = draw_ring(board.width, board.height, 2, 2)?;
        board.hazards.extend(ring);
        Ok(board)
    }

    /// Go `PostUpdateBoard`: delegates to the standard map's food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)
    }
}

impl GameMap for ConcentricRingsHazardsMap {
    fn id(&self) -> &'static str {
        "hz_rings"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_rings",
            author: "Battlesnake",
            description: "Creates a static map where there are rings of hazard sauce \
             starting from the center with a 1 square space between the rings that has \
             no sauce",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, then concentric rings — Go's
    /// exact loop bound `offset < width/2` (integer division), so
    /// `width < 5` draws zero rings. On wide, short boards (e.g. 19x11)
    /// the width-only bound runs inner rings past their height:
    /// `y_start >= y_end` draws duplicated or inverted rows, so those
    /// rings stack on earlier rings' points. Go behaves the same — the
    /// port keeps it as-is, pinned by `hz_rings_19x11_setup_min.json`'s
    /// 108-point multiset (so, unlike the other two maps here, this
    /// map's hazards can contain duplicate points).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = StandardMap.setup_board(width, height, snake_ids, settings)?;
        let mut offset = 2;
        while offset < board.width / 2 {
            board
                .hazards
                .extend(draw_ring(board.width, board.height, offset, offset)?);
            offset += 2;
        }
        Ok(board)
    }

    /// Go `PostUpdateBoard`: delegates to the standard map's food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)
    }
}

impl GameMap for ColumnsHazardsMap {
    fn id(&self) -> &'static str {
        "hz_columns"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_columns",
            author: "Battlesnake",
            description: "Creates a static map on turn 0 that fills in odd squares, \
             i.e. (1,1), (1,3), (3,3) ... with hazard sauce",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, then hazards on every
    /// odd-x/odd-y square.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = StandardMap.setup_board(width, height, snake_ids, settings)?;
        for x in 0..board.width {
            for y in 0..board.height {
                if x % 2 == 1 && y % 2 == 1 {
                    board.hazards.push(Point::new(x, y));
                }
            }
        }
        Ok(board)
    }

    /// Go `PostUpdateBoard`: delegates to the standard map's food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)
    }
}

impl GameMap for DirectionalExpandingBoxMap {
    fn id(&self) -> &'static str {
        "hz_grow_box"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_grow_box",
            author: "",
            description: "Creates an area of hazard that expands from a point with one \
             random side growing on a turn schedule.",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, delegated (grow never
    /// calls `Meta().Validate` — its refusals are exactly the standard
    /// setup's: the 16-snake `MaxPlayers` cap and `NoRoomForSnake`/
    /// `NoRoomForFood` on boards too small for the count).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        StandardMap.setup_board(width, height, snake_ids, settings)
    }

    /// Go `PostUpdateBoard` (maps/hazards.go), a literal transliteration,
    /// op for op: the standard food hook first, then the box growth on
    /// the 12-turn schedule. The start point and the growth choices are
    /// re-derived from the same `GetRand(0)` stream on EVERY call — no
    /// per-game state, by design (Go has none either).
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let current_turn = board.turn + 1;
        let start_turn = 1;
        let spawn_every_n_turns = 12;

        // no-op if we're not on a turn that spawns hazards
        if (current_turn - start_turn) % spawn_every_n_turns != 0 {
            return Ok(());
        }

        // no-op if we have spawned the entire board already — the RAW
        // hazard-list length (off-board points included; grow itself
        // never adds any, but the check is Go's, not a fixed one)
        if board.hazards.len() == (board.width * board.height) as usize {
            return Ok(());
        }

        let mut rng = settings.rand_for(0);
        let start_x = go_range(&mut *rng, 2, board.width - 2)?;
        let start_y = go_range(&mut *rng, 2, board.height - 2)?;

        if current_turn == start_turn {
            board.hazards.push(Point::new(start_x, start_y));
            return Ok(());
        }

        // Go's "top-left" carries the MAX y (Battlesnake y is up) —
        // kept under Go's names so the port diffs against Go line by line.
        let mut top_left = Point::new(start_x, start_y);
        let mut bottom_right = Point::new(start_x, start_y);

        let max_turns = (current_turn - start_turn) / spawn_every_n_turns;
        for i in 0..max_turns {
            // Go's direction strings, in Go's append order (the `Intn`
            // index depends on that order).
            let mut directions: Vec<GrowDirection> = Vec::new();
            if top_left.x > 0 {
                directions.push(GrowDirection::Left);
            }
            if top_left.y < board.height - 1 {
                directions.push(GrowDirection::Up);
            }
            if bottom_right.x < board.width - 1 {
                directions.push(GrowDirection::Right);
            }
            if bottom_right.y > 0 {
                directions.push(GrowDirection::Down);
            }
            if directions.is_empty() {
                return Ok(());
            }
            let choice = rng.intn(directions.len());
            let growth_direction = directions[choice];

            let add_hazards = i == max_turns - 1;

            match growth_direction {
                GrowDirection::Left => {
                    let x = top_left.x - 1;
                    if add_hazards {
                        for y in bottom_right.y..=top_left.y {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    top_left.x = x;
                }
                GrowDirection::Right => {
                    let x = bottom_right.x + 1;
                    if add_hazards {
                        for y in bottom_right.y..=top_left.y {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    bottom_right.x = x;
                }
                GrowDirection::Up => {
                    let y = top_left.y + 1;
                    if add_hazards {
                        for x in top_left.x..=bottom_right.x {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    top_left.y = y;
                }
                GrowDirection::Down => {
                    let y = bottom_right.y - 1;
                    if add_hazards {
                        for x in top_left.x..=bottom_right.x {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    bottom_right.y = y;
                }
            }
        }
        Ok(())
    }
}

impl GameMap for ExpandingBoxMap {
    fn id(&self) -> &'static str {
        "hz_expand_box"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_expand_box",
            author: "",
            description: "Generates an area of hazard that expands from a random point \
             on the board outward in concentric rings on a periodic turn schedule.",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, delegated (expand never
    /// calls `Meta().Validate` — its refusals are exactly the standard
    /// setup's).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        StandardMap.setup_board(width, height, snake_ids, settings)
    }

    /// Go `PostUpdateBoard` (maps/hazards.go), a literal
    /// transliteration, op for op: the standard food hook first, then
    /// the ring growth on the 20-turn schedule. The start point is
    /// re-derived from the same `GetRand(0)` stream on EVERY call — no
    /// per-game state, by design (Go has none either). Both ranges
    /// use Width (Go's `Range(2, Width-2)` twice) — kept so a wide,
    /// short board's `startY` can land off the board, exactly as Go's
    /// does; the off-board point is pushed raw and later rings are
    /// clipped by `is_on_board`.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let current_turn = board.turn + 1;
        let start_turn = 1; // first hazard appears on turn 1
        let spawn_every_n_turns = 20;

        // no-op if we're not on a turn that spawns hazards
        if (current_turn - start_turn) % spawn_every_n_turns != 0 {
            return Ok(());
        }

        // no-op if we have spawned the entire board already — the RAW
        // hazard-list length (off-board point included; on a wide
        // board the raw count hits W*H one ring before the on-board
        // set does — Go's check, kept)
        if board.hazards.len() == (board.width * board.height) as usize {
            return Ok(());
        }

        let mut rng = settings.rand_for(0);
        let start_x = go_range(&mut *rng, 2, board.width - 2)?;
        let start_y = go_range(&mut *rng, 2, board.width - 2)?; // Width — Go's

        if current_turn == start_turn {
            // may be off-board on wide boards — pushed raw, as Go does
            board.hazards.push(Point::new(start_x, start_y));
            return Ok(());
        }

        // determine number of rings in spiral
        let num_rings = max_int(
            start_x,
            &[start_y, board.width - start_x, board.height - start_y],
        );

        // no-op when iterations exceed the max rings
        if current_turn / spawn_every_n_turns > num_rings {
            return Ok(());
        }

        let ring = current_turn / spawn_every_n_turns - 1;
        let offset = ring + 1;

        board.hazards.extend(ring_points(
            board.width,
            board.height,
            start_x,
            start_y,
            offset,
        ));
        Ok(())
    }
}

impl GameMap for ExpandingScatterMap {
    fn id(&self) -> &'static str {
        "hz_expand_scatter"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_expand_scatter",
            author: "",
            description: "Builds an expanding hazard area that grows from a central \
             point in rings that are randomly filled in on a regular turn \
             schedule.",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, delegated (scatter never
    /// calls `Meta().Validate`).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        StandardMap.setup_board(width, height, snake_ids, settings)
    }

    /// Go `PostUpdateBoard` (maps/hazards.go), a literal
    /// transliteration, op for op: the standard food hook first, then
    /// one scattered cell every 2 turns. The start point is re-derived
    /// from the same `GetRand(0)` stream on EVERY call; every ring of
    /// `all_positions` is SHUFFLED on every call (Go shuffles
    /// unconditionally inside the ring loop — same stream position,
    /// so the shuffle is deterministic per turn). Both ranges use
    /// Width (Go's `Range(1, Width-1)` twice), so `startY` can land off
    /// the board on wide boards — the raw full check then stops the
    /// scatter one on-board cell short of full, exactly as Go's does.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let current_turn = board.turn + 1;
        let start_turn = 1; // first hazard appears on turn 1
        let spawn_every_n_turns = 2;

        // no-op if we're not on a turn that spawns hazards
        if (current_turn - start_turn) % spawn_every_n_turns != 0 {
            return Ok(());
        }

        // no-op if we have spawned the entire board already — the RAW
        // hazard-list length (off-board point included — Go's check,
        // kept; with an on-board count the 19x11 off-board start would
        // fill its 209th cell, diverging from Go)
        if board.hazards.len() == (board.width * board.height) as usize {
            return Ok(());
        }

        let mut rng = settings.rand_for(0);
        let start_x = go_range(&mut *rng, 1, board.width - 1)?;
        let start_y = go_range(&mut *rng, 1, board.width - 1)?; // Width — Go's

        if current_turn == start_turn {
            // may be off-board on wide boards — pushed raw, as Go does
            board.hazards.push(Point::new(start_x, start_y));
            return Ok(());
        }

        // determine number of rings in spiral
        let num_rings = max_int(
            start_x,
            &[start_y, board.width - start_x, board.height - start_y],
        );

        let mut all_positions: Vec<Point> = Vec::new();
        for ring in 0..num_rings {
            let mut positions = ring_points(board.width, board.height, start_x, start_y, ring + 1);
            // shuffle the positions so they are added scattered/randomly
            shuffle_slice(&mut *rng, &mut positions);
            all_positions.extend(positions);
        }

        let chosen = (current_turn / spawn_every_n_turns - 1) as usize;
        let chosen_point = all_positions.get(chosen).ok_or_else(|| {
            RulesError::Ruleset(format!(
                "hz_expand_scatter: no position {chosen} of {}",
                all_positions.len()
            ))
        })?;
        board.hazards.push(*chosen_point);
        Ok(())
    }
}

/// Go's `SpiralHazardsMap` (maps/hazards.go) — `hz_spiral`.
/// Standard setup; from turn 3, one hazard per 3 turns grows a clockwise
/// spiral from a random start in the middle 60% of the board.
pub struct SpiralHazardsMap;

/// Go's `ScatterFillMap` (maps/hazards.go) — `hz_scatter`.
/// Standard setup; from turn 2, one random cell per 2 turns becomes a
/// hazard (a fixed permutation of the board, revealed two turns at a
/// time), eventually filling the entire board.
pub struct ScatterFillMap;

impl GameMap for SpiralHazardsMap {
    fn id(&self) -> &'static str {
        "hz_spiral"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_spiral",
            author: "altersaddle",
            // Go's raw string, byte for byte — one `\n` with a leading
            // space before "the map.". Its "Each 2 turns" contradicts
            // the code's `spawnEveryNTurns = 3`; that is Go's own doc
            // bug — ported verbatim, never fixed.
            description: "Generates a dynamic hazard map that grows in a spiral pattern \
             clockwise from a random point on\n the map. Each 2 turns a new hazard \
             square is added to the map",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: delegated verbatim — the only refusal is the
    /// standard setup's `ErrorTooManySnakes` past 16 snakes (Go never
    /// calls `Meta().Validate` for this map).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        StandardMap.setup_board(width, height, snake_ids, settings)
    }

    /// Go `PostUpdateBoard` (maps/hazards.go), a literal
    /// transliteration, op for op: the standard food hook first (its
    /// own `GetRand(turn)` stream), then the spiral. The start point is
    /// re-derived from the SAME `GetRand(0)` stream on every spawn
    /// turn — two RNGs in one hook, never one shared `rand_for(...)` —
    /// so the spiral grows monotonically from one fixed start.
    /// Progression is keyed off `current_turn = board.turn + 1`.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let current_turn = board.turn + 1;
        const SPAWN_EVERY_N_TURNS: i32 = 3;

        // no-op if we're not on a turn that spawns hazards
        if current_turn < SPAWN_EVERY_N_TURNS || current_turn % SPAWN_EVERY_N_TURNS != 0 {
            return Ok(());
        }

        let mut rng = settings.rand_for(0);
        let spawn_area = 0.3; // Center spiral in the middle 0.6 of the board

        // Go's exact expression: int(math.Floor(float64(Width) * 0.3)).
        // Ported literally (both sides are IEEE 754 f64 multiply +
        // floor, so they agree bit-for-bit; empirically equal to
        // (w * 3) / 10 for every board size 7-25 — see the module docs
        // before "simplifying" this).
        let spawn_offset_x = (board.width as f64 * spawn_area).floor() as i32;
        let max_x = board.width - 1 - spawn_offset_x;
        let start_x = go_range(&mut *rng, spawn_offset_x, max_x)?;
        let spawn_offset_y = (board.height as f64 * spawn_area).floor() as i32;
        let max_y = board.height - 1 - spawn_offset_y;
        let start_y = go_range(&mut *rng, spawn_offset_y, max_y)?;

        if current_turn == SPAWN_EVERY_N_TURNS {
            board.hazards.push(Point::new(start_x, start_y));
            return Ok(());
        }

        // determine number of rings in spiral (Go: W - start_x, NOT
        // W - 1 - start_x — the reach includes off-board distance, so
        // the walk always covers the whole board)
        let num_rings = max_int(
            start_x,
            &[start_y, board.width - start_x, board.height - start_y],
        );

        let mut turn_ctr = SPAWN_EVERY_N_TURNS;
        for ring in 0..num_rings {
            let offset = ring + 1;
            // The cursor starts one cell right of the ring's top-left
            // corner (the middle of the top line only for ring 0) and
            // the walk ends at the top-left corner.
            let mut x = start_x - ring;
            let mut y = start_y + offset;

            let num_squares_in_ring = 8 * offset;
            for _ in 0..num_squares_in_ring {
                turn_ctr += SPAWN_EVERY_N_TURNS;

                if turn_ctr > current_turn {
                    break; // Go breaks the inner loop only; later rings
                    // break on their first iteration. Keep Go's
                    // shape.
                }

                if turn_ctr == current_turn && is_on_board(board.width, board.height, x, y) {
                    board.hazards.push(Point::new(x, y));
                }

                // move the "cursor" — Go's exact branch order
                if y == start_y + offset && x < start_x + offset {
                    x += 1; // top line, move right
                } else if x == start_x + offset && y > start_y - offset {
                    y -= 1; // right side, go down
                } else if y == start_y - offset && x > start_x - offset {
                    x -= 1; // bottom line, move left
                } else if x == start_x - offset && y < start_y + offset {
                    y += 1;
                }
            }
        }

        Ok(())
    }
}

impl GameMap for ScatterFillMap {
    fn id(&self) -> &'static str {
        "hz_scatter"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_scatter",
            author: "", // Go's Metadata has no Author set — zero value ""
            description: "Fills the entire board with hazard squares that are set to appear \
             on regular turn schedule. Each square is picked at random.",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: delegated verbatim (scatter never calls
    /// `Meta().Validate` — the only refusal is the standard setup's
    /// `ErrorTooManySnakes` past 16 snakes).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        StandardMap.setup_board(width, height, snake_ids, settings)
    }

    /// Go `PostUpdateBoard` (maps/hazards.go), a literal
    /// transliteration: the standard food hook first (its own
    /// `GetRand(turn)` stream), then the scatter draw from a separate
    /// `GetRand(0)` — re-derived per spawn turn, so the permutation is
    /// identical on every spawn turn and the hazard set grows
    /// monotonically. Progression is keyed off
    /// `current_turn = board.turn + 1`.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let current_turn = board.turn + 1;
        const SPAWN_EVERY_N_TURNS: i32 = 2;

        // no-op if we're not on a turn that spawns hazards
        if current_turn < SPAWN_EVERY_N_TURNS || current_turn % SPAWN_EVERY_N_TURNS != 0 {
            return Ok(());
        }

        // Go builds the position list column-major (x outer, y inner)
        // — under MinRand the shuffle is a no-op and the reveal order
        // is exactly this order.
        let mut positions: Vec<Point> = Vec::with_capacity((board.width * board.height) as usize);
        for x in 0..board.width {
            for y in 0..board.height {
                positions.push(Point::new(x, y));
            }
        }

        let mut rng = settings.rand_for(0);
        shuffle_slice(&mut *rng, &mut positions);

        // Go's exact index. On turn 2·W·H + 2 the index runs past the
        // end: Go panics ("runtime error: index out of range"); this
        // port returns the same text as a RulesError at the same turn
        // (a deliberate failure-mode divergence — see the module
        // docs). No guard: a guard would diverge from Go.
        let index = ((current_turn - 2) / 2) as usize;
        let hazard = *positions.get(index).ok_or_else(|| {
            RulesError::Ruleset(format!(
                "index out of range [{index}] with length {}",
                positions.len()
            ))
        })?;
        board.hazards.push(hazard);
        Ok(())
    }
}

/// Go's `maxInt` (maps/helpers.go): the max of `n1` and `rest`.
/// `pub(crate)` with DEV-2792's signature so its `hz_spiral` port can
/// reuse it.
pub(crate) fn max_int(n1: i32, rest: &[i32]) -> i32 {
    let mut max = n1;
    for &v in rest {
        if v > max {
            max = v;
        }
    }
    max
}

/// Go's `isOnBoard` (maps/helpers.go): `x`/`y` inside `[0, w)` / `[0, h)`.
/// `pub(crate)` with DEV-2792's signature so its `hz_spiral` port can
/// reuse it.
pub(crate) fn is_on_board(w: i32, h: i32, x: i32, y: i32) -> bool {
    if x >= w || x < 0 {
        return false;
    }
    if y >= h || y < 0 {
        return false;
    }
    true
}

/// The on-board cells of the square ring at Chebyshev distance
/// `offset` around (`start_x`, `start_y`), in Go's literal loop
/// order: `x` from `start_x-offset` to `start_x+offset` (outer), `y`
/// from `start_y-offset` to `start_y+offset` (inner), keeping cells
/// where `is_on_board` and Go's verbatim predicate
/// `((x == sx-o || x == sx+o) && sy-o <= y <= sy+o)
/// || ((y == sy-o || y == sy+o) && sx-o <= x <= sx+o)`. Go inlines
/// this loop twice (`ExpandingBoxMap` and `ExpandingScatterMap`).
/// A ring around an arbitrary centre, clipped to the board, with no
/// errors — a different shape from `draw_ring` (an inset ring
/// relative to the board edges with its own error guards); neither
/// replaces the other.
fn ring_points(width: i32, height: i32, start_x: i32, start_y: i32, offset: i32) -> Vec<Point> {
    let mut ring = Vec::new();
    for x in start_x - offset..=start_x + offset {
        for y in start_y - offset..=start_y + offset {
            if is_on_board(width, height, x, y)
                && (((x == start_x - offset || x == start_x + offset)
                    && y >= start_y - offset
                    && y <= start_y + offset)
                    || ((y == start_y - offset || y == start_y + offset)
                        && x >= start_x - offset
                        && x <= start_x + offset))
            {
                ring.push(Point::new(x, y));
            }
        }
    }
    ring
}

/// Go's `Rand.Range(min, max)` (inclusive): checks `max < min` FIRST,
/// before any draw — `MapRng::range` panics on `max < min` by its
/// documented trait contract, so the guard must fire before the call.
/// Go's seeded `Range(2, W-2)` on a 3-wide board panics with
/// `invalid argument to Intn` (its `Intn` bound check); the error keeps
/// that text, so DEV-2806's loop prints
/// "Error post-updating board with game map: invalid argument to Intn"
/// and exits 1 at the same game point where Go's CLI dies.
///
/// Divergence, by design: Go's `MinRand`/`MaxRand` return min/max there
/// without panicking; this errors for EVERY source (no fixture uses a
/// board 3 or fewer cells wide or tall — see the go-fixtures README).
fn go_range(rng: &mut dyn MapRng, min: i32, max: i32) -> Result<i32, RulesError> {
    if max < min {
        return Err(RulesError::Ruleset("invalid argument to Intn".into()));
    }
    Ok(rng.range(min, max))
}

/// Go's growth-direction strings, in Go's append order (the `Intn`
/// index depends on that order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrowDirection {
    Left,
    Up,
    Right,
    Down,
}

/// Port of Go's `drawRing` (maps/helpers.go): a ring of hazard points
/// inset from the board's border. Order matches Go exactly (horizontal
/// walls first, then the vertical walls without the corners). Error
/// texts verbatim via [`RulesError::Ruleset`].
fn draw_ring(
    board_width: i32,
    board_height: i32,
    horizontal_offset: i32,
    vertical_offset: i32,
) -> Result<Vec<Point>, RulesError> {
    if board_width < 1 {
        return Err(RulesError::Ruleset("board width too small".into()));
    }
    if board_height < 1 {
        return Err(RulesError::Ruleset("board height too small".into()));
    }
    if horizontal_offset >= board_width - 1 {
        return Err(RulesError::Ruleset("horizontal offset too large".into()));
    }
    if vertical_offset >= board_height - 1 {
        return Err(RulesError::Ruleset("vertical offset too large".into()));
    }
    if horizontal_offset < 1 {
        return Err(RulesError::Ruleset("horizontal offset too small".into()));
    }
    if vertical_offset < 1 {
        return Err(RulesError::Ruleset("vertical offset too small".into()));
    }

    // calculate the start/end point of the horizontal borders
    let x_start = horizontal_offset - 1;
    let x_end = board_width - horizontal_offset;

    // calculate start/end point of the vertical borders
    let y_start = vertical_offset - 1;
    let y_end = board_height - vertical_offset;

    let mut hazards = Vec::new();

    // draw horizontal walls
    for x in x_start..=x_end {
        hazards.push(Point::new(x, y_start));
        hazards.push(Point::new(x, y_end));
    }

    // draw vertical walls, but don't include corners that the
    // horizontal walls already included
    for y in y_start + 1..=y_end - 1 {
        hazards.push(Point::new(x_start, y));
        hazards.push(Point::new(x_end, y));
    }

    Ok(hazards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::types::StandardSettings;
    use std::collections::HashSet;

    fn settings(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand,
        }
    }

    /// The hazard list a map lays on a W×H board — spelled out
    /// independently per map so the delegation pin compares the map's
    /// own layout, not the production code path twice.
    type HazardsFn = Box<dyn Fn(i32, i32) -> Vec<Point>>;

    /// Port of Go's `TestInnerBorderHazardsMap`: 32/64/88 hazards on
    /// 11/19/25. Zero snake IDs mirrors Go's bare-board test setup.
    #[test]
    fn inner_wall_hazard_counts_match_go() {
        for (size, expected) in [(11, 32usize), (19, 64), (25, 88)] {
            let board = InnerBorderHazardsMap
                .setup_board(size, size, &[], &settings(MapRand::Min))
                .unwrap();
            assert!(!board.hazards.is_empty());
            assert_eq!(board.hazards.len(), expected, "{size}x{size}");
        }
    }

    /// Port of Go's `TestConcentricRingsHazardsMap`: 48 hazards on 11x11.
    #[test]
    fn rings_hazard_counts_match_go() {
        let board = ConcentricRingsHazardsMap
            .setup_board(11, 11, &[], &settings(MapRand::Min))
            .unwrap();
        assert!(!board.hazards.is_empty());
        assert_eq!(board.hazards.len(), 48);
    }

    /// Port of Go's `TestColumnsHazardsMap`: 25 hazards on 11x11 with
    /// the same spot checks (odd-x/odd-y squares only).
    #[test]
    fn columns_hazards_match_go() {
        let board = ColumnsHazardsMap
            .setup_board(11, 11, &[], &settings(MapRand::Min))
            .unwrap();
        assert!(!board.hazards.is_empty());
        assert_eq!(board.hazards.len(), 25);

        let points: HashSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
        for present in [(1, 1), (1, 5), (9, 1), (9, 9)] {
            assert!(points.contains(&present), "{present:?} must be a hazard");
        }
        for absent in [(0, 1), (8, 4), (2, 2), (4, 9), (1, 0)] {
            assert!(!points.contains(&absent), "{absent:?} must not be a hazard");
        }
    }

    /// Port of Go's `TestDrawRing` error table: every guard, Go's exact
    /// text, plus Go's extra rows (`(19,1,4,4)`, `(19,1,6,6)`,
    /// `(14,7,6,6)` → "vertical offset too large"; `(18,10,8,8)` ok).
    #[test]
    fn draw_ring_errors_match_go() {
        let cases = [
            (0, 11, 2, 2, "board width too small"),
            (11, 0, 2, 2, "board height too small"),
            (11, 11, 10, 2, "horizontal offset too large"),
            (11, 11, 2, 10, "vertical offset too large"),
            (11, 11, 0, 2, "horizontal offset too small"),
            (11, 11, 2, 0, "vertical offset too small"),
            (19, 1, 4, 4, "vertical offset too large"),
            (19, 1, 6, 6, "vertical offset too large"),
            (14, 7, 6, 6, "vertical offset too large"),
        ];
        for (bw, bh, h, v, text) in cases {
            let err = draw_ring(bw, bh, h, v).unwrap_err();
            assert_eq!(err.to_string(), text, "draw_ring({bw},{bh},{h},{v})");
            assert!(matches!(err, RulesError::Ruleset(_)));
        }
        assert!(draw_ring(18, 10, 8, 8).is_ok());
    }

    /// Port of Go's `TestDrawRing` content checks: 32 points, no
    /// duplicates, the known spot points.
    #[test]
    fn draw_ring_content_matches_go() {
        let ring = draw_ring(11, 11, 2, 2).unwrap();
        assert!(!ring.is_empty());
        assert_eq!(ring.len(), 32);

        let seen: HashSet<(i32, i32)> = ring.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(seen.len(), ring.len(), "duplicates in the ring");
        for present in [
            (1, 1), // bottom left
            (1, 9), // top left
            (9, 1), // bottom right
            (9, 9), // top right
            (1, 5),
            (6, 1),
            (8, 9),
        ] {
            assert!(seen.contains(&present), "{present:?} missing from the ring");
        }
    }

    /// Each map's `meta()` equals Go's `maps/hazards.go` values exactly
    /// (name == id string, version 2, players 1/16, odd 7-25,
    /// hazard-placement tag).
    #[test]
    fn metadata_matches_go() {
        let expected: [(&'static dyn GameMap, &str, &str); 3] = [
            (
                &InnerBorderHazardsMap,
                "hz_inner_wall",
                "Creates a static map on turn 0 that is a 1-square wall of \
                 hazard that is inset 2 squares from the edge of the board",
            ),
            (
                &ConcentricRingsHazardsMap,
                "hz_rings",
                "Creates a static map where there are rings of hazard sauce \
                 starting from the center with a 1 square space between the \
                 rings that has no sauce",
            ),
            (
                &ColumnsHazardsMap,
                "hz_columns",
                "Creates a static map on turn 0 that fills in odd squares, \
                 i.e. (1,1), (1,3), (3,3) ... with hazard sauce",
            ),
        ];
        for (map, id, description) in expected {
            let m = map.meta();
            assert_eq!(map.id(), id);
            assert_eq!(m.name, id);
            assert_eq!(m.author, "Battlesnake");
            assert_eq!(m.description, description);
            assert_eq!(m.version, 2);
            assert_eq!(m.min_players, 1);
            assert_eq!(m.max_players, 16);
            assert_eq!(m.board_sizes, BoardSizes::Odd { min: 7, max: 25 });
            assert_eq!(m.tags, &[TAG_HAZARD_PLACEMENT]);
        }
    }

    /// Delegation pin: each map's `setup_board` output equals the
    /// standard setup's on a twin plus exactly the map's hazard list
    /// (same snakes, same food, hazards appended).
    #[test]
    fn setup_is_standard_plus_hazards() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        let cases: [(&dyn GameMap, HazardsFn); 3] = [
            (
                &InnerBorderHazardsMap,
                Box::new(|w, h| draw_ring(w, h, 2, 2).unwrap()),
            ),
            (
                &ConcentricRingsHazardsMap,
                Box::new(|w, h| {
                    let mut hazards = Vec::new();
                    let mut offset = 2;
                    while offset < w / 2 {
                        hazards.extend(draw_ring(w, h, offset, offset).unwrap());
                        offset += 2;
                    }
                    hazards
                }),
            ),
            (
                &ColumnsHazardsMap,
                Box::new(|w, h| {
                    let mut hazards = Vec::new();
                    for x in 0..w {
                        for y in 0..h {
                            if x % 2 == 1 && y % 2 == 1 {
                                hazards.push(Point::new(x, y));
                            }
                        }
                    }
                    hazards
                }),
            ),
        ];

        for (map, hazards_of) in cases {
            let mut expected = StandardMap.setup_board(11, 11, &ids, &s).unwrap();
            let hazards = hazards_of(11, 11);
            expected.hazards.extend(hazards.clone());

            let actual = map.setup_board(11, 11, &ids, &s).unwrap();
            assert_eq!(actual, expected, "{}", map.id());
        }
    }

    /// Delegation pin: each map's `post_update_board` equals the
    /// standard map's on a twin board (with `minimum_food: 3` and empty
    /// food it spawns 3).
    #[test]
    fn post_update_matches_standard() {
        let mut s = settings(MapRand::Min);
        s.standard.minimum_food = 3;
        let maps: [&dyn GameMap; 3] = [
            &InnerBorderHazardsMap,
            &ConcentricRingsHazardsMap,
            &ColumnsHazardsMap,
        ];
        for map in maps {
            let twin = || BoardState {
                turn: 3,
                width: 11,
                height: 11,
                food: vec![],
                snakes: vec![],
                hazards: vec![Point::new(1, 1)],
            };
            let mut expected = twin();
            let mut actual = twin();
            StandardMap.post_update_board(&mut expected, &s).unwrap();
            map.post_update_board(&mut actual, &s).unwrap();
            assert_eq!(actual, expected, "{}", map.id());
            assert_eq!(actual.food.len(), 3, "{}", map.id());
        }
    }

    /// `meta().validate` — a metadata-value test only (nothing in the
    /// CLI calls `validate`; Go's CLI never validates map metadata).
    #[test]
    fn meta_validate_matches_go() {
        let maps: [&dyn GameMap; 3] = [
            &InnerBorderHazardsMap,
            &ConcentricRingsHazardsMap,
            &ColumnsHazardsMap,
        ];
        for map in maps {
            let meta = map.meta();
            assert!(meta.validate(25, 25, 16).is_ok(), "{}", map.id());
            assert!(meta.validate(7, 7, 1).is_ok(), "{}", map.id());
            for (w, h) in [(8, 8), (26, 26)] {
                let err = meta.validate(w, h, 2).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "This map can only be played on these board sizes: \
                     7x7, 9x9, 11x11, 13x13, 15x15, 17x17, 19x19, 21x21, 23x23, 25x25",
                    "{} {w}x{h}",
                    map.id()
                );
            }
            let err = meta.validate(11, 11, 17).unwrap_err();
            assert_eq!(
                err.to_string(),
                "This map can only be played with 1-16 players",
                "{}",
                map.id()
            );
        }
    }

    /// E3 refusals, verified against a Go build of the fixture
    /// generator at 87e094e (setup errors with Go's `drawRing` text;
    /// Go's standard setup never fails first on these shapes):
    /// `go run . -map hz_inner_wall -width 9 -height 3 -snakes 1
    /// -turns 0 -rand min` → `setup: vertical offset too large`.
    #[test]
    fn setup_refusals_match_go() {
        let one = vec!["s0".to_string()];
        let two = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        let err = InnerBorderHazardsMap
            .setup_board(9, 3, &one, &s)
            .unwrap_err();
        assert_eq!(err.to_string(), "vertical offset too large");

        let err = ConcentricRingsHazardsMap
            .setup_board(19, 5, &one, &s)
            .unwrap_err();
        assert_eq!(err.to_string(), "vertical offset too large");

        // width < 5: Go's ring loop is empty (offset < width/2 = 1).
        let board = ConcentricRingsHazardsMap
            .setup_board(3, 3, &one, &s)
            .unwrap();
        assert!(board.hazards.is_empty());

        // Any size: even square boards place hazards.
        let board = ColumnsHazardsMap.setup_board(8, 8, &two, &s).unwrap();
        assert_eq!(board.hazards.len(), 16);
    }

    /// More than 16 snakes: `TooManySnakes` through the standard-setup
    /// delegation (Go's `ErrorTooManySnakes` from the map layer's
    /// `MaxPlayers`), with Go's Display text.
    #[test]
    fn setup_refuses_more_than_sixteen_snakes() {
        let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
        let s = settings(MapRand::Min);
        for map in [
            &InnerBorderHazardsMap as &dyn GameMap,
            &ConcentricRingsHazardsMap,
            &ColumnsHazardsMap,
            &DirectionalExpandingBoxMap,
        ] {
            let err = map.setup_board(11, 11, &ids, &s).unwrap_err();
            assert_eq!(err, RulesError::TooManySnakes, "{}", map.id());
        }
    }

    // -------------------------------------------------------------------
    // `hz_grow_box` (DEV-2793) — Go's `DirectionalExpandingBoxMap`
    // -------------------------------------------------------------------

    /// R1 — Go-test port (invariant, `Seeded`). Ports Go's
    /// `TestDirectionalExpandingBoxMap`: `WithSeed(2)`, an 11x11 board
    /// with NO snakes (Go's `NewBoardState(11,11)` never calls
    /// `InitializeSnakes`), `state.Turn = i; PostUpdateBoard` for 1000
    /// iterations — the turn is SET, never incremented, exactly as Go
    /// does — then 121 hazards.
    ///
    /// `Seeded(2)` is ChaCha8, not Go's `math/rand` seed 2. The
    /// property, "eventually fills 11x11", holds for any seed on a
    /// square board, which is why Go's assertion ports unchanged.
    #[test]
    fn directional_expanding_box_map_fills_the_board() {
        let s = settings(MapRand::Seeded(2));
        let mut board = DirectionalExpandingBoxMap
            .setup_board(11, 11, &[], &s)
            .unwrap();
        for i in 0..1000 {
            board.turn = i;
            DirectionalExpandingBoxMap
                .post_update_board(&mut board, &s)
                .unwrap();
        }
        assert!(!board.hazards.is_empty());
        assert_eq!(
            board.hazards.len(),
            121,
            "hazards should eventually fill the entire map"
        );
    }

    /// R2 — exact (MinRand, hand-derived and cross-checked against Go
    /// runs at 87e094e): the first four growths on 11x11. Driven by
    /// setting `board.turn = t - 1` and calling `post_update_board` —
    /// the schedule reads `turn + 1`.
    #[test]
    fn grow_box_exact_min_steps_match_go() {
        let s = settings(MapRand::Min);
        let mut board = DirectionalExpandingBoxMap
            .setup_board(11, 11, &[], &s)
            .unwrap();

        let grow_to = |t: i32, board: &mut BoardState| {
            board.turn = t - 1;
            DirectionalExpandingBoxMap
                .post_update_board(board, &s)
                .unwrap();
        };

        grow_to(1, &mut board);
        assert_eq!(pts(&board.hazards), [(2, 2)], "turn 1: the start point");

        grow_to(13, &mut board);
        assert_eq!(
            pts(&board.hazards),
            [(2, 2), (1, 2)],
            "turn 13: left column"
        );

        grow_to(25, &mut board);
        assert_eq!(
            pts(&board.hazards),
            [(2, 2), (1, 2), (0, 2)],
            "turn 25: second left column"
        );

        grow_to(37, &mut board);
        assert_eq!(
            pts(&board.hazards),
            [(2, 2), (1, 2), (0, 2), (0, 3), (1, 3), (2, 3)],
            "turn 37: the first up row (6 total)"
        );
    }

    /// R2 — exact (MaxRand, cross-checked against Go): the start is
    /// `Range`'s max `(9,9)` and the first step grows `Down` (MaxRand
    /// picks the last of `[Left, Up, Right, Down]`), adding `(9,8)`.
    /// Off-turn calls leave the hazards unchanged (the schedule no-op).
    #[test]
    fn grow_box_exact_max_steps_and_off_turn_noop_match_go() {
        let s = settings(MapRand::Max);
        let mut board = DirectionalExpandingBoxMap
            .setup_board(11, 11, &[], &s)
            .unwrap();

        board.turn = 0; // current_turn 1
        DirectionalExpandingBoxMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(pts(&board.hazards), [(9, 9)], "turn 1: the MaxRand start");

        board.turn = 12; // current_turn 13
        DirectionalExpandingBoxMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(
            pts(&board.hazards),
            [(9, 9), (9, 8)],
            "turn 13: the first Down row"
        );

        // Off-turn: current_turn 6 is not on the 12-turn schedule.
        let before = board.hazards.clone();
        board.turn = 5;
        DirectionalExpandingBoxMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(board.hazards, before, "turn 6: off-schedule no-op");
    }

    /// `hazards` as `(x, y)` pairs (test-local projection).
    fn pts(hazards: &[Point]) -> Vec<(i32, i32)> {
        hazards.iter().map(|p| (p.x, p.y)).collect()
    }

    /// R3 — invariant (`Seeded`), one seed × one size: drive the
    /// hooks-only loop (setup with ZERO snakes, so assertions isolate
    /// the hazard logic) with incrementing `board.turn` until one full
    /// growth period past full, asserting the growth invariants at
    /// every turn.
    ///
    /// * Hazards change only on schedule turns `(turn + 1 - 1) % 12 == 0`.
    /// * The first hazard appears at `board.turn == 0`, inside Go's
    ///   `Range` bounds `[2, W-2] × [2, H-2]`.
    /// * On-board hazards never repeat a point; after every step the
    ///   on-board set is exactly a rectangle containing the start.
    /// * Each step before full adds exactly one full row or column of
    ///   that rectangle; the step at the full turn is the last (the
    ///   raw-full check — and independently the empty directions list
    ///   — returns first on every later schedule turn).
    /// * The board is full exactly at `turn + 1 == 12*(W+H-2)+1`, never
    ///   before — the last raw-count change is exactly at the full turn.
    fn grow_box_progression_invariants(seed: u64, width: i32, height: i32) {
        let s = settings(MapRand::Seeded(seed));
        let mut board = DirectionalExpandingBoxMap
            .setup_board(width, height, &[], &s)
            .unwrap();
        assert!(board.hazards.is_empty(), "setup lays no hazards");

        let full_turn = 12 * (width + height - 2) + 1; // current_turn at full
        let final_turn = full_turn + 12; // one period past full

        let mut prev_set: Vec<(i32, i32)> = Vec::new();
        let mut last_change_turn = 0; // the turn whose call last grew the set
        for current_turn in 1..=final_turn {
            board.turn = current_turn - 1;
            DirectionalExpandingBoxMap
                .post_update_board(&mut board, &s)
                .unwrap_or_else(|e| {
                    panic!("seed {seed} {width}x{height} turn {current_turn}: {e}")
                });
            let set: Vec<(i32, i32)> = pts(&board.hazards);

            let on_schedule = (current_turn - 1) % 12 == 0;
            if !on_schedule {
                assert_eq!(
                    set, prev_set,
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     hazards changed off-schedule"
                );
                continue;
            }

            // On-board points never repeat (a rectangle built from
            // disjoint rows/columns).
            let mut sorted = set.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(
                sorted.len(),
                set.len(),
                "seed {seed} {width}x{height} turn {current_turn}: repeated point"
            );

            if set.is_empty() {
                // Only legal before the first hazard — never happens (the
                // first schedule turn is current_turn 1).
                panic!("seed {seed} {width}x{height}: no hazard at turn {current_turn}");
            }

            // The set is exactly a rectangle [x0..=x1] × [y0..=y1].
            let x0 = set.iter().map(|p| p.0).min().unwrap();
            let x1 = set.iter().map(|p| p.0).max().unwrap();
            let y0 = set.iter().map(|p| p.1).min().unwrap();
            let y1 = set.iter().map(|p| p.1).max().unwrap();
            assert_eq!(
                set.len(),
                ((x1 - x0 + 1) * (y1 - y0 + 1)) as usize,
                "seed {seed} {width}x{height} turn {current_turn}: \
                 not a full rectangle {x0}..={x1} × {y0}..={y1}"
            );

            if current_turn == 1 {
                // The start point, within Go's Range bounds.
                assert_eq!(set.len(), 1, "the first schedule turn lays one point");
                let (sx, sy) = set[0];
                assert!(
                    (2..=width - 2).contains(&sx) && (2..=height - 2).contains(&sy),
                    "seed {seed} {width}x{height}: start ({sx},{sy}) outside \
                     Go's Range bounds"
                );
            } else {
                // The step added exactly one full row or column of the
                // NEW rectangle (and nothing else).
                let added: Vec<&(i32, i32)> =
                    set.iter().filter(|p| !prev_set.contains(p)).collect();
                assert_eq!(
                    added.len() + prev_set.len(),
                    set.len(),
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     the step removed or duplicated cells"
                );
                if added.is_empty() {
                    // At/past full: nothing may be added — the raw-full
                    // check fired.
                    assert!(
                        set.len() == (width * height) as usize,
                        "seed {seed} {width}x{height} turn {current_turn}: \
                         no-op before the board is full"
                    );
                } else {
                    assert!(
                        current_turn <= full_turn,
                        "seed {seed} {width}x{height} turn {current_turn}: \
                         grew past the full turn {full_turn}"
                    );
                    let all_same_x = added.windows(2).all(|w| w[0].0 == w[1].0);
                    let all_same_y = added.windows(2).all(|w| w[0].1 == w[1].1);
                    assert!(
                        (all_same_x && added.len() == (y1 - y0 + 1) as usize)
                            || (all_same_y && added.len() == (x1 - x0 + 1) as usize),
                        "seed {seed} {width}x{height} turn {current_turn}: \
                         the step did not add one full row or column: {added:?}"
                    );
                    last_change_turn = current_turn;
                }
            }
            prev_set = set;
        }

        // Full exactly at the full turn — never before, never after.
        assert_eq!(
            last_change_turn, full_turn,
            "seed {seed} {width}x{height}: the last growth was not the full turn"
        );
        assert_eq!(
            prev_set.len(),
            (width * height) as usize,
            "seed {seed} {width}x{height}: the terminal count"
        );
    }

    /// R3 — invariant (`Seeded`): the growth table across seeds 0..64
    /// and the fixture sizes (including the non-square shapes where
    /// W ≠ H shows up, and 4x4/5x5 — the smallest boards whose
    /// `Range(2, W-2)` bounds are legal, covering `go_range` there).
    #[test]
    fn grow_box_seeded_invariants_hold() {
        for seed in 0..64u64 {
            for (w, h) in [
                (7, 7),
                (11, 11),
                (25, 25),
                (8, 8),
                (19, 11),
                (11, 19),
                (5, 5),
                (4, 4),
            ] {
                grow_box_progression_invariants(seed, w, h);
            }
        }
    }

    /// R4 — exact (Seeded(7), cross-checked against Go): on boards 3
    /// wide/tall the turn-0 `post_update_board` returns Go's `Intn`
    /// panic text as an error (3x3: both ranges empty; 11x3: the Y
    /// range), and the hazards are unchanged — food may have spawned
    /// first, which matches Go's op order. The driver loop surfaces
    /// this as `Error post-updating board with game map: …`, exit 1,
    /// at the same game point where Go's CLI dies.
    #[test]
    fn grow_box_tiny_board_errors_like_go_seeded() {
        for (w, h) in [(3, 3), (11, 3)] {
            let s = settings(MapRand::Seeded(7));
            let one = vec!["s0".to_string()];
            let mut board = DirectionalExpandingBoxMap
                .setup_board(w, h, &one, &s)
                .unwrap();
            board.turn = 0;
            let before = board.hazards.clone();
            let err = DirectionalExpandingBoxMap
                .post_update_board(&mut board, &s)
                .unwrap_err();
            assert_eq!(err.to_string(), "invalid argument to Intn", "{w}x{h}");
            assert!(matches!(err, RulesError::Ruleset(_)), "{w}x{h}");
            assert_eq!(
                board.hazards, before,
                "{w}x{h}: hazards unchanged (food may have spawned first — Go's op order)"
            );
        }
    }

    /// R4b — direct `go_range` unit test: for every RNG source the
    /// guard errors BEFORE any draw (Min/Max return min/max without
    /// panicking in Go — a later "fix" that drops the guard for them
    /// must fail here), and a degenerate-but-legal `max == min` range
    /// draws.
    #[test]
    fn go_range_errors_for_every_source_before_any_draw() {
        for rand in [MapRand::Min, MapRand::Max, MapRand::Seeded(7)] {
            let s = settings(rand);
            let mut rng = s.rand_for(0);
            let err = go_range(&mut *rng, 2, 1).unwrap_err();
            assert_eq!(err.to_string(), "invalid argument to Intn", "{rand:?}");
            assert!(matches!(err, RulesError::Ruleset(_)), "{rand:?}");
            assert_eq!(go_range(&mut *rng, 2, 2).unwrap(), 2, "{rand:?}");
        }
    }

    /// R5 — exact (Min): `setup_board` is the standard setup (same
    /// snakes, same food, no hazards) and inherits its refusals — the
    /// 16-snake `TooManySnakes` cap. No `MapMeta::validate` call
    /// exists (grow never calls `Meta().Validate`; grep'd in the
    /// clippy sweep — see the PR).
    #[test]
    fn grow_box_setup_delegates_to_standard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        let expected = StandardMap.setup_board(11, 11, &ids, &s).unwrap();
        let actual = DirectionalExpandingBoxMap
            .setup_board(11, 11, &ids, &s)
            .unwrap();
        assert_eq!(actual, expected);
        assert!(actual.hazards.is_empty(), "setup lays no hazards");

        let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
        let err = DirectionalExpandingBoxMap
            .setup_board(11, 11, &ids, &s)
            .unwrap_err();
        assert_eq!(err, RulesError::TooManySnakes);
    }

    /// R6 — exact: `meta()` equals Go's `maps/hazards.go` values (no
    /// Author — Go's `Metadata` has no field for it, and `map info`
    /// prints an empty author line).
    #[test]
    fn grow_box_metadata_matches_go() {
        let m = DirectionalExpandingBoxMap.meta();
        assert_eq!(DirectionalExpandingBoxMap.id(), "hz_grow_box");
        assert_eq!(m.name, "hz_grow_box");
        assert_eq!(m.author, "");
        assert_eq!(
            m.description,
            "Creates an area of hazard that expands from a point with one \
             random side growing on a turn schedule."
        );
        assert_eq!(m.version, 2);
        assert_eq!(m.min_players, 1);
        assert_eq!(m.max_players, 16);
        assert_eq!(m.board_sizes, BoardSizes::Odd { min: 7, max: 25 });
        assert_eq!(m.tags, &[TAG_HAZARD_PLACEMENT]);
    }

    // -------------------------------------------------------------------
    // `hz_expand_box` / `hz_expand_scatter` (DEV-2815) — Go's
    // `ExpandingBoxMap` and `ExpandingScatterMap`
    // -------------------------------------------------------------------

    /// Chebyshev distance from `start` to (`x`, `y`) — the box/scatter
    /// rings are its level sets (test-local helper).
    fn cheb(start: Point, x: i32, y: i32) -> i32 {
        (start.x - x).abs().max((start.y - y).abs())
    }

    /// R1 — Go-test port (invariant, `Seeded`). Ports Go's
    /// `TestExpandingBoxMap`: `WithSeed(2)`, an 11x11 board with NO
    /// snakes (Go's `NewBoardState(11,11)` never calls
    /// `InitializeSnakes`), `state.Turn = i; PostUpdateBoard` for 1000
    /// iterations — the turn is SET, never incremented, exactly as Go
    /// does — then 121 hazards.
    ///
    /// `Seeded(2)` is ChaCha8, not Go's `math/rand` seed 2. The
    /// property, "eventually fills 11x11", holds for any seed on a
    /// square board, which is why Go's assertion ports unchanged.
    #[test]
    fn expanding_box_map_fills_the_board() {
        let s = settings(MapRand::Seeded(2));
        let mut board = ExpandingBoxMap.setup_board(11, 11, &[], &s).unwrap();
        for i in 0..1000 {
            board.turn = i;
            ExpandingBoxMap.post_update_board(&mut board, &s).unwrap();
        }
        assert!(!board.hazards.is_empty());
        assert_eq!(
            board.hazards.len(),
            121,
            "hazards should eventually fill the entire map"
        );
    }

    /// R1 — Go-test port (invariant, `Seeded`). Ports Go's
    /// `TestExpandingScatterMap` with the same shape (turn SET, never
    /// incremented; 121 hazards on 11x11). `Seeded(2)` is ChaCha8, not
    /// Go's seed 2 — the "eventually fills" property holds for any
    /// seed on a square board.
    #[test]
    fn expanding_scatter_map_fills_the_board() {
        let s = settings(MapRand::Seeded(2));
        let mut board = ExpandingScatterMap.setup_board(11, 11, &[], &s).unwrap();
        for i in 0..1000 {
            board.turn = i;
            ExpandingScatterMap
                .post_update_board(&mut board, &s)
                .unwrap();
        }
        assert!(!board.hazards.is_empty());
        assert_eq!(
            board.hazards.len(),
            121,
            "hazards should eventually fill the entire map"
        );
    }

    /// R2 — exact (MinRand, hand-derived and cross-checked against Go
    /// runs at 87e094e): the start and the first ring on 11x11. Frame 1
    /// lays `(2,2)` (both `Range(2, 9)` draws return the min); frame 21
    /// adds ring 1 — the 3x3 perimeter around the start, in Go's loop
    /// order (x outer, y inner). An off-turn call leaves the hazards
    /// unchanged (the schedule no-op).
    #[test]
    fn expand_box_exact_min_steps_match_go() {
        let s = settings(MapRand::Min);
        let mut board = ExpandingBoxMap.setup_board(11, 11, &[], &s).unwrap();

        let step_to = |t: i32, board: &mut BoardState| {
            board.turn = t - 1;
            ExpandingBoxMap.post_update_board(board, &s).unwrap();
        };

        step_to(1, &mut board);
        assert_eq!(pts(&board.hazards), [(2, 2)], "turn 1: the start point");

        step_to(21, &mut board);
        assert_eq!(
            pts(&board.hazards),
            [
                (2, 2),
                (1, 1),
                (1, 2),
                (1, 3),
                (2, 1),
                (2, 3),
                (3, 1),
                (3, 2),
                (3, 3)
            ],
            "turn 21: ring 1, Go's loop order"
        );

        // Off-turn: current_turn 6 is not on the 20-turn schedule.
        let before = board.hazards.clone();
        board.turn = 5;
        ExpandingBoxMap.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.hazards, before, "turn 6: off-schedule no-op");
    }

    /// R2 — exact (Min/MaxRand, cross-checked against Go): the first
    /// three cells. Min 11x11: the start `(1,1)`, then `all_positions`
    /// (ring 1 unshuffled under MinRand — Go's MinRand.Shuffle is a
    /// no-op) in loop order, one cell per odd turn. Max 7x7: the start
    /// `(6,6)`, and MaxRand's rotate-by-one shuffle moves ring 1's
    /// second cell to the front. An off-turn call changes nothing.
    #[test]
    fn expand_scatter_exact_steps_and_off_turn_noop_match_go() {
        // Min 11x11: start (1,1); ring 1's loop order is
        // (0,0),(0,1),(0,2),(1,0),(1,2),(2,0),(2,1),(2,2).
        let s = settings(MapRand::Min);
        let mut board = ExpandingScatterMap.setup_board(11, 11, &[], &s).unwrap();

        board.turn = 0; // current_turn 1
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(pts(&board.hazards), [(1, 1)], "turn 1: the start point");

        board.turn = 2; // current_turn 3: chosen 0
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(pts(&board.hazards), [(1, 1), (0, 0)], "turn 3: first cell");

        board.turn = 4; // current_turn 5: chosen 1
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(
            pts(&board.hazards),
            [(1, 1), (0, 0), (0, 1)],
            "turn 5: second cell"
        );

        // Off-turn: current_turn 4 is even — not on the 2-turn schedule.
        let before = board.hazards.clone();
        board.turn = 3;
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(board.hazards, before, "turn 4: off-schedule no-op");

        // Max 7x7: start (6,6); ring 1 is (5,5),(5,6),(6,5) in loop
        // order, and MaxRand's shuffle rotates it to
        // (5,6),(6,5),(5,5).
        let s = settings(MapRand::Max);
        let mut board = ExpandingScatterMap.setup_board(7, 7, &[], &s).unwrap();

        board.turn = 0;
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(pts(&board.hazards), [(6, 6)], "turn 1: the MaxRand start");

        board.turn = 2;
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(pts(&board.hazards), [(6, 6), (5, 6)], "turn 3: first cell");

        board.turn = 4;
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(
            pts(&board.hazards),
            [(6, 6), (5, 6), (6, 5)],
            "turn 5: second cell"
        );
    }

    /// R3 — invariant (`Seeded`), the box's half: drive the hooks-only
    /// loop (setup with ZERO snakes, so assertions isolate the hazard
    /// logic) with incrementing `board.turn` to one full period past
    /// full, asserting the growth invariants at every turn:
    ///
    /// * Hazards change only on schedule turns `(turn + 1 - 1) % 20 == 0`.
    /// * The first hazard appears at `board.turn == 0`, inside Go's
    ///   `Range` bounds `[2, W-2] × [2, W-2]` — BOTH use Width (Go's
    ///   quirk), so the start can be off-board when `H < W`.
    /// * After the step at frame `20k+1`, the on-board set equals all
    ///   on-board cells within Chebyshev distance `k` of the start
    ///   (saturating to the whole board past the farthest distance).
    /// * On-board hazards never repeat a point; the raw count is the
    ///   on-board count plus the off-board start (0 or 1 entries).
    /// * The last raw-count change is exactly at `20*maxdist+1`, and
    ///   the terminal counts are raw `W*H` (on-board start) or raw
    ///   `W*H + 1` with on-board `W*H` (off-board start) — the later
    ///   schedule turns are no-ops (the raw-full check, or the
    ///   ring-exceeded check for off-board starts).
    fn expanding_box_progression_invariants(seed: u64, width: i32, height: i32) {
        let s = settings(MapRand::Seeded(seed));
        let mut board = ExpandingBoxMap.setup_board(width, height, &[], &s).unwrap();
        assert!(board.hazards.is_empty(), "setup lays no hazards");

        // Frame 1: the start point (raw — may be off-board on wide boards).
        board.turn = 0;
        ExpandingBoxMap.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.hazards.len(), 1, "frame 1 lays exactly the start");
        let start = board.hazards[0];
        assert!(
            (2..=width - 2).contains(&start.x) && (2..=width - 2).contains(&start.y),
            "seed {seed} {width}x{height}: start ({},{}) outside Go's Range bounds \
             (both use Width)",
            start.x,
            start.y
        );
        let start_on_board = is_on_board(width, height, start.x, start.y);

        // The farthest on-board Chebyshev distance from the start — the
        // last ring with on-board cells; full happens at 20*maxdist+1.
        let max_dist = (0..width)
            .flat_map(|x| (0..height).map(move |y| cheb(start, x, y)))
            .max()
            .unwrap();
        let full_turn = 20 * max_dist + 1;
        let final_turn = full_turn + 20; // one period past full

        let on_board_count = |hazards: &[Point]| -> usize {
            hazards
                .iter()
                .filter(|p| is_on_board(width, height, p.x, p.y))
                .count()
        };

        let mut prev = board.hazards.clone();
        let mut last_change_turn = 1;
        for current_turn in 2..=final_turn {
            board.turn = current_turn - 1;
            ExpandingBoxMap
                .post_update_board(&mut board, &s)
                .unwrap_or_else(|e| {
                    panic!("seed {seed} {width}x{height} turn {current_turn}: {e}")
                });

            let on_schedule = (current_turn - 1) % 20 == 0;
            if !on_schedule {
                assert_eq!(
                    board.hazards, prev,
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     hazards changed off-schedule"
                );
                continue;
            }

            // After the step at frame 20k+1: the on-board set equals all
            // on-board cells within Chebyshev distance k of the start.
            let k = (current_turn - 1) / 20;
            let mut expected: Vec<(i32, i32)> = (0..width)
                .flat_map(|x| (0..height).map(move |y| (x, y)))
                .filter(|&(x, y)| cheb(start, x, y) <= k)
                .collect();
            let mut actual: Vec<(i32, i32)> = board
                .hazards
                .iter()
                .filter(|p| is_on_board(width, height, p.x, p.y))
                .map(|p| (p.x, p.y))
                .collect();
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(
                actual, expected,
                "seed {seed} {width}x{height} turn {current_turn}: on-board set \
                 != cells within distance {k} of ({},{})",
                start.x, start.y
            );

            // No duplicate on-board points; the raw count is the
            // on-board count plus the off-board start (0 or 1).
            let mut unique = actual.clone();
            unique.dedup();
            assert_eq!(
                unique.len(),
                actual.len(),
                "seed {seed} {width}x{height} turn {current_turn}: repeated point"
            );
            let off_board_entries = if start_on_board { 0 } else { 1 };
            assert_eq!(
                board.hazards.len(),
                actual.len() + off_board_entries,
                "seed {seed} {width}x{height} turn {current_turn}: raw count"
            );

            if board.hazards != prev {
                last_change_turn = current_turn;
            }
            prev = board.hazards.clone();
        }

        // The last growth is exactly the full turn; the terminal counts
        // follow the start's on-board-ness (Go's raw-full quirk).
        assert_eq!(
            last_change_turn, full_turn,
            "seed {seed} {width}x{height}: the last growth was not the full turn"
        );
        let terminal_on_board = on_board_count(&board.hazards);
        if start_on_board {
            assert_eq!(board.hazards.len(), (width * height) as usize);
            assert_eq!(terminal_on_board, (width * height) as usize);
        } else {
            // Only possible when H < W (start_y drawn from Width's range).
            assert!(height < width, "off-board start on a tall board?");
            assert_eq!(board.hazards.len(), (width * height) as usize + 1);
            assert_eq!(terminal_on_board, (width * height) as usize);
        }
    }

    /// R3 — invariant (`Seeded`), the box's half: seeds 0..64 and
    /// the fixture sizes (including the non-square shapes where the
    /// Width-for-Y quirk shows up, and 4x4/5x5 — the smallest boards
    /// whose `Range` bounds are legal, covering `go_range` there).
    #[test]
    fn expand_box_seeded_invariants_hold() {
        for seed in 0..64u64 {
            for (w, h) in [
                (7, 7),
                (11, 11),
                (25, 25),
                (8, 8),
                (19, 11),
                (11, 19),
                (5, 5),
                (4, 4),
            ] {
                expanding_box_progression_invariants(seed, w, h);
            }
        }
    }

    /// R3 — invariant (`Seeded`), the scatter's half: the same seeds and
    /// sizes, with the scatter's own invariants:
    ///
    /// * Hazards change only on schedule turns `(turn + 1 - 1) % 2 == 0`.
    /// * The first hazard appears at `board.turn == 0`, inside Go's
    ///   `Range` bounds `[1, W-1] × [1, W-1]` — BOTH use Width.
    /// * Each spawn turn before the terminal state adds exactly one
    ///   point; a schedule turn that adds nothing must be at the
    ///   terminal raw count `W*H` (the raw-full check fired).
    /// * Chebyshev distance from the start doesn't decrease along
    ///   `hazards[1..]` — the ring-by-ring `all_positions` order.
    /// * The last spawn is exactly at frame `2*W*H - 1`; the terminal
    ///   on-board count is `W*H` (on-board start) or `W*H - 1` with raw
    ///   `W*H` (off-board start — one cell never fills, Go's quirk).
    fn expanding_scatter_progression_invariants(seed: u64, width: i32, height: i32) {
        let s = settings(MapRand::Seeded(seed));
        let mut board = ExpandingScatterMap
            .setup_board(width, height, &[], &s)
            .unwrap();
        assert!(board.hazards.is_empty(), "setup lays no hazards");
        let raw_full = (width * height) as usize;

        // Frame 1: the start point (raw — may be off-board on wide boards).
        board.turn = 0;
        ExpandingScatterMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(board.hazards.len(), 1, "frame 1 lays exactly the start");
        let start = board.hazards[0];
        assert!(
            (1..=width - 1).contains(&start.x) && (1..=width - 1).contains(&start.y),
            "seed {seed} {width}x{height}: start ({},{}) outside Go's Range bounds \
             (both use Width)",
            start.x,
            start.y
        );
        let start_on_board = is_on_board(width, height, start.x, start.y);

        // The last spawn is at frame 2*W*H - 1; one period past is +2.
        let last_spawn_turn = 2 * raw_full as i32 - 1;
        let final_turn = last_spawn_turn + 2;

        let on_board_count = |hazards: &[Point]| -> usize {
            hazards
                .iter()
                .filter(|p| is_on_board(width, height, p.x, p.y))
                .count()
        };

        let mut prev = board.hazards.clone();
        let mut last_change_turn = 1;
        for current_turn in 2..=final_turn {
            board.turn = current_turn - 1;
            ExpandingScatterMap
                .post_update_board(&mut board, &s)
                .unwrap_or_else(|e| {
                    panic!("seed {seed} {width}x{height} turn {current_turn}: {e}")
                });

            let on_schedule = (current_turn - 1) % 2 == 0;
            if !on_schedule {
                assert_eq!(
                    board.hazards, prev,
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     hazards changed off-schedule"
                );
                continue;
            }

            if board.hazards.len() > prev.len() {
                last_change_turn = current_turn;
                assert_eq!(
                    board.hazards.len(),
                    prev.len() + 1,
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     a spawn must add exactly one point"
                );
            } else {
                // A no-op schedule turn is legal only at the terminal
                // raw count — the raw-full check fired.
                assert_eq!(
                    board.hazards.len(),
                    raw_full,
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     no-op before the board is full"
                );
            }

            // Chebyshev distance from the start doesn't decrease along
            // hazards[1..] (the ring-by-ring all_positions order).
            let distances: Vec<i32> = board
                .hazards
                .iter()
                .map(|p| cheb(start, p.x, p.y))
                .collect();
            assert!(
                distances.windows(2).skip(1).all(|w| w[0] <= w[1]),
                "seed {seed} {width}x{height} turn {current_turn}: distance \
                 decreased along hazards[1..]: {distances:?}"
            );

            // No duplicate on-board points; the raw count is the
            // on-board count plus the off-board start (0 or 1).
            let actual: Vec<(i32, i32)> = board
                .hazards
                .iter()
                .filter(|p| is_on_board(width, height, p.x, p.y))
                .map(|p| (p.x, p.y))
                .collect();
            let mut unique = actual.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(
                unique.len(),
                actual.len(),
                "seed {seed} {width}x{height} turn {current_turn}: repeated point"
            );
            let off_board_entries = if start_on_board { 0 } else { 1 };
            assert_eq!(
                board.hazards.len(),
                actual.len() + off_board_entries,
                "seed {seed} {width}x{height} turn {current_turn}: raw count"
            );

            prev = board.hazards.clone();
        }

        // The last spawn is exactly at 2*W*H - 1; the terminal counts
        // follow the start's on-board-ness.
        assert_eq!(
            last_change_turn, last_spawn_turn,
            "seed {seed} {width}x{height}: the last spawn was not 2*W*H - 1"
        );
        let terminal_on_board = on_board_count(&board.hazards);
        assert_eq!(
            board.hazards.len(),
            raw_full,
            "seed {seed} {width}x{height}: terminal raw count"
        );
        if start_on_board {
            assert_eq!(terminal_on_board, raw_full);
        } else {
            // Only possible when H < W (start_y drawn from Width's range).
            assert!(height < width, "off-board start on a tall board?");
            assert_eq!(terminal_on_board, raw_full - 1, "one cell never fills");
        }
    }

    /// R3 — invariant (`Seeded`), the scatter's half: seeds 0..64 and
    /// the fixture sizes (4x4/5x5 cover the smallest legal ranges —
    /// no `Err` is ever returned, which covers the `.get()` guard and
    /// `go_range` there).
    #[test]
    fn expand_scatter_seeded_invariants_hold() {
        for seed in 0..64u64 {
            for (w, h) in [
                (7, 7),
                (11, 11),
                (25, 25),
                (8, 8),
                (19, 11),
                (11, 19),
                (5, 5),
                (4, 4),
            ] {
                expanding_scatter_progression_invariants(seed, w, h);
            }
        }
    }

    /// R5 — exact (Min): `setup_board` is the standard setup (same
    /// snakes, same food, no hazards) and inherits its refusals — the
    /// 16-snake `TooManySnakes` cap. No `MapMeta::validate` call
    /// exists (neither map calls `Meta().Validate`; grep'd in the
    /// gates step — see the PR).
    #[test]
    fn expanding_maps_setup_delegate_to_standard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        for map in [&ExpandingBoxMap as &dyn GameMap, &ExpandingScatterMap] {
            let expected = StandardMap.setup_board(11, 11, &ids, &s).unwrap();
            let actual = map.setup_board(11, 11, &ids, &s).unwrap();
            assert_eq!(actual, expected, "{}", map.id());
            assert!(
                actual.hazards.is_empty(),
                "{}: setup lays no hazards",
                map.id()
            );

            let seventeen: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
            let err = map.setup_board(11, 11, &seventeen, &s).unwrap_err();
            assert_eq!(err, RulesError::TooManySnakes, "{}", map.id());
        }
    }

    /// R6 — exact: each map's `meta()` equals Go's `maps/hazards.go`
    /// values (no Author — `map info` prints an empty author line).
    #[test]
    fn expanding_maps_metadata_matches_go() {
        let cases: [(&dyn GameMap, &str, &str); 2] = [
            (
                &ExpandingBoxMap,
                "hz_expand_box",
                "Generates an area of hazard that expands from a random point \
                 on the board outward in concentric rings on a periodic turn \
                 schedule.",
            ),
            (
                &ExpandingScatterMap,
                "hz_expand_scatter",
                "Builds an expanding hazard area that grows from a central point \
                 in rings that are randomly filled in on a regular turn \
                 schedule.",
            ),
        ];
        for (map, id, description) in cases {
            let m = map.meta();
            assert_eq!(map.id(), id);
            assert_eq!(m.name, id);
            assert_eq!(m.author, "");
            assert_eq!(m.description, description);
            assert_eq!(m.version, 2);
            assert_eq!(m.min_players, 1);
            assert_eq!(m.max_players, 16);
            assert_eq!(m.board_sizes, BoardSizes::Odd { min: 7, max: 25 });
            assert_eq!(m.tags, &[TAG_HAZARD_PLACEMENT]);
        }
    }

    // -------------------------------------------------------------------
    // hz_spiral and hz_scatter (DEV-2792). Each test states whether it
    // is exact-sequence (Min/MaxRand — op-level Go semantics, the
    // sequence matches) or invariant (Seeded — the ChaCha8 stream
    // diverges from Go's math/rand, so only structural properties are
    // asserted).
    // -------------------------------------------------------------------

    /// Port of Go's `TestSpiralHazardsMap` (invariant, Seeded(10) —
    /// Go's seed; the count is start-point-independent): 1000
    /// `post_update_board` calls with `board.turn` set to 0..=999 fill
    /// the whole 11x11 board. Rust-only strengthening: every hazard is
    /// on-board and unique (the walk never revisits a square; the
    /// center is the only special case).
    #[test]
    fn spiral_fills_the_entire_map_after_1000_turns() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Seeded(10));
        let map = SpiralHazardsMap;

        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        assert!(board.hazards.is_empty(), "dynamic maps start clean");

        for i in 0..1000 {
            board.turn = i;
            map.post_update_board(&mut board, &s).unwrap();
        }
        assert!(!board.hazards.is_empty());
        assert_eq!(
            board.hazards.len(),
            11 * 11,
            "hazards should eventually fill the entire map"
        );
        let points: HashSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(points.len(), board.hazards.len(), "duplicate hazards");
        assert!(
            points
                .iter()
                .all(|&(x, y)| (0..11).contains(&x) && (0..11).contains(&y)),
            "off-board hazard in the fill"
        );
    }

    /// Port of Go's `TestScatterFillMap` (exact-sequence under Min +
    /// invariant): 242 calls (turns 0..=241 — Go's `totalTurns =
    /// 11*11*2`) fill the whole 11x11 board with unique on-board
    /// hazards. Under `MapRand::Min` the first adds are pinned
    /// exactly: column-major order, no-op shuffle.
    #[test]
    fn scatter_fills_the_entire_map_on_schedule() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let map = ScatterFillMap;

        // Invariant, Seeded(10) — Go's seed (the permutation differs
        // from Go's math/rand stream; the fill count does not).
        let s = settings(MapRand::Seeded(10));
        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        assert!(board.hazards.is_empty(), "dynamic maps start clean");
        for i in 0..242 {
            board.turn = i;
            map.post_update_board(&mut board, &s).unwrap();
        }
        assert!(!board.hazards.is_empty());
        assert_eq!(
            board.hazards.len(),
            11 * 11,
            "hazards should eventually fill the entire map"
        );
        let points: HashSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(points.len(), board.hazards.len(), "duplicate hazards");
        assert!(
            points
                .iter()
                .all(|&(x, y)| (0..11).contains(&x) && (0..11).contains(&y)),
            "off-board hazard in the fill"
        );

        // Exact-sequence under Min: the reveal order is column-major
        // (x outer, y inner), the shuffle a no-op.
        let s = settings(MapRand::Min);
        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        board.turn = 1; // currentTurn 2 — the first spawn
        map.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.hazards, vec![Point::new(0, 0)]);
        board.turn = 3; // currentTurn 4
        map.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.hazards, vec![Point::new(0, 0), Point::new(0, 1)]);
    }

    /// Exact-sequence (Min) + a seed-independent count: nothing before
    /// currentTurn 3, the center at (3,3) on 11x11 (`floor(11·0.3)` =
    /// 3, `range` → min), nothing on currentTurn 4/5, and the walk's
    /// first square (one cell right of ring 0's top-left corner — the
    /// top line's middle) at currentTurn 6. Under Seeded(7)/Seeded(42)
    /// the first four schedule turns (3, 6, 9, 12) add exactly 4
    /// hazards — the center and ring 0's first squares, on-board for
    /// every start in the spawn area [3,7]², so the count is
    /// seed-independent there.
    #[test]
    fn spiral_schedule_and_first_hazard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let map = SpiralHazardsMap;

        // Exact-sequence, Min.
        let s = settings(MapRand::Min);
        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        for (turn, expected) in [
            (0, 0usize), // currentTurn 1 — before the schedule
            (1, 0),      // currentTurn 2
            (2, 1),      // currentTurn 3 — the center at (3,3)
            (3, 1),      // currentTurn 4 — off-schedule
            (4, 1),      // currentTurn 5 — off-schedule
            (5, 2),      // currentTurn 6 — the walk's first square
        ] {
            board.turn = turn;
            map.post_update_board(&mut board, &s).unwrap();
            assert_eq!(board.hazards.len(), expected, "after turn {turn}");
        }
        assert_eq!(board.hazards[0], Point::new(3, 3), "the Min start point");
        assert_eq!(
            board.hazards[1],
            Point::new(3, 4),
            "the walk's first square"
        );

        // Invariant, Seeded — the count only (the start point differs
        // per seed; every ring-0 square is on-board for any start in
        // [3,7]²).
        for seed in [7u64, 42] {
            let s = settings(MapRand::Seeded(seed));
            let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
            for i in 0..12 {
                board.turn = i;
                map.post_update_board(&mut board, &s).unwrap();
            }
            assert_eq!(board.hazards.len(), 4, "seed {seed}: 4 hazards by turn 12");
            let points: HashSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
            assert_eq!(points.len(), 4, "seed {seed}: distinct hazards");
            assert!(
                points
                    .iter()
                    .all(|&(x, y)| (0..11).contains(&x) && (0..11).contains(&y)),
                "seed {seed}: off-board hazard"
            );
        }
    }

    /// Exact-sequence (Min): odd currentTurns add nothing; even ones
    /// add exactly one hazard each.
    #[test]
    fn scatter_schedule() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);
        let map = ScatterFillMap;

        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        for (turn, expected) in [
            (0, 0usize), // currentTurn 1 — off-schedule
            (1, 1),      // currentTurn 2 — first spawn
            (2, 1),      // currentTurn 3 — off-schedule
            (3, 2),      // currentTurn 4
            (4, 2),      // currentTurn 5 — off-schedule
            (5, 3),      // currentTurn 6
        ] {
            board.turn = turn;
            map.post_update_board(&mut board, &s).unwrap();
            assert_eq!(board.hazards.len(), expected, "after turn {turn}");
        }
    }

    /// Exact-sequence (Max): MaxRand's shuffle left-rotates the
    /// column-major list by one, so the turn-2 hazard is (0,1) (the
    /// original index 1), the turn-4 hazard is (0,2), and (0,0) is
    /// the LAST cell — revealed at currentTurn 242, the 121st hazard.
    #[test]
    fn scatter_max_rand_rotates_by_one() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Max);
        let map = ScatterFillMap;

        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        board.turn = 1; // currentTurn 2
        map.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.hazards, vec![Point::new(0, 1)]);
        board.turn = 3; // currentTurn 4
        map.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.hazards, vec![Point::new(0, 1), Point::new(0, 2)]);

        for i in 4..242 {
            board.turn = i;
            map.post_update_board(&mut board, &s).unwrap();
        }
        assert_eq!(board.hazards.len(), 121, "the full board");
        assert_eq!(
            *board.hazards.last().unwrap(),
            Point::new(0, 0),
            "the last cell"
        );
    }

    /// Invariant (Seeded): the turn-3 hazard — the observable proxy for
    /// the `range` bounds — lies in the spawn area
    /// [offset, size-1-offset]², and every hazard of a 300-turn run
    /// stays on-board (off-board walk squares are skipped, never
    /// pushed).
    #[test]
    fn spiral_start_stays_in_spawn_area() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let map = SpiralHazardsMap;

        for seed in [7u64, 42] {
            let s = settings(MapRand::Seeded(seed));
            let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
            board.turn = 2; // currentTurn 3 — the center
            map.post_update_board(&mut board, &s).unwrap();
            let (x, y) = (board.hazards[0].x, board.hazards[0].y);
            assert!(
                (3..=7).contains(&x) && (3..=7).contains(&y),
                "seed {seed}: start ({x},{y}) outside the middle 60%"
            );

            for i in 0..300 {
                board.turn = i;
                map.post_update_board(&mut board, &s).unwrap();
            }
            assert!(
                board
                    .hazards
                    .iter()
                    .all(|p| (0..11).contains(&p.x) && (0..11).contains(&p.y)),
                "seed {seed}: off-board hazard"
            );
        }
    }

    /// Invariant (Seeded(7)): 100 successive `post_update_board` calls
    /// — the on-board hazard set only grows (each turn's set ⊇ the
    /// previous), proving the `rand_for(0)` re-derivation holds (the
    /// spiral keeps walking one fixed start, never resets or
    /// re-randomizes).
    #[test]
    fn spiral_hazards_grow_monotonically() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 1,
                hazard_damage_per_turn: 0,
            },
            shrink_every_n_turns: 25,
            rand: MapRand::Seeded(7),
        };
        let map = SpiralHazardsMap;

        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        let mut seen: HashSet<(i32, i32)> = HashSet::new();
        for i in 0..100 {
            board.turn = i;
            map.post_update_board(&mut board, &s).unwrap();
            let current: HashSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
            assert!(
                current.is_superset(&seen),
                "turn {i}: the hazard set shrank (re-derivation broken)"
            );
            seen = current;
        }
        assert!(!seen.is_empty());
    }

    /// R6 — exact: both maps' `meta()` equals Go's `maps/hazards.go`
    /// values. The spiral's description carries Go's own doc bug
    /// ("Each 2 turns" where the code spawns every 3) — ported
    /// verbatim, one `\n` with a leading space before "the map.".
    /// `hz_scatter` has no Author (Go's zero value `""`).
    #[test]
    fn spiral_and_scatter_metadata_matches_go() {
        let cases: [(&dyn GameMap, &str, &str, &str); 2] = [
            (
                &SpiralHazardsMap,
                "hz_spiral",
                "altersaddle",
                "Generates a dynamic hazard map that grows in a spiral pattern \
                 clockwise from a random point on\n the map. Each 2 turns a new \
                 hazard square is added to the map",
            ),
            (
                &ScatterFillMap,
                "hz_scatter",
                "",
                "Fills the entire board with hazard squares that are set to appear \
                 on regular turn schedule. Each square is picked at random.",
            ),
        ];
        for (map, id, author, description) in cases {
            let m = map.meta();
            assert_eq!(map.id(), id);
            assert_eq!(m.name, id);
            assert_eq!(m.author, author);
            assert_eq!(m.description, description);
            assert_eq!(m.version, 2);
            assert_eq!(m.min_players, 1);
            assert_eq!(m.max_players, 16);
            assert_eq!(m.board_sizes, BoardSizes::Odd { min: 7, max: 25 });
            assert_eq!(m.tags, &[TAG_HAZARD_PLACEMENT]);
        }
    }

    /// The delegation pin: each map's `setup_board` equals
    /// `StandardMap`'s output exactly (snakes, food, empty hazards),
    /// and 17 snakes still refuse with `TooManySnakes` — the standard
    /// setup's own refusal, the only one these maps have.
    #[test]
    fn spiral_and_scatter_setup_delegate_to_standard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        for map in [&SpiralHazardsMap as &dyn GameMap, &ScatterFillMap] {
            let expected = StandardMap.setup_board(11, 11, &ids, &s).unwrap();
            let actual = map.setup_board(11, 11, &ids, &s).unwrap();
            assert_eq!(actual, expected, "{}", map.id());
            assert!(
                actual.hazards.is_empty(),
                "{}: setup lays no hazards",
                map.id()
            );

            let seventeen: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
            let err = map.setup_board(11, 11, &seventeen, &s).unwrap_err();
            assert_eq!(err, RulesError::TooManySnakes, "{}", map.id());
        }
    }

    /// Both halves of the hook ran: `minimum_food` 3 with an empty
    /// board spawns exactly 3 food through the delegated standard hook
    /// (its own `GetRand(turn)` stream), and the scatter adds exactly
    /// 1 hazard from its separate `GetRand(0)` (currentTurn 2 — the
    /// first spawn).
    #[test]
    fn post_update_runs_standard_food_and_the_hazard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 3,
                hazard_damage_per_turn: 14,
            },
            shrink_every_n_turns: 25,
            rand: MapRand::Min,
        };
        let map = ScatterFillMap;

        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        board.food.clear();
        board.turn = 1; // currentTurn 2
        map.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.food.len(), 3, "the standard half (minimum food)");
        assert_eq!(board.hazards, vec![Point::new(0, 0)], "the map half");
    }

    /// Go's `PreUpdateBoard` bodies are `return nil` — the trait's
    /// default no-op is the port (documented for the next reader; it
    /// still runs live in CLI games through DEV-2806's loop).
    #[test]
    fn pre_update_is_a_noop() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        for map in [&SpiralHazardsMap as &dyn GameMap, &ScatterFillMap] {
            let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
            let before = board.clone();
            map.pre_update_board(&mut board, &s).unwrap();
            assert_eq!(board, before, "{}", map.id());
        }
    }

    /// The scatter's index parity: turns 0..=242 (currentTurn 1..=243)
    /// are all `Ok` and fill the board (121 unique hazards — the fill
    /// completes at currentTurn 242, index 120); the turn-243 call
    /// (currentTurn 244, index 121 of 121) returns Go's panic text as
    /// an error — same turn, same text, error instead of panic.
    #[test]
    fn scatter_index_errors_past_the_board() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);
        let map = ScatterFillMap;

        let mut board = map.setup_board(11, 11, &ids, &s).unwrap();
        for i in 0..=242 {
            board.turn = i;
            map.post_update_board(&mut board, &s).unwrap();
        }
        assert_eq!(board.hazards.len(), 121);
        let points: HashSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(points.len(), 121);

        board.turn = 243; // currentTurn 244 — index 121 of 121
        let err = map.post_update_board(&mut board, &s).unwrap_err();
        assert_eq!(err.to_string(), "index out of range [121] with length 121");
        assert!(matches!(err, RulesError::Ruleset(_)));
    }
}
