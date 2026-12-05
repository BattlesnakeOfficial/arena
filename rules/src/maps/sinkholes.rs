//! Go's `SinkholesMap` (maps/sinkholes.go at rules 87e094e) —
//! `sinkholes`: a rounded hazard "sinkhole" opens at the board centre
//! on turn 1 and grows one stacked, filled hazard layer every
//! `shrink_every_n_turns` turns (10 when the setting is absent or
//! <= 0). The setup is exactly the standard map's; Go never calls
//! `Meta().Validate` for sinkholes, so there is no size or player
//! refusal beyond the standard setup's (any size runs; up to 16
//! snakes — StandardMap's cap, not the metadata's 8).
//!
//! # The five Go quirks this port keeps
//!
//! 1. The turn the post hook keys on is `lastBoardState.Turn` — NOT
//!    `+1` (unlike every `hazards.go` map, which uses
//!    `lastBoardState.Turn + 1`). The centre first shows in frame 2
//!    (the hook runs before `turn += 1`, so it fires with
//!    `board.turn == 1`).
//! 2. Go never draws the last ring: ring `maxRings` would land at
//!    `spawn * maxRings + 1`, which the stop check (`turn >
//!    spawn * maxRings`, which runs BEFORE the schedule check) has
//!    already rejected. So Go draws offsets `1..=maxRings-1` only;
//!    the `offset <= maxRings` bound is dead code, kept as a literal
//!    port of Go's `if offset > 0 && offset <= maxRings`.
//! 3. Each growth adds the FULL filled square of side `2*offset+1`
//!    around the centre minus its four corners, on top of the
//!    earlier layers — inner cells stack one hazard entry per layer,
//!    and `damage_hazards` subtracts damage once per matching entry
//!    (food on the cell skips it), exactly Go's
//!    `DamageHazardsStandard`.
//! 4. There is no `is_on_board` clipping: Go's `AddHazard` appends
//!    off-board points, so sizes the metadata doesn't list (5x5, 8x8,
//!    19x11, …) keep their off-board hazards in the raw list forever
//!    (they never deal damage and never reach snakes — heads are
//!    always on-board).
//! 5. The hazard part draws NO RNG at all (Go's `sinkholes.go` has
//!    no `GetRand(` call and no bare `rand.` call): the hazard list
//!    is a pure function of `(W, H, shrink, turn)`. The only RNG in
//!    the post hook is StandardMap's food stream
//!    (`GetRand(lastBoardState.Turn)`).

use crate::maps::meta::{BoardSizes, TAG_HAZARD_PLACEMENT};
use crate::maps::standard::StandardMap;
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{BoardState, Point, RulesError};

/// Go's `SinkholesMap` — `sinkholes`.
pub struct SinkholesMap;

/// Go's default `spawnEveryNTurns` when `ParamShrinkEveryNTurns` is
/// absent or <= 0.
const DEFAULT_SPAWN_EVERY_N_TURNS: i32 = 10;

/// Go's `startTurn`.
const START_TURN: i32 = 1;

