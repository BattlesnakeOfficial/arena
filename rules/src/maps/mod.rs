//! The map layer (DEV-2147): a registry of game maps with Go's metadata
//! and a hook protocol that runs in Go's per-turn order.
//!
//! A *map* is the board-shaping half of a game (initial layout +
//! per-turn board changes); a *ruleset* is the turn-resolution half
//! (movement, elimination, food eating). `engine_core::GameMode` stays
//! the engine's turn-dispatch source; this registry is the map-ID →
//! metadata + hooks source. The two concepts are orthogonal (a ruleset
//! × a map), as in Go.
//!
//! # Go's per-turn order
//!
//! Go's CLI `createNextBoardState` runs, per turn:
//! 1. map pre-update (`PreUpdateBoard`)
//! 2. the ruleset stages (move/health/feed/eliminate)
//! 3. map post-update (`PostUpdateBoard`)
//! 4. `turn += 1`
//!
//! The [`GameMap`] hooks model exactly those three seams. For
//! `battlesnake play` games whose map comes from the layer
//! (`ResolvedGame.map == Some`, currently the hz maps plus
//! `healing_pools`, `sinkholes`, `solo_maze` and `arcade_maze`), all
//! three hooks
//! are live, in Go's `createNextBoardState` order, via
//! `engine_core::{create_map_game, pre_update_map_turn, advance_map_turn}`.
//! The four legacy maps (standard, royale, empty, snail_mode) still run
//! as engine `GameMode`s (their hook impls are fixture-proven only) —
//! the engine's `apply_turn`/`spawn_food` stay the production pipeline,
//! byte-identical (pinned by the prod-mode game fixtures). Arena's
//! server never runs the hooks; its games (standard/royale/…) take the
//! engine pipeline only — the hz maps here are `battlesnake play`
//! map games, not server modes.
//! The integration test `rules/tests/map_fixtures.rs` proves the hooks
//! against Go fixtures in Go's order.
//!
//! # The RNG-source model
//!
//! Hooks model Go's RNG *source*, not a stream: [`MapSettings`] carries
//! a [`MapRand`] and hooks derive per-call RNGs via `rand_for(turn)` —
//! exactly Go's `settings.GetRand(turn)`. See `rng.rs` for the op-level
//! contract and the stream-preservation rules.
//!
//! # Parity domain
//!
//! Square odd 7–25 boards with up to 16 snakes are the exact-parity
//! surface (1–8 fixed, 9–16 distributed on ≥ 11-wide, random 9–16 on
//! 7-wide — all byte-identical to Go under Min/Max rand); any other
//! board shape places snakes and food randomly, exactly as Go's
//! dispatch does (DEV-2789). More than 16 snakes is `TooManySnakes`
//! here (Go's map-layer `MaxPlayers`), while the rules level keeps no
//! cap — 17 snakes on 7x7 succeed through
//! `rules::board::create_default_board_state`.
//!
//! # Per-board map state
//!
//! Stacked hazards (the same point listed more than once in
//! `hazards`) are supported natively — `hazards` is a `Vec<Point>`,
//! duplicates preserved, and `damage_hazards` applies per entry.
//! `hz_hazard_pits` and `sinkholes` need stacks. No current Go map uses
//! the `Editor.GameState()`/`PointState()` per-board-state API; when a
//! later map needs state beyond hazards, the sanctioned patterns are
//! the snail precedent (bookkeeping as off-board points inside
//! `hazards`, filtered by `BoardState::on_board_hazards`) or adding
//! `map_state`/`point_state` fields to `BoardState` in that map's own
//! task.
//!
//! # Go fixtures
//!
//! `testdata/go-fixtures/` (see its README) is a pinned Go program
//! that runs any Go map for N turns and writes JSON; the integration
//! test `rules/tests/map_fixtures.rs` drives this layer in Go's order
//! against those fixtures.

pub mod arcade_maze;
pub mod castle_wall;
pub mod empty;
pub mod hazard_pits;
pub mod hazards;
pub mod healing_pools;
pub mod helpers;
pub mod meta;
pub mod rivers_and_bridges;
pub mod rng;
pub mod royale;
pub mod sinkholes;
pub mod snail_mode;
pub mod solo_maze;
pub mod standard;

