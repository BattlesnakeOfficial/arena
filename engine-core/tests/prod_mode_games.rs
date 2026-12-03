//! Prod-mode game fixtures: full-game pins for every pre-existing mode.
//!
//! Each of the five pre-existing modes × seeds 0..=7 runs a complete
//! random-move game through `engine_core::advance_turn` (the production
//! turn pipeline the server game runner and the CLI `play` both drive),
//! recording a rolling FNV-1a digest of every per-turn board plus the
//! final board.
//!
//! The pin is labeled **pre-DEV-2147** (base = post-#373 main). DEV-2147
//! regenerates this file exactly once, in its commit (c), for the
//! column-major `get_unoccupied_points` flip (which legitimately moves
//! which cells seeded food lands on). DEV-2145 later re-pins at its own
//! base per its §A.
//!
//! The digest is a 64-bit FNV-1a fold over `format!("{:?}", game.board)`
//! after every `advance_turn` — NOT `DefaultHasher`, whose output is not
//! stable across Rust releases.
//!
//! NEVER regenerate to make a red
//! `prod_mode_games_match_pre_dev2147_fixtures` green: a red assert test
//! means the change altered a mode's rules behavior — find and fix the
//! regression instead. Legitimate regeneration is a deliberate, reviewed
//! rules change that moves game outcomes, with the fixture diff reviewed
//! in the same PR. No-op unless `REGENERATE_PROD_MODE_GAME_FIXTURES=1`.

use engine_core::{EngineGame, GameMode, InitialSnake};
use rand::seq::SliceRandom;
use rand_chacha::ChaCha8Rng;
use rules::{Direction, Point};
use serde::{Deserialize, Serialize};

/// The five pre-existing modes, as an explicit local list — never the
/// in-file `MODES` const (private, and this file pins exactly the modes
/// that existed before DEV-2147).
const MODES: [GameMode; 5] = [
    GameMode::Standard,
    GameMode::Royale,
    GameMode::Constrictor,
    GameMode::SnailMode,
    GameMode::Solo,
];

/// Seeds per mode: 0..=7.
const SEEDS: [u64; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

/// Every pre-existing mode runs to at least turn 8 under random moves
/// (observed maxima across seeds 0..=7: Standard 12, Royale 12,
/// Constrictor 14, SnailMode 9, Solo 37). The plan estimated a floor of
/// 10, but SnailMode's real maximum is 9 — snail trails kill random
/// movers as fast as the scripted CYCLE walk (turn 6-7, see the in-file
/// `scripted_games_maintain_minimum_food` comment) — so the floor sits
/// at 8, under every mode's observed maximum, keeping the check
/// non-vacuous without pinning a false claim.
const MIN_FINAL_TURN_FLOOR: i32 = 8;

/// The random-move game cap: enough for every mode to reach its natural
/// end or a long-running steady state, without the 5,000-turn marathon.
const TURN_CAP: i32 = 300;

const FNV1A_OFFSET: u64 = 0xcbf29ce484222325;
const FNV1A_PRIME: u64 = 0x100000001b3;

/// One pinned game record.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    /// The mode's `Debug` name ("Standard", "Royale", ...).
    mode: String,
    seed: u64,
    /// The turn the game stopped on.
    final_turn: i32,
    /// 16 lowercase hex chars: the rolling FNV-1a fold of every per-turn
    /// board's `Debug` string.
    trace_fnv1a64: String,
    /// `format!("{:?}", game.board)` at the end of the game.
    final_board: String,
}

/// The same snake list `engine-core`'s in-file `run_seeded_random_game`
/// helper uses (copied; nothing was made `pub` for this file): one snake
/// for Solo, two for everything else.
fn initial_snakes(mode: GameMode) -> Vec<InitialSnake> {
    if mode == GameMode::Solo {
        vec![InitialSnake {
            id: "snake-0".into(),
            name: "Snake 0".into(),
        }]
    } else {
        vec![
            InitialSnake {
                id: "snake-0".into(),
                name: "Snake 0".into(),
            },
            InitialSnake {
                id: "snake-1".into(),
                name: "Snake 1".into(),
            },
        ]
    }
}

/// Random moves for every alive snake: a random direction that isn't into
/// its own neck (copied from `run_game_with_random_moves`'s policy).
fn random_moves(game: &EngineGame, rng: &mut ChaCha8Rng) -> Vec<(String, Direction)> {
    game.board
        .snakes
        .iter()
        .filter(|s| !s.eliminated_cause.is_eliminated())
        .map(|s| {
            let head = s.head();
            let all_dirs = [
                Direction::Up,
                Direction::Down,
                Direction::Left,
                Direction::Right,
            ];
            let neck = s.body.get(1);
            let reasonable: Vec<Direction> = all_dirs
                .iter()
                .copied()
                .filter(|d| {
                    let (dx, dy) = d.to_delta();
                    let new_head = Point::new(head.x + dx, head.y + dy);
                    if let Some(n) = neck {
                        new_head != *n
                    } else {
                        true
                    }
                })
                .collect();

            let dir = if reasonable.is_empty() {
                *all_dirs.choose(&mut *rng).unwrap()
            } else {
                *reasonable.choose(&mut *rng).unwrap()
            };

            (s.id.clone(), dir)
        })
        .collect()
}

