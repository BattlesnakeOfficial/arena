//! Integration tests for `battlesnake play` through the real binary:
//! offline/no-account proof, README command, --output, --viewmap,
//! completion, and failure rendering.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_battlesnake");

#[path = "support/survivor_policy.rs"]
mod survivor_policy;

/// A minimal HTTP/1.1 mock snake on a dedicated std thread (never
/// tokio::spawn from a test — each #[tokio::test] owns and drops its
/// runtime, killing the task). Answers:
///   GET /                       -> metadata JSON
///   POST <anything>/start|/end  -> {}
///   POST <anything>/move        -> {"move": CYCLE[turn%4], "shout": "hi"}
struct MockSnake {
    port: u16,
    #[allow(dead_code)]
    thread: std::thread::JoinHandle<u16>,
}

impl MockSnake {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock snake");
        listener.set_nonblocking(false).expect("blocking listener");
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let Ok(request) = read_request(&mut stream) else {
                    continue;
                };
                let response = respond(&request);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                // Connection: close — one request per connection.
            }
            port
        });
        Self { port, thread }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        // Headers complete + body complete (Content-Length satisfied).
        if let Some(header_end) = text.find("\r\n\r\n") {
            let content_length = text
                .lines()
                .find_map(|l| {
                    let lower = l.to_ascii_lowercase();
                    lower
                        .strip_prefix("content-length: ")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if buf.len() >= header_end + 4 + content_length {
                return Ok(text.into_owned());
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

const CYCLE: [&str; 4] = ["up", "right", "down", "left"];

/// "POST /move HTTP/1.1" -> ("POST", "/move").
fn request_method_and_path(request: &str) -> (&str, &str) {
    let mut words = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    (words.next().unwrap_or(""), words.next().unwrap_or(""))
}

fn respond(request: &str) -> String {
    let (method, path) = request_method_and_path(request);
    let body_start = request.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
    let body = &request[body_start..];

    let (status, content_type, body_out) = if method == "GET" {
        (
            "200 OK",
            "application/json",
            r##"{"apiversion":"1","color":"#888800","head":"safe","tail":"bolt"}"##.to_string(),
        )
    } else if path.ends_with("/move") {
        // Key the move off the request's turn so interleaving cannot change
        // outcomes.
        let turn = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v["turn"].as_i64())
            .unwrap_or(0);
        (
            "200 OK",
            "application/json",
            format!(
                r#"{{"move": "{}", "shout": "hi"}}"#,
                CYCLE[turn as usize % 4]
            ),
        )
    } else {
        ("200 OK", "application/json", "{}".to_string())
    };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_out}",
        body_out.len()
    )
}

struct RunOutput {
    status: i32,
    stdout: String,
    stderr: String,
}

fn run_play(args: &[&str], envs: &[(&str, &str)]) -> RunOutput {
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

// --- C.1: no account, no network ---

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

/// `play` runs a full game with HOME pointing at an empty directory, a
/// proxy env var routing everything else at a rejecting witness, and the
/// arena API URL unreachable — proving no config read, no token, no dial.
#[test]
fn play_runs_offline_with_no_account_or_network() {
    let snake = MockSnake::spawn();
    let witness = RejectingWitness::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");

    let out = run_play(
        &["play", "--name", "A", "--url", &snake.url(), "-g", "solo"],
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
            ("NO_PROXY", "127.0.0.1,localhost"),
        ],
    );

    assert_eq!(out.status, 0, "exit 0\nstderr:\n{}", out.stderr);
    assert!(out.stdout.is_empty(), "logs to stderr only: {}", out.stdout);
    assert!(out.stderr.contains("Snake ID:"), "{}", out.stderr);
    assert!(
        out.stderr.contains("Ruleset: solo, Seed:"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("Turn:"), "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert_eq!(
        witness.hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "play dialed the network beyond the snake URL"
    );
    // No config file created under the isolated home.
    assert!(
        !tmp.path().join(".config/arena/config.toml").exists(),
        "play must never write a config file"
    );
}

/// Positive control (Linux-only: `dirs::config_dir()` reads XDG_CONFIG_HOME
/// only on Linux): a `whoami` with a token under the isolated config dir
/// MUST hit the witness — proving the proxy setup catches real dials and
/// the zero-connection assertion above is meaningful.
#[test]
#[cfg(target_os = "linux")]
fn offline_harness_catches_real_dials() {
    let witness = RejectingWitness::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join(".config/arena");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[auth]\ntoken = \"fake-token-for-the-positive-control\"\n",
    )
    .unwrap();

    let out = run_play(
        &["whoami"],
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            (
                "XDG_CONFIG_HOME",
                tmp.path().join(".config").to_str().unwrap(),
            ),
            ("HTTPS_PROXY", &format!("http://127.0.0.1:{}", witness.port)),
            ("HTTP_PROXY", &format!("http://127.0.0.1:{}", witness.port)),
            ("NO_PROXY", "127.0.0.1,localhost"),
        ],
    );
    assert_ne!(out.status, 0, "whoami must fail (proxy rejects)");
    assert!(
        witness.hits.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "whoami never dialed — the offline harness would be proving nothing"
    );
}

/// Linux-only: unparseable TOML at the real config path must not break
/// `play` — it never calls CliConfig::load().
#[test]
#[cfg(target_os = "linux")]
fn play_never_loads_the_config_file() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join(".config/arena");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), "this is {{{ not toml").unwrap();

    let out = run_play(
        &["play", "--name", "A", "--url", &snake.url(), "-g", "solo"],
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            (
                "XDG_CONFIG_HOME",
                tmp.path().join(".config").to_str().unwrap(),
            ),
        ],
    );
    assert_eq!(
        out.status, 0,
        "play ignores the config file:\n{}",
        out.stderr
    );
}

// --- C.2: starter README command + defaults ---

#[test]
fn starter_readme_command_parses_and_runs() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-W",
            "11",
            "-H",
            "11",
            "--name",
            "Rust Starter Project",
            "--url",
            &snake.url(),
            "-g",
            "solo",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Name: \"Rust Starter Project\""),
        "{}",
        out.stderr
    );
}

/// A full `-g wrapped` game against the localhost MockSnake: exit 0, the
/// `Ruleset: wrapped, Seed: 42` header line, and a completion line — plus
/// a clean transport (zero `Request to` warnings, zero `Failed to decode
/// JSON`), so the completion is real evidence and not fallback moves.
#[test]
fn wrapped_game_runs_to_completion() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-g",
            "wrapped",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-r",
            "42",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Ruleset: wrapped, Seed: 42"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Failed to decode JSON"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Request to"), "{}", out.stderr);
}

/// A full `-g wrapped_constrictor` game against the localhost MockSnake,
/// same evidence shape as the wrapped run.
#[test]
fn wrapped_constrictor_game_runs_to_completion() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-g",
            "wrapped_constrictor",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-r",
            "42",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("Ruleset: wrapped_constrictor, Seed: 42"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Failed to decode JSON"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Request to"), "{}", out.stderr);
}

/// DEV-2791: each static hazard map runs a full game through the real
/// binary against the localhost MockSnake, `-v` viewmap on. The viewmap
/// must carry a non-empty hazards point list (`Hazards ░: [{` — a list
/// with actual points in Go's `{x y z w}` point format, not bare glyph
/// presence); `--max-turns 6` bounds the run (MockSnake is hazard-blind;
/// these games otherwise end by hazard death around turn 9).
#[test]
fn hazard_map_games_complete_and_render_hazards() {
    for map_id in ["hz_inner_wall", "hz_rings", "hz_columns"] {
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "6",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id}: exit status\n{}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id}: no completion line:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Request to"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            out.stdout.lines().any(|l| l.starts_with("Hazards ░: [{")),
            "{map_id}: no non-empty hazards point list in the viewmap:\n{}",
            out.stdout
        );
    }
}

/// DEV-2791 / E3: the hazard maps run on any board size Go runs —
/// hz_columns on 8x8 and hz_rings on a non-square 19x11 complete, with
/// the first viewmap frame's hazard count pinning the requested
/// `-W`/`-H` (16 points on 8x8 vs 25 on the default 11x11; 108 points
/// on 19x11, plus a `{17 1 0 0}` point that only a 19-wide board has) —
/// so a dropped or ignored size flag fails the test, not just a
/// missing hazards line; hz_inner_wall on 9x3 is exactly Go's
/// `drawRing` refusal, printed once with Go's text in `Display` form
/// (no `Ruleset(` Debug leak), exit 1 — and it fails at game creation,
/// before any HTTP (port 1 is never dialed).
#[test]
fn hazard_map_any_size_games_and_the_go_refusal() {
    for (map_id, width, height, hazard_count, wide_point) in [
        ("hz_columns", "8", "8", 16, None),
        ("hz_rings", "19", "11", 108, Some("{17 1 0 0}")),
    ] {
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-W",
                width,
                "-H",
                height,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "6",
                "-v",
            ],
            &[],
        );
        assert_eq!(
            out.status, 0,
            "{map_id} {width}x{height}: exit status\n{}",
            out.stderr
        );
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id} {width}x{height}: no completion line:\n{}",
            out.stderr
        );
        // The hazards are static, so the first frame's point count is
        // the board-size discriminator: a dropped `-W`/`-H` (or a
        // re-added size gate defaulting the board) changes the count.
        let hazards_line = out.stdout.lines().find(|l| l.starts_with("Hazards ░: ["));
        let hazards_line = hazards_line.unwrap_or_else(|| {
            panic!(
                "{map_id} {width}x{height}: no hazards point list in the viewmap:\n{}",
                out.stdout
            )
        });
        let points = hazards_line.matches('{').count();
        assert_eq!(
            points, hazard_count,
            "{map_id} {width}x{height}: hazard point count — expected {hazard_count} \
             (a wrong board size gives a different count):\n{hazards_line}"
        );
        if let Some(point) = wide_point {
            assert!(
                hazards_line.contains(point),
                "{map_id} {width}x{height}: no {point} hazard — the board \
                 isn't {width} wide:\n{hazards_line}"
            );
        }
    }

    // Go's `drawRing` refusal, exactly once, Display form only.
    let out = run_play(
        &[
            "play",
            "-m",
            "hz_inner_wall",
            "-W",
            "9",
            "-H",
            "3",
            "-n",
            "A",
            "-u",
            "http://127.0.0.1:1",
        ],
        &[],
    );
    assert_eq!(out.status, 1, "exit status\n{}", out.stderr);
    assert_eq!(
        out.stderr.matches("vertical offset too large").count(),
        1,
        "the refusal must appear exactly once:\n{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("Error: map 'hz_inner_wall' setup failed (9x3, 1 snakes)"),
        "{}",
        out.stderr
    );
}

