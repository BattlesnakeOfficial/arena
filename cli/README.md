# battlesnake CLI

The `battlesnake` CLI runs complete Battlesnake games locally, on your machine, against your snake URLs — no arena account needed. Point `battlesnake play` at one or more running snakes and it drives the game turn by turn, printing the board and calling your snakes' endpoints, exactly the way arena's engine does.

## Install — prebuilt binary (recommended)

Download an archive from [GitHub Releases](https://github.com/BattlesnakeOfficial/arena/releases). One archive per platform:

| Platform | Archive |
|---|---|
| Linux (x86_64) | `battlesnake_<version>_Linux_x86_64.tar.gz` |
| Linux (arm64) | `battlesnake_<version>_Linux_arm64.tar.gz` |
| Linux (i386) | `battlesnake_<version>_Linux_i386.tar.gz` |
| macOS (arm64) | `battlesnake_<version>_Darwin_arm64.tar.gz` |
| macOS (x86_64) | `battlesnake_<version>_Darwin_x86_64.tar.gz` |
| Windows (x86_64) | `battlesnake_<version>_Windows_x86_64.zip` |
| Windows (arm64) | `battlesnake_<version>_Windows_arm64.zip` |
| Windows (i386) | `battlesnake_<version>_Windows_i386.zip` |

Each archive contains the `battlesnake` binary (`battlesnake.exe` on Windows), the repository's `LICENSE`, `ATTRIBUTION.md`, and `THIRD_PARTY_LICENSES.md` — the generated licence notices covering every crate compiled into the binary. The Linux binaries are statically linked, so one archive runs on any Linux distribution.

macOS/Linux:

```sh
tar xzf battlesnake_<version>_<OS>_<arch>.tar.gz
chmod +x battlesnake
./battlesnake --version
```

Windows: unzip the archive, then run `battlesnake.exe --version`.

**macOS note:** the binary isn't signed or notarized. An archive downloaded in a browser is quarantined, and macOS refuses to run it. If macOS says it can't verify the developer, remove the quarantine attribute:

```sh
xattr -d com.apple.quarantine ./battlesnake
```

or allow it once under System Settings > Privacy & Security. Archives fetched with `curl` aren't quarantined.

To verify a download, also grab `checksums.txt` from the same release and check just the archive you use:

```sh
sha256sum -c checksums.txt --ignore-missing
shasum -a 256 -c checksums.txt --ignore-missing  # macOS — sha256sum isn't on stock macOS
```

## Install — cargo

```sh
cargo install --locked --git https://github.com/BattlesnakeOfficial/arena battlesnake
```

This needs only a Rust toolchain — no Postgres, no other setup. (Don't use bare `cargo install battlesnake`: that name belongs to an unrelated crate on crates.io.)

Without `--tag`, cargo builds from the latest commit on the default branch (`main`). To pin a release:

```sh
cargo install --locked --git https://github.com/BattlesnakeOfficial/arena --tag cli-v<version> battlesnake
```

## Your first local game

First, get a snake running on localhost. For a quick test, this minimal snake (Python 3 standard library only) always moves up:

```sh
curl -o minimal_snake.py https://raw.githubusercontent.com/BattlesnakeOfficial/arena/main/cli/examples/minimal_snake.py
python3 minimal_snake.py
```

Any real snake works too — see the [starter snakes](https://github.com/BattlesnakeOfficial?q=starter-snake) for Go, Rust, Python, JavaScript and TypeScript.

Then, in another terminal:

```sh
battlesnake play -W 11 -H 11 --name "My Snake" --url http://127.0.0.1:8085 -g solo -v
```

The CLI drives the game against your snake and prints the outcome.

Add `--browser` to watch the game live in your browser on [board.battlesnake.com](https://board.battlesnake.com).

With `--browser`, Chrome and other Chromium browsers ask once: "board.battlesnake.com wants to: Access other apps and services on this device." Choose **Allow** — the board connects to the CLI on localhost to load the game. If you choose **Block**, the board can't load the game.

## What this CLI runs today

- Game types (`-g`): `standard`, `solo`, `royale`, `constrictor`, `snail_mode`, `wrapped`, `wrapped_constrictor`
- Any Go game type pairs with any registered map (`battlesnake play -g wrapped -m hz_islands_bridges`): the map's hooks run around that game type's ruleset stages, Go's order. The newly supported legacy-pair pairs (previously invalid): `-g royale -m standard`, `-g constrictor -m standard`, `-g wrapped_constrictor -m standard`, `-g solo -m empty`, `-g royale -m empty`, `-g wrapped -m empty`, `-g solo -m royale`, `-g constrictor -m royale`, `-g wrapped -m royale`, `-g wrapped_constrictor -m royale`, `-g solo -m snail_mode`, `-g royale -m snail_mode`, `-g constrictor -m snail_mode`, `-g wrapped -m snail_mode`, `-g wrapped_constrictor -m snail_mode`, and every `hz_*`/`healing_pools`/`sinkholes`/`solo_maze`/`arcade_maze` map under every game type. For the `standard` map the food model depends on `-g`: the literal-row pairs (`standard`, `solo`, `wrapped`, with `-m standard` or omitted) run the engine path whose food comes from `spawn_food` on the game stream, while the registry pairs (`royale`, `constrictor`, `wrapped_constrictor` with `-m standard`) run the StandardMap post hook, exactly as in Go.
- Board sizes: any `-W`/`-H` (snake placement follows the Go rules: fixed on square boards 7 wide and up, distributed for 9–16 snakes on square boards 11 wide and up, random otherwise; more than 16 snakes or more than 8 on square boards under 7 wide exit 1)
- Snakes: 1 to 16
- Maps (`-m`): `standard`, `royale`, `empty`, `snail_mode`, `hz_inner_wall`, `hz_rings`, `hz_columns`, `hz_spiral`, `hz_scatter`, `hz_grow_box`, `hz_expand_box`, `hz_expand_scatter`, `hz_rivers_bridges`, `hz_rivers_bridges_lg`, `hz_rivers_bridges_xl`, `hz_islands_bridges`, `hz_islands_bridges_lg`, `hz_hazard_pits`, `healing_pools`, `sinkholes`, `hz_castle_wall`, `hz_castle_wall_lg`, `hz_castle_wall_xl`, `solo_maze`, `arcade_maze`

More than 16 snakes isn't supported by the Go rules either.

`-m healing_pools --hazardDamagePerTurn -10` makes the map's pools heal
(a negative hazard damage; health caps at 100); one pool disappears every
`--shrinkEveryNTurns` turns.

### Go CLI compatibility

Flag names and short forms match the Go CLI, so existing commands for the seven game types above run unchanged. A few things behave differently on purpose, so local games match arena:

- A seed (`-r`) taken from the Go CLI will not reproduce the same game here: the engines use different RNGs.
- An omitted `-m` is arena's default, not Go's: Go treats it as the `standard` map, arena keeps the omitted forms on the engine path — `-g royale` keeps arena's prod ring and `-g royale -m standard` gives Go's exact draws; likewise `-g constrictor` keeps the `empty` map's no-food board while `-g constrictor -m standard` now runs Go's default (StandardMap food every turn, removed by the next turn's constrictor stage) exactly.
- `-g constrictor` never spawns food on the default `empty` map; with `-m <map>` the map's food shows for one frame and the next turn's constrictor stage removes it.
- An unknown `-g` value is an error that lists the valid game types — the Go CLI silently ran `standard`.
- Any `-W`/`-H` runs like the Go CLI; more than 8 snakes on square boards under 7 wide exit 1 with the Go engine's `too many snakes for fixed start positions`, and boards too small for the snake count exit 1 with the engine's `failed to create initial board state (…): NoRoomForSnake` — the variant name instead of Go's 'not enough space to place snake' sentence is an accepted divergence (the engine Debug-formats all `RulesError` variants the same way, and Go's CLI also surfaces this error at board-init time, not as a pre-flight). Only a map id Go doesn't have exits with an "isn't available yet" error naming what is valid.
- Snake connections are never reused — every `/start`, `/move` and `/end` request opens a fresh TCP connection. Snake servers that close connections between responses without a `Connection: close` header (Rocket's `keep_alive = 0`, i.e. the official Rust starter) silently kill pooled connections mid-game; the Go CLI survives the same servers because its transport evicts connections the server closed before reusing them; this CLI gets the same outcome by not pooling.
- `-g wrapped` and `-g wrapped_constrictor` wrap the board edges, like Go.

## More

- `battlesnake --help` — every subcommand
- `battlesnake play --help` — the full `play` flag surface
- `battlesnake map list` — every registered map ID, one per line
- `battlesnake map info <id>` — a map's metadata; `-a`/`--all` for every map
