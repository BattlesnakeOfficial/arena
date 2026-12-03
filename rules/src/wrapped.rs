//! Wrapped movement rules: a head leaving one edge reappears on the
//! opposite edge; elimination is otherwise standard.
//!
//! Ported from the canonical Go implementation
//! (`BattlesnakeOfficial/rules`, `wrapped.go` at `87e094e`): the wrapped
//! ruleset is the standard pipeline with the movement stage swapped for
//! `StageMovementWrapBoundaries`, which moves every snake standardly and
//! then wraps only the HEAD of each non-eliminated snake back onto the
//! board. Body segments are never wrapped — they are always in-bounds by
//! construction (each is a former head position, and the wrap runs after
//! every move, before any subsequent elimination) — so the standard
//! out-of-bounds elimination stage stays in the pipeline but is
//! unreachable in wrapped games, exactly like Go.
//!
//! `wrapped_constrictor` composes this movement with constrictor's
//! no-food/always-grow stages (Go `wrappedConstrictorRulesetStages`,
//! declared in `constrictor.go`: the constrictor stage list with the
//! movement stage swapped for `StageMovementWrapBoundaries`).
//!
//! [`execute_turn`] and [`execute_turn_constrictor`] mirror the stage
//! order for rules-level parity tests. Production behavior is decided by
//! engine-core's `apply_turn` movement dispatch, post-elimination match,
//! and `spawn_food` arms (`engine-core/src/game.rs`): any stage added or
//! reordered here must land in both files in the same commit.

use crate::constrictor;
use crate::standard;
use crate::types::*;

/// Go `wrap(value, min, max)`: below min → max, above max → min, else
/// value. Total, including the `min == max` (1x1 board) case.
///
/// Kept private like Go's; tested via the same-file `mod tests`.
fn wrap(value: i32, min: i32, max: i32) -> i32 {
    if value < min {
        max
    } else if value > max {
        min
    } else {
        value
    }
}

/// Go `MoveSnakesWrapped` (`StageMovementWrapBoundaries`): standard
/// movement, then wrap the head of every non-eliminated snake back onto
/// the board. Faithful port of Go's post-move head wrap — only the head
/// is wrapped; body segments are always in-bounds by construction (see
/// module docs).
///
/// Go indexes `Body[0]` directly; we guard with `first_mut()` because
/// `standard::move_snakes` skips its zero-length validation when `moves`
/// is empty, and this crate never panics (Go would).
pub fn move_snakes_wrapped(board: &mut BoardState, moves: &[SnakeMove]) -> Result<(), RulesError> {
    standard::move_snakes(board, moves)?;

    for snake in &mut board.snakes {
        if snake.eliminated_cause.is_eliminated() {
            continue;
        }
        if let Some(head) = snake.body.first_mut() {
            head.x = wrap(head.x, 0, board.width - 1);
            head.y = wrap(head.y, 0, board.height - 1);
        }
    }
    Ok(())
}

/// Execute one turn of the `wrapped` pipeline (Go `wrappedRulesetStages`).
/// Returns `true` on the early exit (game already over before the turn).
///
///   1. `standard::is_game_over`
///   2. [`move_snakes_wrapped`]
///   3. `standard::reduce_snake_health`
///   4. `standard::damage_hazards`
///   5. `standard::feed_snakes`
///   6. `standard::eliminate_snakes`
///   7. `board.turn += 1`
///
/// Food spawning stays the caller's job, like `standard::execute_turn`.
pub fn execute_turn(
    board: &mut BoardState,
    moves: &[SnakeMove],
    settings: &StandardSettings,
) -> Result<bool, RulesError> {
    if standard::is_game_over(board) {
        return Ok(true);
    }
    move_snakes_wrapped(board, moves)?;
    standard::reduce_snake_health(board);
    standard::damage_hazards(board, settings);
    standard::feed_snakes(board);
    standard::eliminate_snakes(board)?;
    board.turn += 1;
    Ok(false)
}