// Re-exports so the layer's public surface is rules::maps::{GameMap,
// MapMeta, BoardSizes, MapSettings, MapRng, MapRand, MinRand, MaxRand}.
pub use meta::{
    BoardSizes, MapMeta, TAG_EXPERIMENTAL, TAG_FOOD_PLACEMENT, TAG_HAZARD_PLACEMENT,
    TAG_SNAKE_PLACEMENT,
};
pub use rng::{MapRand, MapRng, MaxRand, MinRand, shuffle_slice};

use crate::types::{BoardState, RulesError, StandardSettings};

/// Parameters map hooks read — the Rust analogue of Go's `rules.Settings`
/// bag for map-relevant values.
#[derive(Debug, Clone)]
pub struct MapSettings {
    /// Food/hazard parameters, shared with the rules pipeline.
    pub standard: StandardSettings,
    /// Royale shrink cadence (Go `ParamShrinkEveryNTurns`; the CLI's
    /// `--shrinkEveryNTurns` flag, default 25).
    pub shrink_every_n_turns: i32,
    /// RNG source for hook calls — Go's `Settings` rand/seed fields
    /// (`WithRand` / `WithSeed`). Hooks derive per-call RNGs via
    /// `rand_for` exactly as Go calls `settings.GetRand(turn)`.
    pub rand: MapRand,
}

impl MapSettings {
    /// Go's `Settings.GetRand(turn)`: the RNG a hook call at `turn` uses.
    pub fn rand_for(&self, turn: i32) -> Box<dyn MapRng> {
        self.rand.rand_for(turn)
    }
}

/// A registered game map: Go's `maps.GameMap`.
pub trait GameMap: Send + Sync {
    /// Unique identifier — the `-m` value.
    fn id(&self) -> &'static str;
    /// Non-functional metadata (Go `Metadata`).
    fn meta(&self) -> MapMeta;
    /// Generate the initial board: place all snakes, food and hazards
    /// (Go `SetupBoard`). Snakes are placed through Go's
    /// `place_snakes_automatically` dispatch (fixed ≤ 8 on square
    /// boards ≥ 7 wide, distributed 9–16 on square boards ≥ 11 wide,
    /// random otherwise), and more than `MAX_SNAKES` (16) snakes —
    /// Go's map-layer `MaxPlayers` — is `TooManySnakes` before any
    /// RNG use. Derives the RNG via `settings.rand_for(0)`, Go's
    /// `settings.GetRand(0)`.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError>;
    /// Per-turn hook before the ruleset stages (Go `PreUpdateBoard`).
    /// Default: no-op (Go's four maps are no-ops here too). Derives RNG
    /// via `settings.rand_for(board.turn)` if a map needs it.
    fn pre_update_board(
        &self,
        _board: &mut BoardState,
        _settings: &MapSettings,
    ) -> Result<(), RulesError> {
        Ok(())
    }
    /// Per-turn hook after the ruleset stages, BEFORE `board.turn += 1`
    /// (Go `PostUpdateBoard`). Default: no-op.
    fn post_update_board(
        &self,
        _board: &mut BoardState,
        _settings: &MapSettings,
    ) -> Result<(), RulesError> {
        Ok(())
    }
    /// True when this map's own `setup_board` refuses wrong board sizes
    /// and player counts, with Go's text — i.e. when Go's `SetupBoard`
    /// for this map begins with `m.Meta().Validate(...)` (at 87e094e:
    /// `hz_hazard_pits` and the five rivers/islands maps only). When
    /// true, the CLI skips its own snake-count pre-flight for this map
    /// so every refusal is the map's own. **Set this whenever your
    /// `setup_board` starts with `self.meta().validate(...)`** — the
    /// registry drift test
    /// (`owns_player_and_size_refusals_matches_setup_refusals`) fails a
    /// map whose flag and behavior disagree. Default false.
    fn owns_player_and_size_refusals(&self) -> bool {
        false
    }
}

