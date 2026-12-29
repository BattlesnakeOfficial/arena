//! Game engine using the `rules` crate for game simulation
//!
//! This module provides game simulation using the rules crate's standard mode.
//! Internal state is `rules::BoardState`; conversion to JSON wire format for
//! the Battlesnake API happens at the HTTP boundary (see `wire.rs` and
//! `move_response.rs`).

use color_eyre::eyre::eyre;
use rules::{BoardState, Direction, Point, RoyaleSettings, SnakeMove, StandardSettings};
use uuid::Uuid;

use rand::{Rng, RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;

pub const MAX_TURNS: i32 = 5000;

/// Per-request budget every game gives a snake to answer `/move`, in ms.
pub const MOVE_TIMEOUT_MS: i64 = 500;

/// Metadata about the game that lives alongside the board state.
///
/// This replaces the `NestedGame` / `Game` wrapper from `battlesnake-game-types`.
#[derive(Debug, Clone, PartialEq)]
pub struct GameMeta {
    pub game_id: String,
    /// What kind of game this is. The single dispatch input for rules:
    /// every engine path matches on it exhaustively, so adding a mode is a
    /// compile error at every site instead of a silent standard fallback.
    /// The public `(ruleset name, map)` wire pair is derived from it at the
    /// HTTP boundary (`wire::wire_ruleset_and_map`).
    pub mode: GameMode,
    /// Which game-over predicate ends this game; recorded at creation so
    /// the rule is data, not a re-derivation (see [`GameOverRule`]).
    pub game_over_rule: GameOverRule,
    pub timeout: i64,
    pub settings: StandardSettings,
    /// Hazard parameters: required when `mode == Royale` (consumed by
    /// royale hazard population); other modes may carry it only for the
    /// wire `settings.royale` block (Go shows the `--shrinkEveryNTurns`
    /// flag value even on standard games). Never read to determine the
    /// mode — dispatch on `mode`, always.
    pub royale: Option<RoyaleSettings>,
    /// Where the game came from; sent to snakes as `game.source`.
    pub source: GameSource,
}

/// Origin of a game, sent to snakes as `game.source` (and as the engine
/// API's `Game.Source`).
///
/// Values come from the documented set (docs.battlesnake.com, Game object:
/// `tournament`, `league`, `arena`, `challenge`, `custom`), NOT what Play
/// actually sent: Play sent an undocumented `"ladder"` for ladder games, and
/// strict doc-following parsers (e.g. `battlesnake-game-types`' `Source`
/// enum) reject it with a 400 on every request (DEV-1505).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GameSource {
    /// A leaderboard (ladder) matchmaker game; documented as `arena`.
    Ladder,
    /// A tournament match game.
    Tournament,
    /// Anything a user created directly (game builder, API, rematch).
    #[default]
    Custom,
}

impl GameSource {
    pub fn as_str(self) -> &'static str {
        match self {
            GameSource::Ladder => "arena",
            GameSource::Tournament => "tournament",
            GameSource::Custom => "custom",
        }
    }

    /// Analytics label for Eyes product events. Matches
    /// `StatsSnapshot::fetch`'s precedence (tournament before ladder) but uses
    /// product vocabulary: `ladder`, not the stats page's `leaderboard` column
    /// label. Distinct from [`Self::as_str`], the documented engine wire value
    /// (`arena`), which must not change.
    pub fn analytics_label(self) -> &'static str {
        match self {
            GameSource::Ladder => "ladder",
            GameSource::Tournament => "tournament",
            GameSource::Custom => "custom",
        }
    }
}

/// Full engine game state: board + metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineGame {
    pub board: BoardState,
    pub meta: GameMeta,
    /// Snake names keyed by snake ID (needed for wire format).
    pub snake_names: std::collections::HashMap<String, String>,
}

/// Result of running a game
#[derive(Debug)]
pub struct GameResult {
    /// Snake IDs in order of placement (index 0 = winner/last alive)
    pub placements: Vec<String>,
    /// Final turn number
    pub final_turn: i32,
}

/// Engine-dispatch mode. The server converts its DB-facing `GameType`
/// (`Other(_)` runs standard rules, as today); the battlesnake CLI maps its
/// `-g` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameMode {
    Standard,
    Royale,
    Constrictor,
    SnailMode,
    Solo,
    Wrapped,
    WrappedConstrictor,
}

/// Which game-over predicate ends this game. Recorded at creation so the
/// rule is data, not a dispatch re-derived from a mode string (#147: a
/// 1-snake standard *server* game ends immediately; a 1-snake standard
/// *CLI* game runs to the snake's death, like Go's `WithSolo(len < 2)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameOverRule {
    /// Over once at most one snake remains alive (rules::standard::is_game_over).
    LastSnakeStanding,
    /// Over only once no snake remains alive (rules::solo::is_game_over).
    AllSnakesDead,
}

impl GameMode {
    /// The game-over rule a game of this mode gets at creation. Every
    /// server path that rebuilds `GameMeta` (resume restore, move-request
    /// rebuild) and the public engine-API stage list use the same mapping —
    /// one place to update per new mode.
    pub fn default_game_over_rule(self) -> GameOverRule {
        match self {
            GameMode::Solo => GameOverRule::AllSnakesDead,
            GameMode::Standard
            | GameMode::Royale
            | GameMode::Constrictor
            | GameMode::SnailMode
            | GameMode::Wrapped
            | GameMode::WrappedConstrictor => GameOverRule::LastSnakeStanding,
        }
    }
}

/// Why a game's turn loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    GameOver,
    TurnCap,
}

impl StopReason {
    /// Stable label for tracing/log fields.
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::GameOver => "game_over",
            StopReason::TurnCap => "turn_cap",
        }
    }
}

/// The single turn-loop condition: `None` = keep playing, checked *before*
/// each iteration's body (a resumed-but-already-over game issues zero
/// requests). `turn_cap` of `None` means uncapped (the CLI's default;
/// engine `MAX_TURNS` stays server/prod-only). A game that is both over
/// and at the cap reports `GameOver`.
pub fn stop_reason(game: &EngineGame, turn_cap: Option<i32>) -> Option<StopReason> {
    if is_game_over(game) {
        Some(StopReason::GameOver)
    } else if turn_cap.is_some_and(|cap| game.board.turn >= cap) {
        Some(StopReason::TurnCap)
    } else {
        None
    }
}

/// A snake entering a game: engine ID (arena's game_battlesnake_id string)
/// and display name. Named fields so id/name can't be swapped silently.
pub struct InitialSnake {
    pub id: String,
    pub name: String,
}

/// Derive the default Royale hazard seed from the game's UUID.
///
/// The CLI relies on this: `-r` fixes the game ID, so a replay gets the same
/// hazards (see the determinism notes in `rules::royale`). The game ID is
/// public, so the arena server replaces this seed with a private random one
/// that it stores while the game runs.
fn game_seed(game_id: Uuid) -> u64 {
    let bytes = game_id.as_bytes();
    u64::from_le_bytes(bytes[..8].try_into().expect("uuid has 16 bytes"))
}

/// Per-mode rules: the standard settings and Royale's shrink settings.
/// Single source for both game creation and everything that describes a
/// game's rules (snake payloads via `GameMeta`, the engine-compatible game
/// API). The engine dispatches on `GameMeta.mode`, never on a string.
pub fn mode_rules(mode: GameMode, game_id: Uuid) -> (StandardSettings, Option<RoyaleSettings>) {
    // Hazard damage: the arena has historically used 15 for standard games
    // (where it is inert -- engine-built standard boards never spawn
    // hazards), and we keep that unchanged. Royale and Snail Mode use 14,
    // the default in the canonical Go rules (`hazardDamagePerTurn` in
    // BattlesnakeOfficial/rules cli, which is what map-driven hazards like
    // snail_mode ran with on play.battlesnake.com). Constrictor advertises
    // no food spawning (chance 0 / minimum 0) on the wire; its hazard damage
    // is inert like standard's. Map games (`create_map_game`, DEV-2791)
    // make the value live -- they take their standard settings from the
    // caller's `MapSettings`, whose hazard damage is Go's map-game default
    // of 14, NOT this function's inert 15.
    match mode {
        GameMode::Royale => (
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            Some(RoyaleSettings {
                shrink_every_n_turns: 25,
                seed: game_seed(game_id),
            }),
        ),
        // Internal mode only: on the wire snakes see ruleset "standard" with
        // game.map = "snail_mode", matching play.battlesnake.com where Snail
        // Mode was a community map on the standard ruleset (see wire.rs).
        GameMode::SnailMode => (
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            None,
        ),
        GameMode::Constrictor => (
            StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 15,
            },
            None,
        ),
        // Solo: single-snake survival. Runs the standard pipeline with
        // standard food settings; only the game-over predicate differs
        // (see `GameOverRule`). Each mode keeps its own arm so a new mode
        // stays a compile error here.
        GameMode::Solo => (
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 15,
            },
            None,
        ),
        // Standard rules. An explicit arm, not a catch-all: adding a mode
        // later must be a compile error here, never a silent standard
        // fallback.
        GameMode::Standard => (
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 15,
            },
            None,
        ),
        // Wrapped: standard settings — only the movement stage differs (see
        // `apply_turn`). A 1-snake CLI game still flips to `AllSnakesDead`
        // via `run_game`'s snake-count override.
        GameMode::Wrapped => (
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 15,
            },
            None,
        ),
        // Wrapped constrictor: constrictor's engine-path settings (no
        // food, hazard damage inert on the engine path) with the wrapped
        // movement stage. Map games take their settings from the
        // caller's `MapSettings` (DEV-2814), where a map's hazards do
        // damage.
        GameMode::WrappedConstrictor => (
            StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 15,
            },
            None,
        ),
    }
}

/// Assemble an [`EngineGame`] from a built board: mode rules' game-over
/// rule, the settings pair, snake names. Shared by `create_initial_game`
/// (engine-built boards) and `create_map_game` (map-layer boards) so both
/// games get identical metadata wiring. The settings pair is a parameter,
/// not a `mode_rules` call: map games take their standard settings from
/// the caller's `MapSettings` (Go's map-game hazard damage is 14;
/// `mode_rules(Standard)`'s 15 is inert only for engine-built boards —
/// see that function's comment).
fn game_from_board(
    board: BoardState,
    game_id: Uuid,
    mode: GameMode,
    snakes: &[InitialSnake],
    settings: StandardSettings,
    royale: Option<RoyaleSettings>,
) -> EngineGame {
    let mut snake_names = std::collections::HashMap::new();
    for s in snakes {
        snake_names.insert(s.id.clone(), s.name.clone());
    }

    EngineGame {
        board,
        meta: GameMeta {
            game_id: game_id.to_string(),
            mode,
            game_over_rule: mode.default_game_over_rule(),
            timeout: MOVE_TIMEOUT_MS,
            settings,
            royale,
            source: GameSource::default(),
        },
        snake_names,
    }
}

