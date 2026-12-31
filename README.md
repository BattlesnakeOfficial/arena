# Battlesnake Arena

The platform behind [arena.battlesnake.com](https://arena.battlesnake.com) — a competitive
programming game where your web server is the player. Write a server that speaks the
[Battlesnake API](https://docs.battlesnake.com), register it, and the arena runs ranked
games around the clock: automated leaderboards, tournaments with live brackets, and a
game theater for watching matches — even while you sleep.

Arena is the Rust rewrite of play.battlesnake.com: an Axum monolith with server-rendered
Maud templates, PostgreSQL, and a built-in game engine that simulates matches by calling
each snake's `/move` endpoint in parallel.

## Screenshots

Taken from the live site on a schedule by the [Screenshots workflow](.github/workflows/screenshots.yml)
and pushed to the [`screenshots` branch](https://github.com/BattlesnakeOfficial/arena/tree/screenshots).

| Home | Leaderboard |
| --- | --- |
| ![Home page](https://raw.githubusercontent.com/BattlesnakeOfficial/arena/screenshots/screenshots/home-light.png) | ![Leaderboard detail](https://raw.githubusercontent.com/BattlesnakeOfficial/arena/screenshots/screenshots/leaderboard-detail.png) |

| Tournaments | Customizations |
| --- | --- |
| ![Tournaments](https://raw.githubusercontent.com/BattlesnakeOfficial/arena/screenshots/screenshots/tournaments.png) | ![Customizations](https://raw.githubusercontent.com/BattlesnakeOfficial/arena/screenshots/screenshots/customizations.png) |

<details>
<summary>More: dark theme, mobile, game theater</summary>

| Dark theme | Game theater |
| --- | --- |
| ![Home in dark theme](https://raw.githubusercontent.com/BattlesnakeOfficial/arena/screenshots/screenshots/home-dark.png) | ![Game theater](https://raw.githubusercontent.com/BattlesnakeOfficial/arena/screenshots/screenshots/game-theater.png) |

<img src="https://raw.githubusercontent.com/BattlesnakeOfficial/arena/screenshots/screenshots/home-mobile.png" alt="Home on mobile" width="375">

</details>

## What's in the box

- **Ranked leaderboards** — register a snake for Standard 11x11, Royale 11x11,
  Duels 11x11 (two snakes), or Constrictor 11x11, and the matchmaker starts games
  every few minutes.
  Ratings use Weng-Lin (OpenSkill), not Elo; displayed rating is `μ − 3σ`.
- **Tournaments** — single-elimination brackets with seeding, best-of-N matches, live
  round tracking, and a champion's trophy.
- **Game engine** — Rust rules crate simulating Standard games on 7x7 / 11x11 / 19x19
  boards, persisting every turn as a JSONB frame and streaming to viewers over WebSockets.
- **Game theater** — games render in the board viewer with a two-axis theme system: the
  site theme (system / light / dark) and an independent theater preference.
- **Customizations** — snake heads and tails, including partner and community art, with
  per-account unlocks.
- **Play migration** — players from the old play.battlesnake.com can claim their accounts
  by password or email recovery, bringing snakes and unlocks with them.
- **API + CLI** — token-authenticated REST API for snakes, games, and leaderboards
  (used by the `battlesnake` CLI in `cli/`: `cargo install --locked --path cli`).

## Setup

### Prerequisites

- Rust (stable, via [rustup](https://rustup.rs))
- PostgreSQL 14 or later
- `cargo install sqlx-cli` for database commands
- Install the pinned CLI with `cargo install --locked --git https://github.com/coreyja/cja --rev acc382c234cbb5e9f8125e065b8fb9f23c6ad6cd cja-cli`. Run migrations from the repository root before online compilation or `cargo sqlx prepare`.
- Verify the same database with `cja migrate status --manifest-path server/Cargo.toml --source migrations`. See [migration recovery](docs/job-migrations.md) before rolling back.

### Environment Variables

Create a `.envrc` file in the root directory with the following environment variables:

```
export DATABASE_URL="postgresql://localhost:5432/arena"
export GITHUB_CLIENT_ID="your_github_client_id"
export GITHUB_CLIENT_SECRET="your_github_client_secret"
export GITHUB_REDIRECT_URI="http://localhost:3000/auth/github/callback"
```

If you're using [direnv](https://direnv.net/), run `direnv allow` to load these environment variables.

### Process roles

The same `arena` binary can start each long-running component independently.
A component is disabled only when its flag is exactly lowercase `true`.
Every role requires `DATABASE_URL`.

| Role | Environment |
| --- | --- |
| Combined | No disabled flags |
| Web only | `JOBS_DISABLED=true CRON_DISABLED=true` |
| Jobs only | `SERVER_DISABLED=true CRON_DISABLED=true` |
| Cron only | `SERVER_DISABLED=true JOBS_DISABLED=true` |

Run exactly one cron-role process. Cron-only can enqueue scheduled jobs with
`JOBS_DISABLED=true`; a jobs-enabled process must run to execute them. Concurrent
upgraded cron schedulers sharing a database safely commit one enqueue per due
interval, but a legacy scheduler overlapping an upgraded one can double enqueue.
Callback crons (ladder dispatch and the achievement backfill/reconcile
schedulers) run at most once per interval instead; the ladder dispatch's
per-game row lock also keeps overlapping passes from double dispatching.
This change does not split the current deployment.

#### Optional: Eyes telemetry

Setting **both** `EYES_ORG_ID` and `EYES_APP_ID` to valid UUIDs turns on the
[Eyes](https://eyes.coreyja.com) tracing layer, which streams spans and events
alongside the normal log output. Leaving either unset (or empty) simply runs
without it — the default for local development. Setting only one logs a note
and stays off; setting an ID that isn't a UUID is a hard startup error, so a
typo can't silently drop telemetry.

`EYES_URL` overrides the ingest endpoint and defaults to
`https://eyes.coreyja.com`. Production runs without Eyes: eyes-server was
turned off on 2026-11-29, and the deploy workflow no longer sets these.

#### Optional: phone notifications

Messages to the Battlesnake iOS app need Apple push keys in setec and
`BATTLESNAKE_APP_CLIENT_ID`. Without them nothing is sent. See
[docs/phone-notifications.md](docs/phone-notifications.md).

#### Optional: content moderation (Jev)

`TYPESAFE_API_KEY` enables moderation of user-submitted snake names,
tournament names/descriptions, and saved-game titles via the TypeSafe
Jev judgment API. **Unset means no Jev calls; only hard-block hits (the
tiny offline exact-match list of unambiguous slurs) are recorded**, as
`blocked` rows in `moderation_flags` — so the feature is not 100% inert
with no key, but the table stays quiet. Safe to deploy before the secret
exists.

Other knobs (with defaults): `TYPESAFE_MODEL` (`jev-latest`),
`MODERATION_JEV_URL` (`https://api.typesafe.ai/v1/systemone`),
`MODERATION_DEADLINE_MS` (`1500`), `MODERATION_BLOCK_THRESHOLD` (`0.90`),
`MODERATION_NOUL_FLAG_THRESHOLD` (`0.60`). Thresholds were chosen from the
hand-written eval in `docs/moderation-eval-results.md`. Flagged and
blocked submissions land in the `moderation_flags` table, reviewable at
`/admin/moderation`.

Finished games also screen their snakes' **shouts** (DEV-1297): one
post-game Jev call judges the game's distinct shout strings (typically
1–5 per snake), and violating shouts are blanked from replay frames on
all four frame-serving paths (frames API, WebSocket catch-up and
re-fetch, and `/api/games/{id}/details`). Frames in the database are
never rewritten. The unscreened window between game end and job
completion is accepted; **games finished while the key is unset are
never screened**, and **failed games' replays are not screened** (they
never reach the post-completion fan-out). Suppressed shouts also land in
`moderation_flags` (`field_kind = 'snake_shout'`) for the admin queue —
no automatic account action. Shout knobs: `MODERATION_SHOUT_SUPPRESS_THRESHOLD`
(`0.90`) and `MODERATION_SHOUT_MAX_JUDGED` (`100` — strings beyond the
cap are suppressed unjudged, allocated round-robin per snake so a chatty
snake can't starve an opponent's catchphrase out of the judged set). At
ingest, shouts are truncated to 256 chars on a char boundary and
invisible/control characters (zero-width, bidi overrides, Unicode tag
"ASCII smuggling") are stripped — see `docs/shout-moderation-eval-results.md`
for the eval behind the threshold.

### Creating a GitHub App

Sign-in is GitHub OAuth only, so local development needs an app:

1. Go to [GitHub Developer Settings](https://github.com/settings/developers)
2. Click on "New GitHub App"
3. Fill in the required fields:
   - **GitHub App name**: Arena (or any name you prefer)
   - **Homepage URL**: http://localhost:3000
   - **Callback URL**: http://localhost:3000/auth/github/callback
   - **Permissions**: User permissions → read access to email addresses and profile information
   - **Where can this GitHub App be installed?**: Any account
4. Click "Create GitHub App"
5. On the next page, note your **Client ID**
6. Generate a client secret by clicking "Generate a new client secret"
7. Update your `.envrc` file with the new credentials

### Database Setup

```bash
cargo sqlx db create
cja migrate run --manifest-path server/Cargo.toml --source migrations
cja migrate status --manifest-path server/Cargo.toml --source migrations
```

### Running the Application

```bash
cargo run
```

The application will be available at http://localhost:3000

## Development

### Build/Lint/Test Commands

- Build: `cargo build`
- Run: `cargo run`
- Check: `cargo check`
- Lint: `cargo clippy`
- Fix auto-correctable lints: `cargo clippy --fix`
- Format: `cargo fmt`
- Test: `cargo test`

### Database Commands

- Create database: `cargo sqlx db create`
- Drop database: `cargo sqlx db drop`
- Run all migrations: `cja migrate run --manifest-path server/Cargo.toml --source migrations`
- Create new migration: `cargo sqlx migrate add --source migrations <migration_name>`
- Recreate DB from scratch: `cargo sqlx db drop -y && cargo sqlx db create && cja migrate run --manifest-path server/Cargo.toml --source migrations`
- Update query cache: `DATABASE_URL="postgresql://localhost:5432/arena" cargo sqlx prepare --workspace -- --all-targets`


### E2E Testing

End-to-end tests use Playwright and are located in the `e2e/` directory.

#### Setup

```bash
cd e2e
npm install
npx playwright install --with-deps chromium webkit
```

WebKit runs the Head & Tail Studio specs as an iPad (`webkit-ipad` project); everything
else runs on Chromium. Use `--project=chromium` to skip WebKit.

#### Test Database

E2E tests use a separate database (`arena_test`). Create it before running tests:

```bash
DATABASE_URL="postgresql://localhost:5432/arena_test" cargo sqlx db create
DATABASE_URL="postgresql://localhost:5432/arena_test" cja migrate run --manifest-path server/Cargo.toml --source migrations
DATABASE_URL="postgresql://localhost:5432/arena_test" cja migrate status --manifest-path server/Cargo.toml --source migrations
```

#### Running Tests

From the `e2e/` directory:

```bash
# Run tests headless (default)
npm test

# Run tests with browser visible
npm run test:headed

# Run tests in debug mode (step through)
npm run test:debug

# Run tests in UI mode (interactive)
npm run test:ui
```

Note: Tests automatically start the server using `cargo run` with the test database. The first run may take longer due to compilation.

### Live Screenshots

The [Screenshots workflow](.github/workflows/screenshots.yml) runs weekly (and on demand
via `workflow_dispatch`), captures the pages defined in [`live.shots.yml`](live.shots.yml)
from the live site with [shot-scraper](https://github.com/simonw/shot-scraper), optimizes
them with oxipng, and force-pushes a single commit to the `screenshots` branch (main is
ruleset-protected, and PNG churn stays out of its history). Detail pages (leaderboard,
game theater) are discovered from the live site at run time: leaderboard list → detail →
first entry → a recent game, since those IDs aren't stable across seasons.

### Specs

`docs/spec/` describes how Arena behaves, one file per area. So far those are
[rate limits](docs/spec/rate-limits.md) and [OAuth](docs/spec/oauth.md). [Tracey](https://github.com/bearcove/tracey) links each rule to
the code and tests behind it, and CI fails when they stop matching.

The [spec report](https://battlesnakeofficial.github.io/arena/) shows every rule with links to its code
and tests. It is rebuilt on each merge to `main` by `.github/workflows/spec-report.yml`.

A rule is an ID and a sentence:

```markdown
r[rate-limit.limit.general]
A client MUST be limited to 120 requests per minute for everything else.
```

Code and tests point at it with a comment above the item:

```rust
// r[impl rate-limit.limit.general]
// r[verify rate-limit.limit.general]
```

When you change behavior a spec covers:

1. Edit the rule in the same PR, and add a version to its ID (`r[rate-limit.limit.general+2]`).
   `tracey bump` does this for staged files.
2. Update the code and tests, then the version in their comments.
3. Use `verify` only on a test that fails if the rule is broken. Tracey can't check that.

A rule with no code or no test needs a line in `docs/spec/accepted-gaps.txt` saying why. Write rules a
player or API user would notice, and leave implementation details in the other `docs/` files.

To check locally, install [Tracey 1.4.0](https://github.com/bearcove/tracey/releases/tag/v1.4.0) from its
prebuilt binaries. Nothing is compiled:

```bash
scripts/check-spec.py                      # rules, code and tests match
scripts/check-spec.py --base origin/main   # also: changed rules have a new version (commit first)
tracey web --open                          # browse the specs with their code and tests
scripts/build-spec-report.py /tmp/report   # build the public report
```
