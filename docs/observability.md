# Eyes and PostHog observability

Arena declares metrics, alerts, and all four dashboards once in
`server/src/observability_declarations.rs`. `server/src/observability.rs` attaches
them to the full Eyes boot manifest. The post-deploy `posthog-sync` job projects
eligible product, telemetry, and ratio metrics and compatible dashboard items
as tagged PostHog insights. It preserves stat, table, and window presentation
and emits the health tile. Eligibility depends on the metric's query, not just
a `product.*` ID.

Telemetry alerts remain Eyes-only: all Arena alerts use telemetry metrics, and
cja skips them as `PostHog-unsupported: SQL alert payload and NULL evaluation
unverified`.
Links items also remain Eyes-only. The sync reports these items as skipped.
The 90- and 364-day history tiles and 28-day stickiness show no value until
every source has full boundary coverage (see cja's `docs/posthog-sync.md`).

The runtime needs only `POSTHOG_PROJECT_TOKEN`, the public ingestion token,
set in Cloud Run Terraform. It sends OTLP logs and traces with
`service.name=arena` and captures explicit `cja::product_event!` calls. Capture
is lossy and independent of request success. Product capture covers
`user_authenticated`, `battlesnake_created`, `play_claim_succeeded`,
`achievement_earned`, `share_page_view`, `share_action`, and `share_cta_click`.
An acting user's opaque account ID is the PostHog distinct ID; anonymous share
visitors get an anonymous distinct ID. New Eyes and Cloud Logging copies of
the sign-in and Play-claim events omit GitHub and Play usernames. Existing
Eyes telemetry, manifest registration, and heartbeat continue during the trial.
PostHog receives the recorded enqueue `jobs.enqueue` span's Debug `self`, the
run `jobs.run_from_value` span's serialized `value`, and job serde
`error.detail` as Eyes does. These fields can contain background-job payloads
and error text. Named credential headers and known secret query parameters in
`uri`, `url.query`, and referer remain redacted.

The GitHub Actions sync job needs `POSTHOG_PROJECT_ID` as a repo variable and
`POSTHOG_PERSONAL_API_KEY` as a repo secret. They are never runtime settings.
Missing CI settings skip sync with a notice; a successful deploy alone does
not prove a dashboard exists. The management API uses `us.posthog.com`; runtime
ingestion defaults to `us.i.posthog.com`.

Before rollout, confirm the Cloud Run revision has `GCP_LOGGING=true`,
`RUST_LOG=info`, the Eyes IDs, and the `POSTHOG_PROJECT_TOKEN` env name. Check
the boot log for `PostHog OTLP layer configured`, an arena log and trace in
PostHog, a durable boot manifest event, all captured event families, the
tagged PostHog dashboards created by the sync, and the four Eyes dashboards
plus heartbeat.
Run an unchanged second sync and require zero creates, updates, and deletes.
Keep deployment outside every shutdown-email send window.

Arena declares its metrics, alerts, and dashboards in
`server/src/observability_declarations.rs`. `server/src/observability.rs` adds
the rest of its operational contract (process role, HTTP checks, critical jobs)
to the boot manifest and runs the heartbeat. One
boot-stable `ProcessIdentity` is shared by the tracing subscriber, boot manifest,
and heartbeat in both GCP and local tracing paths. Registration is bounded and
best effort after workers start; a registration failure is logged without
stopping Arena. The heartbeat starts only after manifest acceptance. Controlled
startup/worker failures now log their cause and flush Eyes before returning.
Abrupt process death can still lose buffered events; Cloud Logging remains the
source for those final crash messages.

The `arena` process role represents the combined Cloud Run service, with at
least one instance expected. Only enabled features declare HTTP checks, cron
schedules, and critical jobs. This assumes the current combined deployment;
split web/worker deployments need separate role and authority design.
The combined `arena` Eyes manifest remains the current operational contract.
Before deploying split roles with Eyes, give each process a distinct role identity
and coordinate app-wide expected-role and HTTP-monitor declaration authority.

The `arena-operations` dashboard covers HTTP volume/latency, errors, committed
game completions, queue wait, turn database writes, processing overhead, and job
attempts/failures. It uses existing tracing fields. Request counts include
`/health` checks; failure-event counts include retry attempts, not unique jobs.
HTTP duration metrics are microseconds; game timings are milliseconds.

The `arena-product` dashboard defaults to a 30-day range. Most of its
metrics read events (fields present at emission); the owner and snake
tiles read `snake.lifecycle` span rows, on the row written when the span
opens. Per-source and new-user series start at deploy:
pre-deploy events carry no `source` or `new_user` fields, so those charts and
the filtered tiles cover post-deploy data only. `user_id` and `auth_type`
(`session` or `token`) for authenticated requests are queryable: auth code
records them through `cja::server::trace::record_request_user`, and they ride
the `finished processing request` event — filter `target ==
"cja::server::trace"` and read `fields.user_id` / `fields.auth_type`. That
series starts at deploy. Both fields are also on the JSON stdout line, because
`GcpJsonFormatter` prints event fields. So they reach Google Cloud Logging,
where the `_Default` bucket keeps them for 7 days. The privacy policy says
Google Cloud keeps server and load balancer logs "for a short time" and
explicitly lists account identifiers, usernames, email addresses, snake names
and URLs, IP addresses, browser user agents, request URLs and referrers, game
data, and message contents as possible contents.
So it depends on that retention, which is set by hand, not in Terraform. If
the retention grows, or a new kind of personal data reaches these logs, the
policy has to change too. Query them in Eyes, which is where the product
metrics live. `fields.user_id` alone is not a request filter:
`snake.lifecycle` spans and product events such as `user_authenticated` and
`battlesnake_created` also carry `user_id`, so a metric or chart must also
filter on the target or the message. `fields.auth_type` has the same trap:
`user_authenticated` already carries `auth_type` with the values `cli` and
`web`, so `session`/`token` charts need the same filter. A total-requests
count or a denominator must filter on `message == "finished processing
request"`. The target alone also matches `server.request` span rows and
double-counts. Measured on production, 2026-11-03, the same 15 minutes: target
alone 750 rows, target plus message 375. Until the first post-deploy events
reach the lake, the `source` and `new_user` items show `unknown_field` errors.
A cold 30-day lake query can return 503 at about 50 s; a retry then succeeds.
Achievements are counted from the `achievement_earned` event (fields `slug`,
`kind`, `live`, `first`), emitted for live earns only, so those charts start
at deploy. Achievement shares are counted from `share_page_view` (fields
`slug`, `owner_id`, `referrer`), `share_action` (`channel`, `sharer`), and
`share_cta_click` (`cta`). Views exclude the owner, crawlers identified by
User-Agent, and prefetches, so read them as an approximate count of outside
visits. The POST endpoints behind the other two are unauthenticated, so those
counts are best effort. `sharer` on `share_action` is derived server-side
from the session: `owner` when the clicker is the page's owner, `visitor`
otherwise (signed-in others and guests) — the field that separates owner
shares from visitor re-shares of the social links. Achievement clips are counted from the `clip_rendered`
event (fields `result` ∈ `rendered`/`failed`, `ms`, `bytes`,
`achievement_earn_id`), emitted on every render attempt — success and failure
alike — and on terminal `failed` transitions (sweep cleanups carry `ms = 0`,
`bytes = 0`). `ms` measures encode + object put only, not queue wait; a failed
attempt reports the ms it actually spent rendering, so `ms = 0` on a `failed`
event means the attempt bailed out before any render work ran. A
climbing `failed` rate or `ms` trend there is the signal to investigate clip
rendering; the share page and clip route emit nothing.

The dashboard also carries fixed-window tiles (DEV-2062): both active-user
definitions — distinct users with an authenticated request and distinct
owners whose snake played a game — plus active snakes and games played,
each over its own trailing 1-, 7-, or 28-day window, with the definition
and window in the tile's title so the numbers never depend on the page
range. Stickiness tiles show the 1-day and 7-day actives as a percentage
of the 28-day actives for each definition, and source-share tiles show
each source's 7-day share of games played. The 90-day daily and 364-day
Monday-week charts live on the separate `arena-product-history`
dashboard, so the product page never pays for year-long lake scans.
The Monday-week charts run over a trailing window, so the first bucket
starts mid-week or at the lake's history start and has a partial count,
and the current week's bucket at the end is partial too — the last point
reading low is not a drop.
History windows clamp to the lake's history start and show a `data from`
chip until coverage grows (about 2027-09-24 for a full 364 days); a first
load after idle can 503 near 50 s and answers on reload; and the year
charts are projected to outgrow the ~50 s lake call budget around
2027-01..2027-03. Raising that budget is an Eyes code change, tracked in
DEV-2087 (trigger: any 364-day chart over 35 s warm, or 2026-12-31,
whichever comes first). Each active definition's 28-day numbers are only
meaningful about 28 days after its source went live — close-event
`user_id` from DEV-2076's deploy and `snake.lifecycle` from 2026-11-03
(owners ≈ 2026-12-01) — and until then the 28-day tiles read low and
stickiness reads high while still reporting `complete: true`. By-source
numbers start at DEV-2061's deploy on 2026-11-03 (pre-deploy
`game_completed` rows carry a null `source`), so source shares read low
until 2026-11-10 and the by-source weekly charts are empty before that
week; the `data from` chip overstates the active and source fields'
coverage in the same period.

