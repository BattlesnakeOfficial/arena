//! Unit tests for `play`: flag surface, validation, wire pairs, request
//! bodies (golden vs Go fixtures), determinism, turn limit, and
//! winner/draw lines.

use std::collections::HashMap;

use color_eyre::eyre::eyre;
use rules::{EliminationCause, Point, RoyaleSettings, StandardSettings};

use engine_core::wire::{self, SnakeContext, SnakeCustomizations};
use engine_core::{EngineGame, GameMeta, GameMode, GameSource};

use super::mode::ResolvedGame;
use super::{
    PlayArgs, PlayConfig, display_fields, request_body, run_game, run_game_on_map, validate,
};

/// Shared by this module's tests and `board_server`'s (sibling module
/// under `play`): the exhaustive `PlayArgs` literal.
pub(super) fn base_args() -> PlayArgs {
    PlayArgs {
        width: 11,
        height: 11,
        names: vec!["A".into()],
        urls: vec!["http://127.0.0.1:1".into()],
        timeout: 500,
        sequential: false,
        gametype: "standard".into(),
        map: None,
        view_map: false,
        color: false,
        seed: Some(42),
        delay_ms: 0,
        duration_ms: 0,
        output: None,
        food_spawn_chance: 15,
        minimum_food: 1,
        hazard_damage_per_turn: 14,
        shrink_every_n_turns: 25,
        max_turns: None,
        browser: false,
        board_url: "https://board.battlesnake.com".into(),
    }
}

// ---------------------------------------------------------------------------
// Flag surface (the guard against clap kebab-case drift)
// ---------------------------------------------------------------------------

#[derive(clap::Parser)]
struct PlayOnly {
    #[command(flatten)]
    args: PlayArgs,
}

fn parse_flags(argv: &[&str]) -> color_eyre::Result<PlayArgs> {
    use clap::Parser as _;
    let mut full = vec!["play"];
    full.extend_from_slice(argv);
    PlayOnly::try_parse_from(&full)
        .map(|p| p.args)
        .map_err(|e| eyre!("{e}"))
}

#[test]
fn every_flag_parses_with_its_exact_name_and_defaults() {
    let args = parse_flags(&[
        "-W",
        "7",
        "-H",
        "7",
        "--name",
        "N1",
        "--name",
        "N2",
        "--url",
        "http://a",
        "--url",
        "http://b",
        "--timeout",
        "500",
        "--sequential",
        "--gametype",
        "royale",
        "--map",
        "royale",
        "--viewmap",
        "--color",
        "--seed",
        "7",
        "--delay",
        "1",
        "--duration",
        "2",
        "--output",
        "/tmp/out.jsonl",
        "--foodSpawnChance",
        "10",
        "--minimumFood",
        "3",
        "--hazardDamagePerTurn",
        "12",
        "--shrinkEveryNTurns",
        "5",
        "--max-turns",
        "9",
        "--browser",
        "--board-url",
        "https://example.test/board",
    ])
    .expect("every flag parses with its exact long name");
    assert_eq!((args.width, args.height), (7, 7));
    assert_eq!(args.names, ["N1", "N2"]);
    assert_eq!(args.urls, ["http://a", "http://b"]);
    assert!(args.sequential);
    assert_eq!(args.gametype, "royale");
    assert_eq!(args.map.as_deref(), Some("royale"));
    assert!(args.view_map);
    assert!(args.color);
    assert_eq!(args.seed, Some(7));
    assert_eq!(args.delay_ms, 1);
    assert_eq!(args.duration_ms, 2);
    assert_eq!(args.output, Some("/tmp/out.jsonl".into()));
    assert_eq!(
        (
            args.food_spawn_chance,
            args.minimum_food,
            args.hazard_damage_per_turn,
            args.shrink_every_n_turns
        ),
        (10, 3, 12, 5)
    );
    assert_eq!(args.max_turns, Some(9));
    assert!(args.browser);
    assert_eq!(args.board_url, "https://example.test/board");

    // Defaults match Go's.
    let defaults = parse_flags(&["-u", "http://a"]).expect("parses");
    assert_eq!((defaults.width, defaults.height), (11, 11));
    assert_eq!(defaults.timeout, 500);
    assert_eq!(defaults.gametype, "standard");
    assert_eq!(defaults.map, None);
    assert_eq!(
        (
            defaults.food_spawn_chance,
            defaults.minimum_food,
            defaults.hazard_damage_per_turn,
            defaults.shrink_every_n_turns
        ),
        (15, 1, 14, 25)
    );
    assert_eq!(defaults.delay_ms, 0);
    assert_eq!(defaults.duration_ms, 0);
    assert_eq!(defaults.seed, None);
    assert_eq!(defaults.max_turns, None);
    assert!(!defaults.browser, "--browser defaults off");
    assert_eq!(defaults.board_url, "https://board.battlesnake.com");
}

/// Any flag clap would kebab-case (`--view-map`, `--view-map`, `--delay-ms`,
/// `--food-spawn-chance`, …) must NOT parse — the Go long names are
/// byte-for-byte.
#[test]
fn kebab_case_drift_does_not_parse() {
    for bad in [
        vec!["--view-map"].as_slice(),
        vec!["--delay-ms", "1"].as_slice(),
        vec!["--duration-ms", "1"].as_slice(),
        vec!["--food-spawn-chance", "1"].as_slice(),
        vec!["--minimum-food", "1"].as_slice(),
        vec!["--hazard-damage-per-turn", "1"].as_slice(),
        vec!["--shrink-every-n-turns", "1"].as_slice(),
        vec!["--game-type", "solo"].as_slice(),
    ] {
        let mut argv = vec!["-u", "http://a"];
        argv.extend_from_slice(bad);
        assert!(
            parse_flags(&argv).is_err(),
            "{bad:?} must not parse (Go long names are byte-for-byte)"
        );
    }
}

#[test]
fn short_flags_parse() {
    let args = parse_flags(&[
        "-W", "11", "-H", "11", "-n", "N", "-u", "http://a", "-t", "500", "-g", "solo", "-m",
        "standard", "-v", "-c", "-r", "5", "-d", "0", "-D", "0",
    ])
    .expect("short flags parse");
    assert_eq!(args.names, ["N"]);
    assert!(args.view_map);
    assert!(args.color);
    assert_eq!(args.seed, Some(5));
}

/// Go's -r accepts negatives (int64 flag); clap needs the opt-in.
#[test]
fn negative_seed_parses() {
    let args = parse_flags(&["-u", "http://a", "-r", "-5"]).expect("negative seed parses");
    assert_eq!(args.seed, Some(-5));
}

#[test]
fn negative_max_turns_parses() {
    let args =
        parse_flags(&["-u", "http://a", "--max-turns", "-5"]).expect("negative max-turns parses");
    assert_eq!(args.max_turns, Some(-5));
}

/// Go's int flags (pflag) accept negatives in both the space and `=`
/// forms; clap needs the opt-in. `--hazardDamagePerTurn -10` is how
/// healing_pools heals (DEV-2795) — both forms must parse to `-10`.
#[test]
fn negative_hazard_damage_parses_in_space_and_equals_forms() {
    let args = parse_flags(&["-u", "http://a", "--hazardDamagePerTurn", "-10"])
        .expect("space-form negative hazard damage parses");
    assert_eq!(args.hazard_damage_per_turn, -10);
    let args = parse_flags(&["-u", "http://a", "--hazardDamagePerTurn=-10"])
        .expect("equals-form negative hazard damage parses");
    assert_eq!(args.hazard_damage_per_turn, -10);
}

/// Same opt-in for `--shrinkEveryNTurns`: a negative means "pools never
/// disappear" for healing_pools, and parses in both forms.
#[test]
fn negative_shrink_every_n_turns_parses() {
    let args = parse_flags(&["-u", "http://a", "--shrinkEveryNTurns", "-3"])
        .expect("space-form negative shrink parses");
    assert_eq!(args.shrink_every_n_turns, -3);
    let args = parse_flags(&["-u", "http://a", "--shrinkEveryNTurns=-3"])
        .expect("equals-form negative shrink parses");
    assert_eq!(args.shrink_every_n_turns, -3);
}

#[test]
fn timeout_zero_normalizes_to_500() {
    let args = parse_flags(&["-u", "http://a", "-t", "0"]).expect("parses");
    let cfg = validate(&args, false).expect("valid");
    assert_eq!(cfg.timeout_ms, 500);
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

#[test]
fn negative_timeout_is_rejected() {
    let args = PlayArgs {
        timeout: -5,
        ..base_args()
    };
    let err = validate(&args, false).unwrap_err().to_string();
    assert_eq!(err, "timeout must not be negative");
}

/// The default seed resolves to a value (nanosecond clock; effectively never
/// zero, and zero would still be a usable seed — this pins that resolution
/// never panics).
#[test]
fn default_seed_resolves() {
    let mut args = base_args();
    args.seed = None;
    let cfg = validate(&args, false).expect("valid");
    let _ = cfg.seed;
}

#[test]
fn max_turns_below_one_is_rejected() {
    for bad in [0, -3] {
        let args = PlayArgs {
            max_turns: Some(bad),
            ..base_args()
        };
        let err = validate(&args, false).unwrap_err().to_string();
        assert_eq!(err, format!("--max-turns must be at least 1 (got {bad})"));
    }
}

#[test]
fn max_turns_defaults_to_none_and_passes_through() {
    let cfg = validate(&base_args(), false).expect("valid");
    assert_eq!(cfg.max_turns, None);
    let args = PlayArgs {
        max_turns: Some(7),
        ..base_args()
    };
    let cfg = validate(&args, false).expect("valid");
    assert_eq!(cfg.max_turns, Some(7));
}

#[test]
fn royale_with_zero_shrink_is_rejected_up_front() {
    let args = PlayArgs {
        gametype: "royale".into(),
        shrink_every_n_turns: 0,
        ..base_args()
    };
    let err = validate(&args, false).unwrap_err().to_string();
    assert!(err.contains("shrinkEveryNTurns"), "{err}");
    // Non-royale modes accept 0 (the value only feeds the wire block).
    let args = PlayArgs {
        gametype: "standard".into(),
        shrink_every_n_turns: 0,
        ..base_args()
    };
    assert!(validate(&args, false).is_ok());
}

/// A negative `--shrinkEveryNTurns` passes `validate` for a map game
/// (healing_pools: pools never disappear) and reaches
/// `PlayConfig.royale_shrink` verbatim — while Royale keeps its own
/// `< 1` refusal with the exact text (both sides of the guard).
#[test]
fn negative_shrink_passes_through_for_map_games_but_not_royale() {
    let args = PlayArgs {
        map: Some("healing_pools".into()),
        shrink_every_n_turns: -1,
        ..base_args()
    };
    let cfg = validate(&args, false).expect("map game accepts a negative shrink");
    assert_eq!(cfg.royale_shrink, -1);

    let args = PlayArgs {
        gametype: "royale".into(),
        shrink_every_n_turns: -1,
        ..base_args()
    };
    let err = validate(&args, false).unwrap_err().to_string();
    assert_eq!(
        err,
        "shrinkEveryNTurns must be at least 1 in royale games (got -1)"
    );
}

/// `--shrinkEveryNTurns 0` is legal for a sinkholes standard game (the
/// `< 1` guard is royale-only) and reaches `royale_shrink` verbatim —
/// cadence 10, Go's default when the setting is `<= 0`. The paired
/// royale refusal stays `royale_with_zero_shrink_is_rejected_up_front`.
/// `-m sinkholes --shrinkEveryNTurns -1` parses in the space form and
/// passes through the same way (cadence 10 as well).
#[test]
fn sinkholes_zero_shrink_is_accepted_for_standard() {
    let args = PlayArgs {
        map: Some("sinkholes".into()),
        shrink_every_n_turns: 0,
        ..base_args()
    };
    let cfg = validate(&args, false).expect("standard accepts a zero shrink");
    assert_eq!(cfg.royale_shrink, 0);

    // The space form of a negative parses (Go's pflag accepts negatives;
    // clap needs the opt-in DEV-2795 added) and passes through verbatim.
    let args = parse_flags(&[
        "-u",
        "http://a",
        "-m",
        "sinkholes",
        "--shrinkEveryNTurns",
        "-1",
    ])
    .expect("space-form negative shrink with a map parses");
    assert_eq!(args.shrink_every_n_turns, -1);
    let cfg = validate(&args, false).expect("map game accepts a negative shrink");
    assert_eq!(cfg.royale_shrink, -1);

    // The other side of the guard: royale refuses the same value.
    let args = PlayArgs {
        gametype: "royale".into(),
        shrink_every_n_turns: 0,
        ..base_args()
    };
    let err = validate(&args, false).unwrap_err().to_string();
    assert!(err.contains("shrinkEveryNTurns"), "{err}");
}

/// DEV-2789 + DEV-2796: any board size passes validation — sinkholes on
/// 8x8 and 19x11 (sizes Go runs but its metadata doesn't list). Go never
/// calls `Meta().Validate` for sinkholes, so no "Board Sizes" refusal
/// can exist; the metadata's own `validate` DOES refuse those sizes,
/// which is exactly the both-sides proof (metadata says no, the CLI
/// runs, as in Go).
#[test]
fn sinkholes_runs_on_unlisted_sizes() {
    let map = rules::maps::get_map("sinkholes").unwrap();
    for (w, h) in [(8, 8), (19, 11)] {
        // The metadata refuses these sizes (Fixed 7/11/19) — proving the
        // metadata side of the pair.
        assert!(
            map.meta().validate(w, h, 1).is_err(),
            "the sinkholes metadata must refuse {w}x{h} (the paired refusal)"
        );

        let args = PlayArgs {
            map: Some("sinkholes".into()),
            width: w,
            height: h,
            ..base_args()
        };
        let cfg = validate(&args, false)
            .unwrap_or_else(|e| panic!("{w}x{h}: Go runs sinkholes here — {e}"));
        assert_eq!(cfg.resolved.map, Some("sinkholes"), "{w}x{h}");
    }
}

/// DEV-2789: any board size passes validation — tiny, big, non-square.
/// The size allow-list is gone; placement is the engine's call.
#[test]
fn any_board_size_passes_validation() {
    for (w, h, names) in [
        (3, 3, vec!["A", "B"]),
        (19, 11, vec!["A", "B"]),
        (25, 25, vec!["A", "B"]),
        (1, 1, vec!["A"]),
    ] {
        let args = PlayArgs {
            width: w,
            height: h,
            names: names.iter().map(|s| s.to_string()).collect(),
            urls: names.iter().map(|_| "http://127.0.0.1:1".into()).collect(),
            ..base_args()
        };
        // 1x1 passes VALIDATION too (one snake, count limits fine) — it
        // fails later at game creation with NoRoomForSnake, not here.
        let cfg = validate(&args, false).unwrap_or_else(|e| panic!("{w}x{h}: {e}"));
        assert_eq!(cfg.width, w);
        assert_eq!(cfg.height, h);
    }
}

/// 12 snakes on a non-square 19x11 pass validation (random placement);
/// 9 snakes on 3x3 (square, under 7 wide) exit with Go's exact error.
#[test]
fn snake_counts_on_new_sizes_follow_go_limits() {
    let args = PlayArgs {
        width: 19,
        height: 11,
        urls: vec!["http://127.0.0.1:1".into(); 12],
        names: vec!["A".into(); 12],
        ..base_args()
    };
    assert!(validate(&args, false).is_ok());

    let args = PlayArgs {
        width: 3,
        height: 3,
        urls: vec!["http://127.0.0.1:1".into(); 9],
        names: vec!["A".into(); 9],
        ..base_args()
    };
    let err = validate(&args, false).unwrap_err().to_string();
    assert_eq!(err, "too many snakes for fixed start positions");
}

/// DEV-2797: maps that own their refusals (the rivers maps) skip the
/// CLI's snake-count pre-flight — 17 URLs at the map's own size is `Ok`
/// at validation (the map's own `Meta().Validate` refusal fires later,
/// at game creation, with Go's text), while `-m standard` with the same
/// 17 URLs still fails validation (the control: every other map keeps
/// the pre-flight). Pinned through the real `validate` call path — a
/// test that only called `owns_player_and_size_refusals()` on the map
/// would not.
#[test]
fn rivers_maps_skip_the_snake_count_pre_flight() {
    let args = PlayArgs {
        width: 25,
        height: 25,
        map: Some("hz_rivers_bridges_xl".into()),
        urls: vec!["http://127.0.0.1:1".into(); 17],
        names: vec!["A".into(); 17],
        ..base_args()
    };
    let cfg =
        validate(&args, false).expect("the map's own refusal fires at game creation, not here");
    assert_eq!(cfg.resolved.map, Some("hz_rivers_bridges_xl"));

    // Control: every other map keeps the pre-flight (both sides of the
    // skip's guard).
    let args = PlayArgs {
        urls: vec!["http://127.0.0.1:1".into(); 17],
        names: vec!["A".into(); 17],
        ..base_args()
    };
    let err = validate(&args, false).unwrap_err().to_string();
    assert_eq!(err, "too many snakes for fixed start positions");
}

/// The islands maps skip the snake-count pre-flight like the rivers
/// maps (DEV-2798): 5 snakes on the medium map (its cap is 4) pass
/// `validate` — the refusal is the map's own `Meta().Validate`, at
/// game creation — while 17 on any map without the flag keeps the
/// pre-flight's `ErrorTooManySnakes` text (both sides of the guard).
#[test]
fn islands_maps_skip_the_snake_count_pre_flight() {
    let args = PlayArgs {
        width: 11,
        height: 11,
        map: Some("hz_islands_bridges".into()),
        urls: vec!["http://127.0.0.1:1".into(); 5],
        names: vec!["A".into(); 5],
        ..base_args()
    };
    let cfg =
        validate(&args, false).expect("the map's own refusal fires at game creation, not here");
    assert_eq!(cfg.resolved.map, Some("hz_islands_bridges"));

    // Control: every other map keeps the pre-flight.
    let args = PlayArgs {
        urls: vec!["http://127.0.0.1:1".into(); 17],
        names: vec!["A".into(); 17],
        ..base_args()
    };
    let err = validate(&args, false).unwrap_err().to_string();
    assert_eq!(err, "too many snakes for fixed start positions");
}

// ---------------------------------------------------------------------------
// Golden request bodies vs Go's fixtures (rebuilt as engine state)
// ---------------------------------------------------------------------------

/// The hand-built board from Go's `TestGetIndividualBoardStateForSnake` /
/// `TestSettingsRequestSerialization`: 11x11, turn 0, snakes one/two with
/// single-segment bodies and health 0 (Go's NewBoardState leaves it 0).
fn go_fixture_game(settings: StandardSettings, royale: RoyaleSettings) -> EngineGame {
    let snake = |id: &str, x: i32| rules::Snake {
        id: id.to_string(),
        body: vec![Point::new(x, 3)],
        health: 0,
        eliminated_cause: EliminationCause::NotEliminated,
        eliminated_by: String::new(),
        eliminated_on_turn: 0,
    };
    EngineGame {
        board: rules::BoardState {
            turn: 0,
            width: 11,
            height: 11,
            food: vec![],
            snakes: vec![snake("one", 3), snake("two", 4)],
            hazards: vec![],
        },
        meta: GameMeta {
            game_id: "GAME_ID".into(),
            mode: GameMode::Standard,
            game_over_rule: GameMode::Standard.default_game_over_rule(),
            timeout: 500,
            settings,
            royale: Some(royale),
            source: GameSource::Custom,
        },
        snake_names: [("one".into(), "ONE".into()), ("two".into(), "TWO".into())].into(),
    }
}

fn go_fixture_customizations() -> HashMap<String, SnakeCustomizations> {
    [
        (
            "one".to_string(),
            SnakeCustomizations {
                color: "#123456".into(),
                head: "safe".into(),
                tail: "curled".into(),
                author: String::new(),
            },
        ),
        (
            "two".to_string(),
            SnakeCustomizations {
                color: "#654321".into(),
                head: "silly".into(),
                tail: "bolt".into(),
                author: String::new(),
            },
        ),
    ]
    .into()
}

fn fixture_json(name: &str) -> serde_json::Value {
    let path = format!(
        "{}/tests/play/testdata/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}")))
        .unwrap()
}

