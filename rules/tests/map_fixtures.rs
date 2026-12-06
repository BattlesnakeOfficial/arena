//! Map-layer fixture tests: the Rust driver vs Go's boards (DEV-2147).
//!
//! The driver runs the map hooks in Go's per-turn order (map pre-update
//! → ruleset stages → map post-update → `turn += 1`) and its frames are
//! compared against the checked-in fixtures produced by
//! `testdata/go-fixtures/` (a Go program pinned to
//! `BattlesnakeOfficial/rules` @ 87e094e). Min/Max fixtures are comparable
//! in Rust; seed fixtures are rejected loudly (Go `math/rand` is not
//! reproducible here).
//!
//! The driver holds NO RNG of its own — the map derives per-call RNGs
//! from `MapSettings.rand` (`MapRand::rand_for(turn)`), Go's
//! `settings.GetRand(turn)` model.
//!
//! This is an integration test (not `#[cfg(test)]`) because the
//! driver-vs-engine consistency test calls `engine_core`: the cyclic
//! dev-dependency only type-checks from an integration test (a unit
//! test under `src/` would fail E0308 — two copies of `rules`).

use rules::maps::{BoardSizes, GameMap, MapMeta, MapRand, MapSettings};
use rules::types::{BoardState, Direction, Point, RulesError, SnakeMove, StandardSettings};
use rules::{solo, standard};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

// ---------------------------------------------------------------------------
// Fixture JSON types
// ---------------------------------------------------------------------------

