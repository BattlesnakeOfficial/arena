# Background-job schema

Arena boot and Play imports pass the application migrations to
`cja::db::migrate_all`. SQLx tests use `arena::MIGRATOR`. Both merge Arena
SQL with the locked framework's `crates/cja/migrations/` in version order.
Keep framework files upstream. Never copy them into Arena.

From the repository root, set DATABASE_URL and run these before compiling
online or preparing the SQLx cache. The source flag selects Arena's root
directory because there is no server/migrations directory.

```sh
cargo install --locked --git https://github.com/coreyja/cja --rev acc382c234cbb5e9f8125e065b8fb9f23c6ad6cd cja-cli
cja migrate run --manifest-path server/Cargo.toml --source migrations
cja migrate status --manifest-path server/Cargo.toml --source migrations
```

## cja pin

Update all six rev entries in server and engine-proxy, the installation
commands here and in both READMEs, and all four CLI installs in rust-tests,
e2e and clip-evidence. Use `cargo update -p PACKAGE --precise FULL_SHA` for
cja, cja-passkey, cja-secret and cja-build. Check for a single sqlx-core.
Review new framework SQL and run status and the merged schema tests.
Stop on conflicts, dirty rows, checksum drift or an unverifiable contract.
Status never repairs the ledger.

## Arena exception to cja migrations §4

Arena created a richer sessions table first and historically omitted
cja AddSessions. Its unconditional CREATE TRIGGER collides with Arena's.
20250413180000 renames the verified active trigger. Framework 20250413182934
keeps the table and recreates the primary trigger. Both call the same
function and assign NOW(). 20250414000000 verifies both before removing
the legacy name. Three successful rows are added below newer versions.
Existing rows remain unchanged. Keep all three steps together.

The job migrations include `dead_letter_jobs`, which retains the payload and
failure details after a job exhausts its retries, and `idx_jobs_fetch_next`, which
supports polling by priority, scheduled time, and creation time.

## Job leases

Arena heartbeats each running job every 30 seconds (`ARENA_JOB_HEARTBEAT_INTERVAL_SECS`).
`ARENA_JOB_RECLAIM_WINDOW_SECS` is the reclaim window since the last successful
heartbeat, default 240 seconds. This allows for roughly 30-second Neon stalls
while keeping dead-worker recovery under five minutes. A roughly 42-minute game
remains exclusively leased while heartbeats succeed. A hard-killed worker's lease
can be reclaimed after four minutes plus the next poll when the database is
healthy. Polling is separate: `ARENA_JOB_POLL_INTERVAL_MS` is 200 ms in production.
`ARENA_JOB_SHUTDOWN_DRAIN_SECS` controls graceful shutdown drain (default 4 seconds).
Arena then allows 2 seconds of exit grace, up to 0.5 seconds for the Eyes
process-shutdown signal, and up to 3 seconds for telemetry flush. These
bounded steps total 4 + 2 + 0.5 + 3 = 9.5 seconds at the defaults; this is
not a bound on process exit. After the supervisor deadline, cja
`Supervisor::run` (via private `run_until`) calls the unbounded
`self.tasks.shutdown().await` join **before** Arena signals Eyes shutdown and
flushes telemetry. `JoinSet::shutdown` cancels async tasks at their next yield
but can wait on synchronous worker code. **After** the telemetry flush, Arena
drops its multi-thread Tokio runtime, which waits for in-flight
`spawn_blocking` work. A GIF render, backup, archive, or turn-retention
operation can therefore take process exit past Cloud Run's fixed 10-second
SIGTERM-to-SIGKILL interval; increasing the drain consumes more of that window.

Arena shares one cja `IdlePollGate` across its workers. With the production
`ARENA_JOB_WORKERS=100`, `ARENA_JOB_IDLE_POLLERS=2`, and 200 ms interval, at
most two workers make periodic idle claims (about 10 claims/second on an empty
queue). A successful autocommit `Job::enqueue` wakes one parked local worker;
direct SQL inserts, due retries, and expired leases are found by the periodic
claims. Notifications are local and may coalesce. The gate does not limit jobs
already running, and priority still orders the next unclaimed row. No database
session features are used.

