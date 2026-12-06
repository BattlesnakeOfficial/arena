//! Resolving `-g`/`-m` flags to an arena game mode, plus `play`'s input
//! validation (snake count, name/URL pairing, numeric flags).
//!
//! Maps resolve through `rules::maps` (DEV-2147): the registered maps
//! (`battlesnake map list`), and an unregistered map is a
//! map error — `map 'X' isn't available yet` — not a pair error, so the
//! message never blames a gametype the user didn't mispair. Every other
//! rejection says the combination "isn't available yet" and lists the
//! valid values — except the snake-count ceiling, which carries Go's own
//! `ErrorTooManySnakes` text — the Go CLI silently fell back to standard;
//! this CLI (which runs arena's seven modes, not Go's full surface) refuses
//! instead.
//!
//! Board sizes are NOT validated: the engine picks placement exactly as
//! Go does (any `-W`/`-H`); only snake counts are pre-checked against the
//! board shape.

use color_eyre::eyre::{Result, eyre};

use rules::{BOARD_SIZE_SMALL, MAX_SNAKES};

use crate::play::SnakeSpec;

/// A resolved game: the internal engine mode plus the public wire pair.
///
/// The wire pair is carried separately from the mode because requests send
/// what the *user asked for*, not what the mode maps to: `-g royale -m royale`
/// and `-g standard -m royale` are both Royale internally, but they send
/// different `ruleset.name` values (see `resolve_mode`'s table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGame {
    pub mode: engine_core::GameMode,
    pub wire_ruleset: String,
    pub wire_map: String,
    /// The registered map whose `setup_board` builds the initial board
    /// (the `-m hz_*` map games). `None` for every row whose behavior
    /// lives in `GameMode` (the engine-built board). `run_game`
    /// dispatches game construction on this field.
    pub map: Option<&'static str>,
}

const VALID_GAMETYPES: &str =
    "standard, solo, royale, constrictor, snail_mode, wrapped, wrapped_constrictor";

/// The registry's map IDs in display order — the "valid maps" listing
/// every map error carries. Registry order keeps the string byte-
/// identical to the pre-DEV-2147 `VALID_MAPS` const.
fn valid_maps() -> String {
    rules::maps::ids().join(", ")
}