/// Strict local point: do NOT reuse `rules::Point` for parsing (it
/// derives Deserialize without strictness; tightening its serde
/// attributes would change every other consumer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct PointJson {
    x: i32,
    y: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SnakeJson {
    id: String,
    body: Vec<PointJson>,
    health: i32,
    eliminated_cause: String,
    eliminated_by: String,
    eliminated_on_turn: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveJson {
    id: String,
    #[serde(rename = "move")]
    move_: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameJson {
    turn: i32,
    moves: Vec<MoveJson>,
    food: Vec<PointJson>,
    hazards: Vec<PointJson>,
    snakes: Vec<SnakeJson>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SettingsJson {
    food_spawn_chance: i32,
    minimum_food: i32,
    hazard_damage_per_turn: i32,
    shrink_every_n_turns: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FixtureJson {
    map: String,
    width: i32,
    height: i32,
    snakes: Vec<String>,
    rand: String,
    turns: i32,
    settings: SettingsJson,
    /// The generator's `-hooksOnly` mode: setup, then the hooks loop
    /// (pre → post → turn += 1, no ruleset, no moves, no game-over
    /// check) — a progression no surviving game reaches. Both fields
    /// are `omitempty` on the Go side, so game fixtures deserialize
    /// unchanged.
    #[serde(default, rename = "hooksOnly")]
    hooks_only: bool,
    /// The generator's `-recordTurns` list: the turns recorded besides
    /// frame 0 and the final frame (non-empty implies `hooks_only`).
    #[serde(default, rename = "recordTurns")]
    record_turns: Vec<i32>,
    /// The generator's `-clearFood` flag (DEV-2800): the hooks-only
    /// loop empties the food before each turn's hooks — how the
    /// solo_maze level-up traces force a level-up every turn
    /// (no CYCLE-walking snake ever eats under `MaxRand`, so no game
    /// can capture the progression). `omitempty` on the Go side, so
    /// every older fixture deserializes as `false`.
    #[serde(default, rename = "clearFood")]
    clear_food: bool,
    /// The generator's `-gametype` flag (DEV-2814): the Go game type
    /// the fixture ran under. Empty in every pre-DEV-2814 fixture
    /// (omitempty on the Go side), so `standard` is the default and
    /// older fixtures parse unchanged.
    #[serde(default = "default_game_type", rename = "gameType")]
    game_type: String,
    frames: Vec<FrameJson>,
    stopped: String,
}

fn default_game_type() -> String {
    "standard".into()
}

// ---------------------------------------------------------------------------
// The driver: Go's createNextBoardState order, CLI-shaped stop
// ---------------------------------------------------------------------------

const CYCLE: [Direction; 4] = [
    Direction::Up,
    Direction::Right,
    Direction::Down,
    Direction::Left,
];

/// The scripted move for turn `t` (0-based, pre-increment) and snake
/// index `i` (in snake-ID order): `CYCLE[(t + i) % 4]`, issued only for
/// alive snakes.
fn cycle_moves(board: &BoardState) -> Vec<SnakeMove> {
    board
        .snakes
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.eliminated_cause.is_eliminated())
        .map(|(i, s)| SnakeMove {
            id: s.id.clone(),
            direction: CYCLE[(board.turn + i as i32) as usize % 4],
        })
        .collect()
}

/// The mode-aware fixture move script (DEV-2814): CYCLE for
/// standard/solo/royale, the greedy self-avoiding walk for the
/// constrictor/wrapped family. Mirrored byte-identically in the Go
/// generator (`rules/testdata/go-fixtures/main.go::computeMoves`) —
/// CYCLE is an infinite tail-chase under standard/solo/royale but
/// suicide under the constrictor family (the 4th move re-enters the
/// start square at turn ~4), and its 2x2 box never touches a board
/// edge, so no wrapped fixture could show an edge crossing.
fn scripted_moves(board: &BoardState, mode: engine_core::GameMode) -> Vec<SnakeMove> {
    match mode {
        engine_core::GameMode::Constrictor
        | engine_core::GameMode::WrappedConstrictor
        | engine_core::GameMode::Wrapped => walk_moves(board, mode),
        engine_core::GameMode::Standard
        | engine_core::GameMode::Solo
        | engine_core::GameMode::Royale
        | engine_core::GameMode::SnailMode => cycle_moves(board),
    }
}

/// The greedy self-avoiding walk (the constrictor/wrapped family's
/// move script). INPUT: the board AFTER the map's pre hook (the
/// runner computes it there, Go's CLI order; no registered map's pre
/// hook touches snakes, so the walk's inputs are the same either way —
/// pinned so a future map cannot silently fork the two sides). Each
/// alive snake (board order) keeps the direction of its last move
/// (right for a stacked start: no direction yet) and takes the first
/// clockwise candidate whose cell is unoccupied; under the wrapped
/// family the candidate wraps at the edges, under constrictor
/// off-board candidates are skipped. `occupied` is the set of every
/// body cell of every ALIVE snake (tails included; eliminated snakes
/// excluded — both engines' collision stages skip them). A boxed-in
/// snake keeps its current direction and dies this turn. Each move is
/// a pure function of the pre-move board, so the move vector's order
/// cannot change its content.
fn walk_moves(board: &BoardState, mode: engine_core::GameMode) -> Vec<SnakeMove> {
    let wraps = matches!(
        mode,
        engine_core::GameMode::Wrapped | engine_core::GameMode::WrappedConstrictor
    );
    let (w, h) = (board.width, board.height);

    let mut occupied: std::collections::HashSet<(i32, i32)> = std::collections::HashSet::new();
    for s in &board.snakes {
        if s.eliminated_cause.is_eliminated() {
            continue;
        }
        for p in &s.body {
            occupied.insert((p.x, p.y));
        }
    }

    let mut moves = Vec::new();
    for s in &board.snakes {
        if s.eliminated_cause.is_eliminated() {
            continue;
        }
        let cur = if s.body.len() < 2 || s.body[1] == s.body[0] {
            Direction::Right
        } else {
            unit_dir(
                s.body[0].x - s.body[1].x,
                s.body[0].y - s.body[1].y,
                w,
                h,
                &s.id,
            )
        };
        let mut placed = false;
        for k in 0..4 {
            let d = rotate_cw(cur, k);
            let (dx, dy) = d.to_delta();
            let mut nx = s.body[0].x + dx;
            let mut ny = s.body[0].y + dy;
            if wraps {
                nx = wrap_int(nx, 0, w - 1);
                ny = wrap_int(ny, 0, h - 1);
            } else if nx < 0 || nx >= w || ny < 0 || ny >= h {
                continue;
            }
            if !occupied.contains(&(nx, ny)) {
                moves.push(SnakeMove {
                    id: s.id.clone(),
                    direction: d,
                });
                placed = true;
                break;
            }
        }
        if !placed {
            // Boxed in: keep the current direction; the snake dies.
            moves.push(SnakeMove {
                id: s.id.clone(),
                direction: cur,
            });
        }
    }
    moves
}

/// Go's `wrap()`: < min → max, > max → min.
fn wrap_int(value: i32, min: i32, max: i32) -> i32 {
    if value < min {
        max
    } else if value > max {
        min
    } else {
        value
    }
}

/// The cw rotation order: up→right→down→left→up (k=0 is `cur` itself).
const CW_ORDER: [Direction; 4] = [
    Direction::Up,
    Direction::Right,
    Direction::Down,
    Direction::Left,
];

fn rotate_cw(cur: Direction, k: usize) -> Direction {
    let i = CW_ORDER
        .iter()
        .position(|&d| d == cur)
        .expect("a direction is in CW_ORDER");
    CW_ORDER[(i + k) % 4]
}

/// The direction of a snake's last move from its head-minus-neck
/// delta: plain one-step cases first, then the wrap-seam cases (Go's
/// own `getDefaultMove` zero-axis anchors). Anything else is a loud
/// error — a real neck is exactly one step from the head, plain or
/// across a seam.
fn unit_dir(dx: i32, dy: i32, w: i32, h: i32, snake: &str) -> Direction {
    match (dx, dy) {
        (0, 1) => Direction::Up,
        (0, -1) => Direction::Down,
        (1, 0) => Direction::Right,
        (-1, 0) => Direction::Left,
        (dx, 0) if dx == w - 1 => Direction::Left,
        (dx, 0) if dx == -(w - 1) => Direction::Right,
        (0, dy) if dy == h - 1 => Direction::Down,
        (0, dy) if dy == -(h - 1) => Direction::Up,
        _ => panic!(
            "walk: snake {snake} neck delta ({dx},{dy}) is not a one-step or seam move \
             (board {w}x{h})"
        ),
    }
}

/// One recorded driver turn: the board after the turn plus the moves
/// issued to produce it. Frame 0 (the `setup_board` output) records no
/// moves, matching Go's generator.
struct DriverFrame {
    board: BoardState,
    moves: Vec<SnakeMove>,
}

/// Run a map for `turns` turns in Go's per-turn order, recording the
/// board after every turn. Frame 0 is the `setup_board` output (Go's
/// init `ruleset.Execute(board, nil)` is a no-op for every standard
/// stage at turn 0 with no moves, so no Rust equivalent is needed).
///
/// Per turn: game-over check first (breaks with `"game_over"`), then
/// the scripted moves, `pre_update_board`, the standard stages
/// individually, `post_update_board`, `turn += 1`, record. Returns the
/// frames (each carrying the moves issued to produce it) and the stop
/// reason (`"turn_limit"` when the loop exhausts `turns`).
fn run_map_driver(
    map: &'static dyn GameMap,
    width: i32,
    height: i32,
    snake_ids: &[String],
    settings: &MapSettings,
    turns: i32,
) -> Result<(Vec<DriverFrame>, &'static str), String> {
    let mut board = map
        .setup_board(width, height, snake_ids, settings)
        .map_err(|e| format!("setup_board: {e}"))?;

    let mut frames = vec![DriverFrame {
        board: board.clone(),
        moves: vec![],
    }];
    let mut stopped = "turn_limit";
    while board.turn < turns {
        let game_over = if snake_ids.len() < 2 {
            solo::is_game_over(&board)
        } else {
            standard::is_game_over(&board)
        };
        if game_over {
            stopped = "game_over";
            break;
        }

        let moves = cycle_moves(&board);
        map.pre_update_board(&mut board, settings)
            .map_err(|e| format!("pre_update_board: {e}"))?;
        standard::move_snakes(&mut board, &moves).map_err(|e| format!("move_snakes: {e}"))?;
        standard::reduce_snake_health(&mut board);
        standard::damage_hazards(&mut board, &settings.standard);
        standard::feed_snakes(&mut board);
        standard::eliminate_snakes(&mut board).map_err(|e| format!("eliminate_snakes: {e}"))?;
        map.post_update_board(&mut board, settings)
            .map_err(|e| format!("post_update_board: {e}"))?;
        board.turn += 1;
        frames.push(DriverFrame {
            board: board.clone(),
            moves,
        });
    }
    Ok((frames, stopped))
}

/// Hooks-only progression — the generator's `-hooksOnly` loop and the
/// shape of Go's own maps tests (see `TestDirectionalExpandingBoxMap`):
/// setup, then `pre_update_board` → `post_update_board` → `turn += 1`
/// every turn, with no ruleset stages, no moves and no game-over check
/// (a board-filling progression no surviving game reaches). Records the
/// board after every turn; the comparator selects the recorded subset.
/// The stop reason is always `"turn_limit"` — the loop can't stop any
/// other way.
fn run_map_hooks_only(
    map: &'static dyn GameMap,
    width: i32,
    height: i32,
    snake_ids: &[String],
    settings: &MapSettings,
    turns: i32,
    clear_food: bool,
) -> Result<(Vec<BoardState>, &'static str), String> {
    let mut board = map
        .setup_board(width, height, snake_ids, settings)
        .map_err(|e| format!("setup_board: {e}"))?;

    let mut boards = vec![board.clone()];
    while board.turn < turns {
        // The generator's `-clearFood` mode: empty the food before each
        // turn's hooks (the solo_maze level-up traces — a level-up
        // every turn).
        if clear_food {
            board.food.clear();
        }
        map.pre_update_board(&mut board, settings)
            .map_err(|e| format!("pre_update_board: {e}"))?;
        map.post_update_board(&mut board, settings)
            .map_err(|e| format!("post_update_board: {e}"))?;
        board.turn += 1;
        boards.push(board.clone());
    }
    Ok((boards, "turn_limit"))
}

/// The engine mode a fixture's `gameType` runs (Go's six names;
/// anything else is a generator bug — panic, test code).
fn fixture_mode(game_type: &str) -> engine_core::GameMode {
    match game_type {
        "standard" => engine_core::GameMode::Standard,
        "solo" => engine_core::GameMode::Solo,
        "royale" => engine_core::GameMode::Royale,
        "constrictor" => engine_core::GameMode::Constrictor,
        "wrapped" => engine_core::GameMode::Wrapped,
        "wrapped_constrictor" => engine_core::GameMode::WrappedConstrictor,
        other => panic!("fixture gameType {other:?} is not a Go game type"),
    }
}

/// Drive an `engine_core` map game (built by `create_map_game` — the
/// CLI's `-m` path, DEV-2814's game-type route) with the mode-aware
/// fixture move script. Mirrors the Go generator's loop: the
/// game-over check (`stop_reason`, the CLI's own stop shape) first,
/// then the map's pre hook, then the moves (from the pre-updated
/// board — Go's CLI order), then `advance_map_turn` (the game type's
/// engine stages, the map's post hook, the increment). One snake gets
/// the CLI's `AllSnakesDead` override so `stop_reason` matches the
/// generator's `GameOverSolo` check. Returns the frames (the boards
/// after every turn, frame 0 the setup output) and the stop reason
/// (`"game_over"` | `"turn_limit"`).
fn run_engine_map_game(
    map: &'static dyn GameMap,
    mode: engine_core::GameMode,
    width: i32,
    height: i32,
    snake_ids: &[String],
    settings: &MapSettings,
    turns: i32,
) -> Result<(Vec<BoardState>, &'static str), String> {
    let snakes: Vec<engine_core::InitialSnake> = snake_ids
        .iter()
        .map(|id| engine_core::InitialSnake {
            id: id.clone(),
            name: id.clone(),
        })
        .collect();
    let mut game = engine_core::create_map_game(
        uuid::Uuid::from_u128(1),
        width,
        height,
        mode,
        map,
        settings,
        &snakes,
    )
    .map_err(|e| format!("create_map_game: {e:#}"))?;
    if snake_ids.len() < 2 {
        game.meta.game_over_rule = engine_core::GameOverRule::AllSnakesDead;
    }

    let mut frames = vec![game.board.clone()];
    // The generator's stop order: the turn cap first (its `for` condition
    // runs before the game-over check), then the game over — a board
    // that becomes over exactly at the cap records `"turn_limit"`
    // (the wrapped-sinkholes fixture: s1 dies on the final turn).
    // `stop_reason` checks game-over first, so it is consulted only
    // below the cap, where TurnCap cannot fire.
    let mut stopped = "turn_limit";
    while game.board.turn < turns {
        if engine_core::stop_reason(&game, Some(turns)).is_some() {
            stopped = "game_over";
            break;
        }
        engine_core::pre_update_map_turn(&mut game, map, settings)
            .map_err(|e| format!("pre_update_map_turn: {e:#}"))?;
        let moves: Vec<(String, Direction)> = scripted_moves(&game.board, mode)
            .into_iter()
            .map(|m| (m.id, m.direction))
            .collect();
        engine_core::advance_map_turn(&mut game, &moves, map, settings)
            .map_err(|e| format!("advance_map_turn: {e:#}"))?;
        frames.push(game.board.clone());
    }
    Ok((frames, stopped))
}

// ---------------------------------------------------------------------------
// The comparator: field-keyed mismatches
// ---------------------------------------------------------------------------

/// How a fixture's `food` array compares: in exact order, or as a
/// multiset. Go's `maps.PlaceFoodFixed` iterates `editor.SnakeBodies()`,
/// a Go map keyed by snake ID, so the rivers/islands maps' *initial*
/// food order is randomized on every Go run (observed: 50 SetupBoard
/// calls gave 2 distinct orders on medium/2 snakes, 50 on lg/12) — the
/// multiset is stable, and later frames inherit the order. Every other
/// map's food order is deterministic.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FoodOrder {
    Exact,
    Multiset,
}

fn food_order(map_id: &str) -> FoodOrder {
    match map_id {
        // Go's `maps.PlaceFoodFixed` iterates `editor.SnakeBodies()`, a
        // Go map keyed by snake ID, so all five family maps' initial
        // food order is randomized on every Go run — the multiset is
        // stable, and later frames inherit the order.
        "hz_rivers_bridges"
        | "hz_rivers_bridges_lg"
        | "hz_rivers_bridges_xl"
        | "hz_islands_bridges"
        | "hz_islands_bridges_lg" => FoodOrder::Multiset,
        _ => FoodOrder::Exact,
    }
}

/// How a fixture's hazards are compared (DEV-2795). `Multiset` = the
/// default rule (sorted multiset every frame — Go's hazard order is
/// nondeterministic for snail, which decays by iterating a Go map).
/// `Ordered` = exact order on every frame. `OrderedThroughThenInvariants`
/// = exact order for frames with `turn <= through_turn`, then removal
/// invariants instead (healing_pools: Go removes pools with its
/// unseeded global `math/rand`, which no Rust stream can match — see
/// [`healing_pool_invariants`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum HazardCheck {
    Multiset,
    Ordered,
    OrderedThroughThenInvariants { through_turn: i32 },
}

fn hazard_check(fixture: &FixtureJson) -> HazardCheck {
    match fixture.map.as_str() {
        // DEV-2148: castle_wall's hazard list is static and laid in
        // Go's listed order (the wire order of board.hazards),
        // duplicates included — exact order on every frame.
        "hz_castle_wall" | "hz_castle_wall_lg" | "hz_castle_wall_xl" => HazardCheck::Ordered,
        // DEV-2800: solo_maze lays its hazards in a fixed order (the
        // bit row, then the de-duplicated maze, then the outer walls)
        // with no Go map iteration anywhere on the output path —
        // exact order on every frame.
        "solo_maze" => HazardCheck::Ordered,
        // DEV-2799: arcade_maze's hazards are a static list in Go's
        // order (y descending, then x ascending) with no Go map
        // iteration anywhere — exact order on every frame.
        "arcade_maze" => HazardCheck::Ordered,
        "healing_pools" => {
            // 7x7 lays one pool, so Go's `Intn(1)` is 0 on both sides —
            // exact on every frame. The multi-pool sizes are exact
            // only through the first removal (Go's unseeded global
            // `math/rand` picks the pool past it).
            if fixture.frames[0].hazards.len() <= 1 {
                HazardCheck::Ordered
            } else {
                HazardCheck::OrderedThroughThenInvariants {
                    through_turn: fixture.settings.shrink_every_n_turns,
                }
            }
        }
        _ => HazardCheck::Multiset,
    }
}

/// Compare one driver frame against one fixture frame, returning the
/// mismatches (empty = equal). Food compares per the map's
/// [`FoodOrder`] (rivers/islands: multiset); snakes and the issued moves
/// compare exactly; hazards compare per the map's [`HazardCheck`] —
/// multiset by default, exact order for healing_pools (every frame on
/// 7x7, and through the first removal elsewhere; past it Go's unseeded
/// global `math/rand` picks the pool, so those frames defer to the
/// removal invariants `driver_matches_fixture` runs on both sides),
/// with the family maps' ordered hazard equality asserted separately
/// in [`driver_matches_fixture`].
fn compare_frame(
    frame_no: usize,
    actual: &BoardState,
    moves: &[SnakeMove],
    expected: &FrameJson,
    food_order: FoodOrder,
    hazard_check: HazardCheck,
) -> Vec<String> {
    let mut mismatches = Vec::new();

    // The issued moves: same snakes, same order, same direction (Go
    // serializes "up"/"right"/…, exactly `Direction`'s Display text).
    let actual_moves: Vec<(String, String)> = moves
        .iter()
        .map(|m| (m.id.clone(), m.direction.to_string()))
        .collect();
    let expected_moves: Vec<(String, String)> = expected
        .moves
        .iter()
        .map(|m| (m.id.clone(), m.move_.clone()))
        .collect();
    if actual_moves != expected_moves {
        mismatches.push(format!(
            "frame {frame_no}: moves {actual_moves:?} != {expected_moves:?}"
        ));
    }

    if actual.turn != expected.turn {
        mismatches.push(format!(
            "frame {frame_no}: turn {} != {}",
            actual.turn, expected.turn
        ));
    }

    let actual_food: Vec<(i32, i32)> = actual.food.iter().map(|p| (p.x, p.y)).collect();
    let expected_food: Vec<(i32, i32)> = expected.food.iter().map(|p| (p.x, p.y)).collect();
    let food_equal = match food_order {
        FoodOrder::Exact => actual_food == expected_food,
        FoodOrder::Multiset => {
            let mut a = actual_food.clone();
            let mut e = expected_food.clone();
            a.sort_unstable();
            e.sort_unstable();
            a == e
        }
    };
    if !food_equal {
        mismatches.push(format!(
            "frame {frame_no}: food {actual_food:?} != {expected_food:?}"
        ));
    }

    let actual_hazards: Vec<(i32, i32)> = actual.hazards.iter().map(|p| (p.x, p.y)).collect();
    let expected_hazards: Vec<(i32, i32)> = expected.hazards.iter().map(|p| (p.x, p.y)).collect();
    let hazards_equal = match hazard_check {
        HazardCheck::Multiset => {
            let mut a = actual_hazards.clone();
            let mut e = expected_hazards.clone();
            a.sort_unstable();
            e.sort_unstable();
            a == e
        }
        HazardCheck::Ordered => actual_hazards == expected_hazards,
        HazardCheck::OrderedThroughThenInvariants { through_turn } => {
            // Past the boundary Go's unseeded global `math/rand` picks
            // which pool goes — not reproducible in Rust. Those frames
            // are checked by `healing_pool_invariants` (run on BOTH
            // sides by `driver_matches_fixture`) instead, so this
            // comparison treats them as equal.
            expected.turn > through_turn || actual_hazards == expected_hazards
        }
    };
    if !hazards_equal {
        let kind = match hazard_check {
            HazardCheck::Multiset => "multiset",
            HazardCheck::Ordered | HazardCheck::OrderedThroughThenInvariants { .. } => "order",
        };
        mismatches.push(format!(
            "frame {frame_no}: hazards ({kind}) {actual_hazards:?} != {expected_hazards:?}"
        ));
    }

    if actual.snakes.len() != expected.snakes.len() {
        mismatches.push(format!(
            "frame {frame_no}: {} snakes != {}",
            actual.snakes.len(),
            expected.snakes.len()
        ));
        return mismatches;
    }
    for (a, e) in actual.snakes.iter().zip(&expected.snakes) {
        let label = format!("frame {frame_no}: snakes[{}]", a.id);
        if a.id != e.id {
            mismatches.push(format!("{label}: id {} != {}", a.id, e.id));
            continue;
        }
        let body: Vec<(i32, i32)> = a.body.iter().map(|p| (p.x, p.y)).collect();
        let expected_body: Vec<(i32, i32)> = e.body.iter().map(|p| (p.x, p.y)).collect();
        if body != expected_body {
            mismatches.push(format!("{label}: body {body:?} != {expected_body:?}"));
        }
        if a.health != e.health {
            mismatches.push(format!("{label}: health {} != {}", a.health, e.health));
        }
        let cause = a.eliminated_cause.go_slug();
        if cause != e.eliminated_cause {
            mismatches.push(format!(
                "{label}: cause {cause:?} != {:?}",
                e.eliminated_cause
            ));
        }
        if a.eliminated_by != e.eliminated_by {
            mismatches.push(format!(
                "{label}: eliminated_by {:?} != {:?}",
                a.eliminated_by, e.eliminated_by
            ));
        }
        if a.eliminated_on_turn != e.eliminated_on_turn {
            mismatches.push(format!(
                "{label}: eliminated_on_turn {} != {}",
                a.eliminated_on_turn, e.eliminated_on_turn
            ));
        }
    }

    mismatches
}

/// Build the MapSettings a fixture records (with the Min/Max Rand it
/// was generated under).
fn settings_from_fixture(fixture: &FixtureJson) -> MapSettings {
    MapSettings {
        standard: StandardSettings {
            food_spawn_chance: fixture.settings.food_spawn_chance,
            minimum_food: fixture.settings.minimum_food,
            hazard_damage_per_turn: fixture.settings.hazard_damage_per_turn,
        },
        shrink_every_n_turns: fixture.settings.shrink_every_n_turns,
        rand: match fixture.rand.as_str() {
            "min" => MapRand::Min,
            "max" => MapRand::Max,
            other => panic!(
                "fixture rand mode {other:?} is not reproducible in Rust — use min or max \
                 (Go math/rand streams diverge from ChaCha8; see \
                 testdata/go-fixtures/README.md)"
            ),
        },
    }
}

fn load_fixture(path: &Path) -> FixtureJson {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// Run the driver on a fixture and compare every recorded frame.
/// Returns the mismatches across all frames (empty = the Rust layer
/// reproduces Go's board).
///
/// Hooks-only fixtures (the generator's `-hooksOnly` mode) run
/// [`run_map_hooks_only`] instead of the game loop; a non-empty
/// `record_turns` selects the frames compared — turn 0, the listed
/// turns and the final `-turns` frame — so a 1,252-frame 25x25
/// progression can be captured as a few sampled frames. Sampling is
/// sound because hooks-only boards are append-only: with
/// `-foodSpawnChance 0` food is frozen after setup and snakes never
/// move, so a wrong hazard or food on any intermediate turn persists
/// into the next recorded frame.
fn driver_matches_fixture(fixture: &FixtureJson) -> Vec<String> {
    let map = rules::maps::get_map(&fixture.map)
        .unwrap_or_else(|| panic!("fixture map {:?} not registered", fixture.map));
    let settings = settings_from_fixture(fixture);

    assert!(
        fixture.record_turns.is_empty() || fixture.hooks_only,
        "record_turns requires hooksOnly (the generator refuses the pair)"
    );
    assert!(
        !fixture.clear_food || fixture.hooks_only,
        "clear_food requires hooksOnly (the generator refuses the pair)"
    );

    // The turns the comparator selects: every driver frame (game
    // fixtures and record-every-turn hooks-only fixtures), or the
    // sampled turns for `-recordTurns` fixtures.
    let listed = &fixture.record_turns;
    let final_turn = fixture.turns;
    let is_selected =
        |turn: i32| listed.is_empty() || turn == 0 || listed.contains(&turn) || turn == final_turn;

    // (turn, board, issued moves) for each selected driver frame —
    // hooks-only frames carry no moves, exactly like frame 0 (their
    // loop never runs a move round). Game fixtures route by game type
    // (DEV-2814): standard keeps the map-level driver; every other
    // Go game type runs `run_engine_map_game` (create_map_game +
    // advance_map_turn, the CLI's path) with the mode-aware script, and
    // the frame's moves are recomputed from the PREVIOUS frame's board
    // — no registered map's pre hook touches snakes, so the walk's
    // inputs are the pre-hook board and the recorded frame alike —
    // which is mismatch detector (b): the recomputed moves must equal
    // the fixture's recorded moves (the Go generator's walk), so a
    // Go/Rust walk drift fails on the frame and snake that diverged,
    // before the boards are compared.
    let (frames, stopped): (Vec<DriverFrame>, &str) = if fixture.hooks_only {
        let (boards, s) = run_map_hooks_only(
            map,
            fixture.width,
            fixture.height,
            &fixture.snakes,
            &settings,
            fixture.turns,
            fixture.clear_food,
        )
        .unwrap_or_else(|e| panic!("hooks-only driver failed: {e}"));
        (
            boards
                .into_iter()
                .map(|board| DriverFrame {
                    board,
                    moves: vec![],
                })
                .collect(),
            s,
        )
    } else if fixture.game_type == "standard" {
        run_map_driver(
            map,
            fixture.width,
            fixture.height,
            &fixture.snakes,
            &settings,
            fixture.turns,
        )
        .unwrap_or_else(|e| panic!("driver failed: {e}"))
    } else {
        let mode = fixture_mode(&fixture.game_type);
        let (boards, s) = run_engine_map_game(
            map,
            mode,
            fixture.width,
            fixture.height,
            &fixture.snakes,
            &settings,
            fixture.turns,
        )
        .unwrap_or_else(|e| panic!("game-type driver failed: {e}"));
        let mut engine_frames: Vec<DriverFrame> = Vec::with_capacity(boards.len());
        for (i, board) in boards.into_iter().enumerate() {
            let moves = if i == 0 {
                vec![]
            } else {
                scripted_moves(&engine_frames[i - 1].board, mode)
            };
            engine_frames.push(DriverFrame { board, moves });
        }
        (engine_frames, s)
    };
    let selected: Vec<(i32, &BoardState, &[SnakeMove])> = frames
        .iter()
        .filter(|f| is_selected(f.board.turn))
        .map(|f| (f.board.turn, &f.board, f.moves.as_slice()))
        .collect();

    let mut mismatches = Vec::new();
    if selected.len() != fixture.frames.len() {
        mismatches.push(format!(
            "frame count {} != {} (driver stopped={stopped})",
            selected.len(),
            fixture.frames.len()
        ));
    }
    if stopped != fixture.stopped {
        mismatches.push(format!("stopped {stopped:?} != {:?}", fixture.stopped));
    }
    let order = food_order(&fixture.map);
    let check = hazard_check(fixture);

    // DEV-2148: castle_wall Max GAME fixtures — Go's post hook shuffles
    // the package-global food slice in place, so the candidate order
    // carries over across turns in one Go process; arena's stateless
    // hook shuffles a fresh copy. Frames 0..=11 (the frame index; game
    // fixtures record every turn, so index == turn, and short games
    // never reach the boundary) compare exactly — the first shuffling
    // call is the turn-10 post hook, producing frame 11, and the
    // divergence can first appear in the frame after the second
    // shuffling call. Past that, turn and ordered hazards stay exact
    // while snakes and food defer to the invariants checked below. Min
    // game fixtures and the single-frame Max setups compare exactly
    // throughout.
    let castle_max_game = fixture.map.starts_with("hz_castle_wall")
        && fixture.rand == "max"
        && !fixture.hooks_only
        && fixture.frames.len() > 1;

    for (i, ((turn, actual, moves), expected)) in selected.iter().zip(&fixture.frames).enumerate() {
        if castle_max_game && i > 11 {
            if actual.turn != expected.turn {
                mismatches.push(format!(
                    "frame {turn}: turn {} != {}",
                    actual.turn, expected.turn
                ));
            }
            let actual_hazards: Vec<(i32, i32)> =
                actual.hazards.iter().map(|p| (p.x, p.y)).collect();
            let expected_hazards: Vec<(i32, i32)> =
                expected.hazards.iter().map(|p| (p.x, p.y)).collect();
            if actual_hazards != expected_hazards {
                mismatches.push(format!(
                    "frame {turn}: hazards (order) {actual_hazards:?} != {expected_hazards:?}"
                ));
            }
            continue;
        }
        mismatches.extend(compare_frame(
            *turn as usize,
            actual,
            moves,
            expected,
            order,
            check,
        ));
    }

    // healing_pools: past the ordered boundary (`turn == shrink`),
    // Go's unseeded global `math/rand` picks which pool goes, so the
    // hazard comparison defers to the removal invariants — run on
    // BOTH sides (Go's frames and the driver's), so the Rust port's
    // removals are proven to satisfy the same law Go's do. Snakes and
    // food stay exact on every frame (compared above), which only
    // works because no living snake touches a pool past the boundary
    // — the precondition below checks that on the GO frames rather
    // than assuming it (if it ever fires, shorten the fixture's
    // `-turns` to `shrink`; never relax the snake comparison).
    if let HazardCheck::OrderedThroughThenInvariants { through_turn } = check {
        let shrink = fixture.settings.shrink_every_n_turns;
        let setup_pools: Vec<Point> = fixture.frames[0]
            .hazards
            .iter()
            .map(|p| Point::new(p.x, p.y))
            .collect();

        for frame in &fixture.frames {
            if frame.turn > through_turn {
                for snake in &frame.snakes {
                    if snake.eliminated_cause.is_empty() {
                        let head = Point::new(snake.body[0].x, snake.body[0].y);
                        assert!(
                            !setup_pools.contains(&head),
                            "fixture {}: a living snake's head {head:?} sits on a setup \
                             pool at turn {} — past the exactness boundary the \
                             snake/food comparison needs a pool-free game; shorten \
                             the fixture's -turns to the shrink value",
                            fixture.map,
                            frame.turn
                        );
                    }
                }
            }
        }

        let go_hazards: Vec<Vec<Point>> = fixture
            .frames
            .iter()
            .map(|f| f.hazards.iter().map(|p| Point::new(p.x, p.y)).collect())
            .collect();
        let go_turns: Vec<i32> = fixture.frames.iter().map(|f| f.turn).collect();
        mismatches.extend(
            healing_pool_invariants(&go_hazards, &go_turns, shrink, &setup_pools)
                .into_iter()
                .map(|m| format!("go frames: {m}")),
        );

        let driver_hazards: Vec<Vec<Point>> = selected
            .iter()
            .map(|(_, board, _)| board.hazards.clone())
            .collect();
        let driver_turns: Vec<i32> = selected.iter().map(|(turn, _, _)| *turn).collect();
        mismatches.extend(
            healing_pool_invariants(&driver_hazards, &driver_turns, shrink, &setup_pools)
                .into_iter()
                .map(|m| format!("driver frames: {m}")),
        );
    }

    // DEV-2148: the castle_wall pins and invariants. The hazard lists
    // are static and laid in Go's exact order (duplicates included,
    // 28/112/160 entries) — checked on BOTH sides against the module's
    // pub accessor so nothing re-lists the points: the fixture side
    // proves the transcription, the driver side the setup hook. And
    // every castle_wall GAME fixture (Min and Max) obeys Go's food law
    // on both sides (see [`castle_wall_food_invariants`]).
    if fixture.map.starts_with("hz_castle_wall") {
        let expected = rules::maps::castle_wall::hazards(&fixture.map)
            .unwrap_or_else(|| panic!("{}: no castle_wall hazards row", fixture.map));
        // DEV-2814: royale wipes the castle hazards from frame 1 (the
        // royale stage clears and rebuilds the ring every turn), so the
        // static-table pin holds for frame 0 — the setup — only there;
        // every other game type keeps the every-frame pin. The royale
        // fixtures' later frames are compared exactly by `compare_frame`
        // (`hazard_check` = Ordered, and `populate_hazards`' ring order
        // — x outer, y inner — equals Go's `PopulateHazardsRoyale`).
        let royale = fixture.game_type == "royale";
        for frame in &fixture.frames {
            if royale && frame.turn > 0 {
                continue;
            }
            let got: Vec<Point> = frame.hazards.iter().map(|p| Point::new(p.x, p.y)).collect();
            if got.as_slice() != expected {
                mismatches.push(format!(
                    "go frame {}: hazards (castle table) {} entries != Go's exact {}",
                    frame.turn,
                    got.len(),
                    expected.len()
                ));
            }
        }
        for (turn, actual, _moves) in &selected {
            if royale && *turn > 0 {
                continue;
            }
            if actual.hazards.as_slice() != expected {
                mismatches.push(format!(
                    "frame {turn}: hazards (castle table) {} entries != Go's exact {}",
                    actual.hazards.len(),
                    expected.len()
                ));
            }
        }

        if !fixture.hooks_only && fixture.frames.len() > 1 {
            let candidates = rules::maps::castle_wall::food_positions(&fixture.map)
                .unwrap_or_else(|| panic!("{}: no castle_wall food row", fixture.map));
            let max_food = castle_max_food(&fixture.map);

            let go_frames: CastleFrames = fixture
                .frames
                .iter()
                .map(|f| {
                    (
                        f.turn,
                        f.food.iter().map(|p| Point::new(p.x, p.y)).collect(),
                        f.snakes
                            .iter()
                            .map(|s| s.body.iter().map(|p| Point::new(p.x, p.y)).collect())
                            .collect(),
                    )
                })
                .collect();
            mismatches.extend(
                castle_wall_food_invariants(&go_frames, candidates, max_food)
                    .into_iter()
                    .map(|m| format!("go frames: {m}")),
            );

            let driver_frames: CastleFrames = selected
                .iter()
                .map(|(turn, board, _)| {
                    (
                        *turn,
                        board.food.clone(),
                        board.snakes.iter().map(|s| s.body.clone()).collect(),
                    )
                })
                .collect();
            mismatches.extend(
                castle_wall_food_invariants(&driver_frames, candidates, max_food)
                    .into_iter()
                    .map(|m| format!("driver frames: {m}")),
            );
        }
    }

    // The family maps' (rivers/islands) hazard lists are static and laid
    // in Go's listed order (the wire order of board.hazards) — every
    // recorded frame must match it exactly, not just as a multiset.
    if order == FoodOrder::Multiset {
        for ((turn, actual, _moves), expected) in selected.iter().zip(&fixture.frames) {
            let actual: Vec<(i32, i32)> = actual.hazards.iter().map(|p| (p.x, p.y)).collect();
            let expected: Vec<(i32, i32)> = expected.hazards.iter().map(|p| (p.x, p.y)).collect();
            if actual != expected {
                mismatches.push(format!(
                    "frame {turn}: hazards (order) {actual:?} != {expected:?}"
                ));
            }
        }
    }
    mismatches
}

/// The healing_pools removal law (DEV-2795), checked on both the Go
/// fixture's frames and the driver's past the ordered boundary: on
/// every consecutive frame pair whose later frame has
/// `turn > shrink`, a removal turn (`removal_turn = turn − 1` with
/// `removal_turn > 0 && removal_turn % shrink == 0` and a non-empty
/// previous list) drops the count by exactly one and keeps the
/// survivors a subset of the previous pools; any other pair is
/// unchanged; every frame's hazards are setup pools; and a final
/// frame past `shrink × pools` has no hazards at all. Returns the
/// mismatches like the field-keyed comparator (empty = the law
/// holds).
fn healing_pool_invariants(
    hazards: &[Vec<Point>],
    turns: &[i32],
    shrink: i32,
    setup_pools: &[Point],
) -> Vec<String> {
    let mut mismatches = Vec::new();

    for (frame, turn) in hazards.iter().zip(turns) {
        for p in frame {
            if !setup_pools.contains(p) {
                mismatches.push(format!("turn {turn}: hazard {p:?} is not a setup pool"));
            }
        }
    }

    for i in 1..hazards.len() {
        let (prev, cur) = (&hazards[i - 1], &hazards[i]);
        let cur_turn = turns[i];
        if cur_turn <= shrink {
            // Exact-compared by `compare_frame` already.
            continue;
        }
        let removal_turn = cur_turn - 1;
        if removal_turn > 0 && removal_turn % shrink == 0 && !prev.is_empty() {
            if cur.len() != prev.len() - 1 {
                mismatches.push(format!(
                    "turn {cur_turn}: a removal turn must drop the count by exactly one \
                     ({} -> {})",
                    prev.len(),
                    cur.len()
                ));
            }
            if !cur.iter().all(|p| prev.contains(p)) {
                mismatches.push(format!(
                    "turn {cur_turn}: survivors must be a subset of the previous pools"
                ));
            }
        } else {
            let mut a = cur.clone();
            let mut e = prev.clone();
            a.sort_unstable();
            e.sort_unstable();
            if a != e {
                mismatches.push(format!(
                    "turn {cur_turn}: hazards changed off the removal schedule"
                ));
            }
        }
    }

    let pools = setup_pools.len() as i32;
    if let Some(&last_turn) = turns.last()
        && last_turn > shrink * pools
        && !hazards.last().is_some_and(|h| h.is_empty())
    {
        mismatches.push(format!(
            "turn {last_turn}: past shrink x {pools} turns the board must have no pools"
        ));
    }

    mismatches
}

/// The castle_wall food cap by map id — Go's `maxFood`: 2 for the
/// medium and lg maps, 4 for xl.
fn castle_max_food(map_id: &str) -> usize {
    match map_id {
        "hz_castle_wall" | "hz_castle_wall_lg" => 2,
        "hz_castle_wall_xl" => 4,
        other => panic!("not a castle_wall map: {other}"),
    }
}

/// One frame of the castle_wall food law, in the common shape both
/// sides convert to: `(turn, food, bodies)` (bodies include the
/// eliminated snakes', heads first).
type CastleFrames = Vec<(i32, Vec<Point>, Vec<Vec<Point>>)>;

/// The castle_wall food law (DEV-2148), checked on both the Go
/// fixture's frames and the driver's for every castle_wall game
/// fixture (Min and Max): every frame's food is a duplicate-free
/// subset of the map's candidate list, at most `max_food` entries,
/// pairwise non-adjacent, and empty through turn 10; and each
/// consecutive frame pair adds at most one point, which — when one
/// appears — sits on no snake body cell and manhattan-1 from no
/// snake head in the frame it appears in (the "not on or next to
/// existing food" test is covered by the pairwise non-adjacency).
fn castle_wall_food_invariants(
    frames: &CastleFrames,
    candidates: &[Point],
    max_food: usize,
) -> Vec<String> {
    let mut mismatches = Vec::new();

    for (turn, food, _bodies) in frames {
        if *turn <= 10 {
            if !food.is_empty() {
                mismatches.push(format!("turn {turn}: food before turn 10"));
            }
            continue;
        }
        for f in food {
            if !candidates.contains(f) {
                mismatches.push(format!("turn {turn}: food {f:?} is not a candidate"));
            }
        }
        if food.len() > max_food {
            mismatches.push(format!(
                "turn {turn}: {} food > the cap {max_food}",
                food.len()
            ));
        }
        for (i, a) in food.iter().enumerate() {
            for b in &food[i + 1..] {
                if a == b {
                    mismatches.push(format!("turn {turn}: duplicate food {a:?}"));
                } else if a.manhattan_distance(*b) == 1 {
                    mismatches.push(format!("turn {turn}: adjacent food {a:?} and {b:?}"));
                }
            }
        }
    }

    for pair in frames.windows(2) {
        let (prev, cur) = (&pair[0], &pair[1]);
        let added: Vec<Point> = cur
            .1
            .iter()
            .copied()
            .filter(|f| !prev.1.contains(f))
            .collect();
        if added.len() > 1 {
            mismatches.push(format!(
                "turn {}: more than one new food ({})",
                cur.0,
                added.len()
            ));
        }
        if let Some(&f) = added.first() {
            if cur.2.iter().any(|body| body.contains(&f)) {
                mismatches.push(format!("turn {}: new food {f:?} sits on a body", cur.0));
            }
            if cur.2.iter().any(|body| {
                body.first()
                    .is_some_and(|head| head.manhattan_distance(f) == 1)
            }) {
                mismatches.push(format!(
                    "turn {}: new food {f:?} sits next to a head",
                    cur.0
                ));
            }
        }
    }

    mismatches
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Every checked-in Go fixture is reproduced by the Rust map layer,
/// frame for frame. The directory census is exact — a broken fixture
/// must fail, not skip — and seed fixtures panic loudly.
#[test]
fn go_fixture_files_match_the_driver() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/maps");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .collect();
    files.sort();

    assert_eq!(
        files.as_slice(),
        [
            // DEV-2799: the arcade_maze fixtures (byte order).
            "arcade_maze_19x21_6snakes_deadly_min.json",
            "arcade_maze_19x21_chance0_min.json",
            "arcade_maze_19x21_max.json",
            "arcade_maze_19x21_max_chance100.json",
            "arcade_maze_19x21_min.json",
            "arcade_maze_19x21_setup_max.json",
            "arcade_maze_19x21_setup_min.json",
            "arcade_maze_19x21_setup_nofood_min.json",
            // DEV-2814: the game-type fixtures (byte order; `-` sorts
            // before `_`, so every `<gametype>-<map>` file groups by
            // gametype ahead of the map-prefixed names).
            "constrictor-hz_castle_wall_11x11_2snakes_max.json",
            "constrictor-hz_castle_wall_11x11_2snakes_min.json",
            "constrictor-hz_spiral_11x11_2snakes_max.json",
            "constrictor-hz_spiral_11x11_2snakes_min.json",
            "constrictor-royale_11x11_2snakes_min.json",
            "constrictor-snail_mode_11x11_2snakes_min.json",
            "constrictor-standard_11x11_2snakes_min.json",
            "empty_11x11_min.json",
            "healing_pools_11x11_12snakes_setup_min.json",
            "healing_pools_11x11_max.json",
            "healing_pools_11x11_min.json",
            "healing_pools_11x11_setup_max.json",
            "healing_pools_11x11_setup_min.json",
            "healing_pools_19x19_16snakes_min.json",
            "healing_pools_19x19_16snakes_setup_min.json",
            "healing_pools_19x19_max.json",
            "healing_pools_19x19_min.json",
            "healing_pools_19x19_setup_max.json",
            "healing_pools_19x19_setup_min.json",
            "healing_pools_7x7_9snakes_setup_min.json",
            "healing_pools_7x7_max.json",
            "healing_pools_7x7_min.json",
            "healing_pools_7x7_setup_max.json",
            "healing_pools_7x7_setup_min.json",
            "hz_castle_wall_11x11_2snakes_deadly_min.json",
            "hz_castle_wall_11x11_2snakes_hazard0_max.json",
            "hz_castle_wall_11x11_2snakes_hazard0_min.json",
            "hz_castle_wall_11x11_setup_2snakes_max.json",
            "hz_castle_wall_11x11_setup_2snakes_min.json",
            "hz_castle_wall_11x11_setup_5snakes_max.json",
            "hz_castle_wall_11x11_setup_5snakes_min.json",
            "hz_castle_wall_11x11_setup_8snakes_max.json",
            "hz_castle_wall_11x11_setup_8snakes_min.json",
            "hz_castle_wall_lg_19x19_2snakes_deadly_min.json",
            "hz_castle_wall_lg_19x19_2snakes_hazard0_max.json",
            "hz_castle_wall_lg_19x19_2snakes_hazard0_min.json",
            "hz_castle_wall_lg_19x19_setup_2snakes_max.json",
            "hz_castle_wall_lg_19x19_setup_2snakes_min.json",
            "hz_castle_wall_lg_19x19_setup_5snakes_max.json",
            "hz_castle_wall_lg_19x19_setup_5snakes_min.json",
            "hz_castle_wall_lg_19x19_setup_8snakes_max.json",
            "hz_castle_wall_lg_19x19_setup_8snakes_min.json",
            "hz_castle_wall_xl_25x25_2snakes_deadly_min.json",
            "hz_castle_wall_xl_25x25_2snakes_hazard0_max.json",
            "hz_castle_wall_xl_25x25_2snakes_hazard0_min.json",
            "hz_castle_wall_xl_25x25_setup_12snakes_max.json",
            "hz_castle_wall_xl_25x25_setup_12snakes_min.json",
            "hz_castle_wall_xl_25x25_setup_2snakes_max.json",
            "hz_castle_wall_xl_25x25_setup_2snakes_min.json",
            "hz_castle_wall_xl_25x25_setup_5snakes_max.json",
            "hz_castle_wall_xl_25x25_setup_5snakes_min.json",
            "hz_castle_wall_xl_25x25_setup_9snakes_max.json",
            "hz_castle_wall_xl_25x25_setup_9snakes_min.json",
            "hz_columns_11x11_max.json",
            "hz_columns_11x11_min.json",
            "hz_columns_11x11_setup_min.json",
            "hz_columns_11x19_setup_min.json",
            "hz_columns_13x13_setup_min.json",
            "hz_columns_15x15_setup_min.json",
            "hz_columns_17x17_setup_min.json",
            "hz_columns_19x11_setup_min.json",
            "hz_columns_19x19_16snakes_min.json",
            "hz_columns_19x19_setup_min.json",
            "hz_columns_21x21_setup_min.json",
            "hz_columns_23x23_setup_min.json",
            "hz_columns_25x25_setup_min.json",
            "hz_columns_7x7_setup_min.json",
            "hz_columns_8x8_setup_min.json",
            "hz_columns_9x9_setup_min.json",
            "hz_expand_box_11x11_hooks_max.json",
            "hz_expand_box_11x11_hooks_min.json",
            "hz_expand_box_11x11_max.json",
            "hz_expand_box_11x11_min.json",
            "hz_expand_box_11x19_hooks_max.json",
            "hz_expand_box_11x19_hooks_min.json",
            "hz_expand_box_13x13_hooks_min.json",
            "hz_expand_box_15x15_hooks_min.json",
            "hz_expand_box_17x17_hooks_min.json",
            "hz_expand_box_19x11_hooks_max.json",
            "hz_expand_box_19x11_hooks_min.json",
            "hz_expand_box_19x19_hooks_min.json",
            "hz_expand_box_21x21_hooks_min.json",
            "hz_expand_box_23x23_hooks_min.json",
            "hz_expand_box_25x25_hooks_min.json",
            "hz_expand_box_5x5_hooks_max.json",
            "hz_expand_box_5x5_hooks_min.json",
            "hz_expand_box_7x7_hooks_min.json",
            "hz_expand_box_8x8_hooks_max.json",
            "hz_expand_box_8x8_hooks_min.json",
            "hz_expand_box_9x9_hooks_min.json",
            "hz_expand_scatter_11x11_hooks_max.json",
            "hz_expand_scatter_11x11_hooks_min.json",
            "hz_expand_scatter_11x11_max.json",
            "hz_expand_scatter_11x11_min.json",
            "hz_expand_scatter_11x19_hooks_max.json",
            "hz_expand_scatter_11x19_hooks_min.json",
            "hz_expand_scatter_13x13_hooks_min.json",
            "hz_expand_scatter_15x15_hooks_min.json",
            "hz_expand_scatter_17x17_hooks_min.json",
            "hz_expand_scatter_19x11_hooks_max.json",
            "hz_expand_scatter_19x11_hooks_min.json",
            "hz_expand_scatter_19x19_16snakes_min.json",
            "hz_expand_scatter_19x19_hooks_min.json",
            "hz_expand_scatter_21x21_hooks_min.json",
            "hz_expand_scatter_23x23_hooks_min.json",
            "hz_expand_scatter_25x25_hooks_min.json",
            "hz_expand_scatter_5x5_hooks_max.json",
            "hz_expand_scatter_5x5_hooks_min.json",
            "hz_expand_scatter_7x7_hooks_min.json",
            "hz_expand_scatter_8x8_hooks_max.json",
            "hz_expand_scatter_8x8_hooks_min.json",
            "hz_expand_scatter_9x9_hooks_min.json",
            "hz_grow_box_11x11_hooks_max.json",
            "hz_grow_box_11x11_hooks_min.json",
            "hz_grow_box_11x11_max.json",
            "hz_grow_box_11x11_min.json",
            "hz_grow_box_11x19_hooks_max.json",
            "hz_grow_box_11x19_hooks_min.json",
            "hz_grow_box_13x13_hooks_min.json",
            "hz_grow_box_15x15_hooks_min.json",
            "hz_grow_box_17x17_hooks_min.json",
            "hz_grow_box_19x11_hooks_max.json",
            "hz_grow_box_19x11_hooks_min.json",
            "hz_grow_box_19x19_hooks_min.json",
            "hz_grow_box_21x21_hooks_min.json",
            "hz_grow_box_23x23_hooks_min.json",
            "hz_grow_box_25x25_hooks_min.json",
            "hz_grow_box_5x5_hooks_max.json",
            "hz_grow_box_5x5_hooks_min.json",
            "hz_grow_box_7x7_hooks_min.json",
            "hz_grow_box_8x8_hooks_max.json",
            "hz_grow_box_8x8_hooks_min.json",
            "hz_grow_box_9x9_hooks_min.json",
            "hz_hazard_pits_11x11_1snake_cycle_min.json",
            "hz_hazard_pits_11x11_4snakes_setup_min.json",
            "hz_hazard_pits_11x11_cycle_max.json",
            "hz_hazard_pits_11x11_cycle_min.json",
            "hz_hazard_pits_11x11_long_min.json",
            "hz_hazard_pits_11x11_setup_max.json",
            "hz_hazard_pits_11x11_setup_min.json",
            "hz_inner_wall_11x11_min.json",
            "hz_inner_wall_11x11_setup_min.json",
            "hz_inner_wall_11x19_setup_min.json",
            "hz_inner_wall_13x13_setup_min.json",
            "hz_inner_wall_15x15_setup_min.json",
            "hz_inner_wall_17x17_setup_min.json",
            "hz_inner_wall_19x11_setup_min.json",
            "hz_inner_wall_19x19_setup_min.json",
            "hz_inner_wall_21x21_setup_min.json",
            "hz_inner_wall_23x23_setup_min.json",
            "hz_inner_wall_25x25_setup_min.json",
            "hz_inner_wall_7x7_setup_min.json",
            "hz_inner_wall_8x8_setup_min.json",
            "hz_inner_wall_9x9_setup_min.json",
            "hz_islands_bridges_11x11_1snakes_setup_max.json",
            "hz_islands_bridges_11x11_1snakes_setup_min.json",
            "hz_islands_bridges_11x11_2snakes_max.json",
            "hz_islands_bridges_11x11_2snakes_setup_max.json",
            "hz_islands_bridges_11x11_2snakes_setup_min.json",
            "hz_islands_bridges_11x11_4snakes_min.json",
            "hz_islands_bridges_11x11_4snakes_setup_max.json",
            "hz_islands_bridges_11x11_4snakes_setup_min.json",
            "hz_islands_bridges_lg_19x19_16snakes_min.json",
            "hz_islands_bridges_lg_19x19_16snakes_setup_max.json",
            "hz_islands_bridges_lg_19x19_16snakes_setup_min.json",
            "hz_islands_bridges_lg_19x19_1snakes_setup_max.json",
            "hz_islands_bridges_lg_19x19_1snakes_setup_min.json",
            "hz_islands_bridges_lg_19x19_4snakes_max.json",
            "hz_islands_bridges_lg_19x19_4snakes_setup_max.json",
            "hz_islands_bridges_lg_19x19_4snakes_setup_min.json",
            "hz_rings_11x11_min.json",
            "hz_rings_11x11_setup_min.json",
            "hz_rings_11x19_setup_min.json",
            "hz_rings_13x13_setup_min.json",
            "hz_rings_15x15_setup_min.json",
            "hz_rings_17x17_setup_min.json",
            "hz_rings_19x11_setup_min.json",
            "hz_rings_19x19_setup_min.json",
            "hz_rings_21x21_setup_min.json",
            "hz_rings_23x23_setup_min.json",
            "hz_rings_25x25_setup_min.json",
            "hz_rings_7x7_setup_min.json",
            "hz_rings_8x8_setup_min.json",
            "hz_rings_9x9_setup_min.json",
            "hz_rivers_bridges_11x11_1snakes_setup_max.json",
            "hz_rivers_bridges_11x11_1snakes_setup_min.json",
            "hz_rivers_bridges_11x11_2snakes_max.json",
            "hz_rivers_bridges_11x11_2snakes_setup_max.json",
            "hz_rivers_bridges_11x11_2snakes_setup_min.json",
            "hz_rivers_bridges_11x11_5snakes_setup_max.json",
            "hz_rivers_bridges_11x11_5snakes_setup_min.json",
            "hz_rivers_bridges_11x11_8snakes_min.json",
            "hz_rivers_bridges_11x11_8snakes_setup_max.json",
            "hz_rivers_bridges_11x11_8snakes_setup_min.json",
            "hz_rivers_bridges_lg_19x19_12snakes_max.json",
            "hz_rivers_bridges_lg_19x19_12snakes_setup_max.json",
            "hz_rivers_bridges_lg_19x19_12snakes_setup_min.json",
            "hz_rivers_bridges_lg_19x19_1snakes_setup_max.json",
            "hz_rivers_bridges_lg_19x19_1snakes_setup_min.json",
            "hz_rivers_bridges_lg_19x19_4snakes_setup_max.json",
            "hz_rivers_bridges_lg_19x19_4snakes_setup_min.json",
            "hz_rivers_bridges_xl_25x25_12snakes_min.json",
            "hz_rivers_bridges_xl_25x25_12snakes_setup_max.json",
            "hz_rivers_bridges_xl_25x25_12snakes_setup_min.json",
            "hz_rivers_bridges_xl_25x25_1snakes_setup_max.json",
            "hz_rivers_bridges_xl_25x25_1snakes_setup_min.json",
            "hz_rivers_bridges_xl_25x25_4snakes_max.json",
            "hz_rivers_bridges_xl_25x25_4snakes_setup_max.json",
            "hz_rivers_bridges_xl_25x25_4snakes_setup_min.json",
            "hz_scatter_11x11_30t_min.json",
            "hz_scatter_11x11_game_max.json",
            "hz_scatter_11x11_game_min.json",
            "hz_scatter_11x11_hooks_max.json",
            "hz_scatter_11x11_hooks_min.json",
            "hz_scatter_11x19_30t_min.json",
            "hz_scatter_11x19_hooks_max.json",
            "hz_scatter_11x19_hooks_min.json",
            "hz_scatter_13x13_30t_min.json",
            "hz_scatter_15x15_30t_min.json",
            "hz_scatter_17x17_30t_min.json",
            "hz_scatter_19x11_30t_min.json",
            "hz_scatter_19x11_hooks_max.json",
            "hz_scatter_19x11_hooks_min.json",
            "hz_scatter_19x19_30t_min.json",
            "hz_scatter_21x21_30t_min.json",
            "hz_scatter_23x23_30t_min.json",
            "hz_scatter_25x25_30t_min.json",
            "hz_scatter_7x7_30t_min.json",
            "hz_scatter_7x7_hooks_max.json",
            "hz_scatter_7x7_hooks_min.json",
            "hz_scatter_7x7_long_max.json",
            "hz_scatter_7x7_long_min.json",
            "hz_scatter_8x8_30t_min.json",
            "hz_scatter_9x9_30t_min.json",
            "hz_spiral_11x11_30t_min.json",
            "hz_spiral_11x11_game_max.json",
            "hz_spiral_11x11_game_min.json",
            "hz_spiral_11x11_hooks_max.json",
            "hz_spiral_11x11_hooks_min.json",
            "hz_spiral_11x19_30t_min.json",
            "hz_spiral_11x19_hooks_max.json",
            "hz_spiral_11x19_hooks_min.json",
            "hz_spiral_13x13_30t_min.json",
            "hz_spiral_15x15_30t_min.json",
            "hz_spiral_17x17_30t_min.json",
            "hz_spiral_19x11_30t_min.json",
            "hz_spiral_19x11_hooks_max.json",
            "hz_spiral_19x11_hooks_min.json",
            "hz_spiral_19x19_30t_min.json",
            "hz_spiral_20x20_30t_min.json",
            "hz_spiral_21x21_30t_min.json",
            "hz_spiral_23x23_30t_min.json",
            "hz_spiral_25x25_30t_min.json",
            "hz_spiral_7x7_30t_min.json",
            "hz_spiral_7x7_hooks_max.json",
            "hz_spiral_7x7_hooks_min.json",
            "hz_spiral_7x7_long_max.json",
            "hz_spiral_7x7_long_min.json",
            "hz_spiral_8x8_30t_min.json",
            "hz_spiral_9x9_30t_min.json",
            "royale-empty_11x11_2snakes_min.json",
            "royale-hz_castle_wall_11x11_2snakes_max.json",
            "royale-hz_castle_wall_11x11_2snakes_min.json",
            "royale-hz_hazard_pits_11x11_2snakes_max.json",
            "royale-hz_hazard_pits_11x11_2snakes_min.json",
            "royale-snail_mode_11x11_2snakes_min.json",
            "royale-standard_11x11_2snakes_min.json",
            "royale_11x11_min.json",
            "sinkholes_11x11_shrink25_min.json",
            "sinkholes_11x11_shrink3_max.json",
            "sinkholes_11x11_shrink3_min.json",
            "sinkholes_11x19_hooks_min.json",
            "sinkholes_19x11_hooks_max.json",
            "sinkholes_19x11_hooks_min.json",
            "sinkholes_19x19_hooks_min.json",
            "sinkholes_19x19_shrink3_max.json",
            "sinkholes_19x19_shrink3_min.json",
            "sinkholes_5x5_hooks_min.json",
            "sinkholes_7x7_shrink0_min.json",
            "sinkholes_7x7_shrink3_max.json",
            "sinkholes_7x7_shrink3_min.json",
            "sinkholes_8x8_shrink1_min.json",
            "snail_mode_11x11_min.json",
            "solo-empty_11x11_1snakes_min.json",
            "solo-royale_11x11_1snakes_min.json",
            "solo-snail_mode_11x11_1snakes_min.json",
            "solo-solo_maze_11x11_1snakes_max.json",
            "solo-solo_maze_11x11_1snakes_min.json",
            "solo_maze_11x11_levelups_max.json",
            "solo_maze_11x11_levelups_min.json",
            "solo_maze_11x11_max.json",
            "solo_maze_11x11_min.json",
            "solo_maze_13x9_levelups_max.json",
            "solo_maze_13x9_levelups_min.json",
            "solo_maze_13x9_max.json",
            "solo_maze_13x9_min.json",
            "solo_maze_19x19_max.json",
            "solo_maze_19x19_min.json",
            "solo_maze_19x21_levelups_max.json",
            "solo_maze_19x21_levelups_min.json",
            "solo_maze_19x21_max.json",
            "solo_maze_19x21_min.json",
            "solo_maze_25x25_levelups_max.json",
            "solo_maze_25x25_levelups_min.json",
            "solo_maze_25x25_max.json",
            "solo_maze_25x25_min.json",
            "solo_maze_7x7_max.json",
            "solo_maze_7x7_min.json",
            "standard_11x11_12snakes_min.json",
            "standard_11x11_max.json",
            "standard_11x11_min.json",
            "standard_11x19_max.json",
            "standard_11x19_min.json",
            "standard_19x11_max.json",
            "standard_19x11_min.json",
            "standard_3x3_max.json",
            "standard_3x3_min.json",
            "standard_7x7_12snakes_max.json",
            "standard_7x7_12snakes_min.json",
            "standard_8x8_max.json",
            "standard_8x8_min.json",
            "standard_9x9_12snakes_max.json",
            "standard_9x9_12snakes_min.json",
            "wrapped-arcade_maze_19x21_2snakes_max.json",
            "wrapped-arcade_maze_19x21_2snakes_min.json",
            "wrapped-empty_11x11_2snakes_min.json",
            "wrapped-hz_islands_bridges_11x11_4snakes_max.json",
            "wrapped-hz_islands_bridges_11x11_4snakes_min.json",
            "wrapped-royale_11x11_2snakes_min.json",
            "wrapped-sinkholes_8x8_2snakes_min.json",
            "wrapped-snail_mode_11x11_2snakes_min.json",
            "wrapped_constrictor-hz_inner_wall_11x11_2snakes_max.json",
            "wrapped_constrictor-hz_inner_wall_11x11_2snakes_min.json",
            "wrapped_constrictor-royale_11x11_2snakes_min.json",
            "wrapped_constrictor-snail_mode_11x11_2snakes_min.json",
            "wrapped_constrictor-standard_11x11_2snakes_min.json"
        ],
        "the fixture census changed — add/remove fixtures deliberately, and \
         update this list (and the README's regenerate commands)"
    );

    let mut all_mismatches = Vec::new();
    for file in &files {
        let fixture = load_fixture(&dir.join(file));
        // The `-clearFood` flag belongs to the solo_maze level-up
        // traces only — every other fixture deserializes as false.
        assert!(
            !fixture.clear_food || file.contains("_levelups_"),
            "{file}: clear_food outside the solo_maze level-up traces"
        );
        let mismatches = driver_matches_fixture(&fixture);
        for m in &mismatches {
            all_mismatches.push(format!("{file}: {m}"));
        }
    }
    assert!(
        all_mismatches.is_empty(),
        "the map layer diverged from Go's boards:\n{}",
        all_mismatches.join("\n")
    );
}

/// A hand-built board for the walk goldens: the given snakes (body
/// cells as `(x, y)` tuples, `alive` driving the elimination cause —
/// the walk excludes dead bodies from `occupied`).
type WalkSnake<'a> = (&'a str, &'a [(i32, i32)], bool);

fn walk_board(width: i32, height: i32, snakes: &[WalkSnake<'_>]) -> BoardState {
    BoardState {
        turn: 0,
        width,
        height,
        food: vec![],
        hazards: vec![],
        snakes: snakes
            .iter()
            .map(|(id, body, alive)| rules::types::Snake {
                id: (*id).to_string(),
                body: body.iter().map(|&(x, y)| Point::new(x, y)).collect(),
                health: 100,
                eliminated_cause: if *alive {
                    rules::types::EliminationCause::NotEliminated
                } else {
                    rules::types::EliminationCause::Collision
                },
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            })
            .collect(),
    }
}

/// Compare-friendly view of a move list: (id, direction-string)
/// pairs — `SnakeMove` deliberately doesn't derive `PartialEq`.
fn moves_of(moves: Vec<SnakeMove>) -> Vec<(String, String)> {
    moves
        .into_iter()
        .map(|m| (m.id, m.direction.to_string()))
        .collect()
}

/// The walk goldens (mismatch detector a, DEV-2814): hand-built boards
/// — a stacked start, plain and post-wrap necks on both seams, a
/// boxed-in head, the same edge-positioned snake under constrictor vs
/// wrapped, and a dead body NOT blocking — with expected directions,
/// so a Rust-side misreading of the move-script spec fails with a
/// clear name (the byte-identical Go copy is cross-checked against
/// the fixtures' recorded moves by `go_fixture_files_match_the_driver`).
#[test]
fn scripted_moves_walk_goldens() {
    use engine_core::GameMode;

    // A stacked start (neck == head): no direction yet, so the first
    // candidate is `right`.
    let board = walk_board(11, 11, &[("s0", &[(5, 5), (5, 5), (5, 5)], true)]);
    let moves = moves_of(scripted_moves(&board, GameMode::Constrictor));
    assert_eq!(
        moves,
        vec![("s0".to_string(), "right".to_string())],
        "stacked start: right is the first candidate"
    );

    // A plain neck: head above the neck → `up`.
    let board = walk_board(11, 11, &[("s0", &[(5, 6), (5, 5), (5, 4)], true)]);
    assert_eq!(
        moves_of(scripted_moves(&board, GameMode::Wrapped)),
        vec![("s0".to_string(), "up".to_string())],
        "plain neck: up is the current direction and free"
    );

    // Post-wrap necks, x seam, both polarities (Go's zero-axis
    // anchors): head on the left edge with the neck on the right went
    // RIGHT across the seam (and vice versa).
    let board = walk_board(11, 11, &[("s0", &[(0, 5), (10, 5), (10, 5)], true)]);
    assert_eq!(
        moves_of(scripted_moves(&board, GameMode::Wrapped)),
        vec![("s0".to_string(), "right".to_string())],
        "x seam, head at the left edge: last move was right"
    );
    let board = walk_board(11, 11, &[("s0", &[(10, 5), (0, 5), (0, 5)], true)]);
    assert_eq!(
        moves_of(scripted_moves(&board, GameMode::Wrapped)),
        vec![("s0".to_string(), "left".to_string())],
        "x seam, head at the right edge: last move was left"
    );

    // Post-wrap necks, y seam, both polarities: head at the bottom
    // with the neck at the top went UP across the seam (and vice
    // versa).
    let board = walk_board(11, 11, &[("s0", &[(5, 0), (5, 10), (5, 10)], true)]);
    assert_eq!(
        moves_of(scripted_moves(&board, GameMode::Wrapped)),
        vec![("s0".to_string(), "up".to_string())],
        "y seam, head at the bottom: last move was up"
    );
    let board = walk_board(11, 11, &[("s0", &[(5, 10), (5, 0), (5, 0)], true)]);
    assert_eq!(
        moves_of(scripted_moves(&board, GameMode::Wrapped)),
        vec![("s0".to_string(), "down".to_string())],
        "y seam, head at the top: last move was down"
    );

    // A boxed-in head: all four candidates are occupied by another
    // alive snake's body → the snake keeps its current direction
    // (down) and dies this turn.
    let board = walk_board(
        11,
        11,
        &[
            ("s0", &[(5, 5), (5, 6), (5, 7)], true),
            (
                "s1",
                &[(5, 4), (5, 4), (6, 5), (6, 5), (4, 5), (5, 6)],
                true,
            ),
        ],
    );
    let moves = scripted_moves(&board, GameMode::Constrictor);
    assert_eq!(
        moves.iter().find(|m| m.id == "s0").map(|m| m.direction),
        Some(Direction::Down),
        "boxed in: the current direction is kept"
    );

    // The same edge-positioned snake (head at x=10, moving right)
    // under constrictor vs wrapped: constrictor skips the off-board
    // right and takes the next clockwise (down); wrapped wraps the
    // right candidate onto x=0 and takes it.
    let board = walk_board(11, 11, &[("s0", &[(10, 5), (9, 5), (8, 5)], true)]);
    assert_eq!(
        moves_of(scripted_moves(&board, GameMode::Constrictor)),
        vec![("s0".to_string(), "down".to_string())],
        "constrictor: the off-board candidate is skipped"
    );
    assert_eq!(
        moves_of(scripted_moves(&board, GameMode::Wrapped)),
        vec![("s0".to_string(), "right".to_string())],
        "wrapped: the edge candidate wraps and is taken"
    );

    // Eliminated bodies are not `occupied`: the dead snake's cell does
    // not block the alive snake's candidate.
    let board = walk_board(
        11,
        11,
        &[
            ("s0", &[(5, 5), (5, 6), (5, 7)], true),
            ("s1", &[(5, 4), (5, 4), (5, 4)], false),
        ],
    );
    let moves = scripted_moves(&board, GameMode::Constrictor);
    assert_eq!(
        moves.iter().find(|m| m.id == "s0").map(|m| m.direction),
        Some(Direction::Down),
        "dead bodies do not block (the collision stages skip them)"
    );
    assert!(
        moves.iter().all(|m| m.id != "s1"),
        "no move is issued for a dead snake"
    );
}

/// The §6 event coverage (DEV-2814), asserted on the game-type
/// fixtures — not just compared — so a no-event fixture can't pass
/// vacuously: wrapped edge crossings, the royale castle wipe, the pits
/// cycle against the ring, constrictor's food-removal signature, the
/// off-board sinkhole points, and solo's game-over law.
#[test]
fn game_type_fixtures_cover_their_events() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/maps");

    // Every wrapped-family fixture crosses an edge: a snake's head
    // moves by width-1 in x or height-1 in y between consecutive
    // frames while alive ("while alive" = alive in the EARLIER frame —
    // a move into death still counts; the counting rule is stated
    // here because a later-frame-alive rule counts two fewer on the
    // islands min fixture). This fails under CYCLE from any standard
    // start (the 2x2 box never reaches an edge) — it passes only
    // because of the generator's mode-aware walk, which is the point.
    for name in [
        "wrapped-arcade_maze_19x21_2snakes_max.json",
        "wrapped-arcade_maze_19x21_2snakes_min.json",
        "wrapped-empty_11x11_2snakes_min.json",
        "wrapped-hz_islands_bridges_11x11_4snakes_max.json",
        "wrapped-hz_islands_bridges_11x11_4snakes_min.json",
        "wrapped-royale_11x11_2snakes_min.json",
        "wrapped-sinkholes_8x8_2snakes_min.json",
        "wrapped-snail_mode_11x11_2snakes_min.json",
        "wrapped_constrictor-hz_inner_wall_11x11_2snakes_max.json",
        "wrapped_constrictor-hz_inner_wall_11x11_2snakes_min.json",
        "wrapped_constrictor-royale_11x11_2snakes_min.json",
        "wrapped_constrictor-snail_mode_11x11_2snakes_min.json",
        "wrapped_constrictor-standard_11x11_2snakes_min.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        let (w, h) = (fixture.width, fixture.height);
        let mut crossings = 0;
        for (a, b) in fixture.frames.iter().zip(fixture.frames.iter().skip(1)) {
            for (sa, sb) in a.snakes.iter().zip(&b.snakes) {
                if !sa.eliminated_cause.is_empty() {
                    continue;
                }
                let (ha, hb) = (&sa.body[0], &sb.body[0]);
                if (ha.x - hb.x).abs() == w - 1 || (ha.y - hb.y).abs() == h - 1 {
                    crossings += 1;
                }
            }
        }
        assert!(
            crossings > 0,
            "{name}: no snake crossed an edge in {} frames",
            fixture.frames.len()
        );
    }

    // royale + hz_castle_wall: the frame-1 wipe — hazards go from the
    // static castle count (28) to 0 (pre-shrink) to the first ring
    // (11) at frames 0-2.
    let castle = load_fixture(&dir.join("royale-hz_castle_wall_11x11_2snakes_min.json"));
    for (i, expected) in [(0usize, 28usize), (1, 0), (2, 11)] {
        assert_eq!(
            castle.frames[i].hazards.len(),
            expected,
            "royale castle frame {i}: the wipe/ring sequence"
        );
    }

    // royale + hz_hazard_pits: the pits replace the ring for one frame
    // (the map's cycle ClearHazards), and the next turn's royale stage
    // brings the ring back. Frames 0-7 hold 0, 0, 0, 11, 21, 11, 22,
    // 42 hazard entries (derived from the Go source at 11x11, shrink
    // 3, Min and Max alike) — the Go fixture is the truth.
    for name in [
        "royale-hz_hazard_pits_11x11_2snakes_min.json",
        "royale-hz_hazard_pits_11x11_2snakes_max.json",
    ] {
        let pits = load_fixture(&dir.join(name));
        let counts: Vec<usize> = (0..8).map(|i| pits.frames[i].hazards.len()).collect();
        assert_eq!(
            counts,
            vec![0, 0, 0, 11, 21, 11, 22, 42],
            "{name}: the frames 0-7 hazard sequence"
        );

        // Structural predicates, not the border test (which is false
        // after the second shrink — the ring moves inward):
        // a ring frame's hazards are duplicate-free and equal exactly
        // the cells outside one axis-aligned rectangle (frame 5, the
        // ring after the pits frame), and a pits frame's multiset is
        // the 21 pit cells (odd-x/odd-y minus the four corner-region
        // starts) repeated `layers` times (frame 4, one layer).
        let ring = &pits.frames[5].hazards;
        let ring_set: BTreeSet<(i32, i32)> = ring.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(
            ring_set.len(),
            ring.len(),
            "{name} frame 5: a ring frame is duplicate-free"
        );
        let non_hazard: BTreeSet<(i32, i32)> = (0..pits.width)
            .flat_map(|x| (0..pits.height).map(move |y| (x, y)))
            .filter(|c| !ring_set.contains(c))
            .collect();
        let (min_x, max_x) = (
            non_hazard.iter().map(|c| c.0).min().unwrap(),
            non_hazard.iter().map(|c| c.0).max().unwrap(),
        );
        let (min_y, max_y) = (
            non_hazard.iter().map(|c| c.1).min().unwrap(),
            non_hazard.iter().map(|c| c.1).max().unwrap(),
        );
        let rectangle: BTreeSet<(i32, i32)> = (min_x..=max_x)
            .flat_map(|x| (min_y..=max_y).map(move |y| (x, y)))
            .collect();
        assert_eq!(
            non_hazard, rectangle,
            "{name} frame 5: the non-hazard cells form one rectangle"
        );

        let starts = [(1, 1), (9, 1), (1, 9), (9, 9)];
        let pit_cells: Vec<(i32, i32)> = (0..pits.width)
            .flat_map(|x| (0..pits.height).map(move |y| (x, y)))
            .filter(|&(x, y)| x % 2 == 1 && y % 2 == 1 && !starts.contains(&(x, y)))
            .collect();
        assert_eq!(pit_cells.len(), 21, "{name}: 21 pit cells at 11x11");
        let mut frame4: Vec<(i32, i32)> =
            pits.frames[4].hazards.iter().map(|p| (p.x, p.y)).collect();
        let mut expected_pits = pit_cells.clone();
        frame4.sort_unstable();
        expected_pits.sort_unstable();
        assert_eq!(
            frame4, expected_pits,
            "{name} frame 4: the pits multiset (one layer, duplicates counted)"
        );

        // Liveness guard: the game was still live when the ring came
        // back (the cycle comparison is not between two dead boards).
        assert!(
            pits.frames[5]
                .snakes
                .iter()
                .any(|s| s.eliminated_cause.is_empty()),
            "{name} frame 5: a snake was alive when the ring returned"
        );
    }

    // constrictor + hz_castle_wall: the removal-before-post-hook
    // signature — `remove_food` clears all food inside the stages, so
    // only the hook's one candidate per turn is ever on the board
    // (every frame's food count is <= 1, in deliberate contrast with
    // the standard castle_wall Min long fixture, which reaches its
    // max_food 2 by frame 12). Food first exists in frame 11 (the
    // frame after the turn-10 post hook) — the >= 13-frames bound is
    // the vacuity guard (under CYCLE the game dies at turn ~4 and no
    // such frame exists).
    for name in [
        "constrictor-hz_castle_wall_11x11_2snakes_min.json",
        "constrictor-hz_castle_wall_11x11_2snakes_max.json",
    ] {
        let castle = load_fixture(&dir.join(name));
        assert!(
            castle.frames.len() >= 13,
            "{name}: too short ({}) to reach the castle food turn",
            castle.frames.len()
        );
        assert!(
            castle
                .frames
                .iter()
                .any(|f| f.turn >= 11 && !f.food.is_empty()),
            "{name}: no frame at turn >= 11 has food"
        );
        for frame in &castle.frames {
            assert!(
                frame.food.len() <= 1,
                "{name} frame {}: {} food — the cap invariant broke",
                frame.turn,
                frame.food.len()
            );
        }
    }

    // wrapped + sinkholes: an off-board hazard point (the growth
    // reaches y == 8 on an 8x8 board at cadence 1; under wrapped it
    // never damages — no head is ever off-board — but the raw point
    // is recorded).
    let sinkholes = load_fixture(&dir.join("wrapped-sinkholes_8x8_2snakes_min.json"));
    assert!(
        sinkholes.frames.iter().any(|f| f
            .hazards
            .iter()
            .any(|p| p.x < 0 || p.x >= 8 || p.y < 0 || p.y >= 8)),
        "wrapped-sinkholes: no off-board hazard point in any frame"
    );

    // solo + solo_maze: the solo game-over law — `game_over` stops
    // only at zero alive (never at one), and a `turn_limit` stop has
    // the lone snake alive.
    for name in [
        "solo-solo_maze_11x11_1snakes_min.json",
        "solo-solo_maze_11x11_1snakes_max.json",
    ] {
        let solo = load_fixture(&dir.join(name));
        let last_alive = solo
            .frames
            .last()
            .unwrap()
            .snakes
            .iter()
            .filter(|s| s.eliminated_cause.is_empty())
            .count();
        if solo.stopped == "game_over" {
            assert_eq!(
                last_alive, 0,
                "{name}: a solo game_over stop with a live snake"
            );
        } else {
            assert_eq!(solo.stopped, "turn_limit", "{name}: unexpected stop reason");
            assert_eq!(last_alive, 1, "{name}: the lone snake is alive");
        }
    }
}

/// The comparator can fail: perturb one fixture in memory — shift a
/// food point, drop a body cell from a snake, append a hazard — and
/// each perturbation must produce a mismatch. A comparator that can't
/// fail is comparing nothing.
#[test]
fn fixture_comparator_discriminates() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/maps");
    let mut fixture = load_fixture(&dir.join("standard_11x11_min.json"));
    // A frame with food and snakes to perturb.
    let frame = &mut fixture.frames[1];
    assert!(!frame.food.is_empty() && !frame.snakes[0].body.is_empty());

    // Shift one food point.
    frame.food[0] = PointJson {
        x: frame.food[0].x,
        y: frame.food[0].y + 3,
    };
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 1: food")),
        "a shifted food point must be reported: {mismatches:?}"
    );

    // Drop one body cell from one snake.
    let mut fixture = load_fixture(&dir.join("standard_11x11_min.json"));
    let frame = &mut fixture.frames[1];
    frame.snakes[0].body.pop();
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches
            .iter()
            .any(|m| m.contains("frame 1: snakes[s0]: body")),
        "a dropped body cell must be reported: {mismatches:?}"
    );

    // Append one hazard.
    let mut fixture = load_fixture(&dir.join("standard_11x11_min.json"));
    let frame = &mut fixture.frames[1];
    frame.hazards.push(PointJson { x: 0, y: 0 });
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 1: hazards")),
        "an appended hazard must be reported: {mismatches:?}"
    );

    // Flip one issued move's direction (the driver recomputes moves from
    // the CYCLE script, so this purely perturbs the recorded side).
    let mut fixture = load_fixture(&dir.join("standard_11x11_min.json"));
    let frame = &mut fixture.frames[1];
    assert!(!frame.moves.is_empty() && frame.moves[0].move_ == "up");
    frame.moves[0].move_ = "left".to_string();
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 1: moves")),
        "a flipped issued move must be reported: {mismatches:?}"
    );

    // And the unperturbed fixture is clean (both sides of the guard).
    let fixture = load_fixture(&dir.join("standard_11x11_min.json"));
    assert!(driver_matches_fixture(&fixture).is_empty());

    // Rivers discrimination: the multiset rule must pass an order-only
    // food difference and fail a real one, and the ordered-hazard check
    // must fail an order-only hazard difference. Each perturbation
    // mutates toward falsity on the other two rules — a comparator that
    // can't fail is comparing nothing.
    let name = "hz_rivers_bridges_11x11_5snakes_setup_max.json";

    // (a) Reversing a frame's food passes (the multiset rule).
    let mut fixture = load_fixture(&dir.join(name));
    let frame = &mut fixture.frames[0];
    assert!(
        frame.food.len() > 1,
        "the fixture must have food to reverse"
    );
    frame.food.reverse();
    assert!(
        driver_matches_fixture(&fixture).is_empty(),
        "reversed food order must pass for a rivers map"
    );

    // (b) Moving one food point fails (the multiset rule).
    let mut fixture = load_fixture(&dir.join(name));
    let frame = &mut fixture.frames[0];
    frame.food[0] = PointJson {
        x: frame.food[0].x,
        y: frame.food[0].y + 3,
    };
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 0: food")),
        "a moved food point must be reported: {mismatches:?}"
    );

    // (c) Swapping two hazard entries fails the ordered-hazard check
    // (the multiset hazard comparison alone would pass).
    let mut fixture = load_fixture(&dir.join(name));
    let frame = &mut fixture.frames[0];
    assert!(frame.hazards.len() > 1);
    frame.hazards.swap(0, 1);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("hazards (order)")),
        "a swapped hazard order must be reported: {mismatches:?}"
    );

    // Islands discrimination (DEV-2798) — same three shapes on an
    // islands fixture (the lg 4-snake MaxRand setup: 4 food, 101
    // hazards), each perturbation mutating toward falsity on the
    // other two rules.
    let name = "hz_islands_bridges_lg_19x19_4snakes_setup_max.json";

    // (a) Reversing frame 0's food passes (the multiset rule).
    let mut fixture = load_fixture(&dir.join(name));
    let frame = &mut fixture.frames[0];
    assert!(
        frame.food.len() > 1,
        "the fixture must have food to reverse"
    );
    frame.food.reverse();
    assert!(
        driver_matches_fixture(&fixture).is_empty(),
        "reversed food order must pass for an islands map"
    );

    // (b) Moving one food point fails (the multiset rule).
    let mut fixture = load_fixture(&dir.join(name));
    let frame = &mut fixture.frames[0];
    frame.food[0] = PointJson {
        x: frame.food[0].x,
        y: frame.food[0].y + 3,
    };
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 0: food")),
        "a moved food point must be reported: {mismatches:?}"
    );

    // (c) Swapping two hazard entries fails the ordered-hazard check
    // (the multiset hazard comparison alone would pass).
    let mut fixture = load_fixture(&dir.join(name));
    let frame = &mut fixture.frames[0];
    assert!(frame.hazards.len() > 1);
    frame.hazards.swap(0, 1);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("hazards (order)")),
        "a swapped hazard order must be reported: {mismatches:?}"
    );

    // Hazard-pits discrimination (DEV-2794): the stacked-hazard
    // multiset compare must catch (a) a removed copy of a 4-stacked
    // pit cell and (c) an added hazard entry at frame 13 (the
    // 84-entry multiset only exists there), and the exact food
    // compare must catch (b) a moved food point. Each mutation names
    // a predicate a specific compared frame exercises.
    let name = "hz_hazard_pits_11x11_cycle_min.json";

    // (a) Removing one of the 4 stacked copies of a pit cell at frame
    // 13 (84 → 83 entries) must fail the multiset hazard compare.
    let mut fixture = load_fixture(&dir.join(name));
    let frame13 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 13)
        .expect("cycle_min must reach turn 13");
    assert_eq!(frame13.hazards.len(), 84);
    frame13.hazards.remove(0);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 13: hazards")),
        "a removed stacked copy must be reported: {mismatches:?}"
    );

    // (b) Moving one food point at frame 13 must fail the food
    // compare.
    let mut fixture = load_fixture(&dir.join(name));
    let frame13 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 13)
        .expect("cycle_min must reach turn 13");
    assert!(!frame13.food.is_empty(), "frame 13 must carry food to move");
    frame13.food[0] = PointJson {
        x: frame13.food[0].x,
        y: frame13.food[0].y + 3,
    };
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 13: food")),
        "a moved food point must be reported: {mismatches:?}"
    );

    // (c) Adding one hazard entry at frame 13 must fail the multiset
    // hazard compare.
    let mut fixture = load_fixture(&dir.join(name));
    let frame13 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 13)
        .expect("cycle_min must reach turn 13");
    frame13.hazards.push(PointJson { x: 0, y: 0 });
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 13: hazards")),
        "an added hazard entry must be reported: {mismatches:?}"
    );

    // DEV-2793 discrimination — the hooks-only selection and pairing
    // logic: (1) a dropped final frame, (2) a growth frame relabeled
    // backwards across a growth boundary, (3) an appended hazard at a
    // growth frame.
    let name = "hz_grow_box_11x11_hooks_min.json";
    let pristine = load_fixture(&dir.join(name));

    // (1) Drop the last frame (the -turns frame): the selected driver
    // frames outnumber the fixture's.
    let mut fixture = load_fixture(&dir.join(name));
    let dropped = fixture.frames.pop().expect("the fixture has frames");
    assert_eq!(
        dropped.turn, fixture.turns,
        "the dropped frame was not the -turns frame — perturbation missed"
    );
    assert!(fixture.frames.len() < pristine.frames.len());
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame count")),
        "a dropped final frame must be reported: {mismatches:?}"
    );

    // (2) Delete the frame recorded at turn 12 (and its record_turns
    // entry), then relabel the frame recorded at turn 13 to turn 12:
    // the fixture claims the step-13 hazard (1,2) is present at turn
    // 12, where the driver's board has only the start (2,2) — a
    // mismatch whether the comparator pairs frames by turn value or
    // by position. (A relabel INSIDE a constant segment is vacuous —
    // hooks-only boards are frozen between growth turns; the relabel
    // must cross a growth boundary.)
    let mut fixture = load_fixture(&dir.join(name));
    let idx12 = fixture
        .frames
        .iter()
        .position(|f| f.turn == 12)
        .expect("a frame at turn 12");
    fixture.frames.remove(idx12);
    fixture.record_turns.retain(|&t| t != 12 && t != 13);
    fixture.record_turns.push(12);
    fixture.record_turns.sort_unstable();
    let relabeled = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 13)
        .expect("the turn-13 frame still to relabel");
    relabeled.turn = 12;

    // The perturbation landed (checked against the pristine fixture,
    // never assumed): record_turns changed, no frame carries turn 13
    // any more, and the relabeled frame's hazards contain (1,2).
    assert_ne!(fixture.record_turns, pristine.record_turns);
    assert!(!fixture.frames.iter().any(|f| f.turn == 13));
    assert!(
        fixture
            .frames
            .iter()
            .find(|f| f.turn == 12)
            .unwrap()
            .hazards
            .iter()
            .any(|p| (p.x, p.y) == (1, 2))
    );
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 12: hazards")),
        "a backwards-relabeled growth frame must be reported: {mismatches:?}"
    );

    // (3) Append a hazard to the frame at turn 25 (a growth frame —
    // not a constant segment, so the multiset diff is unambiguous).
    let mut fixture = load_fixture(&dir.join(name));
    let pristine25 = fixture
        .frames
        .iter()
        .find(|f| f.turn == 25)
        .expect("a frame at turn 25")
        .hazards
        .len();
    let frame25 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 25)
        .expect("a frame at turn 25");
    frame25.hazards.push(PointJson { x: 9, y: 9 });
    assert_eq!(frame25.hazards.len(), pristine25 + 1);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 25: hazards")),
        "an appended hazard must be reported: {mismatches:?}"
    );

    // DEV-2795 discrimination — the healing_pools ordered check and
    // removal invariants: (a) a swapped hazard ORDER inside the exact
    // window must fail the ordered check; (b) a re-added pool past the
    // boundary must fail the removal invariants (the frame comparator
    // skips hazards there, so the invariants are the only police);
    // (c) a double removal on a removal frame must fail them too.
    // Each perturbation lands on a predicate the pristine fixture
    // exercises (checked, never assumed).
    let name = "healing_pools_19x19_min.json";

    // (a) Swap two hazard entries at a frame inside the exact window
    // (turn 5 < 10, four pools on board).
    let mut fixture = load_fixture(&dir.join(name));
    let frame5 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 5)
        .expect("the 19x19 game must reach turn 5");
    assert_eq!(
        frame5.hazards.len(),
        4,
        "four pools before the first removal"
    );
    frame5.hazards.swap(0, 1);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("hazards (order)")),
        "a swapped hazard order inside the exact window must be reported: {mismatches:?}"
    );

    // (b) Re-add a removed pool at frame 11 (the first frame past the
    // boundary): the count must be one below frame 10's, not equal.
    let mut fixture = load_fixture(&dir.join(name));
    let readd = fixture.frames[0].hazards[0];
    let frame11 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 11)
        .expect("the 19x19 game must reach turn 11");
    assert_eq!(frame11.hazards.len(), 3, "one pool removed at frame 11");
    frame11.hazards.push(readd);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches
            .iter()
            .any(|m| m.contains("must drop the count by exactly one")),
        "a re-added pool past the boundary must be reported: {mismatches:?}"
    );

    // (c) Remove two pools at the removal frame (3 -> 1).
    let mut fixture = load_fixture(&dir.join(name));
    let frame11 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 11)
        .expect("the 19x19 game must reach turn 11");
    frame11.hazards.pop();
    frame11.hazards.pop();
    assert_eq!(frame11.hazards.len(), 1);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches
            .iter()
            .any(|m| m.contains("must drop the count by exactly one")),
        "a double removal on a removal frame must be reported: {mismatches:?}"
    );

    // And the unperturbed healing_pools fixture is clean (both sides
    // of every guard above).
    let pristine_healing = load_fixture(&dir.join(name));
    assert!(driver_matches_fixture(&pristine_healing).is_empty());

    // DEV-2148 discrimination — the castle_wall ordered-hazard and
    // exact-food rules: (a) a moved food point at the first food
    // frame (turn 11) must fail the exact food compare; (b) a swap
    // of two hazard entries whose points differ (frame 0, the first
    // wall cell with the first doubled entry) must fail the ordered
    // hazard check; (c) a dropped hazard entry must fail it too. Each
    // perturbation lands on a predicate the pristine fixture
    // exercises (checked, never assumed).
    let name = "hz_castle_wall_11x11_2snakes_hazard0_min.json";

    // (a) Move one food point at the first food frame (turn 11).
    let mut fixture = load_fixture(&dir.join(name));
    let frame11 = fixture
        .frames
        .iter_mut()
        .find(|f| f.turn == 11)
        .expect("the hazard0 game must reach turn 11");
    assert!(!frame11.food.is_empty(), "turn 11 carries food to move");
    frame11.food[0] = PointJson {
        x: frame11.food[0].x + 2,
        y: frame11.food[0].y + 2,
    };
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches.iter().any(|m| m.contains("frame 11: food")),
        "a moved food point must be reported: {mismatches:?}"
    );

    // (b) Swap two hazard entries whose points differ at frame 0 —
    // the first wall cell (2,2) with the first doubled entry (2,4).
    let mut fixture = load_fixture(&dir.join(name));
    let frame0 = &mut fixture.frames[0];
    assert_eq!(frame0.hazards.len(), 28);
    assert_ne!(
        (frame0.hazards[0].x, frame0.hazards[0].y),
        (frame0.hazards[20].x, frame0.hazards[20].y),
        "the swapped entries must differ (a vacuous swap can't fail)"
    );
    assert_eq!((frame0.hazards[0].x, frame0.hazards[0].y), (2, 2));
    assert_eq!((frame0.hazards[20].x, frame0.hazards[20].y), (2, 4));
    frame0.hazards.swap(0, 20);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches
            .iter()
            .any(|m| m.contains("frame 0: hazards (order)")),
        "a swapped hazard order must be reported: {mismatches:?}"
    );

    // (c) Drop one hazard entry at frame 0.
    let mut fixture = load_fixture(&dir.join(name));
    let frame0 = &mut fixture.frames[0];
    frame0.hazards.remove(0);
    assert_eq!(frame0.hazards.len(), 27);
    let mismatches = driver_matches_fixture(&fixture);
    assert!(
        mismatches
            .iter()
            .any(|m| m.contains("frame 0: hazards (order)")),
        "a dropped hazard entry must be reported: {mismatches:?}"
    );

    // And the unperturbed castle_wall fixture is clean (both sides of
    // the guards above).
    let pristine_castle = load_fixture(&dir.join(name));
    assert!(driver_matches_fixture(&pristine_castle).is_empty());

    // And the unperturbed grow hooks fixture is clean too (DEV-2795
    // review carryover — the pristine side of the DEV-2793 guards
    // above; `pristine` is that block's binding).
    assert!(driver_matches_fixture(&pristine).is_empty());
}

