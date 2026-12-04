//! Go's `HazardPitsMap` (maps/hazard_pits.go at rules 87e094e) —
//! `hz_hazard_pits`: a fixed 11x11 map whose four corner-region starts
//! are shuffled at setup, with hazard pits on every odd-x/odd-y cell
//! that fill and drain in a `(turn / shrink) % 7` cycle capped at 4
//! stacked layers.
//!
//! Setup = `Meta().Validate` → shuffle the four starts (one
//! `GetRand(0)` RNG, reused for the food draw) → `rules.PlaceFoodFixed`
//! (the rules-package variant, food-only occupancy — NOT the
//! hazard-aware `maps.PlaceFoodFixed` that rivers uses); post-update =
//! standard food (`GetRand(lastBoardState.Turn)`) first, then the pit
//! cycle, keyed off the PRE-increment `Turn` (NOT `Turn+1` as in
//! `maps/hazards.go`'s dynamic maps).
//!
//! Go quirks ported deliberately:
//! - `shrinkEveryNTurns == 0` is Go's integer-divide-by-zero panic at
//!   the `Turn % shrink` modulo (first post hook). Ported as a
//!   `RulesError` carrying Go's panic text at the same point — a
//!   failure-mode divergence (error vs panic), not a behavior one. No
//!   guard anywhere else: the CLI's `shrinkEveryNTurns must be at
//!   least 1` check stays royale-only, so shrink 0 reaches this hook
//!   (a map game is Standard mode).
//! - Go shuffles the package-global `hazardPitStartPositions` in place;
//!   one game per process makes that invisible, so this port shuffles
//!   a local copy. Membership is all `add_hazard_pits` reads (the
//!   exclusion set is the same four cells whatever the permutation),
//!   and repeated `setup_board` calls in one process are stable in
//!   Rust where Go's are not — intentional, not a parity bug.
//! - No per-board map state: the cycle is a pure function of
//!   `board.turn` and `MapSettings.shrink_every_n_turns`. Stacked
//!   hazards are native (`hazards: Vec<Point>` preserves duplicates;
//!   `damage_hazards` applies per entry).
//! - `MinPlayers` is 0: zero snakes is a valid (immediately-over)
//!   game, never a refusal.

use crate::maps::meta::{
    BoardSizes, TAG_FOOD_PLACEMENT, TAG_HAZARD_PLACEMENT, TAG_SNAKE_PLACEMENT,
};
use crate::maps::rng::shuffle_slice;
use crate::maps::standard::StandardMap;
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{
    BoardState, EliminationCause, Point, RulesError, SNAKE_MAX_HEALTH, SNAKE_START_SIZE, Snake,
};

/// `Point { x, y }` literal shorthand for the const table below —
/// `Point::new` is a plain fn, so it is not a const expression.
const fn p(x: i32, y: i32) -> Point {
    Point { x, y }
}

/// Go's `hazardPitStartPositions` — the four corner-region starts, in
/// Go's listed order. Go shuffles the package GLOBAL in place; the port
/// shuffles a local copy (single-game behavior identical — the
/// exclusion test below reads membership, which no shuffle changes).
const START_POSITIONS: [Point; 4] = [p(1, 1), p(9, 1), p(1, 9), p(9, 9)];

/// Go's `HazardPitsMap` — `hz_hazard_pits`.
pub struct HazardPitsMap;

/// Go's `AddHazardPits`: append every odd-x/odd-y cell that is not one
/// of the four start positions, column-major (x outer, y inner) — Go's
/// loop order. 21 cells on 11x11; stacking happens by calling this
/// `layers` times.
fn add_hazard_pits(board: &mut BoardState) {
    for x in 0..board.width {
        for y in 0..board.height {
            if x % 2 == 1 && y % 2 == 1 {
                let point = Point::new(x, y);
                if !START_POSITIONS.contains(&point) {
                    board.hazards.push(point);
                }
            }
        }
    }
}