/// All registered maps. Order is the CLI's "valid maps: …" listing
/// order — byte-identical to the pre-DEV-2147 string.
static REGISTRY: &[&dyn GameMap] = &[
    &standard::StandardMap as &dyn GameMap,
    &royale::RoyaleMap as &dyn GameMap,
    &empty::EmptyMap as &dyn GameMap,
    &snail_mode::SnailModeMap as &dyn GameMap,
    &hazards::InnerBorderHazardsMap as &dyn GameMap,
    &hazards::ConcentricRingsHazardsMap as &dyn GameMap,
    &hazards::ColumnsHazardsMap as &dyn GameMap,
    &hazards::SpiralHazardsMap as &dyn GameMap,
    &hazards::ScatterFillMap as &dyn GameMap,
    &hazards::DirectionalExpandingBoxMap as &dyn GameMap,
    &hazards::ExpandingBoxMap as &dyn GameMap,
    &hazards::ExpandingScatterMap as &dyn GameMap,
    &rivers_and_bridges::RiverAndBridgesMediumHazardsMap as &dyn GameMap,
    &rivers_and_bridges::RiverAndBridgesLargeHazardsMap as &dyn GameMap,
    &rivers_and_bridges::RiverAndBridgesExtraLargeHazardsMap as &dyn GameMap,
    &rivers_and_bridges::IslandsAndBridgesMediumHazardsMap as &dyn GameMap,
    &rivers_and_bridges::IslandsAndBridgesLargeHazardsMap as &dyn GameMap,
    &hazard_pits::HazardPitsMap as &dyn GameMap,
    &healing_pools::HealingPoolsMap as &dyn GameMap,
    &sinkholes::SinkholesMap as &dyn GameMap,
    &castle_wall::CastleWallMediumHazardsMap as &dyn GameMap,
    &castle_wall::CastleWallLargeHazardsMap as &dyn GameMap,
    &castle_wall::CastleWallExtraLargeHazardsMap as &dyn GameMap,
    &solo_maze::SoloMazeMap as &dyn GameMap,
    &arcade_maze::ArcadeMazeMap as &dyn GameMap,
];

/// Look up a registered map by ID (Go's `maps.GetMap`).
pub fn get_map(id: &str) -> Option<&'static dyn GameMap> {
    REGISTRY.iter().copied().find(|m| m.id() == id)
}

