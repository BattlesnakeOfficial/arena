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
//! this CLI (which runs Go's six game types plus `snail_mode` with every
//! registered map, DEV-2814) refuses instead.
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

/// Go's six `-g` names (DEV-2814) — the game types the map layer runs.
/// `snail_mode` is deliberately absent: it is an arena alias for a map,
/// not a Go game type, and stays refused with any map other than
/// itself. Test-only (DEV-2909): production code reaches these names
/// through `go_game_type_mode`'s match arms; the const exists to pin
/// that match — every entry must resolve (see
/// `every_go_game_type_resolves`).
#[cfg(test)]
const GO_GAME_TYPES: [&str; 6] = [
    "standard",
    "solo",
    "royale",
    "constrictor",
    "wrapped",
    "wrapped_constrictor",
];

/// The engine mode a Go game type name maps to: a `&str` match over
/// the six names in `GO_GAME_TYPES`. Not compiler-exhaustive — a name
/// added to the list without a match arm resolves to `None` here —
/// so `every_go_game_type_resolves` pins the list and the match
/// together. Anything unrecognized is `None` (the registry arm's
/// guard then routes the pair to the unknown-gametype error).
fn go_game_type_mode(gametype: &str) -> Option<engine_core::GameMode> {
    match gametype {
        "standard" => Some(engine_core::GameMode::Standard),
        "solo" => Some(engine_core::GameMode::Solo),
        "royale" => Some(engine_core::GameMode::Royale),
        "constrictor" => Some(engine_core::GameMode::Constrictor),
        "wrapped" => Some(engine_core::GameMode::Wrapped),
        "wrapped_constrictor" => Some(engine_core::GameMode::WrappedConstrictor),
        _ => None,
    }
}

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
/// | any of standard, solo, royale, constrictor, wrapped, wrapped_constrictor | any other registered map | that game type | `-g` value | `-m` value |
///
/// The legacy rows above win; every other Go pair runs the map's hooks
/// around that game type's stages (DEV-2814), and the last row is
/// derived from the map registry — a map registered later needs no
/// row here.
pub fn resolve_mode(gametype: &str, map: Option<&str>) -> Result<ResolvedGame> {
    let unknown_gametype = |g: &str| {
        eyre!("game type '{g}' isn't available yet (valid game types: {VALID_GAMETYPES})")
    };
    let unknown_map = |m: &str| {
        eyre!(
            "map '{m}' isn't available yet (valid maps: {})",
            valid_maps()
        )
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
        return Err(unknown_map(m));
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
        // DEV-2814: every Go game type pairs with every registered
        // map, derived from the registry — a map registered later
        // needs no row. The arm sits AFTER every literal legacy row
        // (see the doc table: the legacy rows win), so the defaults
        // and Go-syntax pairs keep today's engine-path behavior; the
        // unknown-map pre-check above already refused unregistered
        // maps, so both `ok_or_else` calls are unreachable (no
        // `unwrap`, per CLAUDE.md).
        (g, Some(m)) if go_game_type_mode(g).is_some() && rules::maps::get_map(m).is_some() => {
            let mode = go_game_type_mode(g).ok_or_else(|| unknown_gametype(g))?;
            let map = rules::maps::get_map(m).ok_or_else(|| unknown_map(m))?;
            ResolvedGame {
                mode,
                wire_ruleset: g.into(),
                wire_map: m.into(),
                map: Some(map.id()),
            }
        }
        // Only snail_mode reaches this guard: Go game types with
        // registered maps resolve in the registry arm above, and
        // unregistered maps already failed the pre-check.
        ("snail_mode", Some(m)) => {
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
            // DEV-2814: a handful of Go-type rows (the full
            // id x gametype matrix is derived in
            // every_registered_map_pairs_with_every_go_game_type).
            (
                "wrapped",
                Some("hz_islands_bridges"),
                GameMode::Wrapped,
                "wrapped",
                "hz_islands_bridges",
                Some("hz_islands_bridges"),
            ),
            (
                "royale",
                Some("standard"),
                GameMode::Royale,
                "royale",
                "standard",
                Some("standard"),
            ),
            (
                "wrapped_constrictor",
                Some("hz_inner_wall"),
                GameMode::WrappedConstrictor,
                "wrapped_constrictor",
                "hz_inner_wall",
                Some("hz_inner_wall"),
            ),
            (
                "solo",
                Some("solo_maze"),
                GameMode::Solo,
                "solo",
                "solo_maze",
                Some("solo_maze"),
            ),
            (
                "wrapped",
                Some("royale"),
                GameMode::Wrapped,
                "wrapped",
                "royale",
                Some("royale"),
            ),
            (
                "royale",
                Some("empty"),
                GameMode::Royale,
                "royale",
                "empty",
                Some("empty"),
            ),
        ];
        // 22 rows: the plan counts `-m` omitted and the row default as
        // separate accepted inputs (16 legacy rows), plus six of the
        // DEV-2814 registry-arm rows (the full matrix is derived in
        // `every_registered_map_pairs_with_every_go_game_type`).
        assert_eq!(expected.len(), 22);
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
        // DEV-2814 flipped every map-layer and legacy-pair row into the
        // registry arm (sanctioned edits); only `snail_mode` pairs with
        // other maps still refuse — it is an arena map alias, not a Go
        // game type.
        for (g, m) in [
            ("snail_mode", "royale"),
            ("snail_mode", "hz_castle_wall"),
            ("snail_mode", "solo_maze"),
            ("snail_mode", "arcade_maze"),
            ("snail_mode", "hz_islands_bridges"),
            ("snail_mode", "standard"),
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

    /// Every registered map pairs with every Go game type (DEV-2814's
    /// registry arm): resolution succeeds with that game type's mode
    /// and the map's id, except the pairs the literal legacy rows own
    /// (they stay on the engine path with their table modes and
    /// `map: None`) and any pair a real divergence forced the runner to
    /// refuse (none today).
    #[test]
    fn every_registered_map_pairs_with_every_go_game_type() {
        const REFUSED_LEGACY_PAIRS: &[(&str, &str)] = &[];
        const LITERAL_ROWS: [(&str, &str, GameMode); 8] = [
            ("standard", "standard", GameMode::Standard),
            ("solo", "standard", GameMode::Solo),
            ("royale", "royale", GameMode::Royale),
            ("standard", "royale", GameMode::Royale),
            ("standard", "snail_mode", GameMode::SnailMode),
            ("constrictor", "empty", GameMode::Constrictor),
            ("wrapped", "standard", GameMode::Wrapped),
            ("wrapped_constrictor", "empty", GameMode::WrappedConstrictor),
        ];
        for id in rules::maps::ids() {
            for g in GO_GAME_TYPES {
                let resolved = match resolve_mode(g, Some(id)) {
                    Ok(r) => r,
                    Err(e) => {
                        assert!(
                            REFUSED_LEGACY_PAIRS.contains(&(g, id)),
                            "{g} + {id}: unexpectedly refused: {e}"
                        );
                        continue;
                    }
                };
                if let Some((_, _, mode)) = LITERAL_ROWS
                    .iter()
                    .find(|row| row.0 == g && row.1 == id)
                    .copied()
                {
                    assert_eq!(
                        resolved.map, None,
                        "{g} + {id}: the literal legacy row owns this pair"
                    );
                    assert_eq!(resolved.mode, mode, "{g} + {id}");
                } else {
                    assert_eq!(resolved.mode, go_game_type_mode(g).unwrap(), "{g} + {id}");
                    assert_eq!(resolved.map, Some(id), "{g} + {id}");
                    assert_eq!(resolved.wire_ruleset, g, "{g} + {id}");
                    assert_eq!(resolved.wire_map, id, "{g} + {id}");
                }
            }
        }
    }

    /// `GO_GAME_TYPES` is the single list of the six names; the
    /// hand-maintained `VALID_GAMETYPES` error string must carry every
    /// one of them (the string cannot drift from the list).
    #[test]
    fn go_game_types_list_matches_the_error_string() {
        for g in GO_GAME_TYPES {
            assert!(
                VALID_GAMETYPES.contains(g),
                "{g} is missing from VALID_GAMETYPES"
            );
        }
    }

    /// Every `GO_GAME_TYPES` name has a `go_game_type_mode` match arm: a
    /// name added to the list without an arm would silently resolve to
    /// `None` (the registry arm's guard then refuses the pair), so this
    /// pins the list and the match together — the doc's honest
    /// replacement for the compile-time-exhaustiveness claim (DEV-2909).
    #[test]
    fn every_go_game_type_resolves() {
        for g in GO_GAME_TYPES {
            assert!(
                go_game_type_mode(g).is_some(),
                "{g} is in GO_GAME_TYPES but has no go_game_type_mode match arm"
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
