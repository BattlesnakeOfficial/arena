# Game archive

Arena archives every completed game to object storage and serves old replays
from it. This page covers the object layout, who writes and reads, and the
serving and failure rules.

## Bucket and object layout

- Bucket: `battlesnake-game-backups` (env `GCS_BUCKET`; unset in dev/e2e).
- Play v1/v2 objects: `games/YYYY/MM/DD/<engine-game-id>.json.zst` — a
  `GameExport` (`engine_models.rs`): `{game, frames, exported_at}` for v1
  (zstd 3, snake URLs inside), `{archive_version, game_id, game, frames,
  exported_at}` for v2 (zstd 9, snake `URL`/`ProxyURL`/`APIVersion` omitted).
  `game` is `EngineGame`-shaped.
- Native objects (DEV-1980): `native/YYYY/MM/DD/<arena-game-id>.json.zst` —
  `{archive_version, game_id, game, frames, exported_at}` where `game` is a
  `NativeGameHeader` (NOT `EngineGame`-shaped) and `frames` are raw
  `turns.frame_data` values. Failed-era exports (the archiving job's
  header read said `failed`) go to
  `native/YYYY/MM/DD/<arena-game-id>.failed.json.zst` instead (DEV-3005:
  a failed-era export — a partial prefix whenever the sweeper raced a
  live runner — can never overwrite the finished-era object at the
  canonical key; the era is frozen into the key before the put, so this
  holds even for a put already in flight across a failed→finished
  transition).

## Who writes

- The Play engine-DB writer (`backup.rs`: hourly discovery, single-game
  backup, the streamed `ExportWriter`) was removed (DEV-1545) after the
  post-close count verified 236,738/236,738 engine games archived
  (0 absent); arena no longer reads the engine DB.
- DEV-1980's `native_backup.rs` writes through the
  `AppState.object_store` seam.
- Since DEV-2989 the runner enqueues `NativeBackupSingleGameJob` in its
  post-completion phase, so a finished native game is archived within
  minutes of finish; hourly discovery remains the safety net (failed
  flips, missed enqueues, retries) and still owns the backlog tier.

## Play history walk (DEV-1984) — historical

The play-history archive walk was a cron-driven, resumable walk over
engine `games` in `(created, id)` order from the oldest
(`play_history_walk.rs`, every 5 min). It replaced the fork-join
`backup_batches` chain, which is dead: its completion arithmetic could
never be satisfied once a job's count was lost (batch 11 stalled
2026-01-27 with `jobs_enqueued = 501` against a discovery `LIMIT 500`).
The walk backfilled every un-archived engine game oldest-first and
finished with 236,738/236,738 archived; it was removed (DEV-1545)
after Play closed 2026-11-30. The `backup_batches`,
`play_history_walk_cursor`, and `play_archive_exceptions` tables remain
as the record: reasons for any permanently unarchivable engine game
live in `play_archive_exceptions`.

`NativeBackupSingleGameJob` and `PruneGameTurnsJob` share the `"archive"`
cja `PerProcessShared` key (limit 1, enforced at claim) — the
`native_backup.rs`/`turn_retention.rs` sections below describe this.

## Dropped-fields repair (DEV-2344) — completed

The January 2026 fork-join backfill exported through typed structs that
lacked three engine JSON keys — serde ignores unknown fields — so 1,024
v1 objects under `games/1970/01/01/` were missing them: snake `Team`,
header `Mode`, and header `MaxTurnsToNextFoodSpawn`. The repair
re-archived all of them: 1,024/1,024 queue rows `done` as of 2026-11-14.
The sweep/repair code (`DroppedFieldsRepairSweepJob` /
`DroppedFieldsRepairGameJob`) was removed (DEV-1545).

The `dropped_fields_repair_queue` rows are retained precisely as the
rollback record — each row captured the pre-repair pointers, and the old
v1 objects under `games/1970/01/01/` are still in place:

```sql
UPDATE games g
SET gcs_path = q.old_gcs_path, archive_version = q.old_archive_version
FROM dropped_fields_repair_queue q
WHERE g.engine_game_id = q.engine_game_id
  AND q.status = 'done';
```

(scope per game or run for all `done` rows — the old v1 objects are
still in place.)

## Who reads

- `archive.rs` reads through the same `AppState.object_store` Arc (`get`)
  and serves the public endpoints: `GET /api/games/{id}`,
  `GET /api/games/{id}/frames`, `GET /api/games/{id}/events` (websocket),
  and the `/games/{id}` page. All four accept either an arena `game_id` or
  a Play game id (`games.engine_game_id`).