/// DEV-2797: the three rivers maps run full games at their own sizes
/// (11x11, 19x19, 25x25) — two CYCLE snakes against one threaded
/// localhost MockSnake, exit 0, clean transport, a completion line, and
/// a non-empty hazards point list in the viewmap (the rivers laid at
/// setup).
#[test]
fn rivers_maps_complete_at_their_sizes() {
    for (map_id, size) in [
        ("hz_rivers_bridges", 11),
        ("hz_rivers_bridges_lg", 19),
        ("hz_rivers_bridges_xl", 25),
    ] {
        let snake = MockSnake::spawn();
        let size_str = size.to_string();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-W",
                &size_str,
                "-H",
                &size_str,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "6",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id}: exit status\n{}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id}: no completion line:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            out.stdout.lines().any(|l| l.starts_with("Hazards ░: [{")),
            "{map_id}: no non-empty hazards point list in the viewmap:\n{}",
            out.stdout
        );
    }
}

/// DEV-2797: the rivers maps refuse exactly what Go's `Meta().Validate`
/// refuses, with Go's text, through `create_map_game`'s Display path —
/// no `Ruleset(` debug leak, no arena pre-flight text, no
/// "isn't available yet" (the maps are registered). Unreachable URLs
/// are fine: the board is built before any HTTP. The 0-snake row works
/// because `validate` skips its "at least one battlesnake" check for
/// maps that own their refusals.
#[test]
fn rivers_maps_refuse_what_go_refuses() {
    let urls = |count: usize| {
        let mut args: Vec<&str> = Vec::new();
        for _ in 0..count {
            args.extend(["-u", "http://127.0.0.1:1"]);
        }
        args
    };

    // (args, expected Go text) — every row must exit 1.
    let mut rows: Vec<(Vec<String>, &str)> = Vec::new();
    for (w, h, text) in [
        (
            "9",
            "9",
            "This map can only be played on these board sizes: 11x11",
        ),
        (
            "19",
            "19",
            "This map can only be played on these board sizes: 11x11",
        ),
    ] {
        let mut args = vec!["play", "-m", "hz_rivers_bridges", "-W", w, "-H", h];
        args.extend(urls(1));
        rows.push((args.iter().map(|s| s.to_string()).collect(), text));
    }
    {
        // lg at the default 11x11.
        let mut args = vec!["play", "-m", "hz_rivers_bridges_lg"];
        args.extend(urls(2));
        rows.push((
            args.iter().map(|s| s.to_string()).collect(),
            "This map can only be played on these board sizes: 19x19",
        ));
    }
    {
        let mut args = vec!["play", "-m", "hz_rivers_bridges_xl", "-W", "19", "-H", "25"];
        args.extend(urls(1));
        rows.push((
            args.iter().map(|s| s.to_string()).collect(),
            "This map can only be played on these board sizes: 25x25",
        ));
    }
    {
        // 9 snakes on medium: max+1.
        let mut args = vec!["play", "-m", "hz_rivers_bridges"];
        args.extend(urls(9));
        rows.push((
            args.iter().map(|s| s.to_string()).collect(),
            "This map can only be played with 1-8 players",
        ));
    }
    for count in [13, 17] {
        let mut args = vec!["play", "-m", "hz_rivers_bridges_xl", "-W", "25", "-H", "25"];
        args.extend(urls(count));
        rows.push((
            args.iter().map(|s| s.to_string()).collect(),
            "This map can only be played with 1-12 players",
        ));
    }
    {
        // 0 snakes: the minimum edge (validate skips its own check for
        // maps that own refusals, so the map's text is what surfaces).
        rows.push((
            ["play", "-m", "hz_rivers_bridges"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            "This map can only be played with 1-8 players",
        ));
    }

    for (args, text) in rows {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_play(&args, &[]);
        assert_eq!(
            out.status,
            1,
            "{}: exit status\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            out.stderr.contains("Error: map 'hz_rivers_bridges"),
            "{}: the refusal wraps through create_map_game:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            out.stderr.contains(text),
            "{}: Go's refusal text missing:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            !out.stderr.contains("Ruleset("),
            "{}: no Debug leak:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            !out.stderr
                .contains("too many snakes for fixed start positions"),
            "{}: no arena pre-flight text:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            !out.stderr.contains("isn't available yet"),
            "{}: the map is registered:\n{}",
            args.join(" "),
            out.stderr
        );
    }
}

/// DEV-2798: the two islands maps run full games at their own sizes
/// (11x11, 19x19) — two CYCLE snakes against one threaded localhost
/// MockSnake, exit 0, clean transport, a completion line, and a
/// non-empty hazards point list in the viewmap (the islands laid at
/// setup).
#[test]
fn islands_maps_complete_at_their_sizes() {
    for (map_id, size) in [("hz_islands_bridges", 11), ("hz_islands_bridges_lg", 19)] {
        let snake = MockSnake::spawn();
        let size_str = size.to_string();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-W",
                &size_str,
                "-H",
                &size_str,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "6",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id}: exit status\n{}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id}: no completion line:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            out.stdout.lines().any(|l| l.starts_with("Hazards ░: [{")),
            "{map_id}: no non-empty hazards point list in the viewmap:\n{}",
            out.stdout
        );
    }
}

/// DEV-2798: the islands maps refuse exactly what Go's `Meta().Validate`
/// refuses, with Go's text, through `create_map_game`'s Display path —
/// no `Ruleset(` debug leak, no arena pre-flight text, no
/// "isn't available yet" (the maps are registered). Unreachable URLs
/// are fine: the board is built before any HTTP. The 0-snake row works
/// because `validate` skips its "at least one battlesnake" check for
/// maps that own their refusals.
#[test]
fn islands_maps_refuse_what_go_refuses() {
    let urls = |count: usize| {
        let mut args: Vec<&str> = Vec::new();
        for _ in 0..count {
            args.extend(["-u", "http://127.0.0.1:1"]);
        }
        args
    };

    // (args, expected Go text) — every row must exit 1.
    let mut rows: Vec<(Vec<String>, &str)> = Vec::new();
    for (w, h, text) in [
        (
            "9",
            "9",
            "This map can only be played on these board sizes: 11x11",
        ),
        (
            "19",
            "19",
            "This map can only be played on these board sizes: 11x11",
        ),
    ] {
        let mut args = vec!["play", "-m", "hz_islands_bridges", "-W", w, "-H", h];
        args.extend(urls(1));
        rows.push((args.iter().map(|s| s.to_string()).collect(), text));
    }
    {
        // lg at the default 11x11.
        let mut args = vec!["play", "-m", "hz_islands_bridges_lg"];
        args.extend(urls(2));
        rows.push((
            args.iter().map(|s| s.to_string()).collect(),
            "This map can only be played on these board sizes: 19x19",
        ));
    }
    {
        // 5 snakes on medium: max+1.
        let mut args = vec!["play", "-m", "hz_islands_bridges", "-W", "11", "-H", "11"];
        args.extend(urls(5));
        rows.push((
            args.iter().map(|s| s.to_string()).collect(),
            "This map can only be played with 1-4 players",
        ));
    }
    {
        // 17 snakes on lg: max+1.
        let mut args = vec![
            "play",
            "-m",
            "hz_islands_bridges_lg",
            "-W",
            "19",
            "-H",
            "19",
        ];
        args.extend(urls(17));
        rows.push((
            args.iter().map(|s| s.to_string()).collect(),
            "This map can only be played with 1-16 players",
        ));
    }
    {
        // 0 snakes: the minimum edge (validate skips its own check for
        // maps that own refusals, so the map's text is what surfaces).
        rows.push((
            ["play", "-m", "hz_islands_bridges"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            "This map can only be played with 1-4 players",
        ));
    }

    for (args, text) in rows {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_play(&args, &[]);
        assert_eq!(
            out.status,
            1,
            "{}: exit status\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            out.stderr.contains("Error: map 'hz_islands_bridges"),
            "{}: the refusal wraps through create_map_game:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            out.stderr.contains(text),
            "{}: Go's refusal text missing:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            !out.stderr.contains("Ruleset("),
            "{}: no Debug leak:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            !out.stderr
                .contains("too many snakes for fixed start positions"),
            "{}: no arena pre-flight text:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            !out.stderr.contains("isn't available yet"),
            "{}: the map is registered:\n{}",
            args.join(" "),
            out.stderr
        );
    }
}

// --- DEV-2148: hz_castle_wall / _lg / _xl ---

/// DEV-2148: the three castle_wall maps run full games at their own
/// sizes (11x11, 19x19, 25x25) — two runs per map against a threaded
/// localhost MockSnake. With `-v`: exit 0, a completion line, a clean
/// transport, and the viewmap's first `Hazards` point line carries
/// exactly the map's hazard entries (28/112/160 — all on-board,
/// duplicates included, so the bridge stacks are counted). Without
/// `-v`: the exact turn-0 state line with the same on-board counts.
#[test]
fn castle_wall_maps_complete_at_their_sizes() {
    for (map_id, size, entries) in [
        ("hz_castle_wall", 11, 28),
        ("hz_castle_wall_lg", 19, 112),
        ("hz_castle_wall_xl", 25, 160),
    ] {
        let size_str = size.to_string();

        // With `-v`: the viewmap's Hazards line carries every entry.
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-W",
                &size_str,
                "-H",
                &size_str,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "6",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id}: exit status\n{}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id}: no completion line:\n{}",
            out.stderr
        );
        let hazards_line = out
            .stdout
            .lines()
            .find(|l| l.starts_with("Hazards ") && l.contains(": ["))
            .unwrap_or_else(|| {
                panic!(
                    "{map_id}: no Hazards point list in the viewmap:\n{}",
                    out.stdout
                )
            });
        assert_eq!(
            hazards_line.matches('{').count(),
            entries,
            "{map_id}: the hazard entry count (duplicates included)"
        );
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Got non-ok status code from"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Failed to decode JSON from"),
            "{map_id}: {}",
            out.stderr
        );

        // Without `-v`: the exact turn-0 state line (the on-board
        // count, duplicates included).
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-W",
                &size_str,
                "-H",
                &size_str,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "6",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id}: exit status\n{}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id}: no completion line:\n{}",
            out.stderr
        );
        assert!(
            out.stderr.lines().any(|l| l
                == format!("Turn: 0, Snakes Alive: [A, B], Food: 0, Hazards: {entries}")),
            "{map_id}: the exact turn-0 state line missing:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Got non-ok status code from"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Failed to decode JSON from"),
            "{map_id}: {}",
            out.stderr
        );
    }
}