/// Create a game whose initial board comes from the map layer — the
/// CLI's `-m <map>` map games (DEV-2791), under any of Go's game types
/// (DEV-2814): `setup_board` places snakes, food and the map's static
/// hazards, then Go's init `ruleset.Execute(board, nil)` runs — the
/// constrictor family's init pass strips food and pins health there
/// (`rules::constrictor::modify_initial_board`); every other type's
/// stages are no-ops on the setup board. Callers then drive the game
/// through `pre_update_map_turn` / `advance_map_turn` (Go's
/// `createNextBoardState` order): the map's pre hook before the move
/// requests, that game type's engine stages (`apply_turn`'s per-mode
/// arms) between the hooks, the map's post hook after them, and never
/// `spawn_food` — a map game's food comes from its own hooks.
/// `advance_turn` stays correct for this game's *stages* (DEV-2791's
/// driver-vs-engine consistency test relies on that) but isn't the
/// map game loop. `meta.mode` is the game type's mode — the single
/// dispatch key for the per-mode stages — and `map` (in the CLI's
/// `ResolvedGame`) stays the separate marker for "the board comes
/// from the map layer". The standard settings come from the caller's
/// `MapSettings` (hazard damage 14 by default, Go's map-game value),
/// NOT `mode_rules`' inert 15. Royale's shrink cadence also comes from
/// the caller's `MapSettings`; its seed stays the game-ID-derived one
/// (unused on the map path, which draws ring edges from the map's
/// source — see `RoyaleHazardSource`).
pub fn create_map_game(
    game_id: Uuid,
    width: i32,
    height: i32,
    mode: GameMode,
    map: &'static dyn rules::maps::GameMap,
    settings: &rules::maps::MapSettings,
    snakes: &[InitialSnake],
) -> color_eyre::Result<EngineGame> {
    // An exhaustive guard: map games run Go's six game types. SnailMode
    // is an arena alias for a map, not a Go game type — refuse it (no
    // `_` arm: a future mode is a compile error here).
    match mode {
        GameMode::SnailMode => {
            return Err(eyre!(
                "map '{}' runs under Go game types only (game mode {mode:?})",
                map.id()
            ));
        }
        GameMode::Standard
        | GameMode::Solo
        | GameMode::Royale
        | GameMode::Constrictor
        | GameMode::Wrapped
        | GameMode::WrappedConstrictor => {}
    }

    let snake_ids: Vec<String> = snakes.iter().map(|s| s.id.clone()).collect();
    let mut board = map
        .setup_board(width, height, &snake_ids, settings)
        .map_err(|error| {
            eyre!(
                "map '{}' setup failed ({width}x{height}, {} snakes): {error}",
                map.id(),
                snakes.len()
            )
        })?;

    // Go's init pass (the pipeline runs once with no moves at game
    // start): the constrictor family strips all food and pins snakes
    // at max health — initial bodies are stacked, so no growth happens
    // here, and `MoveSnakesWrapped` no-ops at initialization, so
    // wrapped_constrictor's initial board is constrictor's (Go's
    // `wrappedConstrictorRulesetStages` shares these stages).
    match mode {
        GameMode::Constrictor | GameMode::WrappedConstrictor => {
            rules::constrictor::modify_initial_board(&mut board).map_err(|error| {
                eyre!(
                    "constrictor initial board modification failed ({width}x{height}, {} snakes): {error:?}",
                    snakes.len()
                )
            })?;
        }
        GameMode::Standard
        | GameMode::Royale
        | GameMode::SnailMode
        | GameMode::Solo
        | GameMode::Wrapped => {}
    }

    // Royale wiring: take `mode_rules`' settings pair, then override the
    // shrink cadence with the caller's (map settings) value — the seed
    // stays the game-ID-derived one and is unused on the map path.
    let (_, royale) = mode_rules(mode, game_id);
    let royale = royale.map(|r| RoyaleSettings {
        shrink_every_n_turns: settings.shrink_every_n_turns,
        ..r
    });

    Ok(game_from_board(
        board,
        game_id,
        mode,
        snakes,
        settings.standard.clone(),
        royale,
    ))
}

/// Create the initial game state. `rng` drives spawn placement and initial
/// food; `game_id` drives Royale's default hazard seed (see `mode_rules`) and
/// the wire `game.id`. The CLI keeps that seed so replays match; the arena
/// server replaces it with a private stored one.
pub fn create_initial_game(
    rng: &mut impl Rng,
    game_id: Uuid,
    width: i32,
    height: i32,
    mode: GameMode,
    snakes: &[InitialSnake],
) -> color_eyre::Result<EngineGame> {
    let snake_ids: Vec<String> = snakes.iter().map(|s| s.id.clone()).collect();

    let mut board = rules::board::create_default_board_state(&mut *rng, width, height, &snake_ids)
        .map_err(|error| {
            eyre!(
                "failed to create initial board state ({width}x{height}, {} snakes): {error:?}",
                snakes.len()
            )
        })?;

    let (settings, royale) = mode_rules(mode, game_id);

    match mode {
        GameMode::Constrictor | GameMode::WrappedConstrictor => {
            // Match the Go engine's initialization pass (the constrictor
            // pipeline runs once with no moves at game start): strip all food
            // and pin snakes at max health. Initial bodies are stacked, so no
            // growth happens here. `MoveSnakesWrapped` no-ops at
            // initialization (turn 0, no moves), so wrapped_constrictor's
            // initial board is constrictor's (Go `wrappedConstrictorRulesetStages`
            // shares these stages).
            rules::constrictor::modify_initial_board(&mut board).map_err(|error| {
                eyre!(
                    "constrictor initial board modification failed ({width}x{height}, {} snakes): {error:?}",
                    snakes.len()
                )
            })?;
        }
        GameMode::Standard
        | GameMode::Royale
        | GameMode::SnailMode
        | GameMode::Solo
        | GameMode::Wrapped => {}
    }

    Ok(game_from_board(
        board, game_id, mode, snakes, settings, royale,
    ))
}

/// Deterministic game inputs for a seed: the RNG that drives placement and
/// food, and the game ID (which drives Royale's hazard seed via `game_seed`
/// and appears in the wire JSON as `game.id`). Drawing the ID from the same
/// stream makes the whole game a pure function of the seed. The server does
/// NOT use this — it passes its DB game ID and a fresh per-game OS RNG, and
/// replaces the game-ID hazard seed with a private stored one.
pub fn seeded_game(seed: u64) -> (ChaCha8Rng, Uuid) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut bytes = [0u8; 16];
    rng.fill_bytes(&mut bytes);
    let game_id = uuid::Builder::from_random_bytes(bytes).into_uuid();
    (rng, game_id)
}

fn royale_settings(game: &EngineGame) -> color_eyre::Result<RoyaleSettings> {
    game.meta
        .royale
        .clone()
        .ok_or_else(|| eyre!("missing Royale settings for royale game"))
}

/// Run one complete turn: apply the moves, advance the turn counter, then
/// spawn food for the next turn. This sequence is the engine's contract —
/// every game loop must run all three, in this order (arena once shipped
/// with food spawning missing from the live path) — so it lives here, not
/// in each caller. Map-layer games use `advance_map_turn` instead (the
/// map's post hook replaces `spawn_food`). Returns the IDs of snakes that
/// ate this turn (see [`apply_turn`]).
pub fn advance_turn(
    game: &mut EngineGame,
    moves: &[(String, Direction)],
    rng: &mut impl Rng,
) -> color_eyre::Result<Vec<String>> {
    let fed = apply_turn(game, moves)?;
    game.board.turn += 1;
    spawn_food(game, rng);
    Ok(fed)
}

/// Map-layer games (`create_map_game`), step 1 of a turn: the map's
/// `pre_update_board` hook — Go `createNextBoardState`'s
/// `maps.PreUpdateBoard`, which runs BEFORE the move requests so snakes
/// see the pre-updated board. Callers request moves from `game.board`
/// after this returns, then call [`advance_map_turn`].
pub fn pre_update_map_turn(
    game: &mut EngineGame,
    map: &dyn rules::maps::GameMap,
    settings: &rules::maps::MapSettings,
) -> color_eyre::Result<()> {
    map.pre_update_board(&mut game.board, settings)
        .map_err(|error| eyre!("Error pre-updating board with game map: {error}"))
}

/// Map-layer games, step 2: Go's order after the move requests —
/// that game type's engine stages ([`apply_turn`]'s per-mode arms,
/// through the private `apply_turn_stages` with the map's royale
/// hazard source), the map's `post_update_board` hook, then
/// `board.turn += 1`. The engine's `spawn_food` is NOT called: a map
/// game's food comes from its own hooks. Returns the IDs of snakes
/// that ate this turn (see [`apply_turn`]).
///
/// The post hook runs before the increment and derives its RNG from
/// the pre-increment turn (`settings.rand_for(board.turn)`), as in Go.
///
/// Errors (never panics) when the game is not a map game's shape:
/// a mode other than Go's six game types, `game.meta.settings !=
/// settings.standard`, or (for Royale) a royale shrink cadence that
/// drifted from the map settings. The guards run before any mutation,
/// so a refused call leaves the board untouched.
pub fn advance_map_turn(
    game: &mut EngineGame,
    moves: &[(String, Direction)],
    map: &dyn rules::maps::GameMap,
    settings: &rules::maps::MapSettings,
) -> color_eyre::Result<Vec<String>> {
    // Map games run Go's six game types — the mode dispatches to
    // `apply_turn`'s per-mode arms. SnailMode is an arena alias for a
    // map, not a Go game type, so it is refused (no `_` arm: a future
    // mode is a compile error here).
    match game.meta.mode {
        GameMode::SnailMode => {
            return Err(eyre!(
                "map '{}' turns run under Go game types only (game mode {:?})",
                map.id(),
                game.meta.mode
            ));
        }
        GameMode::Standard
        | GameMode::Solo
        | GameMode::Royale
        | GameMode::Constrictor
        | GameMode::Wrapped
        | GameMode::WrappedConstrictor => {}
    }
    if game.meta.settings != settings.standard {
        return Err(eyre!(
            "map '{}' settings drifted from the game's standard settings ({:?} vs {:?})",
            map.id(),
            settings.standard,
            game.meta.settings
        ));
    }
    // Royale ring cadence: the stages draw the ring from the game's
    // royale settings, the map's royale hook from `settings` — a
    // mismatch would fork the two ring streams mid-game.
    if game.meta.mode == GameMode::Royale
        && game.meta.royale.as_ref().map(|r| r.shrink_every_n_turns)
            != Some(settings.shrink_every_n_turns)
    {
        return Err(eyre!(
            "map '{}' shrink cadence drifted from the game's royale settings ({} vs {:?})",
            map.id(),
            settings.shrink_every_n_turns,
            game.meta.royale.as_ref().map(|r| r.shrink_every_n_turns)
        ));
    }
    let fed = apply_turn_stages(game, moves, RoyaleHazardSource::Map(settings))?;
    map.post_update_board(&mut game.board, settings)
        .map_err(|error| eyre!("Error post-updating board with game map: {error}"))?;
    game.board.turn += 1;
    Ok(fed)
}

/// Run a complete game with random moves, returning placements.
///
/// The runner drives the production `advance_turn` pipeline, so tests of it
/// exercise the exact path the server game runner and CLI `play` use for
/// engine-mode (non-map) games (map games run through
/// `pre_update_map_turn`/`advance_map_turn`).
pub fn run_game_with_random_moves(
    mut game: EngineGame,
    rng: &mut impl Rng,
) -> color_eyre::Result<GameResult> {
    let mut elimination_order: Vec<String> = Vec::new();

    while stop_reason(&game, Some(MAX_TURNS)).is_none() {
        // Build random moves for each alive snake
        let moves: Vec<(String, Direction)> = game
            .board
            .snakes
            .iter()
            .filter(|s| !s.eliminated_cause.is_eliminated())
            .map(|s| {
                let head = s.head();
                // Pick a random reasonable direction (not back into neck)
                let all_dirs = [
                    Direction::Up,
                    Direction::Down,
                    Direction::Left,
                    Direction::Right,
                ];
                let neck = s.body.get(1);
                let reasonable: Vec<Direction> = all_dirs
                    .iter()
                    .copied()
                    .filter(|d| {
                        let (dx, dy) = d.to_delta();
                        let new_head = Point::new(head.x + dx, head.y + dy);
                        // Don't move into neck
                        if let Some(n) = neck {
                            new_head != *n
                        } else {
                            true
                        }
                    })
                    .collect();

                use rand::seq::SliceRandom;
                let dir = if reasonable.is_empty() {
                    *all_dirs.choose(&mut *rng).unwrap()
                } else {
                    *reasonable.choose(&mut *rng).unwrap()
                };

                (s.id.clone(), dir)
            })
            .collect();

        advance_turn(&mut game, &moves, rng).map_err(|error| {
            eyre!(
                "advance_turn failed for mode {:?} on turn {}: {error:#}",
                game.meta.mode,
                game.board.turn + 1
            )
        })?;

        // Track newly eliminated snakes
        for snake in &game.board.snakes {
            if snake.eliminated_cause.is_eliminated() && !elimination_order.contains(&snake.id) {
                elimination_order.push(snake.id.clone());
            }
        }
    }

    // Build placements: last eliminated = winner (placement 1)
    // Snakes still alive at the end go first
    let mut placements: Vec<String> = game
        .board
        .snakes
        .iter()
        .filter(|s| !s.eliminated_cause.is_eliminated())
        .map(|s| s.id.clone())
        .collect();

    // Then add eliminated snakes in reverse order (last eliminated = better placement)
    elimination_order.reverse();
    placements.extend(elimination_order);

    Ok(GameResult {
        placements,
        final_turn: game.board.turn,
    })
}

