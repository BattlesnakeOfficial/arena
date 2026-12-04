//! Ports of Go's map-layer helpers (maps/helpers.go): the shared
//! placement functions of the fixed-layout map families (rivers and
//! islands, DEV-2797/DEV-2798).
//!
//! `maps.PlaceFoodFixed` here is a **different function** from the
//! deprecated `rules.PlaceFoodFixed` that `rules::board::place_food_fixed`
//! ports: the map version (a) treats snake bodies **and hazards** (and
//! food) as occupied for the diagonal candidates, and (b) places centre
//! food only if the centre is free of snakes/hazards/food, never erroring
//! on it. The shared diagonal geometry lives in
//! `rules::board::fixed_food_candidates`; only the occupancy rule and the
//! centre behaviour differ.

use crate::board::RandomPositionBucket;
use crate::board::fixed_food_candidates;
use crate::maps::MapRng;
use crate::types::*;

/// Go's `PlaceSnakesInQuadrants` (maps/helpers.go): place each snake on
/// a point of `quadrants`, rotating through the four quadrants from a
/// random starting quadrant, each point drawn uniformly (swap-remove).
///
/// Errors (Go's `RulesetError` texts, verbatim):
/// - `quadrants.len() != 4` — "invalid start point configuration - not
///   divided into quadrants"
/// - uneven quadrant lengths — "invalid start point configuration -
///   quadrants aren't even"
/// - a dry bucket — "no more positions available", mapped from
///   [`RandomPositionBucket::take`]'s `None` **at this call site**
///   (`take` itself is unchanged so DEV-2788's pins can't move; Go's
///   `Take` returns the same text as its own error).
///
/// Draws: `current = rng.intn(4)` once, then one `take` (the `index`
/// op) per snake, in `snake_ids` order.
pub(crate) fn place_snakes_in_quadrants(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
    snake_ids: &[String],
    quadrants: &[&[Point]],
) -> Result<(), RulesError> {
    if quadrants.len() != 4 {
        return Err(RulesError::Ruleset(
            "invalid start point configuration - not divided into quadrants".into(),
        ));
    }

    // make sure all quadrants have the same number of positions
    for i in 1..4 {
        if quadrants[i].len() != quadrants[0].len() {
            return Err(RulesError::Ruleset(
                "invalid start point configuration - quadrants aren't even".into(),
            ));
        }
    }

    let mut quads: Vec<RandomPositionBucket> = quadrants
        .iter()
        .map(|points| RandomPositionBucket::filled(points))
        .collect();

    // randomly pick a quadrant to start from
    let mut current_quad = rng.intn(quads.len());

    // evenly distribute snakes across quadrants, randomly, by rotating
    // through the quadrants
    for id in snake_ids {
        let p = quads[current_quad]
            .take(rng)
            .ok_or(RulesError::Ruleset("no more positions available".into()))?;
        board.snakes.push(Snake {
            id: id.clone(),
            body: vec![p; SNAKE_START_SIZE],
            health: SNAKE_MAX_HEALTH,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
        current_quad = (current_quad + 1) % quads.len();
    }

    Ok(())
}

/// Go's `maps.PlaceFoodFixed` (maps/helpers.go — NOT the deprecated
/// `rules.PlaceFoodFixed` that `board::place_food_fixed` ports): 1 food
/// per snake at a valid diagonal of its head, then centre food if the
/// centre is free.
///
/// Occupancy for the diagonal candidates is food ∪ hazards ∪ every
/// snake body cell (Go's `editor.IsOccupied(p, true, true, true)`); the
/// pick is `candidates[rng.intn(len)]` (Go's `rand.Intn`); an empty
/// candidate list is [`RulesError::NoRoomForFood`]. The centre is added
/// **only if** unoccupied by food/hazards/snakes — never an error when
/// it is occupied.
///
/// The per-snake phase runs when `board.snakes.len() <= 4` or the board
/// is not small (`width * height < BOARD_SIZE_MEDIUM²`). Go visits the
/// snakes through a Go map (`editor.SnakeBodies()`), so its visit order
/// is randomized every run — this port visits `board.snakes` in order;
/// the resulting food *multiset* is identical (the rivers fixtures
/// compare it as a multiset for exactly this reason).
pub(crate) fn place_food_fixed(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
) -> Result<(), RulesError> {
    let width = board.width;
    let height = board.height;
    let center = Point::new((width - 1) / 2, (height - 1) / 2);
    let is_small_board = width * height < BOARD_SIZE_MEDIUM * BOARD_SIZE_MEDIUM;

    // Up to 4 snakes can be placed such that food is nearby on small
    // boards. Otherwise, we skip this and only try to place food in the
    // center. (Go's heads snapshot can't change here — only food grows.)
    if board.snakes.len() <= 4 || !is_small_board {
        let heads: Vec<Point> = board.snakes.iter().map(|s| s.head()).collect();
        for head in heads {
            let candidates = fixed_food_candidates(head, center, width, height, |p| {
                board.food.contains(&p)
                    || board.hazards.contains(&p)
                    || board.snakes.iter().any(|s| s.body.contains(&p))
            });

            if candidates.is_empty() {
                return Err(RulesError::NoRoomForFood);
            }

            // Select randomly from available locations.
            let placed = candidates[rng.intn(candidates.len())];
            board.food.push(placed);
        }
    }

    // Finally, try to place 1 food in the center of the board for
    // dramatic purposes — only if unoccupied, never an error.
    let center_occupied = board.food.contains(&center)
        || board.hazards.contains(&center)
        || board.snakes.iter().any(|s| s.body.contains(&center));
    if !center_occupied {
        board.food.push(center);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MaxRand, MinRand};
    use crate::test_utils::{make_board, make_snake};

    /// Go's medium start positions (rivers_and_bridges.go) — the
    /// reference quadrant set for the placement tests.
    fn medium_quadrants() -> Vec<&'static [Point]> {
        vec![MEDIUM_QUAD_0, MEDIUM_QUAD_1, MEDIUM_QUAD_2, MEDIUM_QUAD_3]
    }

    static MEDIUM_QUAD_0: &[Point] = &[Point { x: 1, y: 1 }, Point { x: 3, y: 3 }];
    static MEDIUM_QUAD_1: &[Point] = &[Point { x: 9, y: 9 }, Point { x: 7, y: 7 }];
    static MEDIUM_QUAD_2: &[Point] = &[Point { x: 1, y: 9 }, Point { x: 3, y: 9 }];
    static MEDIUM_QUAD_3: &[Point] = &[Point { x: 9, y: 1 }, Point { x: 7, y: 3 }];

    /// Port of Go's `TestPlaceFoodFixed` (maps/helpers_test.go:116) —
    /// **exact under `rules.MaxRand`**. The board: 11x11, four snakes
    /// with single-point bodies, hazards on every cell except the four
    /// expected food points (the snake cells keep their hazards — Go's
    /// `AddHazard` doesn't check occupancy). Each snake has exactly one
    /// legal diagonal — (1,1)→(0,2), (9,1)→(8,0), (4,9)→(3,10),
    /// (6,6)→(7,7); the other diagonals are hazards, corners or the
    /// centre — so Go's randomized `SnakeBodies` visit order can't
    /// change the outcome, and MaxRand's `Intn(1) == 0` picks the
    /// single candidate. Go only asserts `Contains`; length 4 pins the
    /// no-centre-food branch too (the centre (5,5) is a hazard).
    #[test]
    fn place_food_fixed_matches_go_test_place_food_fixed() {
        let mut board = make_board(
            BOARD_SIZE_MEDIUM,
            BOARD_SIZE_MEDIUM,
            vec![
                make_snake("1", &[(1, 1)], 100),
                make_snake("2", &[(9, 1)], 100),
                make_snake("3", &[(4, 9)], 100),
                make_snake("4", &[(6, 6)], 100),
            ],
        );

        // Hazards everywhere except for the expected food placements.
        for x in 0..board.width {
            for y in 0..board.height {
                board.hazards.push(Point::new(x, y));
            }
        }
        let keep = [(0, 2), (8, 0), (3, 10), (7, 7)];
        for &(x, y) in &keep {
            let index = board
                .hazards
                .iter()
                .position(|p| p.x == x && p.y == y)
                .expect("the hazard was just added");
            board.hazards.swap_remove(index);
        }

        let mut rng = MaxRand;
        place_food_fixed(&mut rng, &mut board).expect("Go's test expects no error");

        let mut food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
        food.sort_unstable();
        assert_eq!(food.as_slice(), [(0, 2), (3, 10), (7, 7), (8, 0)]);
    }

    /// Go's `PlaceSnakesInQuadrants` error texts, verbatim, asserted
    /// through Display exactly as Go's `require.EqualError` renders them.
    #[test]
    fn quadrant_placement_error_texts_match_go() {
        let mut rng = MinRand;
        let mut board = make_board(11, 11, vec![]);
        let ids: Vec<String> = vec!["s0".into()];

        // 3 quadrants: not divided into quadrants.
        let three: Vec<&[Point]> = vec![&[], &[], &[]];
        let err = place_snakes_in_quadrants(&mut rng, &mut board, &ids, &three).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid start point configuration - not divided into quadrants"
        );

        // Uneven quadrants.
        let one = [Point::new(1, 1)];
        let uneven: Vec<&[Point]> = vec![&[], &one, &[], &[]];
        let err = place_snakes_in_quadrants(&mut rng, &mut board, &ids, &uneven).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid start point configuration - quadrants aren't even"
        );

        // A dry bucket: 3 snakes into four 0-length quadrants — Go's
        // `Take` error, mapped from `take`'s None at the call site.
        let dry: Vec<&[Point]> = vec![&[], &[], &[], &[]];
        let ids: Vec<String> = (0..3).map(|i| format!("s{i}")).collect();
        let err = place_snakes_in_quadrants(&mut rng, &mut board, &ids, &dry).unwrap_err();
        assert_eq!(err.to_string(), "no more positions available");
    }

    /// Min/Max placement on Go's medium start positions with 8 snakes,
    /// heads observed from Go at 87e094e. Every body is `[h, h, h]`,
    /// health 100 (Go's `SnakeMaxHealth`), in `snake_ids` order.
    #[test]
    fn place_snakes_in_quadrants_min_max_match_go() {
        let ids: Vec<String> = (0..8).map(|i| format!("s{i}")).collect();

        let mut min_board = make_board(11, 11, vec![]);
        place_snakes_in_quadrants(&mut MinRand, &mut min_board, &ids, &medium_quadrants()).unwrap();
        let min_heads: Vec<(i32, i32)> = min_board
            .snakes
            .iter()
            .map(|s| (s.head().x, s.head().y))
            .collect();
        assert_eq!(
            min_heads.as_slice(),
            [
                (1, 1),
                (9, 9),
                (1, 9),
                (9, 1),
                (3, 3),
                (7, 7),
                (3, 9),
                (7, 3),
            ]
        );

        let mut max_board = make_board(11, 11, vec![]);
        place_snakes_in_quadrants(&mut MaxRand, &mut max_board, &ids, &medium_quadrants()).unwrap();
        let max_heads: Vec<(i32, i32)> = max_board
            .snakes
            .iter()
            .map(|s| (s.head().x, s.head().y))
            .collect();
        assert_eq!(
            max_heads.as_slice(),
            [
                (7, 3),
                (3, 3),
                (7, 7),
                (3, 9),
                (9, 1),
                (1, 1),
                (9, 9),
                (1, 9),
            ]
        );

        for board in [&min_board, &max_board] {
            assert_eq!(board.snakes.len(), 8);
            for (snake, id) in board.snakes.iter().zip(&ids) {
                assert_eq!(snake.id, *id);
                assert_eq!(snake.body, vec![snake.head(); SNAKE_START_SIZE]);
                assert_eq!(snake.health, SNAKE_MAX_HEALTH);
            }
        }
    }

    /// The map version blocks diagonal candidates on hazards and snake
    /// bodies, not just food. Head (4,5)'s four diagonals are (3,4),
    /// (3,6), (5,4), (5,6) — none is the centre (5,5), a corner, or
    /// non-away. Hazards on three of them and a second snake's body on
    /// the fourth leave the candidate list empty here (`NoRoomForFood`),
    /// while the rules version's food-only occupancy (the control —
    /// `board::place_food_fixed`'s rule since the extraction) still
    /// counts (3,4) as a candidate and would accept the board.
    #[test]
    fn place_food_fixed_treats_hazards_and_bodies_as_occupied() {
        let mut board = make_board(
            11,
            11,
            vec![make_snake("s0", &[(4, 5), (4, 5), (4, 5)], 100)],
        );
        for p in [(3, 6), (5, 4), (5, 6)] {
            board.hazards.push(Point::new(p.0, p.1));
        }
        // (3,4) is a body cell of a second snake — body occupancy.
        board
            .snakes
            .push(make_snake("s1", &[(3, 4), (3, 4), (3, 4)], 100));

        // Control: the rules version's food-only rule accepts (3,4).
        let control = make_board(
            11,
            11,
            vec![make_snake("s0", &[(4, 5), (4, 5), (4, 5)], 100)],
        );
        let control_candidates =
            crate::board::fixed_food_candidates(Point::new(4, 5), Point::new(5, 5), 11, 11, |p| {
                control.food.contains(&p)
            });
        assert!(
            control_candidates.contains(&Point::new(3, 4)),
            "control: the rules version's food-only rule accepts (3,4)"
        );

        let mut rng = MinRand;
        let err = place_food_fixed(&mut rng, &mut board).unwrap_err();
        assert_eq!(err, RulesError::NoRoomForFood);
    }

    /// The centre is skipped (no error) when occupied, and appended last
    /// when free.
    #[test]
    fn place_food_fixed_skips_occupied_center_without_error() {
        // Centre occupied by a hazard: no centre food, Ok — and the
        // per-snake food still lands (head (1,1) → away diagonal).
        let mut board = make_board(
            11,
            11,
            vec![make_snake("s0", &[(1, 1), (1, 1), (1, 1)], 100)],
        );
        board.hazards.push(Point::new(5, 5));
        let mut rng = MinRand;
        place_food_fixed(&mut rng, &mut board).expect("an occupied centre is never an error");
        assert!(!board.food.contains(&Point::new(5, 5)));
        assert_eq!(board.food.len(), 1, "the per-snake food still lands");

        // Free centre: appended last.
        let mut board = make_board(
            11,
            11,
            vec![make_snake("s0", &[(1, 1), (1, 1), (1, 1)], 100)],
        );
        let mut rng = MinRand;
        place_food_fixed(&mut rng, &mut board).unwrap();
        assert_eq!(board.food.last(), Some(&Point::new(5, 5)));
    }

    /// Go visits `SnakeBodies` through a Go map (random order); this
    /// port visits `board.snakes` in order. The multiset is what must
    /// survive: for the medium 8-snake board under both Min and Max
    /// placement, food computed over the snakes in order, reversed, and
    /// rotated by 3 is the same multiset.
    #[test]
    fn place_food_fixed_order_independent_under_min_max() {
        let ids: Vec<String> = (0..8).map(|i| format!("s{i}")).collect();

        let food_multiset = |board: &mut BoardState| {
            let mut rng = MinRand;
            place_food_fixed(&mut rng, board).unwrap();
            let mut food: Vec<(i32, i32)> = board.food.iter().map(|p| (p.x, p.y)).collect();
            food.sort_unstable();
            food
        };

        for rng_place in [
            &mut MinRand as &mut dyn MapRng,
            &mut MaxRand as &mut dyn MapRng,
        ] {
            let mut placed = make_board(11, 11, vec![]);
            place_snakes_in_quadrants(rng_place, &mut placed, &ids, &medium_quadrants()).unwrap();

            let mut in_order = placed.clone();
            let expected = food_multiset(&mut in_order);

            let mut reversed = placed.clone();
            reversed.snakes.reverse();
            assert_eq!(food_multiset(&mut reversed), expected, "reversed order");

            let mut rotated = placed.clone();
            rotated.snakes.rotate_left(3);
            assert_eq!(food_multiset(&mut rotated), expected, "rotated by 3");
        }
    }
}
