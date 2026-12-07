# Go map fixture generator

A single-file Go program pinned to
`github.com/BattlesnakeOfficial/rules v1.2.4-0.20251224171327-87e094e2e1c2`
(commit `87e094e`). It runs any registered Go map for N turns at a given
size and RNG mode and writes JSON of hazards, food, snakes and the issued
moves per turn — the producer for the checked-in fixtures in
`../maps/*.json`, which `rules/tests/map_fixtures.rs` uses to prove the
Rust map layer (`rules/src/maps/`) reproduces Go's boards in Go's
per-turn order (map pre-update → ruleset stages → map post-update →
`turn += 1`).

## Running it

```sh
cd rules/testdata/go-fixtures
go run . -map <id> -width 11 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/<map>_11x11_min.json
```

Flags (all with the arena/CLI defaults): `-map` (standard), `-gametype`
(standard), `-width` (11), `-height` (11), `-snakes` (2), `-turns` (30),
`-rand` ("min"), `-foodSpawnChance` (15), `-minimumFood` (1),
`-hazardDamagePerTurn` (14), `-shrinkEveryNTurns` (25), `-out` ("-" =
stdout).

`-gametype` (DEV-2814) is one of `standard`, `solo`, `royale`,
`constrictor`, `wrapped`, `wrapped_constrictor` — anything else exits 1
(the generator must never silently fall back the way Go's own
`NamedRuleset` does), and a non-standard gametype with `-hooksOnly`
exits 1 too (hooks-only runs no ruleset, so the flag would be ignored).
The ruleset is built the way Go's CLI does it:
`WithSettings(...).WithSolo(snakes < 2).NamedRuleset(-gametype)` — `-g
solo` always uses the solo game-over stage, and a one-snake game of any
type does too. The turn loop runs Go's `createNextBoardState` order:
game-over check, map pre-update, moves (from the pre-updated board),
ruleset, map post-update, `turn += 1`. The move script is mode-aware:
standard/solo/royale keep the CYCLE tail-chase; the constrictor/wrapped
family uses a greedy self-avoiding walk (each alive snake keeps its last
direction — `right` from a stacked start — and takes the first
clockwise unoccupied candidate, wrapping at the edges under the wrapped
family, skipping off-board candidates under constrictor; `occupied` is
every body cell of every alive snake, tails included, dead snakes
excluded). CYCLE is turn-keyed, so regenerating a standard fixture with
the new loop order is byte-identical; the walk is mirrored
byte-identically in `rules/tests/map_fixtures.rs::scripted_moves`, and
the fixture comparison cross-checks the recorded moves against the Rust
recompute. Game-type fixtures are named
`<gametype>-<map>_<W>x<H>_<N>snakes_<rand>.json`, and the JSON records
`gameType` (omitted for `standard`, so every older fixture parses
unchanged).

## DEV-2814: the game-type fixtures

32 fixtures, `<gametype>-<map>_…`, total 4,793,864 bytes. The task
minimum:

```sh
go run . -map hz_islands_bridges -gametype wrapped -snakes 4 -turns 60 -rand min -out ../maps/wrapped-hz_islands_bridges_11x11_4snakes_min.json
go run . -map hz_islands_bridges -gametype wrapped -snakes 4 -turns 60 -rand max -out ../maps/wrapped-hz_islands_bridges_11x11_4snakes_max.json
go run . -map arcade_maze -gametype wrapped -width 19 -height 21 -turns 60 -rand min -out ../maps/wrapped-arcade_maze_19x21_2snakes_min.json
go run . -map arcade_maze -gametype wrapped -width 19 -height 21 -turns 60 -rand max -out ../maps/wrapped-arcade_maze_19x21_2snakes_max.json
go run . -map hz_inner_wall -gametype wrapped_constrictor -turns 60 -rand min -out ../maps/wrapped_constrictor-hz_inner_wall_11x11_2snakes_min.json
go run . -map hz_inner_wall -gametype wrapped_constrictor -turns 60 -rand max -out ../maps/wrapped_constrictor-hz_inner_wall_11x11_2snakes_max.json
go run . -map hz_spiral -gametype constrictor -shrinkEveryNTurns 3 -turns 60 -rand min -out ../maps/constrictor-hz_spiral_11x11_2snakes_min.json
go run . -map hz_spiral -gametype constrictor -shrinkEveryNTurns 3 -turns 60 -rand max -out ../maps/constrictor-hz_spiral_11x11_2snakes_max.json
go run . -map hz_castle_wall -gametype royale -shrinkEveryNTurns 2 -turns 60 -rand min -out ../maps/royale-hz_castle_wall_11x11_2snakes_min.json
go run . -map hz_castle_wall -gametype royale -shrinkEveryNTurns 2 -turns 60 -rand max -out ../maps/royale-hz_castle_wall_11x11_2snakes_max.json
go run . -map hz_hazard_pits -gametype royale -shrinkEveryNTurns 3 -turns 60 -rand min -out ../maps/royale-hz_hazard_pits_11x11_2snakes_min.json
go run . -map hz_hazard_pits -gametype royale -shrinkEveryNTurns 3 -turns 60 -rand max -out ../maps/royale-hz_hazard_pits_11x11_2snakes_max.json
go run . -map hz_castle_wall -gametype constrictor -turns 80 -rand min -out ../maps/constrictor-hz_castle_wall_11x11_2snakes_min.json
go run . -map hz_castle_wall -gametype constrictor -turns 80 -rand max -out ../maps/constrictor-hz_castle_wall_11x11_2snakes_max.json
# 8x8 sinkholes at cadence 1 so the growth reaches an off-board layer
# (y == 8) inside ten turns; the default cadence 25 would need turn 101.
go run . -map sinkholes -gametype wrapped -width 8 -height 8 -shrinkEveryNTurns 1 -turns 10 -rand min -out ../maps/wrapped-sinkholes_8x8_2snakes_min.json
go run . -map solo_maze -gametype solo -snakes 1 -turns 60 -rand min -out ../maps/solo-solo_maze_11x11_1snakes_min.json
go run . -map solo_maze -gametype solo -snakes 1 -turns 60 -rand max -out ../maps/solo-solo_maze_11x11_1snakes_max.json
```

No fallback was needed for any of these — every event §6 asserts on
them occurs (the coordinator's reference run agrees: royale castle
counts 28/0/11 and ends at turns 12/11, royale pits frames 0–7 hold
0,0,0,11,21,11,22,42, the constrictor castle food is ≤1 per frame from
frame 11, the sinkholes off-board point lands at frame 6, the solo_maze
min game ends `game_over` at turn 3 with 0 alive and max runs to
`turn_limit` with 1 alive).

The 15 legacy-pair fixtures (Min-only, 60 turns, `-shrinkEveryNTurns 5`
where royale — game type or map — is involved):