/// Compare against a Go fixture with exactly one normalization: `game.source`
/// (`""` in the fixtures, `"custom"` from this CLI).
fn assert_matches_go_fixture(actual: serde_json::Value, fixture_name: &str) {
    let mut expected = fixture_json(fixture_name);
    if let Some(source) = expected.get_mut("game").and_then(|g| g.get_mut("source")) {
        *source = serde_json::json!("custom");
    } else if let Some(source) = expected.get_mut("source") {
        *source = serde_json::json!("custom");
    }
    assert_eq!(actual, expected, "{fixture_name}");
}

#[test]
fn snake_request_body_matches_go_fixture() {
    let game = go_fixture_game(
        StandardSettings {
            food_spawn_chance: 15,
            minimum_food: 1,
            hazard_damage_per_turn: 14,
        },
        RoyaleSettings {
            shrink_every_n_turns: 25,
            seed: 0,
        },
    );
    let resolved = ResolvedGame {
        mode: GameMode::Standard,
        wire_ruleset: "standard".into(),
        wire_map: "standard".into(),
        map: None,
    };
    let body = request_body(
        &game,
        "one",
        &HashMap::new(),
        &go_fixture_customizations(),
        &resolved,
    );
    assert_matches_go_fixture(
        serde_json::to_value(&body).unwrap(),
        "snake_request_body.json",
    );
}

/// Go's settings variants (flags 11/7/19/17). The fixtures all carry
/// map "standard" (Go's default map) — including royale and constrictor —
/// pairs our validation table would never produce, which is why
/// `request_body` is pair-parameterized rather than mode-driven.
#[test]
fn snake_request_body_settings_variants_match_go_fixtures() {
    let settings = StandardSettings {
        food_spawn_chance: 11,
        minimum_food: 7,
        hazard_damage_per_turn: 19,
    };
    let royale = RoyaleSettings {
        shrink_every_n_turns: 17,
        seed: 0,
    };
    for (gametype, fixture) in [
        ("standard", "snake_request_body_standard.json"),
        ("solo", "snake_request_body_solo.json"),
        ("royale", "snake_request_body_royale.json"),
        ("constrictor", "snake_request_body_constrictor.json"),
        ("wrapped", "snake_request_body_wrapped.json"),
    ] {
        let game = go_fixture_game(settings.clone(), royale.clone());
        let resolved = ResolvedGame {
            mode: GameMode::Standard, // unused by request_body; the wire pair rules
            wire_ruleset: gametype.into(),
            wire_map: "standard".into(),
            map: None,
        };
        let body = request_body(
            &game,
            "one",
            &HashMap::new(),
            &go_fixture_customizations(),
            &resolved,
        );
        assert_matches_go_fixture(serde_json::to_value(&body).unwrap(), fixture);
    }
}

/// The jsonl_* set from Go's TestOutputFile: stub ruleset settings 1/2/3/4,
/// snk_0 "example snake" stacked at (1,5), food (0,4) and (5,5).
fn output_file_game() -> EngineGame {
    let snake = rules::Snake {
        id: "snk_0".to_string(),
        body: vec![Point::new(1, 5); 3],
        health: 100,
        eliminated_cause: EliminationCause::NotEliminated,
        eliminated_by: String::new(),
        eliminated_on_turn: 0,
    };
    EngineGame {
        board: rules::BoardState {
            turn: 0,
            width: 11,
            height: 11,
            food: vec![Point::new(0, 4), Point::new(5, 5)],
            snakes: vec![snake],
            hazards: vec![],
        },
        meta: GameMeta {
            game_id: "GAME_ID".into(),
            mode: GameMode::Standard,
            game_over_rule: GameMode::Standard.default_game_over_rule(),
            timeout: 500,
            settings: StandardSettings {
                food_spawn_chance: 1,
                minimum_food: 2,
                hazard_damage_per_turn: 3,
            },
            royale: Some(RoyaleSettings {
                shrink_every_n_turns: 4,
                seed: 0,
            }),
            source: GameSource::Custom,
        },
        snake_names: [("snk_0".into(), "example snake".into())].into(),
    }
}

fn output_file_customizations() -> HashMap<String, SnakeCustomizations> {
    [(
        "snk_0".to_string(),
        SnakeCustomizations {
            color: "#123456".into(),
            head: "safe".into(),
            tail: "curled".into(),
            author: String::new(),
        },
    )]
    .into()
}

#[test]
fn jsonl_game_line_matches_go_fixture() {
    let game = output_file_game();
    let resolved = ResolvedGame {
        mode: GameMode::Standard,
        wire_ruleset: "standard".into(),
        wire_map: "standard".into(),
        map: None,
    };
    let body = request_body(
        &game,
        "snk_0",
        &HashMap::new(),
        &output_file_customizations(),
        &resolved,
    );
    assert_matches_go_fixture(serde_json::to_value(&body.game).unwrap(), "jsonl_game.json");
}

#[test]
fn jsonl_turn_frames_match_go_fixtures() {
    let game = output_file_game();
    let resolved = ResolvedGame {
        mode: GameMode::Standard,
        wire_ruleset: "standard".into(),
        wire_map: "standard".into(),
        map: None,
    };
    // Turn 0: no measurement -> latency "0".
    let turn0 = request_body(
        &game,
        "snk_0",
        &HashMap::new(),
        &output_file_customizations(),
        &resolved,
    );
    assert_matches_go_fixture(serde_json::to_value(&turn0).unwrap(), "jsonl_turn_0.json");

    // Turn 1: latency 42ms measured.
    let mut game1 = output_file_game();
    game1.board.turn = 1;
    let contexts: HashMap<String, SnakeContext> = [(
        "snk_0".to_string(),
        SnakeContext {
            latency_ms: Some(42),
            shout: None,
        },
    )]
    .into();
    let turn1 = request_body(
        &game1,
        "snk_0",
        &contexts,
        &output_file_customizations(),
        &resolved,
    );
    assert_matches_go_fixture(serde_json::to_value(&turn1).unwrap(), "jsonl_turn_1.json");
}

// ---------------------------------------------------------------------------
// Mock snake + run_game behavior
// ---------------------------------------------------------------------------

mod run_game_tests {
    use super::*;
    use crate::play::http::SnakeHttpClient;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const METADATA: &str = r##"{"apiversion":"1","color":"#888800","head":"safe","tail":"bolt"}"##;
    /// 2x2 square walk keyed off the request's turn (Up,Right,Down,Left).
    const CYCLE: [&str; 4] = ["up", "right", "down", "left"];
    /// Sixteen distinct snake names for the full-quadrant games (the
    /// 16-player islands lg ceiling).
    const BOXED_NAMES: [&str; 16] = [
        "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
    ];

