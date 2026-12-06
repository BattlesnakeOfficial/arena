// Command go-map-fixtures runs a Go map for N turns at a given size and
// RNG mode, and writes JSON of hazards, food, snakes and the issued
// moves per turn. It is the producer for the checked-in fixtures under
// rules/testdata/maps/ — the Rust map layer (rules/src/maps/) proves it
// reproduces these boards through rules/tests/map_fixtures.rs.
//
// Pinned to github.com/BattlesnakeOfficial/rules @ 87e094e via go.mod.
// See README.md for the exact regenerate commands.
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/BattlesnakeOfficial/rules"
	"github.com/BattlesnakeOfficial/rules/maps"
)

// The scripted move CYCLE (the CLI's default deterministic policy):
// move for turn t (0-based, pre-increment) and snake index i (in
// snake-ID order) = CYCLE[(t+i)%4], issued only for alive snakes.
var CYCLE = []string{"up", "right", "down", "left"}

type pointJSON struct {
	X int `json:"x"`
	Y int `json:"y"`
}

type snakeJSON struct {
	ID               string      `json:"id"`
	Body             []pointJSON `json:"body"`
	Health           int         `json:"health"`
	EliminatedCause  string      `json:"eliminatedCause"`
	EliminatedBy     string      `json:"eliminatedBy"`
	EliminatedOnTurn int         `json:"eliminatedOnTurn"`
}

type moveJSON struct {
	ID   string `json:"id"`
	Move string `json:"move"`
}

type frameJSON struct {
	Turn    int         `json:"turn"`
	Moves   []moveJSON  `json:"moves"`
	Food    []pointJSON `json:"food"`
	Hazards []pointJSON `json:"hazards"`
	Snakes  []snakeJSON `json:"snakes"`
}

type settingsJSON struct {
	FoodSpawnChance     int `json:"foodSpawnChance"`
	MinimumFood         int `json:"minimumFood"`
	HazardDamagePerTurn int `json:"hazardDamagePerTurn"`
	ShrinkEveryNTurns   int `json:"shrinkEveryNTurns"`
}

type fixtureJSON struct {
	Map      string       `json:"map"`
	Width    int          `json:"width"`
	Height   int          `json:"height"`
	Snakes   []string     `json:"snakes"`
	Rand     string       `json:"rand"`
	Turns    int          `json:"turns"`
	Settings settingsJSON `json:"settings"`
	// Hooks-only mode (DEV-2793): the hooks loop below ran instead of
	// the game loop. Both omitempty, so game fixtures stay
	// byte-identical.
	HooksOnly   bool        `json:"hooksOnly,omitempty"`
	RecordTurns []int       `json:"recordTurns,omitempty"`
	ClearFood   bool        `json:"clearFood,omitempty"`
	Frames      []frameJSON `json:"frames"`
	Stopped     string      `json:"stopped"`
}

func recordFrame(turn int, moves []rules.SnakeMove, board *rules.BoardState) frameJSON {
	frame := frameJSON{
		Turn:    turn,
		Moves:   []moveJSON{},
		Food:    []pointJSON{},
		Hazards: []pointJSON{},
		Snakes:  []snakeJSON{},
	}
	for _, m := range moves {
		frame.Moves = append(frame.Moves, moveJSON{ID: m.ID, Move: m.Move})
	}
	for _, p := range board.Food {
		frame.Food = append(frame.Food, pointJSON{X: p.X, Y: p.Y})
	}
	// Every hazard entry, including duplicates and off-board
	// bookkeeping points (snail's pending tails have y >= height).
	for _, p := range board.Hazards {
		frame.Hazards = append(frame.Hazards, pointJSON{X: p.X, Y: p.Y})
	}
	for _, s := range board.Snakes {
		js := snakeJSON{
			ID:               s.ID,
			Body:             []pointJSON{},
			Health:           s.Health,
			EliminatedCause:  s.EliminatedCause,
			EliminatedBy:     s.EliminatedBy,
			EliminatedOnTurn: s.EliminatedOnTurn,
		}
		for _, p := range s.Body {
			js.Body = append(js.Body, pointJSON{X: p.X, Y: p.Y})
		}
		frame.Snakes = append(frame.Snakes, js)
	}
	return frame
}

func fatal(format string, args ...any) {
	fmt.Fprintf(os.Stderr, format+"\n", args...)
	os.Exit(1)
}

