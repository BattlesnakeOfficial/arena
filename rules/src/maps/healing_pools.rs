//! Go's `HealingPoolsMap` (maps/healing_pools.go at rules 87e094e) —
//! `healing_pools`: fixed single-cell hazard "pools" picked from a
//! per-size option table at setup, one pool removed every
//! `shrink_every_n_turns` turns until none are left. A negative
//! `hazard_damage_per_turn` turns the pools into healing (capped at
//! [`SNAKE_MAX_HEALTH`]) through the shared `damage_hazards` stage —
//! the map adds no damage logic of its own.
//!
//! Go's per-turn order, ported exactly: the standard food hook first
//! (`GetRand(lastBoardState.Turn)`), then the removal, keyed off the
//! PRE-increment `Turn` (not `Turn+1`) when `Turn > 0 &&
//! shrink > 0 && len(hazards) > 0 && Turn % shrink == 0`. Go's
//! `PreUpdateBoard` is nil — the trait's default no-op.
//!
//! # The one deliberate divergence
//!
//! Go picks the pool to remove with its UNSEEDED GLOBAL `math/rand`
//! (`rand.Intn(len(lastBoardState.Hazards))` — not
//! `settings.GetRand`), so the removal choice is not reproducible even
//! with a seed and even under MinRand/MaxRand. This port draws the
//! index from the map's seeded source — a fresh
//! `settings.rand_for(board.turn)` `intn(len)` — so the same `-r`
//! gives the same game. MinRand removes index 0 (Go's minimum-behavior
//! shape), MaxRand the last. Go fixture comparisons are therefore
//! exact only through `turn == shrink_every_n_turns` on multi-pool
//! sizes (and always exact on 7x7, whose single pool makes `Intn(1)`
//! the only answer); see `rules/testdata/go-fixtures/README.md`.

use crate::maps::meta::{BoardSizes, TAG_HAZARD_PLACEMENT};
use crate::maps::standard::StandardMap;
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{BoardState, Point, RulesError};

/// Go's `HealingPoolsMap` — `healing_pools`.
pub struct HealingPoolsMap;

/// Go's `poolLocationOptions` for 7x7, in Go's listed order. Min
/// picks the first option, Max the last; hazards are appended in list
/// order.
const POOLS_7X7: &[&[Point]] = &[&[Point { x: 3, y: 3 }]];

/// Go's `poolLocationOptions` for 11x11, in Go's listed order.
const POOLS_11X11: &[&[Point]] = &[
    &[Point { x: 3, y: 3 }, Point { x: 7, y: 7 }],
    &[Point { x: 3, y: 7 }, Point { x: 7, y: 3 }],
    &[Point { x: 3, y: 5 }, Point { x: 7, y: 5 }],
    &[Point { x: 5, y: 7 }, Point { x: 5, y: 3 }],
];

/// Go's `poolLocationOptions` for 19x19, in Go's listed order.
const POOLS_19X19: &[&[Point]] = &[
    &[
        Point { x: 5, y: 5 },
        Point { x: 13, y: 13 },
        Point { x: 5, y: 13 },
        Point { x: 13, y: 5 },
    ],
    &[
        Point { x: 5, y: 10 },
        Point { x: 13, y: 10 },
        Point { x: 10, y: 13 },
        Point { x: 10, y: 5 },
    ],
];

/// Go's `poolLocationOptions[Point{width, height}]` lookup.
fn pool_location_options(width: i32, height: i32) -> Option<&'static [&'static [Point]]> {
    match (width, height) {
        (7, 7) => Some(POOLS_7X7),
        (11, 11) => Some(POOLS_11X11),
        (19, 19) => Some(POOLS_19X19),
        _ => None,
    }
}

/// Go's `RulesetError` text for an unsupported size.
const UNSUPPORTED_SIZE: &str = "board size is not supported by this map";