```sh
go run . -map standard -gametype royale -shrinkEveryNTurns 5 -rand min -out ../maps/royale-standard_11x11_2snakes_min.json
go run . -map standard -gametype constrictor -rand min -out ../maps/constrictor-standard_11x11_2snakes_min.json
go run . -map standard -gametype wrapped_constrictor -rand min -out ../maps/wrapped_constrictor-standard_11x11_2snakes_min.json
go run . -map empty -gametype solo -snakes 1 -rand min -out ../maps/solo-empty_11x11_1snakes_min.json
go run . -map empty -gametype royale -shrinkEveryNTurns 5 -rand min -out ../maps/royale-empty_11x11_2snakes_min.json
go run . -map empty -gametype wrapped -rand min -out ../maps/wrapped-empty_11x11_2snakes_min.json
go run . -map royale -gametype solo -snakes 1 -shrinkEveryNTurns 5 -rand min -out ../maps/solo-royale_11x11_1snakes_min.json
go run . -map royale -gametype constrictor -shrinkEveryNTurns 5 -rand min -out ../maps/constrictor-royale_11x11_2snakes_min.json
go run . -map royale -gametype wrapped -shrinkEveryNTurns 5 -rand min -out ../maps/wrapped-royale_11x11_2snakes_min.json
go run . -map royale -gametype wrapped_constrictor -shrinkEveryNTurns 5 -rand min -out ../maps/wrapped_constrictor-royale_11x11_2snakes_min.json
go run . -map snail_mode -gametype solo -snakes 1 -rand min -out ../maps/solo-snail_mode_11x11_1snakes_min.json
go run . -map snail_mode -gametype royale -shrinkEveryNTurns 5 -rand min -out ../maps/royale-snail_mode_11x11_2snakes_min.json
go run . -map snail_mode -gametype constrictor -rand min -out ../maps/constrictor-snail_mode_11x11_2snakes_min.json
go run . -map snail_mode -gametype wrapped -rand min -out ../maps/wrapped-snail_mode_11x11_2snakes_min.json
go run . -map snail_mode -gametype wrapped_constrictor -rand min -out ../maps/wrapped_constrictor-snail_mode_11x11_2snakes_min.json
```