Processing overhead measures elapsed turn-loop time minus elapsed time awaiting
parallel move requests, including persistence and scheduling. The old event
subtracted summed snake latencies, double-counting overlapping requests and
producing negative overhead. The metric now requires
`timing_basis = "elapsed_move_wait"` to exclude those historical measurements;
it has no data until a game completes on the corrected build.

Critical jobs cover game execution, tournament advancement, ratings, and
individual game backups. Every enabled cron participates in Eyes run-health
monitoring through the process role. Named metric thresholds use five-minute
windows, a 30-second ingestion delay, one-minute evaluations, three consecutive
breaches, and two healthy evaluations for recovery:

| Metric | Warning | Critical |
| --- | --- | --- |
| Game queue wait p95 | > 10 seconds | > 30 seconds |
| Turn persistence p95 | > 1 second | > 3 seconds |

These are initial conservative boundaries. A read-only production check on
2026-09-13 observed roughly 297ms queue-wait p95 and 317ms turn-write p95 over an
hour. No-data periods are not outage alerts. Metric evaluations can be incomplete
under query budgets; Eyes exposes that state instead of claiming an exact result.

## Media and exporter hosts

The `arena-media-exporter` dashboard ("Arena media and exporter", 24-hour
range) covers the two legacy hosts Arena serves for outside embeds. PostHog is
its main home, and all eight tiles work there. It reads two INFO log events,
matched by their exact message:

