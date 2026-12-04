use std::collections::HashSet;

use crate::maps::MapRng;
use crate::types::*;

/// Create a default board with snakes and food, the placement algorithm
/// and initial food chosen from the board shape and snake count (see
/// [`place_snakes_automatically`] and [`place_food_automatically`]).
pub fn create_default_board_state(
    rng: &mut dyn MapRng,
    width: i32,
    height: i32,
    snake_ids: &[String],
) -> Result<BoardState, RulesError> {
    let mut board = BoardState {
        turn: 0,
        width,
        height,
        food: Vec::new(),
        snakes: Vec::new(),
        hazards: Vec::new(),
    };

    place_snakes_automatically(&mut *rng, &mut board, snake_ids)?;
    place_food_automatically(rng, &mut board)?;

    Ok(board)
}

/// Whether the board is square (width == height).
pub fn is_square_board(board: &BoardState) -> bool {
    board.width == board.height
}

/// Mark a snake as eliminated with the given cause, eliminator ID, and turn.
pub fn eliminate_snake(snake: &mut Snake, cause: EliminationCause, by: &str, turn: i32) {
    snake.eliminated_cause = cause;
    snake.eliminated_by = by.to_string();
    snake.eliminated_on_turn = turn;
}

/// Get all board points not currently occupied.
///
/// - `include_possible_moves=false`: 4 squares adjacent to each alive snake head
///   are ALSO considered occupied
/// - `include_hazards=true`: hazard squares are marked occupied
///
/// Food + alive snake body are ALWAYS occupied. An alive snake with an
/// empty body occupies nothing and marks no adjacency (Go's
/// `GetUnoccupiedPoints` marks adjacency only for the first body coord,
/// and its body loop never runs for an empty body).
pub fn get_unoccupied_points(
    board: &BoardState,
    include_possible_moves: bool,
    include_hazards: bool,
) -> Vec<Point> {
    let mut occupied: HashSet<Point> = HashSet::new();

    // All food is occupied
    for f in &board.food {
        occupied.insert(*f);
    }

    // All alive snake bodies are occupied
    for snake in &board.snakes {
        if snake.eliminated_cause.is_eliminated() {
            continue;
        }
        for p in &snake.body {
            occupied.insert(*p);
        }
        // If not including possible moves, adjacent-to-head squares are
        // also occupied. Go's `GetUnoccupiedPoints` marks adjacency only
        // for the first body coord (`i == 0` inside the body loop), so a
        // snake with an empty body contributes nothing — mirror that
        // instead of indexing `body[0]`, which panics on empty bodies.
        if !include_possible_moves && let Some(head) = snake.body.first() {
            occupied.insert(Point::new(head.x, head.y + 1));
            occupied.insert(Point::new(head.x, head.y - 1));
            occupied.insert(Point::new(head.x - 1, head.y));
            occupied.insert(Point::new(head.x + 1, head.y));
        }
    }

    // If including hazards as occupied
    if include_hazards {
        for h in &board.hazards {
            occupied.insert(*h);
        }
    }

    let mut unoccupied = Vec::new();
    // Column-major (x outer, y inner) — Go's `board.go::GetUnoccupiedPoints`
    // enumeration order (DEV-2147 commit (c)). Callers that shuffle the
    // result see the same distribution over a different cell mapping; the
    // prod food RNG is `rand::thread_rng()` (server/src/engine/mod.rs),
    // so no stored stream exists there to break.
    for x in 0..board.width {
        for y in 0..board.height {
            let p = Point::new(x, y);
            if !occupied.contains(&p) {
                unoccupied.push(p);
            }
        }
    }

    unoccupied
}

/// Unoccupied points on even coords (`(x+y) % 2 == 0`).
pub fn get_even_unoccupied_points(board: &BoardState) -> Vec<Point> {
    get_unoccupied_points(board, true, false)
        .into_iter()
        .filter(|p| (p.x + p.y) % 2 == 0)
        .collect()
}

/// Port of Go's `PlaceSnakesAutomatically` (board.go): an if-ladder
/// over the board shape and snake count, whose fallthrough is random
/// placement.
///
/// | Board shape | ≤ 8 snakes | 9–16 snakes | ≥ 17 snakes |
/// |---|---|---|---|
/// | square, width ≥ 11 | fixed | distributed | `TooManySnakes` (from distributed) |
/// | square, 7 ≤ width < 11 | fixed | random | random |
/// | square, width < 7 | random | `TooManySnakes` | `TooManySnakes` |
/// | non-square | random | random | random |
///
/// There is no 16-snake cap at this level — 17 snakes on 7x7 succeed
/// (random placement, capacity 24 ≥ 17); Go's map layer
/// (`MaxPlayers = 16`) and the CLI pre-flight carry that cap.
pub fn place_snakes_automatically(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
    snake_ids: &[String],
) -> Result<(), RulesError> {
    if is_square_board(board) {
        // Go: we don't allow > 8 snakes on very small boards.
        if snake_ids.len() > 8 && board.width < BOARD_SIZE_SMALL {
            return Err(RulesError::TooManySnakes);
        }
        // Go: fixed placement for up to 8 snakes on minimum sized boards.
        if snake_ids.len() <= 8 && board.width >= BOARD_SIZE_SMALL {
            return place_snakes_fixed(&mut *rng, board, snake_ids);
        }
        // Go: distributed placement for > 8 snakes (its own >16 refusal).
        if board.width >= BOARD_SIZE_MEDIUM {
            return place_many_snakes_distributed(&mut *rng, board, snake_ids);
        }
    }
    // Go: last resort for unexpected board sizes — random placement.
    place_snakes_randomly(rng, board, snake_ids)
}