/// DEV-2148: the xl viewmap renders 25 rows of 25 cells (a vertical
/// flip or width/height swap shows up here): the turn-0 frame's grid
/// is 25 consecutive 25-char lines of board glyphs only, the outer
/// moat rows (y=24, y=23) are clear, and the first hazard row is
/// y=21.
#[test]
fn hz_castle_wall_xl_viewmap_renders_25_rows() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-m",
            "hz_castle_wall_xl",
            "-W",
            "25",
            "-H",
            "25",
            "-u",
            &snake.url(),
            "-u",
            &snake.url(),
            "--max-turns",
            "3",
            "-v",
            "-r",
            "42",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);

    // Locate the turn-0 frame by its exact `Turn: 0` line, then skip
    // the Turn/Hazards/Food lines plus one line per snake (the
    // per-snake lines carry ": Health: "), then take the next 25
    // lines as the grid.
    let lines: Vec<&str> = out.stdout.lines().collect();
    let start = lines
        .iter()
        .position(|l| *l == "Turn: 0")
        .expect("a Turn: 0 frame header");
    let snake_count = lines[start + 3..]
        .iter()
        .take_while(|l| l.contains(": Health: "))
        .count();
    let grid_start = start + 3 + snake_count;
    let grid: Vec<&str> = lines[grid_start..grid_start + 25].to_vec();
    for (i, row) in grid.iter().enumerate() {
        assert_eq!(
            row.chars().count(),
            25,
            "grid row {i} (y={}): 25 cells",
            24 - i
        );
        for c in row.chars() {
            assert!(
                ["◦", "░", "⚕", "■", "⌀", "●", "☻", "◘", "☺", "□", "⍟"]
                    .contains(&c.to_string().as_str()),
                "grid row {i}: unexpected glyph {c:?}"
            );
        }
    }
    assert!(
        grid[0].chars().all(|c| c == '◦'),
        "y=24: the outer moat is clear"
    );
    assert!(
        grid[1].chars().all(|c| c == '◦'),
        "y=23: the outer moat is clear"
    );
    assert!(
        grid[2].chars().all(|c| c == '◦'),
        "y=22: the outer moat is clear"
    );
    assert!(
        grid[3].contains('░'),
        "y=21: the first hazard row (grid line 3)"
    );
}

/// DEV-2148: the castle_wall maps refuse exactly the board sizes Go
/// refuses, with Go's own hand-written text (never `Validate`'s list
/// text, never arena's pre-flight), through `create_map_game`'s
/// Display path. Unreachable URLs are fine: the board is built before
/// any HTTP.
#[test]
fn castle_wall_refuses_wrong_sizes_with_go_text() {
    let urls = |count: usize| {
        let mut args: Vec<&str> = Vec::new();
        for _ in 0..count {
            args.extend(["-u", "http://127.0.0.1:1"]);
        }
        args
    };

    for (args, text) in [
        (
            [
                vec!["play", "-m", "hz_castle_wall", "-W", "19", "-H", "19"],
                urls(2),
            ]
            .concat(),
            "This map can only be played on a 11x11 board",
        ),
        (
            [vec!["play", "-m", "hz_castle_wall_lg"], urls(2)].concat(),
            "This map can only be played on a 19x19 board",
        ),
        (
            [
                vec!["play", "-m", "hz_castle_wall_xl", "-W", "19", "-H", "19"],
                urls(2),
            ]
            .concat(),
            "This map can only be played on a 25x25 board",
        ),
    ] {
        let out = run_play(&args, &[]);
        assert_eq!(
            out.status,
            1,
            "{}: exit status\n{}",
            args.join(" "),
            out.stderr
        );
        assert_eq!(
            out.stderr.matches(text).count(),
            1,
            "{}: Go's refusal text, exactly once:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
        assert!(
            !out.stderr.contains("isn't available yet"),
            "{}",
            out.stderr
        );
        assert!(!out.stderr.contains("too many snakes"), "{}", out.stderr);
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{}",
            out.stderr
        );
        assert!(!out.stderr.contains("Location:"), "{}", out.stderr);
    }
}

/// DEV-2148: `ErrorTooManySnakes` with Go's text above the map's own
/// `MaxPlayers` (8/8/12) — and the size check fires BEFORE the count
/// (Go's order), so a wrong size with too many snakes reports the
/// size.
#[test]
fn castle_wall_refuses_too_many_snakes_with_go_text() {
    let urls = |count: usize| {
        let mut args: Vec<&str> = Vec::new();
        for _ in 0..count {
            args.extend(["-u", "http://127.0.0.1:1"]);
        }
        args
    };

    for (args, text) in [
        (
            [
                vec!["play", "-m", "hz_castle_wall", "-W", "11", "-H", "11"],
                urls(9),
            ]
            .concat(),
            "too many snakes for fixed start positions",
        ),
        (
            [
                vec!["play", "-m", "hz_castle_wall_xl", "-W", "25", "-H", "25"],
                urls(13),
            ]
            .concat(),
            "too many snakes for fixed start positions",
        ),
        // Size and count both invalid: the SIZE text (Go's order).
        (
            [
                vec!["play", "-m", "hz_castle_wall", "-W", "19", "-H", "19"],
                urls(9),
            ]
            .concat(),
            "This map can only be played on a 11x11 board",
        ),
    ] {
        let out = run_play(&args, &[]);
        assert_eq!(
            out.status,
            1,
            "{}: exit status\n{}",
            args.join(" "),
            out.stderr
        );
        assert_eq!(
            out.stderr.matches(text).count(),
            1,
            "{}: Go's refusal text, exactly once:\n{}",
            args.join(" "),
            out.stderr
        );
        // The other refusal's text must not appear (both sides of
        // each guard: the count rows must not carry the size text,
        // the both-invalid row must not carry the count text).
        let forbidden = if text == "too many snakes for fixed start positions" {
            "This map can only"
        } else {
            "too many snakes for fixed start positions"
        };
        assert!(
            !out.stderr.contains(forbidden),
            "{}: the other refusal's text must not appear:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(!out.stderr.contains("TooManySnakes"), "{}", out.stderr);
        assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
        assert!(!out.stderr.contains("games support"), "{}", out.stderr);
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{}",
            out.stderr
        );
        assert!(!out.stderr.contains("Location:"), "{}", out.stderr);
    }
}

// --- DEV-2799: arcade_maze ---

/// DEV-2799: the turn-0 viewmap of an `arcade_maze` game renders 21
/// rows of 19 cells — the first non-square map, so a vertical flip or
/// a width/height swap shows up here. The grid is 21 consecutive
/// 19-char lines of board glyphs only; y=20 and y=19 are the maze's
/// top wall rows with their openings (x=1/x=17) clear; the `Hazards`
/// header lists points. The clean-transport asserts prove the mock's
/// `/move` route fired.
#[test]
fn arcade_maze_viewmap_renders_19_columns_by_21_rows() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-m",
            "arcade_maze",
            "-W",
            "19",
            "-H",
            "21",
            "-u",
            &snake.url(),
            "-u",
            &snake.url(),
            "--max-turns",
            "3",
            "-v",
            "-r",
            "42",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Got non-ok status code from"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Failed to decode JSON from"),
        "{}",
        out.stderr
    );

    // The Hazards header lists a non-empty set of points.
    let hazards_line = out
        .stdout
        .lines()
        .find(|l| l.starts_with("Hazards ") && l.contains(": ["))
        .unwrap_or_else(|| panic!("no Hazards point list in the viewmap:\n{}", out.stdout));
    assert!(hazards_line.matches('{').count() > 0, "{}", hazards_line);

    // Locate the turn-0 frame by its exact `Turn: 0` line, then skip
    // the Turn/Hazards/Food lines plus one line per snake (the
    // per-snake lines carry ": Health: "), then take the next 21
    // lines as the grid. render_map prints rows from y = 20 down.
    let lines: Vec<&str> = out.stdout.lines().collect();
    let start = lines
        .iter()
        .position(|l| *l == "Turn: 0")
        .expect("a Turn: 0 frame header");
    let snake_count = lines[start + 3..]
        .iter()
        .take_while(|l| l.contains(": Health: "))
        .count();
    let grid_start = start + 3 + snake_count;
    let grid: Vec<&str> = lines[grid_start..grid_start + 21].to_vec();
    for (i, row) in grid.iter().enumerate() {
        assert_eq!(
            row.chars().count(),
            19,
            "grid row {i} (y={}): 19 cells",
            20 - i
        );
        for c in row.chars() {
            assert!(
                ["◦", "░", "⚕", "■", "⌀", "●", "☻", "◘", "☺", "□", "⍟"]
                    .contains(&c.to_string().as_str()),
                "grid row {i}: unexpected glyph {c:?}"
            );
        }
    }
    // No snake or food is on y >= 19 at turn 0: the top two rows are
    // pure maze (the side openings stay open).
    assert_eq!(grid[0], "░◦░░░░░░░░░░░░░░░◦░");
    assert_eq!(grid[1], "░◦◦◦◦◦◦◦◦░◦◦◦◦◦◦◦◦░");
}

/// DEV-2799: a full six-snake `arcade_maze` game (the map's ceiling)
/// against the localhost `MockSnake`: exit 0, a completion line, a
/// clean transport — and no decode warnings (the fallback warning a
/// silently-broken mock route produces).
#[test]
fn arcade_maze_runs_six_snakes() {
    let snake = MockSnake::spawn();
    let url = snake.url();
    let mut args: Vec<&str> = vec![
        "play",
        "-m",
        "arcade_maze",
        "-W",
        "19",
        "-H",
        "21",
        "--max-turns",
        "6",
        "-r",
        "42",
    ];
    for _ in 0..6 {
        args.push("-u");
        args.push(&url);
    }
    let out = run_play(&args, &[]);
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Got non-ok status code from"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Failed to decode JSON from"),
        "{}",
        out.stderr
    );
}

