//! Map metadata — the port of Go's `maps.Metadata`, its board-size
//! descriptor and its `Validate` error text.

use crate::types::RulesError;

pub const TAG_EXPERIMENTAL: &str = "experimental";
pub const TAG_SNAKE_PLACEMENT: &str = "snake-placement";
pub const TAG_HAZARD_PLACEMENT: &str = "hazard-placement";
pub const TAG_FOOD_PLACEMENT: &str = "food-placement";

/// Port of Go's `maps.Metadata`. Non-functional: the registry's
/// descriptive surface, and (via [`MapMeta::validate`]) Go's exact
/// validation errors for a map that refuses a board size or player
/// count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapMeta {
    pub name: &'static str,
    pub author: &'static str,
    pub description: &'static str,
    /// Incremented on every map change (Go `Version`).
    pub version: u32,
    /// 0 means "no limit", exactly as in Go (`MinPlayers != 0` guard).
    pub min_players: usize,
    /// 0 means "no limit".
    pub max_players: usize,
    pub board_sizes: BoardSizes,
    pub tags: &'static [&'static str],
}

/// Port of Go's `sizes` (AnySize/FixedSizes/OddSizes collapsed into an
/// enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardSizes {
    /// Go `AnySize()`: any board passes.
    Any,
    /// Go `FixedSizes(...)`: only the listed exact dimensions pass.
    Fixed(&'static [(i32, i32)]),
    /// Square boards with side lengths `min, min+2, …` up to and
    /// including `max` (Go `OddSizes(min, max)` = 7..=25 for the
    /// existing maps). Parity is relative to `min`, not absolute
    /// oddness: an even `min` yields even sides.
    Odd { min: i32, max: i32 },
}

impl BoardSizes {
    /// Go's `sizes.IsAllowable`.
    pub fn is_allowable(&self, width: i32, height: i32) -> bool {
        match self {
            BoardSizes::Any => true,
            BoardSizes::Fixed(list) => list.iter().any(|&(w, h)| w == width && h == height),
            BoardSizes::Odd { min, max } => {
                width == height && (*min..=*max).contains(&width) && (width - min) % 2 == 0
            }
        }
    }

    /// `"7x7"`, `"9x9"`, … — the sizes in Go's iteration order (the
    /// `Validate` error text joins these with `", "`).
    pub fn display_list(&self) -> Vec<String> {
        let dimensions: Vec<(i32, i32)> = match self {
            BoardSizes::Any => return Vec::new(),
            BoardSizes::Fixed(list) => list.to_vec(),
            BoardSizes::Odd { min, max } => (*min..=*max).step_by(2).map(|i| (i, i)).collect(),
        };
        dimensions
            .into_iter()
            .map(|(w, h)| format!("{w}x{h}"))
            .collect()
    }
}

