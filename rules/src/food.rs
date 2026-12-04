use crate::board::get_unoccupied_points;
use crate::maps::MapRng;
use crate::types::*;

/// Mid-game food spawning: Go's `checkFoodNeedingPlacement` +
/// `placeFoodRandomlyAtPositions` (maps/standard.go) composed.
/// Logic:
/// 1. If food count < `minimum_food`: spawn `(minimum_food - count)` food
/// 2. Else if `food_spawn_chance > 0`:
///    Roll: `(100 - rng.intn(100)) < food_spawn_chance`
///    If true: spawn 1 food
///
/// Spawning uses `get_unoccupied_points(board, false, false)`, shuffled, then
/// takes first N. Note: `food_spawn_chance=100` is 99% per roll (fails when
/// RNG returns 0).
///
/// Split so map hooks can reuse the halves (Go's rivers/islands food hook):
/// [`food_needed`] decides, [`place_food_randomly_at_positions`] places. The
/// composition keeps the exact RNG stream of the pre-split function — the
/// pinned tests police that.
pub fn maybe_spawn_food(rng: &mut dyn MapRng, board: &mut BoardState, settings: &StandardSettings) {
    let needed = food_needed(rng, board, settings);
    if needed > 0 {
        let positions = get_unoccupied_points(board, false, false);
        place_food_randomly_at_positions(rng, board, needed, positions);
    }
}

/// Go's `checkFoodNeedingPlacement` (maps/standard.go): how many food to
/// spawn this turn. Below `minimum_food` → the shortfall (no RNG draw);
/// else, when chance > 0, one roll `(100 - rng.intn(100)) < food_spawn_chance`
/// → 1; else 0. Formula unchanged — never "fix" it: the roll is effectively
/// chance−1 (chance 15 → 14%, chance 100 → 99%), and Go's maps use the same
/// shape, so the quirk is Go parity in both directions.
pub fn food_needed(rng: &mut dyn MapRng, board: &BoardState, settings: &StandardSettings) -> usize {
    let current_food = board.food.len() as i32;

    if current_food < settings.minimum_food {
        return (settings.minimum_food - current_food) as usize;
    }
    if settings.food_spawn_chance > 0 && (100 - rng.intn(100) as i32) < settings.food_spawn_chance {
        return 1;
    }
    0
}

/// Go's `placeFoodRandomlyAtPositions` (maps/standard.go): shuffle
/// `positions` with [`crate::maps::shuffle_slice`] (the same op, on the same
/// `&mut dyn MapRng`, the pre-split function used — never
/// `SliceRandom::shuffle`, whose draws bypass the `MapRng` op set), then
/// place the first `min(n, positions.len())` as food. Must stay the
/// shuffle-then-take version, never a call into [`place_food_randomly`]
/// (which recomputes occupancy per pick — Go's *other* food algorithm; the
/// two disagree under MaxRand, where `maxRand.Shuffle` rotates left by one).
pub fn place_food_randomly_at_positions(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
    n: usize,
    positions: Vec<Point>,
) {
    let mut positions = positions;
    crate::maps::shuffle_slice(rng, &mut positions);

    let to_place = n.min(positions.len());
    for p in positions.into_iter().take(to_place) {
        board.food.push(p);
    }
}