/// Event-coverage assertions: each fixture actually exercises the
/// behavior class it exists for.
#[test]
fn fixtures_cover_their_event_classes() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/maps");

    // standard_max: chance spawns fire under MaxRand (100 − 99 = 1 < 15
    // every turn) — the food count grows across frames and the final
    // count exceeds frame 0's.
    let max = load_fixture(&dir.join("standard_11x11_max.json"));
    let first = max.frames[0].food.len();
    let last = max.frames.last().unwrap().food.len();
    assert!(
        last > first,
        "standard_max: final food {last} must exceed frame 0's {first} \
         (chance spawning must fire under MaxRand)"
    );

    // The 12-snake fixture's frame 0 carries exactly 12 snakes and 13
    // food (12 per-snake + center; 11x11 is not a small board) — Go's
    // output is truth.
    let twelve = load_fixture(&dir.join("standard_11x11_12snakes_min.json"));
    assert_eq!(twelve.frames[0].snakes.len(), 12);
    assert_eq!(twelve.frames[0].food.len(), 13);

    // royale_min: non-empty hazards by frame turn 25 (the first
    // shrink), and the game ends in hazard deaths.
    let royale = load_fixture(&dir.join("royale_11x11_min.json"));
    let frame25 = royale
        .frames
        .iter()
        .find(|f| f.turn == 25)
        .expect("royale fixture must reach turn 25");
    assert!(
        !frame25.hazards.is_empty(),
        "royale: first shrink at turn 25 must place hazards"
    );
    assert_eq!(royale.stopped, "game_over");
    assert!(
        royale
            .frames
            .iter()
            .any(|f| { f.snakes.iter().any(|s| s.eliminated_cause == "hazard") }),
        "royale: at least one snake must die of hazard damage"
    );

    // empty: zero food in every frame (Go's EmptyMap.PostUpdateBoard is
    // a no-op).
    let empty = load_fixture(&dir.join("empty_11x11_min.json"));
    assert!(empty.frames.iter().all(|f| f.food.is_empty()));

    // snail: at least one frame contains an off-board hazard point
    // (y >= height, pending-tail bookkeeping) AND a stacked on-board
    // point (on-board multiset count > 1) — the moving parts the
    // multiset comparison exists for. The stack check counts only
    // on-board points: off-board pending-tail bookkeeping cells are
    // not "stacked on-board hazards", and counting them made this
    // assertion pass for the wrong reason (arena#377 carry-over).
    let snail = load_fixture(&dir.join("snail_mode_11x11_min.json"));
    let height = snail.height;
    let width = snail.width;
    let mut found_off_board = false;
    let mut found_stack = false;
    for f in &snail.frames {
        if f.hazards.iter().any(|p| p.y >= height) {
            found_off_board = true;
        }
        let mut counts: BTreeMap<(i32, i32), usize> = BTreeMap::new();
        for p in &f.hazards {
            if 0 <= p.y && p.y < height && 0 <= p.x && p.x < width {
                *counts.entry((p.x, p.y)).or_insert(0) += 1;
            }
        }
        if counts.values().any(|&c| c > 1) {
            found_stack = true;
        }
    }
    assert!(
        found_off_board,
        "snail: no off-board pending tail in any frame"
    );
    assert!(found_stack, "snail: no stacked hazard point in any frame");

    // DEV-2789 event classes — the new board shapes carry the placement
    // behaviors this task ported (Go's output is truth):
    //
    // 7x7 with 12 snakes: random placement (12 heads, all on even
    // squares) + small-board fixed food (center only).
    let seven = load_fixture(&dir.join("standard_7x7_12snakes_min.json"));
    let frame0 = &seven.frames[0];
    assert_eq!(frame0.snakes.len(), 12);
    assert_eq!(frame0.food.len(), 1);
    assert_eq!((frame0.food[0].x, frame0.food[0].y), (3, 3));
    assert!(
        frame0
            .snakes
            .iter()
            .all(|s| (s.body[0].x + s.body[0].y) % 2 == 0)
    );

    // 3x3 with 2 snakes: random placement on the tiny board, random
    // initial food, and the game ends (game_over) — not a turn limit.
    let tiny = load_fixture(&dir.join("standard_3x3_min.json"));
    assert_eq!(tiny.stopped, "game_over");
    assert_eq!(tiny.frames[0].snakes.len(), 2);
    assert!(!tiny.frames[0].food.is_empty());

    // Non-square: the 19x11 and 11x19 fixtures carry width != height
    // (and their frame-0 snake sets differ — the boards are genuinely
    // different, not one shape rendered twice).
    let w19 = load_fixture(&dir.join("standard_19x11_min.json"));
    let h19 = load_fixture(&dir.join("standard_11x19_min.json"));
    assert_ne!(w19.width, w19.height);
    assert_ne!(h19.width, h19.height);
    assert_eq!(w19.width, 19);
    assert_eq!(w19.height, 11);
    assert_eq!(h19.width, 11);
    assert_eq!(h19.height, 19);

    // 8x8 with 4 snakes: fixed placement + fixed food on an even-size
    // square board (4 per-snake + center = 5 food, 4 distinct heads).
    let even = load_fixture(&dir.join("standard_8x8_min.json"));
    let frame0 = &even.frames[0];
    assert_eq!(frame0.snakes.len(), 4);
    assert_eq!(frame0.food.len(), 5);
    let mut heads: Vec<(i32, i32)> = frame0
        .snakes
        .iter()
        .map(|s| (s.body[0].x, s.body[0].y))
        .collect();
    heads.sort();
    heads.dedup();
    assert_eq!(heads.len(), 4);

    // Elimination coverage: the CYCLE script never eliminates under
    // standard/empty rules, so royale, snail and the 12-snake fixture
    // carry the terminal transitions (go_slug causes in the frames).
    let mut causes: Vec<String> = Vec::new();
    for name in [
        "royale_11x11_min.json",
        "snail_mode_11x11_min.json",
        "standard_11x11_12snakes_min.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        for f in &fixture.frames {
            for s in &f.snakes {
                if !s.eliminated_cause.is_empty() {
                    causes.push(s.eliminated_cause.clone());
                }
            }
        }
    }
    assert!(
        !causes.is_empty(),
        "royale/snail/12-snake fixtures must exercise eliminations"
    );
    assert!(
        causes.iter().any(|c| c != "hazard"),
        "besides hazard deaths, the crowded 12-snake board must produce \
         collision eliminations (got {causes:?})"
    );

    // DEV-2791 event classes — the static hazard-map fixtures (checked
    // against the loaded fixture JSON, before the driver comparison, so
    // a generator regression can't silently degrade the set):
    //
    // Every hz setup fixture: exactly one frame (turn 0), stopped at
    // the turn limit (both loops exit before the game-over check), and
    // a non-empty hazard list.
    let hz_setup_files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .filter(|f| f.starts_with("hz_") && f.contains("_setup_min"))
        // `hz_hazard_pits` lays NO hazards at setup (its first fill is in
        // the post hook) and has its own block below — exclude it from
        // this "hazards laid at setup" class.
        .filter(|f| !f.starts_with("hz_hazard_pits"))
        .collect();
    assert_eq!(
        hz_setup_files.len(),
        55,
        "expected 55 hz setup fixtures (30 sweep + 9 any-size + 10 rivers + 6 islands)"
    );
    for file in &hz_setup_files {
        let fixture = load_fixture(&dir.join(file));
        assert_eq!(
            fixture.frames.len(),
            1,
            "{file}: a setup fixture records exactly the setup frame"
        );
        assert_eq!(fixture.frames[0].turn, 0, "{file}");
        assert_eq!(fixture.stopped, "turn_limit", "{file}");
        assert!(
            !fixture.frames[0].hazards.is_empty(),
            "{file}: the map's hazards must be laid at setup"
        );
    }

    // The three 11x11 game fixtures end in game_over with at least one
    // eliminated snake (the CYCLE-walking MinRand snakes start on
    // hazards and die of hazard damage — turns 9/9/24).
    for name in [
        "hz_inner_wall_11x11_min.json",
        "hz_rings_11x11_min.json",
        "hz_columns_11x11_min.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.stopped, "game_over", "{name}");
        assert!(
            fixture
                .frames
                .iter()
                .any(|f| f.snakes.iter().any(|s| !s.eliminated_cause.is_empty())),
            "{name}: at least one snake must be eliminated"
        );
    }

    // The static property that defines these maps: every frame of every
    // hz game fixture has a hazard multiset equal to frame 0's (a future
    // regression that mutates hazards mid-game trips this).
    for name in [
        "hz_inner_wall_11x11_min.json",
        "hz_rings_11x11_min.json",
        "hz_columns_11x11_min.json",
        "hz_columns_11x11_max.json",
        "hz_columns_19x19_16snakes_min.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        let frame0: Vec<(i32, i32)> = fixture.frames[0]
            .hazards
            .iter()
            .map(|p| (p.x, p.y))
            .collect();
        for f in &fixture.frames[1..] {
            let hazards: Vec<(i32, i32)> = f.hazards.iter().map(|p| (p.x, p.y)).collect();
            assert_eq!(
                hazards, frame0,
                "{name} frame {}: static hazards mutated",
                f.turn
            );
        }
    }

    // The maps' player ceiling through DEV-2788's distributed
    // placement: 16 snakes place on 19x19.
    let sixteen = load_fixture(&dir.join("hz_columns_19x19_16snakes_min.json"));
    assert_eq!(sixteen.frames[0].snakes.len(), 16);

    // The EliminationCause::Hazard -> "hazard" go_slug mapping, pinned
    // through fixtures: at least one hz game-fixture death is a hazard
    // death (under MinRand the CYCLE snakes die of hazard damage).
    let hazard_deaths = [
        "hz_inner_wall_11x11_min.json",
        "hz_rings_11x11_min.json",
        "hz_columns_11x11_min.json",
    ]
    .iter()
    .any(|name| {
        let fixture = load_fixture(&dir.join(name));
        fixture
            .frames
            .iter()
            .any(|f| f.snakes.iter().any(|s| s.eliminated_cause == "hazard"))
    });
    assert!(
        hazard_deaths,
        "the hz game fixtures must contain at least one hazard elimination"
    );

    // hz_rings reads its ring bound from width only: 19x11 (four rings,
    // 108 hazards) and 11x19 (two rings, 80 hazards) legitimately differ
    // — assert each against Go's output, never one against the other.
    let wide = load_fixture(&dir.join("hz_rings_19x11_setup_min.json"));
    assert_eq!(wide.frames[0].hazards.len(), 108);
    let tall = load_fixture(&dir.join("hz_rings_11x19_setup_min.json"));
    assert_eq!(tall.frames[0].hazards.len(), 80);

    // DEV-2797 event classes — the rivers fixtures (checked against the
    // loaded fixture JSON, like the hz block above, so a generator
    // regression can't silently degrade the set):
    //
    // The 30-turn 2-snake MaxRand game: chance spawns fire every turn
    // (100 − 99 = 1 < 15), so the food count grows — and the growth is
    // hazard-excluding (the map's per-turn food rule): every food point
    // in every frame is off the rivers, while the board fills up.
    let rivers_max = load_fixture(&dir.join("hz_rivers_bridges_11x11_2snakes_max.json"));
    let first = rivers_max.frames[0].food.len();
    let last = rivers_max.frames.last().unwrap().food.len();
    assert!(
        last > first,
        "rivers_max: final food {last} must exceed frame 0's {first} \
         (chance spawning must fire under MaxRand)"
    );
    for f in &rivers_max.frames {
        for p in &f.food {
            assert!(
                !f.hazards.contains(p),
                "rivers_max frame {}: food ({}, {}) is on a hazard",
                f.turn,
                p.x,
                p.y
            );
        }
    }

    // The 150-turn 8-snake MinRand game ends in eliminations — the
    // terminal transitions a setup sweep can't see. Asserted from the
    // fixture data so the property can't silently disappear on
    // regeneration.
    let rivers_long = load_fixture(&dir.join("hz_rivers_bridges_11x11_8snakes_min.json"));
    assert_eq!(rivers_long.stopped, "game_over");
    assert!(
        rivers_long
            .frames
            .iter()
            .any(|f| f.snakes.iter().any(|s| !s.eliminated_cause.is_empty())),
        "rivers_8snakes: at least one snake must be eliminated"
    );

    // DEV-2798 event classes — the islands fixtures (checked against
    // the loaded fixture JSON, like the blocks above, so a generator
    // regression can't silently degrade the set):
    //
    // The MaxRand game's chance spawns fire every turn (100 − 99 = 1
    // < 15), so the food count grows — and the growth is
    // hazard-excluding (the family hook): every food point in every
    // frame is off the islands, while the board fills up.
    let islands_max = load_fixture(&dir.join("hz_islands_bridges_11x11_2snakes_max.json"));
    let first = islands_max.frames[0].food.len();
    let last = islands_max.frames.last().unwrap().food.len();
    assert!(
        last > first,
        "islands_max: final food {last} must exceed frame 0's {first} \
         (chance spawning must fire under MaxRand)"
    );

    // Every islands game fixture: food never intersects hazards in any
    // frame (the post hook's hazard-excluding spawn).
    for name in [
        "hz_islands_bridges_11x11_2snakes_max.json",
        "hz_islands_bridges_11x11_4snakes_min.json",
        "hz_islands_bridges_lg_19x19_16snakes_min.json",
        "hz_islands_bridges_lg_19x19_4snakes_max.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        for f in &fixture.frames {
            for p in &f.food {
                assert!(
                    !f.hazards.contains(p),
                    "{name} frame {}: food ({}, {}) is on a hazard",
                    f.turn,
                    p.x,
                    p.y
                );
            }
        }
    }

    // The 16-snake lg fixture: frame 0 carries exactly 16 snakes (the
    // map's own start positions — the player ceiling), and the
    // 150-turn MinRand games end in eliminations (medium 4-snake and
    // lg 16-snake: hazard deaths + starvation, the terminal
    // transitions a setup sweep can't see).
    let islands_sixteen = load_fixture(&dir.join("hz_islands_bridges_lg_19x19_16snakes_min.json"));
    assert_eq!(islands_sixteen.frames[0].snakes.len(), 16);
    for name in [
        "hz_islands_bridges_11x11_4snakes_min.json",
        "hz_islands_bridges_lg_19x19_16snakes_min.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.stopped, "game_over", "{name}");
        assert!(
            fixture
                .frames
                .iter()
                .any(|f| f.snakes.iter().any(|s| !s.eliminated_cause.is_empty())),
            "{name}: at least one snake must be eliminated"
        );
    }

    // DEV-2794 event classes — the hazard_pits fixtures (checked
    // against the loaded fixture JSON like the blocks above, so a
    // generator regression can't silently degrade the set):
    //
    // The three setup fixtures: exactly one frame at turn 0, stopped
    // at the turn limit, EMPTY hazards (Go's SetupBoard never calls
    // AddHazardPits — the first fill is in the post hook), and the
    // per-snake food counts (3 for 2 snakes, 5 for 4).
    for (name, snakes, food) in [
        ("hz_hazard_pits_11x11_setup_min.json", 2, 3),
        ("hz_hazard_pits_11x11_setup_max.json", 2, 3),
        ("hz_hazard_pits_11x11_4snakes_setup_min.json", 4, 5),
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.frames.len(), 1, "{name}");
        assert_eq!(fixture.frames[0].turn, 0, "{name}");
        assert_eq!(fixture.stopped, "turn_limit", "{name}");
        assert!(
            fixture.frames[0].hazards.is_empty(),
            "{name}: no hazards at setup — the first fill is in the post hook"
        );
        assert_eq!(fixture.frames[0].snakes.len(), snakes, "{name}");
        assert_eq!(fixture.frames[0].food.len(), food, "{name}");
        // Starts are on the four corner-region cells — a distinct
        // subset of size `snakes` (the shuffle only reorders).
        let heads: BTreeSet<(i32, i32)> = fixture.frames[0]
            .snakes
            .iter()
            .map(|s| (s.body[0].x, s.body[0].y))
            .collect();
        let starts: BTreeSet<(i32, i32)> = [(1, 1), (9, 1), (1, 9), (9, 9)].into_iter().collect();
        assert_eq!(heads.len(), snakes, "{name}");
        assert!(
            heads.is_subset(&starts),
            "{name}: heads {heads:?} not a subset of the start positions"
        );
    }

    // The cycle table under shrink 3 (Min and Max, plus the solo
    // variant): hazard counts at turns 4/7/10/13/16/19/22/25 are
    // exactly 21/42/63/84/84/84/0/21, and at turn 13 (4 layers) every
    // distinct pit cell appears exactly 4 times — the stacking pin.
    // The loud frame lookup fails if the frame is missing.
    let cycle_counts: [(i32, usize); 8] = [
        (4, 21),
        (7, 42),
        (10, 63),
        (13, 84),
        (16, 84),
        (19, 84),
        (22, 0),
        (25, 21),
    ];
    for name in [
        "hz_hazard_pits_11x11_cycle_min.json",
        "hz_hazard_pits_11x11_cycle_max.json",
        "hz_hazard_pits_11x11_1snake_cycle_min.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        for (turn, count) in cycle_counts {
            let frame = fixture
                .frames
                .iter()
                .find(|f| f.turn == turn)
                .unwrap_or_else(|| panic!("{name}: no frame at turn {turn}"));
            assert_eq!(
                frame.hazards.len(),
                count,
                "{name} turn {turn}: hazard multiset size"
            );
        }
        let frame13 = fixture
            .frames
            .iter()
            .find(|f| f.turn == 13)
            .unwrap_or_else(|| panic!("{name}: no frame at turn 13"));
        let mut counts: BTreeMap<(i32, i32), usize> = BTreeMap::new();
        for p in &frame13.hazards {
            *counts.entry((p.x, p.y)).or_insert(0) += 1;
        }
        assert_eq!(counts.len(), 21, "{name}: distinct pit cells at 4 layers");
        assert!(
            counts.values().all(|&c| c == 4),
            "{name}: every pit cell appears exactly 4 times (uniform stacking)"
        );
        // The schedule invariant: the hazard count changes only
        // between frames T-1 → T where (T-1) % 3 == 0 (an off-schedule
        // change is a port bug — the wrong turn keyed off, or a wrong
        // cycle step).
        for pair in fixture.frames.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            if before.hazards.len() != after.hazards.len() {
                assert_eq!(
                    (after.turn - 1) % 3,
                    0,
                    "{}: hazard count changed {}→{} off-schedule",
                    name,
                    before.turn,
                    after.turn
                );
            }
        }
        assert_eq!(fixture.stopped, "turn_limit", "{name}");
    }

    // The solo cycle variant: exactly one snake in every frame and 2
    // food at setup (1 per-snake + the center).
    let solo = load_fixture(&dir.join("hz_hazard_pits_11x11_1snake_cycle_min.json"));
    assert!(solo.frames.iter().all(|f| f.snakes.len() == 1));
    assert_eq!(solo.frames[0].food.len(), 2);

    // The long starvation game (shrink 25): game_over with both snakes
    // out-of-health, and the hazard count is non-decreasing (the
    // 4-phase fill — 21 at turn 26, 42 at 51, 63 at 76, 84 until the
    // end; the count never drops inside 110 turns).
    let long = load_fixture(&dir.join("hz_hazard_pits_11x11_long_min.json"));
    assert_eq!(long.stopped, "game_over");
    assert!(long.frames.iter().any(|f| {
        f.snakes
            .iter()
            .any(|s| s.eliminated_cause == "out-of-health")
    }));
    let hazard_counts: Vec<usize> = long.frames.iter().map(|f| f.hazards.len()).collect();
    assert!(
        hazard_counts.windows(2).all(|w| w[0] <= w[1]),
        "long fixture: hazard count must be non-decreasing (4-phase fill)"
    );

    // DEV-2793 event classes — the growing hazard map (checked against
    // the loaded fixture JSON like the blocks above, so a generator
    // regression can't silently degrade the set):
    //
    // The hooks-only files: empty at turn 0, exactly one raw hazard at
    // turn 1, and a monotone-with-exact-steps progression between the
    // recorded frames — every adjacent recorded pair either grows
    // strictly (a scheduled 12-turn step crossed, before-count below
    // the terminal count) or is exactly equal (a constant segment, or
    // the full board's no-op), and a pair with NO scheduled turn
    // strictly between its endpoints must be equal (nothing may be
    // added off-schedule between recorded frames). The terminal count
    // is W*H (grow has no off-board quirk), reached exactly at frame
    // F = 12*(W+H-2)+1 — frame F-1 is below it — and the final frame
    // (the -turns value, one full period past full) holds it unchanged
    // with no duplicate on-board points.
    let grow_hooks: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .filter(|f| f.starts_with("hz_grow_box_") && f.contains("_hooks_"))
        .collect();
    assert_eq!(
        grow_hooks.len(),
        19,
        "expected 19 grow_box hooks-only fixtures (10 odd Min + 11x11 Max + 8 any-size)"
    );
    for file in &grow_hooks {
        let fixture = load_fixture(&dir.join(file));
        assert!(fixture.hooks_only, "{file}");
        assert!(!fixture.record_turns.is_empty(), "{file}");
        let (w, h) = (fixture.width, fixture.height);
        let terminal = (w * h) as usize;
        let full_turn = 12 * (w + h - 2) + 1;
        assert_eq!(
            fixture.turns,
            full_turn + 12,
            "{file}: -turns is one full period past full"
        );

        let frame = |t: i32| {
            fixture
                .frames
                .iter()
                .find(|f| f.turn == t)
                .unwrap_or_else(|| panic!("{file}: no frame at turn {t}"))
        };
        let count = |t: i32| frame(t).hazards.len();

        assert_eq!(count(0), 0, "{file}: no hazards at setup");
        assert_eq!(count(1), 1, "{file}: the start point at turn 1");
        assert_eq!(
            count(full_turn),
            terminal,
            "{file}: full at exactly 12*(W+H-2)+1"
        );
        assert!(
            count(full_turn - 1) < terminal,
            "{file}: frame F-1 is below the terminal count"
        );

        // The progression over the RECORDED turns (frame 0, the
        // record_turns entries, the final -turns frame). A pair either
        // crosses a scheduled 12-turn step (a turn t with (t-1)%12 == 0
        // inside (a, b]) — then it grows strictly while below the
        // terminal count and holds exactly at it (the full board's
        // no-op) — or crosses none, and the count must be exactly equal
        // (nothing may be added off-schedule between recorded frames).
        let mut recorded: Vec<i32> = vec![0];
        recorded.extend(&fixture.record_turns);
        recorded.push(fixture.turns);
        assert!(
            recorded.windows(2).all(|w| w[0] < w[1]),
            "{file}: recorded turns not strictly increasing"
        );
        for pair in recorded.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let (before, after) = (count(a), count(b));
            let crossed = (a + 1..=b).any(|t| (t - 1) % 12 == 0);
            if crossed {
                if before < terminal {
                    assert!(
                        after > before,
                        "{}: no growth across turns {a} -> {b} \
                         (before-count {before} < terminal {terminal})",
                        file
                    );
                } else {
                    assert_eq!(
                        after, before,
                        "{}: grew past full between turns {a} and {b}",
                        file
                    );
                }
            } else {
                assert_eq!(
                    before, after,
                    "{}: count changed {before} -> {after} with no scheduled \
                     turn between turns {a} and {b}",
                    file
                );
            }
        }

        // The final frame: no duplicate on-board points, the terminal
        // on-board count (grow's points are always on-board).
        let last = fixture.frames.last().unwrap();
        assert_eq!(last.turn, fixture.turns, "{file}");
        let on_board: Vec<(i32, i32)> = last
            .hazards
            .iter()
            .filter(|p| 0 <= p.x && p.x < w && 0 <= p.y && p.y < h)
            .map(|p| (p.x, p.y))
            .collect();
        assert_eq!(on_board.len(), terminal, "{file}: terminal on-board count");
        let mut unique = on_board.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            on_board.len(),
            "{file}: duplicate on-board hazards"
        );
    }

    // The game fixtures: the Min game ends in a hazard elimination; the
    // Max game runs to the turn limit with growth at every scheduled
    // turn it covers (1, 13, 25, 37).
    let grow_min = load_fixture(&dir.join("hz_grow_box_11x11_min.json"));
    assert_eq!(grow_min.stopped, "game_over");
    assert!(
        grow_min
            .frames
            .iter()
            .any(|f| f.snakes.iter().any(|s| s.eliminated_cause == "hazard")),
        "grow_min: at least one snake must die of hazard damage"
    );
    let grow_max = load_fixture(&dir.join("hz_grow_box_11x11_max.json"));
    assert_eq!(grow_max.stopped, "turn_limit");
    for t in [1, 13, 25, 37] {
        let before = grow_max
            .frames
            .iter()
            .find(|f| f.turn == t - 1)
            .unwrap_or_else(|| panic!("grow_max: no frame at turn {}", t - 1));
        let after = grow_max
            .frames
            .iter()
            .find(|f| f.turn == t)
            .unwrap_or_else(|| panic!("grow_max: no frame at turn {t}"));
        assert!(
            after.hazards.len() > before.hazards.len(),
            "grow_max: no raw-count increase at frame {t}"
        );
    }

    // DEV-2815 event classes — the expanding hazard maps (same
    // checked-against-loaded-JSON shape, so a generator regression
    // can't silently degrade the set):
    //
    // The hooks-only files (38: 10 odd Min + 11x11 Max + 8 any-size
    // per map): empty at turn 0, exactly one RAW hazard at turn 1, and
    // a monotone progression between the recorded pairs — every
    // adjacent recorded pair either grows strictly (a scheduled growth
    // turn crossed, before-count below the terminal count), holds
    // exactly (a constant segment, or the full board's no-op), or, for
    // box files whose frame-1 start is off the board (the 19x11 Max
    // file, whose rings 1-6 are entirely off-board), merely never
    // drops (`>=` — the one documented exception). The terminal raw
    // counts: box `W*H` (on-board start) or `W*H + 1` (off-board —
    // the raw-length full check counts the off-board start); scatter
    // `W*H` always, with on-board `W*H - 1` when the start is off the
    // board (one cell never fills). One known square-board equality
    // pair: 5x5 `hz_expand_box` MinRand is full at frame 41, so its
    // (60,61) pair is an equality pair (verified against Go: raw 25 at
    // both 60 and 61 — the full check returns before drawing ring 3,
    // which is empty anyway); 5x5 MaxRand's frame 61 is the full step
    // and stays strict. The final frame (the -turns value, at least a
    // full growth period past full) holds the terminal counts with no
    // duplicate on-board points — the "already full / out of rings"
    // no-op pin. The two 19x11 Max files are the ones with off-board
    // starts, and must take the quirk branches.
    let mut expand_hooks: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .filter(|f| f.starts_with("hz_expand_") && f.contains("_hooks_"))
        .collect();
    expand_hooks.sort();
    assert_eq!(
        expand_hooks.len(),
        38,
        "expected 38 expanding hooks-only fixtures (2 x (10 odd Min + 11x11 Max + 8 any-size))"
    );
    let mut off_board_files: Vec<&str> = Vec::new();
    for file in &expand_hooks {
        let fixture = load_fixture(&dir.join(file));
        assert!(fixture.hooks_only, "{file}");
        assert!(!fixture.record_turns.is_empty(), "{file}");
        let (w, h) = (fixture.width, fixture.height);
        let is_box = file.starts_with("hz_expand_box_");
        let every = if is_box { 20 } else { 2 };

        let frame = |t: i32| {
            fixture
                .frames
                .iter()
                .find(|f| f.turn == t)
                .unwrap_or_else(|| panic!("{file}: no frame at turn {t}"))
        };
        let count = |t: i32| frame(t).hazards.len();

        // The start point from frame 1 (raw — off-board on 19x11 Max).
        let start = {
            let p = &frame(1).hazards[0];
            (p.x, p.y)
        };
        let start_on_board = 0 <= start.0 && start.0 < w && 0 <= start.1 && start.1 < h;
        if !start_on_board {
            off_board_files.push(file);
            // Only possible when H < W: startY is drawn from Width's range.
            assert!(h < w, "{file}: off-board start on a tall board?");
        }
        let cells = (w * h) as usize;
        let terminal_raw = if is_box {
            cells + usize::from(!start_on_board)
        } else {
            cells
        };
        let terminal_on_board = cells - usize::from(!is_box && !start_on_board);

        // The full turn (box: 20*maxdist+1 over on-board cells; scatter:
        // 2*W*H-1) and the one-period-past-full -turns value.
        let max_dist = (0..w)
            .flat_map(|x| (0..h).map(move |y| (start.0 - x).abs().max((start.1 - y).abs())))
            .max()
            .unwrap();
        let full_turn = if is_box {
            20 * max_dist + 1
        } else {
            2 * (w * h) - 1
        };
        assert!(
            fixture.turns >= full_turn + every,
            "{file}: -turns {} is not a full growth period past full ({full_turn})",
            fixture.turns
        );

        assert_eq!(count(0), 0, "{file}: no hazards at setup");
        assert_eq!(count(1), 1, "{file}: the start point at turn 1");

        // The progression over the RECORDED turns (frame 0, the
        // record_turns entries, the final -turns frame), mirroring the
        // grow_box block: a pair either crosses a scheduled growth
        // turn — then it grows strictly while below the terminal count
        // and holds exactly at it (the box's off-board-start exception
        // aside), or crosses none and the count must be exactly equal
        // (nothing added off-schedule between recorded frames).
        let mut recorded: Vec<i32> = vec![0];
        recorded.extend(&fixture.record_turns);
        recorded.push(fixture.turns);
        assert!(
            recorded.windows(2).all(|p| p[0] < p[1]),
            "{file}: recorded turns not strictly increasing"
        );
        for pair in recorded.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let (before, after) = (count(a), count(b));
            let crossed = (a + 1..=b).any(|t| (t - 1) % every == 0);
            if crossed {
                if before >= terminal_raw {
                    assert_eq!(
                        after, before,
                        "{file}: grew past full between turns {a} and {b}"
                    );
                } else if is_box && !start_on_board {
                    // The documented exception: the box's early rings
                    // can be entirely off-board (19x11 Max: raw stays 1
                    // through frame 121).
                    assert!(
                        after >= before,
                        "{file}: hazard count dropped {before} -> {after} \
                         across turns {a} -> {b}"
                    );
                } else {
                    assert!(
                        after > before,
                        "{file}: no growth across turns {a} -> {b} \
                         (before-count {before} < terminal {terminal_raw})"
                    );
                }
            } else {
                assert_eq!(
                    before, after,
                    "{file}: count changed {before} -> {after} with no scheduled \
                     turn between turns {a} and {b}"
                );
            }
        }

        // The final frame: no duplicate on-board points, the terminal
        // on-board count, the terminal raw count (the full / out-of-
        // rings no-op pin — a map that kept growing would exceed it).
        let last = fixture.frames.last().unwrap();
        assert_eq!(last.turn, fixture.turns, "{file}");
        let on_board: Vec<(i32, i32)> = last
            .hazards
            .iter()
            .filter(|p| 0 <= p.x && p.x < w && 0 <= p.y && p.y < h)
            .map(|p| (p.x, p.y))
            .collect();
        assert_eq!(
            on_board.len(),
            terminal_on_board,
            "{file}: terminal on-board count"
        );
        assert_eq!(
            last.hazards.len(),
            terminal_raw,
            "{file}: terminal raw count"
        );
        let mut unique = on_board.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            on_board.len(),
            "{file}: duplicate on-board hazards"
        );
    }
    // The off-board-start quirk is exercised, and only by the two
    // 19x11 MaxRand files.
    assert_eq!(
        off_board_files,
        [
            "hz_expand_box_19x11_hooks_max.json",
            "hz_expand_scatter_19x11_hooks_max.json"
        ],
        "the off-board-start quirk files"
    );

    // The expanding game fixtures: every `game_over` game ends in a
    // hazard elimination (the terminal transition — keep at least one
    // per map); the box Max game grows at frames 21, 41 and 61 (the
    // game ends at turn 66, so frame 61 exists); the 16-snake game's
    // frame 0 carries 16 snakes.
    for map_id in ["hz_expand_box", "hz_expand_scatter"] {
        let game = load_fixture(&dir.join(format!("{map_id}_11x11_min.json")));
        assert_eq!(game.stopped, "game_over", "{map_id} min game");
        assert!(
            game.frames
                .iter()
                .any(|f| f.snakes.iter().any(|s| s.eliminated_cause == "hazard")),
            "{map_id} min game: at least one snake must die of hazard damage"
        );
    }
    let expand_box_max = load_fixture(&dir.join("hz_expand_box_11x11_max.json"));
    assert_eq!(expand_box_max.stopped, "game_over");
    for t in [21, 41, 61] {
        let before = expand_box_max
            .frames
            .iter()
            .find(|f| f.turn == t - 1)
            .unwrap_or_else(|| panic!("expand_box max: no frame at turn {}", t - 1));
        let after = expand_box_max
            .frames
            .iter()
            .find(|f| f.turn == t)
            .unwrap_or_else(|| panic!("expand_box max: no frame at turn {t}"));
        assert!(
            after.hazards.len() > before.hazards.len(),
            "expand_box max: no raw-count increase at frame {t}"
        );
    }
    let sixteen = load_fixture(&dir.join("hz_expand_scatter_19x19_16snakes_min.json"));
    assert_eq!(sixteen.stopped, "turn_limit");
    assert_eq!(sixteen.frames[0].snakes.len(), 16);

    // DEV-2792 event classes — the dynamic hazard maps (checked
    // against the loaded fixture JSON like the blocks above, so a
    // generator regression can't silently degrade the set):
    //
    // Every frame-lookup helper fails loudly when the frame is
    // missing (a silently-absent frame would be a vacuous pass).
    fn frame_at<'a>(file: &str, fixture: &'a FixtureJson, k: i32) -> &'a FrameJson {
        fixture
            .frames
            .iter()
            .find(|f| f.turn == k)
            .unwrap_or_else(|| {
                panic!(
                    "fixture {file} ended at turn {} before the asserted turn {k}",
                    fixture.frames.last().unwrap().turn
                )
            })
    }

    // DEV-2800: decode a solo_maze frame's row-0 hazard bits (MSB at
    // x = 0) back to the level — the map's on-board state.
    fn decoded_level(frame: &FrameJson, width: i32) -> i64 {
        let mut value: i64 = 0;
        for x in 0..width {
            let one = frame.hazards.iter().any(|p| p.x == x && p.y == 0);
            value = value * 2 + i64::from(one);
        }
        value
    }

    // The 27 sweep/any-size fixtures (20 square sweep + 7 any-size):
    // frame 0 starts clean (dynamic maps lay no hazards at setup),
    // the first-spawn frame carries exactly 1 hazard (turn 3 spiral /
    // turn 2 scatter), and the hazard count is non-decreasing,
    // increases only on schedule turns, and by at most 1 per step.
    // Go's recorded truth, kept as truth: the two non-square SPIRAL
    // games (19x11, 11x19) die in a mutual head-collision at turn 2 —
    // before the first spawn — so their pin is the turn-2 frame still
    // being clean plus `game_over` at exactly turn 2 (never a silent
    // skip of the turn-3 assertion).
    let sweep_files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .filter(|f| {
            (f.starts_with("hz_spiral_") || f.starts_with("hz_scatter_")) && f.contains("_30t_min")
        })
        .collect();
    let mut sweep_files = sweep_files;
    sweep_files.sort();
    assert_eq!(
        sweep_files.len(),
        27,
        "expected 27 dynamic-map sweep fixtures (20 sweep + 7 any-size)"
    );
    for file in &sweep_files {
        let fixture = load_fixture(&dir.join(file));
        let final_turn = fixture.frames.last().unwrap().turn;
        let is_spiral = file.starts_with("hz_spiral_");
        let first_spawn = if is_spiral { 3 } else { 2 };

        assert!(
            fixture.frames[0].hazards.is_empty(),
            "{file}: dynamic maps start clean — no hazards at setup"
        );

        if final_turn >= first_spawn {
            assert_eq!(
                frame_at(file, &fixture, first_spawn).hazards.len(),
                1,
                "{file}: the first-spawn frame (turn {first_spawn})"
            );
        } else {
            assert_eq!(fixture.stopped, "game_over", "{file}");
            assert_eq!(final_turn, first_spawn - 1, "{file}");
            assert!(
                frame_at(file, &fixture, final_turn).hazards.is_empty(),
                "{file}: no hazards before the first spawn turn"
            );
        }

        let period = if is_spiral { 3 } else { 2 };
        for pair in fixture.frames.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            assert!(
                after.hazards.len() >= before.hazards.len(),
                "{file} frame {}: hazard count dropped",
                after.turn
            );
            let grew = after.hazards.len() > before.hazards.len();
            assert!(
                !grew || after.turn % period == 0,
                "{file} frame {}: hazard count grew off-schedule \
                 ({} -> {})",
                after.turn,
                before.hazards.len(),
                after.hazards.len()
            );
            assert!(
                after.hazards.len() - before.hazards.len() <= 1,
                "{file} frame {}: more than one hazard in a step",
                after.turn
            );
        }
    }

    // The long fixtures (hazard damage 0, 105/98 turns on 7x7):
    // spiral long min ends game_over at turn 100 with 33 hazards
    // (center + rings 0–1 complete + ring 2's first 8 on-board
    // squares — both snakes eliminated by the hazard stage, cause
    // `hazard` at health 0); spiral long max stalls at exactly 25
    // hazards from turn 75 — the off-board skip event: under MaxRand
    // the start (4,4) puts ring 2's entire top row and right column
    // off the 7x7 board, so every reachable ring-2 schedule turn
    // (78–99) produces no new hazard; the scatter longs run to the
    // turn limit at 98 with exactly 49 = W·H hazards, unique,
    // on-board (the complete fill).
    let spiral_long_min = load_fixture(&dir.join("hz_spiral_7x7_long_min.json"));
    assert_eq!(spiral_long_min.stopped, "game_over");
    assert_eq!(spiral_long_min.frames.last().unwrap().turn, 100);
    let long_min_count = spiral_long_min.frames.last().unwrap().hazards.len();
    assert!(
        long_min_count > 25,
        "spiral_long_min: ring 2's on-board adds must happen (got {long_min_count})"
    );
    assert_eq!(long_min_count, 33, "spiral_long_min: Go's recorded count");

    let spiral_long_max = load_fixture(&dir.join("hz_spiral_7x7_long_max.json"));
    assert_eq!(spiral_long_max.stopped, "game_over");
    assert_eq!(spiral_long_max.frames.last().unwrap().turn, 100);
    for f in &spiral_long_max.frames {
        if f.turn >= 75 {
            assert_eq!(
                f.hazards.len(),
                25,
                "spiral_long_max frame {}: the off-board skip broke the stall at 25",
                f.turn
            );
        }
    }

    for name in [
        "hz_scatter_7x7_long_min.json",
        "hz_scatter_7x7_long_max.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.stopped, "turn_limit", "{name}");
        assert_eq!(fixture.frames.last().unwrap().turn, 98, "{name}");
        let last = fixture.frames.last().unwrap();
        assert_eq!(last.hazards.len(), 49, "{name}: the complete fill");
        let on_board: BTreeSet<(i32, i32)> = last.hazards.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(on_board.len(), 49, "{name}: unique on-board fill");
    }

    // The game fixtures: each Min game ends game_over with at least
    // one elimination; the scatter Max game runs to the turn limit
    // with BOTH snakes alive (expected under MaxRand — the chance
    // roll fires every turn, food covers the board, the snakes keep
    // eating; do not require eliminations from the max games); and
    // across the two Min games at least one elimination carries
    // cause `hazard` (the EliminationCause::Hazard -> "hazard"
    // go_slug mapping pinned through fixtures).
    for name in [
        "hz_spiral_11x11_game_min.json",
        "hz_scatter_11x11_game_min.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.stopped, "game_over", "{name}");
        assert!(
            fixture
                .frames
                .iter()
                .any(|f| f.snakes.iter().any(|s| !s.eliminated_cause.is_empty())),
            "{name}: at least one snake must be eliminated"
        );
    }
    let scatter_game_max = load_fixture(&dir.join("hz_scatter_11x11_game_max.json"));
    assert_eq!(scatter_game_max.stopped, "turn_limit");
    assert_eq!(scatter_game_max.frames.last().unwrap().turn, 60);
    assert!(
        scatter_game_max
            .frames
            .last()
            .unwrap()
            .snakes
            .iter()
            .all(|s| s.eliminated_cause.is_empty()),
        "scatter_game_max: both snakes stay alive under MaxRand"
    );
    assert_eq!(
        scatter_game_max.frames.last().unwrap().hazards.len(),
        30,
        "scatter_game_max: Go's recorded hazard count"
    );
    let min_game_hazard_death = [
        "hz_spiral_11x11_game_min.json",
        "hz_scatter_11x11_game_min.json",
    ]
    .iter()
    .any(|name| {
        let fixture = load_fixture(&dir.join(name));
        fixture
            .frames
            .iter()
            .any(|f| f.snakes.iter().any(|s| s.eliminated_cause == "hazard"))
    });
    assert!(
        min_game_hazard_death,
        "the dynamic-map Min games must contain at least one hazard elimination"
    );

    // Every frame of every new fixture keeps all hazards on-board
    // (the spiral filters with `is_on_board`, the scatter indexes the
    // board's own cells — a violation is a port bug).
    let new_files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .filter(|f| f.starts_with("hz_spiral_") || f.starts_with("hz_scatter_"))
        .collect();
    let mut new_files = new_files;
    new_files.sort();
    assert_eq!(new_files.len(), 51, "expected 51 DEV-2792 fixtures");
    for file in &new_files {
        let fixture = load_fixture(&dir.join(file));
        for f in &fixture.frames {
            assert!(
                f.hazards
                    .iter()
                    .all(|p| 0 <= p.x && p.x < fixture.width && 0 <= p.y && p.y < fixture.height),
                "{file} frame {}: off-board hazard",
                f.turn
            );
        }
    }

    // The hooks-only fixtures (16): the whole-walk proof — every
    // recorded pair non-decreasing, growth only across schedule
    // turns and (scatter) exactly one per schedule turn, the turn-3
    // (spiral) / turn-2 (scatter) frame carrying exactly 1 hazard,
    // the final frame filling the board exactly (W*H unique on-board
    // hazards) at Go's recorded final turns (spiral: 366/246/870/678/
    // 2526/2190/2526/2190; scatter: 99/243/419/419, min and max
    // alike), and the spiral 19x11-max mid-pin — 198 at turn 2109,
    // so the last ring is part off-board.
    let hooks_files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .filter(|f| {
            (f.starts_with("hz_spiral_") || f.starts_with("hz_scatter_")) && f.contains("_hooks_")
        })
        .collect();
    let mut hooks_files = hooks_files;
    hooks_files.sort();
    assert_eq!(
        hooks_files.len(),
        16,
        "expected 16 DEV-2792 hooks-only fixtures"
    );
    for file in &hooks_files {
        let fixture = load_fixture(&dir.join(file));
        assert!(fixture.hooks_only, "{file}");
        assert!(!fixture.record_turns.is_empty(), "{file}");
        let is_spiral = file.starts_with("hz_spiral_");
        let (w, h) = (fixture.width, fixture.height);
        let terminal = (w * h) as usize;

        assert!(
            fixture.frames[0].hazards.is_empty(),
            "{file}: no hazards at setup"
        );
        let first_spawn = if is_spiral { 3 } else { 2 };
        assert_eq!(
            frame_at(file, &fixture, first_spawn).hazards.len(),
            1,
            "{file}: the first-spawn frame"
        );

        // The recorded turns (frame 0, record_turns, the final frame),
        // strictly increasing — the same selection the comparator uses.
        let mut recorded: Vec<i32> = vec![0];
        recorded.extend(&fixture.record_turns);
        recorded.push(fixture.turns);
        assert!(
            recorded.windows(2).all(|w| w[0] < w[1]),
            "{file}: recorded turns not strictly increasing"
        );
        let period = if is_spiral { 3 } else { 2 };
        let count = |t: i32| -> usize { frame_at(file, &fixture, t).hazards.len() };
        for pair in recorded.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let (before, after) = (count(a), count(b));
            assert!(
                after >= before,
                "{file}: count dropped {before} -> {after} between turns {a} and {b}"
            );
            let scheduled = (a + 1..=b).filter(|t| t % period == 0).count();
            if is_spiral {
                // At most one add per schedule turn; off-board squares
                // may skip a schedule turn (a stall is allowed).
                assert!(
                    after - before <= scheduled,
                    "{file}: grew {before} -> {after} across {scheduled} schedule \
                     turns between {a} and {b}"
                );
            } else {
                // The scatter adds exactly one on every schedule turn
                // (every cell is on-board) — exact per-step parity.
                assert_eq!(
                    after - before,
                    scheduled,
                    "{file}: count {before} -> {after} across {scheduled} \
                     schedule turns between {a} and {b}"
                );
            }
            if after > before {
                assert!(
                    scheduled > 0,
                    "{file}: grew {before} -> {after} with no schedule turn \
                     between turns {a} and {b}"
                );
            }
        }

        // The final frame: the exact recorded turn, the full-board
        // fill (unique, on-board).
        let last = fixture.frames.last().unwrap();
        assert_eq!(last.turn, fixture.turns, "{file}");
        assert_eq!(last.hazards.len(), terminal, "{file}: the full board");
        let on_board: BTreeSet<(i32, i32)> = last.hazards.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(on_board.len(), terminal, "{file}: unique on-board fill");
    }

    // The recorded final turns, exactly (Go's output is truth):
    // spiral 7x7 min/max 366/246, 11x11 870/678, 19x11 and 11x19
    // 2526/2190; scatter 7x7 99, 11x11 243, 19x11 and 11x19 419
    // (min and max alike). Plus the 19x11 spiral max mid-pin: 198
    // hazards at turn 2109 (the last ring is part off-board).
    for (file, final_turn) in [
        ("hz_spiral_7x7_hooks_min.json", 366),
        ("hz_spiral_7x7_hooks_max.json", 246),
        ("hz_spiral_11x11_hooks_min.json", 870),
        ("hz_spiral_11x11_hooks_max.json", 678),
        ("hz_spiral_19x11_hooks_min.json", 2526),
        ("hz_spiral_19x11_hooks_max.json", 2190),
        ("hz_spiral_11x19_hooks_min.json", 2526),
        ("hz_spiral_11x19_hooks_max.json", 2190),
        ("hz_scatter_7x7_hooks_min.json", 99),
        ("hz_scatter_7x7_hooks_max.json", 99),
        ("hz_scatter_11x11_hooks_min.json", 243),
        ("hz_scatter_11x11_hooks_max.json", 243),
        ("hz_scatter_19x11_hooks_min.json", 419),
        ("hz_scatter_19x11_hooks_max.json", 419),
        ("hz_scatter_11x19_hooks_min.json", 419),
        ("hz_scatter_11x19_hooks_max.json", 419),
    ] {
        let fixture = load_fixture(&dir.join(file));
        assert_eq!(fixture.turns, final_turn, "{file}: the recorded -turns");
        assert_eq!(
            fixture.frames.last().unwrap().turn,
            final_turn,
            "{file}: the final frame's turn"
        );
    }
    let spiral_19x11_max = load_fixture(&dir.join("hz_spiral_19x11_hooks_max.json"));
    assert_eq!(
        frame_at("hz_spiral_19x11_hooks_max.json", &spiral_19x11_max, 2109)
            .hazards
            .len(),
        198,
        "the 19x11 spiral max mid-pin: the last ring is part off-board"
    );

    // DEV-2795 event classes — the healing_pools fixtures (checked
    // against the loaded fixture JSON like the blocks above, so a
    // generator regression can't silently degrade the set):
    //
    // The nine setup files: exactly one frame at turn 0, stopped at
    // the turn limit, and frame-0 hazards exactly Go's per-size picks
    // (Min `options[0]`, Max the last option — the pool table pin).
    for (name, hazards) in [
        ("healing_pools_7x7_setup_min.json", vec![(3, 3)]),
        ("healing_pools_7x7_setup_max.json", vec![(3, 3)]),
        ("healing_pools_11x11_setup_min.json", vec![(3, 3), (7, 7)]),
        ("healing_pools_11x11_setup_max.json", vec![(5, 7), (5, 3)]),
        (
            "healing_pools_19x19_setup_min.json",
            vec![(5, 5), (13, 13), (5, 13), (13, 5)],
        ),
        (
            "healing_pools_19x19_setup_max.json",
            vec![(5, 10), (13, 10), (10, 13), (10, 5)],
        ),
        ("healing_pools_7x7_9snakes_setup_min.json", vec![(3, 3)]),
        (
            "healing_pools_11x11_12snakes_setup_min.json",
            vec![(3, 3), (7, 7)],
        ),
        (
            "healing_pools_19x19_16snakes_setup_min.json",
            vec![(5, 5), (13, 13), (5, 13), (13, 5)],
        ),
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.frames.len(), 1, "{name}");
        assert_eq!(fixture.frames[0].turn, 0, "{name}");
        assert_eq!(fixture.stopped, "turn_limit", "{name}");
        let actual: Vec<(i32, i32)> = fixture.frames[0]
            .hazards
            .iter()
            .map(|p| (p.x, p.y))
            .collect();
        assert_eq!(actual, hazards, "{name}: Go's exact pool pick");
    }

    // The above-metadata player counts: 9, 12 and 16 snakes in frame 0
    // — Go never enforces the metadata's MaxPlayers: 8.
    for (name, count) in [
        ("healing_pools_7x7_9snakes_setup_min.json", 9),
        ("healing_pools_11x11_12snakes_setup_min.json", 12),
        ("healing_pools_19x19_16snakes_setup_min.json", 16),
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.frames[0].snakes.len(), count, "{name}");
    }

    // Every snake in every healing_pools fixture frame has health
    // ≤ 100 (the heal cap).
    for file in std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .filter(|f| f.starts_with("healing_pools_"))
    {
        let fixture = load_fixture(&dir.join(&file));
        for frame in &fixture.frames {
            for snake in &frame.snakes {
                assert!(
                    snake.health <= 100,
                    "{file} turn {}: snake {} health {} exceeds the cap",
                    frame.turn,
                    snake.id,
                    snake.health
                );
            }
        }
    }

    // The six 2-snake healing games: turn-limited runs that end with
    // every pool removed (shrink 10, so 11x11's last pool goes at
    // post-20 — frame 21 — and 19x19's at post-30 — frame 31; both
    // inside the 25/45-turn limits).
    for name in [
        "healing_pools_7x7_min.json",
        "healing_pools_7x7_max.json",
        "healing_pools_11x11_min.json",
        "healing_pools_11x11_max.json",
        "healing_pools_19x19_min.json",
        "healing_pools_19x19_max.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert_eq!(fixture.stopped, "turn_limit", "{name}");
        assert!(
            fixture.frames.last().unwrap().hazards.is_empty(),
            "{name}: all pools must be gone at the final frame"
        );
    }

    // The multi-pool games actually cross the non-reproducibility
    // boundary: each has at least one frame past `shrink` (turn 10)
    // with FEWER hazards than its predecessor, so the invariant
    // branch of the comparator genuinely ran.
    for name in [
        "healing_pools_11x11_min.json",
        "healing_pools_11x11_max.json",
        "healing_pools_19x19_min.json",
        "healing_pools_19x19_max.json",
    ] {
        let fixture = load_fixture(&dir.join(name));
        assert!(
            fixture
                .frames
                .windows(2)
                .any(|pair| { pair[1].turn > 10 && pair[1].hazards.len() < pair[0].hazards.len() }),
            "{name}: no removal frame past the boundary — the invariant \
             branch never ran"
        );
    }

    // The 16-snake healing game: a real capped heal — some snake's
    // health rises between consecutive frames with its body length
    // unchanged (a heal, not a meal), reaching exactly 100.
    let sixteen = load_fixture(&dir.join("healing_pools_19x19_16snakes_min.json"));
    assert_eq!(sixteen.frames[0].snakes.len(), 16);
    assert_eq!(sixteen.stopped, "turn_limit");
    let healed = sixteen.frames.windows(2).any(|pair| {
        pair[1].snakes.iter().any(|after| {
            let before = pair[0]
                .snakes
                .iter()
                .find(|s| s.id == after.id)
                .expect("snake set is stable across frames");
            after.health > before.health
                && after.body.len() == before.body.len()
                && after.health == 100
        })
    });
    assert!(
        healed,
        "healing_pools_19x19_16snakes_min: no capped heal observed (health \
         rising with unchanged length)"
    );

    // DEV-2796 event classes — the sinkholes fixtures (checked against
    // the loaded fixture JSON like the blocks above, so a generator
    // regression can't silently degrade the set).
    //
    // Every fixture: frames 0 and 1 have zero hazards and frame 2 is
    // exactly the centre point (the pre-increment-turn quirk — the
    // centre is pushed when the hook runs with board.turn == 1).
    for (file, width, height) in [
        ("sinkholes_7x7_shrink3_min.json", 7, 7),
        ("sinkholes_7x7_shrink3_max.json", 7, 7),
        ("sinkholes_11x11_shrink3_min.json", 11, 11),
        ("sinkholes_11x11_shrink3_max.json", 11, 11),
        ("sinkholes_19x19_shrink3_min.json", 19, 19),
        ("sinkholes_19x19_shrink3_max.json", 19, 19),
        ("sinkholes_11x11_shrink25_min.json", 11, 11),
        ("sinkholes_7x7_shrink0_min.json", 7, 7),
        ("sinkholes_8x8_shrink1_min.json", 8, 8),
        ("sinkholes_5x5_hooks_min.json", 5, 5),
        ("sinkholes_19x11_hooks_min.json", 19, 11),
        ("sinkholes_19x11_hooks_max.json", 19, 11),
        ("sinkholes_11x19_hooks_min.json", 11, 19),
        ("sinkholes_19x19_hooks_min.json", 19, 19),
    ] {
        let fixture = load_fixture(&dir.join(file));
        for turn in [0, 1] {
            assert!(
                frame_at(file, &fixture, turn).hazards.is_empty(),
                "{file} turn {turn}: the board must be hazard-free"
            );
        }
        let centre: Vec<(i32, i32)> = frame_at(file, &fixture, 2)
            .hazards
            .iter()
            .map(|p| (p.x, p.y))
            .collect();
        assert_eq!(
            centre,
            vec![(width / 2, height / 2)],
            "{file} frame 2: exactly the centre point"
        );
    }

    // The full-spread table: the raw hazard count at the last growth
    // frame equals the derived cumulative count (centre 1; layer k
    // adds (2k+1)^2 - 4: 5, 21, 45, 77, 117, 165), every recorded
    // later frame has the same raw count, and the centre's multiplicity
    // at the last growth frame equals the max-rings value (7x7 -> 3,
    // 11x11-class -> 5, 19x19-class -> 7). The "must add nothing"
    // frame is the first frame past the stop check (max + 1) — the
    // last-ring-never-drawn quirk, asserted as an unchanged count.
    for (file, width, height, last_growth, must_add_nothing, raw_at_growth, centre_mult) in [
        // 7x7 (maxRings 3): 1 + 5 + 21 = 27.
        (
            "sinkholes_7x7_shrink3_min.json",
            7,
            7,
            8,
            11,
            27usize,
            3usize,
        ),
        ("sinkholes_7x7_shrink3_max.json", 7, 7, 8, 11, 27, 3),
        // 11x11 (maxRings 5): 1 + 5 + 21 + 45 + 77 = 149.
        ("sinkholes_11x11_shrink3_min.json", 11, 11, 14, 17, 149, 5),
        ("sinkholes_11x11_shrink3_max.json", 11, 11, 14, 17, 149, 5),
        // 19x19 (maxRings 7): 431.
        ("sinkholes_19x19_shrink3_min.json", 19, 19, 20, 23, 431, 7),
        ("sinkholes_19x19_shrink3_max.json", 19, 19, 20, 23, 431, 7),
        // 8x8 (maxRings 5 by width): 149 raw.
        ("sinkholes_8x8_shrink1_min.json", 8, 8, 6, 7, 149, 5),
        // 5x5 (maxRings 5): 149 raw.
        ("sinkholes_5x5_hooks_min.json", 5, 5, 6, 7, 149, 5),
        // 19x11 (maxRings 7 by width): 431 raw.
        ("sinkholes_19x11_hooks_min.json", 19, 11, 8, 9, 431, 7),
        ("sinkholes_19x11_hooks_max.json", 19, 11, 8, 9, 431, 7),
        // 11x19 (maxRings 5 by width): 149 raw.
        ("sinkholes_11x19_hooks_min.json", 11, 19, 6, 7, 149, 5),
    ] {
        let fixture = load_fixture(&dir.join(file));
        let centre = (width / 2, height / 2);
        let frame = frame_at(file, &fixture, last_growth);
        assert_eq!(
            frame.hazards.len(),
            raw_at_growth,
            "{file} frame {last_growth}: the raw hazard count"
        );
        assert_eq!(
            frame
                .hazards
                .iter()
                .filter(|p| (p.x, p.y) == centre)
                .count(),
            centre_mult,
            "{file} frame {last_growth}: the centre multiplicity (stacked layers)"
        );
        // Every recorded frame after the last growth (the stop frame
        // included — the last ring is never drawn) has the same raw
        // count, and the stop frame is recorded or the run ended
        // before it (7x7/11x11 max: game_over on/after the stop
        // frame).
        for recorded in fixture.frames.iter().filter(|f| f.turn > last_growth) {
            assert_eq!(
                recorded.hazards.len(),
                raw_at_growth,
                "{file} frame {}: hazards changed after the last growth",
                recorded.turn
            );
        }
        if let Some(stop) = fixture.frames.iter().find(|f| f.turn == must_add_nothing) {
            let rings = if width == 7 {
                3
            } else if width == 19 {
                7
            } else {
                5
            };
            assert_eq!(
                stop.hazards.len(),
                raw_at_growth,
                "{file} frame {must_add_nothing}: the ring-{rings} frame must add \
                 nothing (Go's stop check fires first)"
            );
        }
    }

    // The CLI-default cadence 25 (11x11): frames 2..=26 carry exactly
    // the centre, frame 27 the centre plus the first ring (6).
    let fixture = load_fixture(&dir.join("sinkholes_11x11_shrink25_min.json"));
    for turn in 2..=26 {
        assert_eq!(
            frame_at("sinkholes_11x11_shrink25_min.json", &fixture, turn)
                .hazards
                .len(),
            1,
            "frame {turn}: the centre only until post-turn 26"
        );
    }
    assert_eq!(
        frame_at("sinkholes_11x11_shrink25_min.json", &fixture, 27)
            .hazards
            .len(),
        6,
        "frame 27: the first ring (the CLI default cadence 25)"
    );

    // The shrink <= 0 path (cadence 10, Go's TestSinkholesMap setting):
    // frame 12 carries the first ring, frame 22 the full 27.
    let fixture = load_fixture(&dir.join("sinkholes_7x7_shrink0_min.json"));
    assert_eq!(
        frame_at("sinkholes_7x7_shrink0_min.json", &fixture, 12)
            .hazards
            .len(),
        6,
        "frame 12: the first ring at cadence 10"
    );
    assert_eq!(
        frame_at("sinkholes_7x7_shrink0_min.json", &fixture, 22)
            .hazards
            .len(),
        27,
        "frame 22: the full spread at cadence 10"
    );

    // The off-board sizes: raw hazards include points off the board,
    // and the on-board counts at the last growth frame match the
    // derived values (Go wins on disagreement).
    for (file, width, height, last_growth, on_board) in [
        ("sinkholes_5x5_hooks_min.json", 5, 5, 6, 77usize),
        ("sinkholes_8x8_shrink1_min.json", 8, 8, 6, 135),
        ("sinkholes_19x11_hooks_min.json", 19, 11, 8, 409),
    ] {
        let fixture = load_fixture(&dir.join(file));
        let frame = frame_at(file, &fixture, last_growth);
        let off_board: Vec<(i32, i32)> = frame
            .hazards
            .iter()
            .filter(|p| p.x < 0 || p.y < 0 || p.x >= width || p.y >= height)
            .map(|p| (p.x, p.y))
            .collect();
        assert!(
            !off_board.is_empty(),
            "{file}: no off-board hazards — the no-clipping quirk is gone"
        );
        assert_eq!(
            frame.hazards.len() - off_board.len(),
            on_board,
            "{file} frame {last_growth}: the on-board count"
        );
    }
    // 11x19: all 149 raw hazards are on-board (5 rings never reach the
    // top or bottom of a tall board).
    let fixture = load_fixture(&dir.join("sinkholes_11x19_hooks_min.json"));
    let frame = frame_at("sinkholes_11x19_hooks_min.json", &fixture, 6);
    assert_eq!(frame.hazards.len(), 149, "frame 6: the raw count");
    assert!(
        frame
            .hazards
            .iter()
            .all(|p| p.x >= 0 && p.y >= 0 && p.x < 11 && p.y < 19),
        "11x19: every hazard must be on-board (width-keyed rings)"
    );

    // The long cadence-25 progression (19x19 hooks, recorded turns):
    // growth counts 1, 6, 27, 72, 149, 266, 431 at frames 2, 27, 52,
    // 77, 102, 127, 152; frame 177 adds nothing (the stop frame);
    // the centre multiplicity is 7.
    let fixture = load_fixture(&dir.join("sinkholes_19x19_hooks_min.json"));
    for (turn, count) in [
        (2, 1usize),
        (27, 6),
        (52, 27),
        (77, 72),
        (102, 149),
        (127, 266),
        (152, 431),
    ] {
        assert_eq!(
            frame_at("sinkholes_19x19_hooks_min.json", &fixture, turn)
                .hazards
                .len(),
            count,
            "frame {turn}: the growth count"
        );
    }
    assert_eq!(
        frame_at("sinkholes_19x19_hooks_min.json", &fixture, 177)
            .hazards
            .len(),
        431,
        "frame 177: the stop frame adds nothing (last ring never drawn)"
    );
    assert_eq!(
        frame_at("sinkholes_19x19_hooks_min.json", &fixture, 152)
            .hazards
            .iter()
            .filter(|p| (p.x, p.y) == (9, 9))
            .count(),
        7,
        "frame 152: the centre multiplicity"
    );

    // Hazard death: both snakes die of hazard damage on turn 13 of
    // the 7x7 shrink3 max game (stacked layers deal stacked damage).
    let fixture = load_fixture(&dir.join("sinkholes_7x7_shrink3_max.json"));
    let frame = frame_at("sinkholes_7x7_shrink3_max.json", &fixture, 13);
    for id in ["s0", "s1"] {
        let snake = frame
            .snakes
            .iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("sinkholes_7x7_shrink3_max: snake {id} missing"));
        assert_eq!(
            snake.eliminated_cause, "hazard",
            "sinkholes_7x7_shrink3_max turn 13: {id} must die of hazard"
        );
        assert_eq!(
            snake.eliminated_on_turn, 13,
            "sinkholes_7x7_shrink3_max: {id}'s death turn"
        );
    }

    // DEV-2148 event classes — the castle_wall fixtures (checked
    // against the loaded fixture JSON, so a generator regression
    // can't silently degrade the set).
    //
    // The 20 setup files: one frame, turn 0, turn_limit, empty food,
    // N 3-cell stacked bodies at full health, and the map's hazard
    // table (28/112/160 entries, duplicates included).
    for (map_id, size, hazard_entries, snake_counts) in [
        ("hz_castle_wall", 11, 28usize, &[2usize, 5, 8][..]),
        ("hz_castle_wall_lg", 19, 112, &[2, 5, 8][..]),
        ("hz_castle_wall_xl", 25, 160, &[2, 5, 9, 12][..]),
    ] {
        for &n in snake_counts {
            for r in ["min", "max"] {
                let file = format!("{map_id}_{size}x{size}_setup_{n}snakes_{r}.json");
                let fixture = load_fixture(&dir.join(&file));
                assert_eq!(fixture.frames.len(), 1, "{file}: one frame");
                let frame = &fixture.frames[0];
                assert_eq!(frame.turn, 0, "{file}");
                assert_eq!(fixture.stopped, "turn_limit", "{file}");
                assert!(frame.food.is_empty(), "{file}: no food at setup");
                assert_eq!(frame.snakes.len(), n, "{file}");
                for snake in &frame.snakes {
                    assert_eq!(snake.body.len(), 3, "{file}: 3-cell bodies");
                    assert_eq!(snake.health, 100, "{file}: full health");
                    assert!(
                        snake.body.windows(2).all(|w| w[0] == w[1]),
                        "{file}: stacked bodies"
                    );
                }
                assert_eq!(frame.hazards.len(), hazard_entries, "{file}");
            }
        }
    }

    // The 6 long games (hazard damage 0): turn_limit at turn 40 with
    // both walkers alive, and every frame's food count is Go's
    // schedule min(max(turn - 10, 0), cap) — the turn-10 start, one
    // add per turn, then the cap (2 for medium/lg, 4 for xl). Frames
    // 1..=10 carrying no food is the schedule's left half; the
    // liveness assert keeps the "final frame 2 alive" claim from
    // being vacuous.
    for (file, cap) in [
        ("hz_castle_wall_11x11_2snakes_hazard0_min.json", 2),
        ("hz_castle_wall_11x11_2snakes_hazard0_max.json", 2),
        ("hz_castle_wall_lg_19x19_2snakes_hazard0_min.json", 2),
        ("hz_castle_wall_lg_19x19_2snakes_hazard0_max.json", 2),
        ("hz_castle_wall_xl_25x25_2snakes_hazard0_min.json", 4),
        ("hz_castle_wall_xl_25x25_2snakes_hazard0_max.json", 4),
    ] {
        let fixture = load_fixture(&dir.join(file));
        assert_eq!(fixture.stopped, "turn_limit", "{file}");
        let final_frame = fixture.frames.last().unwrap();
        assert_eq!(final_frame.turn, 40, "{file}");
        assert_eq!(
            final_frame
                .snakes
                .iter()
                .filter(|s| s.eliminated_cause.is_empty())
                .count(),
            2,
            "{file}: both walkers survive (damage 0)"
        );
        for turn in 0..=40 {
            let expected = (turn - 10).max(0).min(cap) as usize;
            assert_eq!(
                frame_at(file, &fixture, turn).food.len(),
                expected,
                "{file} frame {turn}: the food schedule (cap {cap})"
            );
        }
    }

    // The deadly games (default damage 14): the medium/lg walkers
    // cross the wall and both die of hazard damage on turn 22 (the
    // game was live at 21); the xl walkers never reach the wall, so
    // xl's terminal transition is starvation — both out-of-health at
    // turn 100, live at 99.
    for file in [
        "hz_castle_wall_11x11_2snakes_deadly_min.json",
        "hz_castle_wall_lg_19x19_2snakes_deadly_min.json",
    ] {
        let fixture = load_fixture(&dir.join(file));
        assert_eq!(fixture.stopped, "game_over", "{file}");
        let final_frame = fixture.frames.last().unwrap();
        assert_eq!(final_frame.turn, 22, "{file}: the death turn");
        for snake in &final_frame.snakes {
            assert_eq!(snake.eliminated_cause, "hazard", "{file}");
            assert_eq!(snake.eliminated_on_turn, 22, "{file}");
        }
        assert!(
            frame_at(file, &fixture, 21)
                .snakes
                .iter()
                .all(|s| s.eliminated_cause.is_empty()),
            "{file}: the game was live at turn 21"
        );
    }
    {
        let file = "hz_castle_wall_xl_25x25_2snakes_deadly_min.json";
        let fixture = load_fixture(&dir.join(file));
        assert_eq!(fixture.stopped, "game_over", "{file}");
        let final_frame = fixture.frames.last().unwrap();
        assert_eq!(final_frame.turn, 100, "{file}: the starvation turn");
        for snake in &final_frame.snakes {
            assert_eq!(snake.eliminated_cause, "out-of-health", "{file}");
            assert_eq!(snake.eliminated_on_turn, 100, "{file}");
        }
        assert!(
            frame_at(file, &fixture, 99)
                .snakes
                .iter()
                .all(|s| s.eliminated_cause.is_empty()),
            "{file}: the game was live at turn 99"
        );
    }

    // DEV-2800 event classes — the solo_maze fixtures (checked against
    // the loaded fixture JSON, Go's output being the truth).
    //
    // The Min games: game_over, a level-up every turn (frame i's row-0
    // bits decode to level i — a Min-rand food never lands, so the
    // post hook regenerates every turn), no food at setup, and the
    // snake-self-collision death on turn 3.
    for size in ["7x7", "11x11", "19x19", "19x21", "25x25", "13x9"] {
        let file = format!("solo_maze_{size}_min.json");
        let fixture = load_fixture(&dir.join(&file));
        assert_eq!(fixture.stopped, "game_over", "{file}");
        assert_eq!(fixture.frames.len(), 4, "{file}");
        for (i, frame) in fixture.frames.iter().enumerate() {
            assert_eq!(
                decoded_level(frame, fixture.width),
                i as i64,
                "{file} frame {i}: a level-up every turn"
            );
        }
        assert!(
            fixture.frames[0].food.is_empty(),
            "{file}: no food at setup"
        );
        let last = fixture.frames.last().unwrap();
        let snake = &last.snakes[0];
        assert_eq!(snake.eliminated_cause, "snake-self-collision", "{file}");
        assert_eq!(snake.eliminated_by, "s0", "{file}");
        assert_eq!(snake.eliminated_on_turn, 3, "{file}");
    }

    // The 11x11 Min game's (1,1) hazard: level 0's outer ring covers
    // it; at levels 1 and 2 (maxBoardSize 9, offset 1) it is maze
    // (0,0) — the head's cell — so the regenerated board drops it.
    let min11 = load_fixture(&dir.join("solo_maze_11x11_min.json"));
    assert!(
        min11.frames[0].hazards.iter().any(|p| p.x == 1 && p.y == 1),
        "solo_maze_11x11_min frame 0: (1,1) on level 0's ring"
    );
    for (i, frame) in min11.frames.iter().enumerate().take(3).skip(1) {
        assert!(
            !frame.hazards.iter().any(|p| p.x == 1 && p.y == 1),
            "solo_maze_11x11_min frame {i}: (1,1) is the head's cell"
        );
    }

    // The Max games: turn_limit, 31 frames, level 0 throughout (the
    // walker never eats), exactly one food (the corner) in every
    // frame.
    for size in ["7x7", "11x11", "19x19", "19x21", "25x25", "13x9"] {
        let file = format!("solo_maze_{size}_max.json");
        let fixture = load_fixture(&dir.join(&file));
        assert_eq!(fixture.stopped, "turn_limit", "{file}");
        assert_eq!(fixture.frames.len(), 31, "{file}");
        for (i, frame) in fixture.frames.iter().enumerate() {
            assert_eq!(decoded_level(frame, fixture.width), 0, "{file} frame {i}");
            assert_eq!(frame.food.len(), 1, "{file} frame {i}: one corner food");
        }
    }

    // The level-up traces: hooks-only with clearFood (and no
    // recordTurns — every frame recorded), every frame a level up
    // (frame i decodes to level i).
    for file in [
        "solo_maze_11x11_levelups_min.json",
        "solo_maze_11x11_levelups_max.json",
        "solo_maze_13x9_levelups_min.json",
        "solo_maze_13x9_levelups_max.json",
        "solo_maze_19x21_levelups_min.json",
        "solo_maze_19x21_levelups_max.json",
        "solo_maze_25x25_levelups_min.json",
        "solo_maze_25x25_levelups_max.json",
    ] {
        let fixture = load_fixture(&dir.join(file));
        assert!(fixture.hooks_only, "{file}");
        assert!(fixture.clear_food, "{file}");
        assert!(fixture.record_turns.is_empty(), "{file}");
        for (i, frame) in fixture.frames.iter().enumerate() {
            assert_eq!(
                decoded_level(frame, fixture.width),
                i as i64,
                "{file} frame {i}: a level-up every turn"
            );
        }
    }

    // The 11x11 Max trace's frame 2 has no food and frame 3 has it —
    // the previous-ring exclusion (the corner sits under level 1's
    // ring, still in the temp board).
    let trace = load_fixture(&dir.join("solo_maze_11x11_levelups_max.json"));
    assert!(
        trace.frames[2].food.is_empty(),
        "solo_maze_11x11_levelups_max frame 2: the corner under the old ring"
    );
    assert_eq!(
        trace.frames[3].food.len(),
        1,
        "solo_maze_11x11_levelups_max frame 3: the corner clears the old ring"
    );

    // The 25x25 Max trace's frame 16 has no food — level 16 is the
    // first level at the maximum actual (23), and its corner sits
    // under level 15's ring.
    let trace = load_fixture(&dir.join("solo_maze_25x25_levelups_max.json"));
    assert!(
        trace.frames[16].food.is_empty(),
        "solo_maze_25x25_levelups_max frame 16: the corner under the old ring"
    );
}

