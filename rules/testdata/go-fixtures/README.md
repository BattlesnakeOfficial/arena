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