/// The shared refusal shape: exit 1, Go's text exactly once, and none
/// of the other refusal family's text, the debug/pair leaks, or any
/// transport output (the board is built before any HTTP — unreachable
/// URLs are fine).
fn assert_arcade_refusal(out: &RunOutput, text: &str, other_family: &str) {
    assert_eq!(out.status, 1, "exit status\n{}", out.stderr);
    assert_eq!(
        out.stderr.matches(text).count(),
        1,
        "Go's refusal text, exactly once:\n{}",
        out.stderr
    );
    // Both sides of the guards: the other refusal family must stay
    // absent, and so must the debug/pair/transport leaks.
    assert!(!out.stderr.contains(other_family), "{}", out.stderr);
    assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
    assert!(
        !out.stderr.contains("isn't available yet"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("games support"), "{}", out.stderr);
    assert!(!out.stderr.contains("TooManySnakes"), "{}", out.stderr);
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Location:"), "{}", out.stderr);
}

/// DEV-2799: `arcade_maze` refuses exactly the boards Go refuses, with
/// Go's own text (capital X) through `create_map_game`'s Display path
/// — no `Ruleset(` debug leak, no arena pre-flight text, no pair
/// error. 19x19 is the most likely user mistake (a square board).
#[test]
fn arcade_maze_refuses_square_19x19_with_go_text() {
    let out = run_play(
        &[
            "play",
            "-m",
            "arcade_maze",
            "-W",
            "19",
            "-H",
            "19",
            "-n",
            "A",
            "-u",
            "http://127.0.0.1:1",
            "-n",
            "B",
            "-u",
            "http://127.0.0.1:1",
        ],
        &[],
    );
    assert_arcade_refusal(
        &out,
        "This map can only be played on a 19X21 board",
        "too many snakes",
    );
}

/// DEV-2799: the swapped board (21 wide, 19 tall) — the same refusal.
#[test]
fn arcade_maze_refuses_swapped_21x19_with_go_text() {
    let out = run_play(
        &[
            "play",
            "-m",
            "arcade_maze",
            "-W",
            "21",
            "-H",
            "19",
            "-n",
            "A",
            "-u",
            "http://127.0.0.1:1",
            "-n",
            "B",
            "-u",
            "http://127.0.0.1:1",
        ],
        &[],
    );
    assert_arcade_refusal(
        &out,
        "This map can only be played on a 19X21 board",
        "too many snakes",
    );
}

/// DEV-2799: the default board (no -W/-H, 11x11) — the same refusal.
#[test]
fn arcade_maze_refuses_default_11x11_with_go_text() {
    let out = run_play(
        &[
            "play",
            "-m",
            "arcade_maze",
            "-n",
            "A",
            "-u",
            "http://127.0.0.1:1",
            "-n",
            "B",
            "-u",
            "http://127.0.0.1:1",
        ],
        &[],
    );
    assert_arcade_refusal(
        &out,
        "This map can only be played on a 19X21 board",
        "too many snakes",
    );
}

/// DEV-2799: more than 6 snakes at 19x21 is Go's `ErrorTooManySnakes`
/// text, exactly once — arena's pre-flight passes 7 (7 <= 16), so the
/// refusal is the map's own.
#[test]
fn arcade_maze_refuses_seven_snakes_with_go_text() {
    let urls = |count: usize| {
        let mut args: Vec<&str> = Vec::new();
        for _ in 0..count {
            args.extend(["-u", "http://127.0.0.1:1"]);
        }
        args
    };
    let args = [
        vec!["play", "-m", "arcade_maze", "-W", "19", "-H", "21"],
        urls(7),
    ]
    .concat();
    let out = run_play(&args, &[]);
    assert_arcade_refusal(
        &out,
        "too many snakes for fixed start positions",
        "This map can only",
    );
}

// --- DEV-2794: hz_hazard_pits ---

/// A full `-m hz_hazard_pits` game against the localhost MockSnake
/// (which answers CYCLE[turn % 4] for every snake, so both snakes
/// square-walk from their map-placed starts): exit 0, a completion
/// line, a clean transport, and a non-empty hazards point list in the
/// `-v` viewmap (`Hazards ░: [{` — actual points, not bare glyph
/// presence; shrink 3 makes the pits visible from turn 4).
#[test]
fn hazard_pits_map_game_completes_and_renders_hazards() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-m",
            "hz_hazard_pits",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-n",
            "B",
            "-u",
            &snake.url(),
            "-r",
            "42",
            "--shrinkEveryNTurns",
            "3",
            "--max-turns",
            "8",
            "-v",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert!(!out.stderr.contains("timed out"), "{}", out.stderr);
    assert!(
        !out.stderr.contains("Failed to decode JSON"),
        "{}",
        out.stderr
    );
    // Carry-over from arena#395 review: the lowercase form (MockSnake
    // lowercases nothing, but a future header-casing change must not
    // slip past) plus the non-ok check the rivers/islands tests carry.
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Got non-ok status code from"),
        "{}",
        out.stderr
    );
    assert!(
        out.stdout.lines().any(|l| l.starts_with("Hazards ░: [{")),
        "no non-empty hazards point list in the viewmap:\n{}",
        out.stdout
    );
}

/// DEV-2794: hz_hazard_pits refuses exactly what Go's `Meta().Validate`
/// refuses, with Go's text, through `create_map_game`'s Display path —
/// no `Ruleset(` debug leak, no arena pre-flight text, no
/// "isn't available yet" (the map is registered). Unreachable URLs are
/// fine: the board is built before any HTTP. The E6 row probes the
/// exactly-max edge on the other side: 4 reachable snakes complete.
#[test]
fn hazard_pits_refuses_what_go_refuses() {
    let urls = |count: usize| {
        let mut args: Vec<&str> = Vec::new();
        for _ in 0..count {
            args.extend(["-u", "http://127.0.0.1:1"]);
        }
        args
    };

    let size_text = "This map can only be played on these board sizes: 11x11";
    let players_text = "This map can only be played with 0-4 players";

    let mut rows: Vec<(Vec<String>, &str)> = Vec::new();
    for (w, h) in [("9", "9"), ("19", "19"), ("11", "19")] {
        let mut args = vec!["play", "-m", "hz_hazard_pits", "-W", w, "-H", h];
        args.extend(urls(2));
        rows.push((args.iter().map(|s| s.to_string()).collect(), size_text));
    }
    {
        // 5 snakes on 11x11: max+1.
        let mut args = vec!["play", "-m", "hz_hazard_pits", "-W", "11", "-H", "11"];
        args.extend(urls(5));
        rows.push((args.iter().map(|s| s.to_string()).collect(), players_text));
    }

    for (args, text) in rows {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_play(&args, &[]);
        assert_eq!(
            out.status,
            1,
            "{}: exit status\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            out.stderr.contains("Error: map 'hz_hazard_pits"),
            "{}: the refusal wraps through create_map_game:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            out.stderr.contains(text),
            "{}: Go's refusal text missing:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
        assert!(
            !out.stderr
                .contains("too many snakes for fixed start positions"),
            "{}: no arena pre-flight text:\n{}",
            args.join(" "),
            out.stderr
        );
        assert!(
            !out.stderr.contains("isn't available yet"),
            "{}",
            out.stderr
        );
    }

    // E6: exactly 4 snakes (the max) with reachable mocks complete at
    // the turn cap — dead URLs work only for the refusal rows above.
    let snake = MockSnake::spawn();
    let snake_url = snake.url();
    let mut args: Vec<&str> = vec![
        "play",
        "-m",
        "hz_hazard_pits",
        "--shrinkEveryNTurns",
        "3",
        "--max-turns",
        "6",
        "-r",
        "42",
    ];
    for name in ["A", "B", "C", "D"] {
        args.extend(["-n", name, "-u", &snake_url]);
    }
    let out = run_play(&args, &[]);
    assert_eq!(out.status, 0, "{}", out.stderr);
    // Carry-over from arena#395 review: the exact completion line from
    // a real `-r 42` run (6 turns to the cap, a draw) proves the game
    // was live — not just that some completion line exists.
    assert!(
        out.stderr
            .contains("Game completed after 6 turns. It was a draw."),
        "the exactly-max row: no live completion line:\n{}",
        out.stderr
    );
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Got non-ok status code from"),
        "{}",
        out.stderr
    );
}

/// DEV-2794: `--shrinkEveryNTurns 0` is Go's integer-divide-by-zero
/// panic, ported as an error with Go's panic text at the same point
/// (the first post hook, after the move round — hence reachable
/// mocks). Deliberate failure-mode divergence (error, not panic):
/// stderr carries the merged wrapper + Go's text and never a Rust
/// panic message.
#[test]
fn hazard_pits_shrink_zero_errors_with_go_panic_text() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-m",
            "hz_hazard_pits",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-n",
            "B",
            "-u",
            &snake.url(),
            "--shrinkEveryNTurns",
            "0",
            "--max-turns",
            "3",
        ],
        &[],
    );
    assert_eq!(out.status, 1, "{}", out.stderr);
    assert!(
        out.stderr.contains(
            "Error post-updating board with game map: runtime error: integer divide by zero"
        ),
        "the merged wrapper + Go's panic text:\n{}",
        out.stderr
    );
    assert!(!out.stderr.contains("panicked at"), "{}", out.stderr);
    assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
}

// --- DEV-2793: hz_grow_box ---

/// A full `-m hz_grow_box` / `hz_expand_box` / `hz_expand_scatter`
/// game against the localhost MockSnake (which answers CYCLE[turn % 4]
/// for every snake, so both snakes square-walk from their starts):
/// exit 0, a completion line, a clean transport (the lowercase
/// `request to` form and the non-ok check — MockSnake closes every
/// connection, so a keep-alive pooling bug would show), and a
/// non-empty hazards point list in the `-v` viewmap (`Hazards ░: [{` —
/// actual points, not bare glyph presence; the growth frames are 1
/// and 13 for `grow_box`, 1 and 21 for `expand_box`, and every odd
/// turn for `expand_scatter`, whose 16 turns grow 8 cells).
#[test]
fn growing_hazard_map_games_complete_and_render_hazards() {
    for map_id in ["hz_grow_box", "hz_expand_box", "hz_expand_scatter"] {
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "16",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id}: {}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id}: no completion line:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Got non-ok status code from"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            out.stdout.lines().any(|l| l.starts_with("Hazards ░: [{")),
            "{map_id}: no non-empty hazards point list in the viewmap:\n{}",
            out.stdout
        );

        // The per-run strengthening (arena#398 review carry-over):
        // the exact completion line — N captured from a real run of
        // these exact arguments, never derived by hand (grow_box;
        // expand_box's next ring lands at turn 21, past the 16-turn
        // cap, so its row pins the same line) — or, where the map
        // grows past the turn-1 start within 16 turns, a `Hazards ░:`
        // line with at least two points (expand_scatter: one cell
        // every 2 turns).
        if map_id == "hz_expand_scatter" {
            assert!(
                out.stdout
                    .lines()
                    .any(|l| l.starts_with("Hazards ░: [{") && l.matches('{').count() >= 2),
                "{map_id}: no Hazards line with 2+ points in the viewmap:\n{}",
                out.stdout
            );
        } else {
            assert!(
                out.stderr.contains("Game completed after 16 turns"),
                "{map_id}: the exact completion line is wrong — capture N from this run:\n{}",
                out.stderr
            );
        }
    }
}