| Message | Emitted | Fields |
| --- | --- | --- |
| `legacy host response` | Once per response on either host | `legacy_host`, `legacy_kind`, `legacy_status`, `legacy_elapsed_ms`, and `legacy_crawler` on exporter GIFs |
| `legacy GIF pool result` | Once per exporter GIF request that reaches the export pool | `legacy_host`, `legacy_kind`, `legacy_result` |

- `legacy_host` is `media` or `exporter`, whichever router answered.
- `legacy_kind` comes from the URL alone: `head`, `tail`, or `other` on the
  media host, and `gif`, `avatar`, `customization`, `ascii`, or `other` on the
  exporter host. It never says whether an item exists or is unreleased.
- `legacy_status` is the exact status code.
- `legacy_elapsed_ms` is the time until the response was ready, including time
  queued for a render. It excludes sending the body.
- `legacy_crawler` is `yes` or `no` from the User-Agent check that share page
  views use. It is a heuristic: a missing User-Agent and prefetches count as
  `yes`, and `no` does not prove a person was there.

| `legacy_result` | Meaning |
| --- | --- |
| `cached` | Served from the saved copy |
| `rendered` | This request started a new render |
| `shared` | Waited on a new render that another request had started |
| `busy` | Rejected with 429 because the pool was full |
| `failed` | Any other error, or the client left while waiting |

The site's own GIF routes share the pool but record neither event. An exporter
request that joins a render the site started counts as `shared`.

