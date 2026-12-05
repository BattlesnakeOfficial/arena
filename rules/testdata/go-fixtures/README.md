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

Flags (all with the arena/CLI defaults): `-map` (standard), `-width`
(11), `-height` (11), `-snakes` (2), `-turns` (30), `-rand` ("min"),
`-foodSpawnChance` (15), `-minimumFood` (1), `-hazardDamagePerTurn`
(14), `-shrinkEveryNTurns` (25), `-out` ("-" = stdout).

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
be ints `t` with `1 <= t < turns`, strictly increasing.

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
