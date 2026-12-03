use crate::board::get_unoccupied_points;
use crate::maps::MapRng;
use crate::types::*;

/// Mid-game food spawning.
///
/// Logic:
/// 1. If food count < `minimum_food`: spawn `(minimum_food - count)` food
/// 2. Else if `food_spawn_chance > 0`:
///    Roll: `(100 - rng.gen_range(0..100)) < food_spawn_chance`
///    If true: spawn 1 food
///
/// Spawning uses `get_unoccupied_points(board, false, false)`, shuffled, then
/// takes first N. Note: `food_spawn_chance=100` is 99% per roll (fails when
/// RNG returns 0).
pub fn maybe_spawn_food(rng: &mut dyn MapRng, board: &mut BoardState, settings: &StandardSettings) {
    let current_food = board.food.len() as i32;

    let food_needed = if current_food < settings.minimum_food {
        settings.minimum_food - current_food
    } else if settings.food_spawn_chance > 0
        && (100 - rng.intn(100) as i32) < settings.food_spawn_chance
    {
        1
    } else {
        return;
    };

    let mut unoccupied = get_unoccupied_points(board, false, false);
    crate::maps::shuffle_slice(rng, &mut unoccupied);

    let to_place = (food_needed as usize).min(unoccupied.len());
    for p in unoccupied.into_iter().take(to_place) {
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
}