The two events do not add up exactly. Requests refused before the pool (bad
dimensions, an unknown game, or Arena's own rate limit) have a status but no
result. A client that leaves early has a `failed` result but no response, and
its render still finishes and can be saved. So `rendered` counts requests that
got a new render, not all the render work done.

The new fields hold no personal data: no path, game ID, User-Agent, or IP
address. The request's existing `finished processing request` line is unchanged.

Limits to remember when reading the charts:

- They count requests that reached Arena. Cloud Armor and Cloud Run refusals
  never appear.
- Logging is best effort, and history ends at PostHog's log retention.
- The coverage guard only checks that Arena has some log row at least 24 hours
  old, not that these fields existed then. On the first day the tiles show a
  partial window. Treat hours before the rollout as unobserved, not as no
  traffic.
- Buckets and categories with no matching rows are absent, not zero. A missing
  p95 bucket means no measurement.
- Compare only intervals that start after the rollout and are fully ingested.

After a rollout, confirm that the sync ran and created the dashboard. Over a
window that starts after the new revision is ready, allow about five minutes
for ingestion, then check that each host's kinds sum to its requests, that the
crawler rows sum to the GIF status rows, and that the totals match the
`finished processing request` logs for the same hosts.

## Release sequence

1. Deploy the Eyes server carrying DEV-2058 (`count_distinct`), DEV-2059
   (per-item windows, history clamping), DEV-2060 (Monday weeks), and
   DEV-2065 (ratio metrics).
2. Publish `eyes-subscriber` 0.10.x from the Eyes repo.
3. Bump cja's subscriber requirement to `0.10` and release cja.
4. Update Arena's lockfile to the published subscriber and released cja
   (confirm exactly one subscriber version with `cargo tree -i
   eyes-subscriber`), then deploy Arena and verify the process role,
   heartbeat, and run-health declarations, all named metrics, both
   thresholds, and all four dashboards in production Eyes.

Local validation before publication uses an uncommitted Cargo patch file for
cja, eyes-query, and eyes-subscriber. Those path overrides must not ship. Live
notification delivery additionally depends on Eyes' Discord webhook configuration.

## Game and job investigation evidence

Each `run_game` invocation has an `arena.game` span carrying `game_id` at
creation, nested under its cja job attempt. Its phases are `load_game`,
`resume_game` (a re-run of a `Running` game), `reset_game` (retries that
cannot resume), `prepare_snakes`, `start_snakes`, `request_moves`,
`persist_turn`, `end_snakes`, `finish_game`, and `post_completion`.

An `arena.game.phase` span carries game ID, phase, the applicable turn,
`event_type=game_phase`, and `state=started`; its creation is the start receipt.
Exactly one event with `event_type=game_phase` follows, with `state` set to
`completed`, `failed`, or `cancelled` if execution unwinds normally. A phase
with only its span has started but never finished.
Terminal events include elapsed milliseconds; failures preserve the error cause
chain. `finish_game` completes only after the database commit, and follow-up
jobs are a separate phase. An interrupted future never emits `completed`.

A re-run of a `Running` game (deploy, SIGKILL, OOM, or a same-revision
instance replacement) emits one INFO event with `event_type=game_resumed`
(fields `game_id`, `resumed_from_turn`, `job_attempt`, `royale_seed_source`)
when it resumes from the last committed turn, or one WARN with `event_type=game_resume_fallback`
(fields `game_id`, `reason`, `detail`) when it cannot. `reason` is a stable
slug: `no_turns_persisted` (the previous attempt died before turn 0
committed — expected in small numbers during deploy waves),
`no_resume_state` (turns exist but no resume state — a pre-DEV-1569 binary),
`unparseable_resume_state`, or `snapshot_validation_failed`.

`royale_seed_source` says where a resumed game's Royale hazard seed came from:

- `stored`: saved with the resume state.
- `game_id`: a Royale game started before the seed column existed, expected only
  right after that deploy. This value on a game started after the deploy is a bug.
- `not_applicable`: not a Royale game.

The seed itself is secret while the game runs and is never logged.

Turn persistence has nested phases with the same lifecycle contract:

| Phase | Measured operation |
| --- | --- |
| `persist_turn.acquire_frame_connection` | The transaction `begin()` — checkout of the single connection the whole turn commits on |
| `persist_turn.insert_frame` | Frame INSERT on the transaction connection |
| `persist_turn.insert_snake` | One snake move INSERT on the same transaction connection |

Every stage carries game ID and turn at span creation and inherits the job/game
trace. `eyes investigate --game <UUID> --since 1h` includes these invocations.
The connection acquisition covers pool checkout or opening a connection; insert
timing includes the database round trip and row decoding, not just server CPU.
The turn row, every snake move, and the live resume state commit in one
transaction on that connection, so a committed turn is always complete; the
live-viewer trigger fires at commit, so notification is not a phase.
The enclosing `persist_turn` duration includes these stages, so summing parent
and child durations double-counts time. Routine stage fields contain no frame
payloads, SQL parameters, or credentials.

Abrupt process death can prevent both the terminal event and buffered startup
information from arriving. An unmatched start means the phase has no observed
terminal event, not proof that its worker crashed. Correlate the containing job
attempt, process instance heartbeat, deployment, and Cloud Run logs.

### Phase levels

Phases are a closed set (`game_progress::Phase`). Per-turn phases
(`request_moves`, `persist_turn`, and the `persist_turn.*` stages) emit their
start span and `completed` event at DEBUG, which Eyes keeps in Postgres for 2
days and in its lake after that. Once-per-game phases (`load_game`,
`resume_game`, `reset_game`, `prepare_snakes`, `start_snakes`, `end_snakes`,
`finish_game`, `post_completion`) stay at INFO, which Postgres keeps for
longer. `failed` is ERROR and `cancelled` is WARN for every phase, so a
failure never ages out early. The per-turn `db_write_latency` and
`scheduler_jitter` metric events stay at INFO because named metrics and
thresholds read them over 24-hour and 7-day windows.

Per-turn telemetry reaches Eyes only while the tracing filter admits DEBUG for
arena. PostHog also needs `POSTHOG_LOG_LEVEL` (default `info`) to admit DEBUG.
Production pins `RUST_LOG=info`, so DEBUG per-turn phase events are omitted from
Eyes, PostHog, and Cloud Logging. For a targeted diagnostic,
`RUST_LOG=info,arena=debug` admits them to Eyes and Cloud Logging; PostHog keeps
dropping them unless `POSTHOG_LOG_LEVEL` is lowered too. Restore `info`
afterward to avoid the per-turn volume.

To cut stdout volume without touching Eyes, set `ARENA_STDOUT_LOG` (same
directive syntax as `RUST_LOG`). It narrows only the JSON stdout layer:
`warn` keeps warnings and errors, and `off` silences stdout entirely. Panics
and `main`'s exit report go to stderr outside tracing, so they survive either
setting. On Cloud Run, stdout feeds Cloud Logging's logs-based metrics, so
leave it unset there.

Cja's enqueue receipt (`event_type=job_enqueued`) identifies the persisted job
UUID, which matches `job.id` on the later worker attempt. Enqueue spans alone
include failed attempts and are not proof that work entered the queue.

Since the cja bump to rev `7fecf45` (cja #116, DEV-3255), the worker's
outcome log events carry the claimed job's identity: `job.name` and
`job.context` appear on "Job Ran" (info), "Job Errored" (error), "Job
failed, retry scheduled" (warn), and the dead-letter lines, all with target
`cja::jobs::worker`. Job outcomes therefore classify by type and origin
without a per-run `job_id` lookup — Blink (DEV-2813) reads exactly these
fields from PostHog log records.

## Telemetry delivery

Production used `EYES_TRANSPORT=batching` with eyes-subscriber 0.8.1 or later
until Eyes was turned off (2026-11-29); prod now runs with no `EYES_*` set.
The serial HTTP default sends one event per request and fell roughly 35 minutes
behind during live games even while process heartbeats remained fresh. Batches
flush up to 500 events at a time or after one second, preserving buffered events
through failed requests. A fresh heartbeat proves process liveness, not event
delivery freshness. Verify a completed game's final phase and completion receipt
in Eyes after rollout, alongside the source Cloud Logging records.

## Retention

The boot manifest declares DEBUG retention of 2 days
(`observability::DEBUG_RETENTION_DAYS`). Every other level keeps Eyes' server
default. Eyes routes each row into a per-level retention class and drops expired
DEBUG data from Postgres a day at a time, instead of deleting rows. Eyes' lake
keeps a copy of every row, and queries over older windows read from it.

Routing starts only when `eyes --app <arena app id> retention` reports
`routing_active: true`. That requires the classes to be ready and today's
partition to be class-partitioned. DEBUG rows stored before then keep the
30-day default. Move telemetry to DEBUG only after routing is active
(DEV-1568).
