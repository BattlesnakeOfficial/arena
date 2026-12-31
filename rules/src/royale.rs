//! Royale game mode: standard rules plus a shrinking board.
//!
//! Ported from the canonical Go implementation
//! (`BattlesnakeOfficial/rules`, `royale.go`). Every `shrink_every_n_turns`
//! turns one board edge is chosen at random and the hazard region grows
//! inward from it by one row/column. Snakes whose head ends a turn in a
//! hazard take `hazard_damage_per_turn` extra damage (see
//! [`crate::standard::damage_hazards`]) unless there is food on that square.
//!
//! # Determinism
//!
//! The Go implementation derives hazard randomness from the game seed only
//! (`settings.GetRand(0)`, i.e. `rand.New(rand.NewSource(seed))`): each turn
//! it re-creates the generator from the seed and replays `turn /
//! shrink_every_n_turns` draws. This makes the hazard sequence a pure
//! function of `(seed, board size, turn)` and guarantees hazards only ever
//! grow.
//!
//! This port keeps that structure but uses [`rand_chacha::ChaCha8Rng`]
//! (seeded from a `u64` game seed) instead of Go's `math/rand`, because the
//! crate's other RNG use (`food.rs`) already goes through the `rand` traits
//! and Go's generator is not practical to reproduce bit-for-bit. The result
//! is NOT the same shrink sequence as the Go engine for a given seed, but it
//! IS fully deterministic for a given seed: replaying a game with the same
//! seed produces the same hazards on every turn. `ChaCha8Rng` is documented
//! as a reproducible, portable stream.
//!
//! Where the seed comes from depends on the caller. CLI games derive it from
//! the game ID, which comes from `-r`, so they can be replayed. Arena server
//! games use a private random seed that is stored only while the game runs, so
//! their hazards cannot be recomputed from the game ID.
//!
//! # Hazard RNG injection
//!
//! `populate_hazards` takes its RNG by injection (`&mut dyn MapRng`): the
//! engine's callers construct `ChaCha8Rng::seed_from_u64(settings.seed)` at
//! the call site, map-layer callers derive it via
//! `MapRand::Seeded(seed).rand_for(0)`. Either way the hazard sequence
//! remains a pure function of `(seed, size, turn)`.

use crate::maps::MapRng;
use crate::standard;
use crate::types::*;

/// Settings for the Royale game mode (used alongside [`StandardSettings`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoyaleSettings {
    /// Number of turns between board shrinks. Default 25, matching the
    /// official Battlesnake CLI default (`royale.go`'s internal fallback is
    /// 20, but every shipped configuration uses 25).
    pub shrink_every_n_turns: i32,
    /// Game seed for hazard placement. CLI games derive it from the game ID so
    /// `-r` replays are deterministic; arena server games use a private random
    /// seed, which must never reach a snake or the public while the game runs.
    /// See the module docs on determinism.
    /// The stored-seed contract the engine consumes: callers construct the
    /// hazard RNG from it at the call site — `populate_hazards` itself no
    /// longer reads it.
    pub seed: u64,
}

impl Default for RoyaleSettings {
    fn default() -> Self {
        Self {
            shrink_every_n_turns: 25,
            seed: 0,
        }
    }
}