    async fn square_walk_server() -> MockServer {
        let server = MockServer::start().await;
        mount_common(&server, None).await;
        for turn in 0..40 {
            let move_json = json!({"move": CYCLE[turn % 4]});
            Mock::given(method("POST"))
                .and(path("/move"))
                .and(body_partial_json(json!({"turn": turn})))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(serde_json::to_string(&move_json).unwrap()),
                )
                .mount(&server)
                .await;
        }
        server
    }

    async fn always_up_server() -> MockServer {
        let server = MockServer::start().await;
        mount_common(&server, Some(json!({"move": "up"}))).await;
        server
    }

    async fn mount_common(server: &MockServer, move_response: Option<serde_json::Value>) {
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(METADATA))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/start"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/end"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(server)
            .await;
        if let Some(response) = move_response {
            Mock::given(method("POST"))
                .and(path("/move"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(serde_json::to_string(&response).unwrap()),
                )
                .mount(server)
                .await;
        }
    }

    fn config_for_mode(
        mode_args: (&str, Option<&str>),
        urls: &[String],
        names: &[&str],
    ) -> PlayConfig {
        let args = PlayArgs {
            urls: urls.to_vec(),
            names: names.iter().map(|s| s.to_string()).collect(),
            gametype: mode_args.0.into(),
            map: mode_args.1.map(String::from),
            seed: Some(42),
            ..base_args()
        };
        let mut cfg = validate(&args, false).expect("valid config");
        cfg.output_path = Some("out.jsonl".into());
        cfg
    }

    /// Parse a `play` JSONL output's per-turn board frames: skip line 1
    /// (the game line — a bare `NestedGame` with no `you`), then keep the
    /// lines that have a `board` field (the trailing result line has
    /// none) — the same parse shape as `royale_alone_has_hazards`.
    fn parse_play_frames(out: &[u8]) -> Vec<serde_json::Value> {
        String::from_utf8(out.to_vec())
            .unwrap()
            .lines()
            .skip(1)
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v.get("board").is_some())
            .collect()
    }

    /// The matrix test's first-frame assertions: the exported turn-0
    /// frame must announce the game type as its ruleset name and the
    /// map id as its map (the wire pair `resolve_mode` chose).
    fn assert_first_frame_announces(out: &[u8], gametype: &str, id: &str) {
        let frames = parse_play_frames(out);
        let first = frames
            .first()
            .unwrap_or_else(|| panic!("{gametype} + {id}: no exported frames"));
        assert_eq!(
            first["game"]["ruleset"]["name"], gametype,
            "{gametype} + {id}: first frame's ruleset name"
        );
        assert_eq!(
            first["game"]["map"], id,
            "{gametype} + {id}: first frame's map"
        );
    }

    /// An exported frame's board hazard count, looked up by the frame's
    /// turn field (never by array index).
    fn hazard_count_at(out: &[u8], turn: i64) -> usize {
        parse_play_frames(out)
            .iter()
            .find(|f| f["turn"].as_i64() == Some(turn))
            .unwrap_or_else(|| panic!("no frame at turn {turn}"))["board"]["hazards"]
            .as_array()
            .unwrap()
            .len()
    }

    async fn run_with_output(cfg: &PlayConfig) -> (Vec<u8>, Vec<u8>, super::super::GameOutcome) {
        let client = SnakeHttpClient::new(cfg.timeout_ms, false);
        let mut out = Vec::new();
        let mut log = Vec::new();
        let mut board = Vec::new();
        let outcome = run_game(cfg, &client, Some(&mut out), &mut log, &mut board)
            .await
            .expect("game runs");
        (out, log, outcome)
    }

    /// Parse a `play` JSONL output for replay comparison: skip line 1
    /// (the game line), parse each remaining line as JSON, and mask the
    /// measured wall-clock `latency` in `you` and every
    /// `board.snakes[]` entry — latency is timing against the snake
    /// server, not a function of the seed, so two runs of the same seed
    /// can measure different values (the DEV-2846 CI flake).
    fn strip_latency(out: &[u8]) -> Vec<serde_json::Value> {
        String::from_utf8(out.to_vec())
            .unwrap()
            .lines()
            .skip(1) // game line (contains the seed-derived game id)
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .map(|mut v| {
                // Latency is measured wall-clock, not a function of
                // the seed: mask it in you AND board.snakes.
                if let Some(you) = v.get_mut("you") {
                    you["latency"] = json!("x");
                }
                if let Some(snakes) = v["board"].get_mut("snakes").and_then(|s| s.as_array_mut()) {
                    for snake in snakes {
                        snake["latency"] = json!("x");
                    }
                }
                v
            })
            .collect()
    }

    /// Running twice with the same seed produces identical boards per turn
    /// (per-mode; the latency field is NOT compared — it is measured).
    #[tokio::test]
    async fn same_seed_replays_identically_in_every_mode() {
        for (mode_args, snake_count, extra, size) in [
            (("standard", None), 2, 25, 11),
            (("royale", None), 2, 3, 11), // hazards visible before wall deaths
            (("constrictor", None), 2, 25, 11),
            (("snail_mode", None), 2, 25, 11),
            (("solo", None), 1, 25, 11),
            (("wrapped", None), 2, 25, 11),
            (("wrapped_constrictor", None), 2, 25, 11),
            // The map games (DEV-2791): two runs draw the same map seed
            // from the same stream state, so the whole game — map-built
            // board included — replays identically.
            (("standard", Some("hz_inner_wall")), 2, 25, 11),
            (("standard", Some("hz_rings")), 2, 25, 11),
            (("standard", Some("hz_columns")), 2, 25, 11),
            // The rivers map games (DEV-2797) — the medium map only; the
            // lg/xl sizes are covered by the hook-loop and binary tests.
            (("standard", Some("hz_rivers_bridges")), 2, 25, 11),
            // The islands map games (DEV-2798) at their own sizes — the
            // lg map only runs at 19x19, so the size field is load-bearing
            // here.
            (("standard", Some("hz_islands_bridges")), 2, 25, 11),
            (("standard", Some("hz_islands_bridges_lg")), 2, 25, 19),
            // The castle_wall map games (DEV-2148) at their own sizes —
            // 2 snakes, 25 turns, per-row size; the medium/lg games may
            // end early by hazard death (self-consistency is what is
            // asserted); food coverage lives in §3b and
            // `castle_wall_wire_frames_match_the_map`.
            (("standard", Some("hz_castle_wall")), 2, 25, 11),
            (("standard", Some("hz_castle_wall_lg")), 2, 25, 19),
            (("standard", Some("hz_castle_wall_xl")), 2, 25, 25),
            // The solo_maze map game (DEV-2800): one snake, always-up —
            // it walks up its maze column through hazards and leaves
            // the board within about ten turns per level unless it eats
            // on the way.
            (("standard", Some("solo_maze")), 1, 25, 11),
            // The DEV-2814 game-type rows: the map layer under every Go
            // game type, self-consistency (the same map seed from the
            // same stream). Royale rows carry their shrink as `extra`.
            (("wrapped", Some("hz_islands_bridges")), 2, 25, 11),
            (("wrapped_constrictor", Some("hz_inner_wall")), 2, 25, 11),
            (("constrictor", Some("hz_castle_wall")), 2, 25, 11),
            (("royale", Some("hz_castle_wall")), 2, 2, 11),
            (("royale", Some("hz_hazard_pits")), 2, 3, 11),
            (("solo", Some("solo_maze")), 1, 25, 11),
            (("wrapped", Some("royale")), 2, 5, 11),
            (("royale", Some("standard")), 2, 5, 11),
        ] {
            let server = always_up_server().await;
            let urls: Vec<String> = (0..snake_count).map(|_| server.uri()).collect();
            let names: Vec<&str> = (0..snake_count)
                .map(|i| match i {
                    0 => "A",
                    _ => "B",
                })
                .collect();
            let mut cfg = config_for_mode(mode_args, &urls, &names);
            cfg.royale_shrink = extra;
            cfg.width = size;
            cfg.height = size;

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );
        }

        // The wrapped arcade_maze row (DEV-2814) at the map's one
        // fixed size, 19x21 — non-square, so it is set on the
        // `PlayArgs` before `validate` (the table's single `size`
        // field is square-only), same replay shape as the table.
        {
            let mode_args = ("wrapped", Some("arcade_maze"));
            let server = always_up_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let args = PlayArgs {
                urls: urls.clone(),
                names: vec!["A".into(), "B".into()],
                gametype: mode_args.0.into(),
                map: mode_args.1.map(String::from),
                seed: Some(42),
                width: 19,
                height: 21,
                ..base_args()
            };
            let mut cfg = validate(&args, false).expect("valid config");
            cfg.output_path = Some("out.jsonl".into());
            cfg.royale_shrink = 25;

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );
        }

        // The hazard-pits row (DEV-2794): the table above walks
        // always-up, which dies at the top wall long before the map's
        // first fill — this row square-walks with a row-local
        // `max_turns = 27` so the run crosses `post(25)` (frame 26,
        // exactly 21 hazards) and the replay comparison covers the pit
        // cycle, not just the setup. Row-local only: the table rows
        // above keep their uncapped always-up behavior byte-identical.
        {
            let mode_args = ("standard", Some("hz_hazard_pits"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.seed = HAZARD_PITS_SEED;
            cfg.royale_shrink = 25;
            cfg.max_turns = Some(27);

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the replayed game reached the first fill
            // (frame 26, 21 hazards) — the identity above is not a
            // vacuous comparison of two early deaths.
            assert_eq!(o1.final_turn, 27, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let frame26 = frames
                .iter()
                .find(|f| f["turn"].as_i64() == Some(26))
                .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn 26"));
            assert_eq!(
                frame26["board"]["hazards"].as_array().unwrap().len(),
                21,
                "{mode_args:?} frame 26: the first pit fill"
            );
        }

        // The grow-box row (DEV-2793): the same row-local shape as the
        // hazard-pits row above — square-walking snakes, a fixed seed,
        // and a row-local `max_turns = 15` so the run crosses the first
        // growth (`post(12)` → frame 13) and the replay comparison
        // covers the growing hazards, not just the setup. The table
        // rows above keep their uncapped always-up behavior
        // byte-identical; this stays row-local only.
        {
            let mode_args = ("standard", Some("hz_grow_box"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.seed = GROW_BOX_SEED;
            cfg.max_turns = Some(15);

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the replayed game was live at frame 13,
            // and the hazard count grew across the 12→13 boundary —
            // the identity above is not a vacuous comparison of two
            // early deaths.
            assert_eq!(o1.final_turn, 15, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            assert!(
                count(13) > count(12),
                "{mode_args:?} frames 12→13: the first growth did not happen"
            );
        }

        // The expand-box row (DEV-2815): the same row-local shape as the
        // grow-box row above — square-walking snakes, a fixed seed, and
        // a row-local `max_turns = 22` so the run crosses the first
        // ring growth (`post(21)` → frame 21, one full ring every 20
        // turns) and the replay comparison covers the growing
        // hazards, not just the setup. Row-local only: the table rows
        // keep their uncapped always-up behavior byte-identical.
        {
            let mode_args = ("standard", Some("hz_expand_box"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.seed = EXPAND_BOX_SEED;
            cfg.max_turns = Some(22);

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the replayed game was live at frame 21,
            // and the hazard count grew across the 20→21 boundary —
            // the identity above is not a vacuous comparison of two
            // early deaths.
            assert_eq!(o1.final_turn, 22, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            assert!(
                count(21) > count(20),
                "{mode_args:?} frames 20→21: the first ring did not happen"
            );
        }

        // The expand-scatter row (DEV-2815): the same row-local shape
        // with `max_turns = 7` — one cell every 2 turns from turn 1, so
        // the run crosses several scatter steps and the replay
        // comparison covers the growing hazards, not just the setup.
        {
            let mode_args = ("standard", Some("hz_expand_scatter"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.seed = EXPAND_SCATTER_SEED;
            cfg.max_turns = Some(7);

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the replayed game was live at frame 3, and
            // the hazard count grew across the 2→3 scatter step.
            assert_eq!(o1.final_turn, 7, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            assert!(
                count(3) > count(2),
                "{mode_args:?} frames 2→3: the first scattered cell did not happen"
            );
        }

        // The spiral row (DEV-2792): the same row-local shape with
        // `max_turns = 7` — one hazard every 3 turns from turn 3, so
        // the run crosses the first two spiral steps (turns 3 and 6)
        // and the replay comparison covers the growing hazards, not
        // just the setup.
        {
            let mode_args = ("standard", Some("hz_spiral"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.seed = SPIRAL_SEED;
            cfg.max_turns = Some(7);

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the first spiral hazard at turn 3 and the
            // walk's first square at turn 6.
            assert_eq!(o1.final_turn, 7, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            assert!(
                count(3) > count(2),
                "{mode_args:?} frames 2→3: the first spiral hazard did not happen"
            );
            assert!(
                count(6) > count(5),
                "{mode_args:?} frames 5→6: the walk's first square did not happen"
            );
        }

        // The scatter row (DEV-2792): the same row-local shape with
        // `max_turns = 5` — one cell every 2 turns from turn 2, so the
        // run crosses the first two scatter steps (turns 2 and 4).
        {
            let mode_args = ("standard", Some("hz_scatter"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.seed = SCATTER_SEED;
            cfg.max_turns = Some(5);

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the first two scattered cells.
            assert_eq!(o1.final_turn, 5, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            assert!(
                count(2) > count(1),
                "{mode_args:?} frames 1→2: the first scattered cell did not happen"
            );
            assert!(
                count(4) > count(3),
                "{mode_args:?} frames 3→4: the second scattered cell did not happen"
            );
        }

        // The healing pools row (DEV-2795): the same row-local shape
        // on 19x19 (four pools) with healing settings — damage −10,
        // food 0/0, `royale_shrink = 3` and `max_turns = 8`, so two
        // seeded removals land inside the run (post-turns 3 and 6 →
        // frames 4 and 7). The replay identity covers the removal
        // draws themselves: the Rust port draws the index from
        // `MapRand::Seeded(map_seed + turn)`, so the same seed must
        // remove the same pool twice.
        {
            let mode_args = ("standard", Some("healing_pools"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.width = 19;
            cfg.height = 19;
            cfg.seed = HEALING_POOLS_SEED;
            cfg.royale_shrink = 3;
            cfg.settings = StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: -10,
            };
            cfg.max_turns = Some(8);

            let (out1, log1, o1) = run_with_output(&cfg).await;
            let (out2, log2, o2) = run_with_output(&cfg).await;
            assert_no_client_warnings(&log1, "healing_pools run 1");
            assert_no_client_warnings(&log2, "healing_pools run 2");
            // DEV-2795 review carryover: the wider warning list — one
            // decode failure changes the game (the fallback move
            // repeats the snake's last direction), so the same-seed
            // frame comparison only means anything with zero decode
            // failures on both runs.
            for (log, run) in [(&log1, "run 1"), (&log2, "run 2")] {
                let text = String::from_utf8(log.to_vec()).expect("log is utf-8");
                let warned: Vec<&str> = text
                    .lines()
                    .filter(|l| l.starts_with("Failed to decode JSON from"))
                    .collect();
                assert!(
                    warned.is_empty(),
                    "healing_pools {run}: client warning lines — a mock problem, \
                     not a board diff: {warned:?}"
                );
            }

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the game ran to the cap, and both
            // seeded removals happened — the identity above provably
            // covered a seeded removal draw, twice.
            assert_eq!(o1.final_turn, 8, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            assert!(
                count(4) < count(3),
                "{mode_args:?} frames 3→4: the first removal did not happen"
            );
            assert!(
                count(7) < count(6),
                "{mode_args:?} frames 6→7: the second removal did not happen"
            );
        }

        // The sinkholes row (DEV-2796): the same row-local shape as
        // the healing pools row — square-walking snakes, a fixed seed,
        // food 0/0, damage 0 (the sinkhole is harmless at 0 damage, so
        // the walkers survive the full run), `royale_shrink = 3` and
        // `max_turns = 8`, so the centre (frame 2) and two full layers
        // (frames 5 and 8) land inside the run. The replay identity
        // covers the stacked hazard growth: the same seed must lay the
        // same layers twice.
        {
            let mode_args = ("standard", Some("sinkholes"));
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.seed = SINKHOLES_SEED;
            cfg.royale_shrink = 3;
            cfg.settings = StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 0,
            };
            cfg.max_turns = Some(8);

            let (out1, log1, o1) = run_with_output(&cfg).await;
            let (out2, log2, o2) = run_with_output(&cfg).await;
            assert_no_client_warnings(&log1, "sinkholes run 1");
            assert_no_client_warnings(&log2, "sinkholes run 2");
            // The healing-pools rows' wider warning list — one timeout
            // changes the game (the fallback move repeats the snake's
            // last direction), so the same-seed frame comparison only
            // means anything with zero decode failures on both runs.
            for (log, run) in [(&log1, "run 1"), (&log2, "run 2")] {
                let text = String::from_utf8(log.to_vec()).expect("log is utf-8");
                let warned: Vec<&str> = text
                    .lines()
                    .filter(|l| l.starts_with("Failed to decode JSON from"))
                    .collect();
                assert!(
                    warned.is_empty(),
                    "sinkholes {run}: client warning lines — a mock problem, \
                     not a board diff: {warned:?}"
                );
            }

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );

            // Event coverage: the game ran to the cap, the centre is at
            // frame 2, and both growth layers landed (frame 5: centre
            // + layer 1 = 6; frame 8: + layer 2 = 27).
            assert_eq!(o1.final_turn, 8, "{mode_args:?}: stopped early");
            let frames = parse_play_frames(&out1);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{mode_args:?}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            assert_eq!(
                count(5),
                6,
                "{mode_args:?} frame 5: the centre plus the first layer"
            );
            assert_eq!(
                count(8),
                27,
                "{mode_args:?} frame 8: plus the second layer (stacked)"
            );
        }

        // The arcade_maze row (DEV-2799): the same row-local shape at
        // the map's own 19x21 — the table's size column is square, so
        // the width/height overrides stay row-local. Two always-up
        // snakes with the default settings; the always-up walk crosses
        // maze walls at 14 damage a turn, so the game ends early by
        // hazard death — self-consistency of the two runs is what is
        // asserted, exactly like the castle medium/lg rows.
        {
            let mode_args = ("standard", Some("arcade_maze"));
            let server = always_up_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let mut cfg = config_for_mode(mode_args, &urls, &["A", "B"]);
            cfg.royale_shrink = 25;
            cfg.width = 19;
            cfg.height = 21;

            let (out1, _log1, o1) = run_with_output(&cfg).await;
            let (out2, _log2, o2) = run_with_output(&cfg).await;

            assert_eq!(o1.final_turn, o2.final_turn, "{mode_args:?}");
            assert_eq!(
                strip_latency(&out1),
                strip_latency(&out2),
                "{mode_args:?}: replay diverged"
            );
        }
    }

    // -------------------------------------------------------------------
    // Map-layer games through the per-turn hooks (DEV-2806): Go's
    // `createNextBoardState` order, pinned at the CLI level with a
    // test-only map (never registered).
    // -------------------------------------------------------------------

    use rules::maps::{BoardSizes, GameMap, MapMeta};
    use rules::{BoardState, Direction, RulesError};

    /// `square_walk_server`'s move rule as `Direction`s: every alive
    /// snake moves `CYCLE[turn % 4]`, keyed off the request's turn field.
    const DIRECTION_CYCLE: [Direction; 4] = [
        Direction::Up,
        Direction::Right,
        Direction::Down,
        Direction::Left,
    ];

    /// §5's completion matrix (DEV-2814): every registered map runs a
    /// 10-turn game under every Go game type, built through `validate`
    /// with the sampled shape on the `PlayArgs` — the same path a real
    /// `-W/-H` invocation takes, so the snake-count pre-flight sees
    /// the sampled size. The run is asserted on its output, not just
    /// `Ok`: the first exported frame announces the game type as its
    /// ruleset name and the map id as its map, and at least one turn
    /// elapses. The shape is sampled from the map's metadata (see
    /// `sample_shape`); a map whose `setup_board` refuses the sample
    /// fails here loudly — fix the metadata or the map, never paper
    /// over it in the test.
    #[tokio::test]
    async fn every_map_completes_under_every_go_game_type() {
        /// Sample a board shape and snake count from the map's
        /// metadata: the first fixed size, or 11 when any/odd allows
        /// it (else the odd minimum); one snake for solo or
        /// single-player maps, else 2 clamped into the map's player
        /// range (0 = "no limit" → 8, Go's standard ceiling for
        /// sampled shapes).
        fn sample_shape(map: &dyn GameMap, gametype: &str) -> (i32, i32, usize) {
            let meta = map.meta();
            let size: (i32, i32) = match meta.board_sizes {
                BoardSizes::Fixed(list) => list[0],
                BoardSizes::Odd { min, max } => {
                    if (min..=max).contains(&11) {
                        (11, 11)
                    } else {
                        (min, min)
                    }
                }
                BoardSizes::Any => (11, 11),
            };
            let snakes = if gametype == "solo" || meta.max_players == 1 {
                1
            } else {
                2usize.clamp(
                    meta.min_players.max(1),
                    if meta.max_players == 0 {
                        8
                    } else {
                        meta.max_players
                    },
                )
            };
            (size.0, size.1, snakes)
        }

        for id in rules::maps::ids() {
            let map = rules::maps::get_map(id).unwrap();
            for gametype in [
                "standard",
                "solo",
                "royale",
                "constrictor",
                "wrapped",
                "wrapped_constrictor",
            ] {
                let (width, height, snake_count) = sample_shape(map, gametype);
                let server = always_up_server().await;
                let urls: Vec<String> = (0..snake_count).map(|_| server.uri()).collect();
                let names: Vec<String> = (0..snake_count)
                    .map(|i| {
                        if i == 0 {
                            "A".to_string()
                        } else {
                            "B".to_string()
                        }
                    })
                    .collect();
                let args = PlayArgs {
                    urls,
                    names,
                    gametype: gametype.into(),
                    map: Some(id.into()),
                    width,
                    height,
                    max_turns: Some(10),
                    ..base_args()
                };
                let cfg = validate(&args, false).unwrap_or_else(|e| {
                    panic!(
                        "{gametype} + {id} at {width}x{height} x{snake_count}: \
                         validate: {e:#}"
                    )
                });

                let client = SnakeHttpClient::new(cfg.timeout_ms, false);
                let mut out = Vec::new();
                let mut log = Vec::new();
                let mut board = Vec::new();
                let outcome = run_game(&cfg, &client, Some(&mut out), &mut log, &mut board)
                    .await
                    .unwrap_or_else(|e| {
                        panic!("{gametype} + {id} at {width}x{height} x{snake_count}: {e:#}")
                    });

                // Assert on the output, not just success: the wire pair
                // the game really ran, and that at least one turn
                // elapsed (a turn-0 "completion" means nothing ran).
                assert_first_frame_announces(&out, gametype, id);
                assert!(
                    outcome.final_turn >= 1,
                    "{gametype} + {id} at {width}x{height} x{snake_count}: \
                     ended at turn 0"
                );
            }
        }
    }

    /// The hazard-pits rows' shared seed (§3b, §4 and the wire test
    /// below): the map seed is drawn from the game stream, so one
    /// const keeps every hz_hazard_pits row on the same game. If a
    /// rules change ever makes this seed die before the rows' event
    /// frames, re-pin it — never drop the event asserts.
    const HAZARD_PITS_SEED: i64 = 42;

    /// The grow-box row's seed (§4 only — the §3b row's event asserts
    /// are pinned to the default seed's run), same rationale as
    /// `HAZARD_PITS_SEED`: pinned by a real run — both square-walking
    /// snakes stay off the growing hazards through turn 15 (the run
    /// reaches the row's `max_turns`). If a rules change ever makes
    /// this seed die before frame 13, re-pin it — never drop the event
    /// asserts.
    const GROW_BOX_SEED: i64 = 42;

    /// The expand-box row's seed (§4), same rationale as
    /// `GROW_BOX_SEED`: pinned by a real run — both square-walking
    /// snakes stay off the expanding hazards through turn 22. If a
    /// rules change ever makes this seed die before frame 21, re-pin
    /// it — never drop the event asserts.
    const EXPAND_BOX_SEED: i64 = 42;

    /// The expand-scatter row's seed (§4), same rationale as
    /// `GROW_BOX_SEED`: pinned by a real run — both square-walking
    /// snakes stay off the scattered cells through turn 7. If a rules
    /// change ever makes this seed die before frame 3, re-pin it —
    /// never drop the event asserts.
    const EXPAND_SCATTER_SEED: i64 = 42;

    /// The spiral row's seed (§4 and the wire test below), same
    /// rationale as `GROW_BOX_SEED`: pinned by a real run — both
    /// square-walking snakes stay off the growing spiral through
    /// turn 7. If a rules change ever makes this seed die before
    /// frame 6, re-pin it — never drop the event asserts.
    const SPIRAL_SEED: i64 = 42;

    /// The scatter row's seed (§4 and the wire test below), same
    /// rationale as `GROW_BOX_SEED`: pinned by a real run — both
    /// square-walking snakes stay off the scattered cells through
    /// turn 5. If a rules change ever makes this seed die before
    /// frame 4, re-pin it — never drop the event asserts.
    const SCATTER_SEED: i64 = 42;

    /// The healing pools row's seed (§4 and the periodic-removal test
    /// below), same rationale as `GROW_BOX_SEED`: pinned by a real run
    /// — both square-walking snakes stay alive on 19x19 through turn
    /// 14 with damage −10 (heals only). If a rules change ever makes
    /// this seed die before the row's last removal frame, re-pin it —
    /// never drop the event asserts.
    const HEALING_POOLS_SEED: i64 = 42;

    /// The sinkholes row's seed (§4), same rationale as
    /// `GROW_BOX_SEED`: pinned by a real run — both square-walking
    /// snakes stay off the stacked hazards on 11x11 through turn 8
    /// with damage 0. If a rules change ever makes this seed die
    /// before the row's last event frame, re-pin it — never drop the
    /// event asserts.
    const SINKHOLES_SEED: i64 = 42;

    fn probe_meta() -> MapMeta {
        MapMeta {
            name: "CLI probe",
            author: "play tests",
            description: "test-only CLI map, never registered",
            version: 1,
            min_players: 0,
            max_players: 0,
            board_sizes: BoardSizes::Any,
            tags: &[],
        }
    }

    /// A test-only CLI map with deterministic hooks (never registered):
    /// the pre hook pushes one hazard per turn at
    /// `(turn % width, height - 1)`; the post hook pushes food at
    /// `(width - 1, turn % height)` on turns divisible by 4. On an 11x11
    /// board with the pinned seed, fixed placement spawns snakes at
    /// x/y ∈ {1, 5, 9} whose 2x2 squares cover y ∈ {y0, y0+1} ⊆
    /// {1, 2, 5, 6, 9, 10} — the probe's food cells (y ∈ {0, 4, 8} for a
    /// 12-turn game) are outside every square, so no snake ever eats
    /// them and the food assertions see only the probe's placements.
    struct CliProbeMap;

    impl GameMap for CliProbeMap {
        fn id(&self) -> &'static str {
            "test_cli_probe"
        }
        fn meta(&self) -> MapMeta {
            probe_meta()
        }
        fn setup_board(
            &self,
            width: i32,
            height: i32,
            snake_ids: &[String],
            settings: &rules::maps::MapSettings,
        ) -> Result<BoardState, RulesError> {
            let mut board = rules::maps::get_map("standard")
                .unwrap()
                .setup_board(width, height, snake_ids, settings)?;
            board.food.clear();
            Ok(board)
        }
        fn pre_update_board(
            &self,
            board: &mut BoardState,
            _settings: &rules::maps::MapSettings,
        ) -> Result<(), RulesError> {
            board
                .hazards
                .push(Point::new(board.turn % board.width, board.height - 1));
            Ok(())
        }
        fn post_update_board(
            &self,
            board: &mut BoardState,
            _settings: &rules::maps::MapSettings,
        ) -> Result<(), RulesError> {
            if board.turn % 4 == 0 {
                let p = Point::new(board.width - 1, board.turn % board.height);
                if !board.food.contains(&p) {
                    board.food.push(p);
                }
            }
            Ok(())
        }
    }

    static CLI_PROBE: CliProbeMap = CliProbeMap;

    /// Green tests can hide the CLI repeating fallback moves: a client
    /// warning line means a mock hiccup, not a board difference, so
    /// check the log before trusting any frame comparison.
    fn assert_no_client_warnings(log: &[u8], context: &str) {
        let log = String::from_utf8(log.to_vec()).expect("log is utf-8");
        let warned: Vec<&str> = log
            .lines()
            .filter(|l| {
                l.starts_with("Request to ") || l.starts_with("Got non-ok status code from")
            })
            .collect();
        assert!(
            warned.is_empty(),
            "{context}: client warning lines — a mock problem, not a board diff: {warned:?}"
        );
    }

    /// §3a: the pre hook runs before the move round (snakes see the
    /// pre-updated board), the exported frames are post-turn boards, and
    /// the engine's `spawn_food` never runs — the probe's own placements
    /// are the only food, even at `minimum_food: 5`.
    #[tokio::test]
    async fn map_hooks_run_in_go_order_around_the_move_round() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", None), &urls, &["A", "B"]);
        // Damage 0 is committed: no assert below reads damage, and 0
        // removes the dependence on which spawn group the fixed seed
        // picks (a snake on a probe hazard loses only the base 1 health
        // per turn, so the game reaches the cap whatever the spawn).
        cfg.settings = StandardSettings {
            food_spawn_chance: 100,
            minimum_food: 5,
            hazard_damage_per_turn: 0,
        };
        cfg.max_turns = Some(12);
        let client = SnakeHttpClient::new(cfg.timeout_ms, false);
        let mut out = Vec::new();
        let mut log = Vec::new();
        let mut board = Vec::new();
        let outcome = run_game_on_map(
            &cfg,
            Some(&CLI_PROBE),
            &client,
            Some(&mut out),
            &mut log,
            &mut board,
        )
        .await
        .expect("game runs");

        assert_no_client_warnings(&log, "probe ordering");

        // 1. Snakes see the pre-updated board: each /move request at
        //    turn T carries T + 1 hazards (pre-hooks 0..=T, stacked
        //    duplicates included) and contains the turn's own hazard.
        let requests = server.received_requests().await.unwrap();
        let move_requests: Vec<&wiremock::Request> = requests
            .iter()
            .filter(|r| r.url.path() == "/move")
            .collect();
        assert_eq!(move_requests.len(), 24, "12 turns x 2 snakes");
        for request in &move_requests {
            let body: serde_json::Value =
                serde_json::from_slice(&request.body).expect("move body is JSON");
            let turn = body["turn"].as_i64().expect("turn field");
            let hazards = body["board"]["hazards"].as_array().expect("hazards array");
            assert_eq!(
                hazards.len() as i64,
                turn + 1,
                "turn {turn}: hazard count before the move round"
            );
            assert!(
                hazards
                    .iter()
                    .any(|h| { h["x"].as_i64() == Some(turn % 11) && h["y"].as_i64() == Some(10) }),
                "turn {turn}: this turn's pre-hook hazard is missing"
            );
        }

        // 2. Exported frames are post-turn boards: frame turn T carries
        //    exactly T hazards (pre-hooks 0..T-1).
        let frames = parse_play_frames(&out);
        assert_eq!(frames.len(), 13, "turn-0 frame + 12 turns");
        for frame in &frames {
            let turn = frame["turn"].as_i64().expect("turn field");
            let hazards = frame["board"]["hazards"].as_array().expect("hazards array");
            assert_eq!(
                hazards.len() as i64,
                turn,
                "frame {turn}: hazard count after the turn"
            );
        }

        // 3. No engine food: every frame's food is exactly the probe's
        //    predicted set (never eaten — see `CliProbeMap`'s docs).
        //    `minimum_food: 5` means any `spawn_food` call would show.
        //    The length guard first: no snake ever grew (all bodies stay
        //    3), so a food-set difference below is a spawn-geometry
        //    change, not an engine-food regression — a snake that ate
        //    would have failed HERE with the clear message instead.
        for frame in &frames {
            let turn = frame["turn"].as_i64().expect("turn field");
            for snake in frame["board"]["snakes"].as_array().expect("snakes array") {
                let len = snake["body"].as_array().expect("body array").len();
                assert_eq!(
                    len,
                    3,
                    "frame {turn}: snake {} grew to {len} — it ate food, so the \
                     food set below is wrong for a different reason than a spawn \
                     geometry change",
                    snake["id"].as_str().unwrap_or("?")
                );
            }
        }
        for frame in &frames {
            let turn = frame["turn"].as_i64().expect("turn field");
            let mut expected: Vec<(i64, i64)> = (0..turn)
                .filter(|t| t % 4 == 0)
                .map(|t| (10, t % 11))
                .collect();
            let mut actual: Vec<(i64, i64)> = frame["board"]["food"]
                .as_array()
                .expect("food array")
                .iter()
                .map(|p| (p["x"].as_i64().expect("x"), p["y"].as_i64().expect("y")))
                .collect();
            expected.sort();
            actual.sort();
            assert_eq!(
                actual, expected,
                "frame {turn}: food is not exactly the probe's placements"
            );
        }

        // 4. The game reached the cap — the asserts above covered 12
        //    rounds and were not vacuous.
        assert_eq!(outcome.final_turn, 12, "{outcome:?}");
    }

    /// A board cell as `(x, y)`, the wire's coordinate projection.
    type Cell = (i64, i64);

    /// Board content projection shared by §3b: turn, food, on-board
    /// hazards (wire order, stacked duplicates included) and living
    /// snakes (id, health, head-first body). Latency, customizations,
    /// names and the nested `game` object are deliberately ignored —
    /// not board content.
    #[derive(Debug, PartialEq, Eq)]
    struct BoardSnapshot {
        turn: i64,
        food: Vec<Cell>,
        hazards: Vec<Cell>,
        snakes: Vec<SnakeSnapshot>,
    }

    /// One living snake in a [`BoardSnapshot`] (head-first body).
    #[derive(Debug, PartialEq, Eq)]
    struct SnakeSnapshot {
        id: String,
        health: i64,
        body: Vec<Cell>,
    }

    fn snapshot(board: &BoardState) -> BoardSnapshot {
        BoardSnapshot {
            turn: board.turn as i64,
            food: board
                .food
                .iter()
                .map(|p| (p.x as i64, p.y as i64))
                .collect(),
            hazards: board
                .on_board_hazards()
                .map(|p| (p.x as i64, p.y as i64))
                .collect(),
            snakes: board
                .snakes
                .iter()
                .filter(|s| !s.eliminated_cause.is_eliminated())
                .map(|s| SnakeSnapshot {
                    id: s.id.clone(),
                    health: s.health as i64,
                    body: s.body.iter().map(|p| (p.x as i64, p.y as i64)).collect(),
                })
                .collect(),
        }
    }

    /// The same projection from an exported JSONL frame (the wire sends
    /// only living snakes and `on_board_hazards()`, the same filters as
    /// `snapshot`).
    fn frame_snapshot(frame: &serde_json::Value) -> BoardSnapshot {
        let point =
            |p: &serde_json::Value| (p["x"].as_i64().expect("x"), p["y"].as_i64().expect("y"));
        BoardSnapshot {
            turn: frame["turn"].as_i64().expect("turn"),
            food: frame["board"]["food"]
                .as_array()
                .expect("food array")
                .iter()
                .map(point)
                .collect(),
            hazards: frame["board"]["hazards"]
                .as_array()
                .expect("hazards array")
                .iter()
                .map(point)
                .collect(),
            snakes: frame["board"]["snakes"]
                .as_array()
                .expect("snakes array")
                .iter()
                .map(|s| SnakeSnapshot {
                    id: s["id"].as_str().expect("id").to_string(),
                    health: s["health"].as_i64().expect("health"),
                    body: s["body"]
                        .as_array()
                        .expect("body array")
                        .iter()
                        .map(point)
                        .collect(),
                })
                .collect(),
        }
    }

    /// Rebuild the exact game the CLI built for `seed`: the same
    /// `seeded_game` stream, the same snake-ID draws, DEV-2791's
    /// `map_seed` draw at the same stream position, and the CLI's
    /// board-relevant post-creation tail (`meta.settings` patch and the
    /// #147 single-snake override). The timeout and royale patches are
    /// board-neutral for Standard (no royale arm runs; the royale block
    /// only feeds the wire) and are skipped deliberately.
    fn reconstruct_map_game(
        seed: i64,
        map: &'static dyn GameMap,
        cfg: &PlayConfig,
        snake_names: &[&str],
    ) -> color_eyre::Result<(EngineGame, rules::maps::MapSettings)> {
        use rand::RngCore as _;
        let (mut rng, game_id) = engine_core::seeded_game(seed as u64);
        let snake_ids: Vec<String> = (0..snake_names.len())
            .map(|_| {
                let mut bytes = [0u8; 16];
                rng.fill_bytes(&mut bytes);
                uuid::Builder::from_random_bytes(bytes)
                    .into_uuid()
                    .to_string()
            })
            .collect();
        let map_seed = rng.next_u64();
        let map_settings = rules::maps::MapSettings {
            standard: cfg.settings.clone(),
            shrink_every_n_turns: cfg.royale_shrink,
            rand: rules::maps::MapRand::Seeded(map_seed),
        };
        let initial_snakes: Vec<engine_core::InitialSnake> = snake_names
            .iter()
            .zip(&snake_ids)
            .map(|(name, id)| engine_core::InitialSnake {
                id: id.clone(),
                name: name.to_string(),
            })
            .collect();
        let mut game = engine_core::create_map_game(
            game_id,
            cfg.width,
            cfg.height,
            cfg.resolved.mode,
            map,
            &map_settings,
            &initial_snakes,
        )?;
        game.meta.settings = cfg.settings.clone();
        if snake_names.len() < 2 {
            game.meta.game_over_rule = engine_core::GameOverRule::AllSnakesDead;
        }
        Ok((game, map_settings))
    }

    /// Drive the hook loop the way the CLI does, but independently: the
    /// same stop check, the same pre-then-moves-then-advance order, and
    /// `square_walk_server`'s move rule (every alive snake moves
    /// `DIRECTION_CYCLE[turn % 4]`, in snake-ID order — mirroring
    /// `collect_moves`: it zips `cfg.snakes` with `snake_ids` and skips
    /// dead ones, same request set, same order).
    fn drive_hook_loop_independently(
        game: &mut EngineGame,
        map: &'static dyn GameMap,
        settings: &rules::maps::MapSettings,
        snake_ids: &[String],
        max_turns: Option<i32>,
    ) -> color_eyre::Result<Vec<BoardSnapshot>> {
        let mut frames = vec![snapshot(&game.board)];
        while engine_core::stop_reason(game, max_turns).is_none() {
            engine_core::pre_update_map_turn(game, map, settings)?;
            let moves: Vec<(String, Direction)> = snake_ids
                .iter()
                .filter(|id| {
                    game.board
                        .snakes
                        .iter()
                        .any(|s| &s.id == *id && !s.eliminated_cause.is_eliminated())
                })
                .map(|id| (id.clone(), DIRECTION_CYCLE[game.board.turn as usize % 4]))
                .collect();
            engine_core::advance_map_turn(game, &moves, map, settings)?;
            frames.push(snapshot(&game.board));
        }
        Ok(frames)
    }

    /// §3b's comparison body: the CLI run's exported frames equal the
    /// independently driven boards, element for element.
    fn assert_frames_match_driven_loop(
        map_id: &str,
        out: &[u8],
        log: &[u8],
        outcome: &super::super::GameOutcome,
        driven: &[BoardSnapshot],
    ) {
        assert_no_client_warnings(log, map_id);
        let frames = parse_play_frames(out);
        assert_eq!(
            frames.len(),
            driven.len(),
            "{map_id}: frame count (CLI {} vs driven {})",
            frames.len(),
            driven.len()
        );
        for (i, (frame, driven_frame)) in frames.iter().zip(driven).enumerate() {
            assert_eq!(
                &frame_snapshot(frame),
                driven_frame,
                "{map_id} frame {i}: the CLI loop and the independent hook loop diverged"
            );
        }
        assert_eq!(
            outcome.final_turn as usize,
            driven.len() - 1,
            "{map_id}: final turn"
        );
    }

    /// §3b: the CLI loop ≡ an independently driven hook loop (the wiring
    /// pin). Catches a wrong seed source (`MapRand::Seeded(0)`,
    /// `Seeded(cfg.seed)`, a skipped or extra stream draw — frame 0's
    /// placement/food diverges immediately), hooks in the wrong order or
    /// not called, `spawn_food` still running for map games, settings
    /// not reaching `MapSettings.standard`, and any second construction
    /// site (the static rows go through the real `run_game`, registry
    /// resolution included).
    #[tokio::test]
    async fn cli_map_frames_match_independently_driven_hook_loop() {
        for map_id in [
            "hz_inner_wall",
            "hz_rings",
            "hz_columns",
            "hz_rivers_bridges",
            "hz_islands_bridges",
        ] {
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);
        }

        // The DEV-2814 game-type rows: the map layer under every Go game
        // type through the real `run_game`, frame-equal to the
        // independently driven hook loop. `square_walk_server`'s CYCLE
        // rule is suicide under the constrictor types (game over at
        // ~turn 4-5) and never crosses an edge under `wrapped` — the
        // equality assertion stays valid (both sides see the same short
        // game, frame for frame), and the late-turn map-stage evidence
        // lives in the generator's mode-aware fixtures (§6) and the §1
        // engine tests. The royale rows carry their shrink; the solo row
        // one snake at the map's size.
        for (gametype, map_id, shrink, snake_count) in [
            ("wrapped", "hz_islands_bridges", 25, 2usize),
            ("wrapped_constrictor", "hz_inner_wall", 25, 2),
            ("constrictor", "hz_castle_wall", 25, 2),
            ("royale", "hz_castle_wall", 2, 2),
            ("royale", "hz_hazard_pits", 3, 2),
            ("solo", "solo_maze", 25, 1),
            ("wrapped", "royale", 5, 2),
            ("royale", "standard", 5, 2),
        ] {
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..snake_count).map(|_| server.uri()).collect();
            let names: Vec<&str> = (0..snake_count)
                .map(|i| if i == 0 { "A" } else { "B" })
                .collect();
            let mut cfg = config_for_mode((gametype, Some(map_id)), &urls, &names);
            cfg.royale_shrink = shrink;
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) =
                reconstruct_map_game(cfg.seed, map, &cfg, &names).expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(
                &format!("{gametype}+{map_id}"),
                &out,
                &log,
                &outcome,
                &driven,
            );
        }

        // The wrapped arcade_maze row (DEV-2814) at the map's one fixed
        // size, 19x21 — set on the `PlayArgs` before `validate`
        // (`config_for_mode` is square-only through its callers).
        {
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..2).map(|_| server.uri()).collect();
            let args = PlayArgs {
                urls: urls.clone(),
                names: vec!["A".into(), "B".into()],
                gametype: "wrapped".into(),
                map: Some("arcade_maze".into()),
                seed: Some(42),
                width: 19,
                height: 21,
                ..base_args()
            };
            let mut cfg = validate(&args, false).expect("valid config");
            cfg.output_path = Some("out.jsonl".into());
            cfg.royale_shrink = 25;
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map("arcade_maze").unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop("wrapped+arcade_maze", &out, &log, &outcome, &driven);
        }

        // The lg rivers map at its own size (19x19): the same proof with
        // a width override — this is the proof that the CLI runs rivers
        // food through the post hook (not `spawn_food`, whose food lands
        // on rivers) at a non-11x11 size.
        for (map_id, size) in [("hz_rivers_bridges_lg", 19), ("hz_rivers_bridges_xl", 25)] {
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.width = size;
            cfg.height = size;
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);
        }

        // The islands lg map at its own size with a full 16-snake game —
        // the player-ceiling case through the real `run_game` path (the
        // map's own start positions, the post hook's food).
        {
            let map_id = "hz_islands_bridges_lg";
            let server = square_walk_server().await;
            let urls: Vec<String> = (0..16).map(|_| server.uri()).collect();
            let names: Vec<&str> = (0..16).map(|i| BOXED_NAMES[i]).collect();
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &names);
            cfg.width = 19;
            cfg.height = 19;
            cfg.timeout_ms = 2000; // 16 concurrent move connections under load
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) =
                reconstruct_map_game(cfg.seed, map, &cfg, &names).expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            assert_eq!(snake_ids.len(), 16);
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);
        }

        // The hazard-pits map (DEV-2794) at 11x11 through the real
        // `run_game` path: `max_turns` 27 crosses the first pit fill at
        // `post(25)` (frame 26 carries exactly 21 hazards — asserted
        // below, scoped to this row; a run that stops earlier fails
        // loudly instead of passing vacuously).
        {
            let map_id = "hz_hazard_pits";
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.seed = HAZARD_PITS_SEED;
            cfg.max_turns = Some(27);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);

            let frames = parse_play_frames(&out);
            let frame26 = frames
                .iter()
                .find(|f| f["turn"].as_i64() == Some(26))
                .unwrap_or_else(|| {
                    panic!(
                        "{map_id}: no frame at turn 26 — the run stopped early \
                         (final turn {})",
                        outcome.final_turn
                    )
                });
            assert_eq!(
                frame26["board"]["hazards"].as_array().unwrap().len(),
                21,
                "{map_id} frame 26: the first pit fill"
            );
        }

        // The growing hazard map (DEV-2793) at 11x11 through the real
        // `run_game` path, with per-row settings that keep the game
        // alive to the 40-turn cap: hazard damage 0, no chance spawns,
        // no minimum food (health decays 1/turn and 40 < 100, so the
        // tail-chasing snakes survive whatever the seed; at most one
        // setup-food meal per snake is survivable). The cap crosses
        // grow-box steps 13/25/37 — the event check below asserts the
        // hazard count strictly grows at each listed frame, so an
        // early stop can't pass vacuously.
        {
            let map_id = "hz_grow_box";
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.settings = StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 0,
            };
            cfg.max_turns = Some(40);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);

            // Event coverage: the on-board hazard count strictly grows
            // at every listed frame (1 = the start point; 13/25/37 = the
            // first three growth steps).
            let frames = parse_play_frames(&out);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{map_id}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            for (after, before) in [(1, 0), (13, 12), (25, 24), (37, 36)] {
                assert!(
                    count(after) > count(before),
                    "{map_id} frames {before}→{after}: hazard count {} did not grow \
                     (the frames-equal-frames check alone could pass vacuously \
                     if both loops stopped early)",
                    count(before)
                );
            }
        }

        // The expanding hazard maps (DEV-2815) and the dynamic hazard
        // maps (DEV-2792) at 11x11 through the real `run_game` path,
        // with the same per-row settings that keep the game alive to
        // the 40-turn cap (damage 0, no chance spawns, no minimum food
        // — health decays 1/turn and 40 < 100). The event checks:
        // expand_box grows at frames 1 and 21 ONLY (frame 41 does not
        // exist under `max_turns` 40 — do not add a 41 assertion);
        // expand_scatter grows at 1, 3, 5, 7; the spiral grows at every
        // spawn turn 3, 6, …, 39 (13 pairs); the scatter at every spawn
        // turn 2, 4, …, 40 (20 pairs). On 11x11 both dynamic maps'
        // cells up to turn 40 are on-board (the spiral starts in
        // [3,7]², so ring 1 sits in [1,9]²), so every listed spawn
        // turn's hazard count grows — the CLI-level proof that the
        // hooks fire mid-game, not only at the first spawn.
        let spiral_steps: Vec<(i64, i64)> = (1..=13).map(|i| (3 * i, 3 * i - 1)).collect();
        let scatter_steps: Vec<(i64, i64)> = (1..=20).map(|i| (2 * i, 2 * i - 1)).collect();
        for (map_id, steps) in [
            ("hz_expand_box", [(1i64, 0i64), (21, 20)].as_slice()),
            (
                "hz_expand_scatter",
                [(1i64, 0i64), (3, 2), (5, 4), (7, 6)].as_slice(),
            ),
            ("hz_spiral", spiral_steps.as_slice()),
            ("hz_scatter", scatter_steps.as_slice()),
        ] {
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.settings = StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 0,
            };
            cfg.max_turns = Some(40);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);

            // Event coverage: the on-board hazard count strictly grows
            // at every listed frame.
            let frames = parse_play_frames(&out);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{map_id}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            for &(after, before) in steps {
                assert!(
                    count(after) > count(before),
                    "{map_id} frames {before}→{after}: hazard count {} did not grow \
                     (the frames-equal-frames check alone could pass vacuously \
                     if both loops stopped early)",
                    count(before)
                );
            }
        }

        // The healing pools map (DEV-2795) at 11x11 through the real
        // `run_game` path, with its own settings — healing damage −10,
        // no food (0/0, the loop's survival setting: the same seed and
        // the same standard setup give the same snakes the DEV-2815
        // rows survive 40 turns with), and `royale_shrink = 5` so two
        // removals land inside `max_turns = 25` (post-turns 5 and 10 →
        // frames 6 and 11). `reconstruct_map_game` reads
        // `cfg.settings`/`cfg.royale_shrink`, so both sides get them.
        {
            let map_id = "healing_pools";
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.royale_shrink = 5;
            cfg.settings = StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: -10,
            };
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);

            // Event coverage: the run reaches the turn limit, and the
            // pools come off exactly on the post-turn 5/10 schedule —
            // this proves the CLI's post hook ran the removal AND that
            // the seed reached the removal draw (a run that stops
            // early fails here, not vacuously).
            assert_eq!(outcome.final_turn, 25, "{map_id}: stopped early");
            let frames = parse_play_frames(&out);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{map_id}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            for turn in 0..=25 {
                let expected = if turn <= 5 {
                    2
                } else if turn <= 10 {
                    1
                } else {
                    0
                };
                assert_eq!(
                    count(turn),
                    expected,
                    "{map_id} frame {turn}: the pool removal schedule (post 5, post 10)"
                );
            }
        }

        // The sinkholes map (DEV-2796) at 11x11 through the real
        // `run_game` path, with the loop-survival settings (food 0/0,
        // damage 0 — health decays 1/turn and 25 < 100) and
        // `royale_shrink = 3`, so the full spread lands inside
        // `max_turns = 25`: layers at frames 2, 5, 8, 11, 14; nothing
        // grows after 14 (maxRings 5, the last ring never drawn). The
        // exact per-frame counts are asserted (11x11 never clips, so
        // on-board = raw), scoped to this row.
        {
            let map_id = "sinkholes";
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.royale_shrink = 3;
            cfg.settings = StandardSettings {
                food_spawn_chance: 0,
                minimum_food: 0,
                hazard_damage_per_turn: 0,
            };
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);

            // Event coverage: the exact per-frame on-board hazard
            // counts — 0 at frames 0–1, 1 (the centre) at 2–4, 6 at
            // 5–7, 27 at 8–10, 72 at 11–13, 149 from 14 on (the full
            // spread; nothing grows past frame 14).
            assert_eq!(outcome.final_turn, 25, "{map_id}: stopped early");
            let frames = parse_play_frames(&out);
            let count = |turn: i64| -> usize {
                frames
                    .iter()
                    .find(|f| f["turn"].as_i64() == Some(turn))
                    .unwrap_or_else(|| panic!("{map_id}: no frame at turn {turn}"))
                    ["board"]["hazards"]
                    .as_array()
                    .unwrap()
                    .len()
            };
            let expected = |turn: i64| -> usize {
                match turn {
                    0..=1 => 0,
                    2..=4 => 1,
                    5..=7 => 6,
                    8..=10 => 27,
                    11..=13 => 72,
                    _ => 149,
                }
            };
            for turn in 0..=25 {
                assert_eq!(
                    count(turn),
                    expected(turn),
                    "{map_id} frame {turn}: the stacked growth schedule (shrink 3)"
                );
            }
        }

        // The castle_wall maps (DEV-2148) at their own sizes through the
        // real `run_game` path: the map's own post hook is the only food
        // source (nothing before turn 11, one per turn, the cap), so the
        // frames match the independently driven hook loop only if the
        // CLI never routes map games through the engine's `spawn_food`
        // (whose food would land from turn 1 and ignore the cap).
        for (map_id, size) in [
            ("hz_castle_wall", 11),
            ("hz_castle_wall_lg", 19),
            ("hz_castle_wall_xl", 25),
        ] {
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.width = size;
            cfg.height = size;
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);
        }

        // The solo_maze map (DEV-2800) at 11x11 with ONE snake through
        // the real `run_game` path: the map's own post hook is the only
        // food source and the only level-up trigger (no food → a bigger
        // maze), so the frames match the independently driven hook loop
        // only if the CLI never routes map games through the engine's
        // `spawn_food` (whose food would land from turn 1 and prevent
        // every level-up). Default settings: the square-walking snake
        // crosses maze walls at 14 damage a turn, so the game ends early
        // — self-consistency of both loops is what is asserted, exactly
        // like the castle medium/lg rows.
        {
            let map_id = "solo_maze";
            let server = square_walk_server().await;
            let urls = vec![server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A"]);
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) =
                reconstruct_map_game(cfg.seed, map, &cfg, &["A"]).expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            assert_eq!(snake_ids.len(), 1);
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);
        }

        // The arcade_maze map (DEV-2799) at its own 19x21 through the
        // real `run_game` path — the first non-square map row: the
        // map's own post hook is the only food source, so the frames
        // match the independently driven hook loop only if the CLI
        // never routes map games through the engine's `spawn_food`
        // (whose food would land from turn 1) and keeps width 19 and
        // height 21 everywhere. Default settings: the square-walking
        // snakes cross maze walls at 14 damage a turn, so the game may
        // end around turn 22 — self-consistency of both loops is what
        // is asserted, exactly like the castle medium/lg rows.
        {
            let map_id = "arcade_maze";
            let server = square_walk_server().await;
            let urls = vec![server.uri(), server.uri()];
            let mut cfg = config_for_mode(("standard", Some(map_id)), &urls, &["A", "B"]);
            cfg.width = 19;
            cfg.height = 21;
            cfg.max_turns = Some(25);
            let (out, log, outcome) = run_with_output(&cfg).await;

            let map = rules::maps::get_map(map_id).unwrap();
            let (mut game, map_settings) = reconstruct_map_game(cfg.seed, map, &cfg, &["A", "B"])
                .expect("reconstruction builds");
            let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
            let driven = drive_hook_loop_independently(
                &mut game,
                map,
                &map_settings,
                &snake_ids,
                cfg.max_turns,
            )
            .expect("independent loop runs");
            assert_frames_match_driven_loop(map_id, &out, &log, &outcome, &driven);
        }

        // The probe row through the private seam (an unregistered map).
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", None), &urls, &["A", "B"]);
        cfg.settings = StandardSettings {
            food_spawn_chance: 100,
            minimum_food: 5,
            hazard_damage_per_turn: 0,
        };
        cfg.max_turns = Some(12);
        let client = SnakeHttpClient::new(cfg.timeout_ms, false);
        let mut out = Vec::new();
        let mut log = Vec::new();
        let mut board = Vec::new();
        let outcome = run_game_on_map(
            &cfg,
            Some(&CLI_PROBE),
            &client,
            Some(&mut out),
            &mut log,
            &mut board,
        )
        .await
        .expect("game runs");

        let (mut game, map_settings) =
            reconstruct_map_game(cfg.seed, &CLI_PROBE, &cfg, &["A", "B"])
                .expect("reconstruction builds");
        let snake_ids: Vec<String> = game.board.snakes.iter().map(|s| s.id.clone()).collect();
        let driven = drive_hook_loop_independently(
            &mut game,
            &CLI_PROBE,
            &map_settings,
            &snake_ids,
            cfg.max_turns,
        )
        .expect("independent loop runs");
        assert_frames_match_driven_loop("test_cli_probe", &out, &log, &outcome, &driven);
    }

    /// §4's board-content projection: a [`BoardSnapshot`] with the
    /// seed-derived snake ids dropped — two seeds draw different ids
    /// (`you.id`, `board.snakes[].id`, `game.id`), so a raw comparison
    /// passes no matter what the map's RNG got. `latency` is dropped
    /// with everything else not board content, matching the existing
    /// replay test's strip convention.
    #[derive(Debug, PartialEq, Eq)]
    struct BoardProjection {
        turn: i64,
        food: Vec<Cell>,
        hazards: Vec<Cell>,
        snakes: Vec<(i64, Vec<Cell>)>,
    }

    impl From<BoardSnapshot> for BoardProjection {
        fn from(s: BoardSnapshot) -> Self {
            BoardProjection {
                turn: s.turn,
                food: s.food,
                hazards: s.hazards,
                snakes: s.snakes.into_iter().map(|s| (s.health, s.body)).collect(),
            }
        }
    }

    /// Two seeds produce different boards for a map game (projected to
    /// board content — raw frames carry `you.id`, `board.snakes[].id`
    /// and `game.id`, all drawn from the game seed, so raw comparison
    /// passes no matter what the map's RNG got; the projection drops
    /// exactly those fields, and `latency` with them). Together with
    /// `cli_map_frames_match_independently_driven_hook_loop` this pins
    /// "a seeded `MapRand` from the game seed".
    #[tokio::test]
    async fn map_games_with_different_seeds_differ() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg_a = config_for_mode(("standard", Some("hz_columns")), &urls, &["A", "B"]);
        cfg_a.max_turns = Some(25);
        let mut cfg_b = config_for_mode(("standard", Some("hz_columns")), &urls, &["A", "B"]);
        cfg_b.seed = 43; // `PlayConfig.seed` is a plain `pub i64`
        cfg_b.max_turns = Some(25);

        let (out_a, log_a, _outcome_a) = run_with_output(&cfg_a).await;
        let (out_b, log_b, _outcome_b) = run_with_output(&cfg_b).await;
        assert_no_client_warnings(&log_a, "seed 42");
        assert_no_client_warnings(&log_b, "seed 43");

        let project = |out: &[u8]| {
            parse_play_frames(out)
                .iter()
                .map(|frame| frame_snapshot(frame).into())
                .collect::<Vec<BoardProjection>>()
        };

        let frames_a = project(&out_a);
        let frames_b = project(&out_b);
        assert_ne!(
            frames_a, frames_b,
            "seeds 42 and 43 produced identical hz_columns boards"
        );
    }

    /// A map game's wire: `game.map` is the map id, the ruleset pair is
    /// standard/cli, and the static hazards ride every board frame —
    /// frame 0's 32-point ring (with (1,1)/(9,9), without (0,0)/(5,5))
    /// equals every later frame's (static end-to-end).
    #[tokio::test]
    async fn hz_map_games_send_the_map_and_static_hazards_on_the_wire() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("hz_inner_wall")), &urls, &["A", "B"]);
        cfg.max_turns = Some(30); // bound the run within the mocked turns
        let (out, _log, outcome) = run_with_output(&cfg).await;

        assert!(outcome.final_turn >= 1, "{outcome:?}");
        let frames = parse_play_frames(&out);
        assert!(frames.len() >= 2, "no board frames written");

        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame["game"]["map"], "hz_inner_wall", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["name"], "standard", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["version"], "cli", "frame {i}");
        }

        let hazards = |frame: &serde_json::Value| -> Vec<(i64, i64)> {
            frame["board"]["hazards"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect()
        };
        let first = hazards(&frames[0]);
        assert_eq!(first.len(), 32);
        assert!(first.contains(&(1, 1)));
        assert!(first.contains(&(9, 9)));
        assert!(!first.contains(&(0, 0)));
        assert!(!first.contains(&(5, 5)));
        for (i, frame) in frames.iter().enumerate().skip(1) {
            assert_eq!(hazards(frame), first, "frame {i}: static hazards mutated");
        }
    }

    /// DEV-2799: an `arcade_maze` game's exported frames keep width 19
    /// and height 21 (never swapped) — the first non-square map. Every
    /// frame's `board.width`/`board.height` pair, the wire map id and
    /// ruleset, and the full 187-point hazard list in Go's order (all
    /// on-board: a swapped board would drop y=20 from the wire view
    /// and the count check would catch it). The clean-transport checks
    /// run first: a mock whose routing branch never fired makes any
    /// frame comparison vacuous.
    #[tokio::test]
    async fn arcade_maze_output_frames_keep_19_by_21() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("arcade_maze")), &urls, &["A", "B"]);
        cfg.width = 19;
        cfg.height = 21;
        cfg.max_turns = Some(10);
        let (out, log, outcome) = run_with_output(&cfg).await;

        // A broken mock route (fallback moves, decode warnings) makes
        // the frame comparison below vacuous — check it first.
        let log_text = String::from_utf8(log.to_vec()).expect("log is utf-8");
        for forbidden in [
            "Request to ",
            "Got non-ok status code from",
            "Failed to decode JSON from",
        ] {
            assert!(
                !log_text.contains(forbidden),
                "the log carries {forbidden:?}"
            );
        }

        let expected: Vec<(i64, i64)> = rules::maps::arcade_maze::arcade_maze_hazards()
            .iter()
            .map(|p| (p.x as i64, p.y as i64))
            .collect();
        let frames = parse_play_frames(&out);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame["board"]["width"], 19, "frame {i}: width");
            assert_eq!(frame["board"]["height"], 21, "frame {i}: height");
            assert_eq!(
                frame["game"]["map"], "arcade_maze",
                "frame {i}: the wire map"
            );
            assert_eq!(
                frame["game"]["ruleset"]["name"], "standard",
                "frame {i}: the wire ruleset"
            );
            let hazards: Vec<(i64, i64)> = frame["board"]["hazards"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect();
            assert_eq!(
                hazards, expected,
                "frame {i}: the hazard list in Go's order"
            );
            assert!(hazards.contains(&(0, 20)), "frame {i}: (0,20) present");
            assert!(hazards.contains(&(18, 0)), "frame {i}: (18,0) present");
            for (x, y) in &hazards {
                assert!(
                    *x < 19 && *y < 21,
                    "frame {i}: hazard ({x},{y}) off the 19x21 board"
                );
            }
        }

        assert!(outcome.final_turn >= 1, "{outcome:?}");
        assert_eq!(
            frames.len(),
            outcome.final_turn as usize + 1,
            "frame count = final turn + 1"
        );
    }

    /// A dynamic map game's wire (DEV-2792): `game.map` is the map id
    /// on every frame, the ruleset pair is standard/cli, the turn-3
    /// frame carries the first spiral hazard, and a LATER frame
    /// carries strictly more hazards than turn 3 — the growth event
    /// actually happened on the wire (the deliberate contrast with
    /// the static test above, whose hazards are equal across frames).
    #[tokio::test]
    async fn hz_dynamic_map_games_send_growing_hazards_on_the_wire() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("hz_spiral")), &urls, &["A", "B"]);
        cfg.max_turns = Some(25);
        let (out, _log, outcome) = run_with_output(&cfg).await;

        assert!(outcome.final_turn >= 3, "{outcome:?}");
        let frames = parse_play_frames(&out);
        assert!(frames.len() >= 2, "no board frames written");

        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame["game"]["map"], "hz_spiral", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["name"], "standard", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["version"], "cli", "frame {i}");
        }

        let count = |turn: i64| -> usize {
            frames
                .iter()
                .find(|f| f["turn"].as_i64() == Some(turn))
                .unwrap_or_else(|| {
                    panic!(
                        "no frame at turn {turn} (final turn {})",
                        outcome.final_turn
                    )
                })["board"]["hazards"]
                .as_array()
                .unwrap()
                .len()
        };
        let first = count(3);
        assert!(
            first >= 1,
            "turn 3: the first spiral hazard must be on the wire"
        );
        assert!(
            frames.iter().any(|f| {
                f["turn"].as_i64().is_some_and(|t| t > 3)
                    && f["board"]["hazards"]
                        .as_array()
                        .is_some_and(|h| h.len() > first)
            }),
            "no later frame carries more hazards than turn 3 — the growth event \
             did not happen on the wire"
        );
    }

    /// The scatter's first hazard lands exactly on turn 2 (DEV-2792):
    /// the turn-1 frame is clean and the turn-2 frame carries exactly
    /// one hazard — the schedule, on the wire.
    #[tokio::test]
    async fn hz_scatter_first_hazard_lands_on_turn_2() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("hz_scatter")), &urls, &["A", "B"]);
        cfg.max_turns = Some(4);
        let (out, _log, outcome) = run_with_output(&cfg).await;

        assert!(outcome.final_turn >= 2, "{outcome:?}");
        let frames = parse_play_frames(&out);
        let count = |turn: i64| -> usize {
            frames
                .iter()
                .find(|f| f["turn"].as_i64() == Some(turn))
                .unwrap_or_else(|| {
                    panic!(
                        "no frame at turn {turn} (final turn {})",
                        outcome.final_turn
                    )
                })["board"]["hazards"]
                .as_array()
                .unwrap()
                .len()
        };
        assert_eq!(count(1), 0, "turn 1: no hazards before the first spawn");
        assert_eq!(count(2), 1, "turn 2: exactly one hazard");
    }

    /// A rivers map game's wire (DEV-2797): `game.map` is the map id on
    /// every frame, every frame's `board.hazards` equals Go's 17-point
    /// medium list **in order** (the wire order is Go's listed order),
    /// and no frame's `board.food` intersects `board.hazards` — the
    /// proof that the CLI runs rivers food through the post hook and
    /// not through the engine's `spawn_food` (whose food lands on
    /// rivers).
    #[tokio::test]
    async fn rivers_map_games_send_go_hazards_in_order_and_food_off_the_rivers() {
        // Go's `riversAndBridgesMediumHazards`, in listed order.
        const GO_MEDIUM_HAZARDS: [(i64, i64); 17] = [
            (5, 10),
            (5, 9),
            (5, 7),
            (5, 6),
            (5, 5),
            (5, 4),
            (5, 3),
            (5, 0),
            (5, 1),
            (6, 5),
            (7, 5),
            (9, 5),
            (10, 5),
            (4, 5),
            (3, 5),
            (1, 5),
            (0, 5),
        ];

        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        // Chance 100: a spawn attempt every turn — any `spawn_food` leak
        // would put food on a river within 25 turns.
        let mut cfg = config_for_mode(("standard", Some("hz_rivers_bridges")), &urls, &["A", "B"]);
        cfg.settings = StandardSettings {
            food_spawn_chance: 100,
            minimum_food: 0,
            hazard_damage_per_turn: 0,
        };
        cfg.max_turns = Some(25);
        let (out, log, outcome) = run_with_output(&cfg).await;
        assert_no_client_warnings(&log, "rivers wire");
        assert!(outcome.final_turn >= 1, "{outcome:?}");

        let frames = parse_play_frames(&out);
        assert!(frames.len() >= 2, "no board frames written");
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame["game"]["map"], "hz_rivers_bridges", "frame {i}");
            let hazards: Vec<(i64, i64)> = frame["board"]["hazards"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect();
            assert_eq!(hazards.as_slice(), &GO_MEDIUM_HAZARDS, "frame {i}");

            let food: Vec<(i64, i64)> = frame["board"]["food"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect();
            for p in &food {
                assert!(
                    !GO_MEDIUM_HAZARDS.contains(p),
                    "frame {i}: food {p:?} spawned on a hazard — the engine's \
                     spawn_food ran instead of the map hook"
                );
            }
        }

        // Non-vacuity: the run actually spawned post-hook food (the
        // hazard-excluding spawns accumulate under chance 100).
        let last_food = frames.last().unwrap()["board"]["food"]
            .as_array()
            .unwrap()
            .len();
        assert!(last_food > 2, "no post-hook food spawned in 25 turns");
    }

    /// An islands map game's wire (DEV-2798): `game.map` is the map id on
    /// every frame, every frame's `board.hazards` equals Go's 37-point
    /// medium list **in order** (the wire order is Go's listed order),
    /// static end-to-end, and no frame's `board.food` intersects
    /// `board.hazards` — the proof that the CLI runs islands food through
    /// the post hook and not through the engine's `spawn_food` (whose
    /// food lands on the edge rivers/centre lake).
    #[tokio::test]
    async fn islands_map_games_send_the_map_and_hazards_on_the_wire() {
        // Go's `islandsAndBridgesMediumHazards`, in listed order.
        const GO_ISLANDS_MEDIUM_HAZARDS: [(i64, i64); 37] = [
            (5, 10),
            (5, 9),
            (5, 7),
            (5, 6),
            (5, 5),
            (5, 4),
            (5, 3),
            (5, 0),
            (5, 1),
            (6, 5),
            (7, 5),
            (9, 5),
            (10, 5),
            (4, 5),
            (3, 5),
            (1, 5),
            (0, 5),
            (1, 10),
            (9, 10),
            (1, 0),
            (9, 0),
            (10, 1),
            (10, 0),
            (10, 10),
            (10, 9),
            (0, 10),
            (0, 9),
            (0, 1),
            (0, 0),
            (0, 6),
            (0, 4),
            (10, 6),
            (10, 4),
            (6, 10),
            (4, 10),
            (6, 0),
            (4, 0),
        ];

        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        // Chance 100: a spawn attempt every turn — any `spawn_food` leak
        // would put food on a river within 25 turns.
        let mut cfg = config_for_mode(("standard", Some("hz_islands_bridges")), &urls, &["A", "B"]);
        cfg.settings = StandardSettings {
            food_spawn_chance: 100,
            minimum_food: 0,
            hazard_damage_per_turn: 0,
        };
        cfg.max_turns = Some(25);
        let (out, log, outcome) = run_with_output(&cfg).await;
        assert_no_client_warnings(&log, "islands wire");
        assert!(outcome.final_turn >= 1, "{outcome:?}");

        let frames = parse_play_frames(&out);
        assert!(frames.len() >= 2, "no board frames written");
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame["game"]["map"], "hz_islands_bridges", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["name"], "standard", "frame {i}");

            let hazards: Vec<(i64, i64)> = frame["board"]["hazards"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect();
            assert_eq!(hazards.as_slice(), &GO_ISLANDS_MEDIUM_HAZARDS, "frame {i}");

            let food: Vec<(i64, i64)> = frame["board"]["food"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect();
            for p in &food {
                assert!(
                    !GO_ISLANDS_MEDIUM_HAZARDS.contains(p),
                    "frame {i}: food {p:?} spawned on a hazard — the engine's \
                     spawn_food ran instead of the map hook"
                );
            }
        }

        // Non-vacuity: the run actually spawned post-hook food (the
        // hazard-excluding spawns accumulate under chance 100).
        let last_food = frames.last().unwrap()["board"]["food"]
            .as_array()
            .unwrap()
            .len();
        assert!(last_food > 2, "no post-hook food spawned in 25 turns");
    }

    /// A hazard-pits map game's wire (DEV-2794): `game.map` and the
    /// ruleset pair on every frame, and the pit CYCLE rides the board —
    /// empty hazards at turn 3, exactly 21 at turn 4 (the first fill,
    /// `post(3)` under shrink 3), 0 at turn 22 (the drain), with every
    /// filled frame's hazard multiset uniformly stacked (every distinct
    /// cell the same number of times). `final_turn == 26` pins that the
    /// run covered a fill, the cap, a drain and the wrap.
    #[tokio::test]
    async fn hz_hazard_pits_sends_the_pit_cycle_on_the_wire() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("hz_hazard_pits")), &urls, &["A", "B"]);
        cfg.seed = HAZARD_PITS_SEED;
        cfg.royale_shrink = 3;
        cfg.max_turns = Some(26);
        let (out, log, outcome) = run_with_output(&cfg).await;
        assert_no_client_warnings(&log, "hazard_pits wire");

        let frames = parse_play_frames(&out);
        assert!(frames.len() >= 2, "no board frames written");
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame["game"]["map"], "hz_hazard_pits", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["name"], "standard", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["version"], "cli", "frame {i}");
        }

        let hazards = |frame: &serde_json::Value| -> Vec<(i64, i64)> {
            frame["board"]["hazards"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect()
        };
        let frame_at = |turn: i64| -> serde_json::Value {
            frames
                .iter()
                .find(|f| f["turn"].as_i64() == Some(turn))
                .unwrap_or_else(|| panic!("no frame at turn {turn} (final {})", outcome.final_turn))
                .clone()
        };

        // The first fill: empty through turn 3, 21 at turn 4.
        assert!(
            hazards(&frame_at(3)).is_empty(),
            "turn 3: pits not yet filled"
        );
        assert_eq!(hazards(&frame_at(4)).len(), 21, "turn 4: the first fill");
        // The drain: 0 at turn 22.
        assert!(hazards(&frame_at(22)).is_empty(), "turn 22: the drain");

        // Uniform stacking: in every filled frame, each distinct cell
        // appears the same number of times (1-4 layers, never mixed).
        for (i, frame) in frames.iter().enumerate() {
            let cells = hazards(frame);
            if cells.is_empty() {
                continue;
            }
            let mut counts: std::collections::BTreeMap<(i64, i64), usize> =
                std::collections::BTreeMap::new();
            for c in &cells {
                *counts.entry(*c).or_insert(0) += 1;
            }
            let layers = *counts.values().next().unwrap();
            assert_eq!(
                cells.len(),
                21 * layers,
                "frame {i}: {layers}-layer uniform stack over 21 cells"
            );
            assert!(
                counts.values().all(|&c| c == layers),
                "frame {i}: non-uniform stacking {counts:?}"
            );
        }

        // The run covered the whole cycle shape, not just the fill.
        assert_eq!(outcome.final_turn, 26, "{outcome:?}");
    }

    /// The healing pools removal is seed-replayable and periodic
    /// (DEV-2795): two runs of the same seed produce identical frames
    /// (the Rust port draws the removal index from the map's seeded
    /// source — Go's unseeded global `math/rand` can't offer this),
    /// and on 19x19 with `royale_shrink = 3` the four pools come off
    /// exactly at post-turns 3, 6, 9 and 12 — the per-frame count list
    /// [4,4,4,4,3,3,3,2,2,2,1,1,1,0,0] pins `Turn % shrink` keyed off
    /// the PRE-increment turn (an off-by-one gives [4,4,4,3,…]) and
    /// the CLI-level wiring of `--shrinkEveryNTurns` into
    /// `MapSettings`. The list over turns 0..=14 doubles as the
    /// liveness assert: a game that ends early fails it, which is the
    /// intended behaviour, not a flake (the CYCLE walk chases the
    /// tail forever in Standard; only hunger at ~turn 100 ends it).
    #[tokio::test]
    async fn healing_pools_pool_removal_is_seed_replayable_and_periodic() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("healing_pools")), &urls, &["A", "B"]);
        cfg.seed = HEALING_POOLS_SEED;
        cfg.width = 19;
        cfg.height = 19;
        cfg.royale_shrink = 3;
        cfg.settings.hazard_damage_per_turn = -10;
        cfg.max_turns = Some(14);

        let (out1, log1, o1) = run_with_output(&cfg).await;
        let (out2, log2, o2) = run_with_output(&cfg).await;

        assert_eq!(o1.final_turn, o2.final_turn);
        assert_eq!(
            strip_latency(&out1),
            strip_latency(&out2),
            "same seed, same removal draws: the frames must be identical"
        );

        // Inline, NOT `assert_no_client_warnings`: this test needs the
        // wider warning list — `Failed to decode JSON from` is the
        // exact warning a mock whose `/move` branch never fired
        // produces, and one timeout changes the game (the fallback
        // move repeats the snake's last direction), so a same-seed
        // frame comparison only means anything with zero timeouts on
        // both runs.
        for (log, run) in [(&log1, "run 1"), (&log2, "run 2")] {
            let text = String::from_utf8(log.to_vec()).expect("log is utf-8");
            let warned: Vec<&str> = text
                .lines()
                .filter(|l| {
                    l.starts_with("Request to ")
                        || l.starts_with("Got non-ok status code from")
                        || l.starts_with("Failed to decode JSON from")
                })
                .collect();
            assert!(
                warned.is_empty(),
                "healing_pools {run}: client warning lines — a mock problem, \
                 not a board diff: {warned:?}"
            );
        }

        // The periodic schedule, every frame.
        assert_eq!(o1.final_turn, 14, "{o1:?}: the game ended early");
        let frames = parse_play_frames(&out1);
        let expected_counts = [4, 4, 4, 4, 3, 3, 3, 2, 2, 2, 1, 1, 1, 0, 0];
        for (turn, expected) in (0..=14).zip(expected_counts) {
            let frame = frames
                .iter()
                .find(|f| f["turn"].as_i64() == Some(turn as i64))
                .unwrap_or_else(|| panic!("no frame at turn {turn} (final {o1:?})"));
            let actual = frame["board"]["hazards"].as_array().unwrap().len();
            assert_eq!(
                actual, expected as usize,
                "turn {turn}: pool count (removals at post 3, 6, 9, 12)"
            );
        }
    }

    /// DEV-2148: a castle_wall map game's wire — `game.map` is the map
    /// id, the ruleset pair is standard/cli, the first frame's hazards
    /// are exactly Go's 28-entry list in Go's order (duplicates
    /// included) and never change (the static wall end-to-end), no
    /// frame with `turn <= 10` carries food, and at least one frame
    /// with `turn >= 11` does. `minimum_food` is pinned at 5 — a dead
    /// flag for map games (neither the engine's `spawn_food` nor any
    /// minimum top-up runs; castle_wall has no food before turn 11
    /// whatever the flags) — and hazard damage 0 keeps the game live
    /// through turn 25 under any drawn seed.
    #[tokio::test]
    async fn castle_wall_wire_frames_match_the_map() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("hz_castle_wall")), &urls, &["A", "B"]);
        cfg.settings.minimum_food = 5;
        cfg.settings.hazard_damage_per_turn = 0;
        cfg.max_turns = Some(25);
        let (out, log, outcome) = run_with_output(&cfg).await;

        // Zero client warnings — the mock served every request.
        assert_no_client_warnings(&log, "castle_wall wire");
        let log_text = String::from_utf8(log.to_vec()).expect("log is utf-8");
        assert!(
            !log_text.contains("Failed to decode JSON from"),
            "castle_wall wire: a decode failure: {log_text}"
        );

        let frames = parse_play_frames(&out);
        assert!(!frames.is_empty(), "no board frames written");
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame["game"]["map"], "hz_castle_wall", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["name"], "standard", "frame {i}");
            assert_eq!(frame["game"]["ruleset"]["version"], "cli", "frame {i}");
        }

        let hazards = |frame: &serde_json::Value| -> Vec<(i64, i64)> {
            frame["board"]["hazards"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap()))
                .collect()
        };
        let first = hazards(&frames[0]);
        let expected: Vec<(i64, i64)> = rules::maps::castle_wall::hazards("hz_castle_wall")
            .unwrap()
            .iter()
            .map(|p| (p.x as i64, p.y as i64))
            .collect();
        assert_eq!(first.len(), 28, "frame 0: Go's 28-entry hazard list");
        assert_eq!(
            first, expected,
            "frame 0: Go's exact order, duplicates included"
        );
        for (i, frame) in frames.iter().enumerate().skip(1) {
            assert_eq!(hazards(frame), first, "frame {i}: static hazards mutated");
        }

        // Food timing: nothing through turn 10 (the engine's spawn_food
        // would break this on turn 1), food from the turn-10 post hook
        // (frame 11) — and the game must be live there for the
        // assertion to see it.
        assert!(
            outcome.final_turn >= 12,
            "the game must run past frame 12 for the food assertions: {outcome:?}"
        );
        for frame in &frames {
            let turn = frame["turn"].as_i64().unwrap();
            if turn <= 10 {
                assert!(
                    frame["board"]["food"].as_array().unwrap().is_empty(),
                    "frame {turn}: no food before turn 11 (minimum_food 5 is a dead flag)"
                );
            }
        }
        assert!(
            frames.iter().any(|f| {
                f["turn"].as_i64().unwrap() >= 11
                    && !f["board"]["food"].as_array().unwrap().is_empty()
            }),
            "some frame at turn >= 11 must carry food (the map's own hook)"
        );
    }

    /// The sinkholes cadence follows `--shrinkEveryNTurns`, and 0 falls
    /// back to Go's default 10 (the CLI passes the flag for every game
    /// type; the `< 1` guard is royale-only, so both runs are legal
    /// standard games). Damage 0 keeps the walkers alive to the caps.
    /// These are on-board counts, and 11x11 never clips, so they equal
    /// the raw counts.
    #[tokio::test]
    async fn sinkholes_cadence_follows_shrink_every_n_turns() {
        // Run 1: shrink 4 — the centre at frame 2, layers at frames 6
        // and 10 (post-turns 5 and 9).
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("sinkholes")), &urls, &["A", "B"]);
        cfg.royale_shrink = 4;
        cfg.settings.hazard_damage_per_turn = 0;
        cfg.max_turns = Some(12);
        let (out, log, outcome) = run_with_output(&cfg).await;
        assert_no_client_warnings(&log, "sinkholes shrink 4");
        assert_eq!(outcome.final_turn, 12, "{outcome:?}: the game ended early");
        for turn in 0..=12 {
            let expected = match turn {
                0..=1 => 0,
                2..=5 => 1,
                6..=9 => 6,
                _ => 27,
            };
            assert_eq!(
                hazard_count_at(&out, turn),
                expected,
                "shrink 4, frame {turn}: the growth schedule"
            );
        }

        // Run 2: shrink 0 (legal for standard) — cadence 10, the layer
        // at post-turn 11 (frame 12).
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("sinkholes")), &urls, &["A", "B"]);
        cfg.royale_shrink = 0;
        cfg.settings.hazard_damage_per_turn = 0;
        cfg.max_turns = Some(13);
        let (out, log, outcome) = run_with_output(&cfg).await;
        assert_no_client_warnings(&log, "sinkholes shrink 0");
        assert_eq!(outcome.final_turn, 13, "{outcome:?}: the game ended early");
        for turn in 0..=13 {
            let expected = if turn <= 1 {
                0
            } else if turn <= 11 {
                1
            } else {
                6
            };
            assert_eq!(
                hazard_count_at(&out, turn),
                expected,
                "shrink 0 (cadence 10), frame {turn}: the growth schedule"
            );
        }
    }

    /// 5x5 (a size Go runs but its metadata doesn't list): the layers
    /// grow past the board — 149 raw hazards at frame 6, 77 on-board —
    /// and every consumer filters via `on_board_hazards()` while the
    /// engine's raw list keeps them. Run 1 (`-v`) proves the viewmap
    /// renders without panic and its Hazards line stays in bounds;
    /// run 2 (no `-v`) proves the state line counts on-board only (Go
    /// would print the raw 149 there). The raw 149 is counted from a
    /// direct `get_map("sinkholes")` hooks run, pinning both sides of
    /// the filter.
    #[tokio::test]
    async fn sinkholes_off_board_hazards_render_and_export() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", Some("sinkholes")), &urls, &["A", "B"]);
        cfg.width = 5;
        cfg.height = 5;
        cfg.royale_shrink = 1;
        cfg.settings = StandardSettings {
            food_spawn_chance: 0,
            minimum_food: 0,
            hazard_damage_per_turn: 0,
        };
        cfg.max_turns = Some(8);
        // Pinned by a real run (seed 7): both square-walking snakes
        // survive the 8 turns on the randomly-placed 5x5 board (seed
        // 42's walkers die at turn 2 — the placement draw is
        // seed-dependent). If a rules change ever makes this seed die
        // before turn 8, re-pin it — never drop the event asserts.
        cfg.seed = 7;

        // Run 1: `-v`. `run_game` is called directly so the viewmap's
        // board stream (where `render_map` writes, not the log) is
        // captured.
        cfg.view_map = true;
        let client = SnakeHttpClient::new(cfg.timeout_ms, false);
        let mut out = Vec::new();
        let mut log = Vec::new();
        let mut board = Vec::new();
        let outcome = run_game(&cfg, &client, Some(&mut out), &mut log, &mut board)
            .await
            .expect("the -v 5x5 game runs without panic");
        assert_eq!(outcome.final_turn, 8, "{outcome:?}: the game ended early");
        assert_no_client_warnings(&log, "sinkholes 5x5 -v");

        // Every exported frame's hazards are all in-bounds (the
        // wire/export projection filters).
        let frames = parse_play_frames(&out);
        assert!(frames.len() >= 7, "{} frames — need turn 6", frames.len());
        for frame in &frames {
            for h in frame["board"]["hazards"].as_array().unwrap() {
                let (x, y) = (h["x"].as_i64().unwrap(), h["y"].as_i64().unwrap());
                assert!(
                    (0..5).contains(&x) && (0..5).contains(&y),
                    "off-board hazard {h} exported"
                );
            }
        }
        // Frame 6: the exported (filtered) count vs the engine's raw
        // list — 77 vs 149.
        let exported = hazard_count_at(&out, 6);
        assert_eq!(exported, 77, "frame 6: the on-board (exported) count");
        let map = rules::maps::get_map("sinkholes").unwrap();
        let settings = rules::maps::MapSettings {
            standard: cfg.settings.clone(),
            shrink_every_n_turns: cfg.royale_shrink,
            rand: rules::maps::MapRand::Min,
        };
        let mut raw = rules::BoardState {
            turn: 0,
            width: 5,
            height: 5,
            food: vec![],
            snakes: vec![],
            hazards: vec![],
        };
        for turn in 0..=6 {
            raw.turn = turn;
            map.post_update_board(&mut raw, &settings)
                .expect("the hook runs");
        }
        assert_eq!(
            raw.hazards.len(),
            149,
            "frame 6: the raw hazard count (no clipping)"
        );

        // The viewmap for the last turn: a Hazards line exists and
        // every point on it is in bounds (77 points). The line's
        // format is Go's: `Hazards ░: [{x y 0 0} {x y 0 0} …]`.
        let view = String::from_utf8(board.to_vec()).expect("viewmap is utf-8");
        let last_hazards_line = view
            .lines()
            .rfind(|l| l.starts_with("Hazards ░:"))
            .expect("the viewmap must carry a Hazards line");
        let points: Vec<(i64, i64)> = last_hazards_line
            .trim_start_matches("Hazards ░: ")
            .trim_matches(|c| c == '[' || c == ']')
            .split('{')
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                let nums: Vec<&str> = s.trim().trim_end_matches('}').split(' ').collect();
                (
                    nums.first().unwrap().parse().unwrap(),
                    nums.get(1).unwrap().parse().unwrap(),
                )
            })
            .collect();
        assert_eq!(points.len(), 77, "the last viewmap's on-board hazard count");
        for (x, y) in &points {
            assert!(
                (0..5).contains(x) && (0..5).contains(y),
                "off-board point {x},{y} rendered"
            );
        }

        // Run 2: no `-v` — the state line for the turn-6 board ends in
        // `Hazards: 77` (Go would print the raw 149 there).
        let mut cfg = cfg.clone();
        cfg.view_map = false;
        let (out2, log2, outcome2) = run_with_output(&cfg).await;
        assert_eq!(outcome2.final_turn, 8, "{outcome2:?}");
        assert_no_client_warnings(&log2, "sinkholes 5x5 state line");
        assert_eq!(hazard_count_at(&out2, 6), 77);
        let log2 = String::from_utf8(log2.to_vec()).expect("log is utf-8");
        let state6 = log2
            .lines()
            .find(|l| l.starts_with("Turn: 6, "))
            .expect("the turn-6 state line");
        assert!(
            state6.ends_with("Hazards: 77"),
            "the turn-6 state line must count on-board hazards: {state6}"
        );
    }

    /// 12 snakes on 19x19 run (Go never enforces the metadata's
    /// MaxPlayers: 8 — its cap is StandardMap's 16), and 17 is refused
    /// with exactly the standard map's text (equality of both error
    /// strings, never a literal).
    #[tokio::test]
    async fn sinkholes_runs_9_to_16_snakes() {
        // 17 snakes: the two error strings are equal — the refusal is
        // the standard setup's, not a sinkholes-specific gate.
        let seventeen_urls: Vec<String> =
            (0..17).map(|_| "http://127.0.0.1:1".to_string()).collect();
        let seventeen_names: Vec<String> = (0..17).map(|i| format!("S{i}")).collect();
        let args_sinkholes = PlayArgs {
            map: Some("sinkholes".into()),
            urls: seventeen_urls.clone(),
            names: seventeen_names.clone(),
            width: 19,
            height: 19,
            ..base_args()
        };
        let err_sinkholes = validate(&args_sinkholes, false).unwrap_err().to_string();
        let args_standard = PlayArgs {
            urls: seventeen_urls,
            names: seventeen_names,
            width: 19,
            height: 19,
            ..base_args()
        };
        let err_standard = validate(&args_standard, false).unwrap_err().to_string();
        assert_eq!(
            err_sinkholes, err_standard,
            "the 17-snake refusal must be the standard setup's text"
        );

        // 12 snakes run to the turn cap: no 8-player cap was added.
        let server = square_walk_server().await;
        let urls: Vec<String> = (0..12).map(|_| server.uri()).collect();
        let names: Vec<&str> = (0..12).map(|i| BOXED_NAMES[i]).collect();
        let mut cfg = config_for_mode(("standard", Some("sinkholes")), &urls, &names);
        cfg.width = 19;
        cfg.height = 19;
        cfg.timeout_ms = 2000; // 12 concurrent move connections on one mock
        cfg.max_turns = Some(3);
        let (out, log, outcome) = run_with_output(&cfg).await;

        assert_no_client_warnings(&log, "sinkholes 12 snakes");
        assert_eq!(outcome.final_turn, 3, "{outcome:?}: the game ended early");
        let frames = parse_play_frames(&out);
        let frame0 = &frames[0];
        assert_eq!(
            frame0["board"]["snakes"].as_array().unwrap().len(),
            12,
            "every snake on the board at turn 0"
        );
        // The centre appears at frame 2 as usual (the count runs under
        // a 12-snake board).
        let frame2 = frames
            .iter()
            .find(|f| f["turn"].as_i64() == Some(2))
            .expect("frame 2");
        assert_eq!(
            frame2["board"]["hazards"].as_array().unwrap().len(),
            1,
            "frame 2: the centre"
        );
    }

    /// 16 snakes on the islands lg map (DEV-2798, the player ceiling):
    /// frame 0 carries exactly 16 snakes with distinct heads in the
    /// map's 16 start positions (the map's own starts, never general
    /// placement), the game completes, and the transport is clean.
    #[tokio::test]
    async fn sixteen_snakes_islands_lg_game_places_every_snake_in_start_positions() {
        // Go's `islandsAndBridgesLargeStartPositions`, the 16-point union.
        const GO_ISLANDS_LARGE_STARTS: [(i64, i64); 16] = [
            (2, 2),
            (2, 6),
            (6, 2),
            (6, 6),
            (12, 2),
            (16, 2),
            (16, 6),
            (12, 6),
            (16, 16),
            (16, 12),
            (12, 12),
            (12, 16),
            (2, 16),
            (6, 16),
            (6, 12),
            (2, 12),
        ];

        let server = always_up_server().await;
        let urls: Vec<String> = (0..16).map(|_| server.uri()).collect();
        let names: Vec<&str> = BOXED_NAMES.to_vec();
        let mut cfg = config_for_mode(("standard", Some("hz_islands_bridges_lg")), &urls, &names);
        cfg.width = 19;
        cfg.height = 19;
        cfg.timeout_ms = 2000; // 16 concurrent move connections under load
        cfg.max_turns = Some(25);
        let (out, log, outcome) = run_with_output(&cfg).await;

        assert!(outcome.final_turn >= 1, "{outcome:?}");
        assert_no_client_warnings(&log, "islands 16-snake");

        // Turn-0 frame (JSONL line 1; line 0 is the game object): all 16
        // snakes placed, distinct heads, every head a start position.
        let out_text = String::from_utf8(out).unwrap();
        let frame: serde_json::Value =
            serde_json::from_str(out_text.lines().nth(1).unwrap()).unwrap();
        let snakes = frame["board"]["snakes"].as_array().unwrap().clone();
        assert_eq!(snakes.len(), 16, "every snake on the board at turn 0");
        let heads: Vec<(i64, i64)> = snakes
            .iter()
            .map(|s| {
                (
                    s["head"]["x"].as_i64().unwrap(),
                    s["head"]["y"].as_i64().unwrap(),
                )
            })
            .collect();
        let mut distinct_heads = heads.clone();
        distinct_heads.sort();
        distinct_heads.dedup();
        assert_eq!(
            distinct_heads.len(),
            16,
            "heads must be distinct: {heads:?}"
        );
        for head in &heads {
            assert!(
                GO_ISLANDS_LARGE_STARTS.contains(head),
                "head {head:?} not a start position: {heads:?}"
            );
        }
    }

    /// Royale on its own has hazards (arena always does; Go's didn't because
    /// its hazards come from the map).
    #[tokio::test]
    async fn royale_alone_has_hazards() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("royale", None), &urls, &["A", "B"]);
        cfg.royale_shrink = 3;
        let (out, _log, _outcome) = run_with_output(&cfg).await;
        let frames = String::from_utf8(out).unwrap();
        let any_hazards = frames
            .lines()
            .skip(1)
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v.get("board").is_some())
            .any(|v| !v["board"]["hazards"].as_array().unwrap().is_empty());
        assert!(any_hazards, "no Royale frame carried hazards");
    }

    /// Constrictor never spawns food whatever the flags say, while the
    /// settings block still shows the flag values (Go's wire behaviour).
    #[tokio::test]
    async fn constrictor_has_no_food_but_advertises_the_flags() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("constrictor", None), &urls, &["A", "B"]);
        cfg.settings = StandardSettings {
            food_spawn_chance: 100,
            minimum_food: 5,
            hazard_damage_per_turn: 14,
        };
        let (out, _log, _outcome) = run_with_output(&cfg).await;
        let text = String::from_utf8(out).unwrap();
        let mut lines = text.lines();
        let game_line: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        // Line 1 is the bare NestedGame: settings live directly under
        // `ruleset`, with no `game` wrapper.
        let settings = &game_line["ruleset"]["settings"];
        assert_eq!(settings["foodSpawnChance"], 100);
        assert_eq!(settings["minimumFood"], 5);
        for line in lines {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(board) = v.get("board") {
                assert!(
                    board["food"].as_array().unwrap().is_empty(),
                    "constrictor frame carried food: {board}"
                );
            }
        }
    }

    /// `-g wrapped` wraps instead of wall-killing: an always-up snake's
    /// head y-coordinate jumps from 10 (top edge) straight to 0 in
    /// consecutive frames, and the game survives a 30-turn sweep (turn
    /// cap, no death).
    #[tokio::test]
    async fn wrapped_game_wraps_the_head_instead_of_hitting_the_wall() {
        let server = always_up_server().await;
        let mut cfg = config_for_mode(("wrapped", None), &[server.uri()], &["A"]);
        cfg.max_turns = Some(30);
        let (out, _log, outcome) = run_with_output(&cfg).await;

        // Liveness: hitting the turn cap proves the snake never died — an
        // early death would mean the wrap failed.
        assert!(
            outcome.hit_turn_limit,
            "game ended before the 30-turn cap: {outcome:?}"
        );

        let frames = parse_play_frames(&out);
        assert!(!frames.is_empty(), "no board frames written");
        let heads: Vec<i64> = frames
            .iter()
            .filter_map(|v| v["you"]["head"]["y"].as_i64())
            .collect();
        // 11x11: the wrap shows up as a consecutive 10 -> 0 head-y pair
        // (the head leaving the top row reappearing on the bottom row).
        let wrapped = heads.windows(2).any(|w| w[0] == 10 && w[1] == 0);
        assert!(
            wrapped,
            "no consecutive 10 -> 0 head-y pair in {heads:?} — the head never wrapped"
        );
    }

    /// `-g wrapped_constrictor`: no food ever appears on the board, bodies
    /// grow each turn except while the tail is stacked (so the turn-1
    /// frame does not grow — constrictor's stacked-tail skip), and the
    /// wire pair stays (`wrapped_constrictor`, `empty`).
    #[tokio::test]
    async fn wrapped_constrictor_has_no_food_and_grows() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let cfg = config_for_mode(("wrapped_constrictor", None), &urls, &["A", "B"]);
        let (out, _log, _outcome) = run_with_output(&cfg).await;

        let text = String::from_utf8(out.to_vec()).unwrap();
        let mut lines = text.lines();
        let game_line: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        // Line 1 is the bare `NestedGame`: settings live directly under
        // `ruleset`, with no `game` wrapper.
        assert_eq!(game_line["ruleset"]["name"], "wrapped_constrictor");
        assert_eq!(game_line["map"], "empty");

        let frames = parse_play_frames(&out);

        // 1. No food on any frame.
        for frame in &frames {
            assert!(
                frame["board"]["food"].as_array().unwrap().is_empty(),
                "wrapped_constrictor frame carried food: {}",
                frame["board"]["food"]
            );
        }

        // A frame is "live" when `you`'s id appears in that frame's
        // `board.snakes` — eliminated snakes are filtered out of
        // `board.snakes` while `you` itself is always serialized (see
        // `wire.rs`), so `you`'s presence in `board.snakes` is the
        // liveness signal.
        let you_id = frames[0]["you"]["id"].as_str().unwrap().to_string();
        let live: Vec<&serde_json::Value> = frames
            .iter()
            .filter(|v| {
                v["board"]["snakes"]
                    .as_array()
                    .map(|snakes| {
                        snakes
                            .iter()
                            .any(|s| s["id"].as_str() == Some(you_id.as_str()))
                    })
                    .unwrap_or(false)
            })
            .collect();
        // 5. Pin the liveness: turns 0, 1, 2 at minimum. Both CYCLE-walk
        // snakes die by self-collision around turn 4 (deterministic,
        // seed-independent), so live frames are turns 0..=3.
        assert!(
            live.len() >= 3,
            "you lived only {} frames — liveness not established",
            live.len()
        );

        let lengths: Vec<i64> = live
            .iter()
            .filter_map(|v| v["you"]["length"].as_i64())
            .collect();
        // 2. Non-decreasing across all live frames.
        assert!(
            lengths.windows(2).all(|w| w[1] >= w[0]),
            "length regressed: {lengths:?}"
        );
        // 3. No growth on turn 1 (the initial stacked tail).
        assert_eq!(lengths[0], 3, "turn-0 length: {lengths:?}");
        assert_eq!(lengths[1], 3, "no growth on turn 1: {lengths:?}");
        // 4. Strict growth from the second frame (turn 1) onward.
        assert!(
            lengths[1..].windows(2).all(|w| w[1] > w[0]),
            "length stalled after turn 1: {lengths:?}"
        );
    }

    /// A single-snake `-g standard` game runs past turn 0 (the solo
    /// game-over check applies by snake count, like Go's WithSolo).
    #[tokio::test]
    async fn single_snake_standard_runs_past_turn_zero() {
        let server = always_up_server().await;
        let cfg = config_for_mode(("standard", None), &[server.uri()], &["A"]);
        let (_out, log, outcome) = run_with_output(&cfg).await;
        assert!(outcome.final_turn > 0, "ended at turn 0");
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("Turn: 1,"), "no turn-1 state line:\n{log}");
    }

    /// 12 snakes at the default 11x11, through the real `validate()` (the
    /// lifted gate): a full game with every snake placed on the 11x11
    /// distributed candidate grid, and a clean transport — zero
    /// `Request to` warnings (timeouts AND transport errors) and zero
    /// `Failed to decode JSON` lines. A game that "completes" on
    /// fallback moves still exits 0 and looks green; those two asserts
    /// are what make the completion real evidence.
    #[tokio::test]
    async fn twelve_snakes_game_places_every_snake_and_completes() {
        let server = always_up_server().await;
        let urls: Vec<String> = (0..12).map(|_| server.uri()).collect();
        let names: Vec<&str> = std::iter::once("A")
            .chain(std::iter::repeat_n("B", 11))
            .collect();
        let cfg = config_for_mode(("standard", None), &urls, &names);
        let (out, log, outcome) = run_with_output(&cfg).await;

        assert!(outcome.final_turn >= 1, "game never advanced a turn");
        let log = String::from_utf8(log).unwrap();
        let snake_id_lines = log.lines().filter(|l| l.starts_with("Snake ID:")).count();
        assert_eq!(snake_id_lines, 12, "one ping log line per snake");

        // Turn-0 frame (JSONL line 1; line 0 is the game object): every
        // snake is alive, so the live-only listing has all 12, with
        // distinct heads on the 11x11 candidate grid.
        let out_text = String::from_utf8(out).unwrap();
        let frame: serde_json::Value =
            serde_json::from_str(out_text.lines().nth(1).unwrap()).unwrap();
        let snakes = frame["board"]["snakes"].as_array().unwrap().clone();
        assert_eq!(snakes.len(), 12, "every snake on the board at turn 0");
        let heads: Vec<(i64, i64)> = snakes
            .iter()
            .map(|s| {
                (
                    s["head"]["x"].as_i64().unwrap(),
                    s["head"]["y"].as_i64().unwrap(),
                )
            })
            .collect();
        let mut distinct_heads = heads.clone();
        distinct_heads.sort();
        distinct_heads.dedup();
        assert_eq!(
            distinct_heads.len(),
            12,
            "heads must be distinct: {heads:?}"
        );
        for (x, y) in &heads {
            assert!(
                [1, 4, 6, 9].contains(x),
                "head x {x} off the grid: {heads:?}"
            );
            assert!(
                [1, 4, 6, 9].contains(y),
                "head y {y} off the grid: {heads:?}"
            );
        }

        assert!(
            !log.contains("Request to"),
            "move-request warning (timeout or transport error):\n{log}"
        );
        assert!(
            !log.contains("Failed to decode JSON"),
            "decode failure:\n{log}"
        );
    }

    /// A full 19x11 game (2 snakes, non-square — DEV-2789): completes,
    /// clean transport, and the turn-0 JSONL frame carries
    /// `board.width == 19 && board.height == 11` — the end-to-end
    /// anti-swap pin — with 2 distinct heads, both in bounds and on
    /// even squares (random placement).
    #[tokio::test]
    async fn non_square_19x11_game_completes_with_the_right_dims() {
        let server = always_up_server().await;
        let urls: Vec<String> = vec![server.uri(), server.uri()];
        let args = PlayArgs {
            width: 19,
            height: 11,
            urls,
            names: vec!["A".into(), "B".into()],
            seed: Some(42),
            ..base_args()
        };
        let cfg = validate(&args, false).expect("valid config");
        let (out, log, outcome) = run_with_output(&cfg).await;

        assert!(outcome.final_turn >= 1, "game never advanced a turn");
        let log = String::from_utf8(log).unwrap();
        assert!(!log.contains("Request to"), "transport warning:\n{log}");
        assert!(
            !log.contains("Failed to decode JSON"),
            "decode failure:\n{log}"
        );

        let out_text = String::from_utf8(out).unwrap();
        let frame: serde_json::Value =
            serde_json::from_str(out_text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(frame["board"]["width"], 19, "width must come from -W");
        assert_eq!(frame["board"]["height"], 11, "height must come from -H");
        let snakes = frame["board"]["snakes"].as_array().unwrap().clone();
        assert_eq!(snakes.len(), 2);
        let heads: Vec<(i64, i64)> = snakes
            .iter()
            .map(|s| {
                (
                    s["head"]["x"].as_i64().unwrap(),
                    s["head"]["y"].as_i64().unwrap(),
                )
            })
            .collect();
        let mut distinct = heads.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 2, "heads must be distinct: {heads:?}");
        for (x, y) in &heads {
            assert!(
                *x >= 0 && *x < 19 && *y >= 0 && *y < 11,
                "head ({x},{y}) out of bounds on 19x11"
            );
            assert_eq!((x + y) % 2, 0, "random heads sit on even squares");
        }
    }

    /// A full 3x3 game (2 snakes — DEV-2789): completes, frame dims
    /// 3/3, 2 distinct heads within bounds. Random food is one per
    /// snake; on 3x3 with 2 snakes there is always room, so 2 expected
    /// — asserted `>= 1` to stay robust to the fixture's exact pick.
    #[tokio::test]
    async fn tiny_3x3_game_completes() {
        let server = always_up_server().await;
        let urls: Vec<String> = vec![server.uri(), server.uri()];
        let args = PlayArgs {
            width: 3,
            height: 3,
            urls,
            names: vec!["A".into(), "B".into()],
            seed: Some(42),
            ..base_args()
        };
        let cfg = validate(&args, false).expect("valid config");
        let (out, log, outcome) = run_with_output(&cfg).await;

        assert!(outcome.final_turn >= 1, "game never advanced a turn");
        let log = String::from_utf8(log).unwrap();
        assert!(!log.contains("Request to"), "transport warning:\n{log}");
        assert!(
            !log.contains("Failed to decode JSON"),
            "decode failure:\n{log}"
        );

        let out_text = String::from_utf8(out).unwrap();
        let frame: serde_json::Value =
            serde_json::from_str(out_text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(frame["board"]["width"], 3);
        assert_eq!(frame["board"]["height"], 3);
        let snakes = frame["board"]["snakes"].as_array().unwrap().clone();
        assert_eq!(snakes.len(), 2);
        let heads: Vec<(i64, i64)> = snakes
            .iter()
            .map(|s| {
                (
                    s["head"]["x"].as_i64().unwrap(),
                    s["head"]["y"].as_i64().unwrap(),
                )
            })
            .collect();
        let mut distinct = heads.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 2, "heads must be distinct: {heads:?}");
        for (x, y) in &heads {
            assert!(
                *x >= 0 && *x < 3 && *y >= 0 && *y < 3,
                "head ({x},{y}) out of bounds"
            );
        }
        assert!(
            !frame["board"]["food"].as_array().unwrap().is_empty(),
            "random food: at least one"
        );
    }

    /// Same seed, same 19x11 game: identical `--output` content except
    /// the measured `latency` (mirrors
    /// `same_seed_replays_identically_in_every_mode` — the non-square
    /// board doesn't disturb determinism).
    #[tokio::test]
    async fn same_seed_replays_identically_on_non_square_boards() {
        let server = always_up_server().await;
        let urls: Vec<String> = vec![server.uri(), server.uri()];
        let args = PlayArgs {
            width: 19,
            height: 11,
            urls,
            names: vec!["A".into(), "B".into()],
            seed: Some(42),
            ..base_args()
        };
        let cfg = validate(&args, false).expect("valid config");
        let (out1, _log1, o1) = run_with_output(&cfg).await;
        let (out2, _log2, o2) = run_with_output(&cfg).await;

        assert_eq!(o1.final_turn, o2.final_turn);
        assert_eq!(
            strip_latency(&out1),
            strip_latency(&out2),
            "same seed must replay identically (latency masked)"
        );
    }

    /// The latency mask is load-bearing: two outputs that differ ONLY in
    /// their measured `latency` fields (the 1ms-vs-2ms pair CI saw on
    /// arena#385) compare equal after masking, while their raw bytes
    /// differ — exactly the pair the old raw `assert_eq!` flaked on
    /// (DEV-2846).
    #[test]
    fn strip_latency_absorbs_latency_only_differences() {
        let build = |a_latency: &str, b_latency: &str| -> Vec<u8> {
            let frame = json!({
                "turn": 1,
                "you": { "id": "A", "latency": a_latency },
                "board": { "snakes": [
                    { "id": "A", "latency": a_latency },
                    { "id": "B", "latency": b_latency },
                ] },
            });
            [
                r#"{"id":"game-1","ruleset":{"name":"standard"}}"#.to_string(),
                serde_json::to_string(&frame).unwrap(),
                r#"{"winnerId":"","winnerName":"","isDraw":true}"#.to_string(),
            ]
            .join("\n")
            .into_bytes()
        };

        let out1 = build("2", "1");
        let out2 = build("1", "2");

        // Raw bytes differ — the pre-fix raw comparison fails on this pair.
        assert_ne!(out1, out2);
        // Masked: identical, line for line.
        assert_eq!(strip_latency(&out1), strip_latency(&out2));

        // The mask really masked (and kept everything else): game line
        // skipped, frame + result line kept, latencies replaced.
        let masked = strip_latency(&out1);
        assert_eq!(masked.len(), 2);
        assert_eq!(masked[0]["you"]["id"], "A");
        assert_eq!(masked[0]["you"]["latency"], "x");
        assert_eq!(masked[0]["board"]["snakes"][1]["latency"], "x");
        assert_eq!(masked[1]["isDraw"], true);
    }

    /// Turn limit with 2+ alive is a draw; the final log line is the
    /// turn-limit line.
    #[tokio::test]
    async fn turn_limit_draw_and_final_log_line() {
        let server = square_walk_server().await;
        let urls = vec![server.uri(), server.uri()];
        let args = PlayArgs {
            urls: urls.clone(),
            names: vec!["A".into(), "B".into()],
            gametype: "standard".into(),
            map: None,
            seed: Some(42),
            max_turns: Some(3), // the limit arrives the way users set it now
            ..base_args()
        };
        let mut cfg = validate(&args, false).expect("valid config");
        cfg.output_path = Some("out.jsonl".into());
        // No food: bodies stay length 3 (or 4 after initial food), so the
        // square walk never dies.
        cfg.settings = StandardSettings {
            food_spawn_chance: 0,
            minimum_food: 0,
            hazard_damage_per_turn: 14,
        };

        let (out, log, outcome) = run_with_output(&cfg).await;
        assert!(outcome.hit_turn_limit);
        assert!(outcome.is_draw);
        assert_eq!(outcome.final_turn, 3);
        assert_eq!(outcome.winner_id, None);

        let log = String::from_utf8(log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        let completed = lines
            .iter()
            .position(|l| *l == "Game completed after 3 turns. It was a draw.")
            .expect("draw line");
        let wrote = lines
            .iter()
            .position(|l| l.starts_with("Wrote ") && l.ends_with("out.jsonl"))
            .expect("wrote line");
        assert_eq!(wrote, completed + 1, "Wrote follows the completed line");
        assert_eq!(
            lines.last().copied(),
            Some("Game stopped at the turn limit of 3 turns."),
            "turn-limit line is the final log line"
        );

        // Line count = final turn + 3; result line is a draw with empty winners.
        let text = String::from_utf8(out).unwrap();
        let count = text.lines().count();
        assert_eq!(count, 3 + 3, "game + (turn+1) frames + result");
        let result: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(result["isDraw"], true);
        assert_eq!(result["winnerId"], "");
        assert_eq!(result["winnerName"], "");
    }

    /// A survivor wins: snake A always moves up (wall death), snake B walks
    /// the square (never dies) — B wins regardless of spawn placement.
    #[tokio::test]
    async fn winner_line_and_result() {
        let square = square_walk_server().await;
        let up = always_up_server().await;
        // First URL = A (dies), second = B (survives).
        let urls = vec![up.uri(), square.uri()];
        let cfg = config_for_mode(("standard", None), &urls, &["Doomed", "Immortal"]);
        let (out, log, outcome) = run_with_output(&cfg).await;

        assert_eq!(outcome.winner_name.as_deref(), Some("Immortal"));
        assert!(!outcome.is_draw);
        let log = String::from_utf8(log).unwrap();
        let n = outcome.final_turn;
        assert!(
            log.contains(&format!(
                "Game completed after {n} turns. Immortal was the winner."
            )),
            "winner line missing:\n{log}"
        );
        let result: serde_json::Value =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!(result["isDraw"], false);
        assert_eq!(result["winnerName"], "Immortal");
    }

    /// Solo death: the unique placement-1 snake is dead, so no winner and no
    /// draw — Go's plain completion line.
    #[tokio::test]
    async fn solo_death_prints_the_plain_line() {
        let server = always_up_server().await;
        let cfg = config_for_mode(("solo", None), &[server.uri()], &["A"]);
        let (out, log, outcome) = run_with_output(&cfg).await;

        assert_eq!(outcome.winner_id, None);
        assert!(!outcome.is_draw);
        let log = String::from_utf8(log).unwrap();
        let n = outcome.final_turn;
        assert!(
            log.contains(&format!("Game completed after {n} turns.\n")),
            "plain completion line missing:\n{log}"
        );
        assert!(!log.contains("was the winner"));
        assert!(!log.contains("draw"));
        let result: serde_json::Value =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!(result["isDraw"], false);
        assert_eq!(result["winnerId"], "");
    }

    /// End-to-end export shape per mode: version "cli", source "custom",
    /// settings block = the flags, map/ruleset pair = the resolved pair,
    /// `you` = the first snake in every frame.
    #[tokio::test]
    async fn export_shape_matches_flags_in_every_mode() {
        for mode_args in [
            ("standard", None),
            ("solo", None),
            ("royale", None),
            ("constrictor", None),
            ("snail_mode", None),
            ("wrapped", None),
            ("wrapped_constrictor", None),
        ] {
            let server = always_up_server().await;
            let cfg = config_for_mode(mode_args, &[server.uri()], &["A"]);
            let (out, _log, outcome) = run_with_output(&cfg).await;

            let text = String::from_utf8(out).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(
                lines.len(),
                outcome.final_turn as usize + 3,
                "{mode_args:?}: game + (turn+1) frames + result"
            );

            let game: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
            assert_eq!(game["ruleset"]["version"], "cli", "{mode_args:?}");
            assert_eq!(game["source"], "custom", "{mode_args:?}");
            assert_eq!(
                game["ruleset"]["settings"]["foodSpawnChance"], 15,
                "{mode_args:?}"
            );
            assert_eq!(
                game["ruleset"]["settings"]["minimumFood"], 1,
                "{mode_args:?}"
            );
            assert_eq!(
                game["ruleset"]["settings"]["hazardDamagePerTurn"], 14,
                "{mode_args:?}"
            );
            assert_eq!(
                game["ruleset"]["settings"]["royale"]["shrinkEveryNTurns"], 25,
                "{mode_args:?}"
            );

            let (want_ruleset, want_map) = match mode_args {
                ("solo", _) => ("solo", "standard"),
                ("royale", _) => ("royale", "royale"),
                ("constrictor", _) => ("constrictor", "empty"),
                ("snail_mode", _) => ("standard", "snail_mode"),
                ("wrapped", _) => ("wrapped", "standard"),
                ("wrapped_constrictor", _) => ("wrapped_constrictor", "empty"),
                _ => ("standard", "standard"),
            };
            assert_eq!(game["ruleset"]["name"], want_ruleset, "{mode_args:?}");
            assert_eq!(game["map"], want_map, "{mode_args:?}");

            for line in &lines[1..lines.len() - 1] {
                let frame: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(frame["game"]["ruleset"]["version"], "cli", "{mode_args:?}");
                // `you` is the first (only) snake in every frame.
                assert_eq!(frame["you"]["name"], "A", "{mode_args:?}");
            }
        }
    }

    /// The output writer is written from scratch, not appended: a second run
    /// with a shorter game leaves only the new lines.
    #[tokio::test]
    async fn output_is_rewritten_not_appended() {
        let up = always_up_server().await;
        let cfg = config_for_mode(("solo", None), &[up.uri()], &["A"]);
        let (out1, _log1, o1) = run_with_output(&cfg).await;

        let mut cfg2 = cfg.clone();
        cfg2.max_turns = Some(2);
        let (out2, _log2, o2) = run_with_output(&cfg2).await;

        assert_eq!(
            String::from_utf8(out2.clone()).unwrap().lines().count(),
            o2.final_turn as usize + 3
        );
        assert!(o2.final_turn <= o1.final_turn);
        assert_ne!(
            String::from_utf8(out1.clone()).unwrap(),
            String::from_utf8(out2.clone()).unwrap(),
            "different games must write different bytes"
        );
    }

    /// Sequential mode (-s) runs the same game: /move one at a time, same
    /// outcome shape as concurrent.
    #[tokio::test]
    async fn sequential_mode_runs() {
        let server = always_up_server().await;
        let urls = vec![server.uri(), server.uri()];
        let mut cfg = config_for_mode(("standard", None), &urls, &["A", "B"]);
        cfg.sequential = true;
        let (out, _log, outcome) = run_with_output(&cfg).await;
        assert!(outcome.final_turn > 0);
        assert_eq!(
            String::from_utf8(out).unwrap().lines().count(),
            outcome.final_turn as usize + 3
        );
    }

    /// `GET /` is called exactly once per snake before the game, and every
    /// snake — including one that died mid-game — receives exactly one
    /// `/end`. Each server backs exactly one snake, so exact counts are
    /// assertable (wiremock `.expect(n)` + `verify`).
    #[tokio::test]
    async fn get_root_once_per_snake_and_end_for_every_snake() {
        // Doomed always moves up and dies; Immortal walks the square and
        // wins (the same setup as `winner_line_and_result`).
        let doomed = MockServer::start().await;
        let immortal = MockServer::start().await;
        for server in [&doomed, &immortal] {
            Mock::given(method("GET"))
                .and(path("/"))
                .respond_with(ResponseTemplate::new(200).set_body_string(METADATA))
                .expect(1)
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .and(path("/start"))
                .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .and(path("/end"))
                .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
                .expect(1)
                .mount(server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"up"}"#))
            .mount(&doomed)
            .await;
        for turn in 0..40 {
            let move_json = json!({"move": CYCLE[turn % 4]});
            Mock::given(method("POST"))
                .and(path("/move"))
                .and(body_partial_json(json!({"turn": turn})))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(serde_json::to_string(&move_json).unwrap()),
                )
                .mount(&immortal)
                .await;
        }

        let urls = vec![doomed.uri(), immortal.uri()];
        let cfg = config_for_mode(("standard", None), &urls, &["Doomed", "Immortal"]);
        let (_out, _log, outcome) = run_with_output(&cfg).await;

        assert_eq!(outcome.winner_name.as_deref(), Some("Immortal"));
        doomed.verify().await;
        immortal.verify().await;
    }

    /// `-s` actually serializes the `/move` round (not just "runs"): each
    /// snake gets its own server whose /move answers after a 600 ms delay,
    /// so a max-turns-1 game's single move round costs >= 2x the delay
    /// sequential and ~1x concurrent. Server-side delays dominate, so slow
    /// runners inflate both sides roughly equally.
    async fn delayed_snake(delay_ms: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(METADATA))
            .mount(&server)
            .await;
        for endpoint in ["/start", "/end"] {
            Mock::given(method("POST"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"move":"up"}"#)
                    .set_delay(std::time::Duration::from_millis(delay_ms)),
            )
            .mount(&server)
            .await;
        server
    }

    async fn run_one_turn_game(sequential: bool) -> std::time::Duration {
        let a = delayed_snake(600).await;
        let b = delayed_snake(600).await;
        let urls = vec![a.uri(), b.uri()];
        let mut cfg = config_for_mode(("standard", None), &urls, &["A", "B"]);
        cfg.sequential = sequential;
        cfg.max_turns = Some(1);
        // The 600 ms delays must land inside the snake timeout, or every
        // /move times out at the default 500 ms and the assert measures
        // timeouts, not serialization.
        cfg.timeout_ms = 5000;
        let started = std::time::Instant::now();
        let _ = run_with_output(&cfg).await;
        started.elapsed()
    }

    #[tokio::test]
    async fn sequential_serializes_the_move_round() {
        let concurrent = run_one_turn_game(false).await;
        let sequential = run_one_turn_game(true).await;
        assert!(
            sequential.as_millis() as f64 > 1.5 * concurrent.as_millis() as f64,
            "-s must serialize the move round: seq={sequential:?} conc={concurrent:?}"
        );
        assert!(
            sequential.as_millis() >= 1200,
            "two serialized 600 ms moves cost at least 1200 ms: {sequential:?}"
        );
        assert!(
            concurrent.as_millis() < 1200,
            "concurrent moves overlap instead of serializing: {concurrent:?}"
        );
    }

    /// Verbose mode logs every POST with its URL and body.
    #[tokio::test]
    async fn verbose_logs_post_lines() {
        let server = always_up_server().await;
        let mut cfg = config_for_mode(("solo", None), &[server.uri()], &["A"]);
        cfg.verbose = true;
        let client = SnakeHttpClient::new(cfg.timeout_ms, true);
        let mut out = Vec::new();
        let mut log = Vec::new();
        let mut board = Vec::new();
        run_game(&cfg, &client, Some(&mut out), &mut log, &mut board)
            .await
            .expect("runs");
        let log = String::from_utf8(log).unwrap();
        assert!(
            log.contains(&format!("POST {}/start: {{", server.uri())),
            "start POST line missing:\n{log}"
        );
        assert!(
            log.contains(&format!("POST {}/move: {{", server.uri())),
            "move POST line missing:\n{log}"
        );
        assert!(
            log.contains(&format!("POST {}/end: {{", server.uri())),
            "end POST line missing:\n{log}"
        );
    }

    /// A ping failure names the URL and wraps Go's error text.
    #[tokio::test]
    async fn ping_failure_wraps_go_error() {
        // Port 1 on 127.0.0.1: nothing listens there.
        let cfg = config_for_mode(("solo", None), &["http://127.0.0.1:1".into()], &["A"]);
        let client = SnakeHttpClient::new(300, false);
        let mut out = Vec::new();
        let mut log = Vec::new();
        let mut board = Vec::new();
        let err = run_game(&cfg, &client, Some(&mut out), &mut log, &mut board)
            .await
            .expect_err("ping must fail");
        let text = format!("{err:#}");
        assert!(text.contains("Error getting snake metadata"), "{text}");
        assert!(
            text.contains("Snake metadata request to http://127.0.0.1:1"),
            "{text}"
        );
    }

    /// Metadata precedence: nested customizations win, then top-level, then
    /// empty strings.
    #[test]
    fn display_fields_precedence() {
        let parse = |body: &str| serde_json::from_str::<wire::SnakeInfoResponse>(body).unwrap();
        let nested = parse(
            r##"{"color":"#111111","customizations":{"color":"#222222","head":"h","tail":"t"}}"##,
        );
        assert_eq!(
            super::display_fields(&nested),
            ("#222222".into(), "h".into(), "t".into())
        );
        let top = parse(r##"{"color":"#111111","head":"hh","tail":"tt"}"##);
        assert_eq!(
            super::display_fields(&top),
            ("#111111".into(), "hh".into(), "tt".into())
        );
        let empty = parse("{}");
        assert_eq!(
            super::display_fields(&empty),
            (String::new(), String::new(), String::new())
        );
    }
}