impl GameMap for SinkholesMap {
    fn id(&self) -> &'static str {
        "sinkholes"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Sinkholes",
            author: "Battlesnake",
            description: "Spawns a rounded sinkhole on the board that grows every N turns, \
                layering additional hazard squares over previously spawned ones.",
            version: 1,
            min_players: 1,
            max_players: 8,
            board_sizes: BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19)]),
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: literally `(StandardMap{}).SetupBoard(...)`,
    /// so the standard setup's refusals only — `TooManySnakes` above
    /// StandardMap's 16-snake `MaxPlayers`, `NoRoomForSnake` — never
    /// a size or player refusal (`Meta().Validate` is not called for
    /// sinkholes, so the metadata's 1–8 players and 7/11/19 sizes are
    /// never enforced, as in Go).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        StandardMap.setup_board(width, height, snake_ids, settings)
    }

    /// Go `PostUpdateBoard`, in Go's order: the standard food hook
    /// first (`GetRand(lastBoardState.Turn)`), then the RNG-free
    /// sinkhole growth, keyed off the PRE-increment `board.turn`
    /// (quirk 1) with the stop check before the schedule check
    /// (quirk 2).
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let turn = board.turn;
        let spawn = spawn_every_n_turns(settings);
        let rings = max_rings(board.width);
        let centre = Point::new(board.width / 2, board.height / 2);

        if turn == START_TURN {
            board.hazards.push(centre);
            return Ok(());
        }

        // Are we at max size? If so, stop trying to generate hazards.
        // (`saturating_mul`: a huge shrink can't overflow in debug
        // builds, and saturation cannot change any reachable answer —
        // the product is either small or astronomically past `turn`.)
        if turn > spawn.saturating_mul(rings) {
            return Ok(());
        }

        // Is this a turn to grow the sinkhole? Plain truncated `%`,
        // exactly Go's: turn 0 gives `-1 % spawn != 0` and returns
        // (and when `spawn == 1`, the `offset > 0` guard below catches
        // turn 0's `offset == -1` — same as Go's `math.Floor`).
        if (turn - START_TURN) % spawn != 0 {
            return Ok(());
        }

        let offset = (turn - START_TURN) / spawn;
        // The `offset <= rings` bound is dead code in Go (quirk 2) —
        // kept as a literal port.
        if offset > 0 && offset <= rings {
            board.hazards.extend(sinkhole_layer(centre, offset));
        }
        Ok(())
    }
}

/// Go's `spawnEveryNTurns` selection: the shrink setting when it is
/// positive (the CLI always passes `--shrinkEveryNTurns`, default
/// 25), else Go's default 10 — `settings.Int(ParamShrinkEveryNTurns,
/// 0) > 0` with the default 10 as the fallback.
fn spawn_every_n_turns(settings: &MapSettings) -> i32 {
    if settings.shrink_every_n_turns > 0 {
        settings.shrink_every_n_turns
    } else {
        DEFAULT_SPAWN_EVERY_N_TURNS
    }
}

/// Go's `maxRings`, keyed on the board WIDTH only (never the height):
/// 3 when `width == 7`, 7 when `width == 19`, else 5.
fn max_rings(width: i32) -> i32 {
    if width == 7 {
        3
    } else if width == 19 {
        7
    } else {
        5
    }
}

