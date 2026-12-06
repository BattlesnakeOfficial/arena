//! Go's `ArcadeMazeMap` (maps/arcade_maze.go at rules `87e094e`) —
//! `arcade_maze`: a fixed 19x21 maze, up to 6 players, with fixed
//! snake starts and food spawn points. It was the most-played
//! non-core map on Play (2022 challenges, leagues and tournaments).
//!
//! The map uses none of the hazards.go/helpers.go/`StandardMap`
//! machinery: its setup is its own fixed placement (four shuffled
//! corner starts plus two always-appended centre starts) and its
//! post hook is its own food algorithm — one food per turn from a
//! fixed twelve-point candidate list behind its own chance test
//! (`Intn(100) > chance`, neither the standard map's nor the
//! engine's formula). It does not call `Meta().Validate`; its
//! `SetupBoard` refusals are its own (a non-19x21 board; more than
//! 6 snakes), the size text carrying Go's capital X.
//!
//! # Hazard damage
//!
//! Hazards are deadly at hazard damage ≥ 100 — how Play ran it; the
//! CLI's `--hazardDamagePerTurn` default is 14, so walls hurt but
//! don't kill (Go CLI parity — users pass 100 for the classic game).

use crate::maps::{
    BoardSizes, GameMap, MapMeta, MapSettings, TAG_FOOD_PLACEMENT, TAG_HAZARD_PLACEMENT,
    TAG_SNAKE_PLACEMENT, shuffle_slice,
};
use crate::types::{BoardState, EliminationCause, Point, RulesError, SNAKE_MAX_HEALTH, Snake};

const WIDTH: i32 = 19;
const HEIGHT: i32 = 21;

/// Go's `ArcadeMazeHazards`, drawn. Row 0 is y = 20. Scanning rows
/// top-down and columns left-to-right yields Go's list order exactly
/// (Go's list is ordered y descending, then x ascending; 187 points).
/// Any byte other than `#`/`.` is a programming error — the unit test
/// asserts the alphabet, so the scan needn't handle it.
const ARCADE_MAZE_LAYOUT: [&str; 21] = [
    "#.###############.#",
    "#........#........#",
    "#.##.###.#.###.##.#",
    "#.................#",
    "#.##.#.#####.#.##.#",
    "#....#...#...#....#",
    "#..#.###.#.###.#..#",
    "#..#.#.......#.#..#",
    "####.#.#.#.#.#.####",
    ".......#...#.......",
    "####.#.#.#.#.#.####",
    "#..#.#.......#.#..#",
    "#..#.#.#####.#.#..#",
    "#........#........#",
    "#.##.###.#.###.##.#",
    "#..#...........#..#",
    "##.#.#.#####.#.#.##",
    "#....#...#...#....#",
    "#.######.#.######.#",
    "#.................#",
    "#.###############.#",
];

/// Go's `snakePositions`: the first four are shuffled with
/// `GetRand(0)`; (9,9) and (9,13) are always 5th and 6th.
const SNAKE_STARTS: [Point; 6] = [
    Point { x: 4, y: 7 },
    Point { x: 14, y: 7 },
    Point { x: 4, y: 17 },
    Point { x: 14, y: 17 },
    Point { x: 9, y: 9 },
    Point { x: 9, y: 13 },
];

/// Go's `PostUpdateBoard` `foodPositions`, in Go's order (MinRand
/// takes it in list order, `MaxRand` rotates by one, `Seeded` shuffles).
const FOOD_POSITIONS: [Point; 12] = [
    Point { x: 1, y: 1 },
    Point { x: 3, y: 11 },
    Point { x: 4, y: 7 },
    Point { x: 4, y: 17 },
    Point { x: 9, y: 1 },
    Point { x: 9, y: 5 },
    Point { x: 9, y: 11 },
    Point { x: 9, y: 17 },
    Point { x: 14, y: 7 },
    Point { x: 14, y: 17 },
    Point { x: 15, y: 11 },
    Point { x: 17, y: 1 },
];