/// Check if the game is over: dispatch on the recorded game-over rule, not
/// the mode — the rule is chosen at creation (`create_initial_game` for
/// server games, the CLI's snake-count override for `play`), and #147 pins
/// a deliberate divergence: a 1-snake *standard* server game ends at turn
/// 0 (`LastSnakeStanding`), while a 1-snake standard *CLI* game runs to
/// the snake's death (`AllSnakesDead`, Go's `WithSolo`).
pub fn is_game_over(game: &EngineGame) -> bool {
    match game.meta.game_over_rule {
        GameOverRule::AllSnakesDead => rules::solo::is_game_over(&game.board),
        GameOverRule::LastSnakeStanding => rules::standard::is_game_over(&game.board),
    }
}

/// Apply a single turn: move snakes, reduce health, feed, eliminate
///
/// Returns the IDs of the snakes that ate food this turn. This is the only
/// reliable food signal: body growth isn't, because Constrictor grows every
/// snake every turn without any food on the board.
///
/// Stage errors (`move_snakes`, `eliminate_snakes`) propagate as `Err` — no
/// stage result is discarded, so a malformed move set can never leave a
/// half-moved board silently.
///
/// Note: Unlike the rules crate's `execute_turn`, this does NOT increment
/// `board.turn` internally -- the caller must do that (for compatibility with
/// game_runner.rs which increments after recording frames).
///
/// The royale arm draws its ring edges from `meta.royale.seed` (the
/// documented divergence from Go's `GetRand(0)`; see `RoyaleHazardSource`).
pub fn apply_turn(
    game: &mut EngineGame,
    moves: &[(String, Direction)],
) -> color_eyre::Result<Vec<String>> {
    apply_turn_stages(game, moves, RoyaleHazardSource::GameSeed)
}

/// Where the royale arm's ring-edge draws come from. Go draws from
/// `settings.GetRand(0)`; engine games from `meta.royale.seed` (documented
/// divergence): the game-ID seed by default, which CLI replays rely on, or
/// the private stored seed the server replaces it with. Map games draw from
/// the map's source so Min/Max fixtures match Go.
enum RoyaleHazardSource<'a> {
    /// The engine path: `ChaCha8Rng::seed_from_u64(royale.seed)` —
    /// byte-identical to the pre-DEV-2814 construction.
    GameSeed,
    /// The map path: `MapSettings::rand_for(0)` — Go's `GetRand(0)`
    /// under Min/Max, where there is no u64 seed to construct from.
    Map(&'a rules::maps::MapSettings),
}

/// Apply one turn's ruleset stages to the board (see [`apply_turn`] for
/// the full contract). Split from `apply_turn` so the map path
/// (`advance_map_turn`) can select the royale hazard source without a
/// second stage body — this is the ONLY implementation of the stages,
/// and `apply_turn` is a one-line delegate, so the two cannot drift.
fn apply_turn_stages(
    game: &mut EngineGame,
    moves: &[(String, Direction)],
    royale_hazards: RoyaleHazardSource<'_>,
) -> color_eyre::Result<Vec<String>> {
    let royale = match game.meta.mode {
        GameMode::Royale => Some(royale_settings(game)?),
        GameMode::Standard
        | GameMode::Constrictor
        | GameMode::SnailMode
        | GameMode::Solo
        | GameMode::Wrapped
        | GameMode::WrappedConstrictor => None,
    };
    let snake_moves: Vec<SnakeMove> = moves
        .iter()
        .map(|(id, dir)| SnakeMove {
            id: id.clone(),
            direction: *dir,
        })
        .collect();

    // Movement: wrapped modes run the standard move then wrap the head back
    // onto the board (Go's `StageMovementWrapBoundaries`, which wraps only
    // the head of non-eliminated snakes); every other mode moves standard.
    match game.meta.mode {
        GameMode::Wrapped | GameMode::WrappedConstrictor => {
            rules::wrapped::move_snakes_wrapped(&mut game.board, &snake_moves)
                .map_err(|error| eyre!("move_snakes failed: {error:?}"))?;
        }
        GameMode::Standard
        | GameMode::Royale
        | GameMode::Constrictor
        | GameMode::SnailMode
        | GameMode::Solo => {
            rules::standard::move_snakes(&mut game.board, &snake_moves)
                .map_err(|error| eyre!("move_snakes failed: {error:?}"))?;
        }
    }
    rules::standard::reduce_snake_health(&mut game.board);
    rules::standard::damage_hazards(&mut game.board, &game.meta.settings);
    let fed = rules::standard::feed_snakes(&mut game.board);
    // Unreachable today: an empty-bodied alive snake panics earlier in the
    // pipeline (damage_hazards/feed_snakes call Snake::head, which is body[0])
    // before eliminate_snakes runs. The propagation is structural — no stage
    // result is discarded (DEV-2182) — so there is intentionally no test for
    // this error path while stage order is unchanged.
    rules::standard::eliminate_snakes(&mut game.board)
        .map_err(|error| eyre!("eliminate_snakes failed: {error:?}"))?;

    // Mode-specific post-elimination stages. Dispatch on the mode so each
    // mode's arm stays independent (parallel game-mode PRs union their arms
    // here) and a new mode fails to compile here instead of silently
    // running standard rules.
    match game.meta.mode {
        // Royale: spawn/grow hazards for the next turn (matches Go's
        // StageSpawnHazardsShrinkMap, which runs after elimination). Uses
        // `board.turn + 1` internally, so this must run before the caller
        // increments `board.turn`.
        GameMode::Royale => {
            let Some(settings) = royale.as_ref() else {
                unreachable!("royale settings were validated before turn application")
            };
            match royale_hazards {
                RoyaleHazardSource::GameSeed => {
                    let mut rng = ChaCha8Rng::seed_from_u64(settings.seed);
                    rules::royale::populate_hazards(
                        &mut rng,
                        &mut game.board,
                        settings.shrink_every_n_turns,
                    )
                }
                RoyaleHazardSource::Map(map_settings) => {
                    let mut rng = map_settings.rand_for(0);
                    rules::royale::populate_hazards(
                        &mut *rng,
                        &mut game.board,
                        settings.shrink_every_n_turns,
                    )
                }
            }
            .map_err(|error| eyre!("royale hazard population failed: {error:?}"))?;
        }
        // Constrictor: clear all food and grow every snake (matches Go's
        // StageSpawnFoodNoFood + StageModifySnakesAlwaysGrow, which run after
        // elimination). Wrapped constrictor runs the same post-elimination
        // stages (Go's `wrappedConstrictorRulesetStages` swaps only the
        // movement stage).
        GameMode::Constrictor | GameMode::WrappedConstrictor => {
            rules::constrictor::remove_food(&mut game.board);
            rules::constrictor::grow_snakes(&mut game.board)
                .expect("constrictor growth failed: zero-length snake");
        }
        // Snail Mode: decay hazard trails and record vacated tail squares
        // (matches Go's SnailModeMap.PostUpdateBoard, which runs after all
        // ruleset stages).
        GameMode::SnailMode => rules::snail::post_update_board(&mut game.board),
        // Standard and Solo have no post-elimination stage: the standard
        // pipeline above already covered them. Wrapped likewise: its only
        // difference from standard is the movement stage.
        GameMode::Standard | GameMode::Solo | GameMode::Wrapped => {}
    }

    Ok(fed)
}