impl GameMap for HealingPoolsMap {
    fn id(&self) -> &'static str {
        "healing_pools"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "Healing Pools",
            author: "Battlesnake",
            description: "A simple map that spawns fixed single cell hazard areas \
                based on the map size.",
            version: 1,
            min_players: 1,
            max_players: 8,
            board_sizes: BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19)]),
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup first (its refusals — the
    /// 16-snake `MaxPlayers` cap, `NoRoomForSnake`/`NoRoomForFood` —
    /// fire before this map's own), then a SEPARATE fresh
    /// `GetRand(0)` (never the setup stream continued) draws
    /// `Intn(len(options))` to pick the pool set. An unsupported size
    /// is refused only AFTER the standard setup succeeds — there is no
    /// `Meta().Validate`, so `MaxPlayers: 8` is never enforced, as in
    /// Go. (Go constructs the RNG before the lookup; constructing an
    /// RNG has no side effect, so the draw here sits after the lookup.)
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = StandardMap.setup_board(width, height, snake_ids, settings)?;
        let options = pool_location_options(board.width, board.height)
            .ok_or_else(|| RulesError::Ruleset(UNSUPPORTED_SIZE.into()))?;
        let mut rng = settings.rand_for(0);
        let pick = options[rng.intn(options.len())];
        board.hazards.extend_from_slice(pick);
        Ok(board)
    }

    /// Go `PostUpdateBoard`, in Go's order: the standard food hook
    /// first (`GetRand(lastBoardState.Turn)`), then the periodic
    /// pool removal, keyed off the pre-increment `board.turn`.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let shrink = settings.shrink_every_n_turns;
        if board.turn > 0 && shrink > 0 && !board.hazards.is_empty() && board.turn % shrink == 0 {
            // THE deliberate divergence from Go: Go's removal index
            // comes from the unseeded global `math/rand` (not
            // `settings.GetRand`), which is not reproducible even
            // under MinRand/MaxRand. This port draws it from the map's
            // seeded source so the same `-r` replays identically —
            // see the module docs.
            let mut rng = settings.rand_for(board.turn);
            let i = rng.intn(board.hazards.len());
            // Go's `RemoveHazard` moves the LAST entry into the removed
            // slot and truncates. Every hazard on a healing-pools board
            // comes from one pool option, so entries are unique and
            // `swap_remove(i)` is exactly Go's remove-by-value here —
            // never `Vec::remove`, which shifts instead of swapping
            // and changes which pool the NEXT removal's index hits.
            // (If a future card pairs this map with a hazard-adding
            // mode, revisit: Go's `RemoveHazard` removes the first
            // EQUAL entry and keeps iterating the original length.)
            board.hazards.swap_remove(i);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::standard::{damage_hazards, eliminate_snakes, feed_snakes, reduce_snake_health};
    use crate::types::{EliminationCause, SNAKE_MAX_HEALTH, Snake, StandardSettings};

    /// The Go-test settings shape: params carry only the shrink, so no
    /// food ever spawns (`chance`/`minimum` both 0).
    fn settings(rand: MapRand, shrink: i32) -> MapSettings {
        MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 14,
            },
            shrink_every_n_turns: shrink,
            rand,
        }
    }

    fn two_snakes() -> Vec<String> {
        vec!["s0".to_string(), "s1".to_string()]
    }

    fn hazard_pairs(board: &BoardState) -> Vec<(i32, i32)> {
        board.hazards.iter().map(|p| (p.x, p.y)).collect()
    }

    /// A hand-built snake at `head` with the given health and a
    /// 3-long vertical body below the head (never stacked — a stacked
    /// body self-collides in `eliminate_snakes`).
    fn snake_at(id: &str, head: (i32, i32), health: i32) -> Snake {
        Snake {
            id: id.to_string(),
            body: vec![
                Point::new(head.0, head.1),
                Point::new(head.0, head.1 - 1),
                Point::new(head.0, head.1 - 2),
            ],
            health,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        }
    }

    /// Port of Go's `TestHealingPoolsMap` — an INVARIANT test (its
    /// assertions are counts and membership, so it runs under every
    /// rand source including `Seeded`, where Go's unseeded global
    /// removal choice has no Rust counterpart): the pool count per
    /// size, membership in the allowable set, and all pools gone after
    /// `shrink * n + 1` post-hook calls, plus a per-step count assert
    /// beyond Go's (the count drops by exactly one on each removal
    /// turn).
    /// One row of Go's test table: board size, expected pool count,
    /// allowable pool points.
    type SizeRow = (i32, usize, &'static [(i32, i32)]);

    #[test]
    fn healing_pools_map_matches_go_test() {
        let expected: [SizeRow; 3] = [
            (7, 1, &[(3, 3)]),
            (
                11,
                2,
                &[
                    (3, 3),
                    (7, 7),
                    (3, 7),
                    (7, 3),
                    (3, 5),
                    (7, 5),
                    (5, 7),
                    (5, 3),
                ],
            ),
            (
                19,
                4,
                &[
                    (5, 5),
                    (13, 13),
                    (5, 13),
                    (13, 5),
                    (5, 10),
                    (13, 10),
                    (10, 13),
                    (10, 5),
                ],
            ),
        ];

        for rand in [
            MapRand::Min,
            MapRand::Max,
            MapRand::Seeded(7),
            MapRand::Seeded(42),
            MapRand::Seeded(1234),
        ] {
            for (size, count, allowable) in expected {
                // Go uses no snakes; 0 snakes is valid at every size.
                let board = HealingPoolsMap
                    .setup_board(size, size, &[], &settings(rand, 10))
                    .unwrap();
                assert!(
                    !board.hazards.is_empty(),
                    "{size}x{size} {rand:?}: pools must be laid at setup"
                );
                assert_eq!(
                    board.hazards.len(),
                    count,
                    "{size}x{size} {rand:?}: pool count"
                );
                for p in &board.hazards {
                    assert!(
                        allowable.contains(&(p.x, p.y)),
                        "{size}x{size} {rand:?}: hazard {p:?} not in the allowable set"
                    );
                }

                // Go's loop: turns 0..=shrink*n (totalTurns = shrink*n+1
                // iterations), setting Turn before each call.
                let mut board = board;
                for i in 0..=10 * count as i32 {
                    board.turn = i;
                    HealingPoolsMap
                        .post_update_board(&mut board, &settings(rand, 10))
                        .unwrap();
                    // Beyond Go's asserts: the count is exactly the
                    // number of removal turns (10, 20, …) so far.
                    let removals = (1..=count as i32).filter(|&k| i >= 10 * k).count();
                    assert_eq!(
                        board.hazards.len(),
                        count - removals,
                        "{size}x{size} {rand:?}: pool count after the turn-{i} call"
                    );
                }
                assert!(
                    board.hazards.is_empty(),
                    "{size}x{size} {rand:?}: all pools must be gone"
                );
            }
        }
    }

    /// EXACT under MinRand/MaxRand: the option picked at setup, in
    /// order, with 2 snakes (also pins the post-standard append). Min
    /// picks `options[0]`, Max the last option.
    #[test]
    fn setup_picks_go_option_under_min_and_max() {
        let cases = [
            (7, MapRand::Min, vec![(3, 3)]),
            (7, MapRand::Max, vec![(3, 3)]),
            (11, MapRand::Min, vec![(3, 3), (7, 7)]),
            (11, MapRand::Max, vec![(5, 7), (5, 3)]),
            (19, MapRand::Min, vec![(5, 5), (13, 13), (5, 13), (13, 5)]),
            (19, MapRand::Max, vec![(5, 10), (13, 10), (10, 13), (10, 5)]),
        ];
        for (size, rand, expected) in cases {
            let board = HealingPoolsMap
                .setup_board(size, size, &two_snakes(), &settings(rand, 25))
                .unwrap();
            assert_eq!(
                hazard_pairs(&board),
                expected,
                "{size}x{size} {rand:?}: setup pools"
            );
        }
    }

    /// EXACT: the setup is the standard setup plus the pool list
    /// appended — snakes and food (including the 7x7 centre food on
    /// the pool cell) are untouched.
    #[test]
    fn setup_is_standard_plus_pools() {
        for (size, pools) in [
            (7, vec![(3, 3)]),
            (11, vec![(3, 3), (7, 7)]),
            (19, vec![(5, 5), (13, 13), (5, 13), (13, 5)]),
        ] {
            let settings = settings(MapRand::Min, 25);
            let mut expected = StandardMap
                .setup_board(size, size, &two_snakes(), &settings)
                .unwrap();
            expected
                .hazards
                .extend(pools.iter().map(|&(x, y)| Point::new(x, y)));
            let actual = HealingPoolsMap
                .setup_board(size, size, &two_snakes(), &settings)
                .unwrap();
            assert_eq!(
                actual.snakes, expected.snakes,
                "{size}x{size}: snakes must be the standard setup's"
            );
            assert_eq!(
                actual.food, expected.food,
                "{size}x{size}: food must be the standard setup's"
            );
            assert_eq!(
                hazard_pairs(&actual),
                pools,
                "{size}x{size}: hazards must be the pool list"
            );
        }
    }

    /// The setup pick uses a FRESH turn-0 stream, never the standard
    /// setup's stream continued: under `Seeded(k)`, the chosen option
    /// equals `rand_for(0).intn(4)` on 11x11 (2 snakes), for 64 seeds.
    /// The negative control proves the pin discriminates: the
    /// continued-stream pick (setup RNG used for the standard board,
    /// then `intn(4)`) differs from the fresh pick for at least one
    /// seed.
    #[test]
    fn setup_pick_uses_a_fresh_turn_zero_stream() {
        let ids = two_snakes();
        let option_index = |board: &BoardState| -> usize {
            // The 11x11 options have disjoint point sets, so the
            // hazard multiset identifies the option.
            let hazards = hazard_pairs(board);
            [
                vec![(3, 3), (7, 7)],
                vec![(3, 7), (7, 3)],
                vec![(3, 5), (7, 5)],
                vec![(5, 7), (5, 3)],
            ]
            .iter()
            .position(|o| *o == hazards)
            .expect("hazards must be one of the four 11x11 options")
        };

        let mut seen: Vec<usize> = Vec::new();
        let mut control_differs = 0;
        for k in 0..64u64 {
            let board = HealingPoolsMap
                .setup_board(11, 11, &ids, &settings(MapRand::Seeded(k), 25))
                .unwrap();
            let fresh = MapRand::Seeded(k).rand_for(0).intn(4);
            assert_eq!(
                option_index(&board),
                fresh,
                "seed {k}: the setup pick must be the fresh turn-0 draw"
            );
            seen.push(fresh);

            // Negative control: continue the standard setup's stream —
            // the standard setup consumes the RNG, then `intn(4)`.
            let mut r = MapRand::Seeded(k).rand_for(0);
            crate::board::create_default_board_state(&mut *r, 11, 11, &ids).unwrap();
            if r.intn(4) != fresh {
                control_differs += 1;
            }
        }
        // At least 2 distinct options appear across the seeds — the
        // draw is actually used.
        seen.sort_unstable();
        seen.dedup();
        assert!(
            seen.len() >= 2,
            "64 seeds produced one option ({seen:?}) — the draw is unused"
        );
        assert!(
            control_differs >= 1,
            "no seed's continued-stream pick differs from the fresh pick — \
             the pin cannot discriminate the two ports (vacuous)"
        );
    }

    /// EXACT under Min/Max: the removal is Go's swap-remove. On 19x19
    /// (shrink 10), the hazards after the post hook at turns 10, 20,
    /// 30 and 40 — Min removes index 0 each time (the last element
    /// swaps into the removed slot), Max the last index.
    #[test]
    fn removal_order_matches_go_swap_remove() {
        let cases = [
            (
                MapRand::Min,
                vec![(13, 5), (13, 13), (5, 13)],
                vec![(5, 13), (13, 13)],
                vec![(13, 13)],
                vec![],
            ),
            (
                MapRand::Max,
                vec![(5, 10), (13, 10), (10, 13)],
                vec![(5, 10), (13, 10)],
                vec![(5, 10)],
                vec![],
            ),
        ];
        for (rand, t10, t20, t30, t40) in cases {
            let mut board = HealingPoolsMap
                .setup_board(19, 19, &two_snakes(), &settings(rand, 10))
                .unwrap();
            for i in 0..=40 {
                board.turn = i;
                HealingPoolsMap
                    .post_update_board(&mut board, &settings(rand, 10))
                    .unwrap();
                match i {
                    10 => assert_eq!(hazard_pairs(&board), t10, "{rand:?}: turn 10"),
                    20 => assert_eq!(hazard_pairs(&board), t20, "{rand:?}: turn 20"),
                    30 => assert_eq!(hazard_pairs(&board), t30, "{rand:?}: turn 30"),
                    40 => assert_eq!(hazard_pairs(&board), t40, "{rand:?}: turn 40"),
                    _ => {}
                }
            }
        }
    }

    /// The removal is keyed off the PRE-increment turn: 11x11 Min,
    /// shrink 5 — turn 4 leaves 2 pools, turn 5 removes one, and turn
    /// 0 (the `Turn > 0` guard) never removes even at a multiple.
    #[test]
    fn removal_is_keyed_off_the_pre_increment_turn() {
        let base = || {
            HealingPoolsMap
                .setup_board(11, 11, &two_snakes(), &settings(MapRand::Min, 5))
                .unwrap()
        };
        let mut board = base();
        board.turn = 4;
        HealingPoolsMap
            .post_update_board(&mut board, &settings(MapRand::Min, 5))
            .unwrap();
        assert_eq!(board.hazards.len(), 2, "turn 4: no removal (4 % 5 != 0)");

        let mut board = base();
        board.turn = 5;
        HealingPoolsMap
            .post_update_board(&mut board, &settings(MapRand::Min, 5))
            .unwrap();
        assert_eq!(board.hazards.len(), 1, "turn 5: one removal (5 % 5 == 0)");

        let mut board = base();
        board.turn = 0;
        HealingPoolsMap
            .post_update_board(&mut board, &settings(MapRand::Min, 5))
            .unwrap();
        assert_eq!(board.hazards.len(), 2, "turn 0: the Turn > 0 guard");
    }

    /// A zero or negative shrink never removes, as in Go (Go's
    /// `shrinkEveryNTurns > 0` guard; a negative would otherwise be a
    /// Go modulo of a negative, also never matching `== 0` here).
    #[test]
    fn no_removal_when_shrink_is_not_positive() {
        for shrink in [0, -3] {
            let mut board = HealingPoolsMap
                .setup_board(11, 11, &two_snakes(), &settings(MapRand::Min, shrink))
                .unwrap();
            let before = board.hazards.len();
            assert_eq!(before, 2);
            for i in 0..=30 {
                board.turn = i;
                HealingPoolsMap
                    .post_update_board(&mut board, &settings(MapRand::Min, shrink))
                    .unwrap();
                assert_eq!(
                    board.hazards.len(),
                    before,
                    "shrink {shrink}, turn {i}: pools must be permanent"
                );
            }
        }
    }

    /// INVARIANT under `Seeded` (Go's removal choice is unseeded there,
    /// so exactness is impossible): two independent runs give identical
    /// hazard sequences, the count drops by exactly one on each
    /// removal turn, survivors are a subset of the previous pools, the
    /// board is empty after turn 40, and at least 2 distinct removal
    /// orders appear across the seeds.
    #[test]
    fn seeded_removal_is_deterministic_and_invariant() {
        // history[0] = setup; history[i + 1] = after the post hook at
        // turn i (i in 0..=40).
        let run = |k: u64| -> Vec<Vec<(i32, i32)>> {
            let mut board = HealingPoolsMap
                .setup_board(19, 19, &two_snakes(), &settings(MapRand::Seeded(k), 10))
                .unwrap();
            let mut history = vec![hazard_pairs(&board)];
            for i in 0..=40 {
                board.turn = i;
                HealingPoolsMap
                    .post_update_board(&mut board, &settings(MapRand::Seeded(k), 10))
                    .unwrap();
                history.push(hazard_pairs(&board));
            }
            history
        };

        let seeds = [1u64, 2, 3, 5, 7, 11, 13, 17];
        let histories: Vec<Vec<Vec<(i32, i32)>>> = seeds.iter().map(|&k| run(k)).collect();
        for (&k, history) in seeds.iter().zip(&histories) {
            assert_eq!(
                history,
                &run(k),
                "seed {k}: the seeded removal must replay identically"
            );

            assert_eq!(history[0].len(), 4, "seed {k}: four pools at setup");
            for j in 1..history.len() {
                let (prev, cur) = (&history[j - 1], &history[j]);
                let turn = (j - 1) as i32;
                let removes = turn > 0 && !prev.is_empty() && turn % 10 == 0;
                if removes {
                    assert_eq!(
                        prev.len() - cur.len(),
                        1,
                        "seed {k} turn {turn}: one pool per removal turn"
                    );
                } else {
                    assert_eq!(
                        cur, prev,
                        "seed {k} turn {turn}: no removal off the schedule"
                    );
                }
                for p in cur {
                    assert!(
                        prev.contains(p),
                        "seed {k} turn {turn}: survivors must be a subset of the \
                         previous pools"
                    );
                }
            }
            assert!(
                history.last().unwrap().is_empty(),
                "seed {k}: the board must be empty after turn 40"
            );
        }

        // At least 2 distinct removal orders across the 8 seeds — the
        // index actually varies with the seed (a constant draw would
        // make the seeded-replay pin vacuous).
        let mut distinct = 0;
        for (i, h) in histories.iter().enumerate() {
            if !histories[..i].iter().any(|other| other == h) {
                distinct += 1;
            }
        }
        assert!(
            distinct >= 2,
            "8 seeds produced one removal order — the index is a constant"
        );
    }

    /// Unsupported sizes refuse AFTER the standard setup succeeds, with
    /// Go's exact `RulesetError` text (there is no `Validate`): 9x9,
    /// 8x8, 13x11 and 3x3, all with 2 snakes.
    #[test]
    fn unsupported_sizes_refuse_with_go_text() {
        // The standard setup accepts 3x3 with 2 snakes (DEV-2789's
        // random placement), so the 3x3 row proves the refusal is this
        // map's own, not the standard setup's.
        StandardMap
            .setup_board(3, 3, &two_snakes(), &settings(MapRand::Min, 25))
            .expect("the standard setup accepts 3x3 with 2 snakes");

        for (w, h) in [(9, 9), (8, 8), (13, 11), (3, 3)] {
            let err = HealingPoolsMap
                .setup_board(w, h, &two_snakes(), &settings(MapRand::Min, 25))
                .unwrap_err();
            assert_eq!(
                err,
                RulesError::Ruleset(UNSUPPORTED_SIZE.into()),
                "{w}x{h}: the refusal variant"
            );
            assert_eq!(
                err.to_string(),
                UNSUPPORTED_SIZE,
                "{w}x{h}: Go's exact text"
            );
        }
    }

    /// 17 snakes gets `TooManySnakes` — the standard setup's cap fires
    /// before this map's size refusal, as in Go (Go's order: the
    /// standard `SetupBoard` first).
    #[test]
    fn too_many_snakes_beats_the_size_refusal() {
        let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
        for (w, h) in [(9, 9), (11, 11)] {
            let err = HealingPoolsMap
                .setup_board(w, h, &ids, &settings(MapRand::Min, 25))
                .unwrap_err();
            assert_eq!(err, RulesError::TooManySnakes, "{w}x{h}");
            assert_eq!(
                err.to_string(),
                "too many snakes for fixed start positions",
                "{w}x{h}: Go's text"
            );
        }
    }

    /// Go never validates the metadata's `MaxPlayers: 8`: 9, 12 and 16
    /// snakes run, with the expected pool counts.
    #[test]
    fn metadata_is_not_enforced() {
        for (size, count, expected_pools) in [(7, 9usize, 1usize), (11, 12, 2), (19, 16, 4)] {
            let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
            let board = HealingPoolsMap
                .setup_board(size, size, &ids, &settings(MapRand::Min, 25))
                .unwrap_or_else(|e| panic!("{size}x{size} with {count} snakes: {e}"));
            assert_eq!(board.snakes.len(), count);
            assert_eq!(
                board.hazards.len(),
                expected_pools,
                "{size}x{size} with {count} snakes: pool count"
            );
        }
    }

    /// Every metadata field, including `Name` ("Healing Pools", not
    /// the id) and the display list in Go's listed order.
    #[test]
    fn metadata_matches_go() {
        let meta = HealingPoolsMap.meta();
        assert_eq!(meta.name, "Healing Pools");
        assert_eq!(meta.author, "Battlesnake");
        assert_eq!(
            meta.description,
            "A simple map that spawns fixed single cell hazard areas based on the map size."
        );
        assert_eq!(meta.version, 1);
        assert_eq!(meta.min_players, 1);
        assert_eq!(meta.max_players, 8);
        assert_eq!(
            meta.board_sizes,
            BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19)])
        );
        assert_eq!(meta.tags, &[TAG_HAZARD_PLACEMENT]);
        assert_eq!(
            meta.board_sizes.display_list(),
            ["7x7".to_string(), "11x11".to_string(), "19x19".to_string()]
        );
    }

    /// The pools heal through the SHARED stage with a negative
    /// `hazard_damage_per_turn`, and the health caps at 100 — this map
    /// adds no damage code; it pins the existing `damage_hazards`
    /// behavior for negative values, on hand-built boards with one
    /// pool at `(3,3)` and damage −10:
    ///
    /// - health 50 → reduce → 49 → heal → 59;
    /// - health 95 → 94 → 104, clamped to 100;
    /// - health 1 → 0 → 10, and `eliminate_snakes` leaves it alive
    ///   (hunger-to-zero saved by the heal — the Go stage order);
    /// - food on the pool cancels the heal (stays 49 after damage),
    ///   then `feed_snakes` sets 100.
    #[test]
    fn pools_heal_and_cap_at_100() {
        let damage = StandardSettings {
            food_spawn_chance: 0,
            minimum_food: 0,
            hazard_damage_per_turn: -10,
        };
        let pool = Point::new(3, 3);

        let board = |snake: Snake, food: Vec<Point>| BoardState {
            turn: 1,
            width: 11,
            height: 11,
            food,
            snakes: vec![snake],
            hazards: vec![pool],
        };

        // health 50 on the pool: 49 after hunger, 59 after the heal.
        let mut b = board(snake_at("s0", (3, 3), 50), vec![]);
        reduce_snake_health(&mut b);
        damage_hazards(&mut b, &damage);
        assert_eq!(b.snakes[0].health, 59);
        assert_eq!(b.snakes[0].body.len(), 3, "a heal never grows the snake");

        // health 95: 94 after hunger, 104 clamped to 100.
        let mut b = board(snake_at("s0", (3, 3), 95), vec![]);
        reduce_snake_health(&mut b);
        damage_hazards(&mut b, &damage);
        assert_eq!(b.snakes[0].health, SNAKE_MAX_HEALTH);

        // health 1: 0 after hunger, 10 after the heal, still alive —
        // the heal arrives before the elimination check, as in Go.
        let mut b = board(snake_at("s0", (3, 3), 1), vec![]);
        reduce_snake_health(&mut b);
        assert_eq!(b.snakes[0].health, 0);
        damage_hazards(&mut b, &damage);
        assert_eq!(b.snakes[0].health, 10);
        eliminate_snakes(&mut b).unwrap();
        assert!(
            !b.snakes[0].eliminated_cause.is_eliminated(),
            "hunger-to-zero is saved by the heal, as in Go's stage order"
        );

        // Food on the pool cancels that turn's heal; eating then sets 100.
        let mut b = board(snake_at("s0", (3, 3), 50), vec![pool]);
        reduce_snake_health(&mut b);
        damage_hazards(&mut b, &damage);
        assert_eq!(
            b.snakes[0].health, 49,
            "food on the pool cancels the heal (damage skipped, food wins)"
        );
        feed_snakes(&mut b);
        assert_eq!(b.snakes[0].health, SNAKE_MAX_HEALTH);
        assert!(b.food.is_empty(), "the eaten food is removed");
    }
}