/// DEV-2799 event classes — the arcade_maze fixtures (checked
/// against the loaded fixture JSON, Go's output being the truth;
/// split into per-fixture helpers). Every frame of every fixture
/// carries Go's hazard list in Go's exact order — the static layout
/// scan, 187 points from (0,20) to (18,0).
#[test]
fn arcade_maze_fixtures_hold_go_order_and_events() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/maps");
    let expected_hazards = rules::maps::arcade_maze::arcade_maze_hazards();

    for file in [
        "arcade_maze_19x21_6snakes_deadly_min.json",
        "arcade_maze_19x21_chance0_min.json",
        "arcade_maze_19x21_max.json",
        "arcade_maze_19x21_max_chance100.json",
        "arcade_maze_19x21_min.json",
        "arcade_maze_19x21_setup_max.json",
        "arcade_maze_19x21_setup_min.json",
        "arcade_maze_19x21_setup_nofood_min.json",
    ] {
        let fixture = load_fixture(&dir.join(file));
        for frame in &fixture.frames {
            let hazards: Vec<Point> = frame.hazards.iter().map(|p| Point::new(p.x, p.y)).collect();
            assert_eq!(
                hazards, expected_hazards,
                "{file} frame {}: hazards must be Go's list in exact order",
                frame.turn
            );
        }
    }

    arcade_maze_setup_min_events(&dir);
    arcade_maze_setup_max_events(&dir);
    arcade_maze_setup_nofood_events(&dir);
    arcade_maze_min_game_events(&dir);
    arcade_maze_max_game_events(&dir);
    arcade_maze_max_chance100_events(&dir);
    arcade_maze_chance0_events(&dir);
    arcade_maze_deadly_events(&dir);
}