/// Spawn food for the next turn in modes that spawn food.
///
/// Food spawning lives outside the per-turn rules pipeline (matching the Go
/// engine, where the game loop spawns food between turns), so every caller of
/// `apply_turn` must also call this. Constrictor games never spawn food; all
/// other modes use the standard chance/minimum settings.
pub fn spawn_food(game: &mut EngineGame, rng: &mut impl Rng) {
    match game.meta.mode {
        GameMode::Constrictor | GameMode::WrappedConstrictor => {}
        GameMode::Standard
        | GameMode::Royale
        | GameMode::SnailMode
        | GameMode::Solo
        | GameMode::Wrapped => {
            rules::food::maybe_spawn_food(&mut *rng, &mut game.board, &game.meta.settings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [GameMode; 7] = [
        GameMode::Standard,
        GameMode::Royale,
        GameMode::Constrictor,
        GameMode::SnailMode,
        GameMode::Solo,
        GameMode::Wrapped,
        GameMode::WrappedConstrictor,
    ];

    /// Scripted moves cycle up/right/down/left — a stable 2x2 square walk.
    const CYCLE: [Direction; 4] = [
        Direction::Up,
        Direction::Right,
        Direction::Down,
        Direction::Left,
    ];

    fn initial_snakes(mode: GameMode) -> Vec<InitialSnake> {
        if mode == GameMode::Solo {
            vec![InitialSnake {
                id: "snake-0".into(),
                name: "Snake 0".into(),
            }]
        } else {
            vec![
                InitialSnake {
                    id: "snake-0".into(),
                    name: "Snake 0".into(),
                },
                InitialSnake {
                    id: "snake-1".into(),
                    name: "Snake 1".into(),
                },
            ]
        }
    }

    /// Play a full game with deterministic scripted moves from `seed`, through
    /// the same shared advance_turn the game runner uses. Returns the board
    /// snapshot after every turn (turn 0 included).
    fn play_scripted_game(mode: GameMode, seed: u64) -> Vec<BoardState> {
        let (mut rng, game_id) = seeded_game(seed);
        let mut game = create_initial_game(&mut rng, game_id, 11, 11, mode, &initial_snakes(mode))
            .expect("valid initial game");
        let mut boards = vec![game.board.clone()];
        while stop_reason(&game, Some(MAX_TURNS)).is_none() {
            let moves: Vec<(String, Direction)> = game
                .board
                .snakes
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.eliminated_cause.is_eliminated())
                .map(|(i, s)| (s.id.clone(), CYCLE[(game.board.turn as usize + i) % 4]))
                .collect();
            advance_turn(&mut game, &moves, &mut rng).expect("valid scripted turn");
            boards.push(game.board.clone());
        }
        boards
    }

    #[test]
    fn same_seed_and_moves_replay_identically() {
        for mode in MODES {
            for seed in 0..20u64 {
                assert_eq!(
                    play_scripted_game(mode, seed),
                    play_scripted_game(mode, seed),
                    "mode {mode:?} seed {seed}: replay diverged"
                );
            }
        }
    }

    #[test]
    fn different_seeds_change_the_outcome() {
        for mode in MODES {
            let outcomes: Vec<(i32, BoardState)> = (0..20u64)
                .map(|seed| {
                    let boards = play_scripted_game(mode, seed);
                    let final_turn = boards.len() as i32 - 1;
                    let final_board = boards.last().unwrap().clone();
                    (final_turn, final_board)
                })
                .collect();
            assert!(
                outcomes.iter().any(|o| o != &outcomes[0]),
                "mode {mode:?}: 20 seeds produced identical outcomes — \
                 the harness cannot discriminate"
            );
        }
    }

    fn run_seeded_random_game(mode: GameMode, seed: u64) -> GameResult {
        let (mut rng, game_id) = seeded_game(seed);
        let game = create_initial_game(&mut rng, game_id, 11, 11, mode, &initial_snakes(mode))
            .expect("valid initial game");
        run_game_with_random_moves(game, &mut rng).expect("valid game")
    }

    #[test]
    fn random_move_games_replay_identically_per_seed() {
        for mode in MODES {
            for seed in 0..5u64 {
                let first = run_seeded_random_game(mode, seed);
                let second = run_seeded_random_game(mode, seed);
                assert_eq!(
                    first.placements, second.placements,
                    "mode {mode:?} seed {seed}: placements diverged on replay"
                );
                assert_eq!(
                    first.final_turn, second.final_turn,
                    "mode {mode:?} seed {seed}: final turn diverged on replay"
                );
            }
        }
    }

    // --- create_initial_game reachability (DEV-2144 carry-over #1) ---

    /// 3×3 with 2 snakes now works (random placement + random food,
    /// DEV-2789): board is 3x3, both snakes placed with distinct
    /// in-bounds even heads, at least 1 food.
    #[test]
    fn create_initial_game_3x3_places_two_snakes() {
        let (mut rng, game_id) = seeded_game(0);
        let snakes = vec![
            InitialSnake {
                id: "s0".into(),
                name: "S0".into(),
            },
            InitialSnake {
                id: "s1".into(),
                name: "S1".into(),
            },
        ];
        let game = create_initial_game(&mut rng, game_id, 3, 3, GameMode::Standard, &snakes)
            .expect("3x3 with 2 snakes places");
        assert_eq!(game.board.width, 3);
        assert_eq!(game.board.height, 3);
        assert_eq!(game.board.snakes.len(), 2);
        let mut heads = std::collections::HashSet::new();
        for snake in &game.board.snakes {
            let head = snake.head();
            assert!(head.x >= 0 && head.x < 3 && head.y >= 0 && head.y < 3);
            assert_eq!((head.x + head.y) % 2, 0, "random heads sit on even squares");
            heads.insert(head);
        }
        assert_eq!(heads.len(), 2);
        assert!(!game.board.food.is_empty(), "random food: one per snake");
    }

    /// Every input `play` accepts — any size, 1-16 snakes (3x3 caps at
    /// 4 by capacity and 5x5 at 8 by the ladder's small-board row, not
    /// its capacity of 12; 7x7 now sweeps 9-16 too via random placement
    /// plus fixed food — small board ⇒ center only, never occupied) —
    /// can always be populated: `NoRoomForFood` is unreachable for
    /// validated inputs (random food never errors). Bounded seed sweep
    /// (iteration-bounded, not wall-clock): the prod sizes keep the
    /// 0..200 sweep; the new sizes use 0..=10 to stay fast. Every food
    /// point is asserted in bounds on every row (E8) — swapped axes
    /// would place food off-board.
    #[test]
    fn create_initial_game_ok_for_every_valid_play_input() {
        // (width, height, max_count, seed sweep)
        for &(width, height, max_count, seed_limit) in &[
            (3, 3, 4usize, 10u64),
            (5, 5, 8, 10),
            (7, 7, 16, 200),
            (9, 9, 16, 10),
            (11, 11, 16, 200),
            (19, 19, 16, 200),
            (25, 25, 16, 10),
            (19, 11, 16, 10),
            (11, 19, 16, 10),
        ] {
            for count in 1..=max_count {
                let snakes: Vec<InitialSnake> = (0..count)
                    .map(|i| InitialSnake {
                        id: format!("s{i}"),
                        name: format!("S{i}"),
                    })
                    .collect();
                for mode in MODES {
                    for seed in 0..seed_limit {
                        let (mut rng, game_id) = seeded_game(seed);
                        let result =
                            create_initial_game(&mut rng, game_id, width, height, mode, &snakes);
                        match result {
                            Ok(game) => {
                                for f in &game.board.food {
                                    assert!(
                                        f.x >= 0 && f.x < width && f.y >= 0 && f.y < height,
                                        "{width}x{height} {count} snakes {mode:?} seed {seed}: \
                                         food {f:?} out of bounds"
                                    );
                                }
                            }
                            Err(error) => {
                                panic!(
                                    "{width}x{height} {count} snakes {mode:?} seed {seed}: \n{error:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Snake counts the CLI pre-flight refuses are errors through
    /// `create_initial_game` too (the engine-level backstop for paths
    /// that skip CLI validation): more than 8 on square boards under 7
    /// wide, and more than 16 on square boards 11 wide and up — both
    /// `TooManySnakes` from the dispatch ladder. 7x7 with 9 or 17 no
    /// longer errors here (random placement; the 16 cap's home is the
    /// CLI pre-flight, matching Go's map layer). The message is the
    /// eyre context with the `RulesError` in Debug format; Go's exact
    /// error text is the CLI pre-flight check's job, not the engine's.
    #[test]
    fn create_initial_game_refuses_unsupported_snake_counts() {
        for &(width, count) in &[(3, 9usize), (5, 9), (11, 17), (19, 17)] {
            let snakes: Vec<InitialSnake> = (0..count)
                .map(|i| InitialSnake {
                    id: format!("s{i}"),
                    name: format!("S{i}"),
                })
                .collect();
            let (mut rng, game_id) = seeded_game(0);
            let error =
                create_initial_game(&mut rng, game_id, width, width, GameMode::Standard, &snakes)
                    .expect_err("refused snake count was accepted");
            let message = format!("{error:#}");
            assert!(
                message.contains("TooManySnakes"),
                "{width}x{width} {count} snakes: {message}"
            );
        }
    }

    // --- seeded_game determinism (DEV-2144 carry-over #2) ---

    /// The game ID is a pure function of the seed: same seed, same UUID,
    /// different seeds, different UUIDs — and the UUID is v4-shaped
    /// (`Builder::from_random_bytes`).
    #[test]
    fn seeded_game_id_is_seed_derived() {
        const SEED_A: u64 = 12345;
        const SEED_B: u64 = 67890;

        let (_, id_a1) = seeded_game(SEED_A);
        let (_, id_a2) = seeded_game(SEED_A);
        assert_eq!(id_a1, id_a2, "same seed must give the same game ID");

        let (_, id_b) = seeded_game(SEED_B);
        assert_ne!(id_a1, id_b, "different seeds must give different IDs");

        assert_eq!(id_a1.get_version_num(), 4);
        assert_eq!(id_b.get_version_num(), 4);
    }

    /// Royale hazards derive from the game ID's seed: two seeds whose games
    /// get different IDs must produce different hazard regions, and the same
    /// ID must always produce the same one. Pinned at turn 24 —
    /// `populate_hazards` uses `turn + 1 = 25`, exactly one shrink at
    /// shrink-every-25; at turn 0 both hazard sets are empty (no
    /// discrimination) and with one shrink two seeds agree 1 time in 4, so
    /// the turn AND the seed pair are pinned.
    #[test]
    fn royale_hazards_diverge_across_seed_derived_game_ids() {
        const SEED_A: u64 = 12345;
        const SEED_B: u64 = 67890;
        const PINNED_TURN: i32 = 24;

        let (_, id_a) = seeded_game(SEED_A);
        let (_, id_b) = seeded_game(SEED_B);
        let rules_a = mode_rules(GameMode::Royale, id_a).1;
        let rules_b = mode_rules(GameMode::Royale, id_b).1;

        let hazards = |rules: &Option<RoyaleSettings>| {
            let settings = rules.as_ref().unwrap();
            let mut board = BoardState {
                turn: PINNED_TURN,
                width: 11,
                height: 11,
                food: vec![],
                snakes: vec![],
                hazards: vec![],
            };
            let mut hazard_rng = ChaCha8Rng::seed_from_u64(settings.seed);
            rules::royale::populate_hazards(
                &mut hazard_rng,
                &mut board,
                settings.shrink_every_n_turns,
            )
            .unwrap();
            board.hazards
        };

        // Same ID: deterministic.
        assert_eq!(hazards(&rules_a), hazards(&rules_a));
        // Different seed-derived IDs: different hazard regions. SEED_A and
        // SEED_B were verified locally to differ at this turn (one shrink
        // draws one edge from the seed; these two draw different edges).
        assert_ne!(
            hazards(&rules_a),
            hazards(&rules_b),
            "seeded_game must feed game_seed; hazards identical means the ID is not seed-derived"
        );
    }

    // --- game-over rule (#147: rule as data, not mode dispatch) ---

    fn game_with_snakes(mode: GameMode, alive: usize, dead: usize) -> EngineGame {
        let mut snakes = Vec::new();
        for i in 0..alive {
            snakes.push(rules::Snake {
                id: format!("a{i}"),
                body: vec![Point::new(i as i32, 0)],
                health: 100,
                eliminated_cause: rules::EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            });
        }
        for i in 0..dead {
            snakes.push(rules::Snake {
                id: format!("d{i}"),
                body: vec![Point::new(0, 10 - i as i32)],
                health: 0,
                eliminated_cause: rules::EliminationCause::OutOfHealth,
                eliminated_by: String::new(),
                eliminated_on_turn: 3,
            });
        }
        EngineGame {
            board: BoardState {
                turn: 5,
                width: 11,
                height: 11,
                food: vec![],
                snakes,
                hazards: vec![],
            },
            meta: GameMeta {
                game_id: "g".into(),
                mode,
                game_over_rule: mode.default_game_over_rule(),
                timeout: 500,
                settings: rules::StandardSettings {
                    food_spawn_chance: 15,
                    minimum_food: 1,
                    hazard_damage_per_turn: 14,
                },
                royale: None,
                source: GameSource::Custom,
            },
            snake_names: std::collections::HashMap::new(),
        }
    }

    /// #147: the same 1-alive-snake standard board is over under
    /// `LastSnakeStanding` (a server standard game) and running under
    /// `AllSnakesDead` (a CLI single-snake game). The rule — not the mode
    /// — decides.
    #[test]
    fn game_over_rule_decides_for_the_same_board() {
        let mut server = game_with_snakes(GameMode::Standard, 1, 0);
        server.meta.game_over_rule = GameOverRule::LastSnakeStanding;
        assert!(
            is_game_over(&server),
            "1 alive snake ends a LastSnakeStanding game"
        );

        let mut cli = game_with_snakes(GameMode::Standard, 1, 0);
        cli.meta.game_over_rule = GameOverRule::AllSnakesDead;
        assert!(
            !is_game_over(&cli),
            "1 alive snake keeps an AllSnakesDead game running"
        );

        // Once that snake dies, over under either rule.
        let mut dead = game_with_snakes(GameMode::Standard, 0, 1);
        dead.meta.game_over_rule = GameOverRule::AllSnakesDead;
        assert!(is_game_over(&dead));
    }

    /// The mode→rule mapping a server game gets at creation: only Solo runs
    /// the all-dead check.
    #[test]
    fn default_game_over_rule_maps_only_solo_to_all_dead() {
        assert_eq!(
            GameMode::Solo.default_game_over_rule(),
            GameOverRule::AllSnakesDead
        );
        for mode in [
            GameMode::Standard,
            GameMode::Royale,
            GameMode::Constrictor,
            GameMode::SnailMode,
            GameMode::Wrapped,
            GameMode::WrappedConstrictor,
        ] {
            assert_eq!(
                mode.default_game_over_rule(),
                GameOverRule::LastSnakeStanding,
                "{mode:?}"
            );
        }
    }

    /// `stop_reason` checks over before the cap, so a game that is both
    /// over and at its cap reports `GameOver`.
    #[test]
    fn stop_reason_reports_game_over_before_turn_cap() {
        let game = game_with_snakes(GameMode::Standard, 0, 2); // over at turn 5
        assert_eq!(stop_reason(&game, Some(0)), Some(StopReason::GameOver));
        // Not over, under the cap: keep playing.
        let game = game_with_snakes(GameMode::Standard, 2, 0);
        assert_eq!(stop_reason(&game, Some(6)), None);
        // Not over, at the cap.
        assert_eq!(stop_reason(&game, Some(5)), Some(StopReason::TurnCap));
        // Not over, uncapped.
        assert_eq!(stop_reason(&game, None), None);
        // Over, uncapped.
        let game = game_with_snakes(GameMode::Standard, 0, 2);
        assert_eq!(stop_reason(&game, None), Some(StopReason::GameOver));
    }

    // --- eliminated_on_turn contract (rules sets it pre-increment) ---

    /// `rules` sets `eliminated_on_turn = board.turn + 1` *before* the
    /// engine increments `board.turn` (documented at
    /// `rules/src/standard.rs`), so after `advance_turn` a newly dead snake
    /// carries `eliminated_on_turn == board.turn`. Frame `Death.Turn`
    /// derives from that field, so a future reordering of the increment
    /// would silently shift every frame's death turn — pin it here for two
    /// elimination paths (wall death and snake collision).
    #[test]
    fn advance_turn_pins_eliminated_on_turn_to_post_increment_turn() {
        // Wall death: snake 0 at x=0 walking Left.
        let (mut rng, game_id) = seeded_game(0);
        let mut game = create_initial_game(
            &mut rng,
            game_id,
            11,
            11,
            GameMode::Standard,
            &[
                InitialSnake {
                    id: "wall".into(),
                    name: "Wall".into(),
                },
                InitialSnake {
                    id: "shield".into(),
                    name: "Shield".into(),
                },
            ],
        )
        .expect("valid initial game");
        // Place the walker on the left edge with its body behind it.
        let walker = game
            .board
            .snakes
            .iter_mut()
            .find(|s| s.id == "wall")
            .unwrap();
        walker.body = vec![Point::new(0, 9), Point::new(1, 9), Point::new(2, 9)];
        let moves = vec![
            ("wall".to_string(), Direction::Left),
            ("shield".to_string(), Direction::Up),
        ];
        advance_turn(&mut game, &moves, &mut rng).expect("valid turn");
        let walker = game.board.snakes.iter().find(|s| s.id == "wall").unwrap();
        assert_eq!(
            walker.eliminated_cause,
            rules::EliminationCause::OutOfBounds
        );
        assert_eq!(
            walker.eliminated_on_turn, game.board.turn,
            "wall death: eliminated_on_turn must equal the post-increment turn"
        );

        // Snake collision: a steps Right onto b's body (b's post-move
        // tail), a separate elimination path from the wall death above.
        let (mut rng, game_id) = seeded_game(1);
        let mut game = create_initial_game(
            &mut rng,
            game_id,
            11,
            11,
            GameMode::Standard,
            &[
                InitialSnake {
                    id: "a".into(),
                    name: "A".into(),
                },
                InitialSnake {
                    id: "b".into(),
                    name: "B".into(),
                },
            ],
        )
        .expect("valid initial game");
        // b: head (6,4), body trailing left; moving Up leaves (5,4) as its
        // tail. a: head (4,4) stepping Right onto exactly that tail.
        let a = game.board.snakes.iter_mut().find(|s| s.id == "a").unwrap();
        a.body = vec![Point::new(4, 4), Point::new(4, 5), Point::new(4, 6)];
        let b = game.board.snakes.iter_mut().find(|s| s.id == "b").unwrap();
        b.body = vec![Point::new(6, 4), Point::new(5, 4), Point::new(5, 5)];
        let moves = vec![
            ("a".to_string(), Direction::Right), // (4,4) -> (5,4): b's tail
            ("b".to_string(), Direction::Up),    // (6,4) -> (6,5), survives
        ];
        advance_turn(&mut game, &moves, &mut rng).expect("valid turn");
        let a = game.board.snakes.iter().find(|s| s.id == "a").unwrap();
        assert_eq!(
            a.eliminated_cause,
            rules::EliminationCause::Collision,
            "expected a snake-collision elimination"
        );
        assert_eq!(a.eliminated_by, "b");
        assert_eq!(
            a.eliminated_on_turn, game.board.turn,
            "collision death turn must equal the post-increment turn"
        );
        let b = game.board.snakes.iter().find(|s| s.id == "b").unwrap();
        assert!(!b.eliminated_cause.is_eliminated(), "b must survive");
    }

    /// Production-path gate for wrapped movement: a walker stepping off
    /// the top edge wraps to the bottom instead of wall-dying — one test,
    /// both arms of `apply_turn`'s movement dispatch (the identical board
    /// through Standard dies out of bounds).
    #[test]
    fn advance_turn_wraps_heads_instead_of_wall_death() {
        let play = |mode: GameMode| {
            let (mut rng, game_id) = seeded_game(0);
            let mut game = create_initial_game(
                &mut rng,
                game_id,
                11,
                11,
                mode,
                &[
                    InitialSnake {
                        id: "walker".into(),
                        name: "Walker".into(),
                    },
                    InitialSnake {
                        id: "helper".into(),
                        name: "Helper".into(),
                    },
                ],
            )
            .expect("valid initial game");
            // Bodies are set explicitly so the snakes cannot interact and
            // the outcome does not depend on which spawn cell the seed drew.
            let walker = game
                .board
                .snakes
                .iter_mut()
                .find(|s| s.id == "walker")
                .unwrap();
            walker.body = vec![Point::new(5, 10), Point::new(5, 9), Point::new(5, 8)];
            let helper = game
                .board
                .snakes
                .iter_mut()
                .find(|s| s.id == "helper")
                .unwrap();
            helper.body = vec![Point::new(8, 1), Point::new(8, 2), Point::new(8, 3)];
            let moves = vec![
                ("walker".to_string(), Direction::Up),
                ("helper".to_string(), Direction::Right),
            ];
            advance_turn(&mut game, &moves, &mut rng).expect("valid turn");
            game
        };

        let wrapped = play(GameMode::Wrapped);
        let walker = wrapped
            .board
            .snakes
            .iter()
            .find(|s| s.id == "walker")
            .unwrap();
        assert_eq!(walker.head(), Point::new(5, 0), "top-edge Up wraps to y=0");
        assert_eq!(
            walker.eliminated_cause,
            rules::EliminationCause::NotEliminated
        );
        assert_eq!(wrapped.board.turn, 1);

        let standard = play(GameMode::Standard);
        let walker = standard
            .board
            .snakes
            .iter()
            .find(|s| s.id == "walker")
            .unwrap();
        assert_eq!(
            walker.eliminated_cause,
            rules::EliminationCause::OutOfBounds,
            "the same board through Standard wall-dies"
        );
    }

    /// Production-path gate for `wrapped_constrictor`: constrictor's
    /// initial-board arm (food stripped, health pinned), `apply_turn`'s
    /// wrapped movement arm + post-elimination constrictor arm, and
    /// `spawn_food`'s no-food arm, all in one turn loop. Growth follows
    /// the stacked-tail skip: no growth on turn 1, one per turn from turn 2.
    #[test]
    fn wrapped_constrictor_advances_without_food() {
        let mode = GameMode::WrappedConstrictor;
        let (mut rng, game_id) = seeded_game(7);
        let mut game = create_initial_game(&mut rng, game_id, 11, 11, mode, &initial_snakes(mode))
            .expect("valid initial game");

        // Turn 0: the constrictor init arm ran — no food, full health,
        // three fully-stacked segments (no growth at init).
        assert!(game.board.food.is_empty());
        for snake in &game.board.snakes {
            assert_eq!(snake.health, 100, "{}", snake.id);
            assert_eq!(snake.body.len(), 3, "{}", snake.id);
            assert_eq!(snake.body[1], snake.body[2], "{}", snake.id);
        }

        // Turn 1 (CYCLE: snake 0 Up, snake 1 Right): the head moves but
        // the tail is still stacked, so grow_snakes pushes nothing.
        let moves: Vec<(String, Direction)> = game
            .board
            .snakes
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id.clone(), CYCLE[(game.board.turn as usize + i) % 4]))
            .collect();
        advance_turn(&mut game, &moves, &mut rng).expect("valid turn");
        assert_eq!(game.board.turn, 1);
        assert!(game.board.food.is_empty(), "no food ever spawns");
        for snake in &game.board.snakes {
            assert_eq!(snake.health, 100, "{}", snake.id);
            assert_eq!(snake.body.len(), 3, "{}: no growth on turn 1", snake.id);
            assert_ne!(snake.body[0], snake.body[1], "{}: head moved", snake.id);
            assert_eq!(
                snake.body[1], snake.body[2],
                "{}: tail still stacked",
                snake.id
            );
            assert!(!snake.eliminated_cause.is_eliminated(), "{}", snake.id);
        }

        // Turn 2 (CYCLE: snake 0 Right, snake 1 Down): the tail unstacked,
        // so grow_snakes pushes one — length 4.
        let moves: Vec<(String, Direction)> = game
            .board
            .snakes
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id.clone(), CYCLE[(game.board.turn as usize + i) % 4]))
            .collect();
        advance_turn(&mut game, &moves, &mut rng).expect("valid turn");
        assert!(game.board.food.is_empty(), "no food ever spawns");
        for snake in &game.board.snakes {
            assert_eq!(snake.health, 100, "{}", snake.id);
            assert_eq!(snake.body.len(), 4, "{}", snake.id);
            assert!(!snake.eliminated_cause.is_eliminated(), "{}", snake.id);
        }
    }

    #[test]
    fn apply_turn_propagates_move_snakes_no_move_found_error() {
        let mut game = game_with_snakes(GameMode::Standard, 2, 0);
        // Move for a0 only: non-empty (so move_snakes skips its empty-slice
        // no-op) but missing a1's entry.
        let moves = vec![("a0".to_string(), Direction::Up)];
        let error = apply_turn(&mut game, &moves).expect_err("missing move must fail");
        let msg = error.to_string();
        assert!(msg.contains("move_snakes failed"), "got: {msg}");
        assert!(msg.contains("NoMoveFound"), "got: {msg}");
    }

    #[test]
    fn apply_turn_propagates_move_snakes_zero_length_error() {
        let mut game = game_with_snakes(GameMode::Standard, 2, 0);
        game.board.snakes[1].body = vec![];
        let moves = vec![("a0".to_string(), Direction::Up)];
        let error = apply_turn(&mut game, &moves).expect_err("zero-length snake must fail");
        let msg = error.to_string();
        assert!(msg.contains("move_snakes failed"), "got: {msg}");
        assert!(msg.contains("ZeroLengthSnake"), "got: {msg}");
    }

    #[test]
    fn advance_turn_refills_minimum_food_from_empty_board() {
        for mode in MODES {
            // Constrictor and wrapped constrictor: minimum_food = 0, so
            // there is no refill contract (and their boards are always
            // foodless — remove_food runs every turn — so the
            // `!board.food.is_empty()` invariant would fail).
            if mode == GameMode::Constrictor || mode == GameMode::WrappedConstrictor {
                continue;
            }
            for seed in 0..5u64 {
                let (mut rng, game_id) = seeded_game(seed);
                let mut game =
                    create_initial_game(&mut rng, game_id, 11, 11, mode, &initial_snakes(mode))
                        .expect("valid initial game");
                game.board.food.clear();
                let moves: Vec<(String, Direction)> = game
                    .board
                    .snakes
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (s.id.clone(), CYCLE[i % 4]))
                    .collect();
                advance_turn(&mut game, &moves, &mut rng).expect("valid turn");
                assert!(
                    !game.board.food.is_empty(),
                    "mode {mode:?} seed {seed}: advance_turn spawned no food"
                );
            }
        }
    }

    #[test]
    fn scripted_games_maintain_minimum_food() {
        for mode in MODES {
            // Constrictor and wrapped constrictor: minimum_food = 0, so
            // there is no minimum-food invariant at all.
            if mode == GameMode::Constrictor || mode == GameMode::WrappedConstrictor {
                continue;
            }
            for seed in 0..5u64 {
                let boards = play_scripted_game(mode, seed);
                // Anti-vacuity: the invariant must cover a real game, not a
                // game that ended after a turn or two. Observed board counts
                // (turns + 1) at 21450c8, seeds 0..5: Standard 101; Royale
                // [101, 35, 101, 35, 35, 35]; SnailMode 7 every seed (the CYCLE
                // walk self-collides on its own snail trail at turn 6); Solo
                // [101, 101, 101, 101, 103, 101]. Standard/Solo/Snail games end
                // by starvation/trail death around turn 100/6 — not MAX_TURNS
                // (5000). The floor is 5, one turn of headroom under the
                // observed minimum of 7.
                assert!(
                    boards.len() >= 5,
                    "mode {mode:?} seed {seed}: only {} boards — game ended too early \
                     for the food invariant to mean anything",
                    boards.len()
                );
                for board in &boards[1..] {
                    assert!(
                        !board.food.is_empty(),
                        "mode {mode:?} seed {seed}: mid-game board has no food"
                    );
                }
            }
        }
    }

    // --- create_map_game (DEV-2791: map-layer boards, standard pipeline) ---

    /// A map game runs the unchanged Standard pipeline on a map-built
    /// board: `hz_inner_wall` lays its 32 hazards, the mode is Standard,
    /// and the settings pair carries the caller's hazard damage 14 (the
    /// settings-threading pin — this fails at 15 if the threading
    /// regresses). After one turn with both snakes moving Up, the
    /// MinRand-placed snakes sit at (1,1)/(1,9); their heads land on
    /// (1,2) (a ring hazard) and (1,10) (not a hazard): health is
    /// exactly 100 − 1 − 14 = 85 and 100 − 1 = 99.
    #[test]
    fn create_map_game_runs_the_standard_pipeline_with_map_hazards() {
        let map = rules::maps::get_map("hz_inner_wall").unwrap();
        let settings = rules::maps::MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            shrink_every_n_turns: 25,
            rand: rules::maps::MapRand::Min,
        };
        let snakes = vec![
            InitialSnake {
                id: "s0".into(),
                name: "Snake 0".into(),
            },
            InitialSnake {
                id: "s1".into(),
                name: "Snake 1".into(),
            },
        ];
        let game_id = Uuid::nil();
        let mut game =
            create_map_game(game_id, 11, 11, GameMode::Standard, map, &settings, &snakes)
                .expect("valid map game");

        assert_eq!(game.board.hazards.len(), 32);
        assert_eq!(game.meta.mode, GameMode::Standard);
        assert_eq!(game.meta.settings.hazard_damage_per_turn, 14);
        assert_eq!(game.snake_names["s0"], "Snake 0");

        let moves = vec![
            ("s0".to_string(), Direction::Up),
            ("s1".to_string(), Direction::Up),
        ];
        let mut rng = ChaCha8Rng::seed_from_u64(0);
        advance_turn(&mut game, &moves, &mut rng).expect("valid engine turn");

        let s0 = game.board.snakes.iter().find(|s| s.id == "s0").unwrap();
        assert_eq!(s0.head(), Point::new(1, 2));
        assert_eq!(s0.health, 85, "100 - 1 hunger - 14 hazard");
        let s1 = game.board.snakes.iter().find(|s| s.id == "s1").unwrap();
        assert_eq!(s1.head(), Point::new(1, 10));
        assert_eq!(s1.health, 99, "100 - 1 hunger, no hazard");
    }

    /// `create_map_game` propagates `setup_board` refusals with the
    /// error-context arm: 17 snakes on 11x11 refuses via the setup
    /// delegation (`TooManySnakes`, the map layer's 16 cap), the message
    /// carries the context line and Go's Display text — not a Debug
    /// variant name.
    #[test]
    fn create_map_game_propagates_setup_errors() {
        let map = rules::maps::get_map("hz_inner_wall").unwrap();
        let settings = rules::maps::MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            shrink_every_n_turns: 25,
            rand: rules::maps::MapRand::Min,
        };
        let snakes: Vec<InitialSnake> = (0..17)
            .map(|i| InitialSnake {
                id: format!("s{i}"),
                name: format!("Snake {i}"),
            })
            .collect();
        let error = create_map_game(
            Uuid::nil(),
            11,
            11,
            GameMode::Standard,
            map,
            &settings,
            &snakes,
        )
        .expect_err("17 snakes must refuse");
        let message = format!("{error:#}");
        assert!(
            message.contains("map 'hz_inner_wall' setup failed (11x11, 17 snakes)"),
            "{message}"
        );
        assert!(
            message.contains("too many snakes for fixed start positions"),
            "{message}"
        );
        assert!(!message.contains("TooManySnakes"), "{message}");
    }

    // ------------------------------------------------------------------
    // Map-turn entry points (DEV-2806): `pre_update_map_turn` /
    // `advance_map_turn` — Go's `createNextBoardState` order for map
    // games. Test-local maps only; none is registered.
    // ------------------------------------------------------------------

    fn map_turn_settings(
        standard: StandardSettings,
        rand: rules::maps::MapRand,
    ) -> rules::maps::MapSettings {
        rules::maps::MapSettings {
            standard,
            shrink_every_n_turns: 25,
            rand,
        }
    }

    /// The common §1 settings: 11x11, two snakes, `MapRand::Min` unless
    /// the caller overrides the rand.
    fn map_game_min(
        map: &'static dyn rules::maps::GameMap,
    ) -> (EngineGame, rules::maps::MapSettings) {
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        (test_map_game(map, &settings), settings)
    }

    fn test_map_game(
        map: &'static dyn rules::maps::GameMap,
        settings: &rules::maps::MapSettings,
    ) -> EngineGame {
        create_map_game(
            Uuid::nil(),
            11,
            11,
            GameMode::Standard,
            map,
            settings,
            &[
                InitialSnake {
                    id: "s0".into(),
                    name: "Snake 0".into(),
                },
                InitialSnake {
                    id: "s1".into(),
                    name: "Snake 1".into(),
                },
            ],
        )
        .expect("valid map game")
    }

    fn test_meta() -> rules::maps::MapMeta {
        rules::maps::MapMeta {
            name: "Test",
            author: "engine-core tests",
            description: "test-local map, never registered",
            version: 1,
            min_players: 0,
            max_players: 0,
            board_sizes: rules::maps::BoardSizes::Any,
            tags: &[],
        }
    }

    /// Standard setup with the food cleared — every §1 test map's setup
    /// base, so a test's food assertions see only what its own hooks add.
    fn cleared_standard_setup(
        width: i32,
        height: i32,
        snake_ids: &[String],
        settings: &rules::maps::MapSettings,
    ) -> Result<BoardState, rules::RulesError> {
        let mut board = rules::maps::get_map("standard")
            .unwrap()
            .setup_board(width, height, snake_ids, settings)?;
        board.food.clear();
        Ok(board)
    }

    /// CYCLE moves for the alive snakes of a map game, the module's
    /// scripted rule (snake index in board order, `CYCLE[(t + i) % 4]`).
    fn cycle_turn_moves(game: &EngineGame) -> Vec<(String, Direction)> {
        game.board
            .snakes
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.eliminated_cause.is_eliminated())
            .map(|(i, s)| (s.id.clone(), CYCLE[(game.board.turn as usize + i) % 4]))
            .collect()
    }

    /// A map whose `post_update_board` records the pre-increment turn as
    /// food at `(turn, 0)`.
    struct PostTurnFoodMap;

    impl rules::maps::GameMap for PostTurnFoodMap {
        fn id(&self) -> &'static str {
            "test_post_turn_food"
        }
        fn meta(&self) -> rules::maps::MapMeta {
            test_meta()
        }
        fn setup_board(
            &self,
            width: i32,
            height: i32,
            snake_ids: &[String],
            settings: &rules::maps::MapSettings,
        ) -> Result<BoardState, rules::RulesError> {
            cleared_standard_setup(width, height, snake_ids, settings)
        }
        fn post_update_board(
            &self,
            board: &mut BoardState,
            _settings: &rules::maps::MapSettings,
        ) -> Result<(), rules::RulesError> {
            board.food.push(Point::new(board.turn, 0));
            Ok(())
        }
    }

    /// A map whose `pre_update_board` pushes a hazard at `(turn, 5)`.
    struct PreHazardMap;

    impl rules::maps::GameMap for PreHazardMap {
        fn id(&self) -> &'static str {
            "test_pre_hazard"
        }
        fn meta(&self) -> rules::maps::MapMeta {
            test_meta()
        }
        fn setup_board(
            &self,
            width: i32,
            height: i32,
            snake_ids: &[String],
            settings: &rules::maps::MapSettings,
        ) -> Result<BoardState, rules::RulesError> {
            cleared_standard_setup(width, height, snake_ids, settings)
        }
        fn pre_update_board(
            &self,
            board: &mut BoardState,
            _settings: &rules::maps::MapSettings,
        ) -> Result<(), rules::RulesError> {
            board.hazards.push(Point::new(board.turn, 5));
            Ok(())
        }
    }

    /// A map whose hooks refuse with `Ruleset("boom")`.
    struct FailingMap;

    impl rules::maps::GameMap for FailingMap {
        fn id(&self) -> &'static str {
            "test_failing"
        }
        fn meta(&self) -> rules::maps::MapMeta {
            test_meta()
        }
        fn setup_board(
            &self,
            width: i32,
            height: i32,
            snake_ids: &[String],
            settings: &rules::maps::MapSettings,
        ) -> Result<BoardState, rules::RulesError> {
            cleared_standard_setup(width, height, snake_ids, settings)
        }
        fn pre_update_board(
            &self,
            _board: &mut BoardState,
            _settings: &rules::maps::MapSettings,
        ) -> Result<(), rules::RulesError> {
            Err(rules::RulesError::Ruleset("boom".into()))
        }
        fn post_update_board(
            &self,
            _board: &mut BoardState,
            _settings: &rules::maps::MapSettings,
        ) -> Result<(), rules::RulesError> {
            Err(rules::RulesError::Ruleset("boom".into()))
        }
    }

    /// `advance_map_turn` never runs the engine's `spawn_food`: the
    /// empty map's hooks are no-ops, so five hook-loop turns leave the
    /// board foodless even at `minimum_food: 5`, while one engine
    /// `advance_turn` on the same starting game tops the board up to
    /// five (the top-up path is deterministic; the chance roll at 100
    /// is effectively 99% and is NOT what the control relies on).
    #[test]
    fn advance_map_turn_never_spawns_engine_food() {
        let map = rules::maps::get_map("empty").unwrap();
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 100,
                minimum_food: 5,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        let mut game = test_map_game(map, &settings);
        let control = game.clone();

        for _ in 0..5 {
            pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
            let moves = cycle_turn_moves(&game);
            advance_map_turn(&mut game, &moves, map, &settings).expect("map turn runs");
            assert!(
                game.board.food.is_empty(),
                "map turn spawned food: {:?}",
                game.board.food
            );
        }

        let mut rng = ChaCha8Rng::seed_from_u64(0);
        let mut engine_game = control;
        let moves = cycle_turn_moves(&engine_game);
        advance_turn(&mut engine_game, &moves, &mut rng).expect("engine turn runs");
        assert!(
            engine_game.board.food.len() >= 5,
            "control lost the minimum_food top-up: {:?}",
            engine_game.board.food
        );
    }

    /// The post hook runs before the turn increment and sees the
    /// pre-increment turn: after a call made at turn `t`, the recorded
    /// food is `(t, 0)` and the board turn is `t + 1`.
    #[test]
    fn advance_map_turn_runs_post_hook_before_the_increment() {
        static POST_TURN_FOOD: PostTurnFoodMap = PostTurnFoodMap;
        let map = &POST_TURN_FOOD as &'static dyn rules::maps::GameMap;
        let (mut game, settings) = map_game_min(map);

        pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
        let moves = cycle_turn_moves(&game);
        advance_map_turn(&mut game, &moves, map, &settings).expect("map turn runs");

        assert_eq!(game.board.turn, 1);
        assert!(
            game.board.food.contains(&Point::new(0, 0)),
            "post hook saw the pre-increment turn: {:?}",
            game.board.food
        );
    }

    /// `pre_update_map_turn` runs only the pre hook: the hazard lands,
    /// the turn counter and the snakes are untouched.
    #[test]
    fn pre_update_map_turn_runs_only_the_pre_hook() {
        static PRE_HAZARD: PreHazardMap = PreHazardMap;
        let map = &PRE_HAZARD as &'static dyn rules::maps::GameMap;
        let (mut game, settings) = map_game_min(map);
        let before = game.board.clone();

        pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");

        assert!(game.board.hazards.contains(&Point::new(0, 5)));
        assert_eq!(game.board.turn, before.turn);
        assert_eq!(game.board.snakes, before.snakes);
    }

    /// §1's map (DEV-2814): standard setup through the map RNG source
    /// plus one hazard at (5,5); the post hook pushes food at (0,0) if
    /// absent — so every game-type test's food assertions see only the
    /// hook's placements, and its hazard assertions see the setup
    /// hazard the royale wipe must clear.
    struct EdgeTestMap;

    impl rules::maps::GameMap for EdgeTestMap {
        fn id(&self) -> &'static str {
            "test_edge"
        }
        fn meta(&self) -> rules::maps::MapMeta {
            test_meta()
        }
        fn setup_board(
            &self,
            width: i32,
            height: i32,
            snake_ids: &[String],
            settings: &rules::maps::MapSettings,
        ) -> Result<BoardState, rules::RulesError> {
            let mut rng = settings.rand_for(0);
            let mut board =
                rules::board::create_default_board_state(&mut *rng, width, height, snake_ids)?;
            board.hazards.push(Point::new(5, 5));
            Ok(board)
        }
        fn post_update_board(
            &self,
            board: &mut BoardState,
            _settings: &rules::maps::MapSettings,
        ) -> Result<(), rules::RulesError> {
            if !board.food.contains(&Point::new(0, 0)) {
                board.food.push(Point::new(0, 0));
            }
            Ok(())
        }
    }

    static EDGE: EdgeTestMap = EdgeTestMap;

    /// Two snakes for the §1 tests (s0/s1, the module's convention).
    fn two_snakes() -> Vec<InitialSnake> {
        vec![
            InitialSnake {
                id: "s0".into(),
                name: "Snake 0".into(),
            },
            InitialSnake {
                id: "s1".into(),
                name: "Snake 1".into(),
            },
        ]
    }

    /// The §1 constrictor init pass: `create_map_game` runs Go's init
    /// `Execute(board, nil)` — the constrictor family strips food and
    /// pins health (stacked starts mean no growth, the bodies
    /// unchanged from the raw setup). Every other game type keeps the
    /// setup board's food.
    #[test]
    fn create_map_game_runs_the_constrictor_init_pass() {
        let map = &EDGE as &'static dyn rules::maps::GameMap;
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        let ids = vec!["s0".to_string(), "s1".to_string()];
        let raw = map
            .setup_board(11, 11, &ids, &settings)
            .expect("setup runs");

        for mode in [GameMode::Constrictor, GameMode::WrappedConstrictor] {
            let game = create_map_game(Uuid::nil(), 11, 11, mode, map, &settings, &two_snakes())
                .unwrap_or_else(|e| panic!("{mode:?}: {e:#}"));
            assert!(
                game.board.food.is_empty(),
                "{mode:?}: the constrictor init pass must strip food (left: {:?})",
                game.board.food
            );
            for snake in &game.board.snakes {
                assert_eq!(snake.health, 100, "{mode:?}: {} pinned at max", snake.id);
            }
            assert_eq!(
                game.board.snakes, raw.snakes,
                "{mode:?}: stacked starts mean the init pass never grows a body"
            );
        }

        for mode in [
            GameMode::Standard,
            GameMode::Solo,
            GameMode::Royale,
            GameMode::Wrapped,
        ] {
            let game = create_map_game(Uuid::nil(), 11, 11, mode, map, &settings, &two_snakes())
                .unwrap_or_else(|e| panic!("{mode:?}: {e:#}"));
            assert!(
                !game.board.food.is_empty(),
                "{mode:?}: the standard setup placed food"
            );
        }
    }

    /// `create_map_game` wires the mode's rules: `meta.mode` is the
    /// game type's mode, `game_over_rule` follows
    /// `mode.default_game_over_rule()` (Solo gets `AllSnakesDead`), and
    /// royale takes its shrink cadence from the caller's settings while
    /// every other mode carries no royale block (the CLI's
    /// post-creation royale patch is a CLI-path concern, not a
    /// constructor one).
    #[test]
    fn create_map_game_sets_mode_rules_and_game_over() {
        let map = &EDGE as &'static dyn rules::maps::GameMap;
        let settings = rules::maps::MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            // Not `mode_rules`' 25, so the royale override is proven, not
            // the default re-observed.
            shrink_every_n_turns: 2,
            rand: rules::maps::MapRand::Min,
        };
        for (mode, expected_rule) in [
            (GameMode::Standard, GameOverRule::LastSnakeStanding),
            (GameMode::Solo, GameOverRule::AllSnakesDead),
            (GameMode::Royale, GameOverRule::LastSnakeStanding),
            (GameMode::Constrictor, GameOverRule::LastSnakeStanding),
            (GameMode::Wrapped, GameOverRule::LastSnakeStanding),
            (
                GameMode::WrappedConstrictor,
                GameOverRule::LastSnakeStanding,
            ),
        ] {
            let game = create_map_game(Uuid::nil(), 11, 11, mode, map, &settings, &two_snakes())
                .unwrap_or_else(|e| panic!("{mode:?}: {e:#}"));
            assert_eq!(game.meta.mode, mode);
            assert_eq!(game.meta.game_over_rule, expected_rule, "{mode:?}");
            match mode {
                GameMode::Royale => {
                    let royale = game
                        .meta
                        .royale
                        .as_ref()
                        .unwrap_or_else(|| panic!("{mode:?}: royale settings required"));
                    assert_eq!(
                        royale.shrink_every_n_turns, settings.shrink_every_n_turns,
                        "{mode:?}: the shrink cadence comes from the map settings"
                    );
                }
                _ => {
                    assert!(
                        game.meta.royale.is_none(),
                        "{mode:?}: non-royale modes carry no royale block"
                    );
                }
            }
        }
    }

    /// `create_map_game` refuses SnailMode — an arena map alias, not a
    /// Go game type.
    #[test]
    fn create_map_game_refuses_snail_mode() {
        let map = &EDGE as &'static dyn rules::maps::GameMap;
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        let error = create_map_game(
            Uuid::nil(),
            11,
            11,
            GameMode::SnailMode,
            map,
            &settings,
            &two_snakes(),
        )
        .expect_err("snail mode must refuse");
        let message = format!("{error:#}");
        assert!(message.contains("Go game types only"), "{message}");
    }

    /// `advance_map_turn` runs the mode's movement stage: a head
    /// crossing the right edge survives (wrapped to x=0) under Wrapped,
    /// and the same move eliminates the snake under Standard.
    #[test]
    fn advance_map_turn_wraps_heads_under_wrapped() {
        let map = &EDGE as &'static dyn rules::maps::GameMap;
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        let mut game = create_map_game(
            Uuid::nil(),
            11,
            11,
            GameMode::Wrapped,
            map,
            &settings,
            &two_snakes(),
        )
        .expect("valid wrapped map game");
        // `place_snakes_fixed` never puts a snake on the edge, so put
        // one there by hand: s0's head at x=10 moving right.
        game.board.snakes[0].body = vec![Point::new(10, 5), Point::new(9, 5), Point::new(8, 5)];
        let moves = vec![
            ("s0".to_string(), Direction::Right),
            ("s1".to_string(), Direction::Up),
        ];
        pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
        advance_map_turn(&mut game, &moves, map, &settings).expect("map turn runs");

        let s0 = &game.board.snakes[0];
        assert_eq!(s0.head(), Point::new(0, 5), "the head wrapped to x=0");
        assert!(
            !s0.eliminated_cause.is_eliminated(),
            "wrapped heads never die off-board"
        );

        // The same move under Standard: out of bounds, eliminated.
        let mut game = create_map_game(
            Uuid::nil(),
            11,
            11,
            GameMode::Standard,
            map,
            &settings,
            &two_snakes(),
        )
        .expect("valid standard map game");
        game.board.snakes[0].body = vec![Point::new(10, 5), Point::new(9, 5), Point::new(8, 5)];
        pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
        advance_map_turn(&mut game, &moves, map, &settings).expect("map turn runs");

        let s0 = &game.board.snakes[0];
        assert!(
            s0.eliminated_cause == rules::EliminationCause::OutOfBounds,
            "standard movement kills the off-board head ({:?})",
            s0.eliminated_cause
        );
    }

    /// The constrictor arm's order: `remove_food` runs inside the
    /// stages (before the post hook), so a turn's food is only the
    /// hook's fresh placement; `grow_snakes` skips the stacked tail of
    /// a just-moved body (lengths 3, 3, 4, 5 over the first turns),
    /// and `feed_snakes` runs before `remove_food` — a snake that
    /// steps onto food is in the returned `fed` list.
    #[test]
    fn advance_map_turn_constrictor_removes_food_before_the_post_hook() {
        let map = &EDGE as &'static dyn rules::maps::GameMap;
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        let mut game = create_map_game(
            Uuid::nil(),
            11,
            11,
            GameMode::Constrictor,
            map,
            &settings,
            &two_snakes(),
        )
        .expect("valid constrictor map game");
        // Deterministic bodies: stacked starts away from the (5,5)
        // hazard (the init pass left them stacked, but pin them so the
        // lengths below are this test's, not placement's).
        game.board.snakes[0].body = vec![Point::new(5, 7), Point::new(5, 7), Point::new(5, 7)];
        game.board.snakes[1].body = vec![Point::new(3, 3), Point::new(3, 3), Point::new(3, 3)];
        game.board.food.clear();

        let up = vec![
            ("s0".to_string(), Direction::Up),
            ("s1".to_string(), Direction::Up),
        ];
        pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
        advance_map_turn(&mut game, &up, map, &settings).expect("map turn runs");
        assert_eq!(
            game.board.food,
            vec![Point::new(0, 0)],
            "only the post hook's food survives the turn (the setup food is gone)"
        );
        for snake in &game.board.snakes {
            assert_eq!(
                snake.body.len(),
                3,
                "{}: the moved body's stacked tail is skipped by grow_snakes",
                snake.id
            );
        }

        pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
        advance_map_turn(&mut game, &up, map, &settings).expect("map turn runs");
        for snake in &game.board.snakes {
            assert_eq!(
                snake.body.len(),
                4,
                "{}: the unstacked tail grows from turn 2",
                snake.id
            );
        }

        // Feed before remove: s0 steps down onto (0,0) and lands in
        // `fed`; the post hook re-adds its fresh (0,0) afterwards.
        game.board.snakes[0].body = vec![Point::new(0, 1), Point::new(0, 1), Point::new(0, 1)];
        let down = vec![
            ("s0".to_string(), Direction::Down),
            ("s1".to_string(), Direction::Up),
        ];
        pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
        let fed = advance_map_turn(&mut game, &down, map, &settings).expect("map turn runs");
        assert_eq!(fed, vec!["s0".to_string()], "feed runs before remove_food");
        assert_eq!(
            game.board.food,
            vec![Point::new(0, 0)],
            "the post hook's fresh (0,0) is the turn's only food"
        );
    }

    /// The royale arm on the map path: the stage wipes the map's
    /// hazards (the (5,5) setup hazard is gone from turn 1), the ring
    /// is empty before the first shrink, and the edges draw from the
    /// MAP's source — `MapRand::Min` gives the x=0 column, `Max` the
    /// y=H-1 row (Go's `GetRand(0)` behavior, which the game seed
    /// cannot reproduce).
    #[test]
    fn advance_map_turn_royale_wipes_map_hazards_and_draws_from_the_map_source() {
        let map = &EDGE as &'static dyn rules::maps::GameMap;
        for (rand, expected_ring) in [
            (
                rules::maps::MapRand::Min,
                (0..11).map(|y| Point::new(0, y)).collect::<Vec<_>>(),
            ),
            (
                rules::maps::MapRand::Max,
                (0..11).map(|x| Point::new(x, 10)).collect::<Vec<_>>(),
            ),
        ] {
            let settings = rules::maps::MapSettings {
                standard: StandardSettings {
                    food_spawn_chance: 15,
                    minimum_food: 1,
                    hazard_damage_per_turn: 14,
                },
                shrink_every_n_turns: 2,
                rand,
            };
            let mut game = create_map_game(
                Uuid::nil(),
                11,
                11,
                GameMode::Royale,
                map,
                &settings,
                &two_snakes(),
            )
            .unwrap_or_else(|e| panic!("{rand:?}: {e:#}"));
            assert!(
                game.board.hazards.contains(&Point::new(5, 5)),
                "{rand:?}: the setup placed the map hazard"
            );

            let up = vec![
                ("s0".to_string(), Direction::Up),
                ("s1".to_string(), Direction::Up),
            ];
            // Turn 1 (turn+1 = 1 < 2): the wipe ran, no ring yet.
            pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
            advance_map_turn(&mut game, &up, map, &settings).expect("map turn runs");
            assert!(
                !game.board.hazards.contains(&Point::new(5, 5)),
                "{rand:?}: the royale stage wiped the map's hazards"
            );
            assert!(
                game.board.hazards.is_empty(),
                "{rand:?}: no ring before the first shrink ({:?})",
                game.board.hazards
            );

            // Turn 2 (turn+1 = 2 >= 2): the first ring, edges drawn from
            // the map's source (x outer, y inner — populate's order).
            pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
            advance_map_turn(&mut game, &up, map, &settings).expect("map turn runs");
            assert_eq!(
                game.board.hazards, expected_ring,
                "{rand:?}: the ring's edge draw comes from the map's source"
            );
        }
    }

    /// The mode and drift guards: a SnailMode game refuses with the
    /// mode named, and a royale shrink mismatch refuses — both before
    /// any mutation (the board is untouched).
    #[test]
    fn advance_map_turn_refuses_snail_mode_and_royale_shrink_drift() {
        let map = &EDGE as &'static dyn rules::maps::GameMap;

        // SnailMode (an arena map alias, not a Go game type): the mode
        // guard. Settings matching mode_rules(SnailMode) so the refusal
        // is the mode guard's, not the settings guard's.
        let (mut rng, game_id) = seeded_game(0);
        let mut game = create_initial_game(
            &mut rng,
            game_id,
            11,
            11,
            GameMode::SnailMode,
            &two_snakes(),
        )
        .expect("valid snail game");
        let before = game.board.clone();
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        let error =
            advance_map_turn(&mut game, &[], map, &settings).expect_err("snail mode must refuse");
        let message = format!("{error:#}");
        assert!(message.contains("Go game types only"), "{message}");
        assert!(message.contains("game mode SnailMode"), "{message}");
        assert_eq!(
            game.board, before,
            "a refused call must not mutate the board"
        );

        // Royale shrink drift: same standard settings, a different
        // shrink cadence than the game's royale block.
        let mut game = create_map_game(
            Uuid::nil(),
            11,
            11,
            GameMode::Royale,
            map,
            &rules::maps::MapSettings {
                standard: StandardSettings {
                    food_spawn_chance: 15,
                    minimum_food: 1,
                    hazard_damage_per_turn: 14,
                },
                shrink_every_n_turns: 2,
                rand: rules::maps::MapRand::Min,
            },
            &two_snakes(),
        )
        .expect("valid royale map game");
        let before = game.board.clone();
        let drifted = rules::maps::MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            shrink_every_n_turns: 3,
            rand: rules::maps::MapRand::Min,
        };
        let error = advance_map_turn(&mut game, &[], map, &drifted)
            .expect_err("the drifted shrink must refuse");
        let message = format!("{error:#}");
        assert!(message.contains("shrink cadence drifted"), "{message}");
        assert_eq!(
            game.board, before,
            "a refused call must not mutate the board"
        );
    }

    /// The drift guard: `game.meta.settings` diverging from
    /// `settings.standard` refuses before any mutation.
    #[test]
    fn advance_map_turn_refuses_settings_drift() {
        static POST_TURN_FOOD: PostTurnFoodMap = PostTurnFoodMap;
        let map = &POST_TURN_FOOD as &'static dyn rules::maps::GameMap;
        let settings = map_turn_settings(
            StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: 14,
            },
            rules::maps::MapRand::Min,
        );
        let mut game = test_map_game(map, &settings);
        game.meta.settings.hazard_damage_per_turn = 15;
        let before = game.board.clone();

        let error = advance_map_turn(&mut game, &[], map, &settings)
            .expect_err("drifted settings must refuse");
        let message = format!("{error:#}");
        assert!(message.contains("settings drifted"), "{message}");
        assert_eq!(
            game.board, before,
            "a refused call must not mutate the board"
        );
    }

    /// Hook errors surface with Go's wrapper text and the inner
    /// `RulesError`'s `Display` — never a Debug variant name.
    #[test]
    fn map_hook_errors_use_go_wrapper_text() {
        static FAILING: FailingMap = FailingMap;
        let map = &FAILING as &'static dyn rules::maps::GameMap;
        let (mut game, settings) = map_game_min(map);

        let pre_error =
            pre_update_map_turn(&mut game, map, &settings).expect_err("the pre hook must refuse");
        assert_eq!(
            pre_error.to_string(),
            "Error pre-updating board with game map: boom"
        );

        let post_error = advance_map_turn(&mut game, &[], map, &settings)
            .expect_err("the post hook must refuse");
        let message = post_error.to_string();
        assert_eq!(message, "Error post-updating board with game map: boom");
        assert!(!message.contains("Ruleset("), "{message}");
    }

    /// Engine half of the seed pin: two map seeds through the same
    /// hook loop produce different games (the CLI's `-r` reaches the
    /// map's `MapRand` via the `map_seed` draw).
    #[test]
    fn different_map_seeds_produce_different_games() {
        let map = rules::maps::get_map("standard").unwrap();
        let run = |seed: u64| {
            let settings = map_turn_settings(
                StandardSettings {
                    food_spawn_chance: 15,
                    minimum_food: 1,
                    hazard_damage_per_turn: 14,
                },
                rules::maps::MapRand::Seeded(seed),
            );
            let mut game = test_map_game(map, &settings);
            let mut frames = vec![game.board.clone()];
            for _ in 0..5 {
                pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
                let moves = cycle_turn_moves(&game);
                advance_map_turn(&mut game, &moves, map, &settings).expect("map turn runs");
                frames.push(game.board.clone());
            }
            frames
        };

        let frames_a = run(7);
        let frames_b = run(42);
        assert_ne!(
            frames_a, frames_b,
            "map seeds 7 and 42 produced identical games"
        );
    }

    /// `healing_pools` heals through the CLI's map hook loop and caps
    /// at 100 (DEV-2795's end-to-end pin): 11x11, two snakes, damage
    /// −10, shrink 10, `MapRand::Min`. Under Min the snakes start at
    /// `(1,1)`/`(1,9)`, the pools are `(3,3)`/`(7,7)`, the food
    /// `(0,2)`/`(0,8)`/`(5,5)` sits off the path, and the map-layer
    /// chance roll never fires (Min's `intn(100)` = 0 → `100 < 15`),
    /// so no food ever spawns or is eaten — the only health changes
    /// are hunger and the pools. Snake 0 walks onto the pool
    /// `(3,3)`, snake 1 walks away; then a second cycle from health
    /// 98 pins the cap at 100. The snakes are found by HEAD LOOKUP,
    /// never by vector index.
    #[test]
    fn healing_pool_heals_through_the_map_hook_loop() {
        let map = rules::maps::get_map("healing_pools").unwrap();
        let settings = rules::maps::MapSettings {
            standard: StandardSettings {
                food_spawn_chance: 15,
                minimum_food: 1,
                hazard_damage_per_turn: -10,
            },
            shrink_every_n_turns: 10,
            rand: rules::maps::MapRand::Min,
        };
        let mut game = test_map_game(map, &settings);

        // The setup facts this walk depends on (loud, not assumed).
        assert_eq!(game.board.hazards, [Point::new(3, 3), Point::new(7, 7)]);
        fn find(game: &EngineGame, head: (i32, i32)) -> &rules::types::Snake {
            game.board
                .snakes
                .iter()
                .find(|s| (s.head().x, s.head().y) == head)
                .unwrap_or_else(|| panic!("no snake at {head:?}"))
        }
        let s0 = find(&game, (1, 1)).id.clone();
        let s1 = find(&game, (1, 9)).id.clone();
        let health = |game: &EngineGame, id: &str| {
            game.board
                .snakes
                .iter()
                .find(|s| s.id == id)
                .unwrap()
                .health
        };
        let body_len = |game: &EngineGame, id: &str| {
            game.board
                .snakes
                .iter()
                .find(|s| s.id == id)
                .unwrap()
                .body
                .len()
        };

        // First cycle: health 50, Right/Right/Up/Up onto the pool (3,3).
        for snake in &mut game.board.snakes {
            if snake.id == s0 {
                snake.health = 50;
            }
        }
        let mut healths = Vec::new();
        for (m0, m1) in [
            (Direction::Right, Direction::Down),
            (Direction::Right, Direction::Down),
            (Direction::Up, Direction::Down),
            (Direction::Up, Direction::Down),
        ] {
            pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
            let moves = vec![(s0.clone(), m0), (s1.clone(), m1)];
            advance_map_turn(&mut game, &moves, map, &settings).expect("map turn runs");
            healths.push(health(&game, &s0));
        }
        // Health per turn: 49, 48, 47, then 46 + 10 = 56 on the pool —
        // asserted after EVERY advance (DEV-2795 review carryover: the
        // per-turn values, not only the cycle's end).
        assert_eq!(healths, [49, 48, 47, 56], "the pool heals through the loop");
        assert_eq!(health(&game, &s0), 56, "the pool heals through the loop");
        assert_eq!(body_len(&game, &s0), 3, "a heal never grows the snake");
        assert_eq!(
            health(&game, &s1),
            96,
            "the off-pool snake starves normally"
        );
        assert_eq!(find(&game, (3, 3)).id, s0);
        assert_eq!(find(&game, (1, 5)).id, s1);

        // Second cycle: health 98, a 4-cycle back onto the pool —
        // Right (4,3), Up (4,4), Left (3,4), Down (3,3); never straight
        // back onto the neck. 94 + 10 = 104, clamped to 100.
        for snake in &mut game.board.snakes {
            if snake.id == s0 {
                snake.health = 98;
            }
        }
        let mut healths = Vec::new();
        for (m0, m1) in [
            (Direction::Right, Direction::Down),
            (Direction::Up, Direction::Down),
            (Direction::Left, Direction::Down),
            (Direction::Down, Direction::Down),
        ] {
            pre_update_map_turn(&mut game, map, &settings).expect("pre hook runs");
            let moves = vec![(s0.clone(), m0), (s1.clone(), m1)];
            advance_map_turn(&mut game, &moves, map, &settings).expect("map turn runs");
            healths.push(health(&game, &s0));
        }
        // Health per turn: 97, 96, 95, then 94 + 10 = 104 clamped to
        // 100 — asserted after EVERY advance (DEV-2795 review
        // carryover).
        assert_eq!(
            healths,
            [97, 96, 95, 100],
            "the per-turn heal values (the cap on the pool turn)"
        );
        assert_eq!(
            health(&game, &s0),
            100,
            "the heal caps at SNAKE_MAX_HEALTH (94 + 10 = 104 -> 100)"
        );
        assert_eq!(body_len(&game, &s0), 3);
        assert_eq!(health(&game, &s1), 92);
        assert_eq!(find(&game, (3, 3)).id, s0);
        assert_eq!(find(&game, (1, 1)).id, s1);
        // 8 turns played: no removal yet (shrink 10), both pools on.
        assert_eq!(game.board.hazards, [Point::new(3, 3), Point::new(7, 7)]);
    }
}