/// DEV-2793/DEV-2815: `hz_grow_box` and `hz_expand_box` on 3-wide/tall
/// boards error exactly where Go's CLI dies — Go's seeded
/// `Range(2, 1)` panics with `invalid argument to Intn` in the turn-0
/// post hook (verified against the generator at 87e094e with seed 7:
/// `grow_box` panics at 3x3, 11x3 and 3x11 — it uses Width and Height;
/// `expand_box` panics at 3x3 and 3x11 but RUNS at 11x3, because BOTH
/// its ranges use Width, so a 3-tall board never narrows them — the
/// panic lands after /start and the first move round). Arena errors
/// instead of panicking (E4): exit 1, the merged wrapper + Go's panic
/// text exactly once, and never a Rust panic message.
#[test]
fn tiny_board_growing_maps_error_like_go() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-m",
            "hz_grow_box",
            "-W",
            "3",
            "-H",
            "3",
            "-u",
            &snake.url(),
        ],
        &[],
    );
    assert_eq!(out.status, 1, "{}", out.stderr);
    assert_eq!(
        out.stderr
            .matches("Error post-updating board with game map: invalid argument to Intn")
            .count(),
        1,
        "the merged wrapper + Go's panic text, exactly once:\n{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
    assert!(!out.stderr.contains("panicked"), "{}", out.stderr);

    // DEV-2815: expand_box at 3x11 — Width is 3, so both ranges are
    // `Range(2, 1)` and the turn-0 post hook errors with Go's panic
    // text (verified: `go run . -map hz_expand_box -width 3 -height 11
    // -snakes 1 -turns 2 -rand 7` dies with `invalid argument to
    // Intn`).
    let out = run_play(
        &[
            "play",
            "-m",
            "hz_expand_box",
            "-W",
            "3",
            "-H",
            "11",
            "-u",
            &snake.url(),
        ],
        &[],
    );
    assert_eq!(out.status, 1, "{}", out.stderr);
    assert_eq!(
        out.stderr
            .matches("Error post-updating board with game map: invalid argument to Intn")
            .count(),
        1,
        "the merged wrapper + Go's panic text, exactly once:\n{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
    assert!(!out.stderr.contains("panicked"), "{}", out.stderr);

    // DEV-2815: expand_box at 11x3 RUNS — both Y ranges use Width
    // (Go's quirk, kept), so a 3-tall board never narrows them (same
    // verified generator run: 11x3 with seed 7 completes).
    let out = run_play(
        &[
            "play",
            "-m",
            "hz_expand_box",
            "-W",
            "11",
            "-H",
            "3",
            "-r",
            "7",
            "--max-turns",
            "5",
            "-u",
            &snake.url(),
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("invalid argument to Intn"),
        "{}",
        out.stderr
    );
}

/// Same `-r` replays byte-identically for a hazard_pits map game
/// (DEV-2794): two binary runs with the pit cycle live (shrink 3,
/// 12 turns), comparing the JSONL output with the measured `latency`
/// masked (wall-clock, not a function of the seed). Zero
/// fallback-warning lines on both sides — one fallback move would
/// break determinism while everything else looks clean.
#[test]
fn hazard_pits_same_seed_plays_identically() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");

    let run = |tag: &str| -> String {
        let output = tmp.path().join(format!("game-{tag}.jsonl"));
        let out = run_play(
            &[
                "play",
                "-m",
                "hz_hazard_pits",
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--shrinkEveryNTurns",
                "3",
                "--max-turns",
                "12",
                "-o",
                output.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{}", out.stderr);
        assert_no_fallback_warnings(&out.stderr);
        std::fs::read_to_string(&output).unwrap()
    };

    let first = run("first");
    let second = run("second");

    // Mask the measured latency in `you` and every `board.snakes[]`
    // entry, line by line (the same strip as the in-process replay
    // test).
    let mask_latency = |text: &str| -> String {
        text.lines()
            .map(|l| {
                let Ok(mut v) = serde_json::from_str::<serde_json::Value>(l) else {
                    return l.to_string();
                };
                if let Some(you) = v.get_mut("you") {
                    you["latency"] = serde_json::json!("x");
                }
                if let Some(snakes) = v["board"].get_mut("snakes").and_then(|s| s.as_array_mut()) {
                    for snake in snakes {
                        snake["latency"] = serde_json::json!("x");
                    }
                }
                serde_json::to_string(&v).unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    assert_eq!(mask_latency(&first), mask_latency(&second));
}

// --- DEV-2795: healing_pools ---

/// A full `-m healing_pools` game at every supported size (7/11/19)
/// against the localhost MockSnake, with the negative flags in the
/// SPACE form — the parity gap this card closes (Go's pflag accepts
/// `--hazardDamagePerTurn -10`; clap needed `allow_negative_numbers`).
/// Exit 0, a turn-limit (or completion) line, a clean transport, the
/// per-size pool count in the first `Hazards ░:` line (1/2/4 points),
/// and — on 7x7, whose single pool makes the removal deterministic —
/// an exactly empty final hazards line (the pool is removed at
/// post-turn 5, so the turn-12 frame shows `[]`).
#[test]
fn healing_pools_runs_at_every_supported_size() {
    // Pinned by a real run with `-r 42`: both square-walking snakes
    // survive 12 turns at every size under damage −10 (heals only).
    // If a rules change ever makes this seed die first, pick another —
    // and keep every assert, including the 7x7 `[]` line.
    for (size, pools) in [("7", 1usize), ("11", 2), ("19", 4)] {
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                "healing_pools",
                "-W",
                size,
                "-H",
                size,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "--hazardDamagePerTurn",
                "-10",
                "--shrinkEveryNTurns",
                "5",
                "--max-turns",
                "12",
                "-r",
                "42",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{size}x{size}: {}", out.stderr);
        assert!(
            out.stderr
                .contains("Game stopped at the turn limit of 12 turns.")
                || out.stderr.contains("Game completed after"),
            "{size}x{size}: no stop/completion line:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("timed out"),
            "{size}x{size}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Failed to decode JSON"),
            "{size}x{size}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.to_lowercase().contains("request to"),
            "{size}x{size}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Got non-ok status code from"),
            "{size}x{size}: {}",
            out.stderr
        );

        let hazards_lines: Vec<&str> = out
            .stdout
            .lines()
            .filter(|l| l.starts_with("Hazards ░:"))
            .collect();
        assert!(
            !hazards_lines.is_empty(),
            "{size}x{size}: no Hazards line in the viewmap:\n{}",
            out.stdout
        );
        let point_count = hazards_lines[0].split("{").count().saturating_sub(1);
        assert_eq!(
            point_count, pools,
            "{size}x{size}: first Hazards line {} (expected {pools} pools)",
            hazards_lines[0]
        );
        if size == "7" {
            assert_eq!(
                hazards_lines[0], "Hazards ░: [{3 3 0 0}]",
                "7x7: the first Hazards line is exactly the center pool"
            );
            assert_eq!(
                *hazards_lines.last().unwrap(),
                "Hazards ░: []",
                "7x7: the final Hazards line is exactly empty (the pool went at post 5)"
            );
        }
    }
}

/// DEV-2795: healing_pools refuses exactly the sizes Go's `SetupBoard`
/// refuses, with Go's text, through `create_map_game`'s Display path —
/// no `Ruleset(` debug leak, no `Location:` — and the map is
/// registered. Unreachable URLs are fine: the board is built before
/// any HTTP.
#[test]
fn healing_pools_unsupported_size_exits_1_with_go_text() {
    for (w, h) in [("9", "9"), ("8", "8")] {
        let out = run_play(
            &[
                "play",
                "-m",
                "healing_pools",
                "-W",
                w,
                "-H",
                h,
                "-u",
                "http://127.0.0.1:1",
            ],
            &[],
        );
        assert_eq!(out.status, 1, "{w}x{h}: {}", out.stderr);
        assert!(
            out.stderr
                .contains("Error: map 'healing_pools' setup failed"),
            "{w}x{h}: the refusal wraps through create_map_game:\n{}",
            out.stderr
        );
        assert_eq!(
            out.stderr
                .matches("board size is not supported by this map")
                .count(),
            1,
            "{w}x{h}: Go's refusal text exactly once:\n{}",
            out.stderr
        );
        assert!(!out.stderr.contains("Ruleset("), "{w}x{h}: {}", out.stderr);
        assert!(!out.stderr.contains("Location:"), "{w}x{h}: {}", out.stderr);
    }
}

/// DEV-2795: 17 snakes gets the standard setup's cap first — Go's
/// order (`StandardMap.SetupBoard` runs before the pool lookup) — with
/// Go's `ErrorTooManySnakes` text and no size text (the board is
/// 11x11, a supported size; the count refusal preempts the lookup).
#[test]
fn healing_pools_too_many_snakes_exits_1_with_go_text() {
    let mut args: Vec<&str> = vec!["play", "-m", "healing_pools", "-W", "11", "-H", "11"];
    for _ in 0..17 {
        args.extend(["-u", "http://127.0.0.1:1"]);
    }
    let out = run_play(&args, &[]);
    assert_eq!(out.status, 1, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("too many snakes for fixed start positions"),
        "{}: Go's cap text missing:\n{}",
        args.join(" "),
        out.stderr
    );
    assert!(
        !out.stderr
            .contains("board size is not supported by this map"),
        "{}: the size refusal must not preempt the cap:\n{}",
        args.join(" "),
        out.stderr
    );
}
/// DEV-2792: each dynamic hazard map runs a full game through the real
/// binary against the localhost MockSnake, `-v` viewmap on. The 8-turn
/// cap crosses both maps' first spawn turns (3 for the spiral, 2 for
/// the scatter), and the pinned seed keeps the fixed-placement
/// square-walk snakes alive through it — the hazards list in the
/// final viewmap frame is non-empty and growing. The negative-warning
/// assertions are the regression guard for the suite's historical
/// failure mode (a mock routing hiccup answering `{}`, the CLI
/// silently repeating the last direction while everything else stays
/// green).
#[test]
fn dynamic_hazard_map_games_complete_and_render_hazards() {
    for map_id in ["hz_spiral", "hz_scatter"] {
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "8",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id}: {}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id}: no completion line:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Failed to decode JSON"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("timed out"),
            "{map_id}: {}",
            out.stderr
        );
        assert!(
            out.stdout.lines().any(|l| l.starts_with("Hazards ░: [{")),
            "{map_id}: no non-empty hazards point list in the viewmap:\n{}",
            out.stdout
        );
    }
}

/// Same `-r` replays byte-identically for the dynamic map games
/// (DEV-2792): two binary runs per map (12 turns — four spiral / six
/// scatter spawn turns crossed), comparing the JSONL output with the
/// measured `latency` masked (wall-clock, not a function of the seed).
/// Zero timeout warning lines on both sides — one timeout changes the
/// whole game via the fallback move, so masked-latency equality would
/// flake with no obvious cause; the no-`timed out` assertions make
/// that failure legible.
#[test]
fn dynamic_map_same_seed_plays_identically() {
    for map_id in ["hz_spiral", "hz_scatter"] {
        let snake = MockSnake::spawn();
        let tmp = tempfile::tempdir().expect("tempdir");

        let run = |tag: &str| -> String {
            let output = tmp.path().join(format!("game-{tag}.jsonl"));
            let out = run_play(
                &[
                    "play",
                    "-m",
                    map_id,
                    "-n",
                    "A",
                    "-u",
                    &snake.url(),
                    "-n",
                    "B",
                    "-u",
                    &snake.url(),
                    "-r",
                    "42",
                    "--max-turns",
                    "12",
                    "-o",
                    output.to_str().unwrap(),
                ],
                &[],
            );
            assert_eq!(out.status, 0, "{map_id}: {}", out.stderr);
            assert!(
                !out.stderr.contains("timed out"),
                "{map_id}: {}",
                out.stderr
            );
            assert!(
                !out.stderr.contains("Failed to decode JSON"),
                "{map_id}: {}",
                out.stderr
            );
            std::fs::read_to_string(&output).unwrap()
        };

        let first = run("first");
        let second = run("second");

        // Mask the measured latency in `you` and every `board.snakes[]`
        // entry, line by line (the same strip as the in-process replay
        // test).
        let mask_latency = |text: &str| -> String {
            text.lines()
                .map(|l| {
                    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(l) else {
                        return l.to_string();
                    };
                    if let Some(you) = v.get_mut("you") {
                        you["latency"] = serde_json::json!("x");
                    }
                    if let Some(snakes) =
                        v["board"].get_mut("snakes").and_then(|s| s.as_array_mut())
                    {
                        for snake in snakes {
                            snake["latency"] = serde_json::json!("x");
                        }
                    }
                    serde_json::to_string(&v).unwrap()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        assert_eq!(
            mask_latency(&first),
            mask_latency(&second),
            "{map_id}: same -r replay diverged"
        );
    }
}

/// DEV-2792 / DEV-2789: the dynamic maps run on non-square and even
/// boards — `hz_spiral` on 19x11 (random placement, the spawn offsets
/// and walk keyed off Width/Height independently) and `hz_scatter` on
/// 8x8 (fixed placement, the even-size float offsets). Pinned seed so
/// the non-square game survives past the spiral's first spawn turn.
#[test]
fn dynamic_hazard_maps_run_on_non_square_and_even_boards() {
    for (map_id, width, height) in [("hz_spiral", "19", "11"), ("hz_scatter", "8", "8")] {
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                map_id,
                "-W",
                width,
                "-H",
                height,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-n",
                "B",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "8",
                "-v",
            ],
            &[],
        );
        assert_eq!(out.status, 0, "{map_id} {width}x{height}: {}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{map_id} {width}x{height}: no completion line:\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Failed to decode JSON"),
            "{map_id} {width}x{height}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("timed out"),
            "{map_id} {width}x{height}: {}",
            out.stderr
        );
        assert!(
            out.stdout.lines().any(|l| l.starts_with("Hazards ░: [{")),
            "{map_id} {width}x{height}: no non-empty hazards point list in the viewmap:\n{}",
            out.stdout
        );
    }
}

#[test]
fn bare_play_defaults_to_11x11_and_timeout_500() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = tmp.path().join("game.jsonl");
    let out = run_play(
        &[
            "play",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-o",
            output.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    let first_line = std::fs::read_to_string(&output)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let game: serde_json::Value = serde_json::from_str(&first_line).unwrap();
    assert_eq!(game["timeout"], 500);
    let frame: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(&output)
            .unwrap()
            .lines()
            .nth(1)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(frame["board"]["width"], 11);
    assert_eq!(frame["board"]["height"], 11);
}

// --- C.3: --output ---

#[test]
fn output_file_line_count_and_truncation() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = tmp.path().join("game.jsonl");

    let out = run_play(
        &[
            "play",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-g",
            "solo",
            "-r",
            "7",
            "-o",
            output.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    let stderr = out.stderr;
    let final_turn: usize = stderr
        .lines()
        .find_map(|l| {
            l.strip_prefix("Game completed after ")?
                .split(" turns")
                .next()
        })
        .and_then(|n| n.parse().ok())
        .expect("completion line with a turn count");
    let lines = std::fs::read_to_string(&output).unwrap();
    assert_eq!(lines.lines().count(), final_turn + 3);

    // Re-run with a different seed: the file is replaced, never appended.
    let out = run_play(
        &[
            "play",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-g",
            "solo",
            "-r",
            "999",
            "-o",
            output.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    let lines2 = std::fs::read_to_string(&output).unwrap();
    let final_turn2: usize = out
        .stderr
        .lines()
        .find_map(|l| {
            l.strip_prefix("Game completed after ")?
                .split(" turns")
                .next()
        })
        .and_then(|n| n.parse().ok())
        .expect("second completion line");
    assert_eq!(lines2.lines().count(), final_turn2 + 3);
    assert_ne!(lines, lines2);
}

// --- C.4: --viewmap ---

#[test]
fn viewmap_goes_to_stdout() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &["play", "-n", "A", "-u", &snake.url(), "-g", "solo", "-v"],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(out.stdout.contains("◦"), "board glyphs on stdout");
    assert!(out.stdout.contains("Turn: 0"), "{}", out.stdout);

    let out = run_play(&["play", "-n", "A", "-u", &snake.url(), "-g", "solo"], &[]);
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(out.stdout.is_empty(), "without -v nothing on stdout");
}

// --- C.5: completion ---

#[test]
fn completion_scripts_mention_play() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let out = run_play(&["completion", shell], &[]);
        assert_eq!(out.status, 0, "{shell}");
        assert!(!out.stdout.is_empty(), "{shell} completion empty");
        assert!(out.stdout.contains("play"), "{shell} completion lacks play");
    }
}

// --- C.6: failure rendering ---

#[test]
fn unavailable_gametype_exits_1_with_plain_message() {
    let out = run_play(&["play", "-g", "squad", "-u", "http://127.0.0.1:1"], &[]);
    assert_eq!(out.status, 1);
    assert!(
        out.stderr.contains("game type 'squad' isn't available yet"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Location:"),
        "no color-eyre report, just the message: {}",
        out.stderr
    );
}

#[test]
fn negative_timeout_exits_1_not_2() {
    let out = run_play(&["play", "-t", "-5", "-u", "http://127.0.0.1:1"], &[]);
    assert_eq!(
        out.status, 1,
        "validation error, not clap usage: {}",
        out.stderr
    );
    assert!(out.stderr.contains("timeout"), "{}", out.stderr);
}

#[test]
fn max_turns_below_one_exits_1_not_2() {
    let out = run_play(
        &["play", "--max-turns", "0", "-u", "http://127.0.0.1:1"],
        &[],
    );
    assert_eq!(out.status, 1, "{}", out.stderr);
    assert!(
        out.stderr.contains("--max-turns must be at least 1"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Location:"),
        "no color-eyre report, just the message: {}",
        out.stderr
    );
    // Negatives take the same path (allow_negative_numbers), not clap's exit 2.
    let out = run_play(
        &["play", "--max-turns", "-3", "-u", "http://127.0.0.1:1"],
        &[],
    );
    assert_eq!(out.status, 1, "{}", out.stderr);
}

// --- C.7: turn limit (DEV-2164) ---

/// --max-turns N through the real binary: the game stops at turn N with
/// today's log line, as the final log line.
#[test]
fn max_turns_flag_stops_the_game_at_n() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-g",
            "solo",
            "--max-turns",
            "2",
            "-n",
            "A",
            "-u",
            &snake.url(),
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    let last = out.stderr.lines().last();
    assert_eq!(
        last,
        Some("Game stopped at the turn limit of 2 turns."),
        "the turn-limit line is the final log line; stderr:\n{}",
        out.stderr
    );
}

// --- C.8: snake-count ceiling (DEV-2788; limits re-based to Go's in DEV-2789) ---

/// The gate is Go's: more than 16 snakes anywhere, or more than 8 on
/// square boards under 7 wide, exits 1 with Go's exact
/// `ErrorTooManySnakes` text. Validation precedes any HTTP — port 1 is
/// never dialed. (7x7 with 9 or 16 now PASSES validation — random
/// placement — and runs a game; see
/// `nine_snakes_run_a_full_game_on_7x7`.)
#[test]
fn too_many_snakes_for_the_board_exits_1_with_go_error_text() {
    for (width, count) in [(3, 9usize), (5, 9), (7, 17), (11, 17), (19, 17)] {
        let mut args: Vec<String> = vec![
            "play".into(),
            "-W".into(),
            width.to_string(),
            "-H".into(),
            width.to_string(),
        ];
        for _ in 0..count {
            args.push("-u".into());
            args.push("http://127.0.0.1:1".into());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_play(&args, &[]);
        assert_eq!(
            out.status, 1,
            "{width}x{width} {count} snakes: exit status\n{}",
            out.stderr
        );
        assert!(
            out.stderr
                .contains("Error: too many snakes for fixed start positions"),
            "{width}x{width} {count} snakes: stderr\n{}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("Location:"),
            "{width}x{width} {count} snakes: no color-eyre report\n{}",
            out.stderr
        );
    }
}

/// DEV-2789: every board size the success criteria name runs a full
/// game — 3x3, 5x5, 9x9, 25x25, and both 19x11/11x19 (the axis-swap
/// pair). Two CYCLE snakes against one localhost MockSnake: exit 0,
/// clean transport, a completion line, and a turn-0 frame with the exact
/// requested dims and 2 distinct in-bounds heads. (Two CYCLE snakes on
/// a big board starve around turn ~100 — same runtime class as the
/// 11x11 tests; on 3x3 they wall-die in a few turns.)
#[test]
fn every_go_board_size_runs_a_full_game() {
    for (w, h) in [(3, 3), (5, 5), (9, 9), (25, 25), (19, 11), (11, 19)] {
        let snake = MockSnake::spawn();
        let tmp = tempfile::tempdir().expect("tempdir");
        let output = tmp.path().join("game.jsonl");
        let mut args: Vec<String> = vec![
            "play".into(),
            "-W".into(),
            w.to_string(),
            "-H".into(),
            h.to_string(),
            "-r".into(),
            "42".into(),
            "-o".into(),
            output.to_str().unwrap().into(),
        ];
        for _ in 0..2 {
            args.push("-u".into());
            args.push(snake.url());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_play(&args, &[]);

        assert_eq!(out.status, 0, "{w}x{h}: stderr:\n{}", out.stderr);
        assert_no_fallback_warnings(&out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{w}x{h}: no completion line:\n{}",
            out.stderr
        );

        let frame: serde_json::Value = serde_json::from_str(
            std::fs::read_to_string(&output)
                .expect("game.jsonl written")
                .lines()
                .nth(1)
                .expect("turn-0 frame"),
        )
        .unwrap();
        assert_eq!(frame["board"]["width"], w, "{w}x{h}: width");
        assert_eq!(frame["board"]["height"], h, "{w}x{h}: height");
        let heads: Vec<(i64, i64)> = frame["board"]["snakes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["head"]["x"].as_i64().unwrap(),
                    s["head"]["y"].as_i64().unwrap(),
                )
            })
            .collect();
        assert_eq!(heads.len(), 2, "{w}x{h}: two snakes");
        let mut distinct = heads.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 2, "{w}x{h}: distinct heads {heads:?}");
        for (x, y) in &heads {
            assert!(
                *x >= 0 && *x < w && *y >= 0 && *y < h,
                "{w}x{h}: head ({x},{y}) out of bounds"
            );
        }
    }
}

/// The wire-level and movement-level non-square pins on 19x11: the
/// turn-0 frame has `width == 19 && height == 11` (`wire.rs` serializes
/// both from the board state), and EVERY frame's every body point
/// stays within `0 <= x < 19 && 0 <= y < 11` — under a swapped axis
/// snakes would live at y up to 18 and this sweep goes red.
#[test]
fn non_square_jsonl_pins_width_and_height() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = tmp.path().join("game.jsonl");
    let mut args: Vec<String> = vec![
        "play".into(),
        "-W".into(),
        "19".into(),
        "-H".into(),
        "11".into(),
        "-r".into(),
        "42".into(),
        "-o".into(),
        output.to_str().unwrap().into(),
    ];
    for _ in 0..2 {
        args.push("-u".into());
        args.push(snake.url());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_play(&args, &[]);
    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);

    let text = std::fs::read_to_string(&output).expect("game.jsonl written");
    let mut checked_frames = 0usize;
    for (line_no, line) in text.lines().enumerate() {
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(snakes) = frame["board"]["snakes"].as_array() else {
            continue;
        };
        if line_no == 1 {
            assert_eq!(frame["board"]["width"], 19, "line {line_no}: width");
            assert_eq!(frame["board"]["height"], 11, "line {line_no}: height");
        }
        for s in snakes {
            for p in s["body"].as_array().unwrap() {
                let (x, y) = (p["x"].as_i64().unwrap(), p["y"].as_i64().unwrap());
                assert!(
                    (0..19).contains(&x) && (0..11).contains(&y),
                    "line {line_no}: body point ({x},{y}) outside 19x11"
                );
            }
        }
        checked_frames += 1;
    }
    assert!(checked_frames >= 2, "expected several board frames");
}

/// Boards too small for the requested snakes exit 1 at game creation
/// — the same phase Go errors in (after output-file truncation, before
/// any HTTP). The capacity error surfaces as the engine's context line
/// with the variant's Debug name: `NoRoomForSnake` instead of Go's
/// "not enough space to place snake" sentence is an accepted divergence
/// (the engine Debug-formats all `RulesError` variants the same way);
/// pinned here so it can't drift silently. No output-file asserts —
/// the file is legitimately truncated first, like Go.
#[test]
fn tiny_boards_without_room_exit_1() {
    // 1x1 with 1 snake: the only even point is also the center.
    let out = run_play(
        &["play", "-W", "1", "-H", "1", "-u", "http://127.0.0.1:1"],
        &[],
    );
    assert_eq!(out.status, 1, "stderr:\n{}", out.stderr);
    assert!(
        out.stderr.contains("failed to create initial board state"),
        "stderr:\n{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("NoRoomForSnake"),
        "stderr:\n{}",
        out.stderr
    );

    // 2x2 with 2 snakes: capacity 1 (the center eats the only even cell
    // on 2-wide boards).
    let out = run_play(
        &[
            "play",
            "-W",
            "2",
            "-H",
            "2",
            "-u",
            "http://127.0.0.1:1",
            "-u",
            "http://127.0.0.1:1",
        ],
        &[],
    );
    assert_eq!(out.status, 1, "stderr:\n{}", out.stderr);
    assert!(
        out.stderr.contains("failed to create initial board state"),
        "stderr:\n{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("NoRoomForSnake"),
        "stderr:\n{}",
        out.stderr
    );
}

/// DEV-2789 flipped DEV-2788's refusal into placement: 9 snakes on 7x7
/// run a full game (random placement). Every snake on the turn-0 board
/// with a distinct in-bounds head on an even square, clean transport,
/// completion line.
#[test]
fn nine_snakes_run_a_full_game_on_7x7() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = tmp.path().join("game.jsonl");
    let mut args: Vec<String> = vec![
        "play".into(),
        "-W".into(),
        "7".into(),
        "-H".into(),
        "7".into(),
        "-r".into(),
        "42".into(),
        "-o".into(),
        output.to_str().unwrap().into(),
    ];
    for _ in 0..9 {
        args.push("-u".into());
        args.push(snake.url());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_play(&args, &[]);

    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_no_fallback_warnings(&out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );

    let frame: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(&output)
            .expect("game.jsonl written")
            .lines()
            .nth(1)
            .expect("turn-0 frame"),
    )
    .unwrap();
    let snakes = frame["board"]["snakes"].as_array().unwrap().clone();
    assert_eq!(snakes.len(), 9, "every snake on the board at turn 0");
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
    assert_eq!(distinct.len(), 9, "distinct heads: {heads:?}");
    for (x, y) in &heads {
        assert!(
            *x >= 0 && *x < 7 && *y >= 0 && *y < 7,
            "head ({x},{y}) off 7x7"
        );
        assert_eq!((x + y) % 2, 0, "random heads sit on even squares");
    }
}