/// `setup_min`: one frame at turn 0, stopped at the turn limit, six
/// snakes at the un-shuffled starts (bodies of three stacked head
/// copies, health 100) and exactly the centre food.
fn arcade_maze_setup_min_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_setup_min.json"));
    assert_eq!(fixture.stopped, "turn_limit");
    assert_eq!(fixture.frames.len(), 1);
    assert_eq!(fixture.frames[0].turn, 0);
    let frame = &fixture.frames[0];
    assert_eq!(frame.snakes.len(), 6);
    for (snake, head) in
        frame
            .snakes
            .iter()
            .zip([(4, 7), (14, 7), (4, 17), (14, 17), (9, 9), (9, 13)])
    {
        assert_eq!((snake.body[0].x, snake.body[0].y), head, "{}", snake.id);
        assert_eq!(
            snake.body,
            vec![
                PointJson {
                    x: head.0,
                    y: head.1
                };
                3
            ],
            "{}: three stacked head copies",
            snake.id
        );
        assert_eq!(snake.health, 100, "{}", snake.id);
    }
    assert_eq!(frame.food, vec![PointJson { x: 9, y: 11 }]);
}

/// `setup_max`: MaxRand's rotate-by-one of the first four starts; the
/// 5th/6th never move. Go's frame is the truth — if it disagrees with
/// the derivation, fix the derivation, never the fixture.
fn arcade_maze_setup_max_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_setup_max.json"));
    let frame = &fixture.frames[0];
    let heads: Vec<(i32, i32)> = frame
        .snakes
        .iter()
        .map(|s| (s.body[0].x, s.body[0].y))
        .collect();
    assert_eq!(heads, [(14, 7), (4, 17), (14, 17), (4, 7), (9, 9), (9, 13)]);
}

