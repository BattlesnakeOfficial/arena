//! `battlesnake map list` / `battlesnake map info`: Go's map commands
//! (`cli/commands/map.go`, `list.go`, `info.go` at rules `87e094e`) as a
//! read-only view over the `rules::maps` registry. Offline only — no
//! config load, no HTTP, no account. The global `--format` flag is
//! deliberately ignored, like `play`.

use color_eyre::eyre::{Result, eyre};

/// Registered map IDs, sorted alphabetically — Go's `maps.List()`
/// (collects keys, `sort.Strings`). The registry itself stays in
/// declaration order — the CLI's "valid maps" error string in `play`
/// depends on that order — so this sorts a copy and never re-orders
/// the registry.
pub fn sorted_map_ids() -> Vec<&'static str> {
    let mut ids = rules::maps::ids();
    ids.sort_unstable();
    ids
}

/// One map's metadata as Go's `map info` block — byte-for-byte
/// `cli/commands/info.go::display`: the six scalar fields as
/// `Label: value` lines, then `Board Sizes (WxH):` with each size as
/// ` {w}x{h}` and a newline only after the last (Go prints no newline
/// for an empty list — unreachable: every `BoardSizes` variant yields
/// at least one size), then `Tags:` with each tag as ` {tag}`, or a
/// bare newline when there are none.
pub fn format_map_info(meta: &rules::maps::MapMeta) -> String {
    let sizes = meta.board_sizes.display_list();
    let mut out = format!(
        "Name: {}\nAuthor: {}\nDescription: {}\nVersion: {}\nMin Players: {}\nMax Players: {}\n",
        meta.name, meta.author, meta.description, meta.version, meta.min_players, meta.max_players
    );
    out.push_str("Board Sizes (WxH):");
    for (i, size) in sizes.iter().enumerate() {
        out.push_str(&format!(" {size}"));
        if i + 1 == sizes.len() {
            out.push('\n');
        }
    }
    out.push_str("Tags:");
    if meta.tags.is_empty() {
        out.push('\n');
    } else {
        for (i, tag) in meta.tags.iter().enumerate() {
            out.push_str(&format!(" {tag}"));
            if i + 1 == meta.tags.len() {
                out.push('\n');
            }
        }
    }
    out
}

