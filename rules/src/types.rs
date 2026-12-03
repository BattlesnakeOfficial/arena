use serde::{Deserialize, Serialize};

/// A 2D coordinate on the game board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    /// Manhattan distance between two points.
    pub fn manhattan_distance(self, other: Point) -> i32 {
        (self.x - other.x).abs() + (self.y - other.y).abs()
    }
}

/// Why a snake was eliminated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EliminationCause {
    NotEliminated,
    OutOfHealth,
    OutOfBounds,
    SelfCollision,
    Collision,
    HeadToHeadCollision,
    Hazard,
}

impl EliminationCause {
    pub fn is_eliminated(&self) -> bool {
        !matches!(self, EliminationCause::NotEliminated)
    }

    /// The arena frame/viewer vocabulary: the death-cause string persisted
    /// in game frames (and consumed by the board viewer, game pages and
    /// highlight detectors). MUST NOT change — stored frames depend on it.
    /// `NotEliminated` is `""` (alive snakes carry no `Death`).
    pub fn arena_slug(&self) -> &'static str {
        match self {
            EliminationCause::NotEliminated => "",
            EliminationCause::OutOfHealth => "out-of-health",
            EliminationCause::OutOfBounds => "wall-collision",
            EliminationCause::SelfCollision => "self-collision",
            EliminationCause::Collision => "snake-collision",
            EliminationCause::HeadToHeadCollision => "head-collision",
            EliminationCause::Hazard => "hazard",
        }
    }

    /// The Go rules vocabulary (`rules/constants.go`), used by the
    /// battlesnake CLI for board parity with play.battlesnake.com.
    /// Identical to [`Self::arena_slug`] except `SelfCollision` →
    /// `"snake-self-collision"`.
    pub fn go_slug(&self) -> &'static str {
        match self {
            EliminationCause::NotEliminated => "",
            EliminationCause::OutOfHealth => "out-of-health",
            EliminationCause::OutOfBounds => "wall-collision",
            EliminationCause::SelfCollision => "snake-self-collision",
            EliminationCause::Collision => "snake-collision",
            EliminationCause::HeadToHeadCollision => "head-collision",
            EliminationCause::Hazard => "hazard",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snake {
    pub id: String,
    pub body: Vec<Point>,
    pub health: i32,
    pub eliminated_cause: EliminationCause,
    pub eliminated_by: String,
    pub eliminated_on_turn: i32,
}

impl Snake {
    /// # Panics
    ///
    /// Panics on empty body. `move_snakes` returns
    /// `Err(RulesError::ZeroLengthSnake)` before calling this.
    pub fn head(&self) -> Point {
        self.body[0]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardState {
    pub turn: i32,
    pub width: i32,
    pub height: i32,
    pub food: Vec<Point>,
    pub snakes: Vec<Snake>,
    pub hazards: Vec<Point>,
}

impl BoardState {
    /// Hazard entries that are actually on the board.
    ///
    /// Snail Mode (see [`crate::snail`]) stores pending-trail bookkeeping as
    /// out-of-bounds points inside `hazards` (Go map parity). Anything
    /// user-facing -- snake /move payloads, board-viewer frames -- must use
    /// this view instead of raw `hazards` so bookkeeping points never leak.
    /// Duplicates (stacked hazards) are preserved.
    pub fn on_board_hazards(&self) -> impl Iterator<Item = &Point> {
        self.hazards
            .iter()
            .filter(|p| p.x >= 0 && p.x < self.width && p.y >= 0 && p.y < self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

impl Direction {
    /// Delta for each direction: Up=(0,1), Down=(0,-1), Left=(-1,0), Right=(1,0).
    pub fn to_delta(self) -> (i32, i32) {
        match self {
            Direction::Up => (0, 1),
            Direction::Down => (0, -1),
            Direction::Left => (-1, 0),
            Direction::Right => (1, 0),
        }
    }
}

impl std::str::FromStr for Direction {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "up" => Ok(Direction::Up),
            "down" => Ok(Direction::Down),
            "left" => Ok(Direction::Left),
            "right" => Ok(Direction::Right),
            _ => Err(()),
        }
    }
}

impl std::fmt::Display for Direction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Direction::Up => write!(f, "up"),
            Direction::Down => write!(f, "down"),
            Direction::Left => write!(f, "left"),
            Direction::Right => write!(f, "right"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SnakeMove {
    pub id: String,
    pub direction: Direction,
}

/// Settings for the standard game rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandardSettings {
    /// Percent chance of spawning food each turn (default 15).
    pub food_spawn_chance: i32,
    /// Minimum food on the board (default 1).
    pub minimum_food: i32,
    /// Health damage per hazard tile per turn (default 14).
    pub hazard_damage_per_turn: i32,
}

impl Default for StandardSettings {
    fn default() -> Self {
        Self {
            food_spawn_chance: 15,
            minimum_food: 1,
            hazard_damage_per_turn: 14,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesError {
    NoMoveFound(String),
    ZeroLengthSnake(String),
    NoRoomForFood,
    /// Royale games can't shrink more frequently than every turn
    /// (`shrink_every_n_turns < 1`).
    InvalidShrinkFrequency,
    /// Go's `ErrorTooManySnakes` ("too many snakes for fixed start
    /// positions"): the snake count exceeds what the chosen placement
    /// algorithm supports (8 fixed positions; 16 distributed; 8 on
    /// square boards under [`BOARD_SIZE_SMALL`] wide, where Go's ladder
    /// refuses before random placement is reached).
    TooManySnakes,
    /// Go's `ErrorNoRoomForSnake` ("not enough space to place snake"):
    /// random placement ran out of candidate squares (even, unoccupied,
    /// non-center points).
    NoRoomForSnake,
    /// Go's `RulesetError(string)` — an error from a map/ruleset's own
    /// logic, carried as text (e.g. Go's `maps.Metadata.Validate`
    /// messages). The map layer's `setup_board` refusals render through
    /// this.
    Ruleset(String),
}

impl std::fmt::Display for RulesError {
    /// Single-line messages: a `main() -> Result` CLI boundary prints
    /// Debug for non-Report errors, which wrecks multi-line messages.
    /// The two ID-carrying variants include the ID (deliberate
    /// enrichment over Go's bare constants — dropping it would hide the
    /// actionable part).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RulesError::NoMoveFound(id) => {
                write!(f, "move not provided for snake {id}")
            }
            RulesError::ZeroLengthSnake(id) => {
                write!(f, "snake {id} is length zero")
            }
            RulesError::NoRoomForFood => {
                write!(f, "not enough space to place food")
            }
            RulesError::InvalidShrinkFrequency => {
                write!(
                    f,
                    "royale game can't shrink more frequently than every turn"
                )
            }
            RulesError::TooManySnakes => {
                write!(f, "too many snakes for fixed start positions")
            }
            RulesError::NoRoomForSnake => {
                write!(f, "not enough space to place snake")
            }
            RulesError::Ruleset(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for RulesError {}

pub const SNAKE_MAX_HEALTH: i32 = 100;
pub const SNAKE_START_SIZE: usize = 3;
pub const BOARD_SIZE_MEDIUM: i32 = 11;
/// Go's `BoardSizeSmall`: the width at which square boards switch from
/// random to fixed placement and food.
pub const BOARD_SIZE_SMALL: i32 = 7;
/// Go's `PlaceManySnakesDistributed` cap: the largest snake count any
/// placement algorithm supports.
pub const MAX_SNAKES: usize = 16;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manhattan_distance_same_point() {
        assert_eq!(Point::new(0, 0).manhattan_distance(Point::new(0, 0)), 0);
    }

    #[test]
    fn manhattan_distance_adjacent() {
        assert_eq!(Point::new(0, 0).manhattan_distance(Point::new(1, 0)), 1);
        assert_eq!(Point::new(0, 0).manhattan_distance(Point::new(0, 1)), 1);
    }

    #[test]
    fn manhattan_distance_diagonal_and_far() {
        assert_eq!(Point::new(0, 0).manhattan_distance(Point::new(1, 1)), 2);
        assert_eq!(Point::new(0, 0).manhattan_distance(Point::new(5, 5)), 10);
        assert_eq!(Point::new(3, 4).manhattan_distance(Point::new(7, 2)), 6);
    }

    #[test]
    fn manhattan_distance_negative_coords() {
        assert_eq!(Point::new(-1, -1).manhattan_distance(Point::new(1, 1)), 4);
    }

    #[test]
    fn arena_slug_table() {
        use EliminationCause::*;
        assert_eq!(NotEliminated.arena_slug(), "");
        assert_eq!(OutOfHealth.arena_slug(), "out-of-health");
        assert_eq!(OutOfBounds.arena_slug(), "wall-collision");
        assert_eq!(SelfCollision.arena_slug(), "self-collision");
        assert_eq!(Collision.arena_slug(), "snake-collision");
        assert_eq!(HeadToHeadCollision.arena_slug(), "head-collision");
        assert_eq!(Hazard.arena_slug(), "hazard");
    }

    #[test]
    fn go_slug_table() {
        use EliminationCause::*;
        assert_eq!(NotEliminated.go_slug(), "");
        assert_eq!(OutOfHealth.go_slug(), "out-of-health");
        assert_eq!(OutOfBounds.go_slug(), "wall-collision");
        assert_eq!(SelfCollision.go_slug(), "snake-self-collision");
        assert_eq!(Collision.go_slug(), "snake-collision");
        assert_eq!(HeadToHeadCollision.go_slug(), "head-collision");
        assert_eq!(Hazard.go_slug(), "hazard");
    }

    /// All seven Display texts, single-line, `TooManySnakes` and
    /// `NoRoomForSnake` with Go's exact error-constant texts, and the
    /// ID-carrying variants including their ID. Also proves `RulesError`
    /// is an `std::error::Error` (the impl compiles and formats).
    #[test]
    fn rules_error_display_texts() {
        use RulesError::*;
        assert_eq!(
            NoMoveFound("snake-7".into()).to_string(),
            "move not provided for snake snake-7"
        );
        assert_eq!(
            ZeroLengthSnake("s".into()).to_string(),
            "snake s is length zero"
        );
        assert_eq!(NoRoomForFood.to_string(), "not enough space to place food");
        assert_eq!(
            InvalidShrinkFrequency.to_string(),
            "royale game can't shrink more frequently than every turn"
        );
        assert_eq!(
            TooManySnakes.to_string(),
            "too many snakes for fixed start positions"
        );
        assert_eq!(
            NoRoomForSnake.to_string(),
            "not enough space to place snake"
        );
        assert_eq!(
            Ruleset("This map can only be played with 1-16 players".into()).to_string(),
            "This map can only be played with 1-16 players"
        );

        // Single-line: no newlines in any fixed message (the CLI
        // boundary prints Debug for non-Report errors, which wrecks
        // multi-line messages). `Ruleset` passes caller text through —
        // its callers (later map cards) own their own line discipline.
        for err in [
            NoMoveFound("a b".into()),
            ZeroLengthSnake("x y".into()),
            NoRoomForFood,
            InvalidShrinkFrequency,
            TooManySnakes,
            NoRoomForSnake,
            Ruleset("text".into()),
        ] {
            assert!(!err.to_string().contains('\n'), "{err:?}");
        }

        // std::error::Error impl: the source() and description paths
        // exist (returns none for these leaf errors).
        fn assert_error<E: std::error::Error>(err: &E) {
            assert!(err.source().is_none());
        }
        assert_error(&TooManySnakes);
    }

    /// The two vocabularies differ ONLY for SelfCollision: arena frames
    /// say "self-collision", Go's rules (and the CLI's parity output) say
    /// "snake-self-collision".
    #[test]
    fn slugs_differ_only_for_self_collision() {
        use EliminationCause::*;
        for cause in [
            NotEliminated,
            OutOfHealth,
            OutOfBounds,
            SelfCollision,
            Collision,
            HeadToHeadCollision,
            Hazard,
        ] {
            let expected = if cause == SelfCollision {
                cause.arena_slug() != cause.go_slug()
            } else {
                cause.arena_slug() == cause.go_slug()
            };
            assert!(expected, "{cause:?}: slug agreement is wrong");
        }
    }
}