/// `setup_nofood_min`: `minimum_food` 0 places no food.
fn arcade_maze_setup_nofood_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_setup_nofood_min.json"));
    assert!(fixture.frames[0].food.is_empty());
}

/// `min` (chance 15): MinRand passes the roll every turn, so food is
/// added at most one per turn — at least five frames add one, and
/// every added point is a candidate from Go's fixed list.
fn arcade_maze_min_game_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_min.json"));
    let candidates = rules::maps::arcade_maze::arcade_maze_food_positions();
    let mut adds = 0;
    for pair in fixture.frames.windows(2) {
        let added: Vec<&PointJson> = pair[1]
            .food
            .iter()
            .filter(|p| !pair[0].food.contains(p))
            .collect();
        assert!(
            added.len() <= 1,
            "turn {}: {} new food in one turn",
            pair[1].turn,
            added.len()
        );
        adds += added.len();
        for p in added {
            assert!(
                candidates.contains(&Point::new(p.x, p.y)),
                "turn {}: added food ({}, {}) is not a candidate",
                pair[1].turn,
                p.x,
                p.y
            );
        }
    }
    assert!(adds >= 5, "only {adds} frames added food (expected 11)");
}

/// `max` (chance 15): MaxRand's roll is 99 > 15 every turn — no frame
/// ever adds a food.
fn arcade_maze_max_game_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_max.json"));
    for pair in fixture.frames.windows(2) {
        let added = pair[1]
            .food
            .iter()
            .filter(|p| !pair[0].food.contains(p))
            .count();
        assert_eq!(
            added, 0,
            "turn {}: food added under MaxRand at chance 15",
            pair[1].turn
        );
    }
}