/// Look up one map by ID and print its info block. Unknown ID: Go's
/// `GetMap` failure — `Failed to load game map <id>: map not found`
/// (Go logs that message and Fatals, exit 1). Here the single-layer
/// error propagates to the binary's `run_map`, which prints the plain
/// one-line `Error: …` and exits 1 (never back through `main`'s
/// `color_eyre::Result`, which would render a full report).
pub fn print_map_info(id: &str) -> Result<()> {
    let map = rules::maps::get_map(id)
        .ok_or_else(|| eyre!("Failed to load game map {id}: map not found"))?;
    print!("{}", format_map_info(&map.meta()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN_STANDARD: &str = "\
Name: Standard
Author: Battlesnake
Description: Standard snake placement and food spawning
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags:
";

    const GOLDEN_EMPTY: &str = "\
Name: Empty
Author: Battlesnake
Description: Default snake placement with no food
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags:
";

    const GOLDEN_ROYALE: &str = "\
Name: Royale
Author: Battlesnake
Description: A map where hazards are generated every N turns
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_SNAIL_MODE: &str = "\
Name: Snail Mode
Author: coreyja and jlafayette
Description: Snakes leave behind a trail of hazards
Version: 1
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: experimental hazard-placement
";

    const GOLDEN_HZ_INNER_WALL: &str = "\
Name: hz_inner_wall
Author: Battlesnake
Description: Creates a static map on turn 0 that is a 1-square wall of hazard that is inset 2 squares from the edge of the board
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_RINGS: &str = "\
Name: hz_rings
Author: Battlesnake
Description: Creates a static map where there are rings of hazard sauce starting from the center with a 1 square space between the rings that has no sauce
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_COLUMNS: &str = "\
Name: hz_columns
Author: Battlesnake
Description: Creates a static map on turn 0 that fills in odd squares, i.e. (1,1), (1,3), (3,3) ... with hazard sauce
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_SPIRAL: &str = "\
Name: hz_spiral
Author: altersaddle
Description: Generates a dynamic hazard map that grows in a spiral pattern clockwise from a random point on
 the map. Each 2 turns a new hazard square is added to the map
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_SCATTER: &str = "\
Name: hz_scatter
Author: 
Description: Fills the entire board with hazard squares that are set to appear on regular turn schedule. Each square is picked at random.
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_RIVERS_BRIDGES: &str = "\
Name: hz_rivers_bridges
Author: Battlesnake
Description: Creates fixed maps that have a lake of hazard in the middle with rivers going in the cardinal directions.
Each river has one or two 1-square \"bridges\" over them
Version: 1
Min Players: 1
Max Players: 8
Board Sizes (WxH): 11x11
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HZ_RIVERS_BRIDGES_LG: &str = "\
Name: hz_rivers_bridges_lg
Author: Battlesnake
Description: Creates fixed maps that have a lake of hazard in the middle with rivers going in the cardinal directions.
Each river has one or two 1-square \"bridges\" over them
Version: 1
Min Players: 1
Max Players: 12
Board Sizes (WxH): 19x19
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HZ_RIVERS_BRIDGES_XL: &str = "\
Name: hz_rivers_bridges_xl
Author: Battlesnake
Description: Creates fixed maps that have a lake of hazard in the middle with rivers going in the cardinal directions.
Each river has one or two 1-square \"bridges\" over them
Version: 1
Min Players: 1
Max Players: 12
Board Sizes (WxH): 25x25
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HZ_ISLANDS_BRIDGES: &str = "\
Name: hz_islands_bridges
Author: Battlesnake
Description: Creates fixed maps that have a lake of hazard in the middle with rivers going in the cardinal directions and around the edges of the map. Bridges across the rivers are provided at key points
Version: 1
Min Players: 1
Max Players: 4
Board Sizes (WxH): 11x11
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HZ_ISLANDS_BRIDGES_LG: &str = "\
Name: hz_islands_bridges_lg
Author: Battlesnake
Description: Creates fixed maps that have a lake of hazard in the middle with rivers going in the cardinal directions and around the edges of the map. Bridges across the rivers are provided at key points
Version: 1
Min Players: 1
Max Players: 16
Board Sizes (WxH): 19x19
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HZ_GROW_BOX: &str = "\
Name: hz_grow_box
Author: 
Description: Creates an area of hazard that expands from a point with one random side growing on a turn schedule.
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_EXPAND_BOX: &str = "\
Name: hz_expand_box
Author: 
Description: Generates an area of hazard that expands from a random point on the board outward in concentric rings on a periodic turn schedule.
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_EXPAND_SCATTER: &str = "\
Name: hz_expand_scatter
Author: 
Description: Builds an expanding hazard area that grows from a central point in rings that are randomly filled in on a regular turn schedule.
Version: 2
Min Players: 1
Max Players: 16
Board Sizes (WxH): 7x7 9x9 11x11 13x13 15x15 17x17 19x19 21x21 23x23 25x25
Tags: hazard-placement
";

    const GOLDEN_HZ_HAZARD_PITS: &str = "\
Name: hz_hazard_pits
Author: Battlesnake
Description: A map that that fills in grid-like pattern of squares with pits filled with hazard sauce. Every N turns the pits will fill with another layer of sauce up to a maximum of 4 layers which last a few cycles, then the pits drain and the pattern repeats
Version: 1
Min Players: 0
Max Players: 4
Board Sizes (WxH): 11x11
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HEALING_POOLS: &str = "\
Name: Healing Pools
Author: Battlesnake
Description: A simple map that spawns fixed single cell hazard areas based on the map size.
Version: 1
Min Players: 1
Max Players: 8
Board Sizes (WxH): 7x7 11x11 19x19
Tags: hazard-placement
";

    const GOLDEN_SINKHOLES: &str = "\
Name: Sinkholes
Author: Battlesnake
Description: Spawns a rounded sinkhole on the board that grows every N turns, layering additional hazard squares over previously spawned ones.
Version: 1
Min Players: 1
Max Players: 8
Board Sizes (WxH): 7x7 11x11 19x19
Tags: hazard-placement
";

    const GOLDEN_HZ_CASTLE_WALL: &str = "\
Name: hz_castle_wall
Author: bcambl
Description: Wall of hazards around the board with dangerous bridges
Version: 1
Min Players: 1
Max Players: 8
Board Sizes (WxH): 11x11
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HZ_CASTLE_WALL_LG: &str = "\
Name: hz_castle_wall_lg
Author: bcambl
Description: Wall of hazards around the board with dangerous bridges
Version: 1
Min Players: 1
Max Players: 8
Board Sizes (WxH): 19x19
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_HZ_CASTLE_WALL_XL: &str = "\
Name: hz_castle_wall_xl
Author: bcambl
Description: Wall of hazards around the board with dangerous bridges
Version: 1
Min Players: 1
Max Players: 12
Board Sizes (WxH): 25x25
Tags: food-placement hazard-placement snake-placement
";

    const GOLDEN_SOLO_MAZE: &str = "\
Name: Solo Maze
Author: coreyja
Description: Solo Maze where you need to find the food
Version: 1
Min Players: 1
Max Players: 1
Board Sizes (WxH): 7x7 11x11 19x19 19x21 25x25
Tags: experimental food-placement hazard-placement snake-placement
";

    const GOLDEN_ARCADE_MAZE: &str = "\
Name: Arcade Maze
Author: Battlesnake
Description: Generic arcade maze map with deadly hazard walls.
Version: 1
Min Players: 1
Max Players: 6
Board Sizes (WxH): 19x21
Tags: food-placement hazard-placement snake-placement
";

    /// The golden block for one registered map, captured from a Go
    /// build of `BattlesnakeOfficial/rules` at `87e094e`
    /// (`cli/commands/info.go::display`). Exhaustive by construction:
    /// an id with no golden row panics here — capture the block from a
    /// Go build at `87e094e` and add the row.
    fn golden_for(id: &str) -> &'static str {
        match id {
            "standard" => GOLDEN_STANDARD,
            "empty" => GOLDEN_EMPTY,
            "royale" => GOLDEN_ROYALE,
            "snail_mode" => GOLDEN_SNAIL_MODE,
            "hz_inner_wall" => GOLDEN_HZ_INNER_WALL,
            "hz_rings" => GOLDEN_HZ_RINGS,
            "hz_columns" => GOLDEN_HZ_COLUMNS,
            "hz_spiral" => GOLDEN_HZ_SPIRAL,
            "hz_scatter" => GOLDEN_HZ_SCATTER,
            "hz_grow_box" => GOLDEN_HZ_GROW_BOX,
            "hz_expand_box" => GOLDEN_HZ_EXPAND_BOX,
            "hz_expand_scatter" => GOLDEN_HZ_EXPAND_SCATTER,
            "hz_rivers_bridges" => GOLDEN_HZ_RIVERS_BRIDGES,
            "hz_rivers_bridges_lg" => GOLDEN_HZ_RIVERS_BRIDGES_LG,
            "hz_rivers_bridges_xl" => GOLDEN_HZ_RIVERS_BRIDGES_XL,
            "hz_islands_bridges" => GOLDEN_HZ_ISLANDS_BRIDGES,
            "hz_islands_bridges_lg" => GOLDEN_HZ_ISLANDS_BRIDGES_LG,
            "hz_hazard_pits" => GOLDEN_HZ_HAZARD_PITS,
            "healing_pools" => GOLDEN_HEALING_POOLS,
            "sinkholes" => GOLDEN_SINKHOLES,
            "hz_castle_wall" => GOLDEN_HZ_CASTLE_WALL,
            "hz_castle_wall_lg" => GOLDEN_HZ_CASTLE_WALL_LG,
            "hz_castle_wall_xl" => GOLDEN_HZ_CASTLE_WALL_XL,
            "solo_maze" => GOLDEN_SOLO_MAZE,
            "arcade_maze" => GOLDEN_ARCADE_MAZE,
            other => panic!(
                "no Go golden for map '{other}' — capture it from a Go build at 87e094e and add the row"
            ),
        }
    }

    /// The core format pin: every registered map's `format_map_info`
    /// output is byte-for-byte Go's `map info` block.
    #[test]
    fn format_map_info_matches_go_for_every_registered_map() {
        for id in rules::maps::ids() {
            let map = rules::maps::get_map(id).unwrap();
            assert_eq!(format_map_info(&map.meta()), golden_for(id), "map '{id}'");
        }
    }

    #[test]
    fn sorted_map_ids_is_alphabetical_and_complete() {
        let sorted = sorted_map_ids();
        assert!(
            sorted.windows(2).all(|w| w[0] <= w[1]),
            "not sorted: {sorted:?}"
        );
        // A permutation of the registry, not a subset — catches an
        // accidental filter.
        let mut registry = rules::maps::ids();
        registry.sort_unstable();
        assert_eq!(sorted, registry);
    }

    /// The unknown-ID error text is exactly Go's `GetMap` failure,
    /// single-layer (a `wrap_err` would silently change the text
    /// `run_map`'s `{error:#}` renders).
    #[test]
    fn print_map_info_unknown_id_is_go_s_message() {
        let err = print_map_info("nosuchmap").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to load game map nosuchmap: map not found"
        );
    }
}