/// Registered map IDs, in registry (display) order.
pub fn ids() -> Vec<&'static str> {
    REGISTRY.iter().map(|m| m.id()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::meta::BoardSizes;

    #[test]
    fn registry_ids_in_display_order() {
        let ids = ids();
        assert_eq!(
            ids.as_slice(),
            [
                "standard",
                "royale",
                "empty",
                "snail_mode",
                "hz_inner_wall",
                "hz_rings",
                "hz_columns",
                "hz_spiral",
                "hz_scatter",
                "hz_grow_box",
                "hz_expand_box",
                "hz_expand_scatter",
                "hz_rivers_bridges",
                "hz_rivers_bridges_lg",
                "hz_rivers_bridges_xl",
                "hz_islands_bridges",
                "hz_islands_bridges_lg",
                "hz_hazard_pits",
                "healing_pools",
                "sinkholes",
                "hz_castle_wall",
                "hz_castle_wall_lg",
                "hz_castle_wall_xl",
                "solo_maze",
                "arcade_maze"
            ]
        );
        // Unique.
        let unique: std::collections::HashSet<&&str> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn get_map_round_trips_every_id() {
        for id in ids() {
            let map = get_map(id).unwrap_or_else(|| panic!("'{id}' missing from registry"));
            assert_eq!(map.id(), id);
        }
        // `arcade_maze` registered in DEV-2799.
        assert!(get_map("arcade_maze").is_some());
        assert!(get_map("solo_maze").is_some());
        assert!(get_map("wrapped").is_none());
        assert!(get_map("").is_none());
    }

    /// Each map's metadata matches Go's (name, author, description,
    /// version, players, board sizes, tags) — a table test.
    #[test]
    fn map_metadata_matches_go() {
        let expected = [
            (
                "standard",
                "Standard",
                "Battlesnake",
                "Standard snake placement and food spawning",
                2u32,
                1usize,
                16usize,
                BoardSizes::Odd { min: 7, max: 25 },
                &[][..] as &[&str],
            ),
            (
                "royale",
                "Royale",
                "Battlesnake",
                "A map where hazards are generated every N turns",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "empty",
                "Empty",
                "Battlesnake",
                "Default snake placement with no food",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[] as &[&str],
            ),
            (
                "snail_mode",
                "Snail Mode",
                "coreyja and jlafayette",
                "Snakes leave behind a trail of hazards",
                1,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_EXPERIMENTAL, meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_inner_wall",
                "hz_inner_wall",
                "Battlesnake",
                "Creates a static map on turn 0 that is a 1-square wall of hazard that is inset 2 squares from the edge of the board",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_rings",
                "hz_rings",
                "Battlesnake",
                "Creates a static map where there are rings of hazard sauce starting from the center with a 1 square space between the rings that has no sauce",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_columns",
                "hz_columns",
                "Battlesnake",
                "Creates a static map on turn 0 that fills in odd squares, i.e. (1,1), (1,3), (3,3) ... with hazard sauce",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_spiral",
                "hz_spiral",
                "altersaddle",
                "Generates a dynamic hazard map that grows in a spiral pattern clockwise from a random point on\n the map. Each 2 turns a new hazard square is added to the map",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_scatter",
                "hz_scatter",
                "", // Go's Metadata.Author zero value
                "Fills the entire board with hazard squares that are set to appear on regular turn schedule. Each square is picked at random.",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_grow_box",
                "hz_grow_box",
                "",
                "Creates an area of hazard that expands from a point with one random side growing on a turn schedule.",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_expand_box",
                "hz_expand_box",
                "",
                "Generates an area of hazard that expands from a random point on the board outward in concentric rings on a periodic turn schedule.",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_expand_scatter",
                "hz_expand_scatter",
                "",
                "Builds an expanding hazard area that grows from a central point in rings that are randomly filled in on a regular turn schedule.",
                2,
                1,
                16,
                BoardSizes::Odd { min: 7, max: 25 },
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_hazard_pits",
                "hz_hazard_pits",
                "Battlesnake",
                "A map that that fills in grid-like pattern of squares with pits filled with hazard sauce. Every N turns the pits will fill with another layer of sauce up to a maximum of 4 layers which last a few cycles, then the pits drain and the pattern repeats",
                1,
                0,
                4,
                BoardSizes::Fixed(&[(11, 11)]),
                &[
                    meta::TAG_FOOD_PLACEMENT,
                    meta::TAG_HAZARD_PLACEMENT,
                    meta::TAG_SNAKE_PLACEMENT,
                ] as &[&str],
            ),
            (
                "healing_pools",
                "Healing Pools",
                "Battlesnake",
                "A simple map that spawns fixed single cell hazard areas based on the map size.",
                1,
                1,
                8,
                BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19)]),
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "sinkholes",
                "Sinkholes",
                "Battlesnake",
                "Spawns a rounded sinkhole on the board that grows every N turns, layering additional hazard squares over previously spawned ones.",
                1,
                1,
                8,
                BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19)]),
                &[meta::TAG_HAZARD_PLACEMENT] as &[&str],
            ),
            (
                "hz_castle_wall",
                "hz_castle_wall",
                "bcambl",
                "Wall of hazards around the board with dangerous bridges",
                1,
                1,
                8,
                BoardSizes::Fixed(&[(11, 11)]),
                &[
                    meta::TAG_FOOD_PLACEMENT,
                    meta::TAG_HAZARD_PLACEMENT,
                    meta::TAG_SNAKE_PLACEMENT,
                ] as &[&str],
            ),
            (
                "hz_castle_wall_lg",
                "hz_castle_wall_lg",
                "bcambl",
                "Wall of hazards around the board with dangerous bridges",
                1,
                1,
                8,
                BoardSizes::Fixed(&[(19, 19)]),
                &[
                    meta::TAG_FOOD_PLACEMENT,
                    meta::TAG_HAZARD_PLACEMENT,
                    meta::TAG_SNAKE_PLACEMENT,
                ] as &[&str],
            ),
            (
                "hz_castle_wall_xl",
                "hz_castle_wall_xl",
                "bcambl",
                "Wall of hazards around the board with dangerous bridges",
                1,
                1,
                12,
                BoardSizes::Fixed(&[(25, 25)]),
                &[
                    meta::TAG_FOOD_PLACEMENT,
                    meta::TAG_HAZARD_PLACEMENT,
                    meta::TAG_SNAKE_PLACEMENT,
                ] as &[&str],
            ),
            (
                "solo_maze",
                "Solo Maze",
                "coreyja",
                "Solo Maze where you need to find the food",
                1,
                1,
                1,
                BoardSizes::Fixed(&[(7, 7), (11, 11), (19, 19), (19, 21), (25, 25)]),
                &[
                    meta::TAG_EXPERIMENTAL,
                    meta::TAG_FOOD_PLACEMENT,
                    meta::TAG_HAZARD_PLACEMENT,
                    meta::TAG_SNAKE_PLACEMENT,
                ] as &[&str],
            ),
            (
                "arcade_maze",
                "Arcade Maze",
                "Battlesnake",
                "Generic arcade maze map with deadly hazard walls.",
                1,
                1,
                6,
                BoardSizes::Fixed(&[(19, 21)]),
                &[
                    meta::TAG_FOOD_PLACEMENT,
                    meta::TAG_HAZARD_PLACEMENT,
                    meta::TAG_SNAKE_PLACEMENT,
                ] as &[&str],
            ),
        ];

        for (id, name, author, description, version, min_players, max_players, sizes, tags) in
            expected
        {
            let map = get_map(id).unwrap();
            let m = map.meta();
            assert_eq!(m.name, name, "{id}: name");
            assert_eq!(m.author, author, "{id}: author");
            assert_eq!(m.description, description, "{id}: description");
            assert_eq!(m.version, version, "{id}: version");
            assert_eq!(m.min_players, min_players, "{id}: min_players");
            assert_eq!(m.max_players, max_players, "{id}: max_players");
            assert_eq!(m.board_sizes, sizes, "{id}: board_sizes");
            assert_eq!(m.tags, tags, "{id}: tags");
        }
    }

    /// Dispatch through the layer: 12 snake IDs on 11x11 place all 12
    /// (distributed path); 9–16 snake IDs on 7x7 place too (random
    /// placement — DEV-2789 flipped the old refusal); 17 is the map
    /// layer's `MaxPlayers` cap, `TooManySnakes`.
    #[test]
    fn setup_board_dispatches_through_the_layer() {
        let settings = MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand: MapRand::Min,
        };

        let ids: Vec<String> = (0..12).map(|i| format!("s{i}")).collect();
        let board = get_map("standard")
            .unwrap()
            .setup_board(11, 11, &ids, &settings)
            .unwrap();
        assert_eq!(board.snakes.len(), 12);

        let ids: Vec<String> = (0..9).map(|i| format!("s{i}")).collect();
        let board = get_map("standard")
            .unwrap()
            .setup_board(7, 7, &ids, &settings)
            .unwrap();
        assert_eq!(board.snakes.len(), 9);

        let ids: Vec<String> = (0..16).map(|i| format!("s{i}")).collect();
        let board = get_map("empty")
            .unwrap()
            .setup_board(7, 7, &ids, &settings)
            .unwrap();
        assert_eq!(board.snakes.len(), 16);

        let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
        let err = get_map("standard")
            .unwrap()
            .setup_board(7, 7, &ids, &settings)
            .unwrap_err();
        assert_eq!(err, crate::types::RulesError::TooManySnakes);
    }

    /// The map layer's 16 cap (Go's `MaxPlayers`): every registered map
    /// refuses 17 snakes with a player-count error — while the rules
    /// level, `create_default_board_state` with the same 17 on 7x7, is
    /// `Ok` (random placement has no cap; capacity 24 ≥ 17). The two
    /// layers must keep disagreeing: the cap belongs to the map/CLI,
    /// not the rules. Maps that own their refusals
    /// (`owns_player_and_size_refusals` — the rivers/islands maps) enforce
    /// their own smaller `MaxPlayers` through `Meta().Validate`'s
    /// players text instead, at their own supported size (Go's exact
    /// behavior — their `SetupBoard` validates size before count, so
    /// 7x7 would report the size text, not the cap). The
    /// flag-false castle_wall maps check `IsAllowable` before the count
    /// too (Go's order), so at 7x7 they report their own size text —
    /// the probe below keeps 7x7 only for maps whose 1-snake 7x7 setup
    /// is `Ok`, and falls back to the map's own size (asserting the
    /// 7x7 text is exactly Go's) for maps like castle_wall. The
    /// flag-false solo_maze map checks its one-snake count before
    /// anything else, so 17 snakes on it report the map's own
    /// "exactly one snake" text rather than the cap — Go's order, not
    /// a bug (DEV-2800). The flag-false arcade_maze map (DEV-2799) has
    /// no square size at all: its 7x7 probe is pinned to its own size
    /// text (Go's capital X — never case-folded), and 17 snakes are
    /// probed at its one fixed 19x21, where the size passes first and
    /// its own 6-player cap surfaces as `TooManySnakes` (Go's order).
    #[test]
    fn map_layer_caps_sixteen_but_rules_level_does_not() {
        let settings = MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand: MapRand::Min,
        };
        let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();

        for map in REGISTRY {
            let err = map.setup_board(7, 7, &ids, &settings).unwrap_err();
            if map.owns_player_and_size_refusals() {
                // Go's exact behavior at 7x7: `SetupBoard` validates size
                // before count, so the size text is what surfaces — not
                // the players text, not `TooManySnakes`.
                assert_eq!(
                    err.to_string(),
                    format!(
                        "This map can only be played on these board sizes: {}",
                        map.meta().board_sizes.display_list().join(", ")
                    ),
                    "{}: 17 snakes on 7x7",
                    map.id()
                );
                let size = (3..=27)
                    .find(|&s| map.meta().validate(s, s, 1).is_ok())
                    .expect("every registered map supports a square size");
                let err = map.setup_board(size, size, &ids, &settings).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!(
                        "This map can only be played with {}-{} players",
                        map.meta().min_players,
                        map.meta().max_players
                    ),
                    "{}: 17 snakes at {size}x{size}",
                    map.id()
                );
            } else {
                // Go's castle_wall `SetupBoard` checks `IsAllowable`
                // BEFORE the count, so at 7x7 its own size text
                // surfaces — correct per Go's order, but not the cap.
                // Keep the 7x7 probe whenever a 1-snake 7x7 setup is
                // `Ok` (every map registered before castle_wall);
                // otherwise pin the 7x7 text to Go's exact size error
                // (arcade_maze's carries Go's capital X) and probe 17
                // snakes at the map's own size — a square size when
                // one accepts 1 snake, else the map's single fixed
                // size (arcade_maze has no square size at all).
                let one = vec!["s0".to_string()];
                let probe = if map.setup_board(7, 7, &one, &settings).is_ok() {
                    (7, 7)
                } else {
                    let (w, h) = match map.meta().board_sizes {
                        BoardSizes::Fixed(sizes) if sizes.len() == 1 => sizes[0],
                        _ => panic!("{}: the 7x7 fallback needs a single fixed size", map.id()),
                    };
                    let expected_7x7 = if map.id() == "arcade_maze" {
                        "This map can only be played on a 19X21 board".to_string()
                    } else {
                        format!("This map can only be played on a {}x{} board", w, h)
                    };
                    assert_eq!(
                        err.to_string(),
                        expected_7x7,
                        "{}: 17 snakes on 7x7 reports the size, not the cap (Go's order)",
                        map.id()
                    );
                    (3..=27)
                        .find_map(|s| {
                            map.setup_board(s, s, &one, &settings)
                                .is_ok()
                                .then_some((s, s))
                        })
                        .unwrap_or((w, h))
                };
                let err = map
                    .setup_board(probe.0, probe.1, &ids, &settings)
                    .unwrap_err();
                if map.id() == "solo_maze" {
                    // Go's `SetupBoard` checks the one-snake count
                    // FIRST, so 17 snakes report the map's own text,
                    // not the cap — Go's order, not a bug.
                    assert_eq!(
                        err.to_string(),
                        "This map requires exactly one snake",
                        "{}: 17 snakes at {}x{}",
                        map.id(),
                        probe.0,
                        probe.1
                    );
                } else {
                    assert_eq!(
                        err,
                        crate::types::RulesError::TooManySnakes,
                        "{}: 17 snakes at {}x{}",
                        map.id(),
                        probe.0,
                        probe.1
                    );
                }
            }
        }

        let mut rng = crate::maps::MinRand;
        let board = crate::board::create_default_board_state(&mut rng, 7, 7, &ids)
            .expect("rules level has no 16 cap");
        assert_eq!(board.snakes.len(), 17);
    }

    /// The 12-snake distributed grid on 11x11: heads on Go's grid
    /// `{1, 4, 6, 9}` (h_offset = 5/3 = 1, quad_h_space - h_offset = 4;
    /// mirrors give 6 and 9).
    #[test]
    fn twelve_snakes_land_on_go_grid() {
        let settings = MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand: MapRand::Min,
        };
        let ids: Vec<String> = (0..12).map(|i| format!("s{i}")).collect();
        let board = get_map("standard")
            .unwrap()
            .setup_board(11, 11, &ids, &settings)
            .unwrap();

        let grid: std::collections::BTreeSet<i32> =
            board.snakes.iter().map(|s| s.head().x).collect();
        assert_eq!(grid, [1, 4, 6, 9].into_iter().collect());
        let grid: std::collections::BTreeSet<i32> =
            board.snakes.iter().map(|s| s.head().y).collect();
        assert_eq!(grid, [1, 4, 6, 9].into_iter().collect());
    }

    /// Flag/behavior drift test: for every registered map, the flag
    /// must agree with `setup_board`'s actual refusal behavior on two
    /// probes, derived from the map's own metadata (never
    /// hard-coded):
    ///
    /// - **Size probe:** at the first square size in 3..=27 that
    ///   `Meta().Validate` refuses, `setup_board` with one snake
    ///   errors with validate's exact size text iff
    ///   `owns_player_and_size_refusals()` (flag-false maps don't
    ///   validate size — e.g. standard places 1 snake on 3x3 fine).
    /// - **Count probe:** at a supported size (the first validating
    ///   square size; a `Fixed` map with no square size uses its first
    ///   listed size) with `max_players + 1`
    ///   snakes (or `min_players − 1` when max is 0/limitless; none
    ///   when both are 0/limitless — `hz_hazard_pits`'s MinPlayers 0
    ///   made the old 0-snake-only shape unable to see its refusal),
    ///   `setup_board` errors with validate's exact players text iff
    ///   the flag. Flag-false maps refuse `MAX_SNAKES + 1` with
    ///   `too many snakes for fixed start positions` — different text,
    ///   so the matcher discriminates.
    ///
    /// The exact-text matchers can't false-match each other (the size
    /// text starts "can only be played on these board sizes", the
    /// players text "can only be played with").
    #[test]
    fn owns_player_and_size_refusals_matches_setup_refusals() {
        let settings = MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand: MapRand::Min,
        };

        for map in REGISTRY {
            let meta = map.meta();
            let id = map.id();
            let flag = map.owns_player_and_size_refusals();

            // A supported size must exist — the square search first,
            // else the map's first listed size (a `Fixed` map with no
            // square size, like arcade_maze). A map with neither must
            // update this test deliberately.
            let supported = (3..=27)
                .find_map(|s| meta.validate(s, s, 1).is_ok().then_some((s, s)))
                .unwrap_or_else(|| {
                    let (sw, sh) = match meta.board_sizes {
                        BoardSizes::Fixed(sizes) => sizes[0],
                        _ => panic!(
                            "{id}: no square size in 3..=27 and no fixed sizes — a future \
                             map that supports neither must update this test deliberately"
                        ),
                    };
                    (sw, sh)
                });

            // Size probe (skipped only for a map no square size refuses
            // — no `BoardSizes::Any` maps are registered).
            if let Some(refused) = (3..=27).find(|&n| meta.validate(n, n, 1).is_err()) {
                let one = vec!["s0".to_string()];
                let size_text = format!(
                    "This map can only be played on these board sizes: {}",
                    meta.board_sizes.display_list().join(", ")
                );
                let result = map.setup_board(refused, refused, &one, &settings);
                let refused_with_size_text =
                    matches!(&result, Err(e) if e.to_string() == size_text);
                assert_eq!(
                    refused_with_size_text,
                    flag,
                    "{id}: flag ({flag}) and setup behavior disagree — 1 snake at \
                     {refused}x{refused} gives {:?}",
                    result.err().map(|e| e.to_string())
                );
            }

            // Count probe: max+1, or min−1 when max is limitless, or
            // none when both are.
            let count = if meta.max_players != 0 {
                Some(meta.max_players + 1)
            } else if meta.min_players != 0 {
                Some(meta.min_players - 1)
            } else {
                None
            };
            if let Some(count) = count {
                let ids: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
                let players_text = format!(
                    "This map can only be played with {}-{} players",
                    meta.min_players, meta.max_players
                );
                let result = map.setup_board(supported.0, supported.1, &ids, &settings);
                let refused_with_players_text =
                    matches!(&result, Err(e) if e.to_string() == players_text);
                assert_eq!(
                    refused_with_players_text,
                    flag,
                    "{id}: flag ({flag}) and setup behavior disagree — {count} snakes at \
                     {}x{} gives {:?}",
                    supported.0,
                    supported.1,
                    result.err().map(|e| e.to_string())
                );
            }
        }
    }
}