/// Resolve the `-g`/`-m` flag pair to a mode + wire pair.
///
/// Accepted combinations (anything else is an error — never a silent
/// standard fallback like the Go CLI):
///
/// | `-g` | `-m` | mode | wire ruleset | wire map |
/// |---|---|---|---|---|
/// | `standard` (default) | `standard` (default) | Standard | `standard` | `standard` |
/// | `solo` | omitted / `standard` | Solo | `solo` | `standard` |
/// | `royale` | omitted / `royale` | Royale | `royale` | `royale` |
/// | `standard` | `royale` | Royale | `standard` | `royale` |
/// | `constrictor` | omitted / `empty` | Constrictor | `constrictor` | `empty` |
/// | `wrapped` | omitted / `standard` | Wrapped | `wrapped` | `standard` |
/// | `wrapped_constrictor` | omitted / `empty` | WrappedConstrictor | `wrapped_constrictor` | `empty` |
/// | `standard` | `snail_mode` | SnailMode | `standard` | `snail_mode` |
/// | `snail_mode` | omitted / `snail_mode` | SnailMode | `standard` | `snail_mode` |
/// | `standard` | `hz_inner_wall` | Standard (map game) | `standard` | `hz_inner_wall` |
/// | `standard` | `hz_rings` | Standard (map game) | `standard` | `hz_rings` |
/// | `standard` | `hz_columns` | Standard (map game) | `standard` | `hz_columns` |
/// | `standard` | `hz_spiral` | Standard (map game) | `standard` | `hz_spiral` |
/// | `standard` | `hz_scatter` | Standard (map game) | `standard` | `hz_scatter` |
/// | `standard` | `hz_grow_box` | Standard (map game) | `standard` | `hz_grow_box` |
/// | `standard` | `hz_expand_box` | Standard (map game) | `standard` | `hz_expand_box` |
/// | `standard` | `hz_expand_scatter` | Standard (map game) | `standard` | `hz_expand_scatter` |
/// | `standard` | `hz_rivers_bridges` | Standard (map game) | `standard` | `hz_rivers_bridges` |
/// | `standard` | `hz_rivers_bridges_lg` | Standard (map game) | `standard` | `hz_rivers_bridges_lg` |
/// | `standard` | `hz_rivers_bridges_xl` | Standard (map game) | `standard` | `hz_rivers_bridges_xl` |
/// | `standard` | `hz_islands_bridges` | Standard (map game) | `standard` | `hz_islands_bridges` |
/// | `standard` | `hz_islands_bridges_lg` | Standard (map game) | `standard` | `hz_islands_bridges_lg` |
/// | `standard` | `hz_hazard_pits` | Standard (map game) | `standard` | `hz_hazard_pits` |
/// | `standard` | `healing_pools` | Standard (map game) | `standard` | `healing_pools` |
/// | `standard` | `sinkholes` | Standard (map game) | `standard` | `sinkholes` |
/// | `standard` | `hz_castle_wall` | Standard (map game) | `standard` | `hz_castle_wall` |
/// | `standard` | `hz_castle_wall_lg` | Standard (map game) | `standard` | `hz_castle_wall_lg` |
/// | `standard` | `hz_castle_wall_xl` | Standard (map game) | `standard` | `hz_castle_wall_xl` |
/// | `standard` | `solo_maze` | Standard (map game) | `standard` | `solo_maze` |
/// | `standard` | `arcade_maze` | Standard (map game) | `standard` | `arcade_maze` |
pub fn resolve_mode(gametype: &str, map: Option<&str>) -> Result<ResolvedGame> {
    let unknown_gametype = |g: &str| {
        eyre!("game type '{g}' isn't available yet (valid game types: {VALID_GAMETYPES})")
    };
    let invalid_pair = |m: &str| {
        eyre!(
            "game type '{gametype}' with map '{m}' isn't available yet \
             (valid game types: {VALID_GAMETYPES}; valid maps: {})",
            valid_maps()
        )
    };

    // An unregistered map is a pure map error, checked before the pair
    // logic — never the misleading "game type 'standard' with map 'X'"
    // this used to print. Registered maps in invalid pairs keep the
    // pair message (today's behavior).
    if let Some(m) = map
        && rules::maps::get_map(m).is_none()
    {
        return Err(eyre!(
            "map '{m}' isn't available yet (valid maps: {})",
            valid_maps()
        ));
    }

    let resolved = match (gametype, map) {
        ("standard", None) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "standard".into(),
            map: None,
        },
        ("standard", Some("standard")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "standard".into(),
            map: None,
        },
        // The classic combination the starter READMEs use: `-g solo` with no
        // map (or the default map).
        ("solo", None) | ("solo", Some("standard")) => ResolvedGame {
            mode: engine_core::GameMode::Solo,
            wire_ruleset: "solo".into(),
            wire_map: "standard".into(),
            map: None,
        },
        // Arena's Royale always has hazards. The Go CLI ran royale without
        // hazards here because Go derives hazards from the map (its `-m`
        // defaults to "standard"); this CLI deliberately diverges.
        ("royale", None) | ("royale", Some("royale")) => ResolvedGame {
            mode: engine_core::GameMode::Royale,
            wire_ruleset: "royale".into(),
            wire_map: "royale".into(),
            map: None,
        },
        // Go-syntax Royale: the royale map on the standard ruleset.
        ("standard", Some("royale")) => ResolvedGame {
            mode: engine_core::GameMode::Royale,
            wire_ruleset: "standard".into(),
            wire_map: "royale".into(),
            map: None,
        },
        ("constrictor", None) | ("constrictor", Some("empty")) => ResolvedGame {
            mode: engine_core::GameMode::Constrictor,
            wire_ruleset: "constrictor".into(),
            wire_map: "empty".into(),
            map: None,
        },
        // Wrapped: the board edges wrap (Go's `wrapped` ruleset, the 2022
        // tournament mode). Pairs with the standard map only.
        ("wrapped", None) | ("wrapped", Some("standard")) => ResolvedGame {
            mode: engine_core::GameMode::Wrapped,
            wire_ruleset: "wrapped".into(),
            wire_map: "standard".into(),
            map: None,
        },
        // Wrapped constrictor: wrapping edges plus constrictor's
        // no-food/always-grow stages; the `empty` map, like constrictor.
        ("wrapped_constrictor", None) | ("wrapped_constrictor", Some("empty")) => ResolvedGame {
            mode: engine_core::GameMode::WrappedConstrictor,
            wire_ruleset: "wrapped_constrictor".into(),
            wire_map: "empty".into(),
            map: None,
        },
        // Snail Mode was a community map on the standard ruleset, so it
        // announces itself as exactly that — both here and via -g snail_mode.
        ("snail_mode", None) | ("snail_mode", Some("snail_mode")) => ResolvedGame {
            mode: engine_core::GameMode::SnailMode,
            wire_ruleset: "standard".into(),
            wire_map: "snail_mode".into(),
            map: None,
        },
        ("standard", Some("snail_mode")) => ResolvedGame {
            mode: engine_core::GameMode::SnailMode,
            wire_ruleset: "standard".into(),
            wire_map: "snail_mode".into(),
            map: None,
        },
        // The static hazard-map family (DEV-2791): the standard ruleset
        // with the map layer driving board setup. Hazards are laid once
        // at setup and never change; per-turn behavior is the standard
        // pipeline's. One row per map id covers `-g standard` (explicit
        // or omitted — clap defaults `-g` to "standard"); the literals
        // keep `map` a `&'static str` (the registry's id).
        ("standard", Some("hz_inner_wall")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_inner_wall".into(),
            map: Some("hz_inner_wall"),
        },
        ("standard", Some("hz_rings")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_rings".into(),
            map: Some("hz_rings"),
        },
        ("standard", Some("hz_columns")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_columns".into(),
            map: Some("hz_columns"),
        },
        // The dynamic hazard maps (DEV-2792): same shape as the static
        // rows — the standard ruleset with the map layer driving setup
        // and the per-turn hooks (the spiral grows one hazard every 3
        // turns from turn 3; the scatter reveals one cell every 2 turns
        // from turn 2). Neither map calls `Meta().Validate`, so the
        // CLI's snake-count pre-flight stays on for them.
        ("standard", Some("hz_spiral")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_spiral".into(),
            map: Some("hz_spiral"),
        },
        ("standard", Some("hz_scatter")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_scatter".into(),
            map: Some("hz_scatter"),
        },
        // The growing hazard map (DEV-2793): same shape as the static
        // rows — the standard ruleset with the map layer driving setup
        // and the per-turn hooks (the box grows one random side every
        // 12 turns from turn 1). grow never calls `Meta().Validate`, so
        // the CLI's snake-count pre-flight stays on for it.
        ("standard", Some("hz_grow_box")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_grow_box".into(),
            map: Some("hz_grow_box"),
        },
        // The expanding hazard maps (DEV-2815): same shape as the grow
        // row — the standard ruleset with the map layer driving setup
        // and the per-turn hooks (the box adds one full concentric
        // ring every 20 turns from turn 1; the scatter one cell every
        // 2). Neither map calls `Meta().Validate`, so the CLI's
        // snake-count pre-flight stays on for them.
        ("standard", Some("hz_expand_box")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_expand_box".into(),
            map: Some("hz_expand_box"),
        },
        ("standard", Some("hz_expand_scatter")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_expand_scatter".into(),
            map: Some("hz_expand_scatter"),
        },
        // The rivers-and-bridges fixed-layout maps (DEV-2797): same
        // shape as the static hz rows — the standard ruleset with the
        // map layer driving setup and per-turn food (never
        // `spawn_food`). These maps own their size/player refusals
        // (Go's `Meta().Validate`), so the CLI's snake-count pre-flight
        // skips them (see `validate`).
        ("standard", Some("hz_rivers_bridges")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_rivers_bridges".into(),
            map: Some("hz_rivers_bridges"),
        },
        ("standard", Some("hz_rivers_bridges_lg")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_rivers_bridges_lg".into(),
            map: Some("hz_rivers_bridges_lg"),
        },
        ("standard", Some("hz_rivers_bridges_xl")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_rivers_bridges_xl".into(),
            map: Some("hz_rivers_bridges_xl"),
        },
        // The islands-and-bridges fixed-layout maps (DEV-2798): same
        // shape as the rivers rows — the standard ruleset with the map
        // layer driving setup and per-turn food (never `spawn_food`).
        // These maps own their size/player refusals (Go's
        // `Meta().Validate`), so the CLI's snake-count pre-flight skips
        // them (see `validate`).
        ("standard", Some("hz_islands_bridges")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_islands_bridges".into(),
            map: Some("hz_islands_bridges"),
        },
        ("standard", Some("hz_islands_bridges_lg")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_islands_bridges_lg".into(),
            map: Some("hz_islands_bridges_lg"),
        },
        // The hazard-pits map (DEV-2794): same shape as the islands
        // rows — the standard ruleset with the map layer driving setup
        // and the per-turn hooks (the pit fill/drain cycle). This map
        // owns its size/player refusals (Go's `Meta().Validate`), so
        // the CLI's snake-count pre-flight skips it (see `validate`).
        ("standard", Some("hz_hazard_pits")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_hazard_pits".into(),
            map: Some("hz_hazard_pits"),
        },
        // The healing pools map (DEV-2795): the standard ruleset with
        // the map layer driving setup and the per-turn hooks (the
        // periodic pool removal). Go's `SetupBoard` never calls
        // `Meta().Validate`, so the CLI's snake-count pre-flight still
        // runs for it (see `validate`) and its size refusal is its own
        // text, delivered only after a successful standard setup.
        ("standard", Some("healing_pools")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "healing_pools".into(),
            map: Some("healing_pools"),
        },
        // The sinkholes map (DEV-2796): the standard ruleset with the
        // map layer driving setup and the per-turn hooks (a stacked
        // hazard sinkhole growing from the centre every
        // --shrinkEveryNTurns turns, 10 when <= 0). Go's `SetupBoard`
        // never calls `Meta().Validate`, so the CLI's snake-count
        // pre-flight still runs for it (see `validate`) — any size and
        // up to 16 snakes run, exactly as in Go.
        ("standard", Some("sinkholes")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "sinkholes".into(),
            map: Some("sinkholes"),
        },
        // The castle_wall fixed-layout maps (DEV-2148): the standard
        // ruleset with the map layer driving setup (the map's own size
        // and player-count refusals, its stacked hazard wall, its
        // shuffled fixed starts) and per-turn food through DEV-2806's
        // hook loop (the turn-10 start, one add per turn, the cap).
        // Go's `SetupBoard` never calls `Meta().Validate` — its size
        // text is its own — so the CLI's snake-count pre-flight stays
        // on for these maps (see `validate`). Other game types,
        // `-g wrapped` included, are DEV-2814.
        ("standard", Some("hz_castle_wall")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_castle_wall".into(),
            map: Some("hz_castle_wall"),
        },
        ("standard", Some("hz_castle_wall_lg")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_castle_wall_lg".into(),
            map: Some("hz_castle_wall_lg"),
        },
        ("standard", Some("hz_castle_wall_xl")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "hz_castle_wall_xl".into(),
            map: Some("hz_castle_wall_xl"),
        },
        // Solo Maze (DEV-2800): the standard ruleset with the map layer
        // driving setup and every turn — one snake only (the map's
        // own setup refusal); a one-snake game already gets Go's solo
        // game-over via run_game's #147 override. Other game types,
        // `-g solo` included, are DEV-2814.
        // Rejected until DEV-2814 pairs map-layer maps with every game type; DEV-2814 flips these rows.
        ("standard", Some("solo_maze")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "solo_maze".into(),
            map: Some("solo_maze"),
        },
        // arcade_maze (DEV-2799): a fixed 19x21 maze; the map layer owns
        // setup and food through DEV-2806's hook loop. `-g wrapped`
        // pairing is DEV-2814.
        ("standard", Some("arcade_maze")) => ResolvedGame {
            mode: engine_core::GameMode::Standard,
            wire_ruleset: "standard".into(),
            wire_map: "arcade_maze".into(),
            map: Some("arcade_maze"),
        },
        (g, Some(m))
            if [
                "standard",
                "solo",
                "royale",
                "constrictor",
                "snail_mode",
                "wrapped",
                "wrapped_constrictor",
            ]
            .contains(&g) =>
        {
            return Err(invalid_pair(m));
        }
        (g, _) => return Err(unknown_gametype(g)),
    };
    Ok(resolved)
}