/// Go's centre food, placed at setup when `minimum_food > 0`.
const CENTER_FOOD: Point = Point { x: 9, y: 11 };

/// Go's exported `ArcadeMazeHazards`, in Go's order: the layout
/// scanned top-down, left-to-right.
pub fn arcade_maze_hazards() -> Vec<Point> {
    let mut hazards = Vec::new();
    for (row, line) in ARCADE_MAZE_LAYOUT.iter().enumerate() {
        let y = HEIGHT - 1 - row as i32;
        for (x, c) in line.bytes().enumerate() {
            if c == b'#' {
                hazards.push(Point { x: x as i32, y });
            }
        }
    }
    hazards
}

/// Go's `PostUpdateBoard` `foodPositions` — the post hook's candidate
/// list, in Go's order. `pub` because the fixture-event test and the
/// CLI tests compare against it.
pub fn arcade_maze_food_positions() -> &'static [Point] {
    &FOOD_POSITIONS
}

/// Go's `ArcadeMazeMap` — `arcade_maze`.
pub struct ArcadeMazeMap;

impl GameMap for ArcadeMazeMap {
    fn id(&self) -> &'static str {
        "arcade_maze"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Arcade Maze",
            author: "Battlesnake",
            description: "Generic arcade maze map with deadly hazard walls.",
            version: 1,
            min_players: 1,
            max_players: 6,
            board_sizes: BoardSizes::Fixed(&[(19, 21)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`, in Go's order: the size refusal (Go calls
    /// `rand := settings.GetRand(0)` first, but `rand_for` has no side
    /// effects, so checking the size first is the same observable
    /// behavior), the four-corner shuffle with that rand, the
    /// always-appended 5th/6th starts, the `ErrorTooManySnakes` cap,
    /// bodies of three stacked head copies at full health, the static
    /// hazards in list order, and the single centre food when
    /// `minimum_food > 0`. `Meta().Validate` is never called.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        if width != WIDTH || height != HEIGHT {
            return Err(RulesError::Ruleset(
                "This map can only be played on a 19X21 board".into(),
            ));
        }

        let mut rng = settings.rand_for(0);
        let mut starts = SNAKE_STARTS;
        // Go shuffles the four corner positions only — the 5th/6th
        // starts are appended after, never shuffled.
        shuffle_slice(&mut *rng, &mut starts[..4]);

        if snake_ids.len() > SNAKE_STARTS.len() {
            return Err(RulesError::TooManySnakes);
        }
        let snakes = snake_ids
            .iter()
            .zip(starts)
            .map(|(id, head)| Snake {
                id: id.clone(),
                body: vec![head; 3],
                health: SNAKE_MAX_HEALTH,
                eliminated_cause: EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            })
            .collect();

        let mut food = Vec::new();
        if settings.standard.minimum_food > 0 {
            food.push(CENTER_FOOD);
        }

        Ok(BoardState {
            turn: 0,
            width,
            height,
            food,
            hazards: arcade_maze_hazards(),
            snakes,
        })
    }

    /// Go `PostUpdateBoard` — arcade's own food rule (NOT the standard
    /// algorithm): draw the rand for `lastBoardState.Turn`, roll
    /// `Intn(100) > chance` (return early when the chance is 0 or the
    /// roll exceeds it — under `MinRand` this always spawns, under
    /// `MaxRand` only at chance ≥ 99), shuffle the candidate list, and
    /// add the first point no snake body (ALL snakes, eliminated
    /// included) or existing food occupies. Hazards are ignored, at
    /// most one food per turn, and there is no `minimum_food` top-up.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        let mut rng = settings.rand_for(board.turn);
        let chance = settings.standard.food_spawn_chance;
        if chance == 0 || rng.intn(100) as i32 > chance {
            return Ok(());
        }

        let mut candidates = FOOD_POSITIONS;
        shuffle_slice(&mut *rng, &mut candidates);

        let occupied = |p: &Point| -> bool {
            board.food.contains(p) || board.snakes.iter().any(|s| s.body.contains(p))
        };
        if let Some(&food) = candidates.iter().find(|p| !occupied(p)) {
            board.food.push(food);
        }
        Ok(())
    }

    // pre_update_board: Go returns nil — the trait's default no-op.
    // owns_player_and_size_refusals: false (the trait default) — Go's
    // CLI never validates map metadata for this map, so arena's
    // generic pre-flight answers 0-snake and > 16-snake games while
    // `setup_board` answers everything else with Go's own text.
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::MapRand;

    fn settings(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: crate::types::StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand,
        }
    }

    fn ids(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("s{i}")).collect()
    }

    fn heads(board: &BoardState) -> Vec<(i32, i32)> {
        board
            .snakes
            .iter()
            .map(|s| (s.head().x, s.head().y))
            .collect()
    }

    /// Port of Go's `TestArcadeMazeMap` (MinRand — Go's test uses
    /// `rules.Settings{}`, the global RNG, but with 0 snakes nothing
    /// is drawn that matters): 19x21 with no snakes is `Ok` with
    /// exactly Go's hazard list, and 18x21/20x21/19x20/19x22 each give
    /// Go's size error text.
    #[test]
    fn go_test_arcade_maze_map() {
        let s = settings(MapRand::Min);
        let board = ArcadeMazeMap.setup_board(19, 21, &[], &s).unwrap();
        assert_eq!(board.hazards, arcade_maze_hazards());
        for snake in &board.snakes {
            assert_eq!(snake.body.len(), 3);
        }

        for (w, h) in [(18, 21), (20, 21), (19, 20), (19, 22)] {
            let err = ArcadeMazeMap.setup_board(w, h, &[], &s).unwrap_err();
            assert_eq!(
                err,
                RulesError::Ruleset("This map can only be played on a 19X21 board".into()),
                "{w}x{h}"
            );
            assert_eq!(
                err.to_string(),
                "This map can only be played on a 19X21 board",
                "{w}x{h}: Go's capital X"
            );
        }
    }

    /// The non-vacuous companion to Go's test (MinRand): six snakes
    /// each get a body of three stacked head copies at full health.
    #[test]
    fn go_test_arcade_maze_map_with_snakes() {
        let s = settings(MapRand::Min);
        let board = ArcadeMazeMap.setup_board(19, 21, &ids(6), &s).unwrap();
        assert_eq!(board.snakes.len(), 6);
        for snake in &board.snakes {
            assert_eq!(snake.body, vec![snake.head(); 3]);
            assert_eq!(snake.health, SNAKE_MAX_HEALTH);
        }
    }

    /// The layout is a well-formed picture of Go's hazard list (rand
    /// unused): 21 rows of 19 bytes over the `#`/`.` alphabet, 187
    /// unique points, first (0,20) and last (18,0) — Go's list
    /// endpoints — and none of the wrap openings, starts or food
    /// positions sits on a wall.
    #[test]
    fn layout_scans_to_go_hazard_list_shape() {
        assert_eq!(ARCADE_MAZE_LAYOUT.len(), 21);
        let mut seen = std::collections::HashSet::new();
        for line in ARCADE_MAZE_LAYOUT {
            assert_eq!(line.len(), 19, "{line:?}");
            for c in line.bytes() {
                assert!(c == b'#' || c == b'.', "{line:?}: bad glyph {}", c as char);
            }
        }
        let hazards = arcade_maze_hazards();
        assert_eq!(hazards.len(), 187);
        for p in &hazards {
            assert!(seen.insert((p.x, p.y)), "duplicate hazard {p:?}");
            assert!(
                (0..19).contains(&p.x) && (0..21).contains(&p.y),
                "{p:?} off-board"
            );
        }
        assert_eq!((hazards[0].x, hazards[0].y), (0, 20));
        assert_eq!(
            (hazards.last().unwrap().x, hazards.last().unwrap().y),
            (18, 0)
        );

        // The side openings stay open (the maze's four wall gaps).
        for open in [(1, 20), (17, 20), (1, 0), (17, 0), (0, 11), (18, 11)] {
            assert!(
                !hazards.contains(&Point::new(open.0, open.1)),
                "{open:?} walled"
            );
        }
        // No start or food point is a wall.
        for p in SNAKE_STARTS.iter().chain(FOOD_POSITIONS.iter()) {
            assert!(!hazards.contains(p), "start/food {p:?} is a wall");
        }
    }

    /// MinRand's shuffle is a no-op (Min): the four corners keep list
    /// order and the centre food is the only food.
    #[test]
    fn setup_min_rand_keeps_start_order() {
        let s = settings(MapRand::Min);
        let board = ArcadeMazeMap.setup_board(19, 21, &ids(6), &s).unwrap();
        assert_eq!(
            heads(&board),
            [(4, 7), (14, 7), (4, 17), (14, 17), (9, 9), (9, 13)]
        );
        assert_eq!(board.food, vec![Point::new(9, 11)]);
    }

    /// MaxRand's shuffle rotates by one (Max): the first four starts
    /// rotate; the 5th/6th never move.
    #[test]
    fn setup_max_rand_rotates_first_four() {
        let s = settings(MapRand::Max);
        let board = ArcadeMazeMap.setup_board(19, 21, &ids(6), &s).unwrap();
        assert_eq!(
            heads(&board),
            [(14, 7), (4, 17), (14, 17), (4, 7), (9, 9), (9, 13)]
        );
    }

    /// More than 6 snakes is `TooManySnakes` with Go's text — AFTER the
    /// size check, as in Go, so a wrong size with too many snakes
    /// reports the size.
    #[test]
    fn setup_refuses_seven_snakes_after_the_size_check() {
        let s = settings(MapRand::Min);
        let err = ArcadeMazeMap.setup_board(19, 21, &ids(7), &s).unwrap_err();
        assert_eq!(err, RulesError::TooManySnakes);
        assert_eq!(err.to_string(), "too many snakes for fixed start positions");

        // The size check fires first (Go's order).
        let err = ArcadeMazeMap.setup_board(19, 19, &ids(7), &s).unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on a 19X21 board"
        );

        // Six is exactly at the cap and runs.
        assert!(ArcadeMazeMap.setup_board(19, 21, &ids(6), &s).is_ok());
    }

    /// The centre food appears only when `minimum_food > 0` (Min) — a
    /// single food whatever the minimum.
    #[test]
    fn setup_center_food_only_when_minimum_food_positive() {
        let mut s = settings(MapRand::Min);
        s.standard.minimum_food = 0;
        let board = ArcadeMazeMap.setup_board(19, 21, &ids(2), &s).unwrap();
        assert!(board.food.is_empty());

        for minimum in [1, 3] {
            s.standard.minimum_food = minimum;
            let board = ArcadeMazeMap.setup_board(19, 21, &ids(2), &s).unwrap();
            assert_eq!(board.food, vec![Point::new(9, 11)], "minimum {minimum}");
        }
    }

    /// A seeded shuffle is a permutation (Seeded invariant): for 50
    /// seeds the first four heads are a permutation of the four
    /// corners, the 5th/6th are always (9,9)/(9,13), and the same seed
    /// gives the same board. At least two distinct orders appear.
    #[test]
    fn setup_seeded_starts_are_a_permutation() {
        let mut corners: Vec<(i32, i32)> = SNAKE_STARTS[..4].iter().map(|p| (p.x, p.y)).collect();
        corners.sort_unstable();
        let mut orders = std::collections::HashSet::new();
        for seed in 1..=50u64 {
            let s = settings(MapRand::Seeded(seed));
            let board = ArcadeMazeMap.setup_board(19, 21, &ids(6), &s).unwrap();
            let h = heads(&board);
            let mut first_four: Vec<(i32, i32)> = h[..4].to_vec();
            first_four.sort_unstable();
            assert_eq!(
                first_four, corners,
                "seed {seed}: first four are the corners"
            );
            assert_eq!(h[4], (9, 9), "seed {seed}");
            assert_eq!(h[5], (9, 13), "seed {seed}");

            let again = ArcadeMazeMap.setup_board(19, 21, &ids(6), &s).unwrap();
            assert_eq!(board, again, "seed {seed}: same seed, same board");

            orders.insert(h[..4].to_vec());
        }
        assert!(orders.len() >= 2, "the seeded shuffle varied nothing");
    }

    /// Ten successive post-hook calls under MinRand add the candidate
    /// list's free cells in list order, skipping the two snake-covered
    /// points, and the 11th call adds nothing (all remaining
    /// candidates are occupied by existing food) (Min, chance 15).
    #[test]
    fn post_update_min_rand_walks_the_candidate_list() {
        let s = settings(MapRand::Min);
        let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(0), &s).unwrap();
        board.food.clear();
        // Two snakes parked on (4,7) and (14,7) — both are candidates.
        board.snakes = vec![
            Snake {
                id: "s0".to_string(),
                body: vec![Point::new(4, 7); 3],
                health: 100,
                eliminated_cause: EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            },
            Snake {
                id: "s1".to_string(),
                body: vec![Point::new(14, 7); 3],
                health: 100,
                eliminated_cause: EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            },
        ];

        let expected = [
            (1, 1),
            (3, 11),
            (4, 17),
            (9, 1),
            (9, 5),
            (9, 11),
            (9, 17),
            (14, 17),
            (15, 11),
            (17, 1),
        ];
        for want in expected {
            ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
            assert_eq!(board.food.last().copied(), Some(Point::new(want.0, want.1)));
        }
        let len = board.food.len();
        ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.food.len(), len, "the 11th call adds nothing");
    }

    /// An eliminated snake's body still blocks its cell (Min): an
    /// out-of-health snake covering (1,1) makes the first free
    /// candidate (3,11).
    #[test]
    fn post_update_skips_eliminated_snake_bodies() {
        let s = settings(MapRand::Min);
        let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(0), &s).unwrap();
        board.food.clear();
        board.snakes = vec![Snake {
            id: "dead".to_string(),
            body: vec![Point::new(1, 1); 3],
            health: 0,
            eliminated_cause: EliminationCause::OutOfHealth,
            eliminated_by: String::new(),
            eliminated_on_turn: 5,
        }];
        ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.food, vec![Point::new(3, 11)]);
    }

    /// Hazards never block a candidate (Min): a hazard on (1,1) still
    /// gets the food.
    #[test]
    fn post_update_ignores_hazards() {
        let s = settings(MapRand::Min);
        let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(0), &s).unwrap();
        board.food.clear();
        board.snakes.clear();
        board.hazards.push(Point::new(1, 1));
        ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
        assert_eq!(board.food, vec![Point::new(1, 1)]);
    }

    /// MaxRand's roll is 99, so food spawns only at chance ≥ 99 (Max):
    /// 15 and 98 add nothing; 99 and 100 each add (3,11) — the first
    /// element after MaxRand's rotate-by-one of the candidate list.
    #[test]
    fn post_update_max_rand_spawns_only_at_chance_99_plus() {
        for chance in [15, 98] {
            let mut s = settings(MapRand::Max);
            s.standard.food_spawn_chance = chance;
            let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(0), &s).unwrap();
            board.food.clear();
            ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
            assert!(board.food.is_empty(), "chance {chance}: no food");
        }
        for chance in [99, 100] {
            let mut s = settings(MapRand::Max);
            s.standard.food_spawn_chance = chance;
            let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(0), &s).unwrap();
            board.food.clear();
            ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
            assert_eq!(board.food, vec![Point::new(3, 11)], "chance {chance}");
        }
    }

    /// A zero or negative chance never spawns (Min — the roll always
    /// passes, so the chance guard is the only brake).
    #[test]
    fn post_update_chance_zero_or_negative_never_spawns() {
        for chance in [0, -5] {
            let mut s = settings(MapRand::Min);
            s.standard.food_spawn_chance = chance;
            let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(0), &s).unwrap();
            board.food.clear();
            ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
            assert!(board.food.is_empty(), "chance {chance}");
        }
    }

    /// Every seeded post-hook call adds 0 or 1 food, from the
    /// candidate list, on a free cell (Seeded invariant — the exact
    /// sequence is Go's `math/rand`, not reproducible here).
    #[test]
    fn post_update_seeded_adds_at_most_one_valid_food() {
        let candidates = FOOD_POSITIONS;
        for seed in 1..=200u64 {
            let s = settings(MapRand::Seeded(seed));
            let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(2), &s).unwrap();
            for turn in 0..=5 {
                board.turn = turn;
                let before = board.food.clone();
                ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
                assert!(
                    board.food.len() <= before.len() + 1,
                    "seed {seed} turn {turn}"
                );
                if board.food.len() > before.len() {
                    let &added = board.food.last().unwrap();
                    assert!(
                        candidates.contains(&added),
                        "seed {seed} turn {turn}: {added:?}"
                    );
                    assert!(
                        !board.snakes.iter().any(|snake| snake.body.contains(&added)),
                        "seed {seed} turn {turn}: food on a body"
                    );
                    assert!(
                        before.len() <= 1 || !before.contains(&added),
                        "seed {seed} turn {turn}: duplicate food"
                    );
                }
            }
        }
    }

    /// The spawn rate follows `Intn(100) > chance` (Seeded invariant):
    /// over 401 seeds at turn 1 on the setup board, food spawns when
    /// the roll is `<= chance`, i.e. (chance+1)/100 of the time —
    /// 64/401 expected at chance 15 (Go's formula). An inverted
    /// comparison would give about (100-16)/100 x 401 ≈ 337 and
    /// "never spawns" gives 0, both far outside the [30, 110] band.
    #[test]
    fn post_update_seeded_spawn_rate_follows_intn_gt_chance() {
        let mut spawns = 0;
        let trials = 401;
        for seed in 0..trials as u64 {
            let s = settings(MapRand::Seeded(seed));
            let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(2), &s).unwrap();
            board.food.clear();
            board.turn = 1;
            ArcadeMazeMap.post_update_board(&mut board, &s).unwrap();
            if !board.food.is_empty() {
                spawns += 1;
            }
        }
        // Expected (15 + 1)/100 x 401 = 64.16; the band catches an
        // inversion (~337) or a never-spawn (0), never a formula swap.
        assert!(
            (30..=110).contains(&spawns),
            "spawn count {spawns} is outside [30, 110] (expected ~64)"
        );
    }

    /// Go's `PreUpdateBoard` is nil: the trait's default leaves the
    /// board untouched (Min).
    #[test]
    fn pre_update_is_a_no_op() {
        let s = settings(MapRand::Min);
        let mut board = ArcadeMazeMap.setup_board(19, 21, &ids(2), &s).unwrap();
        let before = board.clone();
        ArcadeMazeMap.pre_update_board(&mut board, &s).unwrap();
        assert_eq!(board, before);
    }

    /// Every metadata field matches Go's `Meta()` verbatim — the name
    /// is "Arcade Maze", not the ID.
    #[test]
    fn meta_matches_go() {
        let m = ArcadeMazeMap.meta();
        assert_eq!(m.name, "Arcade Maze");
        assert_eq!(m.author, "Battlesnake");
        assert_eq!(
            m.description,
            "Generic arcade maze map with deadly hazard walls."
        );
        assert_eq!(m.version, 1);
        assert_eq!(m.min_players, 1);
        assert_eq!(m.max_players, 6);
        assert_eq!(m.board_sizes, BoardSizes::Fixed(&[(19, 21)]));
        assert_eq!(
            m.tags,
            &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ][..]
        );
    }
}
