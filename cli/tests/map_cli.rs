//! Integration tests for `battlesnake map list` / `battlesnake map info`
//! through the real binary: Go-parity goldens, help rendering, error
//! shape, offline proof, and completion coverage (DEV-2790).

use std::net::TcpListener;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_battlesnake");

/// `map info standard`'s exact stdout — captured from a Go build of
/// BattlesnakeOfficial/rules at 87e094e (2026-12-02). The exhaustive
/// golden table lives in the unit tests in cli/src/map.rs; these two
/// literals are duplicated here because integration tests cannot see
/// the lib's #[cfg(test)] items. Keep both in sync (the unit-table
/// test is the enforcement point for every registered map).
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

struct RunOutput {
    status: i32,
    stdout: String,
    stderr: String,
}

fn run_map(args: &[&str], envs: &[(&str, &str)]) -> RunOutput {
    let mut cmd = Command::new(BIN);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("run battlesnake binary");
    RunOutput {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

// --- list ---

/// `map list` prints the registry IDs sorted, one per line. Expected
/// output is built from the registry itself (`rules::maps::ids()`), so
/// the test is self-maintaining as map cards land — the *sort* is what
/// is under test (registry declaration order is not sorted).
#[test]
fn map_list_prints_the_registry_ids_sorted_one_per_line() {
    let out = run_map(&["map", "list"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert!(!out.stdout.is_empty());
    let mut expected = rules::maps::ids();
    expected.sort_unstable();
    assert_eq!(out.stdout, format!("{}\n", expected.join("\n")));
}

// --- info: goldens ---

#[test]
fn map_info_standard_matches_go_byte_for_byte() {
    let out = run_map(&["map", "info", "standard"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_eq!(out.stdout, GOLDEN_STANDARD);
}

/// Two IDs: block, blank line, block — no trailing blank line (Go's
/// `fmt.Print("\n")` for every map but the last).
#[test]
fn map_info_two_ids_print_blank_line_between() {
    let out = run_map(&["map", "info", "standard", "empty"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_eq!(out.stdout, format!("{GOLDEN_STANDARD}\n{GOLDEN_EMPTY}"));
}

/// `-a` / `--all` print every registered map, joined with a single
/// blank line between blocks. The expected output is built from the
/// registry — the join/separation/flag routing is under test; the
/// block format itself is pinned by the literal-golden tests above
/// and the unit golden table in `cli/src/map.rs`.
#[test]
fn map_info_all_prints_every_registered_map() {
    let mut ids = rules::maps::ids();
    ids.sort_unstable();
    let blocks: Vec<String> = ids
        .iter()
        .map(|id| battlesnake_cli::map::format_map_info(&rules::maps::get_map(id).unwrap().meta()))
        .collect();
    let expected = blocks.join("\n");

    let out = run_map(&["map", "info", "-a"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_eq!(out.stdout, expected);
    assert!(!out.stdout.ends_with("\n\n"), "no trailing blank line");

    let out_long = run_map(&["map", "info", "--all"], &[]);
    assert_eq!(out_long.status, 0, "stderr:\n{}", out_long.stderr);
    assert_eq!(out_long.stdout, expected);
}

/// `--all` wins over positional IDs (Go checks `All` first).
#[test]
fn map_info_all_flag_wins_over_ids() {
    let out = run_map(&["map", "info", "-a", "standard"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    let name_count = out.stdout.matches("Name:").count();
    assert_eq!(
        name_count,
        rules::maps::ids().len(),
        "--all must print every map, not just the positional ID"
    );
    assert_ne!(
        out.stdout, GOLDEN_STANDARD,
        "-a with a positional ID must not print just that one map"
    );
}

/// Duplicate IDs print twice — no dedup, as in Go.
#[test]
fn map_info_duplicate_ids_print_twice() {
    let out = run_map(&["map", "info", "standard", "standard"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_eq!(out.stdout, format!("{GOLDEN_STANDARD}\n{GOLDEN_STANDARD}"));
}

// --- info: failures ---

/// Unknown ID: exit 1, one plain stderr line, no color-eyre report
/// (a `?`-leak to `main` would print `Location:`/`Backtrace omitted`).
#[test]
fn map_info_unknown_id_exits_1_with_plain_message() {
    let out = run_map(&["map", "info", "nosuchmap"], &[]);
    assert_eq!(out.status, 1);
    assert!(
        out.stderr
            .contains("Error: Failed to load game map nosuchmap: map not found"),
        "stderr:\n{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Location:"), "{}", out.stderr);
    assert!(!out.stderr.contains("Backtrace omitted"), "{}", out.stderr);
    assert_eq!(
        out.stderr.lines().count(),
        1,
        "exactly one stderr line:\n{}",
        out.stderr
    );
}

/// A valid block before an unknown ID still prints to stdout before
/// the exit-1 failure (Go's `Fatalf` ordering; stdout is a LineWriter
/// and every block ends in `\n`, so it is flushed before `exit(1)`).
#[test]
fn map_info_unknown_after_valid_prints_then_fails() {
    let out = run_map(&["map", "info", "standard", "nosuchmap"], &[]);
    assert_eq!(out.status, 1);
    assert!(
        out.stdout.contains("Name: Standard"),
        "stdout:\n{}",
        out.stdout
    );
    assert!(
        out.stderr
            .contains("Error: Failed to load game map nosuchmap: map not found"),
        "stderr:\n{}",
        out.stderr
    );
}

// --- help ---

/// Bare `map` prints the subcommand's help, exit 0. `Usage:
/// battlesnake map` (not `Usage: map`) catches the unbuilt-`Command`
/// regression; `--format` catches missing global propagation. The
/// `Commands:` rows are asserted verbatim — `list`'s description is
/// "List available game maps" and `info`'s is "Display metadata for
/// given map(s)" — because a bare `contains("info")` also matched
/// "information" in the header (arena#381 review carry-over).
#[test]
fn map_without_subcommand_prints_help_and_exits_0() {
    let out = run_map(&["map"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert!(
        out.stdout.contains("Usage: battlesnake map"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("  list  List available game maps"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("  info  Display metadata for given map(s)"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("--format"), "{}", out.stdout);
}

/// Bare `map info` prints the nested command's help, exit 0.
#[test]
fn map_info_without_args_prints_help_and_exits_0() {
    let out = run_map(&["map", "info"], &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert!(
        out.stdout.contains("Usage: battlesnake map info"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("--all"), "{}", out.stdout);
    assert!(out.stdout.contains("--format"), "{}", out.stdout);
}

// --- offline ---

/// A listener that records every connection and immediately closes it:
/// any request to it is proof of a stray dial.
struct RejectingWitness {
    port: u16,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl RejectingWitness {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind witness");
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream); // reject
            }
        });
        Self { port, hits }
    }
}

/// `map list` makes zero network requests: HOME and every config-dir
/// env var point at an empty tempdir, and every proxy env var routes
/// at a rejecting witness. The harness is meaningful because
/// `cli/tests/play_cli.rs` carries a positive control (the
/// whoami-with-fake-token test drives a real dial through the witness
/// and asserts it is counted).
#[test]
fn map_list_makes_no_network_requests() {
    let witness = RejectingWitness::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");

    let out = run_map(
        &["map", "list"],
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            (
                "XDG_CONFIG_HOME",
                tmp.path().join(".config").to_str().unwrap(),
            ),
            ("USERPROFILE", tmp.path().to_str().unwrap()),
            ("APPDATA", tmp.path().to_str().unwrap()),
            ("HTTPS_PROXY", &format!("http://127.0.0.1:{}", witness.port)),
            ("HTTP_PROXY", &format!("http://127.0.0.1:{}", witness.port)),
            ("ALL_PROXY", &format!("http://127.0.0.1:{}", witness.port)),
            ("NO_PROXY", ""),
        ],
    );

    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_eq!(
        witness.hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "map list dialed the network"
    );
    // No config file created under the isolated home.
    assert!(
        !tmp.path().join(".config/arena/config.toml").exists(),
        "map must never write a config file"
    );
}

// --- globals and completion ---

/// `--format` parses at the trailing position users actually type
/// (both globals are `global = true`) and is ignored by `map`.
#[test]
fn map_list_accepts_global_format_flag_after_the_subcommand() {
    let bare = run_map(&["map", "list"], &[]);
    let flagged = run_map(&["map", "list", "--format", "json"], &[]);
    assert_eq!(flagged.status, 0, "stderr:\n{}", flagged.stderr);
    assert_eq!(flagged.stdout, bare.stdout);
}

/// `completion` scripts cover the new subcommand (generated from
/// `Cli::command()`, so coverage is automatic — this pins it). The
/// assertion text is text only the `map` subcommand produces —
/// `List available game maps` for zsh/fish/powershell and the
/// `battlesnake__map__list` case label for bash — because `play`'s
/// `--map`/`--viewmap` already put the bare word "map" in every
/// script, making a plain `contains("map")` vacuous (arena#381
/// review carry-over).
#[test]
fn completion_scripts_mention_map() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let out = run_map(&["completion", shell], &[]);
        assert_eq!(out.status, 0, "{shell}");
        assert!(!out.stdout.is_empty(), "{shell} completion empty");
        let subcommand_text = match shell {
            "bash" => "battlesnake__map__list",
            _ => "List available game maps",
        };
        assert!(
            out.stdout.contains(subcommand_text),
            "{shell} completion lacks the map subcommand text"
        );
    }
}