`standard` × `empty` is deliberately NOT generated: DEV-2147.3's
`empty_*` fixtures already pin that pair through the standard route,
DEV-2806's `advance_map_turn_never_spawns_engine_food` proves the empty
map on the map path at the engine level, and the CLI completion matrix
covers the pair. No `healing_pools` × `royale` fixture either — Go's
removal uses the unseeded global `rand` (DEV-2795's divergence). The
islands and snail fixtures' initial food/hazard order is nondeterministic
per Go run (Go map iteration) — compare them as multisets (the Rust
comparator's `FoodOrder::Multiset` / `HazardCheck::Multiset`).

The first run needs network (one-time module download); `go.sum` is
checked in and CI never builds this program — the fixtures are data. If
`github.com/BattlesnakeOfficial/rules` force-pushes, `go.sum`
verification fails loudly; regenerate only deliberately.

## RNG modes

- `-rand min|max` — Go's `rules.MinRand` / `rules.MaxRand`: every draw
  returns the minimum/maximum. **These fixtures are comparable in
  Rust** (`MapRand::Min` / `MapRand::Max`).
- `-rand <seed>` — Go's `WithSeed`: `math/rand` streams, which are NOT
  reproducible in Rust (the Rust side uses ChaCha8, a documented
  deliberate divergence). Seed fixtures are for eyeballing Go behavior
  only; the fixture test rejects them. Seed 0 (or unparsable) exits 1 —
  Go's `GetRand` falls back to the nondeterministic global RNG there.

## The checked-in fixtures

Regenerate all six with the exact commands:

```sh
cd rules/testdata/go-fixtures
go run . -map standard -width 11 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/standard_11x11_min.json
go run . -map standard -width 11 -height 11 -snakes 2 -turns 30 -rand max -out ../maps/standard_11x11_max.json
go run . -map standard -width 11 -height 11 -snakes 12 -turns 30 -rand min -out ../maps/standard_11x11_12snakes_min.json
go run . -map empty -width 11 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/empty_11x11_min.json
go run . -map royale -width 11 -height 11 -snakes 2 -turns 60 -rand min -out ../maps/royale_11x11_min.json
go run . -map snail_mode -width 11 -height 11 -snakes 2 -turns 8 -rand min -out ../maps/snail_mode_11x11_min.json
```

The DEV-2789 fixtures (random placement / random initial food /
non-square boards, each under both RNG modes):

```sh
cd rules/testdata/go-fixtures
go run . -map standard -width 19 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/standard_19x11_min.json
go run . -map standard -width 19 -height 11 -snakes 2 -turns 30 -rand max -out ../maps/standard_19x11_max.json
go run . -map standard -width 11 -height 19 -snakes 2 -turns 30 -rand min -out ../maps/standard_11x19_min.json
go run . -map standard -width 11 -height 19 -snakes 2 -turns 30 -rand max -out ../maps/standard_11x19_max.json
go run . -map standard -width 3 -height 3 -snakes 2 -turns 30 -rand min -out ../maps/standard_3x3_min.json
go run . -map standard -width 3 -height 3 -snakes 2 -turns 30 -rand max -out ../maps/standard_3x3_max.json
go run . -map standard -width 7 -height 7 -snakes 12 -turns 30 -rand min -out ../maps/standard_7x7_12snakes_min.json
go run . -map standard -width 7 -height 7 -snakes 12 -turns 30 -rand max -out ../maps/standard_7x7_12snakes_max.json
go run . -map standard -width 9 -height 9 -snakes 12 -turns 30 -rand min -out ../maps/standard_9x9_12snakes_min.json
go run . -map standard -width 9 -height 9 -snakes 12 -turns 30 -rand max -out ../maps/standard_9x9_12snakes_max.json
go run . -map standard -width 8 -height 8 -snakes 4 -turns 30 -rand min -out ../maps/standard_8x8_min.json
go run . -map standard -width 8 -height 8 -snakes 4 -turns 30 -rand max -out ../maps/standard_8x8_max.json
```

Every later map card (DEV-2791+) adds its fixture the same way: generate
with this tool, check it in, add the filename to the census in
`rules/tests/map_fixtures.rs`.

Note: Go's hazard ORDER is nondeterministic across runs for snail_mode
(its decay iterates a Go map) — re-running the generator can produce a
different byte order for the same fixture. Harmless: the Rust comparison
is multiset-based for hazards.

## DEV-2791: the static hazard maps

The setup sweep (every odd size 7-25, 2 snakes, MinRand, zero turns), the
game fixtures, and the any-size fixtures (E3):

```sh
cd rules/testdata/go-fixtures
for size in 7 9 11 13 15 17 19 21 23 25; do
  for map in hz_inner_wall hz_rings hz_columns; do
    go run . -map $map -width $size -height $size -snakes 2 -turns 0 -rand min -out ../maps/${map}_${size}x${size}_setup_min.json
  done
done

go run . -map hz_inner_wall -width 11 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/hz_inner_wall_11x11_min.json
go run . -map hz_rings      -width 11 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/hz_rings_11x11_min.json
go run . -map hz_columns    -width 11 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/hz_columns_11x11_min.json
go run . -map hz_columns    -width 11 -height 11 -snakes 2 -turns 30 -rand max -out ../maps/hz_columns_11x11_max.json
go run . -map hz_columns    -width 19 -height 19 -snakes 16 -turns 30 -rand min -out ../maps/hz_columns_19x19_16snakes_min.json

for map in hz_inner_wall hz_rings hz_columns; do
  go run . -map $map -width 8  -height 8  -snakes 2 -turns 0 -rand min -out ../maps/${map}_8x8_setup_min.json
  go run . -map $map -width 19 -height 11 -snakes 2 -turns 0 -rand min -out ../maps/${map}_19x11_setup_min.json
  go run . -map $map -width 11 -height 19 -snakes 2 -turns 0 -rand min -out ../maps/${map}_11x19_setup_min.json
done
```

These three maps' hazard orders are deterministic (no Go map iteration),
so re-running their commands must be byte-stable — if it isn't, the
command or the pin is wrong; stop and investigate. All three 11x11 game
fixtures end in `game_over` by hazard death (turns 9/9/24 under MinRand's
CYCLE walk) — if a regeneration ever records `turn_limit`, raise that
fixture's `-turns` until it records `game_over` and update this README.

## DEV-2797: the rivers and bridges maps

The setup sweep (each map at its own size, both RNG modes, zero turns —
the count axes are the player-capacity edges 1/2/5/8 for medium and
1/4/12 for lg/xl), and the five game fixtures:

```sh
cd rules/testdata/go-fixtures
for rand in min max; do
  for n in 1 2 5 8; do
    go run . -map hz_rivers_bridges -width 11 -height 11 -snakes $n -turns 0 -rand $rand -out ../maps/hz_rivers_bridges_11x11_${n}snakes_setup_${rand}.json
  done
  for n in 1 4 12; do
    go run . -map hz_rivers_bridges_lg -width 19 -height 19 -snakes $n -turns 0 -rand $rand -out ../maps/hz_rivers_bridges_lg_19x19_${n}snakes_setup_${rand}.json
    go run . -map hz_rivers_bridges_xl -width 25 -height 25 -snakes $n -turns 0 -rand $rand -out ../maps/hz_rivers_bridges_xl_25x25_${n}snakes_setup_${rand}.json
  done
done

go run . -map hz_rivers_bridges -width 11 -height 11 -snakes 2 -turns 30 -rand max -out ../maps/hz_rivers_bridges_11x11_2snakes_max.json
go run . -map hz_rivers_bridges -width 11 -height 11 -snakes 8 -turns 150 -rand min -out ../maps/hz_rivers_bridges_11x11_8snakes_min.json
go run . -map hz_rivers_bridges_lg -width 19 -height 19 -snakes 12 -turns 30 -rand max -out ../maps/hz_rivers_bridges_lg_19x19_12snakes_max.json
go run . -map hz_rivers_bridges_xl -width 25 -height 25 -snakes 4 -turns 30 -rand max -out ../maps/hz_rivers_bridges_xl_25x25_4snakes_max.json
go run . -map hz_rivers_bridges_xl -width 25 -height 25 -snakes 12 -turns 30 -rand min -out ../maps/hz_rivers_bridges_xl_25x25_12snakes_min.json
```

The `2snakes_max` fixture records chance spawning every turn (100 − 99
< 15) onto the hazard-excluding unoccupied set, and the `8snakes_min`
fixture ends `game_over` (out-of-health eliminations, 103 frames) —
raise its `-turns` if a regeneration ever records `turn_limit`.

Rivers/islands fixtures: Go randomizes initial food order (Go map
iteration in `SnakeBodies`), so regenerating can reorder `food`. The
harness compares it as a multiset. Every command above was run twice
and diffed when the fixtures were captured; the only raw difference was
`food` order (13 of 25 files).

## DEV-2798: the islands and bridges maps

The setup sweep (each map at its own size, both RNG modes, zero turns —
the count axes are the player-capacity edges 1/2/4 for medium and
1/4/16 for lg, 16 being the lg ceiling and full quadrant use), and the
four game fixtures:

```sh
cd rules/testdata/go-fixtures
for rand in min max; do
  for n in 1 2 4; do
    go run . -map hz_islands_bridges -width 11 -height 11 -snakes $n -turns 0 -rand $rand -out ../maps/hz_islands_bridges_11x11_${n}snakes_setup_${rand}.json
  done
  for n in 1 4 16; do
    go run . -map hz_islands_bridges_lg -width 19 -height 19 -snakes $n -turns 0 -rand $rand -out ../maps/hz_islands_bridges_lg_19x19_${n}snakes_setup_${rand}.json
  done
done

go run . -map hz_islands_bridges -width 11 -height 11 -snakes 2 -turns 30 -rand max -out ../maps/hz_islands_bridges_11x11_2snakes_max.json
go run . -map hz_islands_bridges -width 11 -height 11 -snakes 4 -turns 150 -rand min -out ../maps/hz_islands_bridges_11x11_4snakes_min.json
go run . -map hz_islands_bridges_lg -width 19 -height 19 -snakes 16 -turns 150 -rand min -out ../maps/hz_islands_bridges_lg_19x19_16snakes_min.json
go run . -map hz_islands_bridges_lg -width 19 -height 19 -snakes 4 -turns 30 -rand max -out ../maps/hz_islands_bridges_lg_19x19_4snakes_max.json
```

The `2snakes_max` fixture records chance spawning every turn (100 − 99
< 15) onto the hazard-excluding unoccupied set (food grows 2 → 23 before
a hazard death ends the game at turn 22), and both `min` game fixtures
end `game_over` (101 frames, hazard eliminations from ~turn 22) — raise
their `-turns` if a regeneration ever records `turn_limit`.

Islands fixtures: Go randomizes initial food order (Go map iteration in
`SnakeBodies`), so regenerating can reorder `food`; the harness compares
it as a multiset. Every command above was run twice and diffed when the
fixtures were captured; the only raw differences were `food` order (5 of
the 12 setup files, food-only field diffs in the game files — never
hazards, snakes or moves).

## DEV-2794: the hazard pits map

`hz_hazard_pits` — 11x11 only, 0-4 players. The setup sweep (2/4 snakes,
Min/Max — Min is a no-op shuffle, Max rotates the four starts by one),
the shrink-3 cycle games (25 turns cover 0→1→2→3→4→4→4→0→21, with a
solo variant and a Max variant), and the long starvation game (shrink
25, 110 turns — both snakes die `out-of-health` at turn 100):

```sh
cd rules/testdata/go-fixtures
go run . -map hz_hazard_pits -width 11 -height 11 -snakes 2 -turns 0  -rand min -out ../maps/hz_hazard_pits_11x11_setup_min.json
go run . -map hz_hazard_pits -width 11 -height 11 -snakes 2 -turns 0  -rand max -out ../maps/hz_hazard_pits_11x11_setup_max.json
go run . -map hz_hazard_pits -width 11 -height 11 -snakes 4 -turns 0  -rand min -out ../maps/hz_hazard_pits_11x11_4snakes_setup_min.json
go run . -map hz_hazard_pits -width 11 -height 11 -snakes 2 -turns 25 -shrinkEveryNTurns 3 -rand min -out ../maps/hz_hazard_pits_11x11_cycle_min.json
go run . -map hz_hazard_pits -width 11 -height 11 -snakes 2 -turns 25 -shrinkEveryNTurns 3 -rand max -out ../maps/hz_hazard_pits_11x11_cycle_max.json
go run . -map hz_hazard_pits -width 11 -height 11 -snakes 1 -turns 25 -shrinkEveryNTurns 3 -rand min -out ../maps/hz_hazard_pits_11x11_1snake_cycle_min.json
go run . -map hz_hazard_pits -width 11 -height 11 -snakes 2 -turns 110 -shrinkEveryNTurns 25 -rand min -out ../maps/hz_hazard_pits_11x11_long_min.json
```

Hazard-order note: `AddHazardPits`' double loop is deterministic, and
`rules.PlaceFoodFixed` iterates the snake slice — both orders are
stable, so every command above must regenerate byte-identically (each
was run twice and diffed when the fixtures were captured). The cycle
games end at the turn limit (CYCLE walkers never touch a pit — their
2x2 squares always contain their own start position, which the pit set
excludes); the long game ends `game_over` at turn 100 — raise its
`-turns` if a regeneration ever records `turn_limit`.

## DEV-2793: the growing hazard map (hooks-only mode)

`-hooksOnly` runs the map hooks each turn — setup, then `PreUpdateBoard`
→ `PostUpdateBoard` → `Turn += 1` — with no ruleset stages, no moves and
no game-over check: the loop shape of Go's own maps tests. A
board-filling progression (up to 1,252 turns on 25x25) cannot be
captured by games whose snakes die around turn 20, so hooks-only
fixtures pin it. `-recordTurns 1,12,13,…` records frame 0, the listed
turns and the final turn only — sampled comparison is sound because
hooks-only boards are append-only: with `-foodSpawnChance 0` food is
frozen after setup and snakes never move, so a wrong hazard or food on
any intermediate turn persists into the next recorded frame. Game
fixtures (every frame) still cover hazard damage, food, moves and
eliminations. `-recordTurns` without `-hooksOnly` exits 1; entries must
be ints `t` with `1 <= t < turns`, strictly increasing. `-clearFood`
(requires `-hooksOnly`) empties the food before each turn's hooks,
which is how the solo_maze level-up traces force a level-up every
turn.

**No fixture for these maps may use a board 3 or fewer cells wide or
tall**: Go's Min/Max `Range` doesn't panic there (they return min/max
without the `Intn` bound check), but arena's `go_range` guard errors by
design (E4) — the two sides disagree under test RNGs on such boards,
and no fixture or CLI path uses them.

`hz_grow_box` — the box grows one random side every 12 turns from a
random start at turn 1. Full at turn `12*(W+H-2)+1` exactly (every RNG):
7x7→97, 11x11→241, 25x25→577, 19x11→337, 5x5→37. The hooks-only sweep
(odd sizes 7-25 Min + 11x11 Max, `-turns` = full + 12 so the last frame
pins the "already full" no-op), the any-size sweep (5x5, 8x8, 19x11,
11x19 × Min/Max — where non-square growth shows up), and the two game
fixtures (default 15/1/14):

```sh
cd rules/testdata/go-fixtures
for size in 7 9 11 13 15 17 19 21 23 25; do
  W=$size; H=$size; F=$((12*(W+H-2)+1))
  go run . -map hz_grow_box -width $W -height $H -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
    -hooksOnly -turns $((F+12)) -recordTurns 1,12,13,24,25,36,37,$((F-1)),$F \
    -rand min -out ../maps/hz_grow_box_${W}x${H}_hooks_min.json
done
go run . -map hz_grow_box -width 11 -height 11 -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
  -hooksOnly -turns 253 -recordTurns 1,12,13,24,25,36,37,240,241 \
  -rand max -out ../maps/hz_grow_box_11x11_hooks_max.json

for size in "5 5" "8 8" "19 11" "11 19"; do
  set -- $size; W=$1; H=$2; F=$((12*(W+H-2)+1))
  for rand in min max; do
    go run . -map hz_grow_box -width $W -height $H -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
      -hooksOnly -turns $((F+12)) -recordTurns 1,12,13,24,25,36,37,$((F-1)),$F \
      -rand $rand -out ../maps/hz_grow_box_${W}x${H}_hooks_${rand}.json
  done
done

go run . -map hz_grow_box -width 11 -height 11 -snakes 2 -turns 40 -rand min -out ../maps/hz_grow_box_11x11_min.json
go run . -map hz_grow_box -width 11 -height 11 -snakes 2 -turns 40 -rand max -out ../maps/hz_grow_box_11x11_max.json
```

Determinism: these maps iterate slices only, so every command above
must regenerate byte-identically (each was run twice and diffed when
the fixtures were captured); a real order diff is generator
nondeterminism — stop and investigate, don't check it in. The Min game
fixture ends `game_over` (hazard elimination, turn 18); the Max one
runs to the turn limit — raise their `-turns` if a regeneration ever
records a different stop.

## DEV-2815: the expanding hazard maps (hooks-only mode)

`hz_expand_box` — one full concentric ring every 20 turns from a random
start at turn 1. Full at turn `20*D+1`, D = farthest on-board Chebyshev
distance from the start (11x11 Min 161 / Max 181, 25x25 Min 441 / Max
461, 7x7 Min 81, 5x5 Min 41 / Max 61, 19x11 Max 341, 11x19 Min 321).
`hz_expand_scatter` — one cell every 2 turns, ring by ring: full (raw)
at `2*W*H-1` (7x7 97, 11x11 241, 25x25 1249); the 19x11 Max off-board
start leaves one on-board cell unfilled (raw 209 at 417, on-board 208).
Both maps draw `startY` from `Range(…, Width-…)`, so on 19x11 the
MaxRand start lands off the board (box (17,17), scatter (18,18)) —
pushed raw, later rings clipped by `isOnBoard`, the "already full"
check on the RAW hazard length (box final raw 210 / on-board 209;
scatter final raw 209 / on-board 208). The hooks-only sweep (odd sizes
7-25 Min + 11x11 Max, `-turns` = full + one period so the last frame
pins the "already full / out of rings" no-op), the any-size sweep
(5x5, 8x8, 19x11, 11x19 × Min/Max — where the Width-for-Y quirk and
non-square ring clipping show up), and the five game fixtures
(default 15/1/14):

```sh
cd rules/testdata/go-fixtures
for size in 7 9 11 13 15 17 19 21 23 25; do
  go run . -map hz_expand_box -width $size -height $size -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
    -hooksOnly -turns $((20*$size+2)) -recordTurns 1,20,21,40,41,60,61 \
    -rand min -out ../maps/hz_expand_box_${size}x${size}_hooks_min.json
done
go run . -map hz_expand_box -width 11 -height 11 -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
  -hooksOnly -turns 222 -recordTurns 1,20,21,40,41,60,61 \
  -rand max -out ../maps/hz_expand_box_11x11_hooks_max.json

for wh in 5x5 8x8 19x11 11x19; do
  W=${wh%x*}; H=${wh#*x}; T=$((20*(W>H?W:H)+2))
  for rand in min max; do
    go run . -map hz_expand_box -width $W -height $H -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
      -hooksOnly -turns $T -recordTurns 1,20,21,40,41,60,61 \
      -rand $rand -out ../maps/hz_expand_box_${W}x${H}_hooks_${rand}.json
  done
done

for size in 7 9 11 13 15 17 19 21 23 25; do
  go run . -map hz_expand_scatter -width $size -height $size -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
    -hooksOnly -turns $((2*$size*$size+2)) -recordTurns 1,2,3,4,5,6,7 \
    -rand min -out ../maps/hz_expand_scatter_${size}x${size}_hooks_min.json
done
go run . -map hz_expand_scatter -width 11 -height 11 -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
  -hooksOnly -turns 244 -recordTurns 1,2,3,4,5,6,7 \
  -rand max -out ../maps/hz_expand_scatter_11x11_hooks_max.json

for wh in 5x5 8x8 19x11 11x19; do
  W=${wh%x*}; H=${wh#*x}; T=$((2*$W*$H+2))
  for rand in min max; do
    go run . -map hz_expand_scatter -width $W -height $H -snakes 2 -foodSpawnChance 0 -minimumFood 1 \
      -hooksOnly -turns $T -recordTurns 1,2,3,4,5,6,7 \
      -rand $rand -out ../maps/hz_expand_scatter_${W}x${H}_hooks_${rand}.json
  done
done

go run . -map hz_expand_box     -width 11 -height 11 -snakes 2 -turns 70 -rand min -out ../maps/hz_expand_box_11x11_min.json
go run . -map hz_expand_box     -width 11 -height 11 -snakes 2 -turns 70 -rand max -out ../maps/hz_expand_box_11x11_max.json
go run . -map hz_expand_scatter -width 11 -height 11 -snakes 2 -turns 50 -rand min -out ../maps/hz_expand_scatter_11x11_min.json
go run . -map hz_expand_scatter -width 11 -height 11 -snakes 2 -turns 50 -rand max -out ../maps/hz_expand_scatter_11x11_max.json
go run . -map hz_expand_scatter -width 19 -height 19 -snakes 16 -turns 30 -rand min -out ../maps/hz_expand_scatter_19x19_16snakes_min.json
```

Determinism: these maps iterate slices only, so every command above
must regenerate byte-identically (each was run twice and diffed when
the fixtures were captured); a real order diff is generator
nondeterminism — stop and investigate, don't check it in. The game
fixtures end `game_over` (hazard eliminations: box Min turn 22 / Max
turn 66; scatter Min turn 17 / Max turn 45); the 16-snake game runs to
the turn limit with all 16 alive — raise `-turns` if a regeneration
ever records a different stop.

## DEV-2792: the spiral and scatter maps

`hz_spiral` — one hazard every 3 turns from turn 3, growing a clockwise
spiral from a random start in the middle 60% of the board
(`floor(w*0.3)` offsets; the center is the turn-3 special case, the
walk starts one cell right of each ring's top-left corner). Full at
turn `3+12*N*(N+1)`, `N = maxInt(sx, sy, W-sx, H-sy)` — off-board
squares are skipped silently, so a stall is legal (7x7 Max: the start
(4,4) puts ring 2's top row and right column off the board, and the
count stalls at 25 from turn 75). `hz_scatter` — one cell every 2
turns from turn 2, a fixed shuffled permutation of the whole board
revealed two turns at a time; full at turn `2*W*H` (49 on 7x7, 121 on
11x11, 209 on 19x11/11x19). **Never run a scatter game or hooks run
past `-turns 2*W*H+1`**: on turn `2*W*H+2` the index
`positions[(currentTurn-2)/2]` runs past the end and Go panics
(`helpers.go`/`hazards.go` — verified at 7x7 `-turns 100` and 11x11
`-turns 244`); the Rust port returns the same text as an error at the
same turn, and the hooks fixtures stop one turn short of it.

The progression sweep (20 files: every odd size 7–25, Min, 30 turns —
the spiral files carry 10 hazards at turn 30, the scatter files 15;
the 7x7/9x9 spiral and 7x7 scatter games end `game_over` early on
hazard attrition — Go's output, kept), the four game fixtures (default
15/1/14 settings), the four long damage-0 fixtures, the seven
any-size fixtures, and the 16 hooks-only fixtures:

```sh
cd rules/testdata/go-fixtures
for size in 7 9 11 13 15 17 19 21 23 25; do
  for map in hz_spiral hz_scatter; do
    go run . -map $map -width $size -height $size -snakes 2 -turns 30 \
      -rand min -out ../maps/${map}_${size}x${size}_30t_min.json
  done
done

go run . -map hz_spiral  -width 11 -height 11 -snakes 2 -turns 60 -rand min -out ../maps/hz_spiral_11x11_game_min.json
go run . -map hz_scatter -width 11 -height 11 -snakes 2 -turns 60 -rand min -out ../maps/hz_scatter_11x11_game_min.json
go run . -map hz_spiral  -width 11 -height 11 -snakes 2 -turns 60 -rand max -out ../maps/hz_spiral_11x11_game_max.json
go run . -map hz_scatter -width 11 -height 11 -snakes 2 -turns 60 -rand max -out ../maps/hz_scatter_11x11_game_max.json

go run . -map hz_spiral  -width 7 -height 7 -snakes 2 -turns 105 -rand min -hazardDamagePerTurn 0 -out ../maps/hz_spiral_7x7_long_min.json
go run . -map hz_spiral  -width 7 -height 7 -snakes 2 -turns 105 -rand max -hazardDamagePerTurn 0 -out ../maps/hz_spiral_7x7_long_max.json
go run . -map hz_scatter -width 7 -height 7 -snakes 2 -turns 98  -rand min -hazardDamagePerTurn 0 -out ../maps/hz_scatter_7x7_long_min.json
go run . -map hz_scatter -width 7 -height 7 -snakes 2 -turns 98  -rand max -hazardDamagePerTurn 0 -out ../maps/hz_scatter_7x7_long_max.json

go run . -map hz_spiral  -width 8  -height 8  -snakes 2 -turns 30 -rand min -out ../maps/hz_spiral_8x8_30t_min.json
go run . -map hz_scatter -width 8  -height 8  -snakes 2 -turns 30 -rand min -out ../maps/hz_scatter_8x8_30t_min.json
go run . -map hz_spiral  -width 19 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/hz_spiral_19x11_30t_min.json
go run . -map hz_scatter -width 19 -height 11 -snakes 2 -turns 30 -rand min -out ../maps/hz_scatter_19x11_30t_min.json
go run . -map hz_spiral  -width 11 -height 19 -snakes 2 -turns 30 -rand min -out ../maps/hz_spiral_11x19_30t_min.json
go run . -map hz_scatter -width 11 -height 19 -snakes 2 -turns 30 -rand min -out ../maps/hz_scatter_11x19_30t_min.json
go run . -map hz_spiral  -width 20 -height 20 -snakes 2 -turns 30 -rand min -out ../maps/hz_spiral_20x20_30t_min.json

rt() { local N=$1 s="3,6"; for r in $(seq 0 $((N-1))); do s="$s,$((3+6*(r+1)*(2*r+1))),$((3+6*(r+1)*(2*r+3)))"; done; echo "$s"; }
for wh in 7x7 11x11 19x11 11x19; do W=${wh%x*}; H=${wh#*x}
  for R in min max; do
    oX=$((W*3/10)); oY=$((H*3/10))
    if [ "$R" = min ]; then sx=$oX; sy=$oY; else sx=$((W-1-oX)); sy=$((H-1-oY)); fi
    N=$sx; for v in $sy $((W-sx)) $((H-sy)); do [ "$v" -gt "$N" ] && N=$v; done
    go run . -map hz_spiral -width $W -height $H -snakes 2 -foodSpawnChance 0 -minimumFood 1 -hooksOnly \
      -turns $((3+12*N*(N+1)+3)) -recordTurns "$(rt $N)" -rand $R -out ../maps/hz_spiral_${W}x${H}_hooks_$R.json
    q=$((W*H/2))
    go run . -map hz_scatter -width $W -height $H -snakes 2 -foodSpawnChance 0 -minimumFood 1 -hooksOnly \
      -turns $((2*W*H+1)) -recordTurns "2,4,6,$q,$((2*q)),$((3*q))" -rand $R -out ../maps/hz_scatter_${W}x${H}_hooks_$R.json
  done
done
```

Inspected expectations (all verified against the checked-in files):
the game fixtures — spiral Min/Max both `game_over` at turn 38 (12
hazards, one `hazard` elimination); scatter Min `game_over` at turn 36
(18 hazards); scatter Max `turn_limit` at 60 with both snakes alive (30
hazards, 63 food — the chance roll fires every turn under MaxRand, so
food coexists with growing hazards). The long fixtures — spiral Min
`game_over` at turn 100 with 33 hazards (center + rings 0–1 complete +
ring 2's first 8 squares; both snakes die `hazard` at health 0 even
with damage 0); spiral Max `game_over` at 100 stalled at exactly 25
hazards from turn 75 (the off-board skips); scatter longs `turn_limit`
at 98 with exactly 49 unique hazards. The any-size fixtures — the
non-square 19x11/11x19 games end `game_over` at turn 2 (a mutual
head-collision of the randomly-placed CYCLE snakes — Go's output,
kept); 20x20 Min spiral starts at (6,6) (`floor(20*0.3)` = 6 = (20*3)/10,
the float path and integer math agree). The hooks-only fixtures —
final frame turn/hazards: spiral 7x7 Min 366/49, Max 246/49; 11x11
870/121, 678/121; 19x11 and 11x19 2526/209, 2190/209 (198 at turn
2109 under Max — the last ring is part off-board); scatter 7x7 99/49,
11x11 243/121, 19x11 and 11x19 419/209, Min and Max alike. Frame
counts: spiral 12–32, scatter 8. Determinism: both maps' hazard add
order is deterministic, so every command must regenerate
byte-identically (spot-diffed when captured: the game, long and
hooks files were each regenerated and diffed); a real diff is
generator nondeterminism — stop and investigate.

## DEV-2795: the healing pools map

`healing_pools` — fixed single-cell pools (1/2/4 at 7x7/11x11/19x19)
picked from a per-size option table at setup, one removed every
`shrinkEveryNTurns` turns, healing with a negative
`hazardDamagePerTurn`. The setup sweep (2 snakes, Min/Max), the
above-metadata player counts (9/12/16 — Go never enforces
`MaxPlayers: 8`), the six 2-snake healing games, and the 16-snake
healing game (s5 caps at 100 on pool (13,5) at turns 2, 6 and 10):

```sh
cd rules/testdata/go-fixtures
go run . -map healing_pools -width 7  -height 7  -snakes 2  -turns 0 -rand min -out ../maps/healing_pools_7x7_setup_min.json
go run . -map healing_pools -width 7  -height 7  -snakes 2  -turns 0 -rand max -out ../maps/healing_pools_7x7_setup_max.json
go run . -map healing_pools -width 11 -height 11 -snakes 2  -turns 0 -rand min -out ../maps/healing_pools_11x11_setup_min.json
go run . -map healing_pools -width 11 -height 11 -snakes 2  -turns 0 -rand max -out ../maps/healing_pools_11x11_setup_max.json
go run . -map healing_pools -width 19 -height 19 -snakes 2  -turns 0 -rand min -out ../maps/healing_pools_19x19_setup_min.json
go run . -map healing_pools -width 19 -height 19 -snakes 2  -turns 0 -rand max -out ../maps/healing_pools_19x19_setup_max.json
go run . -map healing_pools -width 7  -height 7  -snakes 9  -turns 0 -rand min -out ../maps/healing_pools_7x7_9snakes_setup_min.json
go run . -map healing_pools -width 11 -height 11 -snakes 12 -turns 0 -rand min -out ../maps/healing_pools_11x11_12snakes_setup_min.json
go run . -map healing_pools -width 19 -height 19 -snakes 16 -turns 0 -rand min -out ../maps/healing_pools_19x19_16snakes_setup_min.json
go run . -map healing_pools -width 7  -height 7  -snakes 2 -turns 15 -rand min -foodSpawnChance 15 -minimumFood 1 -hazardDamagePerTurn=-10 -shrinkEveryNTurns=10 -out ../maps/healing_pools_7x7_min.json
go run . -map healing_pools -width 7  -height 7  -snakes 2 -turns 15 -rand max -foodSpawnChance 15 -minimumFood 1 -hazardDamagePerTurn=-10 -shrinkEveryNTurns=10 -out ../maps/healing_pools_7x7_max.json
go run . -map healing_pools -width 11 -height 11 -snakes 2 -turns 25 -rand min -foodSpawnChance 15 -minimumFood 1 -hazardDamagePerTurn=-10 -shrinkEveryNTurns=10 -out ../maps/healing_pools_11x11_min.json
go run . -map healing_pools -width 11 -height 11 -snakes 2 -turns 25 -rand max -foodSpawnChance 15 -minimumFood 1 -hazardDamagePerTurn=-10 -shrinkEveryNTurns=10 -out ../maps/healing_pools_11x11_max.json
go run . -map healing_pools -width 19 -height 19 -snakes 2 -turns 45 -rand min -foodSpawnChance 15 -minimumFood 1 -hazardDamagePerTurn=-10 -shrinkEveryNTurns=10 -out ../maps/healing_pools_19x19_min.json
go run . -map healing_pools -width 19 -height 19 -snakes 2 -turns 45 -rand max -foodSpawnChance 15 -minimumFood 1 -hazardDamagePerTurn=-10 -shrinkEveryNTurns=10 -out ../maps/healing_pools_19x19_max.json
go run . -map healing_pools -width 19 -height 19 -snakes 16 -turns 10 -rand min -hazardDamagePerTurn=-10 -shrinkEveryNTurns=10 -out ../maps/healing_pools_19x19_16snakes_min.json
```

healing_pools: Go removes pools with the unseeded global `math/rand`
(not `settings.GetRand`), so regenerating any 11x11/19x19 game fixture
past `turn == shrinkEveryNTurns` can change which pool goes. The
harness compares hazards exactly only through that turn and checks
removal invariants after it. 7x7 (one pool) and `-turns <= shrink`
fixtures are byte-stable.

## DEV-2796: the sinkholes map

`sinkholes` — a stacked hazard "sinkhole" that opens at the board
centre on turn 1 (the pre-increment turn, no `+1`) and adds a full
filled square (minus its four corners) on top of the earlier ones
every `shrinkEveryNTurns` turns (10 when `<= 0`); hazards stack as
duplicates and damage applies once per entry. The hazard part draws
no RNG, so every command regenerates byte-identically (each file was
regenerated and diffed at capture; a real diff is generator
nondeterminism — stop and investigate). The three listed sizes at
shrink 3 (full spread), the CLI-default cadence 25, the `<= 0` path
(cadence 10, Go's `TestSinkholesMap` setting as a game), and the
any-size cases 8x8 / 5x5 / 19x11 / 11x19 (off-board points stay in
the raw list):

```sh
cd rules/testdata/go-fixtures
go run . -map sinkholes -width 7  -height 7  -snakes 2 -turns 15 -shrinkEveryNTurns 3 -rand min -out ../maps/sinkholes_7x7_shrink3_min.json
go run . -map sinkholes -width 7  -height 7  -snakes 2 -turns 15 -shrinkEveryNTurns 3 -rand max -out ../maps/sinkholes_7x7_shrink3_max.json
go run . -map sinkholes -width 11 -height 11 -snakes 2 -turns 20 -shrinkEveryNTurns 3 -rand min -out ../maps/sinkholes_11x11_shrink3_min.json
go run . -map sinkholes -width 11 -height 11 -snakes 2 -turns 20 -shrinkEveryNTurns 3 -rand max -out ../maps/sinkholes_11x11_shrink3_max.json
go run . -map sinkholes -width 19 -height 19 -snakes 2 -turns 25 -shrinkEveryNTurns 3 -rand min -out ../maps/sinkholes_19x19_shrink3_min.json
go run . -map sinkholes -width 19 -height 19 -snakes 2 -turns 25 -shrinkEveryNTurns 3 -rand max -out ../maps/sinkholes_19x19_shrink3_max.json
go run . -map sinkholes -width 11 -height 11 -snakes 2 -turns 30 -shrinkEveryNTurns 25 -rand min -out ../maps/sinkholes_11x11_shrink25_min.json
go run . -map sinkholes -width 7  -height 7  -snakes 2 -turns 25 -shrinkEveryNTurns 0 -rand min -out ../maps/sinkholes_7x7_shrink0_min.json
go run . -map sinkholes -width 8  -height 8  -snakes 2 -turns 8  -shrinkEveryNTurns 1 -rand min -out ../maps/sinkholes_8x8_shrink1_min.json
go run . -map sinkholes -width 5  -height 5  -snakes 2 -hooksOnly -turns 8  -shrinkEveryNTurns 1 -rand min -out ../maps/sinkholes_5x5_hooks_min.json
go run . -map sinkholes -width 19 -height 11 -snakes 2 -hooksOnly -turns 10 -shrinkEveryNTurns 1 -rand min -out ../maps/sinkholes_19x11_hooks_min.json
go run . -map sinkholes -width 19 -height 11 -snakes 2 -hooksOnly -turns 10 -shrinkEveryNTurns 1 -rand max -out ../maps/sinkholes_19x11_hooks_max.json
go run . -map sinkholes -width 11 -height 19 -snakes 2 -hooksOnly -turns 10 -shrinkEveryNTurns 1 -rand min -out ../maps/sinkholes_11x19_hooks_min.json
go run . -map sinkholes -width 19 -height 19 -snakes 2 -hooksOnly -turns 180 -shrinkEveryNTurns 25 -recordTurns 1,2,26,27,51,52,76,77,101,102,126,127,151,152,176,177 -rand min -out ../maps/sinkholes_19x19_hooks_min.json
```

Hooks-only substitution for 5x5, 19x11 and 11x19: Go's own games for
those sizes end on head/wall collisions at turn 1–2 (the randomly
placed CYCLE snakes die before any layer past the centre — a
game-over the map can't avoid and `_nodmg` can't fix, since the
deaths are collisions, not hazard damage), so hooks-only files cover
their progressions instead. 8x8's game survives long enough to carry
the full spread (149 raw / 135 on-board at frame 6), so it stays a
game fixture. The two shrink3 Max games end `game_over` (7x7 at turn
13 with both snakes dying `hazard`; 11x11 at turn 17) — both on or
after their "nothing grows past here" frames (11 and 17), so they
are kept as-is, no `_nodmg` regeneration. The long 19x19 cadence-25
progression is captured with `-recordTurns` (the growth turns plus
their +1s, and the stop frame 177 which must add nothing).

## DEV-2148: the castle_wall maps

`hz_castle_wall` (11x11, 1–8 players, max 2 food), `hz_castle_wall_lg`
(19x19, 1–8, max 2) and `hz_castle_wall_xl` (25x25, 1–12, max 4) — a
fixed hazard wall whose bridge-flank cells are stacked (damage applies
once per entry, so bridges cost double), snakes start on a shuffled
fixed list, and food comes only from the map's own post hook: nothing
before turn 10, then at most one food per turn from a fixed candidate
list, capped. castle_wall MaxRand *game* fixtures are exact only
through frame 11 (Go's post hook shuffles the package-global food
slice in place; arena's hook shuffles a fresh copy — see
`rules/src/maps/castle_wall.rs`). MinRand fixtures are exact.

```sh
cd rules/testdata/go-fixtures
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 2 -turns 0 -rand min -out ../maps/hz_castle_wall_11x11_setup_2snakes_min.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 2 -turns 0 -rand max -out ../maps/hz_castle_wall_11x11_setup_2snakes_max.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 5 -turns 0 -rand min -out ../maps/hz_castle_wall_11x11_setup_5snakes_min.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 5 -turns 0 -rand max -out ../maps/hz_castle_wall_11x11_setup_5snakes_max.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 8 -turns 0 -rand min -out ../maps/hz_castle_wall_11x11_setup_8snakes_min.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 8 -turns 0 -rand max -out ../maps/hz_castle_wall_11x11_setup_8snakes_max.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 2 -turns 0 -rand min -out ../maps/hz_castle_wall_lg_19x19_setup_2snakes_min.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 2 -turns 0 -rand max -out ../maps/hz_castle_wall_lg_19x19_setup_2snakes_max.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 5 -turns 0 -rand min -out ../maps/hz_castle_wall_lg_19x19_setup_5snakes_min.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 5 -turns 0 -rand max -out ../maps/hz_castle_wall_lg_19x19_setup_5snakes_max.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 8 -turns 0 -rand min -out ../maps/hz_castle_wall_lg_19x19_setup_8snakes_min.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 8 -turns 0 -rand max -out ../maps/hz_castle_wall_lg_19x19_setup_8snakes_max.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 2 -turns 0 -rand min -out ../maps/hz_castle_wall_xl_25x25_setup_2snakes_min.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 2 -turns 0 -rand max -out ../maps/hz_castle_wall_xl_25x25_setup_2snakes_max.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 5 -turns 0 -rand min -out ../maps/hz_castle_wall_xl_25x25_setup_5snakes_min.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 5 -turns 0 -rand max -out ../maps/hz_castle_wall_xl_25x25_setup_5snakes_max.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 9 -turns 0 -rand min -out ../maps/hz_castle_wall_xl_25x25_setup_9snakes_min.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 9 -turns 0 -rand max -out ../maps/hz_castle_wall_xl_25x25_setup_9snakes_max.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 12 -turns 0 -rand min -out ../maps/hz_castle_wall_xl_25x25_setup_12snakes_min.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 12 -turns 0 -rand max -out ../maps/hz_castle_wall_xl_25x25_setup_12snakes_max.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 2 -turns 40 -hazardDamagePerTurn 0 -rand min -out ../maps/hz_castle_wall_11x11_2snakes_hazard0_min.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 2 -turns 40 -hazardDamagePerTurn 0 -rand max -out ../maps/hz_castle_wall_11x11_2snakes_hazard0_max.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 2 -turns 40 -hazardDamagePerTurn 0 -rand min -out ../maps/hz_castle_wall_lg_19x19_2snakes_hazard0_min.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 2 -turns 40 -hazardDamagePerTurn 0 -rand max -out ../maps/hz_castle_wall_lg_19x19_2snakes_hazard0_max.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 2 -turns 40 -hazardDamagePerTurn 0 -rand min -out ../maps/hz_castle_wall_xl_25x25_2snakes_hazard0_min.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 2 -turns 40 -hazardDamagePerTurn 0 -rand max -out ../maps/hz_castle_wall_xl_25x25_2snakes_hazard0_max.json
go run . -map hz_castle_wall    -width 11 -height 11 -snakes 2 -turns 40  -rand min -out ../maps/hz_castle_wall_11x11_2snakes_deadly_min.json
go run . -map hz_castle_wall_lg -width 19 -height 19 -snakes 2 -turns 40  -rand min -out ../maps/hz_castle_wall_lg_19x19_2snakes_deadly_min.json
go run . -map hz_castle_wall_xl -width 25 -height 25 -snakes 2 -turns 110 -rand min -out ../maps/hz_castle_wall_xl_25x25_2snakes_deadly_min.json
```

What Go produced (all 58 double-runs exit 0, byte-identical): the 20
setups are one frame, turn 0, `turn_limit`, empty food, N stacked
3-cell bodies at health 100 and 28/112/160 hazards; the 6 hazard0
games run to `turn_limit` at turn 40 with both walkers alive, first
food at frame 11, medium/lg capped at 2 from frame 12 and xl at 4 from
frame 14; the medium/lg deadly games end `game_over` at turn 22 with
both snakes `hazard` on turn 22, and the xl deadly game ends
`game_over` at turn 100 with both `out-of-health` (no CYCLE loop from
any xl start reaches the wall — all loops stay in the outer moat, so
xl's terminal transition is starvation; medium/lg carry the
hazard-cause coverage). No snake grows in any of the 29 files.

## DEV-2800: the solo_maze map

`solo_maze` (one snake, any board ≥ 7x7): a recursive-division maze,
the snake at the maze origin, one food at a distance, hazard walls
outside the maze, and a regenerated BIGGER maze every time the food is
gone (the level stored as hazards in row y = 0, MSB at x = 0). The
level-up progression can never be captured by a game — no CYCLE walker
eats under Min or Max rand (Min never places food at all; Max's corner
food never gets eaten by a square walker before it dies) — so the
traces use `-hooksOnly -clearFood` to force a level-up every turn.
Byte-stable: no Go map iteration on the output path, so every command
regenerates byte-identically (each was run twice and cmp'd).

```sh
cd rules/testdata/go-fixtures
go run . -map solo_maze -width 7  -height 7  -snakes 1 -turns 30 -rand min -out ../maps/solo_maze_7x7_min.json
go run . -map solo_maze -width 7  -height 7  -snakes 1 -turns 30 -rand max -out ../maps/solo_maze_7x7_max.json
go run . -map solo_maze -width 11 -height 11 -snakes 1 -turns 30 -rand min -out ../maps/solo_maze_11x11_min.json
go run . -map solo_maze -width 11 -height 11 -snakes 1 -turns 30 -rand max -out ../maps/solo_maze_11x11_max.json
go run . -map solo_maze -width 19 -height 19 -snakes 1 -turns 30 -rand min -out ../maps/solo_maze_19x19_min.json
go run . -map solo_maze -width 19 -height 19 -snakes 1 -turns 30 -rand max -out ../maps/solo_maze_19x19_max.json
go run . -map solo_maze -width 19 -height 21 -snakes 1 -turns 30 -rand min -out ../maps/solo_maze_19x21_min.json
go run . -map solo_maze -width 19 -height 21 -snakes 1 -turns 30 -rand max -out ../maps/solo_maze_19x21_max.json
go run . -map solo_maze -width 25 -height 25 -snakes 1 -turns 30 -rand min -out ../maps/solo_maze_25x25_min.json
go run . -map solo_maze -width 25 -height 25 -snakes 1 -turns 30 -rand max -out ../maps/solo_maze_25x25_max.json
go run . -map solo_maze -width 13 -height 9  -snakes 1 -turns 30 -rand min -out ../maps/solo_maze_13x9_min.json
go run . -map solo_maze -width 13 -height 9  -snakes 1 -turns 30 -rand max -out ../maps/solo_maze_13x9_max.json
go run . -map solo_maze -width 11 -height 11 -snakes 1 -turns 4  -rand min -hooksOnly -clearFood -out ../maps/solo_maze_11x11_levelups_min.json
go run . -map solo_maze -width 11 -height 11 -snakes 1 -turns 4  -rand max -hooksOnly -clearFood -out ../maps/solo_maze_11x11_levelups_max.json
go run . -map solo_maze -width 13 -height 9  -snakes 1 -turns 4  -rand min -hooksOnly -clearFood -out ../maps/solo_maze_13x9_levelups_min.json
go run . -map solo_maze -width 13 -height 9  -snakes 1 -turns 4  -rand max -hooksOnly -clearFood -out ../maps/solo_maze_13x9_levelups_max.json
go run . -map solo_maze -width 19 -height 21 -snakes 1 -turns 14 -rand min -hooksOnly -clearFood -out ../maps/solo_maze_19x21_levelups_min.json
go run . -map solo_maze -width 19 -height 21 -snakes 1 -turns 14 -rand max -hooksOnly -clearFood -out ../maps/solo_maze_19x21_levelups_max.json
go run . -map solo_maze -width 25 -height 25 -snakes 1 -turns 18 -rand min -hooksOnly -clearFood -out ../maps/solo_maze_25x25_levelups_min.json
go run . -map solo_maze -width 25 -height 25 -snakes 1 -turns 18 -rand max -hooksOnly -clearFood -out ../maps/solo_maze_25x25_levelups_max.json
```

What Go produced (all 20 double-runs exit 0, byte-identical): the Min
games end `game_over` at turn 3 — the walker self-collides on its
regrown body (levels 0..3, body lengths 3..6, health 100 every frame
from the post-hook reset, row-0 bit counts 0,1,1,2); the Max games run
to `turn_limit` at 31 frames, level 0 throughout, the corner food in
every frame, hazards constant; the traces level up every frame (frame
`i` decodes to level `i`), Max placing the corner food except where it
sits under the previous level's ring (the 11x11 trace's frame 2 and
the 25x25 trace's frame 16 place none).

## DEV-2799: the arcade_maze map

Arcade maze: a fixed 19x21 board (the only supported size), up to 6
snakes, its own food rule in the post hook (`Intn(100) > chance`, one
food per turn from a fixed twelve-point list). The setup Min/Max pair
pins the four-corner shuffle; the game fixtures pin the post-hook
formula (Min spawns every turn, Max at chance 15 never, Max at chance
100 in rotated order, chance 0 never); the deadly fixture pins
eliminated snakes' bodies blocking food cells.

```
go run . -map arcade_maze -width 19 -height 21 -snakes 6 -turns 0  -rand min -out ../maps/arcade_maze_19x21_setup_min.json
go run . -map arcade_maze -width 19 -height 21 -snakes 6 -turns 0  -rand max -out ../maps/arcade_maze_19x21_setup_max.json
go run . -map arcade_maze -width 19 -height 21 -snakes 2 -turns 0  -rand min -minimumFood 0 -out ../maps/arcade_maze_19x21_setup_nofood_min.json
go run . -map arcade_maze -width 19 -height 21 -snakes 2 -turns 60 -rand min -out ../maps/arcade_maze_19x21_min.json
go run . -map arcade_maze -width 19 -height 21 -snakes 2 -turns 60 -rand max -out ../maps/arcade_maze_19x21_max.json
go run . -map arcade_maze -width 19 -height 21 -snakes 2 -turns 40 -rand max -foodSpawnChance 100 -out ../maps/arcade_maze_19x21_max_chance100.json
go run . -map arcade_maze -width 19 -height 21 -snakes 2 -turns 30 -rand min -foodSpawnChance 0 -out ../maps/arcade_maze_19x21_chance0_min.json
go run . -map arcade_maze -width 19 -height 21 -snakes 6 -turns 60 -rand min -hazardDamagePerTurn 100 -out ../maps/arcade_maze_19x21_6snakes_deadly_min.json
```

What Go produced (all 16 double-runs exit 0, byte-identical, 1.3 MB
total): the setup Min heads are the four corners in list order plus
(9,9),(9,13); the setup Max heads rotate the first four by one; the
no-food setup has no food; the Min game ends `game_over` at turn 26
(s0, hazard) with food added one per turn at turns 1-11; the Max game
at chance 15 ends at turn 22 (both hazard) with no food added; the Max
game at chance 100 ends at 26 with food in rotated order at turns
1-11; the chance-0 Min game ends at 22 with no food added; the deadly
6-snake game ends at turn 2 (s4 by hazard at turn 1, s0-s3 at turn 2)
with food (1,1) at turn 1 and (3,11) at turn 2 — and at turn 2 all
four corner candidates (4,7),(14,7),(4,17),(14,17) sit under the
eliminated snakes' bodies (behind (3,11) in the list, so the add
itself doesn't discriminate; the §A unit test pins the filter).