/// Place snakes at fixed spawn positions.
///
/// - `mn=1`, `mdx=(width-1)/2`, `mxx=width-2`; `mdy=(height-1)/2`,
///   `mxy=height-2` (the y axis derives from height, not width)
/// - 4 corner points: `(mn,mn), (mn,mxy), (mxx,mn), (mxx,mxy)`
/// - 4 cardinal points: `(mn,mdy), (mdx,mn), (mdx,mxy), (mxx,mdy)`
/// - Shuffle both lists, coin-flip which comes first
/// - Assign position i to snake i; each snake: body = 3 copies of spawn
///   point, health = 100
/// - More than 8 snakes is [`RulesError::TooManySnakes`], checked before
///   any RNG use — never a silent drop
fn place_snakes_fixed(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
    snake_ids: &[String],
) -> Result<(), RulesError> {
    let mn = 1;
    let mdx = (board.width - 1) / 2;
    let mxx = board.width - 2;
    let mdy = (board.height - 1) / 2;
    let mxy = board.height - 2;

    let mut corner_points = vec![
        Point::new(mn, mn),
        Point::new(mn, mxy),
        Point::new(mxx, mn),
        Point::new(mxx, mxy),
    ];

    let mut cardinal_points = vec![
        Point::new(mn, mdy),
        Point::new(mdx, mn),
        Point::new(mdx, mxy),
        Point::new(mxx, mdy),
    ];

    // Sanity check (Go's `PlaceSnakesFixed`): refuse before any RNG use.
    if snake_ids.len() > corner_points.len() + cardinal_points.len() {
        return Err(RulesError::TooManySnakes);
    }

    crate::maps::shuffle_slice(rng, &mut corner_points);
    crate::maps::shuffle_slice(rng, &mut cardinal_points);

    let start_points = if rng.coin() {
        let mut points = corner_points;
        points.extend(cardinal_points);
        points
    } else {
        let mut points = cardinal_points;
        points.extend(corner_points);
        points
    };

    for (i, id) in snake_ids.iter().enumerate() {
        let pos = start_points[i];
        let body = vec![pos; SNAKE_START_SIZE];
        board.snakes.push(Snake {
            id: id.clone(),
            body,
            health: SNAKE_MAX_HEALTH,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
    }

    Ok(())
}

/// Port of Go's `PlaceManySnakesDistributed` (board.go): places up to
/// [`MAX_SNAKES`] snakes, distributed evenly and randomly across the
/// board's quadrants. Intended for square boards at least
/// [`BOARD_SIZE_MEDIUM`] wide. More than [`MAX_SNAKES`] snakes is an
/// error.
fn place_many_snakes_distributed(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
    snake_ids: &[String],
) -> Result<(), RulesError> {
    if snake_ids.len() > MAX_SNAKES {
        return Err(RulesError::TooManySnakes);
    }

    let quad_h_space = board.width / 2;
    let quad_v_space = board.height / 2;
    let h_offset = quad_h_space / 3;
    let v_offset = quad_v_space / 3;

    // Quad 1: the four inner corners of the bottom-left quadrant's middle
    // band. The other three quads are its mirrors (Go builds each from
    // `quads[0]` the same way).
    let quad1 = [
        Point::new(h_offset, v_offset),
        Point::new(quad_h_space - h_offset, v_offset),
        Point::new(h_offset, quad_v_space - v_offset),
        Point::new(quad_h_space - h_offset, quad_v_space - v_offset),
    ];
    let mirror = |p: Point, x: bool, y: bool| {
        Point::new(
            if x { board.width - p.x - 1 } else { p.x },
            if y { board.height - p.y - 1 } else { p.y },
        )
    };
    let mut quads = [
        RandomPositionBucket::filled(&quad1),
        RandomPositionBucket::filled(&quad1.map(|p| mirror(p, true, false))),
        RandomPositionBucket::filled(&quad1.map(|p| mirror(p, false, true))),
        RandomPositionBucket::filled(&quad1.map(|p| mirror(p, true, true))),
    ];

    // Start in a random quadrant, then rotate: snakes are spread evenly
    // across quads, in a random rotation.
    let mut current_quad = rng.index(quads.len());
    for id in snake_ids {
        // Rotation takes at most ceil(n/4) <= 4 points from any bucket of
        // 4, so a dry bucket is unreachable; the error is the backstop
        // (Go's `Take` returns "no more positions available").
        let pos = quads[current_quad]
            .take(rng)
            .ok_or(RulesError::TooManySnakes)?;
        board.snakes.push(Snake {
            id: id.clone(),
            body: vec![pos; SNAKE_START_SIZE],
            health: SNAKE_MAX_HEALTH,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
        current_quad = (current_quad + 1) % quads.len();
    }
    Ok(())
}

/// Port of Go's `RandomPositionBucket` (board.go): candidate spawn
/// points; `take` removes and returns one chosen uniformly at random.
/// `pub(crate)` so the map layer's quadrant placement (Go's
/// `maps.PlaceSnakesInQuadrants`) can build buckets of any length; the
/// op set and `Option` signature are DEV-2788 pin territory.
pub(crate) struct RandomPositionBucket {
    positions: Vec<Point>,
}

impl RandomPositionBucket {
    pub(crate) fn filled(points: &[Point]) -> Self {
        Self {
            positions: points.to_vec(),
        }
    }

    pub(crate) fn take(&mut self, rng: &mut dyn MapRng) -> Option<Point> {
        if self.positions.is_empty() {
            return None;
        }
        // Go picks `rand.Intn(len)` then removes with the fast
        // swap-with-last method: same RNG consumption, same result.
        let idx = rng.index(self.positions.len());
        let last = self.positions.len() - 1;
        self.positions.swap(idx, last);
        self.positions.pop()
    }
}

/// Port of Go's `PlaceSnakesRandomly` (board.go): place each snake at a
/// uniformly random pick among the even, unoccupied, non-center points,
/// recomputed per snake (a stacked body occupies one cell). Refuses with
/// [`RulesError::NoRoomForSnake`] when no candidate remains — mid-loop,
/// so already-placed snakes stay on the board (callers discard failed
/// boards, like Go). No snake-count cap: Go's `PlaceSnakesRandomly` has
/// none (the 16 cap lives in the map layer / CLI pre-flight).
fn place_snakes_randomly(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
    snake_ids: &[String],
) -> Result<(), RulesError> {
    for id in snake_ids {
        let candidates = remove_center_coord(board, get_even_unoccupied_points(board));
        if candidates.is_empty() {
            return Err(RulesError::NoRoomForSnake);
        }
        // Go picks `rand.Intn(len)`; `intn` is the same op (MinRand ->
        // first, MaxRand -> last), so the Min/Max map fixtures match Go.
        let pos = candidates[rng.intn(candidates.len())];
        board.snakes.push(Snake {
            id: id.clone(),
            body: vec![pos; SNAKE_START_SIZE],
            health: SNAKE_MAX_HEALTH,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
    }
    Ok(())
}

/// Go's `removeCenterCoord`: filter the board's center point
/// `((width-1)/2, (height-1)/2)` out of a point list. A no-op when the
/// center is odd-parity (never in the even candidate set).
fn remove_center_coord(board: &BoardState, points: Vec<Point>) -> Vec<Point> {
    let center = Point::new((board.width - 1) / 2, (board.height - 1) / 2);
    points.into_iter().filter(|p| *p != center).collect()
}

/// Port of Go's `PlaceFoodAutomatically` (board.go): fixed food on square
/// boards at least [`BOARD_SIZE_SMALL`] wide, otherwise random food, one
/// per snake (fewer if the board fills up — never an error).
fn place_food_automatically(
    rng: &mut dyn MapRng,
    board: &mut BoardState,
) -> Result<(), RulesError> {
    if is_square_board(board) && board.width >= BOARD_SIZE_SMALL {
        return place_food_fixed(rng, board);
    }
    place_initial_food_randomly(rng, board, board.snakes.len());
    Ok(())
}

/// Port of Go's `rules.PlaceFoodRandomly` (board.go): up to `n` food,
/// each picked with `Intn` from the unoccupied points recomputed per pick
/// (heads' neighbours count as occupied). Never errors; stops adding once
/// the board is full. Not `food.rs::place_food_randomly`, which ports Go's
/// map-layer `placeFoodRandomly` (shuffle-then-take) and is the prod
/// mid-game stream. The two differ under MaxRand.
fn place_initial_food_randomly(rng: &mut dyn MapRng, board: &mut BoardState, n: usize) {
    for _ in 0..n {
        let unoccupied = get_unoccupied_points(board, false, false);
        if !unoccupied.is_empty() {
            let food = unoccupied[rng.intn(unoccupied.len())];
            board.food.push(food);
        }
    }
}

/// Place initial food using the fixed algorithm.
///
/// Phase 1 — per-snake food (conditional):
/// - `is_small_board = width * height < BOARD_SIZE_MEDIUM^2` (area 121)
/// - If `num_snakes <= 4 || !is_small_board`: place 1 food per snake at a diagonal from head
/// - If `num_snakes > 4 && is_small_board`: skip per-snake food entirely
///
/// Phase 2 — center food (always):
/// - Place food at center if unoccupied
///
/// RNG order-invariance: phase 1 draws one `index` per snake from the
/// fixed `diagonals` array (its content never depends on the unoccupied
/// enumeration), and phase 2's only use of the unoccupied set is a
/// `contains` check for the center — so flipping the enumeration order of
/// `get_unoccupied_points` (commit (c)) changes neither which cells are
/// candidates nor the stream.
/// Go's per-head fixed-food filter — the shared geometry of Go's
/// deprecated `rules.PlaceFoodFixed` (ported as [`place_food_fixed`])
/// and the map layer's `maps.PlaceFoodFixed`: the four diagonals of
/// `head` in Go's order, dropping the centre, blocked points, points
/// not away from the centre, and board corners. The two callers differ
/// only in what "blocked" means — the rules version blocks on food,
/// the maps version on food ∪ hazards ∪ snake bodies.
pub(crate) fn fixed_food_candidates(
    head: Point,
    center: Point,
    width: i32,
    height: i32,
    is_blocked: impl Fn(Point) -> bool,
) -> Vec<Point> {
    let diagonals = [
        Point::new(head.x - 1, head.y - 1),
        Point::new(head.x - 1, head.y + 1),
        Point::new(head.x + 1, head.y - 1),
        Point::new(head.x + 1, head.y + 1),
    ];

    diagonals
        .into_iter()
        .filter(|p| {
            // Not the center
            if *p == center {
                return false;
            }
            // Not blocked (the caller's occupancy rule)
            if is_blocked(*p) {
                return false;
            }
            // "Away from center" on at least one axis (strict ordering)
            let away = (p.x < head.x && head.x < center.x)
                || (center.x < head.x && head.x < p.x)
                || (p.y < head.y && head.y < center.y)
                || (center.y < head.y && head.y < p.y);
            if !away {
                return false;
            }
            // Not a corner of the board
            let is_corner = (p.x == 0 || p.x == width - 1) && (p.y == 0 || p.y == height - 1);
            !is_corner
        })
        .collect()
}

fn place_food_fixed(rng: &mut dyn MapRng, board: &mut BoardState) -> Result<(), RulesError> {
    let num_snakes = board.snakes.len();
    let is_small_board = board.width * board.height < BOARD_SIZE_MEDIUM * BOARD_SIZE_MEDIUM;
    let center = Point::new((board.width - 1) / 2, (board.height - 1) / 2);

    // Phase 1: per-snake food
    if num_snakes <= 4 || !is_small_board {
        // Collect snake heads first to avoid borrow issues (the food
        // pushes below mutate the board the filter reads).
        let snake_heads: Vec<Point> = board.snakes.iter().map(|s| s.head()).collect();

        for head in snake_heads {
            let valid =
                fixed_food_candidates(head, center, board.width, board.height, |p| {
                    board.food.contains(&p)
                });

            if valid.is_empty() {
                return Err(RulesError::NoRoomForFood);
            }

            let chosen = valid[rng.index(valid.len())];
            board.food.push(chosen);
        }
    }

    // Phase 2: center food (always)
    let unoccupied = get_unoccupied_points(board, true, false);
    if unoccupied.contains(&center) {
        board.food.push(center);
    } else {
        return Err(RulesError::NoRoomForFood);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::food::place_food_randomly;
    use crate::test_utils::{make_board, make_snake};
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use std::collections::HashSet;

    #[test]
    fn create_default_board_state_basic() {
        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..4).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();

        assert_eq!(board.width, 11);
        assert_eq!(board.height, 11);
        assert_eq!(board.turn, 0);
        assert_eq!(board.snakes.len(), 4);
        assert!(board.hazards.is_empty());

        for snake in &board.snakes {
            assert_eq!(snake.health, SNAKE_MAX_HEALTH);
            assert_eq!(snake.body.len(), SNAKE_START_SIZE);
            let head = snake.head();
            assert!(snake.body.iter().all(|p| *p == head));
        }

        assert_eq!(board.food.len(), 5); // 4 per-snake + 1 center
        assert!(board.food.contains(&Point::new(5, 5)));
    }

    #[test]
    fn place_snakes_unique_positions() {
        let mut rng = StdRng::seed_from_u64(42);
        for num_snakes in 1..=8 {
            let ids: Vec<String> = (0..num_snakes).map(|i| format!("snake-{i}")).collect();
            let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();

            assert_eq!(board.snakes.len(), num_snakes);
            let positions: HashSet<Point> = board.snakes.iter().map(|s| s.head()).collect();
            assert_eq!(
                positions.len(),
                num_snakes,
                "spawn positions should be unique for {num_snakes} snakes"
            );
        }
    }

    #[test]
    fn place_snakes_at_valid_fixed_positions() {
        let mn = 1;
        let md = 5;
        let mx = 9;

        let valid_positions: HashSet<Point> = [
            Point::new(mn, mn),
            Point::new(mn, mx),
            Point::new(mx, mn),
            Point::new(mx, mx),
            Point::new(mn, md),
            Point::new(md, mn),
            Point::new(md, mx),
            Point::new(mx, md),
        ]
        .into_iter()
        .collect();

        for seed in 0..20 {
            let mut rng = StdRng::seed_from_u64(seed);
            let ids: Vec<String> = (0..8).map(|i| format!("snake-{i}")).collect();
            let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();

            for snake in &board.snakes {
                assert!(
                    valid_positions.contains(&snake.head()),
                    "snake {} at {:?} is not a valid fixed position",
                    snake.id,
                    snake.head()
                );
            }
        }
    }

    #[test]
    fn initial_food_placement() {
        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..2).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();

        assert!(!board.food.is_empty());
        assert_eq!(board.food.len(), 3); // 2 per-snake + center
    }

    #[test]
    fn food_placement_not_at_corners() {
        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..4).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();
        let center = Point::new(5, 5);

        assert!(board.food.contains(&center));
        assert_eq!(board.food.len(), 5);

        let corners = [
            Point::new(0, 0),
            Point::new(0, 10),
            Point::new(10, 0),
            Point::new(10, 10),
        ];
        for corner in &corners {
            assert!(
                !board.food.contains(corner),
                "food should not be placed at corner {corner:?}"
            );
        }
    }

    #[test]
    fn small_board_skips_per_snake_food() {
        // 7x7 = 49, which is < 121 (area threshold)
        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..5).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 7, 7, &ids).unwrap();
        // With >4 snakes on small board, only center food
        assert_eq!(board.food.len(), 1);
        assert!(board.food.contains(&Point::new(3, 3)));
    }

    /// Regression test: 8 snakes on 11x11 should all get unique positions and food.
    #[test]
    fn eight_snakes_unique_positions_and_food() {
        for seed in 0..50 {
            let mut rng = StdRng::seed_from_u64(seed);
            let ids: Vec<String> = (0..8).map(|i| format!("snake-{i}")).collect();
            let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();

            assert_eq!(board.snakes.len(), 8);

            let positions: HashSet<Point> = board.snakes.iter().map(|s| s.head()).collect();
            assert_eq!(
                positions.len(),
                8,
                "seed {seed}: spawn positions should be unique"
            );

            assert_eq!(board.food.len(), 9, "seed {seed}: expected 9 food");
            assert!(
                board.food.contains(&Point::new(5, 5)),
                "seed {seed}: missing center food"
            );
        }
    }

    /// `get_unoccupied_points` skips empty-bodied snakes exactly like
    /// Go's `GetUnoccupiedPoints` (its `for i, p := range snake.Body`
    /// loop never runs for an empty body, so no adjacency is marked
    /// either). The `TestPlaceFood` port depends on this.
    #[test]
    fn unoccupied_points_skip_empty_bodied_snakes() {
        let board = make_board(3, 3, vec![make_snake("empty", &[], 100)]);
        assert_eq!(get_unoccupied_points(&board, false, false).len(), 9);
        assert_eq!(get_unoccupied_points(&board, true, false).len(), 9);
    }

    #[test]
    fn unoccupied_points_empty_board() {
        let board = BoardState {
            turn: 0,
            width: 3,
            height: 3,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        };
        let points = get_unoccupied_points(&board, true, false);
        assert_eq!(points.len(), 9);
    }

    #[test]
    fn unoccupied_points_excludes_food() {
        let board = BoardState {
            turn: 0,
            width: 3,
            height: 3,
            food: vec![Point::new(1, 1)],
            snakes: Vec::new(),
            hazards: Vec::new(),
        };
        let points = get_unoccupied_points(&board, true, false);
        assert_eq!(points.len(), 8);
        assert!(!points.contains(&Point::new(1, 1)));
    }

    #[test]
    fn unoccupied_points_excludes_snake_body() {
        let board = BoardState {
            turn: 0,
            width: 3,
            height: 3,
            food: Vec::new(),
            snakes: vec![make_snake("one", &[(0, 0), (0, 1), (0, 2)], 100)],
            hazards: Vec::new(),
        };
        let points = get_unoccupied_points(&board, true, false);
        assert_eq!(points.len(), 6);
    }

    #[test]
    fn unoccupied_points_excludes_possible_moves() {
        let board = BoardState {
            turn: 0,
            width: 3,
            height: 3,
            food: Vec::new(),
            snakes: vec![make_snake("one", &[(0, 0), (0, 1), (0, 2)], 100)],
            hazards: Vec::new(),
        };
        // include_possible_moves=false excludes squares adjacent to head
        let points = get_unoccupied_points(&board, false, false);
        assert_eq!(points.len(), 5);
    }

    /// Column-major flip proof (DEV-2147 commit (c)): the enumeration
    /// ORDER changed (x outer), the SET must not. `get_unoccupied_points`'
    /// output, as a set, equals an independent hand-rolled row-major
    /// enumeration on several boards: empty; food+snakes+hazards; both
    /// `include_possible_moves` values; non-square.
    #[test]
    fn unoccupied_points_column_major_set_equality() {
        let board = |width: i32, height: i32, food: Vec<Point>, snakes: Vec<Snake>| BoardState {
            turn: 0,
            width,
            height,
            food,
            snakes,
            hazards: vec![Point::new(0, 0), Point::new(2, 1)],
        };
        let snake = |id: &str, body: &[(i32, i32)]| make_snake(id, body, 100);

        let cases = vec![
            board(3, 3, vec![], vec![]),
            board(
                5,
                4,
                vec![Point::new(1, 1), Point::new(3, 2)],
                vec![snake("a", &[(2, 2), (2, 1), (2, 0)])],
            ),
            board(
                7,
                5,
                vec![Point::new(0, 4)],
                vec![
                    snake("a", &[(1, 1), (1, 1), (1, 1)]),
                    snake("b", &[(6, 3), (6, 4), (6, 4)]),
                ],
            ),
        ];

        for b in &cases {
            for include_moves in [true, false] {
                for include_hazards in [true, false] {
                    let actual = get_unoccupied_points(b, include_moves, include_hazards);

                    // Independent row-major enumeration (y outer, x inner).
                    let mut occupied: HashSet<Point> = HashSet::new();
                    for f in &b.food {
                        occupied.insert(*f);
                    }
                    for s in &b.snakes {
                        if s.eliminated_cause.is_eliminated() {
                            continue;
                        }
                        for p in &s.body {
                            occupied.insert(*p);
                        }
                        if !include_moves {
                            let head = s.head();
                            occupied.insert(Point::new(head.x, head.y + 1));
                            occupied.insert(Point::new(head.x, head.y - 1));
                            occupied.insert(Point::new(head.x - 1, head.y));
                            occupied.insert(Point::new(head.x + 1, head.y));
                        }
                    }
                    if include_hazards {
                        for h in &b.hazards {
                            occupied.insert(*h);
                        }
                    }
                    let expected: HashSet<Point> = (0..b.height)
                        .flat_map(|y| (0..b.width).map(move |x| Point::new(x, y)))
                        .filter(|p| !occupied.contains(p))
                        .collect();

                    let actual_set: HashSet<Point> = actual.iter().copied().collect();
                    assert_eq!(
                        actual_set, expected,
                        "board {}x{}, moves {include_moves}, hazards {include_hazards}",
                        b.width, b.height
                    );
                }
            }
        }
    }

    #[test]
    fn even_unoccupied_points() {
        let board = BoardState {
            turn: 0,
            width: 3,
            height: 3,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        };
        let points = get_even_unoccupied_points(&board);
        // Even points where (x+y)%2==0: (0,0),(0,2),(1,1),(2,0),(2,2) = 5
        assert_eq!(points.len(), 5);
        for p in &points {
            assert_eq!((p.x + p.y) % 2, 0, "point {p:?} should have even coords");
        }
    }

    #[test]
    fn square_board_detection() {
        let square = BoardState {
            turn: 0,
            width: 11,
            height: 11,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        };
        assert!(is_square_board(&square));

        let rect = BoardState {
            turn: 0,
            width: 7,
            height: 11,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        };
        assert!(!is_square_board(&rect));
    }

    #[test]
    fn eliminate_snake_sets_fields() {
        let mut snake = make_snake("one", &[(5, 5), (5, 4), (5, 3)], 100);
        eliminate_snake(&mut snake, EliminationCause::OutOfHealth, "other", 5);

        assert_eq!(snake.eliminated_cause, EliminationCause::OutOfHealth);
        assert_eq!(snake.eliminated_by, "other");
        assert_eq!(snake.eliminated_on_turn, 5);
        assert!(snake.eliminated_cause.is_eliminated());
    }

    #[test]
    fn place_food_randomly_basic() {
        let mut rng = StdRng::seed_from_u64(42);
        let mut board = BoardState {
            turn: 0,
            width: 5,
            height: 5,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        };

        place_food_randomly(&mut rng, &mut board, 3);
        assert_eq!(board.food.len(), 3);

        let food_set: HashSet<Point> = board.food.iter().copied().collect();
        assert_eq!(food_set.len(), 3);
        for f in &board.food {
            assert!(f.x >= 0 && f.x < 5 && f.y >= 0 && f.y < 5);
        }
    }

    #[test]
    fn small_board_area_detection() {
        // 7x7 = 49 < 121 -> small board
        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..5).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 7, 7, &ids).unwrap();
        assert_eq!(board.food.len(), 1);

        // 11x11 = 121, NOT small
        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..5).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();
        assert_eq!(board.food.len(), 6);

        // 7x15 = 105 < 121, but it's non-square: random placement and
        // random food (one per snake), not the fixed small-board rule.
        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..5).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 7, 15, &ids).unwrap();
        assert_eq!(board.food.len(), 5);
    }

    #[test]
    fn spawn_position_values() {
        let valid: HashSet<Point> = [
            Point::new(1, 1),
            Point::new(1, 9),
            Point::new(9, 1),
            Point::new(9, 9),
            Point::new(1, 5),
            Point::new(5, 1),
            Point::new(5, 9),
            Point::new(9, 5),
        ]
        .into_iter()
        .collect();

        let mut rng = StdRng::seed_from_u64(42);
        let ids: Vec<String> = (0..8).map(|i| format!("snake-{i}")).collect();
        let board = create_default_board_state(&mut rng, 11, 11, &ids).unwrap();

        for snake in &board.snakes {
            assert!(
                valid.contains(&snake.head()),
                "spawn at {:?} not valid",
                snake.head()
            );
        }
    }

    // --- DEV-2788: 9-16 snakes, Go's distributed placement ---

    /// `place_snakes_fixed` refuses more than 8 snakes instead of silently
    /// dropping them (the pre-DEV-2788 behavior dropped every snake past
    /// 8 with no error).
    #[test]
    fn place_snakes_fixed_refuses_more_than_eight() {
        let ids: Vec<String> = (0..9).map(|i| format!("s{i}")).collect();
        let mut rng = StdRng::seed_from_u64(0);
        let mut board = make_board(11, 11, Vec::new());

        let result = place_snakes_fixed(&mut rng, &mut board, &ids);

        assert_eq!(result, Err(RulesError::TooManySnakes));
        assert!(
            board.snakes.is_empty(),
            "refusal must not leave a partial placement"
        );
    }

    /// Port of Go's `TestPlaceSnakesFixed`, compared by invariant (the RNG
    /// sequences can't match): 8 ids on 11x11 always cover exactly the 8
    /// fixed positions, each once, and every head is on an even square
    /// (`(x+y) % 2 == 0` — true for fixed positions on 7/11/19).
    #[test]
    fn place_snakes_fixed_heads_cover_the_eight_fixed_positions() {
        let expected: HashSet<Point> = [
            Point::new(1, 1),
            Point::new(1, 9),
            Point::new(9, 1),
            Point::new(9, 9),
            Point::new(1, 5),
            Point::new(5, 1),
            Point::new(5, 9),
            Point::new(9, 5),
        ]
        .into_iter()
        .collect();
        let ids: Vec<String> = (0..8).map(|i| format!("s{i}")).collect();

        for seed in 0..20u64 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut board = make_board(11, 11, Vec::new());
            place_snakes_fixed(&mut rng, &mut board, &ids).expect("8 ids place fine on 11x11");

            let heads: HashSet<Point> = board.snakes.iter().map(|s| s.head()).collect();
            assert_eq!(
                heads, expected,
                "seed {seed}: heads must cover the 8 fixed positions exactly"
            );
            for snake in &board.snakes {
                let head = snake.head();
                assert_eq!(
                    (head.x + head.y) % 2,
                    0,
                    "seed {seed}: fixed heads sit on even squares"
                );
            }
        }
    }

    /// Shared placement soundness: every requested snake is on the board,
    /// bodies are start-size, all points in bounds (per axis — the swap
    /// pin for non-square boards), heads distinct.
    fn assert_placement_sound(
        board: &BoardState,
        width: i32,
        height: i32,
        count: usize,
        label: &str,
    ) {
        assert_eq!(board.snakes.len(), count, "{label}: snake count");
        let mut heads: HashSet<Point> = HashSet::new();
        for snake in &board.snakes {
            assert_eq!(snake.body.len(), SNAKE_START_SIZE, "{label}: body size");
            for p in &snake.body {
                assert!(
                    p.x >= 0 && p.x < width && p.y >= 0 && p.y < height,
                    "{label}: point {p:?} out of bounds on {width}x{height}"
                );
            }
            heads.insert(snake.head());
        }
        assert_eq!(heads.len(), count, "{label}: heads must be distinct");
    }

    /// Port of Go's `TestPlaceSnakesDefault` (square rows) plus the
    /// 9-16 rows and every new DEV-2789 shape. The dispatch table,
    /// row by row — `expected` carries *which* variant errors;
    /// `even_heads` resolves the parity trap per row (fixed placement
    /// on 9x9/25x25 puts cardinals like (1,4)/(1,12) — odd squares —
    /// on the board, so parity is asserted only where it holds by
    /// construction: random rows and 7/11/19 fixed rows).
    ///
    /// 9-16 snakes on 7x7 now place (random) — DEV-2788's refusal
    /// flipped into placement, exactly as Go.
    #[test]
    fn place_snakes_automatically_dispatch_table() {
        for (width, height, count, expected, even_heads) in [
            // square, 7 <= width: fixed up to 8.
            (7, 7, 1usize, Ok(()), true),
            (7, 7, 8, Ok(()), true),
            // square, 7 <= width < 11: 9+ snakes fall through to random.
            (7, 7, 9, Ok(()), true),
            (7, 7, 16, Ok(()), true),
            // square, >= 11 wide: fixed <= 8, distributed 9-16.
            (11, 11, 8, Ok(()), true),
            (11, 11, 9, Ok(()), false),
            (11, 11, 16, Ok(()), false),
            (11, 11, 17, Err(RulesError::TooManySnakes), false),
            (19, 19, 8, Ok(()), true),
            (19, 19, 9, Ok(()), false),
            (19, 19, 17, Err(RulesError::TooManySnakes), false),
            // square, width < 7: random (capacity-limited), >8 refused
            // by the ladder's small-board row before capacity.
            (3, 3, 1, Ok(()), true),
            (3, 3, 4, Ok(()), true), // capacity boundary: 4 = 3x3 capacity
            (3, 3, 5, Err(RulesError::NoRoomForSnake), false), // capacity exceeded
            (3, 3, 9, Err(RulesError::TooManySnakes), false), // >8 && width < 7
            (5, 5, 8, Ok(()), true),
            (5, 5, 9, Err(RulesError::TooManySnakes), false), // ladder fires before capacity (12)
            // square, 7 <= width < 11 with 8 snakes: fixed (odd cardinals).
            (9, 9, 8, Ok(()), false),
            // square, width < 11 with 9+: random.
            (9, 9, 12, Ok(()), true),
            // big squares: fixed (odd cardinals) / distributed.
            (25, 25, 8, Ok(()), false),
            (25, 25, 12, Ok(()), false),
            // non-square: always random, no count cap at this level.
            (19, 11, 8, Ok(()), true),
            (11, 19, 12, Ok(()), true),
        ] {
            let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
            for seed in 0..10u64 {
                let label = format!("{width}x{height} {count} snakes seed {seed}");
                let mut rng = StdRng::seed_from_u64(seed);
                let mut board = make_board(width, height, Vec::new());
                let result = place_snakes_automatically(&mut rng, &mut board, &ids);
                assert_eq!(result, expected, "{label}");
                if result.is_ok() {
                    assert_placement_sound(&board, width, height, count, &label);
                    if even_heads {
                        for snake in &board.snakes {
                            let head = snake.head();
                            assert_eq!(
                                (head.x + head.y) % 2,
                                0,
                                "{label}: heads sit on even squares"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The umbrella property: every requested snake is placed, or the
    /// call errors — never a silent drop. A refusal is `TooManySnakes`
    /// or `NoRoomForSnake` (which leaves a partial placement — never
    /// assert the board is empty after it).
    #[test]
    fn every_requested_snake_is_placed_or_the_call_errors() {
        for size in [3, 5, 7, 9, 11, 19] {
            for count in 1..=17usize {
                // 3x3: capacity 4; 5x5: ladder's `>8 && width < 7`
                // refuses 9+ (capacity would be 12); 7x7/9x9: random
                // placement handles 9-17 (capacities 24/40); 11/19:
                // distributed caps at 16.
                let expect_ok = match size {
                    3 => count <= 4,
                    5 => count <= 8,
                    7 | 9 => true,
                    _ => count <= MAX_SNAKES,
                };
                let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
                let mut rng = StdRng::seed_from_u64(0);
                let mut board = make_board(size, size, Vec::new());
                let label = format!("{size}x{size} {count} snakes");
                match place_snakes_automatically(&mut rng, &mut board, &ids) {
                    Ok(()) => {
                        assert!(expect_ok, "{label}: placed but expected refusal");
                        assert_eq!(board.snakes.len(), count, "{label}: dropped snakes");
                    }
                    Err(RulesError::TooManySnakes) | Err(RulesError::NoRoomForSnake) => {
                        assert!(!expect_ok, "{label}: refused but expected placement");
                    }
                    Err(other) => panic!("{label}: unexpected error {other:?}"),
                }
            }
        }
    }

    /// One (size, grid, count, seed) cell of the candidate-grid sweep:
    /// all snakes placed, heads distinct and on Go's spawn grid, stacked
    /// start bodies at full health, and the quadrant rotation keeps
    /// per-quadrant head counts within 1.
    fn assert_distributed_grid(size: i32, grid: &[i32; 4], count: usize, seed: u64) {
        let label = format!("{size}x{size} {count} snakes seed {seed}");
        let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
        let mut rng = StdRng::seed_from_u64(seed);
        let mut board = make_board(size, size, Vec::new());
        place_many_snakes_distributed(&mut rng, &mut board, &ids)
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));

        assert_placement_sound(&board, size, size, count, &label);

        let mut heads: HashSet<Point> = HashSet::new();
        let mut quadrant_counts = [0usize; 4];
        for snake in &board.snakes {
            let head = snake.head();
            assert!(
                grid.contains(&head.x),
                "{label}: head x {} off grid",
                head.x
            );
            assert!(
                grid.contains(&head.y),
                "{label}: head y {} off grid",
                head.y
            );
            assert_eq!(
                snake.body,
                vec![head; SNAKE_START_SIZE],
                "{label}: stacked start body"
            );
            assert_eq!(snake.health, SNAKE_MAX_HEALTH, "{label}: health");
            assert!(
                !snake.eliminated_cause.is_eliminated(),
                "{label}: fresh snakes are not eliminated"
            );
            heads.insert(head);
            let quadrant = usize::from(head.x >= size / 2) + 2 * usize::from(head.y >= size / 2);
            quadrant_counts[quadrant] += 1;
        }
        assert_eq!(heads.len(), count, "{label}: heads must be distinct");
        let spread = quadrant_counts.iter().max().unwrap() - quadrant_counts.iter().min().unwrap();
        assert!(
            spread <= 1,
            "{label}: quadrant rotation broken: {quadrant_counts:?}"
        );
    }

    /// `place_many_snakes_distributed` heads cover Go's candidate grid
    /// (11x11: x,y in {1,4,6,9}; 19x19: {3,6,12,15} — verified by running
    /// Go rules at 87e094e), distinct and balanced across quadrants.
    /// Parity is deliberately NOT asserted: distributed placement mixes
    /// even and odd squares (16 snakes on 11x11 give 8 even + 8 odd
    /// heads).
    #[test]
    fn place_many_snakes_distributed_heads_cover_the_candidate_grid() {
        for (size, grid) in [(11, [1, 4, 6, 9]), (19, [3, 6, 12, 15])] {
            for count in 9..=16usize {
                for seed in 0..25u64 {
                    assert_distributed_grid(size, &grid, count, seed);
                }
            }
        }
    }

    /// More than `MAX_SNAKES` snakes is a refusal, not a placement.
    #[test]
    fn place_many_snakes_distributed_refuses_more_than_sixteen() {
        for size in [11, 19] {
            let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
            let mut rng = StdRng::seed_from_u64(0);
            let mut board = make_board(size, size, Vec::new());
            let result = place_many_snakes_distributed(&mut rng, &mut board, &ids);
            assert_eq!(result, Err(RulesError::TooManySnakes), "{size}x{size}");
            assert!(
                board.snakes.is_empty(),
                "{size}x{size}: refusal must not leave a partial placement"
            );
        }
    }

    /// Port of Go's `TestCreateDefaultBoardState` 16-ids row: 16 snakes on
    /// 11x11/19x19 get 17 food (16 per-snake + 1 center), ids in request
    /// order.
    #[test]
    fn sixteen_snakes_get_per_snake_food_plus_center() {
        for (size, center) in [(11, Point::new(5, 5)), (19, Point::new(9, 9))] {
            let ids: Vec<String> = (0..16).map(|i| format!("s{i}")).collect();
            let mut rng = StdRng::seed_from_u64(42);
            let board = create_default_board_state(&mut rng, size, size, &ids)
                .unwrap_or_else(|error| panic!("{size}x{size}: {error:?}"));

            assert_eq!(board.snakes.len(), 16, "{size}x{size}: snake count");
            for (snake, id) in board.snakes.iter().zip(&ids) {
                assert_eq!(snake.id, *id, "{size}x{size}: ids in request order");
            }
            assert_eq!(board.food.len(), 17, "{size}x{size}: 16 per-snake + center");
            assert!(
                board.food.contains(&center),
                "{size}x{size}: center food missing"
            );
        }
    }

    /// 9-16 snakes on 7x7 place through `create_default_board_state`
    /// (random placement, one food — fixed food, small board, >4 snakes
    /// ⇒ center only; the center is never occupied because random
    /// placement excludes it). DEV-2788 refused these; Go never did.
    ///
    /// Layering pin: 17 snakes on 7x7 ALSO succeeds at the rules level
    /// (random placement has no cap — capacity 24 ≥ 17); Go's
    /// `PlaceSnakesRandomly` has none either. The 16 cap lives in the
    /// maps' `MaxPlayers` checks and the CLI pre-flight — don't "fix"
    /// either side into a divergence.
    #[test]
    fn create_default_board_state_places_nine_plus_snakes_on_7x7() {
        for count in [9usize, 12, 16, 17] {
            let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
            let mut rng = StdRng::seed_from_u64(0);
            let board = create_default_board_state(&mut rng, 7, 7, &ids)
                .unwrap_or_else(|error| panic!("{count} snakes on 7x7: {error:?}"));
            assert_eq!(board.snakes.len(), count, "{count} snakes on 7x7");
            assert_eq!(board.food.len(), 1, "{count} snakes: center-only food");
            assert!(
                board.food.contains(&Point::new(3, 3)),
                "{count} snakes: center food"
            );
        }
    }

    // --- DEV-2789: Go's random-placement tests, ported ---

    /// Port of Go's `TestCreateDefaultBoardState` (board_test.go:72-137),
    /// compared by invariant — outcomes are seed-independent (random
    /// rows place exactly one food per snake unless the board is full;
    /// 7x7/16 is random placement + fixed food — small board ⇒ center
    /// only, and random placement never occupies the center; the (2,2)/
    /// (2,1) rows are random rows whose 1 food survives because the
    /// snake occupies one cell and its adjacency marks don't cover the
    /// whole board). Go's error rows carry junk `ExpectedNumFood`
    /// values (asserts skipped on error) — not ported.
    #[test]
    fn create_default_board_state_matches_go_test() {
        // (width, height, id count, expected food, expected error)
        for (width, height, id_count, expected_food, expected_error) in [
            (1, 1, 1usize, 0, Some(RulesError::NoRoomForSnake)),
            (2, 1, 1, 0, Some(RulesError::NoRoomForSnake)),
            (4, 1, 1, 1, None),
            (2, 2, 1, 1, None),
            (8, 9, 1, 1, None),
            (2, 2, 2, 0, Some(RulesError::NoRoomForSnake)),
            (1, 1, 2, 2, Some(RulesError::NoRoomForSnake)),
            (2, 1, 2, 2, Some(RulesError::NoRoomForSnake)),
            (7, 7, 2, 3, None),
            (7, 7, 4, 5, None),
            (7, 7, 5, 1, None),
            (7, 7, 16, 1, None),
            (11, 11, 16, 17, None),
        ] {
            let ids: Vec<String> = (0..id_count).map(|i| format!("s{i}")).collect();
            let label = format!("{width}x{height} {id_count} snakes");
            let mut rng = StdRng::seed_from_u64(7);
            let result = create_default_board_state(&mut rng, width, height, &ids);

            match (result, expected_error) {
                (Err(err), Some(expected)) => {
                    assert_eq!(err, expected, "{label}: error");
                }
                (Ok(board), None) => {
                    assert_eq!(board.width, width, "{label}: width echoed");
                    assert_eq!(board.height, height, "{label}: height echoed");
                    assert_eq!(board.snakes.len(), id_count, "{label}: snake count");
                    for (snake, id) in board.snakes.iter().zip(&ids) {
                        assert_eq!(snake.id, *id, "{label}: ids in request order");
                    }
                    assert_eq!(board.food.len(), expected_food, "{label}: food count");
                    assert!(board.hazards.is_empty(), "{label}: hazards empty");
                }
                (result, expected) => {
                    panic!("{label}: got {result:?}, expected error {expected:?}");
                }
            }
        }
    }

    /// Port of Go's `TestPlaceSnakesDefault` (board_test.go:139-308),
    /// compared by invariant: Go's pre-assert (the empty board's
    /// unoccupied count equals `width * height`), the exact error per
    /// row, and on success — bodies of 3, all points in bounds on BOTH
    /// axes (the swap pin), heads distinct, and every head on an even
    /// square, unconditionally like Go (safe: every success row here is
    /// random or 7/11/19-fixed placement).
    ///
    /// Capacity note (Go's): random placement on even diagonal points,
    /// excluding the center, accommodates `width*height/2 - 1` snakes —
    /// when the center itself is even-parity, one less than that.
    #[test]
    fn place_snakes_automatically_matches_go_test_place_snakes_default() {
        // (width, height, count, expected error)
        for (width, height, count, expected_error) in [
            (1, 1, 1usize, Some(RulesError::NoRoomForSnake)),
            (1, 1, 2, Some(RulesError::NoRoomForSnake)),
            (2, 1, 2, Some(RulesError::NoRoomForSnake)),
            (1, 2, 2, Some(RulesError::NoRoomForSnake)),
            (10, 5, 24, None),
            (5, 10, 24, None),
            (5, 10, 25, Some(RulesError::NoRoomForSnake)),
            (10, 5, 49, Some(RulesError::NoRoomForSnake)),
            (5, 10, 50, Some(RulesError::NoRoomForSnake)),
            (25, 2, 51, Some(RulesError::NoRoomForSnake)),
            (7, 7, 1, None),
            (7, 7, 8, None),
            (11, 11, 8, None),
            (11, 11, 17, Some(RulesError::TooManySnakes)),
            (19, 19, 8, None),
            (19, 19, 17, Some(RulesError::TooManySnakes)),
        ] {
            let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
            let label = format!("{width}x{height} {count} snakes");
            let mut board = make_board(width, height, Vec::new());

            // Go's pre-assert: the empty board is fully unoccupied.
            assert_eq!(
                get_unoccupied_points(&board, true, false).len(),
                (width * height) as usize,
                "{label}: empty-board unoccupied count"
            );

            let mut rng = StdRng::seed_from_u64(3);
            let result = place_snakes_automatically(&mut rng, &mut board, &ids);
            assert_eq!(
                result.as_ref().err(),
                expected_error.as_ref(),
                "{label}: dispatch result"
            );

            if result.is_ok() {
                assert_placement_sound(&board, width, height, count, &label);
                for snake in &board.snakes {
                    let head = snake.head();
                    assert_eq!(
                        (head.x + head.y) % 2,
                        0,
                        "{label}: heads sit on even squares (Go asserts this too)"
                    );
                }
            }
        }
    }

    /// Port of Go's `TestPlaceFood` (board_test.go:396-494) against
    /// `place_food_automatically`. Random rows use empty-bodied snakes
    /// (Go's `make([]Snake, n)` — health is irrelevant to food); fixed
    /// rows use single-point bodies like Go's. Counts are
    /// seed-independent: random rows place one food per snake unless
    /// unoccupied runs out (the 10x20/305 row stops at 200 cells),
    /// fixed rows place a deterministic count.
    #[test]
    fn place_food_automatically_matches_go_test_place_food() {
        // (width, height, snake bodies, expected food)
        type FoodCase = (i32, i32, Vec<Vec<(i32, i32)>>, usize);
        let cases: Vec<FoodCase> = vec![
            (1, 1, vec![vec![]], 1),
            (1, 2, vec![vec![], vec![]], 2),
            (101, 202, vec![vec![]; 17], 17),
            (10, 20, vec![vec![]; 305], 200),
            (
                7,
                7,
                vec![vec![(5, 1)], vec![(5, 3)], vec![(5, 5)]],
                4, // 3 + center
            ),
            (
                11,
                11,
                vec![
                    vec![(1, 1)],
                    vec![(1, 5)],
                    vec![(1, 9)],
                    vec![(5, 1)],
                    vec![(5, 9)],
                    vec![(9, 1)],
                    vec![(9, 5)],
                    vec![(9, 9)],
                ],
                9, // 8 + center
            ),
            (
                19,
                19,
                vec![
                    vec![(1, 1)],
                    vec![(1, 9)],
                    vec![(1, 17)],
                    vec![(17, 1)],
                    vec![(17, 9)],
                    vec![(17, 17)],
                ],
                7, // 6 + center
            ),
        ];

        for (width, height, bodies, expected_food) in cases {
            let label = format!("{width}x{height} {} snakes", bodies.len());
            let snakes: Vec<Snake> = bodies
                .iter()
                .enumerate()
                .map(|(i, body)| make_snake(&format!("s{i}"), body, 100))
                .collect();
            let mut board = make_board(width, height, snakes);
            assert!(board.food.is_empty(), "{label}: food starts empty");

            let mut rng = StdRng::seed_from_u64(5);
            let result = place_food_automatically(&mut rng, &mut board);
            assert!(result.is_ok(), "{label}: {result:?}");
            assert_eq!(board.food.len(), expected_food, "{label}: food count");
            for f in &board.food {
                assert!(
                    f.x >= 0 && f.x < width && f.y >= 0 && f.y < height,
                    "{label}: food {f:?} out of bounds"
                );
            }
        }
    }

    /// Port of Go's `TestPlaceFoodRandomly` (board_test.go:924) against
    /// `place_initial_food_randomly` (NOT `food.rs::place_food_randomly`,
    /// which ports Go's map-layer shuffle-then-take variant): a 3-wide
    /// 1-tall board whose only snake sits at (1,0) — its body and
    /// adjacency marks cover every cell — so n = 99 food requests place
    /// nothing and never error.
    #[test]
    fn place_initial_food_randomly_never_errors_on_a_full_board() {
        let mut rng = StdRng::seed_from_u64(0);
        let mut board = make_board(3, 1, vec![make_snake("one", &[(1, 0)], 100)]);

        place_initial_food_randomly(&mut rng, &mut board, 99);

        assert!(board.food.is_empty(), "food should never spawn — no room");
    }
}