/// `max_chance100`: chance 100 passes even MaxRand's roll — at least
/// one frame adds a food.
fn arcade_maze_max_chance100_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_max_chance100.json"));
    let adds: usize = fixture
        .frames
        .windows(2)
        .map(|pair| {
            pair[1]
                .food
                .iter()
                .filter(|p| !pair[0].food.contains(p))
                .count()
        })
        .sum();
    assert!(adds >= 1, "no frame added food at chance 100 under MaxRand");
}

/// `chance0_min`: a zero chance never spawns — no frame adds a food.
fn arcade_maze_chance0_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_chance0_min.json"));
    for pair in fixture.frames.windows(2) {
        let added = pair[1]
            .food
            .iter()
            .filter(|p| !pair[0].food.contains(p))
            .count();
        assert_eq!(added, 0, "turn {}: food added at chance 0", pair[1].turn);
    }
}

/// `6snakes_deadly_min`: hazard damage 100 kills — the game ends with
/// at least one snake eliminated by `hazard`.
fn arcade_maze_deadly_events(dir: &Path) {
    let fixture = load_fixture(&dir.join("arcade_maze_19x21_6snakes_deadly_min.json"));
    assert_eq!(fixture.stopped, "game_over");
    assert!(
        fixture
            .frames
            .last()
            .unwrap()
            .snakes
            .iter()
            .any(|s| s.eliminated_cause == "hazard"),
        "the deadly fixture must record a hazard death"
    );
}

/// §C (DEV-2796): sinkholes hazards are RNG-free, so a seeded game
/// carries exactly the MinRand game's hazards turn by turn (order
/// included), even though its snakes and food differ — the hazard list
/// is a pure function of `(W, H, shrink, turn)`. Seeded runs are NOT
/// Go-comparable (Go `math/rand` is not reproducible here), so this is
/// an invariant, never a fixture comparison. Seed 0 is deliberately
/// excluded: Go's `Settings.GetRand` treats seed 0 as "use the global
/// RNG", so it is nondeterministic on Go's side and meaningless as an
/// anchor. Also pins that food never sits on a snake body in either
/// run (the placement contract the standard food hook relies on).
#[test]
fn sinkholes_hazards_are_seed_independent() {
    let two = vec!["s0".to_string(), "s1".to_string()];
    let settings = |rand| MapSettings {
        standard: StandardSettings {
            food_spawn_chance: 15,
            minimum_food: 1,
            hazard_damage_per_turn: 14,
        },
        shrink_every_n_turns: 3,
        rand,
    };

    let (min_frames, _) = run_map_driver(
        rules::maps::get_map("sinkholes").unwrap(),
        11,
        11,
        &two,
        &settings(MapRand::Min),
        20,
    )
    .expect("the Min run drives");

    for k in [1u64, 7, 42] {
        let (seeded_frames, _) = run_map_driver(
            rules::maps::get_map("sinkholes").unwrap(),
            11,
            11,
            &two,
            &settings(MapRand::Seeded(k)),
            20,
        )
        .expect("the seeded run drives");
        // A seeded game's snakes die at different turns than the Min
        // game's (their food and thus health differ), so the runs can
        // stop at different frame counts — the invariant is over the
        // frames present in BOTH runs (they pair up from frame 0).
        assert!(!seeded_frames.is_empty(), "seed {k}: no frames recorded");
        for (i, (seeded, min)) in seeded_frames.iter().zip(&min_frames).enumerate() {
            assert_eq!(
                seeded.board.hazards, min.board.hazards,
                "seed {k} frame {i}: the hazards must be the Min run's (RNG-free)"
            );
        }

        // Food never sits on a snake body (in the seeded run — the Min
        // run's food is covered by the fixture comparisons).
        for frame in &seeded_frames {
            for snake in &frame.board.snakes {
                for p in &frame.board.food {
                    assert!(
                        !snake.body.contains(p),
                        "seed {k} turn {}: food {p:?} sits on snake {}",
                        frame.board.turn,
                        snake.id
                    );
                }
            }
        }
    }

    // The runs genuinely differ elsewhere (snakes/food) — the hazard
    // identity above is a real constraint, not two identical games.
    let (seeded_frames, _) = run_map_driver(
        rules::maps::get_map("sinkholes").unwrap(),
        11,
        11,
        &two,
        &settings(MapRand::Seeded(7)),
        20,
    )
    .expect("the seeded run drives");
    let differs = seeded_frames
        .iter()
        .zip(&min_frames)
        .any(|(s, m)| s.board.food != m.board.food || s.board.snakes != m.board.snakes);
    assert!(
        differs,
        "the Seeded(7) and Min games are identical — the hazard-only pin is vacuous"
    );
}

/// A seed fixture is rejected loudly, never silently skipped: the
/// comparator panics on a rand mode it cannot reproduce.
#[test]
#[should_panic(expected = "is not reproducible in Rust")]
fn seed_fixtures_are_rejected_loudly() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/maps");
    let mut fixture = load_fixture(&dir.join("standard_11x11_min.json"));
    fixture.rand = "42".to_string();
    let _ = settings_from_fixture(&fixture);
}

// ---------------------------------------------------------------------------
// Driver-vs-engine stage-order consistency
// ---------------------------------------------------------------------------

/// Drive an `engine_core` game with the same scripted CYCLE moves and
/// per-turn RNGs, mirroring the driver's loop shape. The game's ID is
/// built so `game_seed(game_id) == k` (game_seed reads
/// `u64::from_le_bytes(bytes[..8])` from the first 8 bytes of the UUID
/// — the fn is private, so this test relies on the formula, never
/// calls it).
///
/// Order-independence assumptions this test guards (named per map):
/// - Standard: the driver spawns food BEFORE `turn += 1`, the engine
///   AFTER — equivalent because `maybe_spawn_food` reads neither
///   `board.turn` nor anything the increment touches.
/// - Snail: the driver runs food-then-trail, the engine
///   trail-then-food — equivalent because `maybe_spawn_food`'s
///   unoccupied set ignores hazards (`get_unoccupied_points(board,
///   false, false)`) and the trail update reads only hazards and snake
///   bodies. A future "food avoids hazards" change must fail this test.
/// - Royale: the driver runs food-then-hazards, the engine
///   hazards-then-food — same disjoint-reads argument.
fn engine_frames(
    mode: engine_core::GameMode,
    k: u64,
    turns: i32,
) -> (Vec<BoardState>, &'static str) {
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    let mut bytes = [0xEEu8; 16];
    bytes[..8].copy_from_slice(&k.to_le_bytes());
    let game_id = uuid::Uuid::from_bytes(bytes);

    let snakes = vec![
        engine_core::InitialSnake {
            id: "s0".to_string(),
            name: "Snake 0".to_string(),
        },
        engine_core::InitialSnake {
            id: "s1".to_string(),
            name: "Snake 1".to_string(),
        },
    ];

    // The engine's own placement stream for seed k: create_initial_game
    // draws placement/food from the passed rng, and the map layer's
    // setup draws from MapRand::Seeded(k).rand_for(0) — both
    // ChaCha8Rng::seed_from_u64(k).
    let mut rng = ChaCha8Rng::seed_from_u64(k);
    let mut game = engine_core::create_initial_game(&mut rng, game_id, 11, 11, mode, &snakes)
        .expect("valid initial game");

    // Settings matched on both sides: chance 15, minimum 1, damage 14,
    // shrink 25 (the fixture defaults).
    game.meta.settings = StandardSettings {
        food_spawn_chance: 15,
        minimum_food: 1,
        hazard_damage_per_turn: 14,
    };
    if let Some(royale) = game.meta.royale.as_mut() {
        royale.shrink_every_n_turns = 25;
    }

    let mut frames = vec![game.board.clone()];
    let mut stopped = "turn_limit";
    while game.board.turn < turns {
        let game_over = standard::is_game_over(&game.board);
        if game_over {
            stopped = "game_over";
            break;
        }

        let t = game.board.turn;
        let moves: Vec<(String, Direction)> = game
            .board
            .snakes
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.eliminated_cause.is_eliminated())
            .map(|(i, s)| (s.id.clone(), CYCLE[(t + i as i32) as usize % 4]))
            .collect();

        // The engine turn's food RNG: a fresh stream derived from k + t,
        // matching the driver's rand_for(t).
        let mut turn_rng = ChaCha8Rng::seed_from_u64(k.wrapping_add(t as u64));
        engine_core::advance_turn(&mut game, &moves, &mut turn_rng).expect("valid engine turn");
        frames.push(game.board.clone());
    }
    (frames, stopped)
}