/// A full 12-snake game against one localhost MockSnake on 11x11: every
/// snake placed (turn-0 frame carries all 12, live-only listing), the
/// game completes, and the transport was clean — no fallback warnings.
/// `assert_no_fallback_warnings` covers `Request to` (timeouts AND
/// transport errors) and `Failed to decode JSON`: a game that
/// "completes" on fallback moves still exits 0 and looks green.
#[test]
fn twelve_snakes_run_a_full_game_on_11x11() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = tmp.path().join("game.jsonl");
    let mut args: Vec<String> = vec![
        "play".into(),
        "-W".into(),
        "11".into(),
        "-H".into(),
        "11".into(),
        "-r".into(),
        "42".into(),
        "-o".into(),
        output.to_str().unwrap().into(),
    ];
    for _ in 0..12 {
        args.push("-u".into());
        args.push(snake.url());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_play(&args, &[]);

    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_no_fallback_warnings(&out.stderr);
    let snake_id_lines = out
        .stderr
        .lines()
        .filter(|l| l.starts_with("Snake ID:"))
        .count();
    assert_eq!(
        snake_id_lines, 12,
        "one ping line per snake:\n{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    let frame: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(&output)
            .expect("game.jsonl written")
            .lines()
            .nth(1)
            .expect("turn-0 frame"),
    )
    .unwrap();
    assert_eq!(
        frame["board"]["snakes"].as_array().map(Vec::len),
        Some(12),
        "every snake on the board at turn 0"
    );
}

