//! Frame data serialization for the Battlesnake board viewer
//!
//! This module converts the internal game state to the PascalCase JSON format
//! expected by the board viewer.

use std::collections::BTreeMap;

use rules::Point;
use serde::Serialize;

use super::EngineGame;

/// Frame data in PascalCase format for the board viewer
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct EngineGameFrame {
    pub turn: i32,
    pub snakes: Vec<FrameSnake>,
    pub food: Vec<FrameCoord>,
    pub hazards: Vec<FrameCoord>,
    /// Legacy engine map state. Arena has no map state, so these are always
    /// empty, but present like in the engine's frames.
    pub game_state: BTreeMap<String, String>,
    pub point_state: Vec<serde_json::Value>,
}

/// Legacy engine `Error` for a move that timed out (BattlesnakeOfficial/engine
/// `client/snake_errors.go`).
pub const TIMEOUT_ERROR: &str = "A response was not received before the timeout";

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FrameSnake {
    #[serde(rename = "ID")]
    pub id: String,
    pub name: String,
    pub body: Vec<FrameCoord>,
    pub health: i32,
    pub color: String,
    pub head_type: String,
    pub tail_type: String,
    pub latency: String,
    pub shout: String,
    pub squad: String,
    #[serde(rename = "APIVersion")]
    pub api_version: String,
    pub author: String,
    pub death: Option<FrameDeath>,
    pub eliminated_cause: String,
    pub eliminated_by: String,
    /// HTTP status of the snake's /move reply; 0 when none arrived.
    pub status_code: u16,
    /// Legacy engine error text for the move ("" when it succeeded).
    pub error: String,
    /// Per-phase HTTP timings in the legacy engine; arena doesn't trace them.
    pub timing_micros: BTreeMap<String, i64>,
    pub is_bot: bool,
    pub is_environment: bool,
    /// Never public: always "" (the engine blanked it too).
    #[serde(rename = "URL")]
    pub url: String,
    #[serde(rename = "ProxyURL")]
    pub proxy_url: String,
}

/// Legacy engine `Error` for a move result: timeouts get the engine's timeout
/// text, non-200 replies "Bad HTTP status code N", anything else "".
fn move_error(result: &MoveResult) -> String {
    if result.outcome.timed_out() {
        return TIMEOUT_ERROR.to_string();
    }
    // Deliberate legacy quirk: ANY status ≠ 200 gets the bad-status text,
    // including a 2xx (e.g. 201) that carried a usable move.
    match result.outcome.status_code() {
        Some(code) if code != 200 => format!("Bad HTTP status code {code}"),
        _ => String::new(),
    }
}