/// Recompute the royale hazard border for the upcoming turn.
///
/// Faithful port of Go `PopulateHazardsRoyale`:
/// - Hazards are cleared and rebuilt from scratch every call.
/// - Uses `board.turn + 1` (the turn currently being resolved), not the
///   previous turn stored in the board state.
/// - Errors if `shrink_every_n_turns < 1`.
/// - Replays `turn / shrink_every_n_turns` random edge choices from the
///   injected RNG, shrinking the safe rectangle by one row/column per
///   choice; everything outside the rectangle becomes hazard.
///
/// The RNG is injected (see the module docs): the engine constructs
/// `ChaCha8Rng::seed_from_u64(settings.seed)` at the call site, so each
/// call replays identical draws and the hazard region grows monotonically
/// over the course of a game.
pub fn populate_hazards(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
    shrink_every_n_turns: i32,
) -> Result<(), RulesError> {
    board.hazards.clear();

    // Royale uses the current turn to generate hazards, not the previous
    // turn that's in the board state.
    let turn = board.turn + 1;

    if shrink_every_n_turns < 1 {
        return Err(RulesError::InvalidShrinkFrequency);
    }

    if turn < shrink_every_n_turns {
        return Ok(());
    }

    let num_shrinks = turn / shrink_every_n_turns;
    let (mut min_x, mut max_x) = (0, board.width - 1);
    let (mut min_y, mut max_y) = (0, board.height - 1);
    for _ in 0..num_shrinks {
        match rng.intn(4) {
            0 => min_x += 1,
            1 => max_x -= 1,
            2 => min_y += 1,
            _ => max_y -= 1,
        }
    }

    for x in 0..board.width {
        for y in 0..board.height {
            if x < min_x || x > max_x || y < min_y || y > max_y {
                board.hazards.push(Point::new(x, y));
            }
        }
    }

    Ok(())
}