If heartbeat writes keep failing, cja's watchdog stops the job body before the
lease expires. A later reclaim charges one failed attempt. A panic also charges
an attempt and releases the lock while the worker keeps running. With N retries,
the terminal dead-letter row records N+1 failed attempts. Rows locked by the
pre-heartbeat revision (cja `a6406d7`) have no heartbeat. On the first deploy,
new workers may reclaim one 240 seconds after its `locked_at` if the old
revision has not drained or released it. That charges one attempt and replays
the game from turn zero. This cja bump needs no new migration file.

Watch Cloud Logging for `Job lease watchdog expired`, `Job lease ownership lost`,
`Job failure finalization lost ownership`, `Job completion lost ownership`, and
`Job lease lost; body stopped`. Spikes warrant checking database access, pool
pressure, and the configured reclaim window. A prolonged database outage can
delay reclaim and cause a game to replay from turn zero.

## Cron and dispatch behavior

Since cja #84, a cron tick error is logged and survived: the cron worker keeps
running and the process is not restarted. Since cja #87, a job whose `name` is
not in this binary's registry is released UNCHARGED on an age-scaled delay
(about 30 seconds while the row is young, hourly after an hour, dead-letter
past 14 days) instead of climbing `error_count` — queries that drift on
`error_count` no longer match unknown names during rolling deploys. Since
cja #89, cron due decisions use the database clock, and a future-stamped
`crons.last_run_at` now FIRES the cron immediately instead of pausing it.
Future-stamping was the documented emergency pause lever before #89 — for
`TurnRetentionJob` (a destructive prune) a future stamp would immediately
enqueue a prune batch. Never future-stamp; pause with `cron_pauses` instead:

```sql
INSERT INTO cron_pauses (name, paused_until) SELECT name, now() + interval '4 hours' FROM crons WHERE name = '<JobName>' ON CONFLICT (name) DO UPDATE SET paused_until = EXCLUDED.paused_until, paused_at = clock_timestamp()
```

## Deployment and rollback

Never undo AddSessions or run SQLx revert across this bridge. Its down SQL
drops sessions and the shared update_updated_at_column() used by users,
battlesnakes, games and other tables. Neither guard down is a recovery step.

After even one new row, restarting the old image fails with VersionMissing.
Keep healthy capacity serving and halt rollout on readiness failures. Notify
Arena owners. A normal merged boot resumes from either boundary with timestamp
maintenance intact. Investigate guard failures before retrying.

Before merge, rehearse a compatible recovery image twice in isolated CI at
each of the three boundaries. Start with the immutable serving source and
original locked runner, retaining every old migration plus both guard pairs
and the exact locked AddSessions pair. Verify old-runner rejection separately,
then candidate completion, restart and two merged boots with unchanged data,
ledger and no replay. Record source SHA, digest and results. Block release
without evidence and owner approval. Ship recovery only via normal automatic
CI with owner instruction, outside the Dec 28 through Jan 2 hold. Never edit
the production ledger. Any reconciliation needs a separate reviewed inverse
and idempotence rehearsal under cja §4.

After deployment, verify `/health` identifies the deployed commit and use a
read-only database transaction to check both objects and their migration records:

```sql
BEGIN READ ONLY;
SELECT to_regclass('public.dead_letter_jobs'),
       to_regclass('public.idx_jobs_fetch_next'),
       to_regclass('public.cron_pauses');
SELECT version, success FROM _sqlx_migrations
WHERE version IN (20250413180000, 20250413182934, 20250414000000,
                  20260206200552, 20260703120000,
                  20261107120000, 20261107120001, 20261110120000);
SELECT tgname, tgenabled FROM pg_trigger
WHERE tgrelid = 'sessions'::regclass AND NOT tgisinternal;
-- Exactly update_sessions_updated_at, enabled (O).
ROLLBACK;
```

The isolated `exhausted_job_is_archived_and_worker_continues` test runs the real
cja worker against Arena's migrations. It verifies that an exhausted failing job
leaves the active queue, retains its diagnostic fields in the dead-letter table,
and does not prevent the following healthy job from completing. It now uses a
registered failing job (`LeaderboardRatingUpdateJob` against a nonexistent
game), and `unknown_job_name_is_released_uncharged_and_worker_continues` covers
cja #87's uncharged release of unknown job names.