/// Execute one turn of the `wrapped_constrictor` pipeline (Go
/// `wrappedConstrictorRulesetStages`): the wrapped movement stage plus
/// constrictor's post-elimination no-food/always-grow stages. Callers must
/// NOT spawn food, as with `constrictor::execute_turn`.
pub fn execute_turn_constrictor(
    board: &mut BoardState,
    moves: &[SnakeMove],
    settings: &StandardSettings,
) -> Result<bool, RulesError> {
    if standard::is_game_over(board) {
        return Ok(true);
    }
    move_snakes_wrapped(board, moves)?;
    standard::reduce_snake_health(board);
    standard::damage_hazards(board, settings);
    standard::feed_snakes(board);
    standard::eliminate_snakes(board)?;
    constrictor::remove_food(board);
    constrictor::grow_snakes(board)?;
    board.turn += 1;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{make_board, make_snake};
    use proptest::collection::vec as prop_vec;
    use proptest::prelude::*;

    fn moves(entries: &[(&str, Direction)]) -> Vec<SnakeMove> {
        entries
            .iter()
            .map(|(id, direction)| SnakeMove {
                id: id.to_string(),
                direction: *direction,
            })
            .collect()
    }

    /// Go `TestLeft`: four single-segment corner snakes, all moving Left.
    #[test]
    fn go_case_test_left() {
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("bottomLeft", &[(0, 0)], 10),
                make_snake("bottomRight", &[(10, 0)], 10),
                make_snake("topLeft", &[(0, 10)], 10),
                make_snake("topRight", &[(10, 10)], 10),
            ],
        );
        let all_left = moves(&[
            ("bottomLeft", Direction::Left),
            ("bottomRight", Direction::Left),
            ("topLeft", Direction::Left),
            ("topRight", Direction::Left),
        ]);

        let game_over = execute_turn(&mut board, &all_left, &StandardSettings::default()).unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);
        let expected = [
            ("bottomLeft", &[(10, 0)][..]),
            ("bottomRight", &[(9, 0)][..]),
            ("topLeft", &[(10, 10)][..]),
            ("topRight", &[(9, 10)][..]),
        ];
        for (id, body) in expected {
            let snake = board.snakes.iter().find(|s| s.id == id).unwrap();
            assert_eq!(
                snake.body,
                body.iter()
                    .map(|(x, y)| Point::new(*x, *y))
                    .collect::<Vec<_>>(),
                "{id}"
            );
            assert_eq!(
                snake.eliminated_cause,
                EliminationCause::NotEliminated,
                "{id}"
            );
            // Go's expected `Health: 10` is filler it never asserts; the
            // real post-starvation value is 9 (Key semantics: health
            // filler values).
            assert_eq!(snake.health, 9, "{id}");
        }
    }

    /// Go `TestRight`: same board, all moving Right.
    #[test]
    fn go_case_test_right() {
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("bottomLeft", &[(0, 0)], 10),
                make_snake("bottomRight", &[(10, 0)], 10),
                make_snake("topLeft", &[(0, 10)], 10),
                make_snake("topRight", &[(10, 10)], 10),
            ],
        );
        let all_right = moves(&[
            ("bottomLeft", Direction::Right),
            ("bottomRight", Direction::Right),
            ("topLeft", Direction::Right),
            ("topRight", Direction::Right),
        ]);

        let game_over = execute_turn(&mut board, &all_right, &StandardSettings::default()).unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);
        let expected = [
            ("bottomLeft", &[(1, 0)][..]),
            ("bottomRight", &[(0, 0)][..]),
            ("topLeft", &[(1, 10)][..]),
            ("topRight", &[(0, 10)][..]),
        ];
        for (id, body) in expected {
            let snake = board.snakes.iter().find(|s| s.id == id).unwrap();
            assert_eq!(
                snake.body,
                body.iter()
                    .map(|(x, y)| Point::new(*x, *y))
                    .collect::<Vec<_>>(),
                "{id}"
            );
            assert_eq!(
                snake.eliminated_cause,
                EliminationCause::NotEliminated,
                "{id}"
            );
            // Real post-starvation value (Go's `Health: 10` is unasserted filler).
            assert_eq!(snake.health, 9, "{id}");
        }
    }

    /// Go `TestUp`: same board, all moving Up.
    #[test]
    fn go_case_test_up() {
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("bottomLeft", &[(0, 0)], 10),
                make_snake("bottomRight", &[(10, 0)], 10),
                make_snake("topLeft", &[(0, 10)], 10),
                make_snake("topRight", &[(10, 10)], 10),
            ],
        );
        let all_up = moves(&[
            ("bottomLeft", Direction::Up),
            ("bottomRight", Direction::Up),
            ("topLeft", Direction::Up),
            ("topRight", Direction::Up),
        ]);

        let game_over = execute_turn(&mut board, &all_up, &StandardSettings::default()).unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);
        let expected = [
            ("bottomLeft", &[(0, 1)][..]),
            ("bottomRight", &[(10, 1)][..]),
            ("topLeft", &[(0, 0)][..]),
            ("topRight", &[(10, 0)][..]),
        ];
        for (id, body) in expected {
            let snake = board.snakes.iter().find(|s| s.id == id).unwrap();
            assert_eq!(
                snake.body,
                body.iter()
                    .map(|(x, y)| Point::new(*x, *y))
                    .collect::<Vec<_>>(),
                "{id}"
            );
            assert_eq!(
                snake.eliminated_cause,
                EliminationCause::NotEliminated,
                "{id}"
            );
            // Real post-starvation value (Go's `Health: 10` is unasserted filler).
            assert_eq!(snake.health, 9, "{id}");
        }
    }

    /// Go `TestDown`: same board, all moving Down.
    #[test]
    fn go_case_test_down() {
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("bottomLeft", &[(0, 0)], 10),
                make_snake("bottomRight", &[(10, 0)], 10),
                make_snake("topLeft", &[(0, 10)], 10),
                make_snake("topRight", &[(10, 10)], 10),
            ],
        );
        let all_down = moves(&[
            ("bottomLeft", Direction::Down),
            ("bottomRight", Direction::Down),
            ("topLeft", Direction::Down),
            ("topRight", Direction::Down),
        ]);

        let game_over = execute_turn(&mut board, &all_down, &StandardSettings::default()).unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);
        let expected = [
            ("bottomLeft", &[(0, 10)][..]),
            ("bottomRight", &[(10, 10)][..]),
            ("topLeft", &[(0, 9)][..]),
            ("topRight", &[(10, 9)][..]),
        ];
        for (id, body) in expected {
            let snake = board.snakes.iter().find(|s| s.id == id).unwrap();
            assert_eq!(
                snake.body,
                body.iter()
                    .map(|(x, y)| Point::new(*x, *y))
                    .collect::<Vec<_>>(),
                "{id}"
            );
            assert_eq!(
                snake.eliminated_cause,
                EliminationCause::NotEliminated,
                "{id}"
            );
            // Real post-starvation value (Go's `Health: 10` is unasserted filler).
            assert_eq!(snake.health, 9, "{id}");
        }
    }

    /// Go `TestEdgeCrossingCollision`: `left` moves off the left edge onto
    /// `rightEdge`'s post-move body — wrap happens BEFORE elimination.
    /// Body/cause/by/turn only: Go's expected `Health: 0` is unasserted
    /// filler (the Rust collision path leaves health at 9).
    #[test]
    fn go_case_edge_crossing_collision() {
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("left", &[(0, 5)], 10),
                make_snake(
                    "rightEdge",
                    &[(10, 1), (10, 2), (10, 3), (10, 4), (10, 5), (10, 6)],
                    10,
                ),
            ],
        );

        let game_over = execute_turn(
            &mut board,
            &moves(&[("left", Direction::Left), ("rightEdge", Direction::Down)]),
            &StandardSettings::default(),
        )
        .unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);

        let left = board.snakes.iter().find(|s| s.id == "left").unwrap();
        assert_eq!(left.body, vec![Point::new(10, 5)]);
        assert_eq!(left.eliminated_cause, EliminationCause::Collision);
        assert_eq!(left.eliminated_by, "rightEdge");
        assert_eq!(left.eliminated_on_turn, 1);

        let right_edge = board.snakes.iter().find(|s| s.id == "rightEdge").unwrap();
        assert_eq!(
            right_edge.body,
            vec![
                Point::new(10, 0),
                Point::new(10, 1),
                Point::new(10, 2),
                Point::new(10, 3),
                Point::new(10, 4),
                Point::new(10, 5),
            ]
        );
        assert_eq!(right_edge.eliminated_cause, EliminationCause::NotEliminated);
    }

    /// Go `TestEdgeCrossingEating`: `left` wraps onto food at the far edge
    /// and eats across the edge — wrap happens BEFORE feeding. Go asserts
    /// health here, so do we.
    #[test]
    fn go_case_edge_crossing_eating() {
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("left", &[(0, 5), (1, 5)], 10),
                make_snake("other", &[(5, 5)], 10),
            ],
        );
        board.food = vec![Point::new(10, 5)];

        let game_over = execute_turn(
            &mut board,
            &moves(&[("left", Direction::Left), ("other", Direction::Left)]),
            &StandardSettings::default(),
        )
        .unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);

        let left = board.snakes.iter().find(|s| s.id == "left").unwrap();
        assert_eq!(
            left.body,
            vec![Point::new(10, 5), Point::new(0, 5), Point::new(0, 5)]
        );
        assert_eq!(left.health, 100);
        assert_eq!(left.eliminated_cause, EliminationCause::NotEliminated);

        let other = board.snakes.iter().find(|s| s.id == "other").unwrap();
        assert_eq!(other.body, vec![Point::new(4, 5)]);
        assert_eq!(other.health, 9);

        assert!(board.food.is_empty(), "the wrapped-onto food is eaten");
    }

    /// Go `TestWrap`, verbatim: the `wrap` helper's boundary behavior,
    /// including the `min == max` (1x1 board) case.
    #[test]
    fn wrap_unit() {
        // no wrap
        assert_eq!(wrap(0, 0, 0), 0);
        assert_eq!(wrap(0, 1, 0), 0);
        assert_eq!(wrap(0, 0, 1), 0);
        assert_eq!(wrap(1, 0, 1), 1);
        // wrap to min
        assert_eq!(wrap(2, 0, 1), 0);
        // wrap to max
        assert_eq!(wrap(-1, 0, 1), 1);
    }

    /// Go `wrappedCaseMoveAndWrap` (via `TestWrappedCreateNextBoardState`):
    /// off-board moves wrap; an eliminated snake's empty body with a move
    /// is neither moved nor wrapped (no zero-length error — the move stage
    /// skips eliminated snakes before its validation).
    #[test]
    fn go_case_move_and_wrap() {
        let mut three = make_snake("three", &[], 100);
        three.eliminated_cause = EliminationCause::SelfCollision;
        let mut board = make_board(
            10,
            10,
            vec![
                make_snake("one", &[(0, 0), (1, 0)], 100),
                make_snake("two", &[(3, 4), (3, 3)], 100),
                three,
            ],
        );

        let game_over = execute_turn(
            &mut board,
            &moves(&[
                ("one", Direction::Left),
                ("two", Direction::Up),
                ("three", Direction::Left),
            ]),
            &StandardSettings::default(),
        )
        .unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);

        let one = board.snakes.iter().find(|s| s.id == "one").unwrap();
        assert_eq!(one.body, vec![Point::new(9, 0), Point::new(0, 0)]);
        assert_eq!(one.health, 99);
        assert_eq!(one.eliminated_cause, EliminationCause::NotEliminated);

        let two = board.snakes.iter().find(|s| s.id == "two").unwrap();
        assert_eq!(two.body, vec![Point::new(3, 5), Point::new(3, 4)]);
        assert_eq!(two.health, 99);
        assert_eq!(two.eliminated_cause, EliminationCause::NotEliminated);

        let three = board.snakes.iter().find(|s| s.id == "three").unwrap();
        assert_eq!(three.body, Vec::<Point>::new());
        assert_eq!(three.eliminated_cause, EliminationCause::SelfCollision);
        assert_eq!(three.health, 100, "eliminated snake's health untouched");
    }

    /// Go `standardCaseErrNoMoveFound` through the wrapped pipeline: a
    /// missing move is an error before anything wraps.
    #[test]
    fn go_case_missing_move_is_error() {
        let mut board = make_board(
            10,
            10,
            vec![
                make_snake("one", &[(1, 1), (1, 2)], 100),
                make_snake("two", &[(3, 4), (3, 3)], 100),
            ],
        );
        board.food = vec![Point::new(0, 0), Point::new(1, 0)];

        let result = execute_turn(
            &mut board,
            &moves(&[("one", Direction::Up)]),
            &StandardSettings::default(),
        );
        assert_eq!(result, Err(RulesError::NoMoveFound("two".to_string())));
    }

    /// Go `standardCaseErrZeroLengthSnake` through the wrapped pipeline.
    #[test]
    fn go_case_zero_length_snake_is_error() {
        let mut board = make_board(
            10,
            10,
            vec![
                make_snake("one", &[(1, 1), (1, 2)], 100),
                make_snake("two", &[], 100),
            ],
        );

        let result = execute_turn(
            &mut board,
            &moves(&[("one", Direction::Up), ("two", Direction::Down)]),
            &StandardSettings::default(),
        );
        assert_eq!(result, Err(RulesError::ZeroLengthSnake("two".to_string())));
    }

    /// Go `standardCaseMoveEatAndGrow` through the wrapped pipeline.
    #[test]
    fn go_case_move_eat_and_grow() {
        let mut three = make_snake("three", &[], 100);
        three.eliminated_cause = EliminationCause::OutOfBounds;
        let mut board = make_board(
            10,
            10,
            vec![
                make_snake("one", &[(1, 1), (1, 2)], 100),
                make_snake("two", &[(3, 4), (3, 3)], 100),
                three,
            ],
        );
        board.food = vec![Point::new(0, 0), Point::new(1, 0)];

        let game_over = execute_turn(
            &mut board,
            &moves(&[
                ("one", Direction::Down),
                ("two", Direction::Up),
                ("three", Direction::Left),
            ]),
            &StandardSettings::default(),
        )
        .unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);

        let one = board.snakes.iter().find(|s| s.id == "one").unwrap();
        assert_eq!(
            one.body,
            vec![Point::new(1, 0), Point::new(1, 1), Point::new(1, 1)]
        );
        assert_eq!(one.health, 100);
        assert_eq!(one.eliminated_cause, EliminationCause::NotEliminated);

        let two = board.snakes.iter().find(|s| s.id == "two").unwrap();
        assert_eq!(two.body, vec![Point::new(3, 5), Point::new(3, 4)]);
        assert_eq!(two.health, 99);

        assert_eq!(board.food, vec![Point::new(0, 0)]);

        let three = board.snakes.iter().find(|s| s.id == "three").unwrap();
        assert_eq!(three.body, Vec::<Point>::new());
        assert_eq!(three.eliminated_cause, EliminationCause::OutOfBounds);
    }

    /// Go `standardMoveAndCollideMAD` through the wrapped pipeline (NOT
    /// constrictor's variant): both snakes swap heads and die by mutual
    /// body collision, with no growth (no constrictor stages).
    #[test]
    fn go_case_move_and_collide_mutual_elimination() {
        let mut board = make_board(
            10,
            10,
            vec![
                make_snake("one", &[(1, 1), (2, 1)], 99),
                make_snake("two", &[(1, 2), (2, 2)], 99),
            ],
        );

        let game_over = execute_turn(
            &mut board,
            &moves(&[("one", Direction::Up), ("two", Direction::Down)]),
            &StandardSettings::default(),
        )
        .unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);

        let one = board.snakes.iter().find(|s| s.id == "one").unwrap();
        assert_eq!(one.body, vec![Point::new(1, 2), Point::new(1, 1)]);
        assert_eq!(one.health, 98);
        assert_eq!(one.eliminated_cause, EliminationCause::Collision);
        assert_eq!(one.eliminated_by, "two");
        assert_eq!(one.eliminated_on_turn, 1);

        let two = board.snakes.iter().find(|s| s.id == "two").unwrap();
        assert_eq!(two.body, vec![Point::new(1, 1), Point::new(1, 2)]);
        assert_eq!(two.health, 98);
        assert_eq!(two.eliminated_cause, EliminationCause::Collision);
        assert_eq!(two.eliminated_by, "one");
        assert_eq!(two.eliminated_on_turn, 1);
    }

    /// One compact `wrapped_constrictor` turn: `one` wraps onto the far
    /// edge's food, feeds (pushing a tail copy and resetting health), then
    /// `grow_snakes` sees the stacked tail and declines to grow again.
    /// `two` stays clear and grows normally.
    #[test]
    fn execute_turn_constrictor_integration() {
        let mut board = make_board(
            11,
            11,
            vec![
                make_snake("one", &[(0, 5), (1, 5)], 50),
                make_snake("two", &[(5, 7), (6, 7)], 50),
            ],
        );
        board.food = vec![Point::new(10, 5)];

        let game_over = execute_turn_constrictor(
            &mut board,
            &moves(&[("one", Direction::Left), ("two", Direction::Right)]),
            &StandardSettings::default(),
        )
        .unwrap();

        assert!(!game_over);
        assert_eq!(board.turn, 1);
        assert!(board.food.is_empty(), "remove_food clears the board");

        let one = board.snakes.iter().find(|s| s.id == "one").unwrap();
        assert_eq!(
            one.body,
            vec![Point::new(10, 5), Point::new(0, 5), Point::new(0, 5)]
        );
        assert_eq!(
            one.body.len(),
            3,
            "grew exactly once this turn (via feed; grow_snakes skipped the stacked tail)"
        );
        assert_eq!(one.health, SNAKE_MAX_HEALTH);
        assert_eq!(one.eliminated_cause, EliminationCause::NotEliminated);

        let two = board.snakes.iter().find(|s| s.id == "two").unwrap();
        assert_eq!(
            two.body,
            vec![Point::new(6, 7), Point::new(5, 7), Point::new(5, 7)]
        );
        assert_eq!(two.health, SNAKE_MAX_HEALTH);
    }

    /// Deterministic edge sweep: for each of the four directions from each
    /// of the four edge midpoints of an 11x11 board, `move_snakes_wrapped`
    /// puts the head exactly where the wrap rule says — the opposite edge
    /// coordinate when the move leaves the board, the normal neighbor
    /// otherwise.
    #[test]
    fn move_snakes_wrapped_puts_edge_moves_on_the_opposite_edge() {
        // (start, direction, expected head) — the four wrapping moves and
        // the twelve in-bounds neighbors, hardcoded so this pins the rule
        // rather than restating it.
        let cases = [
            ((0, 5), Direction::Up, (0, 6)),
            ((0, 5), Direction::Down, (0, 4)),
            ((0, 5), Direction::Left, (10, 5)),
            ((0, 5), Direction::Right, (1, 5)),
            ((10, 5), Direction::Up, (10, 6)),
            ((10, 5), Direction::Down, (10, 4)),
            ((10, 5), Direction::Left, (9, 5)),
            ((10, 5), Direction::Right, (0, 5)),
            ((5, 0), Direction::Up, (5, 1)),
            ((5, 0), Direction::Down, (5, 10)),
            ((5, 0), Direction::Left, (4, 0)),
            ((5, 0), Direction::Right, (6, 0)),
            ((5, 10), Direction::Up, (5, 0)),
            ((5, 10), Direction::Down, (5, 9)),
            ((5, 10), Direction::Left, (4, 10)),
            ((5, 10), Direction::Right, (6, 10)),
        ];
        for ((x, y), direction, (ex, ey)) in cases {
            let mut board = make_board(11, 11, vec![make_snake("s", &[(x, y)], 100)]);
            move_snakes_wrapped(&mut board, &moves(&[("s", direction)]))
                .expect("single valid move");
            let snake = &board.snakes[0];
            assert_eq!(
                snake.body,
                vec![Point::new(ex, ey)],
                "head ({x},{y}) moving {direction}"
            );
        }
    }

    // === Property tests ===

    fn arb_point(width: i32, height: i32) -> impl Strategy<Value = Point> {
        (0..width, 0..height).prop_map(|(x, y)| Point::new(x, y))
    }

    /// Random-walk snake body that stays in bounds; when the walk is
    /// blocked it duplicates the current position, organically producing
    /// stacked segments. Modeled on `constrictor.rs`'s strategy.
    fn arb_snake(id: String, width: i32, height: i32) -> impl Strategy<Value = Snake> {
        (arb_point(width, height), 2..=6usize, 1..=100i32).prop_flat_map(
            move |(head, body_len, health)| {
                let id = id.clone();
                prop_vec(0..5u8, body_len - 1).prop_map(move |directions| {
                    let mut body = Vec::with_capacity(body_len);
                    body.push(head);

                    let deltas = [(0, 1), (0, -1), (-1, 0), (1, 0)];

                    let mut current = head;
                    for dir_start in &directions {
                        if *dir_start == 4 {
                            // Explicit stacked segment.
                            body.push(current);
                            continue;
                        }
                        let mut placed = false;
                        for offset in 0..4u8 {
                            let idx = ((*dir_start + offset) % 4) as usize;
                            let (dx, dy) = deltas[idx];
                            let nx = current.x + dx;
                            let ny = current.y + dy;
                            if nx >= 0 && nx < width && ny >= 0 && ny < height {
                                let next = Point::new(nx, ny);
                                body.push(next);
                                current = next;
                                placed = true;
                                break;
                            }
                        }
                        if !placed {
                            body.push(current);
                        }
                    }

                    Snake {
                        id: id.clone(),
                        body,
                        health,
                        eliminated_cause: EliminationCause::NotEliminated,
                        eliminated_by: String::new(),
                        eliminated_on_turn: 0,
                    }
                })
            },
        )
    }

    fn arb_direction() -> impl Strategy<Value = Direction> {
        prop::sample::select(
            &[
                Direction::Up,
                Direction::Down,
                Direction::Left,
                Direction::Right,
            ][..],
        )
    }

    /// A board with 2-4 alive snakes (so `execute_turn` never early-exits),
    /// some food, no hazards -- plus one move per snake.
    fn arb_board_and_moves() -> impl Strategy<Value = (BoardState, Vec<SnakeMove>)> {
        (5..=11i32, 5..=11i32, 2..=4usize).prop_flat_map(|(width, height, snake_count)| {
            let snakes: Vec<_> = (0..snake_count)
                .map(|i| arb_snake(format!("snake-{i}"), width, height))
                .collect();
            let dirs = prop_vec(arb_direction(), snake_count);
            let food = prop_vec(arb_point(width, height), 0..=5);

            (snakes, dirs, food).prop_map(move |(snakes, dirs, food)| {
                let moves = snakes
                    .iter()
                    .zip(dirs)
                    .map(|(s, direction)| SnakeMove {
                        id: s.id.clone(),
                        direction,
                    })
                    .collect();
                let board = BoardState {
                    turn: 0,
                    width,
                    height,
                    food,
                    snakes,
                    hazards: vec![],
                };
                (board, moves)
            })
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// After a wrapped turn, every non-eliminated snake's head is back
        /// on the board, and the turn incremented by exactly 1. The
        /// property deliberately stops at head bounds + turn increment:
        /// collision/elimination outcomes depend on two-phase elimination
        /// ordering and flake on otherwise-valid boards.
        #[test]
        fn prop_wrapped_heads_stay_in_bounds(
            (ref board, ref moves) in arb_board_and_moves(),
        ) {
            let mut board = board.clone();
            let old_turn = board.turn;
            execute_turn(&mut board, moves, &StandardSettings::default()).unwrap();
            for snake in &board.snakes {
                if snake.eliminated_cause.is_eliminated() {
                    continue;
                }
                let head = snake.head();
                prop_assert!(head.x >= 0 && head.x < board.width, "snake {} head {:?}", snake.id, head);
                prop_assert!(head.y >= 0 && head.y < board.height, "snake {} head {:?}", snake.id, head);
            }
            prop_assert_eq!(board.turn, old_turn + 1);
        }
    }
}