/// Execute one turn of the royale rules pipeline.
///
/// Returns `true` if the game was already over BEFORE processing (early
/// exit), mirroring [`standard::execute_turn`].
///
/// Pipeline order (matches Go's `royaleRulesetStages`):
///   1. `is_game_over` check
///   2. `move_snakes`
///   3. `reduce_snake_health`
///   4. `damage_hazards` (damages snakes on hazards placed in PREVIOUS turns)
///   5. `feed_snakes`
///   6. `eliminate_snakes`
///   7. `populate_hazards` (spawns hazards that take effect NEXT turn)
///   8. `board.turn += 1`
///
/// Note the order of operations around food: hazard damage is applied before
/// feeding, but a food square inside a hazard negates that hazard entry's
/// damage entirely (Go `DamageHazardsStandard` skips the square), and the
/// snake then eats and restores to full health in `feed_snakes`.
///
/// NOTE: food spawning is NOT in this pipeline -- caller invokes it after,
/// same as with `standard::execute_turn`.
pub fn execute_turn(
    board: &mut BoardState,
    moves: &[SnakeMove],
    settings: &StandardSettings,
    royale_settings: &RoyaleSettings,
    rng: &mut dyn MapRng,
) -> Result<bool, RulesError> {
    if standard::is_game_over(board) {
        return Ok(true);
    }

    standard::move_snakes(board, moves)?;
    standard::reduce_snake_health(board);
    standard::damage_hazards(board, settings);
    standard::feed_snakes(board);
    standard::eliminate_snakes(board)?;
    populate_hazards(rng, board, royale_settings.shrink_every_n_turns)?;

    board.turn += 1;

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{make_board, make_snake};
    use proptest::prelude::*;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;
    use std::collections::HashSet;

    /// The RNG a caller derives from the stored seed: the stream the
    /// engine constructs (and the map layer derives via
    /// `MapRand::Seeded(seed).rand_for(0)`).
    fn seed_rng(s: &RoyaleSettings) -> ChaCha8Rng {
        ChaCha8Rng::seed_from_u64(s.seed)
    }

    fn settings(shrink: i32, seed: u64) -> RoyaleSettings {
        RoyaleSettings {
            shrink_every_n_turns: shrink,
            seed,
        }
    }

    /// Compute hazards for a given stored board turn.
    fn hazards_at(width: i32, height: i32, board_turn: i32, s: &RoyaleSettings) -> Vec<Point> {
        let mut board = make_board(width, height, vec![]);
        board.turn = board_turn;
        let mut rng = seed_rng(s);
        populate_hazards(&mut rng, &mut board, s.shrink_every_n_turns).unwrap();
        board.hazards
    }

    #[test]
    fn no_hazards_before_first_shrink() {
        let s = settings(25, 42);
        // board.turn = t resolves turn t+1; turns 1..=24 have no hazards.
        for board_turn in 0..24 {
            assert!(
                hazards_at(11, 11, board_turn, &s).is_empty(),
                "expected no hazards while resolving turn {}",
                board_turn + 1
            );
        }
    }

    #[test]
    fn hazards_appear_at_exact_turn_boundaries() {
        let s = settings(25, 42);

        // Resolving turn 25 (board.turn 24): exactly one shrink = one full
        // edge row or column of an 11x11 board.
        let first = hazards_at(11, 11, 24, &s);
        assert_eq!(first.len(), 11);

        // Turns 25..=49 all have exactly one shrink.
        for board_turn in 24..49 {
            assert_eq!(
                hazards_at(11, 11, board_turn, &s),
                first,
                "hazards should be stable between shrink boundaries (turn {})",
                board_turn + 1
            );
        }

        // Resolving turn 50 (board.turn 49): two shrinks. Two distinct edges
        // overlap in one corner (21 cells); the same edge twice gives 22.
        let second = hazards_at(11, 11, 49, &s);
        assert!(
            second.len() == 21 || second.len() == 22,
            "expected 21 or 22 hazards after two shrinks, got {}",
            second.len()
        );

        // Resolving turn 75: three shrinks.
        let third = hazards_at(11, 11, 74, &s);
        assert!(third.len() > second.len());
    }

    #[test]
    fn hazards_only_grow() {
        let s = settings(25, 7);
        let mut prev: HashSet<Point> = HashSet::new();
        for board_turn in 0..300 {
            let current: HashSet<Point> = hazards_at(11, 11, board_turn, &s).into_iter().collect();
            assert!(
                prev.is_subset(&current),
                "hazards shrank while resolving turn {}",
                board_turn + 1
            );
            prev = current;
        }
    }

    #[test]
    fn hazards_stay_within_board_bounds() {
        let s = settings(5, 99);
        for board_turn in 0..200 {
            for p in hazards_at(7, 7, board_turn, &s) {
                assert!(
                    p.x >= 0 && p.x < 7 && p.y >= 0 && p.y < 7,
                    "hazard {p:?} out of bounds"
                );
            }
        }
    }

    #[test]
    fn hazards_have_no_duplicates() {
        let s = settings(5, 3);
        for board_turn in 0..200 {
            let hazards = hazards_at(11, 11, board_turn, &s);
            let unique: HashSet<Point> = hazards.iter().copied().collect();
            assert_eq!(hazards.len(), unique.len());
        }
    }

    #[test]
    fn deterministic_same_seed_same_sequence() {
        let s = settings(25, 1234);
        for board_turn in 0..200 {
            assert_eq!(
                hazards_at(11, 11, board_turn, &s),
                hazards_at(11, 11, board_turn, &s),
                "same seed must produce identical hazards (including order)"
            );
        }
    }

    /// The live royale hazard stream pin — NEVER regenerated. Exact
    /// hazard lists for seeds 7/42/1234 at the first four resolving turns
    /// (25/50/75/100) on 11x11 with shrink 25, in `populate_hazards`'s
    /// output order (x outer, y inner).
    ///
    /// This is the stored-seed, cross-process contract: a royale game
    /// resumed in-flight (arena#316) recomputes identical hazards from
    /// `(seed, size, turn)`, and any future verifier relies on the same
    /// stream. A red test here means the hazard RNG stream moved — that
    /// is a live-game regression, not a fixture problem.
    ///
    /// Anchors verified against the pre-change code (and against Go's
    /// structure): seed 7 turn 25 is the 11-point `x = 10` column; seed 7
    /// turn 50 is the `x = 0` column followed by the `x = 10` column (22
    /// points); hazard counts run 11/22/33/41 for seed 7 and 11/21/31/41
    /// for seeds 42 and 1234 at turns 25/50/75/100.
    #[test]
    fn royale_hazard_stream_pinned() {
        /// (seed, [(resolving turn, exact hazard list)]) — the hazard list
        /// in `populate_hazards`'s output order.
        type Pin = (u64, &'static [(i32, &'static [(i32, i32)])]);
        let cases: &[Pin] = &[
            (
                7,
                &[
                    (
                        25,
                        &[
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                    (
                        50,
                        &[
                            (0, 0),
                            (0, 1),
                            (0, 2),
                            (0, 3),
                            (0, 4),
                            (0, 5),
                            (0, 6),
                            (0, 7),
                            (0, 8),
                            (0, 9),
                            (0, 10),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                    (
                        75,
                        &[
                            (0, 0),
                            (0, 1),
                            (0, 2),
                            (0, 3),
                            (0, 4),
                            (0, 5),
                            (0, 6),
                            (0, 7),
                            (0, 8),
                            (0, 9),
                            (0, 10),
                            (1, 0),
                            (1, 1),
                            (1, 2),
                            (1, 3),
                            (1, 4),
                            (1, 5),
                            (1, 6),
                            (1, 7),
                            (1, 8),
                            (1, 9),
                            (1, 10),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                    (
                        100,
                        &[
                            (0, 0),
                            (0, 1),
                            (0, 2),
                            (0, 3),
                            (0, 4),
                            (0, 5),
                            (0, 6),
                            (0, 7),
                            (0, 8),
                            (0, 9),
                            (0, 10),
                            (1, 0),
                            (1, 1),
                            (1, 2),
                            (1, 3),
                            (1, 4),
                            (1, 5),
                            (1, 6),
                            (1, 7),
                            (1, 8),
                            (1, 9),
                            (1, 10),
                            (2, 0),
                            (3, 0),
                            (4, 0),
                            (5, 0),
                            (6, 0),
                            (7, 0),
                            (8, 0),
                            (9, 0),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                ],
            ),
            (
                42,
                &[
                    (
                        25,
                        &[
                            (0, 10),
                            (1, 10),
                            (2, 10),
                            (3, 10),
                            (4, 10),
                            (5, 10),
                            (6, 10),
                            (7, 10),
                            (8, 10),
                            (9, 10),
                            (10, 10),
                        ],
                    ),
                    (
                        50,
                        &[
                            (0, 10),
                            (1, 10),
                            (2, 10),
                            (3, 10),
                            (4, 10),
                            (5, 10),
                            (6, 10),
                            (7, 10),
                            (8, 10),
                            (9, 10),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                    (
                        75,
                        &[
                            (0, 10),
                            (1, 10),
                            (2, 10),
                            (3, 10),
                            (4, 10),
                            (5, 10),
                            (6, 10),
                            (7, 10),
                            (8, 10),
                            (9, 0),
                            (9, 1),
                            (9, 2),
                            (9, 3),
                            (9, 4),
                            (9, 5),
                            (9, 6),
                            (9, 7),
                            (9, 8),
                            (9, 9),
                            (9, 10),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                    (
                        100,
                        &[
                            (0, 10),
                            (1, 10),
                            (2, 10),
                            (3, 10),
                            (4, 10),
                            (5, 10),
                            (6, 10),
                            (7, 10),
                            (8, 0),
                            (8, 1),
                            (8, 2),
                            (8, 3),
                            (8, 4),
                            (8, 5),
                            (8, 6),
                            (8, 7),
                            (8, 8),
                            (8, 9),
                            (8, 10),
                            (9, 0),
                            (9, 1),
                            (9, 2),
                            (9, 3),
                            (9, 4),
                            (9, 5),
                            (9, 6),
                            (9, 7),
                            (9, 8),
                            (9, 9),
                            (9, 10),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                ],
            ),
            (
                1234,
                &[
                    (
                        25,
                        &[
                            (0, 0),
                            (0, 1),
                            (0, 2),
                            (0, 3),
                            (0, 4),
                            (0, 5),
                            (0, 6),
                            (0, 7),
                            (0, 8),
                            (0, 9),
                            (0, 10),
                        ],
                    ),
                    (
                        50,
                        &[
                            (0, 0),
                            (0, 1),
                            (0, 2),
                            (0, 3),
                            (0, 4),
                            (0, 5),
                            (0, 6),
                            (0, 7),
                            (0, 8),
                            (0, 9),
                            (0, 10),
                            (1, 0),
                            (2, 0),
                            (3, 0),
                            (4, 0),
                            (5, 0),
                            (6, 0),
                            (7, 0),
                            (8, 0),
                            (9, 0),
                            (10, 0),
                        ],
                    ),
                    (
                        75,
                        &[
                            (0, 0),
                            (0, 1),
                            (0, 2),
                            (0, 3),
                            (0, 4),
                            (0, 5),
                            (0, 6),
                            (0, 7),
                            (0, 8),
                            (0, 9),
                            (0, 10),
                            (1, 0),
                            (2, 0),
                            (3, 0),
                            (4, 0),
                            (5, 0),
                            (6, 0),
                            (7, 0),
                            (8, 0),
                            (9, 0),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                    (
                        100,
                        &[
                            (0, 0),
                            (0, 1),
                            (0, 2),
                            (0, 3),
                            (0, 4),
                            (0, 5),
                            (0, 6),
                            (0, 7),
                            (0, 8),
                            (0, 9),
                            (0, 10),
                            (1, 0),
                            (2, 0),
                            (3, 0),
                            (4, 0),
                            (5, 0),
                            (6, 0),
                            (7, 0),
                            (8, 0),
                            (9, 0),
                            (9, 1),
                            (9, 2),
                            (9, 3),
                            (9, 4),
                            (9, 5),
                            (9, 6),
                            (9, 7),
                            (9, 8),
                            (9, 9),
                            (9, 10),
                            (10, 0),
                            (10, 1),
                            (10, 2),
                            (10, 3),
                            (10, 4),
                            (10, 5),
                            (10, 6),
                            (10, 7),
                            (10, 8),
                            (10, 9),
                            (10, 10),
                        ],
                    ),
                ],
            ),
        ];

        for &(seed, pins) in cases {
            for &(turn, expected) in pins {
                let hazards = hazards_at(11, 11, turn - 1, &settings(25, seed));
                let actual: Vec<(i32, i32)> = hazards.iter().map(|p| (p.x, p.y)).collect();
                assert_eq!(
                    actual.as_slice(),
                    expected,
                    "seed {seed} resolving turn {turn}: the hazard stream moved"
                );
            }
        }
    }

    #[test]
    fn different_seeds_diverge() {
        // Deterministic check: with several shrinks applied these two seeds
        // produce different hazard sets.
        let a = hazards_at(11, 11, 124, &settings(25, 1));
        let b = hazards_at(11, 11, 124, &settings(25, 2));
        assert_ne!(a, b);
    }

    #[test]
    fn hazards_recomputed_not_accumulated() {
        let s = settings(25, 42);
        let mut board = make_board(11, 11, vec![]);
        board.turn = 24;
        let mut rng = seed_rng(&s);
        populate_hazards(&mut rng, &mut board, s.shrink_every_n_turns).unwrap();
        let first = board.hazards.clone();
        let mut rng = seed_rng(&s);
        populate_hazards(&mut rng, &mut board, s.shrink_every_n_turns).unwrap();
        assert_eq!(board.hazards, first, "repeated calls must not accumulate");
    }

    #[test]
    fn board_fully_covered_after_enough_shrinks() {
        // width + height shrinks guarantee one axis is fully collapsed.
        let s = settings(1, 42);
        let mut board = make_board(7, 7, vec![]);
        board.turn = 13; // resolving turn 14 = 14 shrinks >= 7 + 7
        let mut rng = seed_rng(&s);
        populate_hazards(&mut rng, &mut board, s.shrink_every_n_turns).unwrap();
        assert_eq!(board.hazards.len(), 49);
    }

    #[test]
    fn shrink_frequency_below_one_is_error() {
        let mut board = make_board(11, 11, vec![]);
        let mut rng = seed_rng(&settings(0, 42));
        assert_eq!(
            populate_hazards(&mut rng, &mut board, 0),
            Err(RulesError::InvalidShrinkFrequency)
        );
        let mut rng = seed_rng(&settings(-3, 42));
        assert_eq!(
            populate_hazards(&mut rng, &mut board, -3),
            Err(RulesError::InvalidShrinkFrequency)
        );
    }

    #[test]
    fn execute_turn_populates_hazards_and_increments_turn() {
        let std_settings = StandardSettings::default();
        let s = settings(25, 42);
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("one", &[(5, 5), (5, 4), (5, 3)], 100),
                make_snake("two", &[(8, 8), (8, 7), (8, 6)], 100),
            ],
        );
        board.turn = 24;
        let moves = vec![
            SnakeMove {
                id: "one".to_string(),
                direction: Direction::Up,
            },
            SnakeMove {
                id: "two".to_string(),
                direction: Direction::Up,
            },
        ];

        let mut hazard_rng = seed_rng(&s);
        let game_over =
            execute_turn(&mut board, &moves, &std_settings, &s, &mut hazard_rng).unwrap();
        assert!(!game_over);
        assert_eq!(board.turn, 25);
        assert_eq!(board.hazards.len(), 11, "first shrink lands on turn 25");
    }

    /// Hazards present on the board (spawned at the end of a previous turn)
    /// damage a snake whose head ends this turn in one, on top of the normal
    /// 1-health reduction. Hazards are then recomputed for the next turn.
    #[test]
    fn hazard_damage_applies_the_turn_after_spawn() {
        let std_settings = StandardSettings::default(); // hazard damage 14
        let s = settings(25, 42);
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("one", &[(5, 5), (5, 4), (5, 3)], 100),
                make_snake("two", &[(1, 1), (1, 2), (1, 3)], 100),
            ],
        );
        board.turn = 25;
        // Hazard as if spawned at the end of turn 25.
        board.hazards.push(Point::new(5, 6));

        let moves = vec![
            SnakeMove {
                id: "one".to_string(),
                direction: Direction::Up,
            },
            SnakeMove {
                id: "two".to_string(),
                direction: Direction::Down,
            },
        ];
        let mut hazard_rng = seed_rng(&s);
        execute_turn(&mut board, &moves, &std_settings, &s, &mut hazard_rng).unwrap();

        // 1 (starvation) + 14 (hazard) = 15 total damage.
        assert_eq!(board.snakes[0].health, 85);
        // Snake two was not in the hazard.
        assert_eq!(board.snakes[1].health, 99);

        // Hazards were recomputed for turn 26 from the seed (one shrink),
        // replacing the manually placed square.
        assert_eq!(board.turn, 26);
        assert_eq!(board.hazards, hazards_at(11, 11, 25, &s));
        assert_eq!(board.hazards.len(), 11);
    }

    /// Go order of operations: hazard damage is skipped entirely for a
    /// hazard square containing food, then the snake eats and restores to
    /// full health.
    #[test]
    fn eating_food_in_hazard_restores_full_health() {
        let std_settings = StandardSettings::default();
        let s = settings(25, 42);
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("one", &[(5, 5), (5, 4), (5, 3)], 10),
                make_snake("two", &[(1, 1), (1, 2), (1, 3)], 100),
            ],
        );
        board.turn = 25;
        let target = Point::new(5, 6);
        board.hazards.push(target);
        board.food.push(target);

        let moves = vec![
            SnakeMove {
                id: "one".to_string(),
                direction: Direction::Up,
            },
            SnakeMove {
                id: "two".to_string(),
                direction: Direction::Down,
            },
        ];
        let mut hazard_rng = seed_rng(&s);
        execute_turn(&mut board, &moves, &std_settings, &s, &mut hazard_rng).unwrap();

        assert!(!board.snakes[0].eliminated_cause.is_eliminated());
        assert_eq!(board.snakes[0].health, SNAKE_MAX_HEALTH);
        assert_eq!(board.snakes[0].body.len(), 4);
        assert!(!board.food.contains(&target));
    }

    // === Property tests ===

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn prop_hazards_in_bounds_and_unique(
            width in 1..=25i32,
            height in 1..=25i32,
            shrink in 1..=50i32,
            seed in any::<u64>(),
            board_turn in 0..=2000i32,
        ) {
            let s = settings(shrink, seed);
            let hazards = hazards_at(width, height, board_turn, &s);
            let unique: HashSet<Point> = hazards.iter().copied().collect();
            prop_assert_eq!(hazards.len(), unique.len(), "duplicate hazards");
            for p in &hazards {
                prop_assert!(
                    p.x >= 0 && p.x < width && p.y >= 0 && p.y < height,
                    "hazard {:?} out of {}x{} bounds", p, width, height
                );
            }
        }

        #[test]
        fn prop_hazard_count_monotonic_and_growing_sets(
            width in 1..=15i32,
            height in 1..=15i32,
            shrink in 1..=10i32,
            seed in any::<u64>(),
        ) {
            let s = settings(shrink, seed);
            let mut prev: HashSet<Point> = HashSet::new();
            for board_turn in 0..150 {
                let current: HashSet<Point> =
                    hazards_at(width, height, board_turn, &s).into_iter().collect();
                prop_assert!(
                    current.len() >= prev.len(),
                    "hazard count decreased at turn {}", board_turn + 1
                );
                prop_assert!(
                    prev.is_subset(&current),
                    "hazard set shrank at turn {}", board_turn + 1
                );
                prev = current;
            }
        }

        #[test]
        fn prop_no_hazards_before_first_shrink(
            width in 1..=25i32,
            height in 1..=25i32,
            shrink in 2..=50i32,
            seed in any::<u64>(),
        ) {
            let s = settings(shrink, seed);
            for board_turn in 0..(shrink - 1) {
                prop_assert!(hazards_at(width, height, board_turn, &s).is_empty());
            }
        }

        #[test]
        fn prop_not_fully_covered_before_min_dimension_shrinks(
            width in 2..=25i32,
            height in 2..=25i32,
            shrink in 1..=10i32,
            seed in any::<u64>(),
        ) {
            // Fully covering the board requires collapsing one axis, which
            // takes at least min(width, height) shrinks on that axis.
            let s = settings(shrink, seed);
            let max_safe_shrinks = width.min(height) - 1;
            let board_turn = shrink * max_safe_shrinks - 1; // resolves exactly max_safe_shrinks shrinks
            let hazards = hazards_at(width, height, board_turn, &s);
            prop_assert!(
                (hazards.len() as i32) < width * height,
                "board fully covered after only {} shrinks", max_safe_shrinks
            );
        }

        #[test]
        fn prop_fully_covered_after_width_plus_height_shrinks(
            width in 1..=15i32,
            height in 1..=15i32,
            shrink in 1..=5i32,
            seed in any::<u64>(),
        ) {
            let s = settings(shrink, seed);
            let board_turn = shrink * (width + height) - 1;
            let hazards = hazards_at(width, height, board_turn, &s);
            prop_assert_eq!(hazards.len() as i32, width * height);
        }

        #[test]
        fn prop_deterministic(
            width in 1..=25i32,
            height in 1..=25i32,
            shrink in 1..=50i32,
            seed in any::<u64>(),
            board_turn in 0..=2000i32,
        ) {
            let s = settings(shrink, seed);
            prop_assert_eq!(
                hazards_at(width, height, board_turn, &s),
                hazards_at(width, height, board_turn, &s)
            );
        }
    }
}