/// Driver-vs-engine per-turn board equality for standard, snail and
/// royale, under `MapRand::Seeded(k)` with matching settings (~30 turns
/// to cross royale's first shrink at 25). The engine pipeline
/// (`apply_turn`/`spawn_food`, the production turn path) and the map
/// hooks (the extension point) must produce the same boards turn for
/// turn.
#[test]
fn driver_matches_engine_turn_for_turn() {
    const TURNS: i32 = 30;
    for (map_id, mode) in [
        ("standard", engine_core::GameMode::Standard),
        ("snail_mode", engine_core::GameMode::SnailMode),
        ("royale", engine_core::GameMode::Royale),
    ] {
        for k in [7u64, 42] {
            let map = rules::maps::get_map(map_id).unwrap();
            let snake_ids = vec!["s0".to_string(), "s1".to_string()];
            let settings = MapSettings {
                standard: StandardSettings {
                    food_spawn_chance: 15,
                    minimum_food: 1,
                    hazard_damage_per_turn: 14,
                },
                shrink_every_n_turns: 25,
                rand: MapRand::Seeded(k),
            };

            let (driver_frames, driver_stopped) =
                run_map_driver(map, 11, 11, &snake_ids, &settings, TURNS)
                    .unwrap_or_else(|e| panic!("{map_id} seed {k}: driver failed: {e}"));
            let (engine_frames, engine_stopped) = engine_frames(mode, k, TURNS);

            assert_eq!(
                driver_frames.len(),
                engine_frames.len(),
                "{map_id} seed {k}: frame count (driver stopped {driver_stopped:?}, \
                 engine {engine_stopped:?})"
            );
            assert_eq!(
                driver_stopped, engine_stopped,
                "{map_id} seed {k}: stop reason"
            );

            for (turn, (d, e)) in driver_frames.iter().zip(&engine_frames).enumerate() {
                assert_eq!(
                    &d.board, e,
                    "{map_id} seed {k} frame {turn}: the driver and the engine \
                     produce different boards — a stage-order assumption broke"
                );
            }
        }
    }
}

/// Drive an `engine_core` map game (built by `create_map_game`, the
/// CLI's `-m hz_*` path) with the same scripted CYCLE moves and
/// per-turn RNGs, mirroring the driver's loop shape. The map setup
/// RNG is the settings' `MapRand::Seeded(k)` (frame-0 placement); the
/// turn RNG is the same `ChaCha8Rng::seed_from_u64(k + t)` the driver's
/// `rand_for(t)` derives. `create_map_game` threads the settings pair
/// from `MapSettings.standard` — no post-creation patch needed.
fn map_engine_frames(
    map: &'static dyn GameMap,
    k: u64,
    turns: i32,
) -> (Vec<BoardState>, &'static str) {
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    let game_id = uuid::Uuid::nil(); // unused for map games (Standard, no royale)
    let snakes = vec![
        engine_core::InitialSnake {
            id: "s0".to_string(),
            name: "Snake 0".to_string(),
        },
        engine_core::InitialSnake {
            id: "s1".to_string(),
            name: "Snake 1".to_string(),
        },
    ];

    let settings = MapSettings {
        standard: StandardSettings {
            food_spawn_chance: 15,
            minimum_food: 1,
            hazard_damage_per_turn: 14,
        },
        shrink_every_n_turns: 25,
        rand: MapRand::Seeded(k),
    };
    let mut game = engine_core::create_map_game(
        game_id,
        11,
        11,
        engine_core::GameMode::Standard,
        map,
        &settings,
        &snakes,
    )
    .expect("valid map game");

    let mut frames = vec![game.board.clone()];
    let mut stopped = "turn_limit";
    while game.board.turn < turns {
        let game_over = standard::is_game_over(&game.board);
        if game_over {
            stopped = "game_over";
            break;
        }

        let t = game.board.turn;
        let moves: Vec<(String, Direction)> = game
            .board
            .snakes
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.eliminated_cause.is_eliminated())
            .map(|(i, s)| (s.id.clone(), CYCLE[(t + i as i32) as usize % 4]))
            .collect();

        let mut turn_rng = ChaCha8Rng::seed_from_u64(k.wrapping_add(t as u64));
        engine_core::advance_turn(&mut game, &moves, &mut turn_rng).expect("valid engine turn");
        frames.push(game.board.clone());
    }
    (frames, stopped)
}

/// Driver-vs-engine per-turn board equality for the static hazard maps
/// (E4, DEV-2791): the map hooks (the driver) and the engine's Standard
/// pipeline on a `create_map_game` board (the live CLI path) must produce
/// the same boards turn for turn with live hazards on the board — the
/// proof that running these maps through the unchanged engine pipeline,
/// not the hooks, is behavior-preserving. Map games end in hazard deaths
/// (the CYCLE snakes walk over hazards), so both sides stop early; the
/// stop reason and every frame must still agree.
#[test]
fn driver_matches_engine_turn_for_turn_for_static_hazard_maps() {
    const TURNS: i32 = 30;
    for map_id in ["hz_inner_wall", "hz_rings", "hz_columns"] {
        for k in [7u64, 42] {
            let map = rules::maps::get_map(map_id).unwrap();
            let snake_ids = vec!["s0".to_string(), "s1".to_string()];
            let settings = MapSettings {
                standard: StandardSettings {
                    food_spawn_chance: 15,
                    minimum_food: 1,
                    hazard_damage_per_turn: 14,
                },
                shrink_every_n_turns: 25,
                rand: MapRand::Seeded(k),
            };

            let (driver_frames, driver_stopped) =
                run_map_driver(map, 11, 11, &snake_ids, &settings, TURNS)
                    .unwrap_or_else(|e| panic!("{map_id} seed {k}: driver failed: {e}"));
            let (engine_frames, engine_stopped) = map_engine_frames(map, k, TURNS);

            assert_eq!(
                driver_frames.len(),
                engine_frames.len(),
                "{map_id} seed {k}: frame count (driver stopped {driver_stopped:?}, \
                 engine {engine_stopped:?})"
            );
            assert_eq!(
                driver_stopped, engine_stopped,
                "{map_id} seed {k}: stop reason"
            );
            for (turn, (d, e)) in driver_frames.iter().zip(&engine_frames).enumerate() {
                assert_eq!(
                    &d.board, e,
                    "{map_id} seed {k} frame {turn}: the map hooks and the standard \
                     engine pipeline produce different boards — a stage-order assumption \
                     broke"
                );
            }
        }
    }
}

/// The royale hook's hazard output is identical to the engine's
/// `apply_turn` royale arm turn-for-turn (both construct
/// `ChaCha8Rng::seed_from_u64(seed)` and replay the same draws): fed
/// `MapRand::Seeded(game_seed(game_id))` with matching settings, the
/// hook's hazards equal the engine game's hazards on every frame.
#[test]
fn royale_hook_hazards_match_the_engine_arm() {
    const TURNS: i32 = 30; // crosses the first shrink at turn 25
    const K: u64 = 7;

    let map = rules::maps::get_map("royale").unwrap();
    let snake_ids = vec!["s0".to_string(), "s1".to_string()];
    let settings = MapSettings {
        standard: StandardSettings {
            food_spawn_chance: 15,
            minimum_food: 1,
            hazard_damage_per_turn: 14,
        },
        shrink_every_n_turns: 25,
        rand: MapRand::Seeded(K),
    };

    let (driver_frames, _) =
        run_map_driver(map, 11, 11, &snake_ids, &settings, TURNS).expect("driver runs");
    let (engine_frames, _) = engine_frames(engine_core::GameMode::Royale, K, TURNS);

    // Hazards equal on every frame (already implied by full board
    // equality above; asserted explicitly because the hazard stream is
    // the stored-seed cross-process contract).
    let mut hazard_frames = 0;
    for (turn, (d, e)) in driver_frames.iter().zip(&engine_frames).enumerate() {
        assert_eq!(
            d.board.hazards, e.hazards,
            "turn {turn}: the royale hook's hazard stream diverged from the \
             engine's apply_turn royale arm"
        );
        if !d.board.hazards.is_empty() {
            hazard_frames += 1;
        }
    }
    assert!(hazard_frames > 0, "the run must cross the first shrink");
}

/// `RulesError` flows through the driver's error path with its Display
/// text intact (the map layer's refusals render through it).
#[test]
fn driver_propagates_rules_errors() {
    let map = rules::maps::get_map("standard").unwrap();
    let settings = MapSettings {
        standard: StandardSettings::default(),
        shrink_every_n_turns: 25,
        rand: MapRand::Min,
    };
    // 17 snakes: TooManySnakes through the dispatch.
    let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
    let err = map.setup_board(11, 11, &ids, &settings).unwrap_err();
    assert_eq!(err, RulesError::TooManySnakes);
    assert_eq!(err.to_string(), "too many snakes for fixed start positions");

    // A shrink frequency below 1 refuses through the royale hook.
    let map = rules::maps::get_map("royale").unwrap();
    let mut board = BoardState {
        turn: 0,
        width: 11,
        height: 11,
        food: vec![],
        snakes: vec![],
        hazards: vec![],
    };
    let mut s = settings.clone();
    s.shrink_every_n_turns = 0;
    let err = map.post_update_board(&mut board, &s).unwrap_err();
    assert_eq!(err, RulesError::InvalidShrinkFrequency);
    assert!(err.to_string().contains("shrink"));
}

// ---------------------------------------------------------------------------
// Hook loop ≡ run_map_driver (DEV-2806, §2): the CLI's per-turn order
// (`engine_core::pre_update_map_turn` → moves →
// `engine_core::advance_map_turn`), driven on a `create_map_game` game,
// must produce the same boards as the driver's map-level loop.
// ---------------------------------------------------------------------------

/// Drive a `create_map_game` game through the CLI's per-turn order —
/// the engine's map-turn entry points, not the map-level stages — and
/// record the board after every turn. Mirrors `run_game_on_map`'s loop
/// minus HTTP: game-over check first, then the pre hook, then the
/// moves, then stages + post hook + increment. One snake gets the CLI's
/// #147 `AllSnakesDead` override so `stop_reason` matches the driver's
/// solo game-over check.
fn run_engine_map_loop(
    map: &'static dyn GameMap,
    width: i32,
    height: i32,
    snake_ids: &[String],
    settings: &MapSettings,
    turns: i32,
) -> Result<Vec<BoardState>, String> {
    run_engine_map_game(
        map,
        engine_core::GameMode::Standard,
        width,
        height,
        snake_ids,
        settings,
        turns,
    )
    .map(|(frames, _)| frames)
}

/// A test-only map with real per-turn hooks (never registered): the pre
/// hook adds one hazard per turn at a `rand_for(turn)`-derived cell, and
/// the post hook places food in the last column on turns divisible by 3
/// — a fixed scan the standard algorithm never performs (it shuffles the
/// unoccupied list and rolls a chance).
struct PerTurnProbeMap;

impl GameMap for PerTurnProbeMap {
    fn id(&self) -> &'static str {
        "test_per_turn_probe"
    }
    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Per-turn probe",
            author: "rules tests",
            description: "test-only map with per-turn hooks, never registered",
            version: 1,
            min_players: 0,
            max_players: 0,
            board_sizes: BoardSizes::Any,
            tags: &[],
        }
    }
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = rules::maps::get_map("standard")
            .unwrap()
            .setup_board(width, height, snake_ids, settings)?;
        board.food.clear();
        Ok(board)
    }
    fn pre_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        // One hazard per turn, exercising the per-turn `rand_for` model
        // under seeds (`MapRg::intn` takes and returns `usize`).
        let mut rng = settings.rand_for(board.turn);
        board.hazards.push(Point::new(
            rng.intn(board.width as usize) as i32,
            rng.intn(board.height as usize) as i32,
        ));
        Ok(())
    }
    fn post_update_board(
        &self,
        board: &mut BoardState,
        _settings: &MapSettings,
    ) -> Result<(), RulesError> {
        if board.turn % 3 == 0 {
            let x = board.width - 1;
            for y in (0..board.height).rev() {
                let p = Point::new(x, y);
                let occupied =
                    board.food.contains(&p) || board.snakes.iter().any(|s| s.body.contains(&p));
                if !occupied {
                    board.food.push(p);
                    break;
                }
            }
        }
        Ok(())
    }
}

static PROBE: PerTurnProbeMap = PerTurnProbeMap;

/// The §2 table's common settings (Go's map-game values, shrink 25).
fn table_settings(rand: MapRand) -> MapSettings {
    MapSettings {
        standard: StandardSettings {
            food_spawn_chance: 15,
            minimum_food: 1,
            hazard_damage_per_turn: 14,
        },
        shrink_every_n_turns: 25,
        rand,
    }
}

/// One row of the equivalence table: the driver and the engine-side hook
/// loop must produce identical boards, frame for frame (hazards compared
/// exactly, order included — both sides run the same Rust hooks). The
/// rivers/islands maps run at their own sizes (11/19/25), the static maps
/// and the probe at 11x11, and the healing_pools rows (DEV-2795) carry
/// their own settings (healing damage −10, shrink 10) — every row's
/// `MapSettings` is the caller's.
fn assert_hook_loop_matches_driver(
    map: &'static dyn GameMap,
    width: i32,
    height: i32,
    settings: &MapSettings,
    snake_ids: &[String],
) {
    let (driver_frames, driver_stopped) =
        run_map_driver(map, width, height, snake_ids, settings, 40)
            .unwrap_or_else(|e| panic!("{} {:?}: driver failed: {e}", map.id(), settings.rand));
    let loop_frames = run_engine_map_loop(map, width, height, snake_ids, settings, 40)
        .unwrap_or_else(|e| panic!("{} {:?}: hook loop failed: {e}", map.id(), settings.rand));

    assert_eq!(
        driver_frames.len(),
        loop_frames.len(),
        "{} {:?}: frame count (driver stopped {driver_stopped:?})",
        map.id(),
        settings.rand
    );
    for (turn, (d, l)) in driver_frames.iter().zip(&loop_frames).enumerate() {
        assert_eq!(
            &d.board,
            l,
            "{} {:?} frame {turn}: the map hooks and the engine-side hook loop \
             produce different boards",
            map.id(),
            settings.rand
        );
    }
}

/// §2's equivalence: for the three static maps and the per-turn probe
/// map, across seeded/Min/Max rand sources (Min/Max are operation-level
/// ports of Go's MinRand/MaxRand, so they catch a loop that uses the
/// wrong food path), the CLI's per-turn order equals `run_map_driver`.
/// The family maps (DEV-2797's rivers, DEV-2798's islands, DEV-2148's
/// castle_wall) run the same table at their own sizes — 11x11, 19x19,
/// 25x25 — where a `spawn_food` leak in the engine path shows up as an
/// engine-side/driver-side divergence (engine food lands on
/// rivers/islands; hook food doesn't), plus `hz_rivers_bridges_xl`
/// with 12 snakes and `hz_islands_bridges_lg` with 16 under
/// `MapRand::Min` (the crowded-quadrant arms, the latter at the player
/// ceiling), and the castle xl map with 12 snakes (the third start
/// group).
/// `arcade_maze` (DEV-2799) runs the table at its own 19x21 (the
/// map's one fixed size — the first non-square map in the table)
/// plus a 6-snake arm at the map's own player ceiling.
/// `healing_pools` (DEV-2795) runs at all three of its sizes with
/// healing settings (damage −10, shrink 10 — the removals at post-turns
/// 10/20/30 are crossed by the 40-turn runs), plus a 16-snake healing
/// row at 19x19.
#[test]
fn cli_hook_loop_matches_run_map_driver() {
    let maps: Vec<&'static dyn GameMap> = vec![
        rules::maps::get_map("hz_inner_wall").unwrap(),
        rules::maps::get_map("hz_rings").unwrap(),
        rules::maps::get_map("hz_columns").unwrap(),
        rules::maps::get_map("hz_grow_box").unwrap(),
        rules::maps::get_map("hz_expand_box").unwrap(),
        rules::maps::get_map("hz_expand_scatter").unwrap(),
        rules::maps::get_map("hz_spiral").unwrap(),
        rules::maps::get_map("hz_scatter").unwrap(),
        rules::maps::get_map("hz_hazard_pits").unwrap(),
        rules::maps::get_map("sinkholes").unwrap(),
        &PROBE,
    ];
    let two = vec!["s0".to_string(), "s1".to_string()];

    for map in maps {
        for rand in [
            MapRand::Seeded(7),
            MapRand::Seeded(42),
            MapRand::Seeded(1234),
            MapRand::Min,
            MapRand::Max,
        ] {
            assert_hook_loop_matches_driver(map, 11, 11, &table_settings(rand), &two);
        }
    }

    // The family maps (rivers + islands, and the castle_wall maps of
    // DEV-2148) at their own sizes, all five rand values.
    for (map_id, size) in [
        ("hz_rivers_bridges", 11),
        ("hz_rivers_bridges_lg", 19),
        ("hz_rivers_bridges_xl", 25),
        ("hz_islands_bridges", 11),
        ("hz_islands_bridges_lg", 19),
        ("hz_castle_wall", 11),
        ("hz_castle_wall_lg", 19),
        ("hz_castle_wall_xl", 25),
    ] {
        let map = rules::maps::get_map(map_id).unwrap();
        for rand in [
            MapRand::Seeded(7),
            MapRand::Seeded(42),
            MapRand::Seeded(1234),
            MapRand::Min,
            MapRand::Max,
        ] {
            assert_hook_loop_matches_driver(map, size, size, &table_settings(rand), &two);
        }
    }
    // The crowded-quadrant arms: 12 snakes on the rivers xl map and
    // 16 on the islands lg map (its player ceiling — the map's own
    // starts) under MinRand, plus the castle xl map with 12 snakes
    // (DEV-2148 — the third start group, 9+ snakes) — the
    // group-append arms through the real hook loop.
    let twelve: Vec<String> = (0..12).map(|i| format!("s{i}")).collect();
    assert_hook_loop_matches_driver(
        rules::maps::get_map("hz_rivers_bridges_xl").unwrap(),
        25,
        25,
        &table_settings(MapRand::Min),
        &twelve,
    );
    assert_hook_loop_matches_driver(
        rules::maps::get_map("hz_castle_wall_xl").unwrap(),
        25,
        25,
        &table_settings(MapRand::Min),
        &twelve,
    );
    let sixteen: Vec<String> = (0..16).map(|i| format!("s{i}")).collect();
    assert_hook_loop_matches_driver(
        rules::maps::get_map("hz_islands_bridges_lg").unwrap(),
        19,
        19,
        &table_settings(MapRand::Min),
        &sixteen,
    );

    // The healing_pools rows (DEV-2795): all three sizes, all five
    // rand values, healing settings — damage −10, shrink 10, so the
    // 40-turn runs cross the removals at post-turns 10, 20 and 30
    // (19x19 with 4 pools still has one left). Plus the 16-snake
    // healing row: the crowded 19x19 board where the CYCLE walkers
    // genuinely stand on pools and heal on both sides.
    let healing_settings = |rand: MapRand| MapSettings {
        standard: StandardSettings {
            food_spawn_chance: 15,
            minimum_food: 1,
            hazard_damage_per_turn: -10,
        },
        shrink_every_n_turns: 10,
        rand,
    };
    let healing = rules::maps::get_map("healing_pools").unwrap();
    for size in [7, 11, 19] {
        for rand in [
            MapRand::Seeded(7),
            MapRand::Seeded(42),
            MapRand::Seeded(1234),
            MapRand::Min,
            MapRand::Max,
        ] {
            assert_hook_loop_matches_driver(healing, size, size, &healing_settings(rand), &two);
        }
    }
    assert_hook_loop_matches_driver(healing, 19, 19, &healing_settings(MapRand::Min), &sixteen);

    // The sinkholes rows (DEV-2796): the table above runs the default
    // cadence 25 at 11x11 (the centre and ring 1 inside 40 turns);
    // this block runs shrink 3 — the full spread inside 40 turns — at
    // all three fixed sizes plus 8x8 (a size Go runs but doesn't list,
    // whose off-board layers the engine-side loop must carry raw,
    // exactly like the driver's), under all five rand values. The
    // hazard part is RNG-free, but food still draws from the seeded
    // stream, so the rows keep the full five-rand sweep.
    let sinkholes = rules::maps::get_map("sinkholes").unwrap();
    for (width, height) in [(7, 7), (11, 11), (19, 19), (8, 8)] {
        for rand in [
            MapRand::Seeded(7),
            MapRand::Seeded(42),
            MapRand::Seeded(1234),
            MapRand::Min,
            MapRand::Max,
        ] {
            let settings = MapSettings {
                shrink_every_n_turns: 3,
                ..table_settings(rand)
            };
            assert_hook_loop_matches_driver(sinkholes, width, height, &settings, &two);
        }
    }

    // The solo game-over branch (the CLI's #147 override) on both sides.
    let one = vec!["s0".to_string()];
    for rand in [MapRand::Seeded(42), MapRand::Min, MapRand::Max] {
        assert_hook_loop_matches_driver(&PROBE, 11, 11, &table_settings(rand), &one);
    }

    // The solo_maze rows (DEV-2800): one snake (the map's own setup
    // requirement — and the CLI's #147 solo game-over override on both
    // sides), 11x11 over the five rand values, plus a 13x9 `Seeded(7)`
    // row (a size Go runs that isn't in the map's metadata list).
    let solo_maze = rules::maps::get_map("solo_maze").unwrap();
    for rand in [
        MapRand::Seeded(7),
        MapRand::Seeded(42),
        MapRand::Seeded(1234),
        MapRand::Min,
        MapRand::Max,
    ] {
        assert_hook_loop_matches_driver(solo_maze, 11, 11, &table_settings(rand), &one);
    }
    assert_hook_loop_matches_driver(solo_maze, 13, 9, &table_settings(MapRand::Seeded(7)), &one);

    // Event coverage: the Min row's final frame decodes to level 3 —
    // the hook-driven level-ups really happen through
    // `advance_map_turn` (the game dies at turn 3, so the final frame
    // IS the level-3 board).
    let (min_frames, min_stopped) =
        run_map_driver(solo_maze, 11, 11, &one, &table_settings(MapRand::Min), 40)
            .unwrap_or_else(|e| panic!("solo_maze min driver failed: {e}"));
    assert_eq!(min_stopped, "game_over");
    let final_board = &min_frames.last().unwrap().board;
    let level: i64 = (0..final_board.width).fold(0i64, |acc, x| {
        acc * 2 + i64::from(final_board.hazards.contains(&Point::new(x, 0)))
    });
    assert_eq!(level, 3, "the final frame's bit row decodes to level 3");

    // The arcade_maze rows (DEV-2799): 19x21 (the map's one fixed
    // size — the first non-square map in the table) over the five
    // rand values with two snakes, plus the 6-snake arm at the map's
    // own player ceiling under Min and Seeded(42).
    let arcade = rules::maps::get_map("arcade_maze").unwrap();
    for rand in [
        MapRand::Seeded(7),
        MapRand::Seeded(42),
        MapRand::Seeded(1234),
        MapRand::Min,
        MapRand::Max,
    ] {
        assert_hook_loop_matches_driver(arcade, 19, 21, &table_settings(rand), &two);
    }
    let six: Vec<String> = (0..6).map(|i| format!("s{i}")).collect();
    assert_hook_loop_matches_driver(arcade, 19, 21, &table_settings(MapRand::Min), &six);
    assert_hook_loop_matches_driver(arcade, 19, 21, &table_settings(MapRand::Seeded(42)), &six);
}

/// The probe really did per-turn work in the Seeded(42) run: hazards
/// accumulate one per turn, the fixed-scan food lands in the last
/// column, and a hook-added hazard actually damaged a snake (a health
/// drop bigger than the base 1 in a single turn — why this table keeps
/// `hazard_damage_per_turn: 14`).
#[test]
fn probe_map_per_turn_events_actually_fire() {
    let snake_ids = vec!["s0".to_string(), "s1".to_string()];
    let settings = table_settings(MapRand::Seeded(42));
    let (frames, _) =
        run_map_driver(&PROBE, 11, 11, &snake_ids, &settings, 40).expect("probe driver run");

    let turns_played = frames.len() - 1;
    assert!(
        turns_played >= 10,
        "the probe run ended after {turns_played} turns — too short to prove anything"
    );
    let final_board = &frames.last().unwrap().board;
    assert_eq!(
        final_board.hazards.len(),
        turns_played,
        "one pre-hook hazard per turn played"
    );
    assert!(
        frames
            .iter()
            .any(|f| f.board.food.iter().any(|p| p.x == 10)),
        "no frame shows the fixed-scan food in the last column"
    );

    let mut hazard_damaged = false;
    for pair in frames.windows(2) {
        for before in &pair[0].board.snakes {
            if before.eliminated_cause.is_eliminated() {
                continue;
            }
            if let Some(after) = pair[1].board.snakes.iter().find(|s| s.id == before.id)
                && !after.eliminated_cause.is_eliminated()
                && before.health - after.health > 1
            {
                hazard_damaged = true;
            }
        }
    }
    assert!(
        hazard_damaged,
        "no snake ever took hook-hazard damage (health drop > 1) in 40 seeded turns"
    );
}

/// Negative control: the engine pipeline (`advance_turn`, no hooks) on
/// the same `create_map_game(&PROBE, Seeded(42))` start produces
/// different boards from the hook loop — the engine path never runs
/// the map's per-turn hooks (its food comes from `spawn_food`, and no
/// hazards accumulate).
#[test]
fn hook_loop_differs_from_engine_pipeline_for_the_probe_map() {
    let snake_ids = vec!["s0".to_string(), "s1".to_string()];
    let settings = table_settings(MapRand::Seeded(42));
    let (driver_frames, _) =
        run_map_driver(&PROBE, 11, 11, &snake_ids, &settings, 10).expect("driver runs");
    let (engine_frames, _) = map_engine_frames(&PROBE, 42, 10);

    let differs = driver_frames
        .iter()
        .zip(&engine_frames)
        .any(|(d, e)| d.board.hazards != e.hazards || d.board.food != e.food);
    assert!(
        differs,
        "the engine pipeline reproduced the probe's hook boards — the negative \
         control is vacuous"
    );
}
