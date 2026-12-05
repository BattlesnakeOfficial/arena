//! Go's static hazard maps (maps/hazards.go): `hz_inner_wall`,
//! `hz_rings` and `hz_columns` — the standard setup plus hazards laid
//! once at setup and never changed (DEV-2791). Per-turn behavior is
//! `StandardMap`'s food hook (delegated), and hazard damage flows
//! through the shared `damage_hazards` stage, not the map.

use crate::maps::meta::{BoardSizes, TAG_HAZARD_PLACEMENT};
use crate::maps::rng::MapRng;
use crate::maps::standard::StandardMap;
use crate::maps::{GameMap, MapMeta, MapSettings};
use crate::types::{BoardState, Point, RulesError};

/// Go's `InnerBorderHazardsMap` (maps/hazards.go) — `hz_inner_wall`.
/// Standard setup plus one hazard ring inset 2 squares from the border,
/// laid once at setup and never changed.
pub struct InnerBorderHazardsMap;

/// Go's `ConcentricRingsHazardsMap` — `hz_rings`.
/// Standard setup plus concentric hazard rings at offsets 2, 4, … < width/2.
pub struct ConcentricRingsHazardsMap;

/// Go's `ColumnsHazardsMap` — `hz_columns`.
/// Standard setup plus hazards on every odd-x/odd-y square.
pub struct ColumnsHazardsMap;

/// Go's `DirectionalExpandingBoxMap` (maps/hazards.go) — `hz_grow_box`.
/// From a random start point (turn 1), one random side of the hazard
/// box grows by one row/column every 12 turns until the board is full.
pub struct DirectionalExpandingBoxMap;

impl GameMap for InnerBorderHazardsMap {
    fn id(&self) -> &'static str {
        "hz_inner_wall"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_inner_wall",
            author: "Battlesnake",
            description: "Creates a static map on turn 0 that is a 1-square wall of \
             hazard that is inset 2 squares from the edge of the board",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, then the single hazard ring.
    /// Hazards are appended after placement, so they never displace
    /// snakes or food — a snake can *start* standing on a hazard.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = StandardMap.setup_board(width, height, snake_ids, settings)?;
        let ring = draw_ring(board.width, board.height, 2, 2)?;
        board.hazards.extend(ring);
        Ok(board)
    }

    /// Go `PostUpdateBoard`: delegates to the standard map's food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)
    }
}

impl GameMap for ConcentricRingsHazardsMap {
    fn id(&self) -> &'static str {
        "hz_rings"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_rings",
            author: "Battlesnake",
            description: "Creates a static map where there are rings of hazard sauce \
             starting from the center with a 1 square space between the rings that has \
             no sauce",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, then concentric rings — Go's
    /// exact loop bound `offset < width/2` (integer division), so
    /// `width < 5` draws zero rings. On wide, short boards (e.g. 19x11)
    /// the width-only bound runs inner rings past their height:
    /// `y_start >= y_end` draws duplicated or inverted rows, so those
    /// rings stack on earlier rings' points. Go behaves the same — the
    /// port keeps it as-is, pinned by `hz_rings_19x11_setup_min.json`'s
    /// 108-point multiset (so, unlike the other two maps here, this
    /// map's hazards can contain duplicate points).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = StandardMap.setup_board(width, height, snake_ids, settings)?;
        let mut offset = 2;
        while offset < board.width / 2 {
            board
                .hazards
                .extend(draw_ring(board.width, board.height, offset, offset)?);
            offset += 2;
        }
        Ok(board)
    }

    /// Go `PostUpdateBoard`: delegates to the standard map's food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)
    }
}

impl GameMap for ColumnsHazardsMap {
    fn id(&self) -> &'static str {
        "hz_columns"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_columns",
            author: "Battlesnake",
            description: "Creates a static map on turn 0 that fills in odd squares, \
             i.e. (1,1), (1,3), (3,3) ... with hazard sauce",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, then hazards on every
    /// odd-x/odd-y square.
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        let mut board = StandardMap.setup_board(width, height, snake_ids, settings)?;
        for x in 0..board.width {
            for y in 0..board.height {
                if x % 2 == 1 && y % 2 == 1 {
                    board.hazards.push(Point::new(x, y));
                }
            }
        }
        Ok(board)
    }

    /// Go `PostUpdateBoard`: delegates to the standard map's food hook.
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)
    }
}