- Decoded archives are cached in-process as raw JSON text, bounded by
  `ARCHIVE_CACHE_MAX_BYTES` (default 64 MiB; 0 disables caching). Failed
  rows are never cached (DEV-3002): a failed game's object can be a
  partial prefix that a still-failed game's re-archive overwrites at the
  same `.failed` key (DEV-3005), and the cache cannot distinguish
  same-path bytes — so failed rows fetch on every load, and every other
  archive-served row caches as before (a finished row's canonical key is
  only ever written by finished-era exports, so its cached bytes are
  stable). Same-game loads singleflight; decompression and page
  parsing run on the blocking pool under a 2-permit semaphore.

## Serving rule

A row serves from the archive iff it has `gcs_path` set and is terminal
(`finished`/`failed`) — archive-first (DEV-3002), regardless of whether
`turns` still has frames: a finished native game serves from its object
as soon as the backup job records the pointer (~1h after finish), not
only after the 30-day turn prune. Live games always take the DB/live
path. All 5.6M prod stub rows were verified `finished` on 2026-10-31
(the only writer of `engine_game_id` hardcodes that status). A
hypothetical non-terminal stub takes the DB path and serves
`{Game, LastFrame: null}` — never a silent 404.

Accepted edges: a failed game whose object is a partial prefix (the
sweeper race — archived mid-run, straggler turns after) serves that
prefix for up to the 30-day retention window, self-healed by the
prune's pointer clear + re-archive (and its loads are uncached, so the
moment the re-archive lands every viewer fetches the complete object);
a finished row's canonical object can no longer be overwritten by a
failed-era straggler put (DEV-3005: distinct keys, era frozen before the
put — the only writers of a canonical key are finished-era exports,
whose frames are complete); and a GCS read failure or missing object
now fails replays for every archived terminal game — see Failure
semantics below.

## Row-decides rule

The `games` row — never the object — decides how `Game` is served:

- `engine_game_id IS NOT NULL` ⇒ Play: the archived `EngineGame` header is
  validated at decode time and served (its real `Width`, `Height`,
  `Ruleset`, `RulesetName`, `Map`, `Source`, `Created`, …; status still
  comes from the row).
- `engine_game_id IS NULL` ⇒ native: the header is ignored and `Game` is
  built from the arena row via the same constructor the DB path uses, so a
  native game's `Game` is byte-identical before and after `turns` pruning
  (DEV-1981).

## Failure semantics

- Unknown id (no row under either id): 404.
- Row has `gcs_path` but the object is missing: 404 to the client plus an
  ERROR log with the game id and path — that is archive data loss.
- Storage error, timeout (10 s fetch cap), or corrupt/oversized object
  (64 MiB caps before and after decompression): 500; nothing partial is
  cached. The websocket uses its usual error-event-then-close behavior.
- Since DEV-3002 a GCS read failure or missing object fails replays for
  EVERY archived terminal game (not only pruned ones); the `turns` rows
  in Postgres are a revert-time rollback copy, not a runtime fallback —
  recovery is a code revert or an object restore.

## Turn retention (pruning, DEV-1981)

`turns`/`snake_turns` rows for archived native games are deleted after a
retention window, once the archive object's CONTENT is confirmed. Replay
serving no longer depends on prune state (DEV-3002): the prune is the
content-confirmed deletion of the redundant `turns` copy, not the switch
that moves serving onto the archive. Env
`ARENA_TURN_RETENTION_DAYS` (default 30, clamped ≥ 1; large values
effectively disable pruning).

**Prune predicate** (hourly discovery, oldest-first, `LIMIT 2000`/run):
native (`engine_game_id IS NULL`), terminal (`finished`/`failed`),
`archived_at` set with `archive_version = 2` and a `gcs_path`, older than
retention, not yet pruned (`turns_pruned_at IS NULL`), and no
`game_battlesnakes` link inside the active-week backfill's rescan window
(the cursor minus 1 day — the backfill rescans from
`scanned_through - 1 day` and its `legacy_finishes` reads turns, so a
prune inside that window could re-credit a WRONG week). The predicate's
partial index is `games_turns_prunable_idx`; rows leave it when
`turns_pruned_at` is set, which is also the idempotency marker.