/// Place N food at random unoccupied positions, re-checking occupancy after each.
pub fn place_food_randomly(rng: &mut dyn MapRng, board: &mut BoardState, n: usize) {
    for _ in 0..n {
        let mut unoccupied = get_unoccupied_points(board, false, false);
        if unoccupied.is_empty() {
            return;
        }
        crate::maps::shuffle_slice(rng, &mut unoccupied);
        board.food.push(unoccupied[0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{make_board, make_snake};
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    /// A `MapRng` that counts draws — proves the "no RNG draw" branches
    /// (Go's shortfall arm and `foodSpawnChance > 0 &&` guard) instead of
    /// inferring them.
    struct CountingRand<R> {
        inner: R,
        draws: usize,
    }

    impl<R: MapRng> MapRng for CountingRand<R> {
        fn intn(&mut self, n: usize) -> usize {
            self.draws += 1;
            self.inner.intn(n)
        }
        fn range(&mut self, min: i32, max: i32) -> i32 {
            self.draws += 1;
            self.inner.range(min, max)
        }
        fn shuffle(&mut self, n: usize, swap: &mut dyn FnMut(usize, usize)) {
            self.draws += 1;
            self.inner.shuffle(n, swap)
        }
        fn coin(&mut self) -> bool {
            self.draws += 1;
            self.inner.coin()
        }
        fn index(&mut self, n: usize) -> usize {
            self.draws += 1;
            self.inner.index(n)
        }
    }

    #[test]
    fn spawn_food_minimum() {
        let settings = StandardSettings {
            minimum_food: 3,
            food_spawn_chance: 0,
            ..StandardSettings::default()
        };

        let mut rng = StdRng::seed_from_u64(42);
        let mut board = make_board(11, 11, vec![]);

        // No food -- should spawn up to minimum
        maybe_spawn_food(&mut rng, &mut board, &settings);
        assert_eq!(board.food.len(), 3);

        // Already at minimum -- no spawn (chance is 0)
        maybe_spawn_food(&mut rng, &mut board, &settings);
        assert_eq!(board.food.len(), 3);
    }

    #[test]
    fn spawn_food_zero_chance() {
        let settings = StandardSettings {
            food_spawn_chance: 0,
            minimum_food: 0,
            ..StandardSettings::default()
        };

        let mut rng = StdRng::seed_from_u64(42);
        let mut board = make_board(11, 11, vec![]);

        for _ in 0..100 {
            maybe_spawn_food(&mut rng, &mut board, &settings);
        }
        assert_eq!(board.food.len(), 0);
    }

    /// `food_spawn_chance=100` is 99% per roll (fails when RNG returns 0).
    /// Over 100 iterations, expect >= 95 spawns.
    #[test]
    fn spawn_food_hundred_chance() {
        let settings = StandardSettings {
            food_spawn_chance: 100,
            minimum_food: 0,
            ..StandardSettings::default()
        };

        let mut rng = StdRng::seed_from_u64(42);
        let mut board = make_board(100, 100, vec![]);

        for _ in 0..100 {
            maybe_spawn_food(&mut rng, &mut board, &settings);
        }
        assert!(
            board.food.len() >= 95,
            "expected >= 95 food spawns, got {}",
            board.food.len()
        );
    }

    /// The food-spawn shuffle stream pin (row-major at this commit) —
    /// NEVER hand-edited. One `maybe_spawn_food` call on 11x11 with two
    /// fixed-position snakes (corners-first order, 3-segment bodies) and
    /// `minimum_food: 3, chance: 0` pins the minimum-food branch's exact
    /// positions: which cells the shuffled `get_unoccupied_points`
    /// enumeration landed on, snake bodies and adjacency excluded.
    /// DEV-2147's commit (c) re-captures this for the column-major flip
    /// (the only sanctioned regeneration); anything else turning it red
    /// means the food stream moved.
    #[test]
    fn food_spawn_positions_pinned() {
        let settings = StandardSettings {
            minimum_food: 3,
            food_spawn_chance: 0,
            ..StandardSettings::default()
        };

        let mut rng = StdRng::seed_from_u64(42);
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("a", &[(1, 1), (1, 1), (1, 1)], 100),
                make_snake("b", &[(1, 9), (1, 9), (1, 9)], 100),
            ],
        );

        maybe_spawn_food(&mut rng, &mut board, &settings);

        let actual: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(
            actual.as_slice(),
            [(2, 10), (10, 10), (8, 6)],
            "the food spawn stream moved"
        );
    }

    /// The food chance-roll stream pin (row-major at this commit) — the
    /// roll + shuffle interleaving. `chance: 100` fires on every draw but
    /// `gen_range(0..100) == 0`, so a 25x25 empty board's 30 calls spawn
    /// 1 food almost every call, each at the shuffled unoccupied cell the
    /// stream picks after the roll. The exact sequence pins both the roll
    /// consumption and the shuffle's per-call position.
    #[test]
    fn food_chance_roll_pinned() {
        let settings = StandardSettings {
            food_spawn_chance: 100,
            minimum_food: 0,
            ..StandardSettings::default()
        };

        let mut rng = StdRng::seed_from_u64(42);
        let mut board = make_board(25, 25, vec![]);

        for _ in 0..30 {
            maybe_spawn_food(&mut rng, &mut board, &settings);
        }

        let actual: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(
            actual.as_slice(),
            [
                (10, 14),
                (7, 16),
                (1, 18),
                (8, 1),
                (20, 19),
                (22, 7),
                (13, 14),
                (12, 21),
                (9, 2),
                (20, 4),
                (18, 0),
                (20, 23),
                (13, 24),
                (22, 22),
                (8, 10),
                (6, 14),
                (12, 18),
                (12, 6),
                (8, 6),
                (5, 6),
                (17, 21),
                (1, 5),
                (18, 16),
                (8, 16),
                (1, 9),
                (15, 9),
                (2, 7),
                (7, 17),
                (19, 21),
                (2, 12),
            ],
            "the food chance-roll stream moved"
        );
    }

    #[test]
    fn spawn_food_half_chance() {
        let settings = StandardSettings {
            food_spawn_chance: 50,
            minimum_food: 0,
            ..StandardSettings::default()
        };

        let mut rng = StdRng::seed_from_u64(42);
        let mut board = make_board(100, 100, vec![]);

        for _ in 0..1000 {
            maybe_spawn_food(&mut rng, &mut board, &settings);
        }

        let food_count = board.food.len();
        assert!(
            (350..=650).contains(&food_count),
            "expected ~490 food spawns from 1000 iterations, got {food_count}"
        );
    }

    /// The split is stream-neutral: over 50 seeds × three boards × four
    /// settings, `maybe_spawn_food` leaves the board AND the RNG in exactly
    /// the state the two halves produce (`food_needed`, then — only when
    /// needed — `place_food_randomly_at_positions` over
    /// `get_unoccupied_points(b, false, false)`). The RNG state is compared
    /// by drawing one more u64 from each side: any different op, sampling
    /// width or extra draw moves the stream and fails here.
    #[test]
    fn maybe_spawn_food_is_food_needed_then_place_at_unoccupied() {
        use crate::board::get_unoccupied_points;
        use rand::RngCore;

        let boards = || {
            vec![
                make_board(11, 11, vec![]),
                make_board(
                    11,
                    11,
                    vec![make_snake("a", &[(1, 1), (1, 1), (1, 1)], 100)],
                ),
                make_board(
                    11,
                    11,
                    vec![
                        make_snake("a", &[(1, 1), (1, 1), (1, 1)], 100),
                        make_snake("b", &[(9, 9), (9, 9), (9, 9)], 42),
                    ],
                ),
            ]
        };
        let settings = [
            StandardSettings::default(),
            StandardSettings {
                minimum_food: 3,
                food_spawn_chance: 0,
                ..StandardSettings::default()
            },
            StandardSettings {
                minimum_food: 0,
                food_spawn_chance: 15,
                ..StandardSettings::default()
            },
            StandardSettings {
                minimum_food: 0,
                food_spawn_chance: 100,
                ..StandardSettings::default()
            },
        ];

        for k in 0..50u64 {
            for board in boards() {
                for settings in &settings {
                    let mut whole_board = board.clone();
                    let mut whole_rng = StdRng::seed_from_u64(k);
                    maybe_spawn_food(&mut whole_rng, &mut whole_board, settings);

                    let mut half_board = board.clone();
                    let mut half_rng = StdRng::seed_from_u64(k);
                    let needed = food_needed(&mut half_rng, &half_board, settings);
                    if needed > 0 {
                        let positions = get_unoccupied_points(&half_board, false, false);
                        place_food_randomly_at_positions(
                            &mut half_rng,
                            &mut half_board,
                            needed,
                            positions,
                        );
                    }

                    assert_eq!(whole_board, half_board, "seed {k}: the boards diverged");
                    assert_eq!(
                        whole_rng.next_u64(),
                        half_rng.next_u64(),
                        "seed {k}: the RNG streams diverged — the split moved a draw, op or width"
                    );
                }
            }
        }
    }

    /// Go's `checkFoodNeedingPlacement` (maps/standard.go), exact at the
    /// Go-observed corners: below minimum → the shortfall with no RNG
    /// draw; at minimum with chance 15 → MinRand rolls 0 (`100 - 0 < 15`
    /// false → 0) and MaxRand rolls 99 (`100 - 99 < 15` true → 1); chance
    /// 0 → 0 with no draw (Go's `foodSpawnChance > 0 &&` guard).
    #[test]
    fn food_needed_matches_go() {
        use crate::maps::{MaxRand, MinRand};

        // Below minimum: the shortfall, no draw.
        let mut board = make_board(11, 11, vec![]);
        board.food = vec![Point::new(1, 1)];
        let settings = StandardSettings {
            minimum_food: 4,
            food_spawn_chance: 15,
            ..StandardSettings::default()
        };
        let mut rng = CountingRand {
            inner: MinRand,
            draws: 0,
        };
        assert_eq!(food_needed(&mut rng, &board, &settings), 3);
        assert_eq!(rng.draws, 0, "the shortfall branch draws nothing");

        // At minimum with chance 15: MinRand → 0, MaxRand → 1.
        let settings = StandardSettings {
            minimum_food: 1,
            food_spawn_chance: 15,
            ..StandardSettings::default()
        };
        let mut min = CountingRand {
            inner: MinRand,
            draws: 0,
        };
        assert_eq!(food_needed(&mut min, &board, &settings), 0);
        assert_eq!(min.draws, 1, "the chance branch rolls exactly once");
        let mut max = CountingRand {
            inner: MaxRand,
            draws: 0,
        };
        assert_eq!(food_needed(&mut max, &board, &settings), 1);
        assert_eq!(max.draws, 1, "the chance branch rolls exactly once");

        // Chance 0: never a draw (Go's guard).
        let settings = StandardSettings {
            minimum_food: 0,
            food_spawn_chance: 0,
            ..StandardSettings::default()
        };
        let mut rng = CountingRand {
            inner: MinRand,
            draws: 0,
        };
        assert_eq!(food_needed(&mut rng, &board, &settings), 0);
        assert_eq!(rng.draws, 0, "chance 0 never rolls");
    }
}