/// The points one growth step at `offset` pushes: every `(x, y)` in
/// the filled square `[cx-offset, cx+offset] x [cy-offset,
/// cy+offset]` except its four corners, x outer / y inner (Go's loop
/// order). Layer `k` adds `(2k+1)^2 - 4` points. No board clipping
/// (quirk 4).
fn sinkhole_layer(centre: Point, offset: i32) -> Vec<Point> {
    let mut layer = Vec::with_capacity(((2 * offset + 1) * (2 * offset + 1) - 4).max(0) as usize);
    for x in centre.x - offset..=centre.x + offset {
        for y in centre.y - offset..=centre.y + offset {
            let is_corner = (x == centre.x - offset || x == centre.x + offset)
                && (y == centre.y - offset || y == centre.y + offset);
            if !is_corner {
                layer.push(Point::new(x, y));
            }
        }
    }
    layer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::standard::damage_hazards;
    use crate::types::{EliminationCause, Snake, StandardSettings};

    /// The Go-test settings shape: every food/hazard param 0 and the
    /// shrink 0 — Go's empty `rules.Settings{}` (each `settings.Int`
    /// call returns its default 0, so the cadence is 10).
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

    /// Food off (chance 0, minimum 0) with the given shrink and rand —
    /// only hazards can change, so rand modes are interchangeable.
    fn hazard_settings(rand: MapRand, shrink: i32) -> MapSettings {
        MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 0,
            },
            shrink_every_n_turns: shrink,
            rand,
        }
    }

    /// A hooks-only progression (the shape of Go's own maps tests):
    /// `post_update_board` at every turn `0..=turns`, with the turn
    /// set by hand before each call. Returns the final board.
    fn hooks_only(width: i32, height: i32, shrink: i32, turns: i32) -> BoardState {
        let settings = hazard_settings(MapRand::Min, shrink);
        let mut board = BoardState {
            turn: 0,
            width,
            height,
            food: vec![],
            snakes: vec![],
            hazards: vec![],
        };
        for turn in 0..=turns {
            board.turn = turn;
            SinkholesMap
                .post_update_board(&mut board, &settings)
                .expect("post hook runs");
        }
        board
    }

    fn hazard_pairs(board: &BoardState) -> Vec<(i32, i32)> {
        board.hazards.iter().map(|p| (p.x, p.y)).collect()
    }

    fn centre_count(board: &BoardState, point: (i32, i32)) -> usize {
        board.hazards.iter().filter(|p| (p.x, p.y) == point).count()
    }

    /// A hand-built snake at `head` with the given health and a 3-long
    /// vertical body below the head.
    fn snake_at(id: &str, head: (i32, i32), health: i32) -> Snake {
        Snake {
            id: id.to_string(),
            body: vec![
                Point::new(head.0, head.1),
                Point::new(head.0, head.1 - 1),
                Point::new(head.0, head.1 - 2),
            ],
            health,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        }
    }

    /// Port of Go's `TestSinkholesMap`, as written (rand: `MapRand::Min`
    /// — irrelevant, food is off): the empty-settings cadence 10 over
    /// 100 turns leaves exactly Go's hazard counts and centre
    /// multiplicities per size. (Go runs `SetupBoard` with zero snakes
    /// and expects `NoError`; the hazards stay empty at setup.)
    #[test]
    fn sinkholes_map_matches_go_test() {
        let tests = [(7, 27, 3), (11, 149, 5), (19, 431, 7)];

        for (size, expected_hazards, expected_centre) in tests {
            let settings = go_test_settings();
            let mut board = SinkholesMap
                .setup_board(size, size, &[], &settings)
                .unwrap_or_else(|e| panic!("{size}x{size} setup: {e}"));
            assert!(
                board.hazards.is_empty(),
                "{size}x{size}: setup must lay no hazards"
            );

            for turn in 0..100 {
                board.turn = turn;
                SinkholesMap
                    .post_update_board(&mut board, &settings)
                    .unwrap();
            }
            assert!(
                !board.hazards.is_empty(),
                "{size}x{size}: hazards must be non-empty"
            );
            assert_eq!(
                board.hazards.len(),
                expected_hazards,
                "{size}x{size}: total hazard count"
            );

            let centre = (size / 2, size / 2);
            assert_eq!(
                centre_count(&board, centre),
                expected_centre,
                "{size}x{size}: centre multiplicity"
            );
        }
    }

    /// Go's `spawnEveryNTurns` selection: the shrink when positive,
    /// else 10 — and behaviourally, the cadence the hook uses.
    #[test]
    fn cadence_uses_shrink_when_positive_else_ten() {
        for (shrink, expected) in [(25, 25), (3, 3), (1, 1), (0, 10), (-5, 10)] {
            assert_eq!(
                spawn_every_n_turns(&hazard_settings(MapRand::Min, shrink)),
                expected,
                "shrink {shrink}"
            );
        }

        // Behavioural: shrink 25 — one hazard (the centre) through the
        // call at turn 25, six after the call at turn 26 (the first
        // ring).
        let board = hooks_only(11, 11, 25, 26);
        assert_eq!(
            board.hazards.len(),
            6,
            "shrink 25 after the turn-26 call: centre + first ring"
        );
        let board = hooks_only(11, 11, 25, 25);
        assert_eq!(
            board.hazards.len(),
            1,
            "shrink 25 through the turn-25 call: the centre only"
        );

        // Behavioural: shrink 0 (the <= 0 path) — cadence 10, so the
        // first ring lands at the turn-11 call.
        let board = hooks_only(11, 11, 0, 11);
        assert_eq!(
            board.hazards.len(),
            6,
            "shrink 0 after the turn-11 call: cadence 10"
        );
        let board = hooks_only(11, 11, 0, 10);
        assert_eq!(
            board.hazards.len(),
            1,
            "shrink 0 through the turn-10 call: the centre only"
        );
    }

    /// Go's `maxRings`, keyed on the WIDTH only — and behaviourally,
    /// a tall board gets width-keyed rings while a wide one gets them
    /// from its width.
    #[test]
    fn max_rings_is_keyed_on_width_only() {
        assert_eq!(max_rings(7), 3);
        assert_eq!(max_rings(19), 7);
        for width in [5, 8, 9, 11, 13, 25] {
            assert_eq!(max_rings(width), 5, "width {width}");
        }

        // Behavioural: 19x11 (width 19) draws 6 layers = 431 raw
        // hazards; 11x19 (width 11) draws 4 layers = 149.
        let board = hooks_only(19, 11, 1, 12);
        assert_eq!(
            board.hazards.len(),
            431,
            "19x11: 7 rings' worth, last skipped"
        );
        let board = hooks_only(11, 19, 1, 12);
        assert_eq!(
            board.hazards.len(),
            149,
            "11x19: 5 rings' worth, last skipped"
        );
    }

    /// One layer is the filled square minus its four corners, in Go's
    /// loop order (x outer, y inner).
    #[test]
    fn layer_is_filled_square_minus_corners_in_go_order() {
        let layer: Vec<(i32, i32)> = sinkhole_layer(Point::new(5, 5), 1)
            .iter()
            .map(|p| (p.x, p.y))
            .collect();
        assert_eq!(layer, vec![(4, 5), (5, 4), (5, 5), (5, 6), (6, 5)]);

        for offset in 1..=6 {
            let centre = Point::new(50, 50);
            let layer = sinkhole_layer(centre, offset);
            assert_eq!(
                layer.len(),
                ((2 * offset + 1) * (2 * offset + 1) - 4) as usize,
                "offset {offset}: the layer size"
            );
            let corners = [
                (centre.x - offset, centre.y - offset),
                (centre.x + offset, centre.y - offset),
                (centre.x - offset, centre.y + offset),
                (centre.x + offset, centre.y + offset),
            ];
            for p in &layer {
                assert!(
                    !corners.contains(&(p.x, p.y)),
                    "offset {offset}: {p:?} is a corner"
                );
            }
        }
    }

    /// The stop check (`turn > spawn * maxRings`) runs BEFORE the
    /// schedule check, so the last ring (which would land at
    /// `spawn * maxRings + 1`) is never drawn: the hook at turn
    /// `spawn * maxRings + 1` leaves the hazard list unchanged, while
    /// the turn before it (the last growth turn) adds a layer.
    #[test]
    fn last_ring_is_never_drawn() {
        for (width, max_rings_value) in [(7, 3), (11, 5), (19, 7)] {
            let shrink = 3;
            let before = hooks_only(width, width, shrink, shrink * max_rings_value);
            let at_stop = hooks_only(width, width, shrink, shrink * max_rings_value + 1);
            assert_eq!(
                hazard_pairs(&at_stop),
                hazard_pairs(&before),
                "{width}x{width}: the ring-{} turn must add nothing",
                max_rings_value
            );

            // The last growth turn (offset maxRings - 1) DOES add a
            // layer — the max+1 case is the stop, not the growth.
            let previous = hooks_only(width, width, shrink, shrink * (max_rings_value - 1));
            assert!(
                before.hazards.len() > previous.hazards.len(),
                "{width}x{width}: the last growth turn must add a layer"
            );
        }
    }

    /// Turn 0 adds nothing (the modulo of -1 never matches); turn 1
    /// adds exactly the centre, with integer division placing it on
    /// even and odd non-square boards.
    #[test]
    fn turn_zero_adds_nothing_and_turn_one_adds_only_the_centre() {
        for (width, height, centre) in [
            (11, 11, (5, 5)),
            (19, 11, (9, 5)),
            (8, 8, (4, 4)),
            (5, 5, (2, 2)),
        ] {
            let board = hooks_only(width, height, 25, 0);
            assert!(
                board.hazards.is_empty(),
                "{width}x{height}: turn 0 must add nothing"
            );
            let board = hooks_only(width, height, 25, 1);
            assert_eq!(
                hazard_pairs(&board),
                vec![centre],
                "{width}x{height}: turn 1 adds exactly the centre"
            );
        }
    }

    /// No `is_on_board` clipping: off-board points stay in the raw
    /// hazard list forever.
    #[test]
    fn layers_are_not_clipped_to_the_board() {
        let board = hooks_only(5, 5, 1, 5);
        assert!(
            board.hazards.contains(&Point::new(-2, -1)),
            "5x5: the offset-4 layer must include (-2,-1)"
        );
        let board = hooks_only(8, 8, 1, 5);
        assert!(
            board.hazards.contains(&Point::new(8, 4)),
            "8x8: the offset-4 layer must include (8,4)"
        );
        let board = hooks_only(19, 11, 1, 7);
        assert!(
            board.hazards.contains(&Point::new(9, -1)),
            "19x11: the offset-6 layer must include (9,-1)"
        );
        assert!(
            board.hazards.contains(&Point::new(9, 11)),
            "19x11: the offset-6 layer must include (9,11)"
        );
    }

    /// The hazard part draws no RNG: under Min, Max, Seeded(7) and
    /// Seeded(42) the hazard lists are identical (order included) —
    /// a pure function of `(W, H, shrink, turn)`.
    #[test]
    fn hazards_draw_no_rng() {
        let mut lists = Vec::new();
        for rand in [
            MapRand::Min,
            MapRand::Max,
            MapRand::Seeded(7),
            MapRand::Seeded(42),
        ] {
            let settings = hazard_settings(rand, 3);
            let mut board = BoardState {
                turn: 0,
                width: 11,
                height: 11,
                food: vec![],
                snakes: vec![],
                hazards: vec![],
            };
            for turn in 0..=60 {
                board.turn = turn;
                SinkholesMap
                    .post_update_board(&mut board, &settings)
                    .unwrap();
            }
            lists.push(hazard_pairs(&board));
        }
        for list in &lists[1..] {
            assert_eq!(
                list, &lists[0],
                "the hazard list must not depend on the rand"
            );
        }
    }

    /// The standard food hook runs FIRST, from the same
    /// `rand_for(turn)` stream as `StandardMap` — the sinkhole part
    /// never disturbs it (rand: Max, exact; `Seeded(9)` as an
    /// invariant).
    #[test]
    fn post_hook_places_standard_food_first() {
        for rand in [MapRand::Max, MapRand::Seeded(9)] {
            let settings = MapSettings {
                standard: StandardSettings {
                    food_spawn_chance: 15,
                    minimum_food: 1,
                    hazard_damage_per_turn: 14,
                },
                shrink_every_n_turns: 3,
                rand,
            };
            let ids = vec!["s0".to_string(), "s1".to_string()];
            let base = StandardMap.setup_board(11, 11, &ids, &settings).unwrap();

            // A growth turn (turn 4 = 1 + 3): the sinkhole board gains
            // the offset-1 layer on top of the standard board's state.
            let mut sinkhole = base.clone();
            let mut standard = base.clone();
            sinkhole.turn = 4;
            standard.turn = 4;
            SinkholesMap
                .post_update_board(&mut sinkhole, &settings)
                .unwrap();
            StandardMap
                .post_update_board(&mut standard, &settings)
                .unwrap();

            assert_eq!(
                sinkhole.food, standard.food,
                "{rand:?}: the food must be the standard hook's (same stream)"
            );
            let layer = sinkhole_layer(Point::new(5, 5), 1);
            let mut expected = standard.hazards.clone();
            expected.extend(layer);
            assert_eq!(
                sinkhole.hazards, expected,
                "{rand:?}: hazards = the standard board's plus the layer"
            );
        }
    }

    /// Stacked entries multiply damage through the SHARED
    /// `damage_hazards` stage (no new damage path): a snake standing
    /// on the centre after 4 layers takes 4x damage; food on the cell
    /// skips every stacked hit that turn, as in Go.
    #[test]
    fn stacked_layers_multiply_damage() {
        let settings = StandardSettings {
            food_spawn_chance: 0,
            minimum_food: 0,
            hazard_damage_per_turn: 14,
        };

        // Grow hooks-only with shrink 1 through turn 4: the centre
        // plus offsets 1, 2, 3 = 4 stacked entries at (5,5).
        let mut board = hooks_only(11, 11, 1, 4);
        assert_eq!(centre_count(&board, (5, 5)), 4, "4 stacked centre entries");
        board.snakes.push(snake_at("s0", (5, 5), 100));
        damage_hazards(&mut board, &settings);
        assert_eq!(
            board.snakes[0].health,
            100 - 4 * 14,
            "4 stacked entries deal 4x damage"
        );

        // Control: food on the cell skips every stacked hit.
        let mut board = hooks_only(11, 11, 1, 4);
        board.food.push(Point::new(5, 5));
        board.snakes.push(snake_at("s0", (5, 5), 100));
        damage_hazards(&mut board, &settings);
        assert_eq!(
            board.snakes[0].health, 100,
            "food on the stacked cell skips all damage"
        );
    }

    /// The setup is literally the standard setup: equal boards under
    /// Min and Max (including 12 > the metadata's 8 — Go uses
    /// StandardMap's 16 cap), and the same `Err` at 17 snakes.
    #[test]
    fn setup_is_standard_setup() {
        for rand in [MapRand::Min, MapRand::Max] {
            let settings = hazard_settings(rand, 25);
            for (width, count) in [(11, 2usize), (19, 12usize)] {
                let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
                let sinkhole = SinkholesMap
                    .setup_board(width, width, &ids, &settings)
                    .unwrap();
                let standard = StandardMap
                    .setup_board(width, width, &ids, &settings)
                    .unwrap();
                assert_eq!(
                    sinkhole.snakes, standard.snakes,
                    "{width}x{width} {count} snakes {rand:?}"
                );
                assert_eq!(
                    sinkhole.food, standard.food,
                    "{width}x{width} {count} snakes {rand:?}"
                );
                assert_eq!(
                    sinkhole.hazards, standard.hazards,
                    "{width}x{width} {count} snakes {rand:?}"
                );
            }

            // 17 snakes: the standard setup's `TooManySnakes`, equal
            // on both sides (never the metadata's players text).
            let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
            let sinkhole_err = SinkholesMap
                .setup_board(11, 11, &ids, &settings)
                .unwrap_err();
            let standard_err = StandardMap
                .setup_board(11, 11, &ids, &settings)
                .unwrap_err();
            assert_eq!(sinkhole_err, standard_err, "{rand:?}: the error variant");
            assert_eq!(
                sinkhole_err.to_string(),
                standard_err.to_string(),
                "{rand:?}: the error text"
            );
        }
    }

    /// Every metadata field, verbatim from Go.
    #[test]
    fn meta_matches_go() {
        let meta = SinkholesMap.meta();
        assert_eq!(meta.name, "Sinkholes");
        assert_eq!(meta.author, "Battlesnake");
        assert_eq!(
            meta.description,
            "Spawns a rounded sinkhole on the board that grows every N turns, layering \
             additional hazard squares over previously spawned ones."
        );
        assert_eq!(meta.version, 1);
        assert_eq!(meta.min_players, 1);
        assert_eq!(meta.max_players, 8);
        assert_eq!(
            meta.board_sizes,
            BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19)])
        );
        assert_eq!(meta.tags, &[TAG_HAZARD_PLACEMENT]);
        assert_eq!(
            meta.board_sizes.display_list(),
            ["7x7".to_string(), "11x11".to_string(), "19x19".to_string()]
        );
    }
}