impl MapMeta {
    /// Port of Go's `maps.Metadata.Validate`, error text verbatim:
    /// `"This map can only be played on these board sizes: {list}"`
    /// and `"This map can only be played with {min}-{max} players"`
    /// (same text for both the min and max violation).
    ///
    /// A rules-crate API with zero call sites in this task: Go's CLI
    /// never validates map metadata (only `hazard_pits` and
    /// `rivers_and_bridges` call `Meta().Validate`, from their own
    /// `SetupBoard`), and this port keeps that shape — later map cards
    /// and `map info` (DEV-2790) are the consumers.
    pub fn validate(&self, width: i32, height: i32, player_count: usize) -> Result<(), RulesError> {
        if !self.board_sizes.is_allowable(width, height) {
            let sizes = self.board_sizes.display_list().join(", ");
            return Err(RulesError::Ruleset(format!(
                "This map can only be played on these board sizes: {sizes}"
            )));
        }

        if self.min_players != 0 && player_count < self.min_players {
            return Err(RulesError::Ruleset(format!(
                "This map can only be played with {}-{} players",
                self.min_players, self.max_players
            )));
        }

        if self.max_players != 0 && player_count > self.max_players {
            return Err(RulesError::Ruleset(format!(
                "This map can only be played with {}-{} players",
                self.min_players, self.max_players
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn odd_7_25() -> MapMeta {
        MapMeta {
            name: "Test",
            author: "Test Author",
            description: "Test description",
            version: 1,
            min_players: 1,
            max_players: 16,
            board_sizes: BoardSizes::Odd { min: 7, max: 25 },
            tags: &[],
        }
    }

    #[test]
    fn is_allowable_any() {
        assert!(BoardSizes::Any.is_allowable(7, 7));
        assert!(BoardSizes::Any.is_allowable(8, 12));
        assert!(BoardSizes::Any.is_allowable(1, 100));
    }

    #[test]
    fn is_allowable_fixed() {
        let fixed = BoardSizes::Fixed(&[(9, 11), (11, 11)]);
        assert!(fixed.is_allowable(9, 11));
        assert!(fixed.is_allowable(11, 11));
        assert!(!fixed.is_allowable(11, 9));
        assert!(!fixed.is_allowable(9, 9));
    }

    #[test]
    fn is_allowable_odd() {
        let odd = BoardSizes::Odd { min: 7, max: 25 };
        // 7x7 and 25x25 yes, 8x8 and 26x26 no — the exact boundaries.
        assert!(odd.is_allowable(7, 7));
        assert!(odd.is_allowable(25, 25));
        assert!(!odd.is_allowable(8, 8));
        assert!(!odd.is_allowable(26, 26));
        // Even side lengths and non-square boards never pass.
        assert!(!odd.is_allowable(11, 10));
        assert!(!odd.is_allowable(10, 11));
        assert!(!odd.is_allowable(6, 6));
        // Exactly at min and one outside on each side.
        assert!(odd.is_allowable(9, 9));
        assert!(!odd.is_allowable(5, 5));
    }

    /// Go's `OddSizes` enumerates `min, min+2, …` and `IsAllowable` matches
    /// exactly that list, so with an even `min` the allowable sizes are even
    /// and `is_allowable` must agree with `display_list` (arena#377 carry-over:
    /// the old `width % 2 == 1` arm rejected the sizes `display_list` lists).
    #[test]
    fn is_allowable_odd_with_even_min_accepts_exactly_the_display_list() {
        let odd = BoardSizes::Odd { min: 8, max: 12 };
        let list = odd.display_list();
        assert_eq!(list, ["8x8", "10x10", "12x12"]);
        for size in &list {
            let (w, h) = size.split_once('x').expect("WxH");
            let (w, h): (i32, i32) = (w.parse().unwrap(), h.parse().unwrap());
            assert!(odd.is_allowable(w, h), "{size} must be allowable");
        }
        // Odd sides inside the range are NOT in Go's enumeration — parity is
        // relative to `min`, not absolute oddness.
        assert!(!odd.is_allowable(9, 9));
        assert!(!odd.is_allowable(11, 11));
        // Boundaries: one below `min`, one above `max`.
        assert!(!odd.is_allowable(7, 7));
        assert!(!odd.is_allowable(13, 13));
        // Non-square boards never pass.
        assert!(!odd.is_allowable(8, 10));
        assert!(!odd.is_allowable(10, 8));
    }

    #[test]
    fn display_list_odd_enumerates_every_size() {
        let odd = BoardSizes::Odd { min: 7, max: 25 };
        let list = odd.display_list();
        assert_eq!(
            list,
            [
                "7x7", "9x9", "11x11", "13x13", "15x15", "17x17", "19x19", "21x21", "23x23",
                "25x25"
            ]
        );
    }

    #[test]
    fn display_list_fixed_and_any() {
        assert_eq!(BoardSizes::Any.display_list(), Vec::<String>::new());
        assert_eq!(
            BoardSizes::Fixed(&[(9, 11)]).display_list(),
            vec!["9x11".to_string()]
        );
    }

    /// Go's `Validate` size error text, verbatim.
    #[test]
    fn validate_size_error_text_is_go_verbatim() {
        let meta = odd_7_25();
        let err = meta.validate(8, 8, 2).unwrap_err();
        assert_eq!(
            err.to_string(),
            "This map can only be played on these board sizes: \
             7x7, 9x9, 11x11, 13x13, 15x15, 17x17, 19x19, 21x21, 23x23, 25x25"
        );
    }

    /// The player error text, same for both below-min and above-max.
    #[test]
    fn validate_player_error_text_is_go_verbatim_both_sides() {
        let meta = odd_7_25();
        // Below min.
        let below = meta.validate(11, 11, 0).unwrap_err();
        assert_eq!(
            below.to_string(),
            "This map can only be played with 1-16 players"
        );
        // Above max.
        let above = meta.validate(11, 11, 17).unwrap_err();
        assert_eq!(
            above.to_string(),
            "This map can only be played with 1-16 players"
        );
        // Boundaries pass: exactly min, exactly max.
        assert!(meta.validate(11, 11, 1).is_ok());
        assert!(meta.validate(11, 11, 16).is_ok());
    }

    /// `min_players: 0` / `max_players: 0` mean no limit (Go's
    /// `!= 0` guards).
    #[test]
    fn validate_zero_limits_mean_no_limit() {
        let no_min = MapMeta {
            min_players: 0,
            max_players: 4,
            ..odd_7_25()
        };
        assert!(no_min.validate(11, 11, 0).is_ok());
        assert!(no_min.validate(11, 11, 4).is_ok());
        assert_eq!(
            no_min.validate(11, 11, 5).unwrap_err().to_string(),
            "This map can only be played with 0-4 players"
        );

        let no_max = MapMeta {
            min_players: 2,
            max_players: 0,
            ..odd_7_25()
        };
        assert!(no_max.validate(11, 11, 1000).is_ok());
        assert!(no_max.validate(11, 11, 2).is_ok());
        assert_eq!(
            no_max.validate(11, 11, 1).unwrap_err().to_string(),
            "This map can only be played with 2-0 players"
        );
    }

    /// Size is checked before players (Go's order): a wrong size with a
    /// wrong player count reports the size error.
    #[test]
    fn validate_checks_size_before_players() {
        let meta = odd_7_25();
        let err = meta.validate(8, 8, 99).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("This map can only be played on these board sizes")
        );
    }
}