/// Same shape at the distributed-placement cap: 16 snakes on 19x19 run a
/// full game with a clean transport.
#[test]
fn sixteen_snakes_run_a_full_game_on_19x19() {
    let snake = MockSnake::spawn();
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = tmp.path().join("game.jsonl");
    let mut args: Vec<String> = vec![
        "play".into(),
        "-W".into(),
        "19".into(),
        "-H".into(),
        "19".into(),
        "-r".into(),
        "42".into(),
        "-o".into(),
        output.to_str().unwrap().into(),
    ];
    for _ in 0..16 {
        args.push("-u".into());
        args.push(snake.url());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_play(&args, &[]);

    assert_eq!(out.status, 0, "stderr:\n{}", out.stderr);
    assert_no_fallback_warnings(&out.stderr);
    let snake_id_lines = out
        .stderr
        .lines()
        .filter(|l| l.starts_with("Snake ID:"))
        .count();
    assert_eq!(
        snake_id_lines, 16,
        "one ping line per snake:\n{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    let frame: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(&output)
            .expect("game.jsonl written")
            .lines()
            .nth(1)
            .expect("turn-0 frame"),
    )
    .unwrap();
    assert_eq!(
        frame["board"]["snakes"].as_array().map(Vec::len),
        Some(16),
        "every snake on the board at turn 0"
    );
}

/// A snake that plays the verified survivor policy (see
/// `support/survivor_policy.rs`): MockSnake's exact transport shape, with
/// `/move` calling `survivor_move`.
struct SurvivorSnake {
    port: u16,
    #[allow(dead_code)]
    thread: std::thread::JoinHandle<u16>,
}

impl SurvivorSnake {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind survivor snake");
        listener.set_nonblocking(false).expect("blocking listener");
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let Ok(request) = read_request(&mut stream) else {
                    continue;
                };
                let response = survivor_respond(&request);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                // Connection: close — one request per connection.
            }
            port
        });
        Self { port, thread }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