/// Bring a persisted frame up to the legacy engine's public frame shape at
/// serve time. Frames written before DEV-1502 lack the engine-only fields and
/// recorded a timeout as `Latency: "timeout"`; the engine reported the timeout
/// in ms plus an `Error`. Snake URLs and API versions are blanked like the
/// engine's public API did. The engine's jsonpb `EmitDefaults` contract is
/// "always present, `""` when empty" — required fields must always be
/// present for strict clients — so every engine string field is filled to
/// `""` when missing or null, inside `Death` too. Idempotent.
pub fn normalize_public_frame(frame: &mut serde_json::Value, timeout_ms: i64) {
    use serde_json::{Value, json};

    let Some(frame) = frame.as_object_mut() else {
        return;
    };
    // Present-but-null counts as missing: archived v1/v2 Play objects
    // serialize typed `Option`s as JSON null in these keys, and the fill
    // below makes their public shape match the DB path's `0`/`""`/`false`/
    // `{}`/`[]`. DB frames never carry null there (non-optional types), so
    // DB output is unchanged.
    let fill = |frame: &mut serde_json::Map<String, Value>, key: &str, value: Value| {
        if frame.get(key).is_none_or(Value::is_null) {
            frame.insert(key.to_string(), value);
        }
    };
    fill(frame, "GameState", json!({}));
    fill(frame, "PointState", json!([]));
    let Some(snakes) = frame.get_mut("Snakes").and_then(Value::as_array_mut) else {
        return;
    };
    for snake in snakes.iter_mut().filter_map(Value::as_object_mut) {
        fill(snake, "StatusCode", json!(0));
        fill(snake, "Error", json!(""));
        fill(snake, "TimingMicros", json!({}));
        fill(snake, "IsBot", json!(false));
        fill(snake, "IsEnvironment", json!(false));
        // Engine jsonpb EmitDefaults: string fields are always present, `""`
        // when empty. Archived v1/v2 objects serialize `EngineSnake`'s
        // `Option<String>`s as null here; present values are never touched
        // (a `"0"` Latency or the "timeout" sentinel is only ever missing
        // or null, and the sentinel check below matches the exact string).
        for key in [
            "Shout", "Squad", "Author", "Color", "HeadType", "TailType", "Latency",
        ] {
            fill(snake, key, json!(""));
        }
        // Same contract inside a non-null Death: only fields *inside* the
        // object are filled; a snake with `"Death": null` stays null (the
        // engine serves null for alive snakes).
        if let Some(death) = snake.get_mut("Death").and_then(Value::as_object_mut) {
            fill(death, "EliminatedBy", json!(""));
            fill(death, "Cause", json!(""));
        }
        for key in ["URL", "ProxyURL", "APIVersion"] {
            snake.insert(key.to_string(), json!(""));
        }
        if snake.get("Latency").and_then(Value::as_str) == Some("timeout") {
            snake.insert("Latency".to_string(), json!(timeout_ms.to_string()));
            if snake
                .get("Error")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .is_empty()
            {
                snake.insert("Error".to_string(), json!(TIMEOUT_ERROR));
            }
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FrameCoord {
    #[serde(rename = "X")]
    pub x: i32,
    #[serde(rename = "Y")]
    pub y: i32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FrameDeath {
    pub cause: String,
    pub turn: i32,
    pub eliminated_by: String,
}

impl From<Point> for FrameCoord {
    fn from(pos: Point) -> Self {
        FrameCoord { x: pos.x, y: pos.y }
    }
}

pub use engine_core::wire::SnakeCustomizations;

use crate::snake_client::MoveResult;

/// Convert an EngineGame state to a frame for the board viewer.
///
/// Includes latency info from move results when provided. A snake's death
/// is derived from its own elimination fields (`eliminated_cause` /
/// `eliminated_on_turn` / `eliminated_by`) — there is no parallel death
/// list; the cause string is `EliminationCause::arena_slug()`.
pub fn game_to_frame(
    game: &EngineGame,
    move_results: &[MoveResult],
    customizations: &std::collections::HashMap<String, SnakeCustomizations>,
) -> EngineGameFrame {
    EngineGameFrame {
        turn: game.board.turn,
        snakes: game
            .board
            .snakes
            .iter()
            .map(|s| {
                let death = s.eliminated_cause.is_eliminated().then(|| FrameDeath {
                    cause: s.eliminated_cause.arena_slug().to_string(),
                    turn: s.eliminated_on_turn,
                    eliminated_by: s.eliminated_by.clone(),
                });
                let eliminated_cause = if s.eliminated_cause.is_eliminated() {
                    s.eliminated_cause.arena_slug().to_string()
                } else {
                    String::new()
                };
                let eliminated_by = if s.eliminated_cause.is_eliminated() {
                    s.eliminated_by.clone()
                } else {
                    String::new()
                };

                // Latency like the engine: measured ms clamped to [1, timeout],
                // and a timeout reports the full timeout (with an Error)
                // rather than a sentinel. Identical to the `you.latency` the
                // snake sees on its next request.
                let result = move_results.iter().find(|r| r.snake_id == s.id);
                let latency = result
                    .and_then(|r| {
                        crate::wire::reported_latency_ms(
                            r.latency_ms,
                            r.outcome.timed_out(),
                            game.meta.timeout,
                        )
                    })
                    .map_or_else(|| "0".to_string(), |ms| ms.to_string());
                let status_code = result
                    .map(|r| r.outcome.status_code().unwrap_or(0))
                    .unwrap_or(0);
                let error = result.map(move_error).unwrap_or_default();

                // Get shout from move result if available
                let shout = move_results
                    .iter()
                    .find(|r| r.snake_id == s.id)
                    .and_then(|r| r.shout.clone())
                    .unwrap_or_default();

                let name = game
                    .snake_names
                    .get(&s.id)
                    .cloned()
                    .unwrap_or_else(|| s.id.clone());

                FrameSnake {
                    id: s.id.clone(),
                    name,
                    body: s
                        .body
                        .iter()
                        .map(|p| FrameCoord { x: p.x, y: p.y })
                        .collect(),
                    health: s.health,
                    color: customizations
                        .get(&s.id)
                        .map(|c| c.color.clone())
                        .filter(|c| !c.is_empty())
                        .unwrap_or_else(|| generate_snake_color(&s.id)),
                    head_type: customizations
                        .get(&s.id)
                        .map(|c| c.head.clone())
                        .filter(|h| !h.is_empty())
                        .unwrap_or_else(|| "default".to_string()),
                    tail_type: customizations
                        .get(&s.id)
                        .map(|c| c.tail.clone())
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| "default".to_string()),
                    latency,
                    shout,
                    squad: "".to_string(),
                    api_version: "1".to_string(),
                    author: customizations
                        .get(&s.id)
                        .map(|c| c.author.clone())
                        .unwrap_or_default(),
                    death,
                    eliminated_cause,
                    eliminated_by,
                    status_code,
                    error,
                    timing_micros: BTreeMap::new(),
                    is_bot: false,
                    is_environment: false,
                    url: String::new(),
                    proxy_url: String::new(),
                }
            })
            .collect(),
        food: game.board.food.iter().map(|p| (*p).into()).collect(),
        // Snail Mode stores pending-trail bookkeeping as off-board points
        // inside `board.hazards`. Frames feed the board viewer (which should
        // only show real, on-board hazards -- stacked duplicates included)
        // and are never read back into engine state (`run_game` retries wipe
        // partial turns and replay from turn 0), so bookkeeping points are
        // excluded from persistence.
        hazards: game.board.on_board_hazards().map(|p| (*p).into()).collect(),
        game_state: BTreeMap::new(),
        point_state: Vec::new(),
    }
}

/// Generate a consistent color for a snake based on its ID. Also used by
/// the public game lists, which seed it with the snake's per-game seat so
/// the generated color matches the game's frames.
pub(crate) fn generate_snake_color(id: &str) -> String {
    // Generate a color from the hash of the ID
    let hash: u32 = id
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));

    // Use the hash to generate a hue
    let hue = (hash % 360) as f32;
    let saturation: f32 = 0.7;
    let lightness: f32 = 0.5;

    // HSL to RGB conversion
    let c: f32 = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let x: f32 = c * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let m: f32 = lightness - c / 2.0;

    let (r, g, b) = match hue as i32 {
        0..=59 => (c, x, 0.0),
        60..=119 => (x, c, 0.0),
        120..=179 => (0.0, c, x),
        180..=239 => (0.0, x, c),
        240..=299 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };

    let r = ((r + m) * 255.0) as u8;
    let g = ((g + m) * 255.0) as u8;
    let b = ((b + m) * 255.0) as u8;

    format!("#{:02x}{:02x}{:02x}", r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::GameMeta;
    use rules::{BoardState, EliminationCause, Snake, StandardSettings};

    #[test]
    fn test_frame_coord_serialization() {
        let coord = FrameCoord { x: 5, y: 10 };
        let json = serde_json::to_string(&coord).unwrap();
        assert!(json.contains("\"X\":5"));
        assert!(json.contains("\"Y\":10"));
    }

    #[test]
    fn test_generate_snake_color() {
        let color1 = generate_snake_color("snake-1");
        let color2 = generate_snake_color("snake-2");

        // Colors should be different for different IDs
        assert_ne!(color1, color2);

        // Color should be consistent
        assert_eq!(color1, generate_snake_color("snake-1"));

        // Should be a valid hex color
        assert!(color1.starts_with('#'));
        assert_eq!(color1.len(), 7);
    }

    #[test]
    fn test_game_to_frame_basic() {
        let game = create_test_game();

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        assert_eq!(frame.turn, 0);
        assert_eq!(frame.snakes.len(), 1);
        assert_eq!(frame.snakes[0].id, "snake-1");
        assert_eq!(frame.snakes[0].name, "Test Snake");
        assert_eq!(frame.snakes[0].health, 100);
        assert!(frame.snakes[0].death.is_none());
        assert_eq!(frame.snakes[0].eliminated_cause, "");
        assert_eq!(frame.snakes[0].eliminated_by, "");
    }

    #[test]
    fn test_game_to_frame_derives_death_from_snake_fields() {
        let mut game = create_test_game();
        game.board.snakes[0].eliminated_cause = EliminationCause::OutOfBounds;
        game.board.snakes[0].eliminated_on_turn = 5;

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        assert_eq!(frame.snakes.len(), 1);
        assert!(frame.snakes[0].death.is_some());
        let death = frame.snakes[0].death.as_ref().unwrap();
        assert_eq!(death.cause, "wall-collision");
        assert_eq!(death.turn, 5);
        assert_eq!(frame.snakes[0].eliminated_cause, "wall-collision");
    }

    #[test]
    fn test_game_to_frame_with_eliminated_by() {
        let mut game = create_test_game();
        game.board.snakes[0].eliminated_cause = EliminationCause::HeadToHeadCollision;
        game.board.snakes[0].eliminated_on_turn = 10;
        game.board.snakes[0].eliminated_by = "snake-2".to_string();

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        let death = frame.snakes[0].death.as_ref().unwrap();
        assert_eq!(death.cause, "head-collision");
        assert_eq!(death.turn, 10);
        assert_eq!(death.eliminated_by, "snake-2");
        assert_eq!(frame.snakes[0].eliminated_by, "snake-2");
    }

    /// Prod analytics read `Snakes[].Death.Turn` straight from
    /// `turns.frame_data` (tie-rate SQL), so `Death.Turn` must equal the
    /// frame's turn on the death frame. `Death.turn` is now literally
    /// `snake.eliminated_on_turn`, so this test — driving a real turn
    /// through `apply_turn_results` — is what catches a future reordering
    /// of the turn increment in the rules/engine pipeline (a direct unit
    /// assertion on the field could not fail after this change).
    #[test]
    fn frame_death_turn_equals_frame_turn_for_real_deaths() {
        use crate::snake_client::MoveResult;
        use std::collections::HashMap;

        let result = |id: &str, dir| MoveResult {
            snake_id: id.to_string(),
            direction: dir,
            latency_ms: Some(42),
            shout: None,
            outcome: engine_core::move_response::MoveOutcome::Ok { status_code: 200 },
        };
        let drive = |game: &mut crate::engine::EngineGame, results: &[MoveResult]| {
            let mut food_eaten = HashMap::new();
            let mut last_moves = HashMap::new();
            let mut snake_contexts = HashMap::new();
            crate::game_runner::apply_turn_results(
                game,
                results,
                &mut food_eaten,
                &mut last_moves,
                &mut snake_contexts,
                &mut rand::thread_rng(),
            )
            .expect("valid turn");
        };

        // Wall death: snake 0 at x=0 walking Left off the board.
        let mut game = create_test_game();
        game.board.snakes.push(rules::Snake {
            id: "snake-2".to_string(),
            body: vec![Point::new(6, 5), Point::new(6, 4), Point::new(6, 3)],
            health: 90,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
        game.snake_names
            .insert("snake-2".to_string(), "Snake 2".to_string());
        game.board.snakes[0].body = vec![Point::new(0, 9), Point::new(1, 9), Point::new(2, 9)];
        drive(
            &mut game,
            &[
                result("snake-1", rules::Direction::Left),
                result("snake-2", rules::Direction::Up),
            ],
        );
        let frame = game_to_frame(&game, &[], &HashMap::new());
        let death = frame.snakes[0].death.as_ref().expect("wall death recorded");
        assert_eq!(death.cause, "wall-collision");
        assert_eq!(
            death.turn, frame.turn,
            "wall death: Death.Turn must equal the death frame's turn"
        );

        // Snake collision: snake 0 steps onto snake 1's post-move tail.
        let mut game = create_test_game();
        game.board.snakes[0].body = vec![Point::new(4, 4), Point::new(4, 5), Point::new(4, 6)];
        game.board.snakes.push(rules::Snake {
            id: "snake-2".to_string(),
            body: vec![Point::new(6, 4), Point::new(5, 4), Point::new(5, 5)],
            health: 90,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
        game.snake_names
            .insert("snake-2".to_string(), "Snake 2".to_string());
        drive(
            &mut game,
            &[
                result("snake-1", rules::Direction::Right),
                result("snake-2", rules::Direction::Up),
            ],
        );
        let frame = game_to_frame(&game, &[], &HashMap::new());
        let death = frame.snakes[0]
            .death
            .as_ref()
            .expect("collision death recorded");
        assert_eq!(death.cause, "snake-collision");
        assert_eq!(death.eliminated_by, "snake-2");
        assert_eq!(
            death.turn, frame.turn,
            "collision death: Death.Turn must equal the death frame's turn"
        );
    }

    #[test]
    fn test_game_to_frame_multiple_snakes() {
        let mut game = create_test_game();
        // Add a second snake
        game.board.snakes.push(Snake {
            id: "snake-2".to_string(),
            body: vec![Point::new(3, 3), Point::new(3, 2), Point::new(3, 1)],
            health: 80,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        });
        game.snake_names
            .insert("snake-2".to_string(), "Second Snake".to_string());

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        assert_eq!(frame.snakes.len(), 2);
        assert_eq!(frame.snakes[0].id, "snake-1");
        assert_eq!(frame.snakes[1].id, "snake-2");
        assert_eq!(frame.snakes[1].health, 80);
    }

    #[test]
    fn test_game_to_frame_with_food() {
        let mut game = create_test_game();
        game.board.food = vec![Point::new(5, 5), Point::new(7, 7)];

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        assert_eq!(frame.food.len(), 2);
        assert_eq!(frame.food[0].x, 5);
        assert_eq!(frame.food[0].y, 5);
        assert_eq!(frame.food[1].x, 7);
        assert_eq!(frame.food[1].y, 7);
    }

    #[test]
    fn test_game_to_frame_with_hazards() {
        let mut game = create_test_game();
        game.board.hazards = vec![Point::new(0, 0), Point::new(10, 10)];

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        assert_eq!(frame.hazards.len(), 2);
        assert_eq!(frame.hazards[0].x, 0);
        assert_eq!(frame.hazards[0].y, 0);
    }

    /// Snail Mode keeps pending-trail bookkeeping as off-board points in
    /// `board.hazards`. Frames must only carry real on-board hazards --
    /// including stacked duplicates -- and never the bookkeeping points.
    #[test]
    fn test_game_to_frame_excludes_off_board_bookkeeping_hazards() {
        let mut game = create_test_game();
        game.board.hazards = vec![
            Point::new(4, 4),
            Point::new(4, 4),
            Point::new(4, 4),
            // Off-board pending tails (y + height) and other out-of-bounds.
            Point::new(4, 15),
            Point::new(4, 15),
            Point::new(0, 11),
            Point::new(-1, 5),
        ];

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        assert_eq!(
            frame.hazards.len(),
            3,
            "only the stacked on-board hazards belong in the frame"
        );
        for h in &frame.hazards {
            assert_eq!((h.x, h.y), (4, 4));
        }
    }

    #[test]
    fn test_game_to_frame_snake_body_coords() {
        let game = create_test_game();
        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        // Snake body should be converted to FrameCoords
        assert_eq!(frame.snakes[0].body.len(), 3);
        assert_eq!(frame.snakes[0].body[0].x, 5);
        assert_eq!(frame.snakes[0].body[0].y, 5);
    }

    #[test]
    fn test_game_to_frame_alive_snake_no_death() {
        let game = create_test_game();

        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        // An alive snake carries no Death at all: it is derived from the
        // snake's own (NotEliminated) state, not a parallel list.
        assert!(frame.snakes[0].death.is_none());
        assert_eq!(frame.snakes[0].eliminated_cause, "");
        assert_eq!(frame.snakes[0].eliminated_by, "");
    }

    #[test]
    fn test_frame_snake_serialization() {
        let game = create_test_game();
        let frame = game_to_frame(&game, &[], &std::collections::HashMap::new());

        let json = serde_json::to_string(&frame).unwrap();

        // Check PascalCase serialization
        assert!(json.contains("\"Turn\":"));
        assert!(json.contains("\"Snakes\":"));
        assert!(json.contains("\"Food\":"));
        assert!(json.contains("\"Hazards\":"));
        assert!(json.contains("\"ID\":"));
        assert!(json.contains("\"Name\":"));
        assert!(json.contains("\"Body\":"));
        assert!(json.contains("\"Health\":"));
    }

    #[test]
    fn test_frame_death_serialization() {
        let death = FrameDeath {
            cause: "wall-collision".to_string(),
            turn: 42,
            eliminated_by: "snake-2".to_string(),
        };

        let json = serde_json::to_string(&death).unwrap();

        assert!(json.contains("\"Cause\":\"wall-collision\""));
        assert!(json.contains("\"Turn\":42"));
        assert!(json.contains("\"EliminatedBy\":\"snake-2\""));
    }

    #[test]
    fn test_game_to_frame_latency_basic() {
        use crate::snake_client::MoveResult;

        let game = create_test_game();
        let move_results = vec![MoveResult {
            snake_id: "snake-1".to_string(),
            direction: rules::Direction::Up,
            latency_ms: Some(42),
            shout: None,
            outcome: engine_core::move_response::MoveOutcome::Ok { status_code: 200 },
        }];

        let frame = game_to_frame(&game, &move_results, &std::collections::HashMap::new());

        assert_eq!(frame.snakes[0].latency, "42");
    }

    #[test]
    fn test_game_to_frame_latency_timeout() {
        use crate::snake_client::MoveResult;

        let game = create_test_game();
        let move_results = vec![MoveResult {
            snake_id: "snake-1".to_string(),
            direction: rules::Direction::Up,
            latency_ms: None,
            shout: None,
            outcome: engine_core::move_response::MoveOutcome::TimedOut,
        }];

        let frame = game_to_frame(&game, &move_results, &std::collections::HashMap::new());

        // Engine parity: the timeout in ms plus the engine's error text,
        // never a "timeout" sentinel (the board viewer renders "{latency}ms").
        assert_eq!(frame.snakes[0].latency, "500");
        assert_eq!(frame.snakes[0].error, TIMEOUT_ERROR);
        assert_eq!(frame.snakes[0].status_code, 0);
    }

    #[test]
    fn test_game_to_frame_reports_status_and_bad_status_error() {
        use crate::snake_client::MoveResult;

        let game = create_test_game();
        let result = |outcome| MoveResult {
            snake_id: "snake-1".to_string(),
            direction: rules::Direction::Up,
            latency_ms: Some(0),
            shout: None,
            outcome,
        };

        let ok = game_to_frame(
            &game,
            &[result(engine_core::move_response::MoveOutcome::Ok {
                status_code: 200,
            })],
            &Default::default(),
        );
        assert_eq!(ok.snakes[0].status_code, 200);
        assert_eq!(ok.snakes[0].error, "");
        // Sub-millisecond replies report 1, like the engine.
        assert_eq!(ok.snakes[0].latency, "1");

        let bad = game_to_frame(
            &game,
            &[result(engine_core::move_response::MoveOutcome::HttpError {
                status_code: 502,
            })],
            &Default::default(),
        );
        assert_eq!(bad.snakes[0].status_code, 502);
        assert_eq!(bad.snakes[0].error, "Bad HTTP status code 502");
    }

    /// Frames serialize every field the legacy engine's public frames carry
    /// (sampled live from engine.battlesnake.com), plus arena's additive
    /// EliminatedCause/EliminatedBy.
    #[test]
    fn test_frame_schema_matches_legacy_engine() {
        let frame = game_to_frame(&create_test_game(), &[], &Default::default());
        let json = serde_json::to_value(&frame).unwrap();

        let mut top: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        top.sort();
        assert_eq!(
            top,
            [
                "Food",
                "GameState",
                "Hazards",
                "PointState",
                "Snakes",
                "Turn"
            ]
        );
        let mut snake: Vec<&str> = json["Snakes"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        snake.sort();
        assert_eq!(
            snake,
            [
                "APIVersion",
                "Author",
                "Body",
                "Color",
                "Death",
                "EliminatedBy",
                "EliminatedCause",
                "Error",
                "HeadType",
                "Health",
                "ID",
                "IsBot",
                "IsEnvironment",
                "Latency",
                "Name",
                "ProxyURL",
                "Shout",
                "Squad",
                "StatusCode",
                "TailType",
                "TimingMicros",
                "URL",
            ]
        );
    }

    /// Frames persisted before DEV-1502 are upgraded at serve time: engine
    /// fields filled in, the "timeout" sentinel rewritten to the engine's
    /// representation, private fields blanked. Already-normalized frames are
    /// left as they are.
    #[test]
    fn test_normalize_public_frame_upgrades_legacy_frames() {
        let mut frame = serde_json::json!({
            "Turn": 3,
            "GameState": null,
            "PointState": null,
            "Snakes": [
                {"ID": "a", "Latency": "timeout", "APIVersion": "1"},
                {"ID": "b", "Latency": "42", "APIVersion": "1", "StatusCode": 200},
                // Archived v1/v2 Play objects serialize typed Options as
                // null: present-but-null counts as missing and is filled.
                {"ID": "c", "StatusCode": null, "Error": null, "IsBot": null,
                 "IsEnvironment": null, "TimingMicros": null}
            ],
            "Food": [],
            "Hazards": []
        });

        normalize_public_frame(&mut frame, 500);
        let once = frame.clone();
        normalize_public_frame(&mut frame, 500);

        assert_eq!(frame, once, "normalization is idempotent");
        assert_eq!(frame["GameState"], serde_json::json!({}));
        assert_eq!(frame["PointState"], serde_json::json!([]));
        let a = &frame["Snakes"][0];
        assert_eq!(a["Latency"], "500");
        assert_eq!(a["Error"], TIMEOUT_ERROR);
        assert_eq!(a["StatusCode"], 0);
        assert_eq!(a["APIVersion"], "");
        assert_eq!(a["URL"], "");
        assert_eq!(a["IsBot"], false);
        let b = &frame["Snakes"][1];
        assert_eq!(b["Latency"], "42");
        assert_eq!(b["Error"], "");
        assert_eq!(b["StatusCode"], 200);
        assert_eq!(b["TimingMicros"], serde_json::json!({}));
        let c = &frame["Snakes"][2];
        assert_eq!(c["StatusCode"], 0);
        assert_eq!(c["Error"], "");
        assert_eq!(c["IsBot"], false);
        assert_eq!(c["IsEnvironment"], false);
        assert_eq!(c["TimingMicros"], serde_json::json!({}));

        // A DB-shaped frame (no nulls in the filled keys) is unchanged by
        // the null-tolerance: byte-identical before and after a second pass.
        let mut db_shaped = once.clone();
        normalize_public_frame(&mut db_shaped, 500);
        assert_eq!(db_shaped, once);
    }

    /// Archived v1/v2 objects carry explicit nulls in every proto3-omittable
    /// engine string field; the fill makes them `""` like the engine's
    /// jsonpb `EmitDefaults` output, including inside `Death`. A null Death
    /// (alive snake) stays null, and present values are never rewritten.
    #[test]
    fn test_normalize_public_frame_fills_null_strings() {
        let mut frame = serde_json::json!({
            "Turn": 5,
            "Snakes": [
                {
                    "ID": "a",
                    "Shout": null, "Squad": null, "Author": null, "Color": null,
                    "HeadType": null, "TailType": null, "Latency": null,
                    "Death": {"Cause": null, "Turn": 5, "EliminatedBy": null}
                },
                {"ID": "b", "Shout": null, "Squad": null, "Latency": null, "Death": null},
                {"ID": "c", "Latency": "0", "Shout": "hi", "Color": "#ff0000"}
            ]
        });

        normalize_public_frame(&mut frame, 500);
        let once = frame.clone();
        normalize_public_frame(&mut frame, 500);
        assert_eq!(frame, once, "normalization is idempotent");

        let a = &frame["Snakes"][0];
        for key in [
            "Shout", "Squad", "Author", "Color", "HeadType", "TailType", "Latency",
        ] {
            assert_eq!(a[key], "", "{key} null → \"\"");
        }
        assert_eq!(a["Death"]["Cause"], "", "Death.Cause null → \"\"");
        assert_eq!(
            a["Death"]["EliminatedBy"], "",
            "Death.EliminatedBy null → \"\""
        );
        assert_eq!(a["Death"]["Turn"], 5, "non-string Death fields untouched");

        let b = &frame["Snakes"][1];
        assert_eq!(b["Shout"], "");
        assert_eq!(b["Squad"], "");
        assert_eq!(b["Latency"], "");
        assert!(b["Death"].is_null(), "null Death (alive snake) stays null");

        let c = &frame["Snakes"][2];
        assert_eq!(c["Latency"], "0", "present Latency never rewritten");
        assert_eq!(c["Shout"], "hi", "present Shout never rewritten");
        assert_eq!(c["Color"], "#ff0000", "present Color never rewritten");
    }

    #[test]
    fn test_game_to_frame_shout_from_move_result() {
        use crate::snake_client::MoveResult;

        let game = create_test_game();
        let move_results = vec![MoveResult {
            snake_id: "snake-1".to_string(),
            direction: rules::Direction::Up,
            latency_ms: Some(100),
            shout: Some("Hello from move!".to_string()),
            outcome: engine_core::move_response::MoveOutcome::Ok { status_code: 200 },
        }];

        let frame = game_to_frame(&game, &move_results, &std::collections::HashMap::new());

        // Shout from move result should be used
        assert_eq!(frame.snakes[0].shout, "Hello from move!");
    }

    #[test]
    fn test_game_to_frame_no_matching_latency_result() {
        use crate::snake_client::MoveResult;

        let game = create_test_game();
        // Move result for a different snake
        let move_results = vec![MoveResult {
            snake_id: "other-snake".to_string(),
            direction: rules::Direction::Down,
            latency_ms: Some(50),
            shout: None,
            outcome: engine_core::move_response::MoveOutcome::Ok { status_code: 200 },
        }];

        let frame = game_to_frame(&game, &move_results, &std::collections::HashMap::new());

        // Should default to "0" when no matching result
        assert_eq!(frame.snakes[0].latency, "0");
    }

    fn create_test_game() -> EngineGame {
        let snake = Snake {
            id: "snake-1".to_string(),
            body: vec![Point::new(5, 5), Point::new(5, 4), Point::new(5, 3)],
            health: 100,
            eliminated_cause: EliminationCause::NotEliminated,
            eliminated_by: String::new(),
            eliminated_on_turn: 0,
        };

        let mut snake_names = std::collections::HashMap::new();
        snake_names.insert("snake-1".to_string(), "Test Snake".to_string());

        EngineGame {
            board: BoardState {
                turn: 0,
                width: 11,
                height: 11,
                food: vec![],
                snakes: vec![snake],
                hazards: vec![],
            },
            meta: GameMeta {
                game_id: "test-game".to_string(),
                mode: engine_core::GameMode::Standard,
                game_over_rule: engine_core::GameMode::Standard.default_game_over_rule(),
                timeout: 500,
                settings: StandardSettings::default(),
                royale: None,
                source: crate::engine::GameSource::Custom,
            },
            snake_names,
        }
    }

    // === Snake customization tests ===

    #[test]
    fn test_game_to_frame_uses_customizations() {
        use std::collections::HashMap;
        let game = create_test_game();
        let mut custom = HashMap::new();
        custom.insert(
            "snake-1".to_string(),
            SnakeCustomizations {
                color: "#ff0000".to_string(),
                head: "bendr".to_string(),
                tail: "fat-rattle".to_string(),
                author: "byte-owner".to_string(),
            },
        );
        let frame = game_to_frame(&game, &[], &custom);
        assert_eq!(frame.snakes[0].color, "#ff0000", "should use custom color");
        assert_eq!(frame.snakes[0].head_type, "bendr", "should use custom head");
        assert_eq!(
            frame.snakes[0].tail_type, "fat-rattle",
            "should use custom tail"
        );
    }

    #[test]
    fn test_game_to_frame_falls_back_when_no_customizations() {
        use std::collections::HashMap;
        let game = create_test_game();
        let frame = game_to_frame(&game, &[], &HashMap::new());
        assert!(
            !frame.snakes[0].color.is_empty(),
            "fallback color should not be empty"
        );
        assert!(
            frame.snakes[0].color.starts_with('#'),
            "fallback color should be a hex color"
        );
        assert_eq!(
            frame.snakes[0].head_type, "default",
            "fallback head should be 'default'"
        );
        assert_eq!(
            frame.snakes[0].tail_type, "default",
            "fallback tail should be 'default'"
        );
    }

    #[test]
    fn test_game_to_frame_empty_customization_fields_use_defaults() {
        use std::collections::HashMap;
        let game = create_test_game();
        let mut custom = HashMap::new();
        custom.insert(
            "snake-1".to_string(),
            SnakeCustomizations {
                color: "".to_string(),
                head: "".to_string(),
                tail: "".to_string(),
                author: "byte-owner".to_string(),
            },
        );
        let frame = game_to_frame(&game, &[], &custom);
        assert!(
            !frame.snakes[0].color.is_empty(),
            "empty color should fall back to generated color"
        );
        assert!(
            frame.snakes[0].color.starts_with('#'),
            "fallback color should be a hex color"
        );
        assert_eq!(
            frame.snakes[0].head_type, "default",
            "empty head should fall back to 'default'"
        );
        assert_eq!(
            frame.snakes[0].tail_type, "default",
            "empty tail should fall back to 'default'"
        );
    }

    #[test]
    fn test_game_to_frame_partial_customization() {
        use std::collections::HashMap;
        let game = create_test_game();
        let mut custom = HashMap::new();
        custom.insert(
            "snake-1".to_string(),
            SnakeCustomizations {
                color: "#00ff00".to_string(),
                head: "".to_string(),
                tail: "curled".to_string(),
                author: "byte-owner".to_string(),
            },
        );
        let frame = game_to_frame(&game, &[], &custom);
        assert_eq!(
            frame.snakes[0].color, "#00ff00",
            "non-empty color should be used"
        );
        assert_eq!(
            frame.snakes[0].head_type, "default",
            "empty head should fall back to 'default'"
        );
        assert_eq!(
            frame.snakes[0].tail_type, "curled",
            "non-empty tail should be used"
        );
    }

    #[test]
    fn test_game_to_frame_customizations_dont_affect_other_fields() {
        use std::collections::HashMap;
        let game = create_test_game();
        let mut custom = HashMap::new();
        custom.insert(
            "snake-1".to_string(),
            SnakeCustomizations {
                color: "#ff0000".to_string(),
                head: "bendr".to_string(),
                tail: "fat-rattle".to_string(),
                author: "byte-owner".to_string(),
            },
        );
        let frame = game_to_frame(&game, &[], &custom);
        assert_eq!(frame.snakes[0].id, "snake-1", "id should be preserved");
        assert_eq!(
            frame.snakes[0].name, "Test Snake",
            "name should be preserved"
        );
        assert_eq!(frame.snakes[0].health, 100, "health should be preserved");
        assert_eq!(
            frame.snakes[0].body.len(),
            3,
            "body length should be preserved"
        );
    }
}