/// Validate a resolved mode's snake count against Go's limits: at least
/// one snake, Solo takes exactly one, more than 16 anywhere is Go's
/// `ErrorTooManySnakes` (the standard map's MaxPlayers=16 cap — Go's map
/// layer, mirrored here), and more than 8 on square boards under
/// [`BOARD_SIZE_SMALL`] wide is the same error (Go's
/// `PlaceSnakesAutomatically`). Everything else passes validation;
/// boards too small for the count fail at game creation with
/// `NoRoomForSnake` (surfaced as the engine's context line — see the
/// README's compatibility section).
pub fn validate_snake_count(
    resolved: &ResolvedGame,
    board_width: i32,
    board_height: i32,
    count: usize,
) -> Result<()> {
    match (count, resolved.mode) {
        (0, _) => Err(eyre!("At least one battlesnake is required for a game")),
        (1, _) => Ok(()),
        (n, engine_core::GameMode::Solo) if n > 1 => {
            Err(eyre!("Solo games require exactly one battlesnake"))
        }
        (n, _)
            if n > MAX_SNAKES
                || (n > 8 && board_width == board_height && board_width < BOARD_SIZE_SMALL) =>
        {
            Err(eyre!("too many snakes for fixed start positions"))
        }
        _ => Ok(()),
    }
}