fn survivor_respond(request: &str) -> String {
    let (method, path) = request_method_and_path(request);
    let body_start = request.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
    let body = &request[body_start..];

    let (status, content_type, body_out) = if method == "GET" {
        (
            "200 OK",
            "application/json",
            r##"{"apiversion":"1","color":"#888800","head":"safe","tail":"bolt"}"##.to_string(),
        )
    } else if path.ends_with("/move") {
        (
            "200 OK",
            "application/json",
            format!(
                r#"{{"move": "{}"}}"#,
                survivor_policy::survivor_move(body, 5_000)
            ),
        )
    } else {
        ("200 OK", "application/json", "{}".to_string())
    };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_out}",
        body_out.len()
    )
}

fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// No --max-turns flag: the game must run past turn 5,000 and end by game
/// over (the survivor suicides after turn 5,000), never at a turn limit.
/// Deterministic: fixed seed + deterministic snake => identical every run
/// (the no-fallback assertion below is what makes that claim airtight).
///
/// Seed 1 is pinned by the plan's engine-level sweep (30/30 seeds
/// survived; seed 1 ends at exactly turn 5,001). If this ever fails with a
/// different final turn or an early death, an engine/rules change moved
/// the RNG path: re-run the ignored `survivor_seed_sweep` and pin the
/// first survivor — do NOT rewrite the policy.
#[test]
fn no_default_turn_limit_game_runs_past_5000_turns() {
    let snake = SurvivorSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-g",
            "solo",
            "-W",
            "19",
            "-H",
            "19",
            "-n",
            "Survivor",
            "-u",
            &snake.url(),
            "-r",
            "1",
            "--foodSpawnChance",
            "0",
            "--minimumFood",
            "15",
            "-t",
            "60000",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    let final_turn: i64 = out
        .stderr
        .lines()
        .find_map(|l| {
            l.strip_prefix("Game completed after ")?
                .split(" turns")
                .next()
        })
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "no completion line; stderr tail:\n{}",
                tail_lines(&out.stderr, 20)
            )
        });
    assert!(
        final_turn > 5_000,
        "game stopped at {final_turn}, not past 5,000; stderr tail:\n{}",
        tail_lines(&out.stderr, 20)
    );
    assert!(
        !out.stderr.contains("Game stopped at the turn limit"),
        "no flag was passed, but a turn limit fired; stderr tail:\n{}",
        tail_lines(&out.stderr, 20)
    );
    assert_no_fallback_warnings(&out.stderr);
}

/// Every one of these line prefixes is a move-path warning that replaces
/// the snake's move with a fallback (repeat-last-direction or error
/// result) and silently changes the game (cli/src/play/http.rs: "Request
/// to {move_url} failed" covers both timeouts and transport errors —
/// http.rs:141/149 — plus "Failed to read response body from" :154,
/// "Got non-ok status code from" :176, "Failed to parse JSON data from" :192,
/// "Failed to decode JSON from" :209).
/// One fallback move breaks determinism, so zero of them is required, not
/// just zero timeouts: an early `Game completed after` with exit 0 can be
/// a fallback artifact that merely looks like a policy failure.
fn assert_no_fallback_warnings(stderr: &str) {
    for line in stderr.lines() {
        for prefix in [
            "Request to",
            "Failed to read",
            "Got non-ok",
            "Failed to parse",
            "Failed to decode",
        ] {
            assert!(
                !line.starts_with(prefix),
                "a fallback warning changed the game: {line}; stderr tail:\n{}",
                tail_lines(stderr, 20)
            );
        }
    }
}

/// Re-pinning tool, not part of CI: runs the pinned-policy game for seeds
/// 1..=30 (~7 min) and prints each final turn. If an engine change kills
/// the pinned seed, pin the first survivor from this sweep's output.
#[test]
#[ignore = "sweep tool: ~7 min; re-pins the survivor seed after engine changes"]
fn survivor_seed_sweep() {
    for seed in 1..=30 {
        let snake = SurvivorSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-g",
                "solo",
                "-W",
                "19",
                "-H",
                "19",
                "-n",
                "Survivor",
                "-u",
                &snake.url(),
                "-r",
                &seed.to_string(),
                "--foodSpawnChance",
                "0",
                "--minimumFood",
                "15",
                "-t",
                "60000",
            ],
            &[],
        );
        let final_turn: i64 = out
            .stderr
            .lines()
            .find_map(|l| {
                l.strip_prefix("Game completed after ")?
                    .split(" turns")
                    .next()
            })
            .and_then(|n| n.parse().ok())
            .unwrap_or(-1);
        eprintln!("seed {seed}: final turn {final_turn}");
    }
}

// --- DEV-2800: solo_maze ---

/// DEV-2800: a full `-m solo_maze` game (one snake, 11x11) against the
/// localhost MockSnake, with `-v`: exit 0, a completion line, a clean
/// transport, and a viewmap `Hazards` point list carrying at least the
/// outer ring's 61 cells (turn 0, level 0: rows y = 1..=10 outside the
/// centred 7x7 maze square are 11 * 10 − 49 = 61 cells, plus the maze
/// walls on top). Later frames may show fewer — a level-up grows the
/// maze and shrinks the ring. The fallback-warning asserts prove the
/// mock's `/move` route fired (a game that "completes" on fallback
/// moves is a false green).
#[test]
fn solo_maze_game_completes_and_renders_the_maze() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-m",
            "solo_maze",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-r",
            "42",
            "--max-turns",
            "6",
            "-v",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    let hazards_line = out
        .stdout
        .lines()
        .find(|l| l.starts_with("Hazards ") && l.contains(": ["))
        .unwrap_or_else(|| panic!("no Hazards point list in the viewmap:\n{}", out.stdout));
    assert!(
        hazards_line.matches('{').count() >= 61,
        "the turn-0 hazards carry at least the 61-cell outer ring (got {}):\n{}",
        hazards_line.matches('{').count(),
        hazards_line
    );
    // The mock's /move route provably fired.
    assert!(
        !out.stderr.contains("Failed to decode JSON from"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("Got non-ok status code from"),
        "{}",
        out.stderr
    );
}

/// DEV-2800: solo_maze refuses two snakes with Go's own text, exactly
/// once, through `create_map_game`'s Display path — no `Ruleset(`
/// debug leak, no arena pre-flight text. Unreachable URLs are fine:
/// the board is built before any HTTP.
#[test]
fn solo_maze_refuses_two_snakes_with_go_s_text() {
    let out = run_play(
        &[
            "play",
            "-m",
            "solo_maze",
            "-n",
            "A",
            "-u",
            "http://127.0.0.1:1",
            "-n",
            "B",
            "-u",
            "http://127.0.0.1:1",
        ],
        &[],
    );
    assert_eq!(out.status, 1, "{}", out.stderr);
    assert_eq!(
        out.stderr
            .matches("This map requires exactly one snake")
            .count(),
        1,
        "Go's refusal text, exactly once:\n{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Ruleset("), "{}", out.stderr);
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
}

/// DEV-2800: solo_maze refuses boards under 7x7 (either dimension)
/// with Go's own text — one snake, so arena's snake-count pre-flight
/// passes and the refusal is the map's own.
#[test]
fn solo_maze_refuses_boards_under_7x7_with_go_s_text() {
    for (w, h) in [("5", "5"), ("7", "6")] {
        let out = run_play(
            &[
                "play",
                "-m",
                "solo_maze",
                "-W",
                w,
                "-H",
                h,
                "-n",
                "A",
                "-u",
                "http://127.0.0.1:1",
            ],
            &[],
        );
        let label = format!("{w}x{h}");
        assert_eq!(out.status, 1, "{label}: exit status\n{}", out.stderr);
        assert_eq!(
            out.stderr
                .matches("This map requires a board size of at least 7x7")
                .count(),
            1,
            "{label}: Go's refusal text, exactly once:\n{}",
            out.stderr
        );
        assert!(!out.stderr.contains("Ruleset("), "{label}: {}", out.stderr);
    }
}

/// DEV-2800: solo_maze runs on sizes outside its metadata list (Go's
/// `SetupBoard` never consults the list — checked live against the Go
/// CLI: 13x9 ran 9 turns). This is the no-CLI-gate pin at binary
/// level: no `-W`/`-H` gate may exist between the registry and the
/// map's own refusals.
#[test]
fn solo_maze_runs_on_sizes_outside_its_metadata_list() {
    for (w, h) in [("13", "9"), ("8", "8")] {
        let snake = MockSnake::spawn();
        let out = run_play(
            &[
                "play",
                "-m",
                "solo_maze",
                "-W",
                w,
                "-H",
                h,
                "-n",
                "A",
                "-u",
                &snake.url(),
                "-r",
                "42",
                "--max-turns",
                "6",
            ],
            &[],
        );
        let label = format!("{w}x{h}");
        assert_eq!(out.status, 0, "{label}: exit status\n{}", out.stderr);
        assert!(
            out.stderr.contains("Game completed after"),
            "{label}: no completion line:\n{}",
            out.stderr
        );
    }
}

/// DEV-2814 (flipping DEV-2800's invalid-pair pin): `-g solo -m
/// solo_maze` runs a full game — the map layer under the solo game
/// type — and completes.
#[test]
fn solo_gametype_with_solo_maze_runs_to_completion() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-g",
            "solo",
            "-m",
            "solo_maze",
            "-n",
            "A",
            "-u",
            &snake.url(),
            "-r",
            "42",
            "--max-turns",
            "40",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
}

/// DEV-2814: a wrapped islands game completes — the map layer under
/// the wrapped game type (the Play-era pairing).
#[test]
fn wrapped_islands_game_runs_to_completion() {
    let snake = MockSnake::spawn();
    let out = run_play(
        &[
            "play",
            "-g",
            "wrapped",
            "-m",
            "hz_islands_bridges",
            "-W",
            "11",
            "-H",
            "11",
            "-n",
            "a",
            "-u",
            &snake.url(),
            "-n",
            "b",
            "-u",
            &snake.url(),
            "-r",
            "42",
            "--max-turns",
            "40",
        ],
        &[],
    );
    assert_eq!(out.status, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("Game completed after"),
        "no completion line:\n{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Ruleset: wrapped, Seed: 42"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.to_lowercase().contains("request to"),
        "{}",
        out.stderr
    );
}