impl GameMap for DirectionalExpandingBoxMap {
    fn id(&self) -> &'static str {
        "hz_grow_box"
    }

    fn meta(&self) -> MapMeta {
        MapMeta {
            name: "hz_grow_box",
            author: "",
            description: "Creates an area of hazard that expands from a point with one \
             random side growing on a turn schedule.",
            version: 2,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[TAG_HAZARD_PLACEMENT],
        }
    }

    /// Go `SetupBoard`: the standard setup, delegated (grow never
    /// calls `Meta().Validate` — its refusals are exactly the standard
    /// setup's: the 16-snake `MaxPlayers` cap and `NoRoomForSnake`/
    /// `NoRoomForFood` on boards too small for the count).
    fn setup_board(
        &self,
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &MapSettings,
    ) -> Result<BoardState, RulesError> {
        StandardMap.setup_board(width, height, snake_ids, settings)
    }

    /// Go `PostUpdateBoard` (maps/hazards.go), a literal transliteration,
    /// op for op: the standard food hook first, then the box growth on
    /// the 12-turn schedule. The start point and the growth choices are
    /// re-derived from the same `GetRand(0)` stream on EVERY call — no
    /// per-game state, by design (Go has none either).
    fn post_update_board(
        &self,
        board: &mut BoardState,
        settings: &MapSettings,
    ) -> Result<(), RulesError> {
        StandardMap.post_update_board(board, settings)?;

        let current_turn = board.turn + 1;
        let start_turn = 1;
        let spawn_every_n_turns = 12;

        // no-op if we're not on a turn that spawns hazards
        if (current_turn - start_turn) % spawn_every_n_turns != 0 {
            return Ok(());
        }

        // no-op if we have spawned the entire board already — the RAW
        // hazard-list length (off-board points included; grow itself
        // never adds any, but the check is Go's, not a fixed one)
        if board.hazards.len() == (board.width * board.height) as usize {
            return Ok(());
        }

        let mut rng = settings.rand_for(0);
        let start_x = go_range(&mut *rng, 2, board.width - 2)?;
        let start_y = go_range(&mut *rng, 2, board.height - 2)?;

        if current_turn == start_turn {
            board.hazards.push(Point::new(start_x, start_y));
            return Ok(());
        }

        // Go's "top-left" carries the MAX y (Battlesnake y is up) —
        // kept under Go's names so the port diffs against Go line by line.
        let mut top_left = Point::new(start_x, start_y);
        let mut bottom_right = Point::new(start_x, start_y);

        let max_turns = (current_turn - start_turn) / spawn_every_n_turns;
        for i in 0..max_turns {
            // Go's direction strings, in Go's append order (the `Intn`
            // index depends on that order).
            let mut directions: Vec<GrowDirection> = Vec::new();
            if top_left.x > 0 {
                directions.push(GrowDirection::Left);
            }
            if top_left.y < board.height - 1 {
                directions.push(GrowDirection::Up);
            }
            if bottom_right.x < board.width - 1 {
                directions.push(GrowDirection::Right);
            }
            if bottom_right.y > 0 {
                directions.push(GrowDirection::Down);
            }
            if directions.is_empty() {
                return Ok(());
            }
            let choice = rng.intn(directions.len());
            let growth_direction = directions[choice];

            let add_hazards = i == max_turns - 1;

            match growth_direction {
                GrowDirection::Left => {
                    let x = top_left.x - 1;
                    if add_hazards {
                        for y in bottom_right.y..=top_left.y {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    top_left.x = x;
                }
                GrowDirection::Right => {
                    let x = bottom_right.x + 1;
                    if add_hazards {
                        for y in bottom_right.y..=top_left.y {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    bottom_right.x = x;
                }
                GrowDirection::Up => {
                    let y = top_left.y + 1;
                    if add_hazards {
                        for x in top_left.x..=bottom_right.x {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    top_left.y = y;
                }
                GrowDirection::Down => {
                    let y = bottom_right.y - 1;
                    if add_hazards {
                        for x in top_left.x..=bottom_right.x {
                            board.hazards.push(Point::new(x, y));
                        }
                    }
                    bottom_right.y = y;
                }
            }
        }
        Ok(())
    }
}

/// Go's `Rand.Range(min, max)` (inclusive): checks `max < min` FIRST,
/// before any draw — `MapRng::range` panics on `max < min` by its
/// documented trait contract, so the guard must fire before the call.
/// Go's seeded `Range(2, W-2)` on a 3-wide board panics with
/// `invalid argument to Intn` (its `Intn` bound check); the error keeps
/// that text, so DEV-2806's loop prints
/// "Error post-updating board with game map: invalid argument to Intn"
/// and exits 1 at the same game point where Go's CLI dies.
///
/// Divergence, by design: Go's `MinRand`/`MaxRand` return min/max there
/// without panicking; this errors for EVERY source (no fixture uses a
/// board 3 or fewer cells wide or tall — see the go-fixtures README).
fn go_range(rng: &mut dyn MapRng, min: i32, max: i32) -> Result<i32, RulesError> {
    if max < min {
        return Err(RulesError::Ruleset("invalid argument to Intn".into()));
    }
    Ok(rng.range(min, max))
}

/// Go's growth-direction strings, in Go's append order (the `Intn`
/// index depends on that order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrowDirection {
    Left,
    Up,
    Right,
    Down,
}

/// Port of Go's `drawRing` (maps/helpers.go): a ring of hazard points
/// inset from the board's border. Order matches Go exactly (horizontal
/// walls first, then the vertical walls without the corners). Error
/// texts verbatim via [`RulesError::Ruleset`].
fn draw_ring(
    board_width: i32,
    board_height: i32,
    horizontal_offset: i32,
    vertical_offset: i32,
) -> Result<Vec<Point>, RulesError> {
    if board_width < 1 {
        return Err(RulesError::Ruleset("board width too small".into()));
    }
    if board_height < 1 {
        return Err(RulesError::Ruleset("board height too small".into()));
    }
    if horizontal_offset >= board_width - 1 {
        return Err(RulesError::Ruleset("horizontal offset too large".into()));
    }
    if vertical_offset >= board_height - 1 {
        return Err(RulesError::Ruleset("vertical offset too large".into()));
    }
    if horizontal_offset < 1 {
        return Err(RulesError::Ruleset("horizontal offset too small".into()));
    }
    if vertical_offset < 1 {
        return Err(RulesError::Ruleset("vertical offset too small".into()));
    }

    // calculate the start/end point of the horizontal borders
    let x_start = horizontal_offset - 1;
    let x_end = board_width - horizontal_offset;

    // calculate start/end point of the vertical borders
    let y_start = vertical_offset - 1;
    let y_end = board_height - vertical_offset;

    let mut hazards = Vec::new();

    // draw horizontal walls
    for x in x_start..=x_end {
        hazards.push(Point::new(x, y_start));
        hazards.push(Point::new(x, y_end));
    }

    // draw vertical walls, but don't include corners that the
    // horizontal walls already included
    for y in y_start + 1..=y_end - 1 {
        hazards.push(Point::new(x_start, y));
        hazards.push(Point::new(x_end, y));
    }

    Ok(hazards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{MapRand, MapSettings};
    use crate::types::StandardSettings;
    use std::collections::HashSet;

    fn settings(rand: MapRand) -> MapSettings {
        MapSettings {
            standard: StandardSettings::default(),
            shrink_every_n_turns: 25,
            rand,
        }
    }

    /// The hazard list a map lays on a W×H board — spelled out
    /// independently per map so the delegation pin compares the map's
    /// own layout, not the production code path twice.
    type HazardsFn = Box<dyn Fn(i32, i32) -> Vec<Point>>;

    /// Port of Go's `TestInnerBorderHazardsMap`: 32/64/88 hazards on
    /// 11/19/25. Zero snake IDs mirrors Go's bare-board test setup.
    #[test]
    fn inner_wall_hazard_counts_match_go() {
        for (size, expected) in [(11, 32usize), (19, 64), (25, 88)] {
            let board = InnerBorderHazardsMap
                .setup_board(size, size, &[], &settings(MapRand::Min))
                .unwrap();
            assert!(!board.hazards.is_empty());
            assert_eq!(board.hazards.len(), expected, "{size}x{size}");
        }
    }

    /// Port of Go's `TestConcentricRingsHazardsMap`: 48 hazards on 11x11.
    #[test]
    fn rings_hazard_counts_match_go() {
        let board = ConcentricRingsHazardsMap
            .setup_board(11, 11, &[], &settings(MapRand::Min))
            .unwrap();
        assert!(!board.hazards.is_empty());
        assert_eq!(board.hazards.len(), 48);
    }

    /// Port of Go's `TestColumnsHazardsMap`: 25 hazards on 11x11 with
    /// the same spot checks (odd-x/odd-y squares only).
    #[test]
    fn columns_hazards_match_go() {
        let board = ColumnsHazardsMap
            .setup_board(11, 11, &[], &settings(MapRand::Min))
            .unwrap();
        assert!(!board.hazards.is_empty());
        assert_eq!(board.hazards.len(), 25);

        let points: HashSet<(i32, i32)> = board.hazards.iter().map(|p| (p.x, p.y)).collect();
        for present in [(1, 1), (1, 5), (9, 1), (9, 9)] {
            assert!(points.contains(&present), "{present:?} must be a hazard");
        }
        for absent in [(0, 1), (8, 4), (2, 2), (4, 9), (1, 0)] {
            assert!(!points.contains(&absent), "{absent:?} must not be a hazard");
        }
    }

    /// Port of Go's `TestDrawRing` error table: every guard, Go's exact
    /// text, plus Go's extra rows (`(19,1,4,4)`, `(19,1,6,6)`,
    /// `(14,7,6,6)` → "vertical offset too large"; `(18,10,8,8)` ok).
    #[test]
    fn draw_ring_errors_match_go() {
        let cases = [
            (0, 11, 2, 2, "board width too small"),
            (11, 0, 2, 2, "board height too small"),
            (11, 11, 10, 2, "horizontal offset too large"),
            (11, 11, 2, 10, "vertical offset too large"),
            (11, 11, 0, 2, "horizontal offset too small"),
            (11, 11, 2, 0, "vertical offset too small"),
            (19, 1, 4, 4, "vertical offset too large"),
            (19, 1, 6, 6, "vertical offset too large"),
            (14, 7, 6, 6, "vertical offset too large"),
        ];
        for (bw, bh, h, v, text) in cases {
            let err = draw_ring(bw, bh, h, v).unwrap_err();
            assert_eq!(err.to_string(), text, "draw_ring({bw},{bh},{h},{v})");
            assert!(matches!(err, RulesError::Ruleset(_)));
        }
        assert!(draw_ring(18, 10, 8, 8).is_ok());
    }

    /// Port of Go's `TestDrawRing` content checks: 32 points, no
    /// duplicates, the known spot points.
    #[test]
    fn draw_ring_content_matches_go() {
        let ring = draw_ring(11, 11, 2, 2).unwrap();
        assert!(!ring.is_empty());
        assert_eq!(ring.len(), 32);

        let seen: HashSet<(i32, i32)> = ring.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(seen.len(), ring.len(), "duplicates in the ring");
        for present in [
            (1, 1), // bottom left
            (1, 9), // top left
            (9, 1), // bottom right
            (9, 9), // top right
            (1, 5),
            (6, 1),
            (8, 9),
        ] {
            assert!(seen.contains(&present), "{present:?} missing from the ring");
        }
    }

    /// Each map's `meta()` equals Go's `maps/hazards.go` values exactly
    /// (name == id string, version 2, players 1/16, odd 7-25,
    /// hazard-placement tag).
    #[test]
    fn metadata_matches_go() {
        let expected: [(&'static dyn GameMap, &str, &str); 3] = [
            (
                &InnerBorderHazardsMap,
                "hz_inner_wall",
                "Creates a static map on turn 0 that is a 1-square wall of \
                 hazard that is inset 2 squares from the edge of the board",
            ),
            (
                &ConcentricRingsHazardsMap,
                "hz_rings",
                "Creates a static map where there are rings of hazard sauce \
                 starting from the center with a 1 square space between the \
                 rings that has no sauce",
            ),
            (
                &ColumnsHazardsMap,
                "hz_columns",
                "Creates a static map on turn 0 that fills in odd squares, \
                 i.e. (1,1), (1,3), (3,3) ... with hazard sauce",
            ),
        ];
        for (map, id, description) in expected {
            let m = map.meta();
            assert_eq!(map.id(), id);
            assert_eq!(m.name, id);
            assert_eq!(m.author, "Battlesnake");
            assert_eq!(m.description, description);
            assert_eq!(m.version, 2);
            assert_eq!(m.min_players, 1);
            assert_eq!(m.max_players, 16);
            assert_eq!(m.board_sizes, BoardSizes::Odd { min: 7, max: 25 });
            assert_eq!(m.tags, &[TAG_HAZARD_PLACEMENT]);
        }
    }

    /// Delegation pin: each map's `setup_board` output equals the
    /// standard setup's on a twin plus exactly the map's hazard list
    /// (same snakes, same food, hazards appended).
    #[test]
    fn setup_is_standard_plus_hazards() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        let cases: [(&dyn GameMap, HazardsFn); 3] = [
            (
                &InnerBorderHazardsMap,
                Box::new(|w, h| draw_ring(w, h, 2, 2).unwrap()),
            ),
            (
                &ConcentricRingsHazardsMap,
                Box::new(|w, h| {
                    let mut hazards = Vec::new();
                    let mut offset = 2;
                    while offset < w / 2 {
                        hazards.extend(draw_ring(w, h, offset, offset).unwrap());
                        offset += 2;
                    }
                    hazards
                }),
            ),
            (
                &ColumnsHazardsMap,
                Box::new(|w, h| {
                    let mut hazards = Vec::new();
                    for x in 0..w {
                        for y in 0..h {
                            if x % 2 == 1 && y % 2 == 1 {
                                hazards.push(Point::new(x, y));
                            }
                        }
                    }
                    hazards
                }),
            ),
        ];

        for (map, hazards_of) in cases {
            let mut expected = StandardMap.setup_board(11, 11, &ids, &s).unwrap();
            let hazards = hazards_of(11, 11);
            expected.hazards.extend(hazards.clone());

            let actual = map.setup_board(11, 11, &ids, &s).unwrap();
            assert_eq!(actual, expected, "{}", map.id());
        }
    }

    /// Delegation pin: each map's `post_update_board` equals the
    /// standard map's on a twin board (with `minimum_food: 3` and empty
    /// food it spawns 3).
    #[test]
    fn post_update_matches_standard() {
        let mut s = settings(MapRand::Min);
        s.standard.minimum_food = 3;
        let maps: [&dyn GameMap; 3] = [
            &InnerBorderHazardsMap,
            &ConcentricRingsHazardsMap,
            &ColumnsHazardsMap,
        ];
        for map in maps {
            let twin = || BoardState {
                turn: 3,
                width: 11,
                height: 11,
                food: vec![],
                snakes: vec![],
                hazards: vec![Point::new(1, 1)],
            };
            let mut expected = twin();
            let mut actual = twin();
            StandardMap.post_update_board(&mut expected, &s).unwrap();
            map.post_update_board(&mut actual, &s).unwrap();
            assert_eq!(actual, expected, "{}", map.id());
            assert_eq!(actual.food.len(), 3, "{}", map.id());
        }
    }

    /// `meta().validate` — a metadata-value test only (nothing in the
    /// CLI calls `validate`; Go's CLI never validates map metadata).
    #[test]
    fn meta_validate_matches_go() {
        let maps: [&dyn GameMap; 3] = [
            &InnerBorderHazardsMap,
            &ConcentricRingsHazardsMap,
            &ColumnsHazardsMap,
        ];
        for map in maps {
            let meta = map.meta();
            assert!(meta.validate(25, 25, 16).is_ok(), "{}", map.id());
            assert!(meta.validate(7, 7, 1).is_ok(), "{}", map.id());
            for (w, h) in [(8, 8), (26, 26)] {
                let err = meta.validate(w, h, 2).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "This map can only be played on these board sizes: \
                     7x7, 9x9, 11x11, 13x13, 15x15, 17x17, 19x19, 21x21, 23x23, 25x25",
                    "{} {w}x{h}",
                    map.id()
                );
            }
            let err = meta.validate(11, 11, 17).unwrap_err();
            assert_eq!(
                err.to_string(),
                "This map can only be played with 1-16 players",
                "{}",
                map.id()
            );
        }
    }

    /// E3 refusals, verified against a Go build of the fixture
    /// generator at 87e094e (setup errors with Go's `drawRing` text;
    /// Go's standard setup never fails first on these shapes):
    /// `go run . -map hz_inner_wall -width 9 -height 3 -snakes 1
    /// -turns 0 -rand min` → `setup: vertical offset too large`.
    #[test]
    fn setup_refusals_match_go() {
        let one = vec!["s0".to_string()];
        let two = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        let err = InnerBorderHazardsMap
            .setup_board(9, 3, &one, &s)
            .unwrap_err();
        assert_eq!(err.to_string(), "vertical offset too large");

        let err = ConcentricRingsHazardsMap
            .setup_board(19, 5, &one, &s)
            .unwrap_err();
        assert_eq!(err.to_string(), "vertical offset too large");

        // width < 5: Go's ring loop is empty (offset < width/2 = 1).
        let board = ConcentricRingsHazardsMap
            .setup_board(3, 3, &one, &s)
            .unwrap();
        assert!(board.hazards.is_empty());

        // Any size: even square boards place hazards.
        let board = ColumnsHazardsMap.setup_board(8, 8, &two, &s).unwrap();
        assert_eq!(board.hazards.len(), 16);
    }

    /// More than 16 snakes: `TooManySnakes` through the standard-setup
    /// delegation (Go's `ErrorTooManySnakes` from the map layer's
    /// `MaxPlayers`), with Go's Display text.
    #[test]
    fn setup_refuses_more_than_sixteen_snakes() {
        let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
        let s = settings(MapRand::Min);
        for map in [
            &InnerBorderHazardsMap as &dyn GameMap,
            &ConcentricRingsHazardsMap,
            &ColumnsHazardsMap,
            &DirectionalExpandingBoxMap,
        ] {
            let err = map.setup_board(11, 11, &ids, &s).unwrap_err();
            assert_eq!(err, RulesError::TooManySnakes, "{}", map.id());
        }
    }

    // -------------------------------------------------------------------
    // `hz_grow_box` (DEV-2793) — Go's `DirectionalExpandingBoxMap`
    // -------------------------------------------------------------------

    /// R1 — Go-test port (invariant, `Seeded`). Ports Go's
    /// `TestDirectionalExpandingBoxMap`: `WithSeed(2)`, an 11x11 board
    /// with NO snakes (Go's `NewBoardState(11,11)` never calls
    /// `InitializeSnakes`), `state.Turn = i; PostUpdateBoard` for 1000
    /// iterations — the turn is SET, never incremented, exactly as Go
    /// does — then 121 hazards.
    ///
    /// `Seeded(2)` is ChaCha8, not Go's `math/rand` seed 2. The
    /// property, "eventually fills 11x11", holds for any seed on a
    /// square board, which is why Go's assertion ports unchanged.
    #[test]
    fn directional_expanding_box_map_fills_the_board() {
        let s = settings(MapRand::Seeded(2));
        let mut board = DirectionalExpandingBoxMap
            .setup_board(11, 11, &[], &s)
            .unwrap();
        for i in 0..1000 {
            board.turn = i;
            DirectionalExpandingBoxMap
                .post_update_board(&mut board, &s)
                .unwrap();
        }
        assert!(!board.hazards.is_empty());
        assert_eq!(
            board.hazards.len(),
            121,
            "hazards should eventually fill the entire map"
        );
    }

    /// R2 — exact (MinRand, hand-derived and cross-checked against Go
    /// runs at 87e094e): the first four growths on 11x11. Driven by
    /// setting `board.turn = t - 1` and calling `post_update_board` —
    /// the schedule reads `turn + 1`.
    #[test]
    fn grow_box_exact_min_steps_match_go() {
        let s = settings(MapRand::Min);
        let mut board = DirectionalExpandingBoxMap
            .setup_board(11, 11, &[], &s)
            .unwrap();

        let grow_to = |t: i32, board: &mut BoardState| {
            board.turn = t - 1;
            DirectionalExpandingBoxMap
                .post_update_board(board, &s)
                .unwrap();
        };

        grow_to(1, &mut board);
        assert_eq!(pts(&board.hazards), [(2, 2)], "turn 1: the start point");

        grow_to(13, &mut board);
        assert_eq!(
            pts(&board.hazards),
            [(2, 2), (1, 2)],
            "turn 13: left column"
        );

        grow_to(25, &mut board);
        assert_eq!(
            pts(&board.hazards),
            [(2, 2), (1, 2), (0, 2)],
            "turn 25: second left column"
        );

        grow_to(37, &mut board);
        assert_eq!(
            pts(&board.hazards),
            [(2, 2), (1, 2), (0, 2), (0, 3), (1, 3), (2, 3)],
            "turn 37: the first up row (6 total)"
        );
    }

    /// R2 — exact (MaxRand, cross-checked against Go): the start is
    /// `Range`'s max `(9,9)` and the first step grows `Down` (MaxRand
    /// picks the last of `[Left, Up, Right, Down]`), adding `(9,8)`.
    /// Off-turn calls leave the hazards unchanged (the schedule no-op).
    #[test]
    fn grow_box_exact_max_steps_and_off_turn_noop_match_go() {
        let s = settings(MapRand::Max);
        let mut board = DirectionalExpandingBoxMap
            .setup_board(11, 11, &[], &s)
            .unwrap();

        board.turn = 0; // current_turn 1
        DirectionalExpandingBoxMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(pts(&board.hazards), [(9, 9)], "turn 1: the MaxRand start");

        board.turn = 12; // current_turn 13
        DirectionalExpandingBoxMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(
            pts(&board.hazards),
            [(9, 9), (9, 8)],
            "turn 13: the first Down row"
        );

        // Off-turn: current_turn 6 is not on the 12-turn schedule.
        let before = board.hazards.clone();
        board.turn = 5;
        DirectionalExpandingBoxMap
            .post_update_board(&mut board, &s)
            .unwrap();
        assert_eq!(board.hazards, before, "turn 6: off-schedule no-op");
    }

    /// `hazards` as `(x, y)` pairs (test-local projection).
    fn pts(hazards: &[Point]) -> Vec<(i32, i32)> {
        hazards.iter().map(|p| (p.x, p.y)).collect()
    }

    /// R3 — invariant (`Seeded`), one seed × one size: drive the
    /// hooks-only loop (setup with ZERO snakes, so assertions isolate
    /// the hazard logic) with incrementing `board.turn` until one full
    /// growth period past full, asserting the growth invariants at
    /// every turn.
    ///
    /// * Hazards change only on schedule turns `(turn + 1 - 1) % 12 == 0`.
    /// * The first hazard appears at `board.turn == 0`, inside Go's
    ///   `Range` bounds `[2, W-2] × [2, H-2]`.
    /// * On-board hazards never repeat a point; after every step the
    ///   on-board set is exactly a rectangle containing the start.
    /// * Each step before full adds exactly one full row or column of
    ///   that rectangle; the step at the full turn is the last (the
    ///   raw-full check — and independently the empty directions list
    ///   — returns first on every later schedule turn).
    /// * The board is full exactly at `turn + 1 == 12*(W+H-2)+1`, never
    ///   before — the last raw-count change is exactly at the full turn.
    fn grow_box_progression_invariants(seed: u64, width: i32, height: i32) {
        let s = settings(MapRand::Seeded(seed));
        let mut board = DirectionalExpandingBoxMap
            .setup_board(width, height, &[], &s)
            .unwrap();
        assert!(board.hazards.is_empty(), "setup lays no hazards");

        let full_turn = 12 * (width + height - 2) + 1; // current_turn at full
        let final_turn = full_turn + 12; // one period past full

        let mut prev_set: Vec<(i32, i32)> = Vec::new();
        let mut last_change_turn = 0; // the turn whose call last grew the set
        for current_turn in 1..=final_turn {
            board.turn = current_turn - 1;
            DirectionalExpandingBoxMap
                .post_update_board(&mut board, &s)
                .unwrap_or_else(|e| {
                    panic!("seed {seed} {width}x{height} turn {current_turn}: {e}")
                });
            let set: Vec<(i32, i32)> = pts(&board.hazards);

            let on_schedule = (current_turn - 1) % 12 == 0;
            if !on_schedule {
                assert_eq!(
                    set, prev_set,
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     hazards changed off-schedule"
                );
                continue;
            }

            // On-board points never repeat (a rectangle built from
            // disjoint rows/columns).
            let mut sorted = set.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(
                sorted.len(),
                set.len(),
                "seed {seed} {width}x{height} turn {current_turn}: repeated point"
            );

            if set.is_empty() {
                // Only legal before the first hazard — never happens (the
                // first schedule turn is current_turn 1).
                panic!("seed {seed} {width}x{height}: no hazard at turn {current_turn}");
            }

            // The set is exactly a rectangle [x0..=x1] × [y0..=y1].
            let x0 = set.iter().map(|p| p.0).min().unwrap();
            let x1 = set.iter().map(|p| p.0).max().unwrap();
            let y0 = set.iter().map(|p| p.1).min().unwrap();
            let y1 = set.iter().map(|p| p.1).max().unwrap();
            assert_eq!(
                set.len(),
                ((x1 - x0 + 1) * (y1 - y0 + 1)) as usize,
                "seed {seed} {width}x{height} turn {current_turn}: \
                 not a full rectangle {x0}..={x1} × {y0}..={y1}"
            );

            if current_turn == 1 {
                // The start point, within Go's Range bounds.
                assert_eq!(set.len(), 1, "the first schedule turn lays one point");
                let (sx, sy) = set[0];
                assert!(
                    (2..=width - 2).contains(&sx) && (2..=height - 2).contains(&sy),
                    "seed {seed} {width}x{height}: start ({sx},{sy}) outside \
                     Go's Range bounds"
                );
            } else {
                // The step added exactly one full row or column of the
                // NEW rectangle (and nothing else).
                let added: Vec<&(i32, i32)> =
                    set.iter().filter(|p| !prev_set.contains(p)).collect();
                assert_eq!(
                    added.len() + prev_set.len(),
                    set.len(),
                    "seed {seed} {width}x{height} turn {current_turn}: \
                     the step removed or duplicated cells"
                );
                if added.is_empty() {
                    // At/past full: nothing may be added — the raw-full
                    // check fired.
                    assert!(
                        set.len() == (width * height) as usize,
                        "seed {seed} {width}x{height} turn {current_turn}: \
                         no-op before the board is full"
                    );
                } else {
                    assert!(
                        current_turn <= full_turn,
                        "seed {seed} {width}x{height} turn {current_turn}: \
                         grew past the full turn {full_turn}"
                    );
                    let all_same_x = added.windows(2).all(|w| w[0].0 == w[1].0);
                    let all_same_y = added.windows(2).all(|w| w[0].1 == w[1].1);
                    assert!(
                        (all_same_x && added.len() == (y1 - y0 + 1) as usize)
                            || (all_same_y && added.len() == (x1 - x0 + 1) as usize),
                        "seed {seed} {width}x{height} turn {current_turn}: \
                         the step did not add one full row or column: {added:?}"
                    );
                    last_change_turn = current_turn;
                }
            }
            prev_set = set;
        }

        // Full exactly at the full turn — never before, never after.
        assert_eq!(
            last_change_turn, full_turn,
            "seed {seed} {width}x{height}: the last growth was not the full turn"
        );
        assert_eq!(
            prev_set.len(),
            (width * height) as usize,
            "seed {seed} {width}x{height}: the terminal count"
        );
    }

    /// R3 — invariant (`Seeded`): the growth table across seeds 0..64
    /// and the fixture sizes (including the non-square shapes where
    /// W ≠ H shows up, and 4x4/5x5 — the smallest boards whose
    /// `Range(2, W-2)` bounds are legal, covering `go_range` there).
    #[test]
    fn grow_box_seeded_invariants_hold() {
        for seed in 0..64u64 {
            for (w, h) in [
                (7, 7),
                (11, 11),
                (25, 25),
                (8, 8),
                (19, 11),
                (11, 19),
                (5, 5),
                (4, 4),
            ] {
                grow_box_progression_invariants(seed, w, h);
            }
        }
    }

    /// R4 — exact (Seeded(7), cross-checked against Go): on boards 3
    /// wide/tall the turn-0 `post_update_board` returns Go's `Intn`
    /// panic text as an error (3x3: both ranges empty; 11x3: the Y
    /// range), and the hazards are unchanged — food may have spawned
    /// first, which matches Go's op order. The driver loop surfaces
    /// this as `Error post-updating board with game map: …`, exit 1,
    /// at the same game point where Go's CLI dies.
    #[test]
    fn grow_box_tiny_board_errors_like_go_seeded() {
        for (w, h) in [(3, 3), (11, 3)] {
            let s = settings(MapRand::Seeded(7));
            let one = vec!["s0".to_string()];
            let mut board = DirectionalExpandingBoxMap
                .setup_board(w, h, &one, &s)
                .unwrap();
            board.turn = 0;
            let before = board.hazards.clone();
            let err = DirectionalExpandingBoxMap
                .post_update_board(&mut board, &s)
                .unwrap_err();
            assert_eq!(err.to_string(), "invalid argument to Intn", "{w}x{h}");
            assert!(matches!(err, RulesError::Ruleset(_)), "{w}x{h}");
            assert_eq!(
                board.hazards, before,
                "{w}x{h}: hazards unchanged (food may have spawned first — Go's op order)"
            );
        }
    }

    /// R4b — direct `go_range` unit test: for every RNG source the
    /// guard errors BEFORE any draw (Min/Max return min/max without
    /// panicking in Go — a later "fix" that drops the guard for them
    /// must fail here), and a degenerate-but-legal `max == min` range
    /// draws.
    #[test]
    fn go_range_errors_for_every_source_before_any_draw() {
        for rand in [MapRand::Min, MapRand::Max, MapRand::Seeded(7)] {
            let s = settings(rand);
            let mut rng = s.rand_for(0);
            let err = go_range(&mut *rng, 2, 1).unwrap_err();
            assert_eq!(err.to_string(), "invalid argument to Intn", "{rand:?}");
            assert!(matches!(err, RulesError::Ruleset(_)), "{rand:?}");
            assert_eq!(go_range(&mut *rng, 2, 2).unwrap(), 2, "{rand:?}");
        }
    }

    /// R5 — exact (Min): `setup_board` is the standard setup (same
    /// snakes, same food, no hazards) and inherits its refusals — the
    /// 16-snake `TooManySnakes` cap. No `MapMeta::validate` call
    /// exists (grow never calls `Meta().Validate`; grep'd in the
    /// clippy sweep — see the PR).
    #[test]
    fn grow_box_setup_delegates_to_standard() {
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let s = settings(MapRand::Min);

        let expected = StandardMap.setup_board(11, 11, &ids, &s).unwrap();
        let actual = DirectionalExpandingBoxMap
            .setup_board(11, 11, &ids, &s)
            .unwrap();
        assert_eq!(actual, expected);
        assert!(actual.hazards.is_empty(), "setup lays no hazards");

        let ids: Vec<String> = (0..17).map(|i| format!("s{i}")).collect();
        let err = DirectionalExpandingBoxMap
            .setup_board(11, 11, &ids, &s)
            .unwrap_err();
        assert_eq!(err, RulesError::TooManySnakes);
    }

    /// R6 — exact: `meta()` equals Go's `maps/hazards.go` values (no
    /// Author — Go's `Metadata` has no field for it, and `map info`
    /// prints an empty author line).
    #[test]
    fn grow_box_metadata_matches_go() {
        let m = DirectionalExpandingBoxMap.meta();
        assert_eq!(DirectionalExpandingBoxMap.id(), "hz_grow_box");
        assert_eq!(m.name, "hz_grow_box");
        assert_eq!(m.author, "");
        assert_eq!(
            m.description,
            "Creates an area of hazard that expands from a point with one \
             random side growing on a turn schedule."
        );
        assert_eq!(m.version, 2);
        assert_eq!(m.min_players, 1);
        assert_eq!(m.max_players, 16);
        assert_eq!(m.board_sizes, BoardSizes::Odd { min: 7, max: 25 });
        assert_eq!(m.tags, &[TAG_HAZARD_PLACEMENT]);
    }
}