/// Pair `-n`/`-u` lists by position. A name with no URL is Go's error; a URL
/// with no name draws from the generated-name pool (see `names.rs`).
///
/// `namer` is injected so tests don't drain the process-global pool.
pub fn pair_snakes(
    names: &[String],
    urls: &[String],
    mut namer: impl FnMut() -> String,
) -> Result<Vec<SnakeSpec>> {
    if names.len() > urls.len() {
        // Go reports the first name without a URL.
        return Err(eyre!(
            "URL for name {} is missing",
            names[urls.len().min(names.len() - 1)]
        ));
    }
    let mut snakes = Vec::with_capacity(urls.len());
    for (i, url) in urls.iter().enumerate() {
        let name = match names.get(i) {
            Some(name) => name.clone(),
            None => namer(),
        };
        snakes.push(SnakeSpec {
            name,
            url: url.clone(),
        });
    }
    Ok(snakes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_core::GameMode;

    fn resolve(g: &str, m: Option<&str>) -> ResolvedGame {
        resolve_mode(g, m).unwrap()
    }

    /// All accepted (-g, -m) combinations and their wire pairs + map
    /// routing (the `hz_*` rows resolve to map games; every other row
    /// keeps the engine-built board).
    #[test]
    fn accepted_combinations_resolve_with_the_right_wire_pair() {
        let expected = [
            (
                "standard",
                None,
                GameMode::Standard,
                "standard",
                "standard",
                None,
            ),
            (
                "standard",
                Some("standard"),
                GameMode::Standard,
                "standard",
                "standard",
                None,
            ),
            ("solo", None, GameMode::Solo, "solo", "standard", None),
            (
                "solo",
                Some("standard"),
                GameMode::Solo,
                "solo",
                "standard",
                None,
            ),
            ("royale", None, GameMode::Royale, "royale", "royale", None),
            (
                "royale",
                Some("royale"),
                GameMode::Royale,
                "royale",
                "royale",
                None,
            ),
            (
                "standard",
                Some("royale"),
                GameMode::Royale,
                "standard",
                "royale",
                None,
            ),
            (
                "constrictor",
                None,
                GameMode::Constrictor,
                "constrictor",
                "empty",
                None,
            ),
            (
                "constrictor",
                Some("empty"),
                GameMode::Constrictor,
                "constrictor",
                "empty",
                None,
            ),
            (
                "snail_mode",
                None,
                GameMode::SnailMode,
                "standard",
                "snail_mode",
                None,
            ),
            (
                "snail_mode",
                Some("snail_mode"),
                GameMode::SnailMode,
                "standard",
                "snail_mode",
                None,
            ),
            (
                "standard",
                Some("snail_mode"),
                GameMode::SnailMode,
                "standard",
                "snail_mode",
                None,
            ),
            (
                "wrapped",
                None,
                GameMode::Wrapped,
                "wrapped",
                "standard",
                None,
            ),
            (
                "wrapped",
                Some("standard"),
                GameMode::Wrapped,
                "wrapped",
                "standard",
                None,
            ),
            (
                "wrapped_constrictor",
                None,
                GameMode::WrappedConstrictor,
                "wrapped_constrictor",
                "empty",
                None,
            ),
            (
                "wrapped_constrictor",
                Some("empty"),
                GameMode::WrappedConstrictor,
                "wrapped_constrictor",
                "empty",
                None,
            ),
            (
                "standard",
                Some("hz_inner_wall"),
                GameMode::Standard,
                "standard",
                "hz_inner_wall",
                Some("hz_inner_wall"),
            ),
            (
                "standard",
                Some("hz_rings"),
                GameMode::Standard,
                "standard",
                "hz_rings",
                Some("hz_rings"),
            ),
            (
                "standard",
                Some("hz_columns"),
                GameMode::Standard,
                "standard",
                "hz_columns",
                Some("hz_columns"),
            ),
            (
                "standard",
                Some("hz_spiral"),
                GameMode::Standard,
                "standard",
                "hz_spiral",
                Some("hz_spiral"),
            ),
            (
                "standard",
                Some("hz_scatter"),
                GameMode::Standard,
                "standard",
                "hz_scatter",
                Some("hz_scatter"),
            ),
            (
                "standard",
                Some("hz_grow_box"),
                GameMode::Standard,
                "standard",
                "hz_grow_box",
                Some("hz_grow_box"),
            ),
            (
                "standard",
                Some("hz_expand_box"),
                GameMode::Standard,
                "standard",
                "hz_expand_box",
                Some("hz_expand_box"),
            ),
            (
                "standard",
                Some("hz_expand_scatter"),
                GameMode::Standard,
                "standard",
                "hz_expand_scatter",
                Some("hz_expand_scatter"),
            ),
            (
                "standard",
                Some("hz_rivers_bridges"),
                GameMode::Standard,
                "standard",
                "hz_rivers_bridges",
                Some("hz_rivers_bridges"),
            ),
            (
                "standard",
                Some("hz_rivers_bridges_lg"),
                GameMode::Standard,
                "standard",
                "hz_rivers_bridges_lg",
                Some("hz_rivers_bridges_lg"),
            ),
            (
                "standard",
                Some("hz_rivers_bridges_xl"),
                GameMode::Standard,
                "standard",
                "hz_rivers_bridges_xl",
                Some("hz_rivers_bridges_xl"),
            ),
            (
                "standard",
                Some("hz_islands_bridges"),
                GameMode::Standard,
                "standard",
                "hz_islands_bridges",
                Some("hz_islands_bridges"),
            ),
            (
                "standard",
                Some("hz_islands_bridges_lg"),
                GameMode::Standard,
                "standard",
                "hz_islands_bridges_lg",
                Some("hz_islands_bridges_lg"),
            ),
            (
                "standard",
                Some("hz_hazard_pits"),
                GameMode::Standard,
                "standard",
                "hz_hazard_pits",
                Some("hz_hazard_pits"),
            ),
            (
                "standard",
                Some("healing_pools"),
                GameMode::Standard,
                "standard",
                "healing_pools",
                Some("healing_pools"),
            ),
            (
                "standard",
                Some("sinkholes"),
                GameMode::Standard,
                "standard",
                "sinkholes",
                Some("sinkholes"),
            ),
            (
                "standard",
                Some("hz_castle_wall"),
                GameMode::Standard,
                "standard",
                "hz_castle_wall",
                Some("hz_castle_wall"),
            ),
            (
                "standard",
                Some("hz_castle_wall_lg"),
                GameMode::Standard,
                "standard",
                "hz_castle_wall_lg",
                Some("hz_castle_wall_lg"),
            ),
            (
                "standard",
                Some("hz_castle_wall_xl"),
                GameMode::Standard,
                "standard",
                "hz_castle_wall_xl",
                Some("hz_castle_wall_xl"),
            ),
            (
                "standard",
                Some("solo_maze"),
                GameMode::Standard,
                "standard",
                "solo_maze",
                Some("solo_maze"),
            ),
            (
                "standard",
                Some("arcade_maze"),
                GameMode::Standard,
                "standard",
                "arcade_maze",
                Some("arcade_maze"),
            ),
        ];
        // 37 rows: the table in the plan counts `-m` omitted and the row
        // default as separate accepted inputs.
        assert_eq!(expected.len(), 37);
        for (g, m, mode, wire_ruleset, wire_map, map) in expected {
            let r = resolve(g, m);
            assert_eq!(r.mode, mode, "{g} {m:?}");
            assert_eq!(r.wire_ruleset, wire_ruleset, "{g} {m:?}");
            assert_eq!(r.wire_map, wire_map, "{g} {m:?}");
            assert_eq!(r.map, map, "{g} {m:?}");
        }
    }

    #[test]
    fn invalid_pairs_are_rejected_with_the_full_message() {
        for (g, m) in [
            ("royale", "standard"),
            ("solo", "royale"),
            ("constrictor", "standard"),
            ("snail_mode", "royale"),
            ("solo", "empty"),
            ("wrapped", "royale"),
            ("wrapped", "empty"),
            ("wrapped_constrictor", "standard"),
            ("solo", "hz_inner_wall"),
            ("royale", "hz_rings"),
            ("royale", "hz_rivers_bridges"),
            ("solo", "hz_rivers_bridges_xl"),
            // Rejected until DEV-2814 pairs map-layer maps with every
            // game type; DEV-2814 flips these rows. (`wrapped` is a
            // valid gametype post-DEV-2145 — this row trips the
            // invalid-pair arm, not the unknown-gametype arm.)
            ("royale", "hz_islands_bridges"),
            ("solo", "hz_islands_bridges_lg"),
            ("wrapped", "hz_islands_bridges"),
            // DEV-2794: hazard_pits carries the same DEV-2814 gate.
            ("solo", "hz_hazard_pits"),
            ("royale", "hz_hazard_pits"),
            ("wrapped", "hz_hazard_pits"),
            // DEV-2795: healing_pools carries the same DEV-2814 gate.
            // Rejected until DEV-2814 pairs map-layer maps with every
            // game type; DEV-2814 flips these rows.
            ("solo", "healing_pools"),
            ("royale", "healing_pools"),
            // DEV-2796: sinkholes carries the same DEV-2814 gate.
            // Rejected until DEV-2814 pairs map-layer maps with every
            // game type; DEV-2814 flips these rows.
            ("solo", "sinkholes"),
            ("royale", "sinkholes"),
            // DEV-2148: castle_wall carries the same DEV-2814 gate.
            // Rejected until DEV-2814 pairs map-layer maps with every
            // game type; DEV-2814 flips these rows.
            ("solo", "hz_castle_wall"),
            ("royale", "hz_castle_wall_lg"),
            ("constrictor", "hz_castle_wall_xl"),
            ("snail_mode", "hz_castle_wall"),
            ("wrapped", "hz_castle_wall"),
            ("wrapped_constrictor", "hz_castle_wall_lg"),
            // DEV-2800: solo_maze carries the same DEV-2814 gate.
            // Rejected until DEV-2814 pairs map-layer maps with every
            // game type; DEV-2814 flips these rows.
            ("solo", "solo_maze"),
            ("royale", "solo_maze"),
            ("constrictor", "solo_maze"),
            ("snail_mode", "solo_maze"),
            ("wrapped", "solo_maze"),
            ("wrapped_constrictor", "solo_maze"),
            // DEV-2799: arcade_maze carries the same DEV-2814 gate.
            // Rejected until DEV-2814 pairs map-layer maps with every
            // game type; DEV-2814 flips these rows.
            ("solo", "arcade_maze"),
            ("royale", "arcade_maze"),
            ("constrictor", "arcade_maze"),
            ("snail_mode", "arcade_maze"),
            ("wrapped", "arcade_maze"),
            ("wrapped_constrictor", "arcade_maze"),
            // DEV-2793: grow_box carries the same DEV-2814 gate.
            ("solo", "hz_grow_box"),
            // DEV-2815: expand_box and expand_scatter carry the same
            // DEV-2814 gate.
            ("royale", "hz_expand_box"),
            ("constrictor", "hz_expand_scatter"),
            // DEV-2792: spiral and scatter carry the same DEV-2814 gate.
            ("solo", "hz_spiral"),
            ("royale", "hz_scatter"),
        ] {
            let err = resolve_mode(g, Some(m)).unwrap_err().to_string();
            assert!(
                err.contains(&format!(
                    "game type '{g}' with map '{m}' isn't available yet"
                )),
                "{g} {m}: {err}"
            );
            assert!(
                err.contains(
                    "valid game types: standard, solo, royale, constrictor, snail_mode, \
                     wrapped, wrapped_constrictor"
                ),
                "{g} {m}: {err}"
            );
            assert!(
                err.contains(
                    "valid maps: standard, royale, empty, snail_mode, hz_inner_wall, \
                     hz_rings, hz_columns, hz_spiral, hz_scatter, hz_grow_box, hz_expand_box, \
                     hz_expand_scatter, hz_rivers_bridges, \
                     hz_rivers_bridges_lg, hz_rivers_bridges_xl, hz_islands_bridges, \
                     hz_islands_bridges_lg, hz_hazard_pits, healing_pools, sinkholes, hz_castle_wall, hz_castle_wall_lg, hz_castle_wall_xl, solo_maze, arcade_maze"
                ),
                "{g} {m}: {err}"
            );
        }
    }

    /// Go game types arena doesn't run hit the unknown-value errors — never
    /// a silent standard fallback. A map id as a gametype stays the
    /// unknown-gametype error; since DEV-2799 every Go map is registered,
    /// so the examples are ids that aren't Go maps at all.
    #[test]
    fn unrun_go_gametypes_and_maps_are_rejected() {
        for g in ["hz_rings", "squad"] {
            let err = resolve_mode(g, None).unwrap_err().to_string();
            assert!(
                err.contains(&format!("game type '{g}' isn't available yet")),
                "{g}: {err}"
            );
            assert!(
                err.contains(
                    "valid game types: standard, solo, royale, constrictor, snail_mode, \
                     wrapped, wrapped_constrictor"
                ),
                "{g}: {err}"
            );
        }
        for m in ["wrapped", "wrapped_constrictor", "islands"] {
            let err = resolve_mode("standard", Some(m)).unwrap_err().to_string();
            assert!(
                err.contains(&format!("map '{m}' isn't available yet")),
                "{m}: {err}"
            );
            assert!(
                err.contains(
                    "valid maps: standard, royale, empty, snail_mode, hz_inner_wall, \
                     hz_rings, hz_columns, hz_spiral, hz_scatter, hz_grow_box, hz_expand_box, \
                     hz_expand_scatter, hz_rivers_bridges, \
                     hz_rivers_bridges_lg, hz_rivers_bridges_xl, hz_islands_bridges, \
                     hz_islands_bridges_lg, hz_hazard_pits, healing_pools, sinkholes, hz_castle_wall, hz_castle_wall_lg, hz_castle_wall_xl, solo_maze, arcade_maze"
                ),
                "{m}: {err}"
            );
        }
    }

    /// An unregistered map is a pure map error, never a pair error:
    /// the message names the map, lists the valid maps, and never says
    /// "game type" (both sides of that assertion). Since DEV-2799 every
    /// Go map is registered, so the examples are ids that aren't Go maps
    /// at all.
    #[test]
    fn unregistered_map_is_a_map_error_not_a_pair_error() {
        for (g, m) in [("standard", "islands"), ("royale", "wrapped")] {
            let err = resolve_mode(g, Some(m)).unwrap_err().to_string();
            assert!(
                err.contains(&format!("map '{m}' isn't available yet")),
                "{g} {m}: {err}"
            );
            assert!(
                err.contains(
                    "valid maps: standard, royale, empty, snail_mode, hz_inner_wall, \
                     hz_rings, hz_columns, hz_spiral, hz_scatter, hz_grow_box, hz_expand_box, \
                     hz_expand_scatter, hz_rivers_bridges, \
                     hz_rivers_bridges_lg, hz_rivers_bridges_xl, hz_islands_bridges, \
                     hz_islands_bridges_lg, hz_hazard_pits, healing_pools, sinkholes, hz_castle_wall, hz_castle_wall_lg, hz_castle_wall_xl, solo_maze, arcade_maze"
                ),
                "{g} {m}: {err}"
            );
            assert!(!err.contains("game type"), "{g} {m}: {err}");
        }
    }

    /// The "valid maps" string is generated from the registry, and the
    /// registry is exactly all 25 of Go's maps in display order, unique.
    #[test]
    fn valid_maps_string_matches_the_registry() {
        assert_eq!(
            valid_maps(),
            "standard, royale, empty, snail_mode, hz_inner_wall, hz_rings, hz_columns, hz_spiral, hz_scatter, \
             hz_grow_box, hz_expand_box, hz_expand_scatter, hz_rivers_bridges, \
             hz_rivers_bridges_lg, hz_rivers_bridges_xl, \
             hz_islands_bridges, hz_islands_bridges_lg, hz_hazard_pits, healing_pools, sinkholes, hz_castle_wall, hz_castle_wall_lg, hz_castle_wall_xl, solo_maze, arcade_maze"
        );
        assert_eq!(valid_maps(), rules::maps::ids().join(", "));
        let ids = rules::maps::ids();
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
        let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "duplicate map IDs");
    }

    /// The map-game rows' `map` values round-trip through the
    /// registry: the row's literal can't be a typo'd id — `get_map`
    /// finds it and its own `id()` matches (pins the row literal at the
    /// unit level).
    #[test]
    fn resolved_map_ids_round_trip_through_the_registry() {
        for id in [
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
            "arcade_maze",
        ] {
            let r = resolve("standard", Some(id));
            assert_eq!(r.map, Some(id), "{id}");
            let map = rules::maps::get_map(id)
                .unwrap_or_else(|| panic!("'{id}' missing from the registry"));
            assert_eq!(map.id(), id);
        }
    }

    #[test]
    fn snake_counts() {
        let std = resolve("standard", None);
        let solo = resolve("solo", None);
        assert_eq!(
            validate_snake_count(&std, 11, 11, 0)
                .unwrap_err()
                .to_string(),
            "At least one battlesnake is required for a game"
        );
        // 1-8 ok at any width, including sizes the old gate refused
        // (3/5/9/25) and non-square boards.
        for (w, h) in [
            (7, 7),
            (11, 11),
            (19, 19),
            (3, 3),
            (5, 5),
            (9, 9),
            (25, 25),
            (19, 11),
        ] {
            assert!(validate_snake_count(&std, w, h, 1).is_ok(), "{w}x{h}");
            assert!(validate_snake_count(&std, w, h, 8).is_ok(), "{w}x{h}");
        }
        // 9-16 ok on 7x7 and 9x9 (random placement — DEV-2789), on
        // 11/19 (distributed), and on non-square boards (random).
        for (w, h) in [(7, 7), (9, 9), (11, 11), (19, 19), (19, 11), (11, 19)] {
            for count in [9usize, 12, 16] {
                assert!(
                    validate_snake_count(&std, w, h, count).is_ok(),
                    "{w}x{h} {count} snakes"
                );
            }
        }
        // Exactly Go's `ErrorTooManySnakes` text, byte for byte: more
        // than 16 anywhere, and more than 8 on square boards under 7
        // wide. Non-square boards never hit the small-board row.
        for (w, h, count) in [
            (3, 3, 9usize),
            (5, 5, 9),
            (3, 3, 17),
            (11, 11, 17),
            (19, 19, 17),
            (19, 11, 17),
            (11, 19, 17),
        ] {
            let err = validate_snake_count(&std, w, h, count)
                .unwrap_err()
                .to_string();
            assert_eq!(
                err, "too many snakes for fixed start positions",
                "{w}x{h} {count} snakes: {err}"
            );
        }
        // 9+ on non-square small boards is ok (random placement); 5
        // snakes on 3x3 passes validation (5 <= 8) and only fails later
        // at game creation with `NoRoomForSnake`.
        assert!(
            validate_snake_count(&std, 7, 11, 9).is_ok(),
            "(7,11) non-square"
        );
        assert!(
            validate_snake_count(&std, 3, 3, 5).is_ok(),
            "capacity is not validation"
        );
        assert_eq!(
            validate_snake_count(&solo, 11, 11, 2)
                .unwrap_err()
                .to_string(),
            "Solo games require exactly one battlesnake"
        );
        assert!(validate_snake_count(&solo, 11, 11, 1).is_ok());
    }

    #[test]
    fn names_and_urls_pair_by_position() {
        let mut generated = 0usize;
        let mut namer = || {
            generated += 1;
            format!("Generated {generated}")
        };
        // Equal lists pair positionally.
        let snakes = pair_snakes(
            &["A".to_string(), "B".to_string()],
            &["http://a".to_string(), "http://b".to_string()],
            &mut namer,
        )
        .unwrap();
        assert_eq!(snakes[0].name, "A");
        assert_eq!(snakes[0].url, "http://a");
        assert_eq!(snakes[1].name, "B");
        // More URLs than names: generated names fill the gaps.
        let snakes = pair_snakes(
            &["A".to_string()],
            &["http://a".to_string(), "http://b".to_string()],
            namer,
        )
        .unwrap();
        assert_eq!(snakes[0].name, "A");
        assert_eq!(snakes[1].name, "Generated 1");
        // More names than URLs: Go's error.
        let err = pair_snakes(
            &["A".to_string(), "No URL".to_string()],
            &["http://a".to_string()],
            || "unused".to_string(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "URL for name No URL is missing");
    }
}