func main() {
	mapID := flag.String("map", "standard", "map ID (maps.GetMap)")
	width := flag.Int("width", 11, "board width")
	height := flag.Int("height", 11, "board height")
	snakeCount := flag.Int("snakes", 2, "number of snakes (s0..s{N-1})")
	turns := flag.Int("turns", 30, "turn limit")
	randMode := flag.String("rand", "min", `"min" | "max" | a nonzero decimal seed`)
	foodSpawnChance := flag.Int("foodSpawnChance", 15, "rules.ParamFoodSpawnChance")
	minimumFood := flag.Int("minimumFood", 1, "rules.ParamMinimumFood")
	hazardDamagePerTurn := flag.Int("hazardDamagePerTurn", 14, "rules.ParamHazardDamagePerTurn")
	shrinkEveryNTurns := flag.Int("shrinkEveryNTurns", 25, "rules.ParamShrinkEveryNTurns")
	hooksOnly := flag.Bool("hooksOnly", false, "run only the map hooks each turn (no ruleset, no moves, no game-over check) — the loop of Go's own maps tests")
	recordTurns := flag.String("recordTurns", "", "comma-separated turns to record besides frame 0 and the final frame (requires -hooksOnly)")
	clearFood := flag.Bool("clearFood", false, "empty the food before each turn's hooks (requires -hooksOnly)")
	out := flag.String("out", "-", "output path (\"-\" = stdout)")
	flag.Parse()

	// -clearFood: only meaningful in hooks-only mode (the game loop's
	// food is the ruleset's, not the map's to clear).
	if *clearFood && !*hooksOnly {
		fatal("-clearFood requires -hooksOnly")
	}

	// -recordTurns: parse up front so a bad argument fails fast. Each
	// entry must be an int t with 1 <= t < turns, strictly increasing;
	// listing turns only makes sense in hooks-only mode (the game loop
	// records every turn already).
	recordSet := map[int]bool{}
	var recordTurnsList []int
	recordAll := *recordTurns == ""
	if !recordAll {
		if !*hooksOnly {
			fatal("-recordTurns requires -hooksOnly")
		}
		last := 0
		for _, part := range strings.Split(*recordTurns, ",") {
			t, err := strconv.Atoi(strings.TrimSpace(part))
			if err != nil || t < 1 || t >= *turns {
				fatal("-recordTurns entries must be ints t with 1 <= t < turns (got %q)", part)
			}
			if t <= last {
				fatal("-recordTurns entries must be strictly increasing (got %d after %d)", t, last)
			}
			last = t
			recordSet[t] = true
			recordTurnsList = append(recordTurnsList, t)
		}
	}

	// 1. Resolve the map; an unknown map exits 1.
	gameMap, err := maps.GetMap(*mapID)
	if err != nil {
		fatal("map: %v", err)
	}

	// 2. Build the settings bag: params + the RNG mode. A seed of 0 or
	// an unparsable seed exits 1 — Go's GetRand falls back to the global
	// RNG at seed 0, which is nondeterministic.
	params := map[string]string{
		rules.ParamFoodSpawnChance:     strconv.Itoa(*foodSpawnChance),
		rules.ParamMinimumFood:         strconv.Itoa(*minimumFood),
		rules.ParamHazardDamagePerTurn: strconv.Itoa(*hazardDamagePerTurn),
		rules.ParamShrinkEveryNTurns:   strconv.Itoa(*shrinkEveryNTurns),
	}
	settings := rules.NewSettings(params)
	switch *randMode {
	case "min":
		settings = settings.WithRand(rules.MinRand)
	case "max":
		settings = settings.WithRand(rules.MaxRand)
	default:
		seed, err := strconv.ParseInt(*randMode, 10, 64)
		if err != nil || seed == 0 {
			fatal("-rand must be \"min\", \"max\", or a nonzero decimal seed (got %q)", *randMode)
		}
		settings = settings.WithSeed(seed)
	}

	// 3. Snake IDs.
	snakeIDs := make([]string, 0, *snakeCount)
	for i := 0; i < *snakeCount; i++ {
		snakeIDs = append(snakeIDs, fmt.Sprintf("s%d", i))
	}

	// 4. The ruleset: standard stages, solo game-over when fewer than
	// two snakes. The builder type is unexported — chain it in one
	// expression.
	ruleset := rules.NewRulesetBuilder().
		WithSettings(settings).
		WithSolo(*snakeCount < 2).
		NamedRuleset("standard")

	// 5. Setup + the init pass (mirrors Go's CLI initializeBoardFromArgs;
	// a no-op at turn 0 for every standard stage, but run for parity).
	board, err := maps.SetupBoard(gameMap.ID(), settings, *width, *height, snakeIDs)
	if err != nil {
		fatal("setup: %v", err)
	}
	_, board, err = ruleset.Execute(board, nil)
	if err != nil {
		fatal("init execute: %v", err)
	}

	fixture := fixtureJSON{
		Map:    gameMap.ID(),
		Width:  *width,
		Height: *height,
		Snakes: snakeIDs,
		Rand:   *randMode,
		Turns:  *turns,
		Settings: settingsJSON{
			FoodSpawnChance:     *foodSpawnChance,
			MinimumFood:         *minimumFood,
			HazardDamagePerTurn: *hazardDamagePerTurn,
			ShrinkEveryNTurns:   *shrinkEveryNTurns,
		},
		HooksOnly:   *hooksOnly,
		RecordTurns: recordTurnsList,
		ClearFood:   *clearFood,
	}

	// 6. Frame 0 (the setup output), then the turn loop in Go's
	// createNextBoardState order: game-over check, moves, map
	// pre-update, ruleset stages, map post-update, turn += 1.
	fixture.Frames = append(fixture.Frames, recordFrame(board.Turn, nil, board))
	stopped := "turn_limit"
	if *hooksOnly {
		// Hooks-only mode (DEV-2793): the loop of Go's own maps tests
		// (see TestDirectionalExpandingBoxMap) — pre → post →
		// turn += 1 with no ruleset stages, no moves and no game-over
		// check, so a board-filling progression no surviving game
		// reaches can be captured. Frames are recorded like frame 0
		// (no moves), at turn 0, the -recordTurns entries and the final
		// turn — with -recordTurns empty, every turn.
		for board.Turn < *turns {
			// DEV-2800: -clearFood empties the food before each turn's
			// hooks — the solo_maze level-up traces force a level-up every
			// turn this way (no CYCLE-walking snake ever eats under
			// MaxRand, so a game can never capture the progression).
			if *clearFood {
				board.Food = []rules.Point{}
			}
			board, err = maps.PreUpdateBoard(gameMap, board, settings)
			if err != nil {
				fatal("pre-update: %v", err)
			}
			board, err = maps.PostUpdateBoard(gameMap, board, settings)
			if err != nil {
				fatal("post-update: %v", err)
			}
			board.Turn += 1
			if recordAll || recordSet[board.Turn] || board.Turn == *turns {
				fixture.Frames = append(fixture.Frames, recordFrame(board.Turn, nil, board))
			}
		}
	} else {
		for board.Turn < *turns {
			var gameOver func(*rules.BoardState, rules.Settings, []rules.SnakeMove) (bool, error)
			if *snakeCount < 2 {
				gameOver = rules.GameOverSolo
			} else {
				gameOver = rules.GameOverStandard
			}
			over, err := gameOver(board, settings, nil)
			if err != nil {
				fatal("game over check: %v", err)
			}
			if over {
				stopped = "game_over"
				break
			}

			moves := []rules.SnakeMove{}
			for i, s := range board.Snakes {
				if s.EliminatedCause != rules.NotEliminated {
					continue
				}
				moves = append(moves, rules.SnakeMove{
					ID:   s.ID,
					Move: CYCLE[(board.Turn+i)%4],
				})
			}

			board, err = maps.PreUpdateBoard(gameMap, board, settings)
			if err != nil {
				fatal("pre-update: %v", err)
			}
			_, board, err = ruleset.Execute(board, moves)
			if err != nil {
				fatal("execute turn %d: %v", board.Turn, err)
			}
			board, err = maps.PostUpdateBoard(gameMap, board, settings)
			if err != nil {
				fatal("post-update: %v", err)
			}
			board.Turn += 1

			fixture.Frames = append(fixture.Frames, recordFrame(board.Turn, moves, board))
		}
	}
	fixture.Stopped = stopped

	// 7. Marshal and write.
	data, err := json.MarshalIndent(fixture, "", "  ")
	if err != nil {
		fatal("marshal: %v", err)
	}
	data = append(data, '\n')

	if *out == "-" {
		_, err = os.Stdout.Write(data)
	} else {
		err = os.WriteFile(*out, data, 0o644)
	}
	if err != nil {
		fatal("write: %v", err)
	}
}