**Invariant (DEV-2178)**: the `games` CHECK
`games_pruned_requires_archive_check` enforces
`turns_pruned_at IS NULL OR (archived_at IS NOT NULL AND gcs_path IS NOT
NULL)` — a pruned game always carries the pointers naming its only
surviving frame copy. Clearing a pruned game's pointers (by hand or via
`mark_game_finished_tx` on a failed-era pruned game) is rejected by the
constraint; the archiver independently refuses pruned games and refuses
to write a zero-frame export, so a pruned game's deterministic key can
never be overwritten with an empty archive. Terminal native games with
no persisted frames (zero-frame) are never archived, never pruned (the
prune requires `archived_at`), and stay out of discovery's enqueue set.

**Content confirmation before delete**: GET the object, decode it, and
require `archive_version = 2`, `game_id` matching the row, and frames
equal one-for-one (as `serde_json::Value`) to what the archiver would
write now (`native_backup::fetch_native_frame_texts` — the same selection
on both sides). Rows are NEVER deleted for a game whose object is missing,
undecodable, wrong-version, wrong-id, or content-diverged: those are
retained (fail-closed — the turns are the only complete copy), logged at
ERROR, re-enqueued hourly. Remedy for permanently stuck games: clear
`archived_at`/`gcs_path`/`archive_version` so DEV-1980 discovery
re-archives (the path is deterministic per terminal era — DEV-3005:
failed-era exports carry a `.failed` suffix — so the re-archive
overwrites the bad object at that era's key; a failed-era object whose
game later finished is superseded at the canonical key and stays behind
unreferenced (the bucket has no delete; same posture as DEV-2344's
retained v1 objects)). Enough stuck games (≥ the 2000/run cap) stall pruning
entirely — visible as discovery candidates that never shrink. The one
self-healing case: a frame-count mismatch where the DB holds MORE frames
and the object is a confirmed strict PREFIX of them (the sweeper race —
archived mid-run, straggler turns after) is a stale archive: the prune
clears the archive pointers itself (a guarded UPDATE keyed on the
`archived_at` it read and `turns_pruned_at IS NULL`, logged at WARN),
discovery re-archives the complete game within the hour, and the next
prune confirms and deletes. An archive holding MORE frames than the DB,
or a divergent prefix, stays fail-closed.

**Concurrency**: per-game prune jobs (`PruneGameTurnsJob`, priority −20,
below backup jobs' −10) serialize with every other archive-family type
on the shared `"archive"` cja concurrency key (limit 1, per process;
never concurrent with a backup). Since DEV-2432 the key is enforced at
claim — a saturated key makes archive rows invisible, so a hung prune
parks zero workers — and each attempt is bounded by the 5-minute
`MAX_RUNTIME`. The predicate re-check runs inside the attempt, so
duplicate jobs on one instance are silent no-ops; the key is
per-process, so a duplicate racing another INSTANCE's prune is caught
after the content confirm instead (a 0-frame count mismatch re-reads
`turns_pruned_at` and skips silently when the other instance already
committed). The DELETE + `turns_pruned_at` mark
commit in one transaction with `lock_timeout` (5s) and
`statement_timeout` (60s, per statement); `snake_turns` cascade via the
FK. Each DELETE fires `watched_game_turn_delete` once: one
`reset:<game_id>` NOTIFY at commit (watched-game viewers get a clean
reload signal; unwatched games are a no-op) plus a transient
transition-table materialization of the deleted rows.

**Known side effects**:

- The `turns_pruned_at` UPDATE bumps `games.updated_at` (trigger), so a
  pruned month-old game reports `updated_at` ≈ prune time in public
  list/detail APIs (same as `archived_at` marks; accepted).
- NULL-`frame_data` turns (an incomplete last turn) and their
  `snake_turns` are deleted unarchived — the writer never archived them
  and no reader renders them.
- Archive fallbacks keep `/api/games/{id}/move-request`, shout
  moderation's distinct-shout extraction, and the `/og/games/{id}.png`
  social card (final/opening board, turn count, worn cosmetics —
  `routes/og.rs` reads `get_latest_frame`/`get_turn_frames_page`, both
  now archived for pruned native games) correct for pruned games
  (native rows only; imported Play rows keep today's behavior — empty
  board).
- Accepted degradations: the snake latency chart only covers games inside
  retention (empty state otherwise); Solo stats rows and the token-authed
  `/api/games/{id}/details` frames are empty for pruned games (same
  shape DEV-1979 accepted for the public frames endpoint); highlights
  admin previews of windows older than retention lose frame sections and
  faults.
- Orphaned `.failed` objects accumulate only from sweeper-race-then-finish
  games (rare by premise) and are harmless: unreferenced, since reads are
  row-decides (`gcs_path` from the row — DEV-3005).