impl GameMap for HazardPitsMap {
    fn id(&self) -> &'static str {
        "hz_hazard_pits"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_hazard_pits",
            author: "Battlesnake",
            // Go's double "that that" — verbatim, never fixed.
            description: "A map that that fills in grid-like pattern of squares with pits \
                filled with hazard sauce. Every N turns the pits will fill with another \
                layer of sauce up to a maximum of 4 layers which last a few cycles, then \
                the pits drain and the pattern repeats",
            version: 1,
            min_players: 0,
            // Go: len(hazardPitStartPositions).
            max_players: 4,
            board_sizes: BoardSizes::Fixed(&[(11, 11)]),
            tags: &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ],
        }
    }

    /// Go `SetupBoard`: `Meta().Validate` first (size, then players —
    /// MinPlayers 0, so 0 snakes is valid), then ONE `GetRand(0)` RNG
    /// used twice in Go's order: the start shuffle, then
    /// `rules.PlaceFoodFixed` (the rules-package variant via
    /// `crate::board::place_food_fixed` — food-only occupancy, NOT the
    /// maps-layer `helpers::place_food_fixed` that rivers uses).
    /// Snakes go on shuffled start `i` as 3 stacked segments, health
    /// 100. No hazards at setup — Go never calls `AddHazardPits` here;
    /// the first fill happens in the post hook.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        self.meta().validate(width, height, snake_ids.len())?;

        // One RNG for the shuffle AND the food — Go draws both from
        // `settings.GetRand(0)` in this order; never a fresh one.
        let mut rng = settings.rand_for(0);
        let mut starts = START_POSITIONS;
        shuffle_slice(&mut *rng, &mut starts);

        let mut board = BoardState {
            turn: 0,
            width,
            height,
            food: Vec::new(),
            snakes: Vec::new(),
            hazards: Vec::new(),
        };
        for (index, id) in snake_ids.iter().enumerate() {
            // Indexing (not zip): >4 snakes is unreachable — validate's
            // MaxPlayers 4 fires first. Go itself indexes out of range
            // there; keep the failure mode Go-shaped (panic on
            // overflow rather than silently dropping snakes).
            let head = starts[index];
            board.snakes.push(Snake {
                id: id.clone(),
                body: vec![head; SNAKE_START_SIZE],
                health: SNAKE_MAX_HEALTH,
                eliminated_cause: EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            });
        }

        // Go's rules.PlaceFoodFixed (board.go, the deprecated one):
        // per-snake diagonal food + the center. Needs the snakes on
        // the board (it reads their heads).
        crate::board::place_food_fixed(&mut *rng, &mut board)?;

        Ok(board)
    }

    /// Go `PostUpdateBoard`: standard food first (`GetRand(turn)`),
    /// then the pit cycle — keyed off the PRE-increment `Turn` (NOT
    /// `Turn+1` as in `maps/hazards.go`). The cycle itself draws no
    /// RNG of its own.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let shrink = settings.shrink_every_n_turns;
        // Go's `Turn % shrinkEveryNTurns` with shrink 0 is an integer
        // divide by zero — a panic on the first post hook. Port the
        // failure as an error with Go's panic text at the same point;
        // no guard anywhere else (see the module docs).
        if shrink == 0 {
            return Err(RulesError::Ruleset(
                "runtime error: integer divide by zero".into(),
            ));
        }
        if board.turn % shrink == 0 {
            // Cycle 0: no hazards; 1-3: that many layers; 4-6: 4
            // layers. Negative shrink: Go's truncating % and / put
            // layers in -6..=0, so ClearHazards runs and the empty
            // `0..layers` range adds nothing — ported as written (no
            // abs, no guard, no cast).
            let layers = ((board.turn / shrink) % 7).min(4);
            board.hazards.clear();
            for _ in 0..layers {
                add_hazard_pits(board);
            }
        }
        Ok(())
    }

    /// Go's `SetupBoard` begins with `Meta().Validate` — this map owns
    /// its size/player refusals, with Go's text.
    fn owns_player_and_size_refusals(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::standard::damage_hazards;
    use crate::test_utils::{make_board, make_snake};
    use crate::types::StandardSettings;
    use std::collections::BTreeSet;

    /// Go's test settings for the progression: shrink 1 only, food
    /// params at their 0 defaults so the standard food part no-ops
    /// (no draw is ever made — MinRand is a faithful stand-in).
    fn go_test_settings() -> MapSettings {
        MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 14,
            },
            shrink_every_n_turns: 1,
            rand: MapRand::Min,
        }
    }

    fn two_ids() -> Vec<String> {
        vec!["s0".to_string(), "s1".to_string()]
    }

    /// Port of Go's `TestHazardPitsMap` (maps/hazard_pits_test.go),
    /// EXACT under MinRand: the three error cases (9x9, 19x19, and the
    /// 19x19-with-5-snakes row that fails on size first — Go's
    /// Validate checks size before players), then the 16-turn hazard
    /// progression at shrink 1 (Go asserts turns 1-8; extended to the
    /// full table so the second cycle's cap/drain/wrap is pinned).
    #[test]
    fn hazard_pits_progression_matches_go_test() {
        let map = HazardPitsMap;
        let settings = go_test_settings();

        // Unsupported sizes refuse (error-only, like Go's
        // require.Error).
        assert!(map.setup_board(9, 9, &[], &settings).is_err());
        assert!(map.setup_board(19, 19, &[], &settings).is_err());
        // Go's "Too many snakes" row: 5 snakes on 19x19 — fails on
        // size first (Validate's order), error-only.
        let five: Vec<String> = (0..5).map(|i| format!("s{i}")).collect();
        assert!(map.setup_board(19, 19, &five, &settings).is_err());

        // 11x11, no snakes (Go's bare NewBoardState(11,11)): setup
        // succeeds with no hazards, then the progression.
        let mut board = map.setup_board(11, 11, &[], &settings).unwrap();
        assert!(board.hazards.is_empty());

        // Go's table, extended to all 16 turns: the second cycle's
        // 21/42/63/84/84/84/0/21 wrap.
        let expected = [
            0usize, 21, 42, 63, 84, 84, 84, 0, 21, 42, 63, 84, 84, 84, 0, 21,
        ];
        for i in 0..16 {
            board.turn = i;
            map.post_update_board(&mut board, &settings).unwrap();
            assert_eq!(
                board.hazards.len(),
                expected[i as usize],
                "turn {i}: hazard count (layer cycle)"
            );
        }
    }

    /// The refusals are Go's `Meta().Validate` texts, exactly, via
    /// Display (EXACT): wrong sizes (small, big, non-square) and 5
    /// snakes; 0 snakes at 11x11 is `Ok` with 1 food (the center) and
    /// no snakes. No `Ruleset(` debug prefix leaks.
    #[test]
    fn setup_refusals_match_go_text() {
        let map = HazardPitsMap;
        let settings = go_test_settings();
        let size_text = "This map can only be played on these board sizes: 11x11";
        let players_text = "This map can only be played with 0-4 players";
        let five: Vec<String> = (0..5).map(|i| format!("s{i}")).collect();

        for (w, h) in [(9, 9), (19, 19), (11, 19)] {
            let err = map
                .setup_board(w, h, &two_ids(), &settings)
                .unwrap_err()
                .to_string();
            assert_eq!(err, size_text, "{w}x{h}");
            assert!(!err.contains("Ruleset("), "{w}x{h}");
        }
        let err = map
            .setup_board(11, 11, &five, &settings)
            .unwrap_err()
            .to_string();
        assert_eq!(err, players_text);
        assert!(!err.contains("Ruleset("));

        // 0 snakes: Ok — the center food only, no snakes, no hazards.
        let board = map.setup_board(11, 11, &[], &settings).unwrap();
        assert_eq!(
            board.food.iter().map(|f| (f.x, f.y)).collect::<Vec<_>>(),
            vec![(5, 5)]
        );
        assert!(board.snakes.is_empty());
        assert!(board.hazards.is_empty());
    }

    /// MinRand setup (EXACT): the shuffle is a no-op, so 2 snakes take
    /// the first two listed starts in order, 3 stacked segments,
    /// health 100, and `rules.PlaceFoodFixed` gives both per-snake
    /// diagonals plus the center. Verified against Go at 87e094e.
    #[test]
    fn setup_min_places_snakes_and_food() {
        let map = HazardPitsMap;
        let mut settings = go_test_settings();
        settings.rand = MapRand::Min;

        let board = map.setup_board(11, 11, &two_ids(), &settings).unwrap();
        assert_eq!(board.snakes[0].body, vec![Point::new(1, 1); 3]);
        assert_eq!(board.snakes[0].health, 100);
        assert_eq!(board.snakes[1].body, vec![Point::new(9, 1); 3]);
        let food: BTreeSet<(i32, i32)> = board.food.iter().map(|f| (f.x, f.y)).collect();
        assert_eq!(food, [(0, 2), (8, 0), (5, 5)].into_iter().collect());
        assert!(board.hazards.is_empty());
    }

    /// MaxRand setup (EXACT): the shuffle rotates by one, so 2 snakes
    /// take starts (9,1) and (1,9); the food picks take the LAST
    /// candidate of each head's diagonal list (MaxRand's index).
    /// Verified against Go at 87e094e.
    #[test]
    fn setup_max_rotates_starts() {
        let map = HazardPitsMap;
        let mut settings = go_test_settings();
        settings.rand = MapRand::Max;

        let board = map.setup_board(11, 11, &two_ids(), &settings).unwrap();
        assert_eq!(board.snakes[0].body, vec![Point::new(9, 1); 3]);
        assert_eq!(board.snakes[1].body, vec![Point::new(1, 9); 3]);
        let food: BTreeSet<(i32, i32)> = board.food.iter().map(|f| (f.x, f.y)).collect();
        assert_eq!(food, [(10, 2), (2, 10), (5, 5)].into_iter().collect());
    }

    /// Four snakes use all four starts (INVARIANT under Min): heads are
    /// a permutation of the 4 start positions; 5 food (4 per-snake
    /// diagonals + the center).
    #[test]
    fn four_snake_setup_uses_all_starts() {
        let map = HazardPitsMap;
        let mut settings = go_test_settings();
        settings.rand = MapRand::Min;

        let four: Vec<String> = (0..4).map(|i| format!("s{i}")).collect();
        let board = map.setup_board(11, 11, &four, &settings).unwrap();
        let heads: BTreeSet<(i32, i32)> = board
            .snakes
            .iter()
            .map(|s| (s.head().x, s.head().y))
            .collect();
        assert_eq!(
            heads,
            [(1, 1), (9, 1), (1, 9), (9, 9)].into_iter().collect()
        );
        assert_eq!(board.food.len(), 5);
    }

    /// The pit cells are exactly the 21 odd-odd cells minus the 4
    /// starts (EXACT), whatever the snake count — the exclusion is
    /// snake-count-independent (Go excludes on the fixed start set).
    #[test]
    fn pit_cells_exclude_all_four_starts() {
        let map = HazardPitsMap;
        let settings = go_test_settings();
        let starts: BTreeSet<(i32, i32)> = START_POSITIONS.iter().map(|p| (p.x, p.y)).collect();

        let mut expected: BTreeSet<(i32, i32)> = BTreeSet::new();
        for x in 0..11 {
            for y in 0..11 {
                if x % 2 == 1 && y % 2 == 1 && !starts.contains(&(x, y)) {
                    expected.insert((x, y));
                }
            }
        }
        assert_eq!(expected.len(), 21);

        for snake_count in 0..=4 {
            let ids: Vec<String> = (0..snake_count).map(|i| format!("s{i}")).collect();
            let mut board = map.setup_board(11, 11, &ids, &settings).unwrap();
            // Drive one fill: shrink 1, turn 1 (the first on-cycle
            // post-setup turn).
            board.turn = 1;
            map.post_update_board(&mut board, &settings).unwrap();
            let distinct: BTreeSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
            assert_eq!(distinct, expected, "{snake_count} snakes");
            assert_eq!(board.hazards.len(), 21, "{snake_count} snakes: one layer");
            for p in &board.hazards {
                assert!((0..11).contains(&p.x) && (0..11).contains(&p.y));
            }
        }
    }

    /// Stacked damage (EXACT): a head on a 4-layer pit at damage 14
    /// loses 56 — `damage_hazards` applies per entry with per-entry
    /// clamping, exactly Go's `DamageHazardsStandard`. Control: food on
    /// the hazard tile negates every matching entry. Second case: a
    /// health-50 snake clamps to 0 on the 4th entry and is eliminated
    /// with `EliminationCause::Hazard` at `turn + 1`.
    #[test]
    fn stacked_pit_damage_four_layers() {
        let map = HazardPitsMap;
        let settings = go_test_settings();
        let damage = StandardSettings {
            food_spawn_chance: 0,
            minimum_food: 0,
            hazard_damage_per_turn: 14,
        };

        // Drive to 4 layers: shrink 1, turn 4 → 84 hazard entries.
        let mut four_layers = map.setup_board(11, 11, &[], &settings).unwrap();
        four_layers.turn = 4;
        map.post_update_board(&mut four_layers, &settings).unwrap();
        assert_eq!(four_layers.hazards.len(), 84);

        // A live snake whose head is a pit cell: 100 − 4×14 = 44.
        let mut board = make_board(
            11,
            11,
            vec![make_snake("one", &[(3, 3), (3, 3), (3, 3)], 100)],
        );
        board.hazards = four_layers.hazards.clone();
        damage_hazards(&mut board, &damage);
        assert_eq!(board.snakes[0].health, 44, "100 − 4 × 14 = 44");
        assert!(!board.snakes[0].eliminated_cause.is_eliminated());

        // Control: food on the hazard tile negates every entry.
        let mut board = make_board(
            11,
            11,
            vec![make_snake("one", &[(3, 3), (3, 3), (3, 3)], 100)],
        );
        board.hazards = four_layers.hazards.clone();
        board.food.push(Point::new(3, 3));
        damage_hazards(&mut board, &damage);
        assert_eq!(board.snakes[0].health, 100);

        // E5: health 50 → 36, 22, 8, then 0 (clamped from −6) on the
        // 4th entry, eliminated by hazard at turn + 1.
        let mut board = make_board(
            11,
            11,
            vec![make_snake("one", &[(3, 3), (3, 3), (3, 3)], 50)],
        );
        board.hazards = four_layers.hazards.clone();
        board.turn = 5;
        damage_hazards(&mut board, &damage);
        assert_eq!(board.snakes[0].health, 0);
        assert_eq!(board.snakes[0].eliminated_cause, EliminationCause::Hazard);
        assert_eq!(board.snakes[0].eliminated_on_turn, 6);
    }

    /// Negative shrink (EXACT, E4): Go's truncating `%` and `/` make
    /// `Turn % shrink == 0` on multiples of |shrink| with
    /// `layers ∈ -6..=0`, so `ClearHazards` runs and the empty
    /// `0..layers` range adds no pit. Ported as written — no abs, no
    /// guard, no cast.
    #[test]
    fn negative_shrink_clears_and_adds_no_pits() {
        let map = HazardPitsMap;
        for shrink in [-3, -1] {
            let mut settings = go_test_settings();
            settings.shrink_every_n_turns = shrink;
            let mut board = map.setup_board(11, 11, &two_ids(), &settings).unwrap();
            // A pre-existing hazard to prove ClearHazards still runs.
            board.hazards.push(Point::new(2, 2));
            for turn in 0..=10 {
                board.turn = turn;
                map.post_update_board(&mut board, &settings)
                    .unwrap_or_else(|e| panic!("shrink {shrink}, turn {turn}: {e}"));
                assert!(
                    board.hazards.is_empty(),
                    "shrink {shrink}, turn {turn}: hazards must stay empty"
                );
            }
        }
    }

    /// `shrinkEveryNTurns == 0` (EXACT): the error fires at the
    /// modulo's position — after the standard food hook, on the first
    /// post call — with exactly Go's panic text (a failure-mode
    /// divergence: error, not panic; same text, same point).
    #[test]
    fn shrink_zero_returns_go_panic_text() {
        let map = HazardPitsMap;
        let mut settings = go_test_settings();
        settings.shrink_every_n_turns = 0;
        let mut board = map.setup_board(11, 11, &two_ids(), &settings).unwrap();
        let err = map.post_update_board(&mut board, &settings).unwrap_err();
        assert_eq!(err.to_string(), "runtime error: integer divide by zero");
        // The error fires on the FIRST post call (Go panics at the
        // same modulo on turn 0).
        assert_eq!(board.turn, 0);
    }

    /// The post hook's food comes from the standard hook with
    /// `GetRand(turn)` (EXACT under Min): 0 food + `minimum_food: 3`
    /// spawns 3 (the minimum backstop — Min's chance roll never
    /// fires), and the cycle updates hazards in the same call.
    #[test]
    fn post_food_uses_the_turn_rng() {
        let map = HazardPitsMap;
        let mut settings = go_test_settings();
        settings.standard.minimum_food = 3;
        // A shrink where turn 5 is on-cycle.
        settings.shrink_every_n_turns = 1;

        let mut board = map.setup_board(11, 11, &[], &settings).unwrap();
        board.food.clear();
        board.turn = 5;
        map.post_update_board(&mut board, &settings).unwrap();
        assert_eq!(board.food.len(), 3, "the minimum-food backstop");
        assert_eq!(
            board.hazards.len(),
            84,
            "turn 5 on shrink 1: four layers (the cap)"
        );
    }

    /// Every metadata field is Go's, verbatim: the double "that that"
    /// description, `MaxPlayers: 4` (Go: len of the start table), the
    /// fixed 11x11, the tag order, `MinPlayers: 0`. And the map
    /// registers under its id with the refusals flag set.
    #[test]
    fn meta_matches_go() {
        let map = HazardPitsMap;
        let meta = map.meta();
        assert_eq!(meta.name, "hz_hazard_pits");
        assert_eq!(meta.author, "Battlesnake");
        assert_eq!(
            meta.description,
            "A map that that fills in grid-like pattern of squares with pits filled with \
             hazard sauce. Every N turns the pits will fill with another layer of sauce up \
             to a maximum of 4 layers which last a few cycles, then the pits drain and the \
             pattern repeats"
        );
        assert_eq!(meta.version, 1);
        assert_eq!(meta.min_players, 0);
        assert_eq!(meta.max_players, 4);
        assert_eq!(meta.board_sizes, BoardSizes::Fixed(&[(11, 11)]));
        assert_eq!(
            meta.tags,
            &[
                TAG_FOOD_PLACEMENT,
                TAG_HAZARD_PLACEMENT,
                TAG_SNAKE_PLACEMENT,
            ][..]
        );
        assert!(map.owns_player_and_size_refusals());
        let registered = crate::maps::get_map("hz_hazard_pits")
            .unwrap_or_else(|| panic!("'hz_hazard_pits' missing from the registry"));
        assert_eq!(registered.id(), "hz_hazard_pits");
    }
}