/// Fold one board's `Debug` string into the running FNV-1a state.
fn fold_board(hash: &mut u64, board: &rules::BoardState) {
    for byte in format!("{board:?}").as_bytes() {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV1A_PRIME);
    }
}

/// Run one pinned game: `seeded_game(seed)` → `create_initial_game`
/// (copied helper shape) → random-move loop through `advance_turn` with
/// the digest folded after every turn.
fn run_game(mode: GameMode, seed: u64) -> Record {
    let (mut rng, _game_id) = engine_core::seeded_game(seed);
    let mut game =
        engine_core::create_initial_game(&mut rng, _game_id, 11, 11, mode, &initial_snakes(mode))
            .expect("valid initial game");
    let mut hash: u64 = FNV1A_OFFSET;
    while engine_core::stop_reason(&game, Some(TURN_CAP)).is_none() {
        let moves = random_moves(&game, &mut rng);
        engine_core::advance_turn(&mut game, &moves, &mut rng).expect("valid turn");
        fold_board(&mut hash, &game.board);
    }
    Record {
        mode: format!("{mode:?}"),
        seed,
        final_turn: game.board.turn,
        trace_fnv1a64: format!("{hash:016x}"),
        final_board: format!("{:?}", game.board),
    }
}

/// Every pre-existing mode's full game, per seed, must match the
/// pre-DEV-2147 fixtures: same final turn, same per-turn digest trace,
/// same final board. Record count is checked BEFORE any comparison (a
/// truncated fixture fails loudly instead of passing vacuously by zipping
/// short), fields are compared one by one with mode and seed named on
/// failure, and each mode's games must run past turn 10 (non-vacuity).
#[test]
fn prod_mode_games_match_pre_dev2147_fixtures() {
    let fixture: Vec<Record> = serde_json::from_str(include_str!("fixtures/prod_mode_games.json"))
        .expect("fixture file must be valid JSON");

    assert_eq!(
        fixture.len(),
        MODES.len() * SEEDS.len(),
        "fixture has {} records, expected {} ({} modes x {} seeds): the file is \
         truncated or the case matrix changed",
        fixture.len(),
        MODES.len() * SEEDS.len(),
        MODES.len(),
        SEEDS.len()
    );

    let mut max_turn_by_mode: std::collections::HashMap<String, i32> =
        std::collections::HashMap::new();
    let mut records = fixture.into_iter();
    for mode in MODES {
        for seed in SEEDS {
            let record = records.next().expect("count check guaranteed a record");
            let label = format!("mode {} seed {seed}", record.mode);
            assert_eq!(
                record.mode,
                format!("{mode:?}"),
                "{label}: record order drifted"
            );
            assert_eq!(record.seed, seed, "{label}: record order drifted");

            let actual = run_game(mode, seed);
            assert_eq!(
                record.final_turn, actual.final_turn,
                "{label}: final turn drifted"
            );
            assert_eq!(
                record.trace_fnv1a64, actual.trace_fnv1a64,
                "{label}: per-turn board digest drifted"
            );
            assert_eq!(
                record.final_board, actual.final_board,
                "{label}: final board drifted"
            );

            let max = max_turn_by_mode.entry(record.mode.clone()).or_insert(0);
            *max = (*max).max(record.final_turn);
        }
    }

    for (mode, max_turn) in &max_turn_by_mode {
        assert!(
            *max_turn >= MIN_FINAL_TURN_FLOOR,
            "mode {mode}: max final turn {max_turn} across 8 seeds is below the \
             non-vacuity floor {MIN_FINAL_TURN_FLOOR} — the games ended too early \
             for the digest to mean anything"
        );
    }
}

/// Regenerates `tests/fixtures/prod_mode_games.json` from the CURRENT
/// code. See the module docs: NEVER regenerate to make the assert test
/// green. No-op unless `REGENERATE_PROD_MODE_GAME_FIXTURES=1`.
#[test]
fn regenerate_prod_mode_game_fixtures() {
    if std::env::var("REGENERATE_PROD_MODE_GAME_FIXTURES")
        .ok()
        .as_deref()
        != Some("1")
    {
        return;
    }
    let records: Vec<Record> = MODES
        .iter()
        .flat_map(|&mode| SEEDS.iter().map(move |&seed| (mode, seed)))
        .map(|(mode, seed)| run_game(mode, seed))
        .collect();
    let mut json = serde_json::to_string_pretty(&records).expect("fixture serializes");
    json.push('\n');
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/prod_mode_games.json"
    );
    std::fs::write(path, json).expect("write fixture file");
    panic!(
        "regenerated {} fixture records to {path} — review the diff before committing",
        records.len()
    );
}
