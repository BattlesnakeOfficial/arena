# Public rating cutover

Byte owns rollout outside the hourly :20–:45 game window. The single-track cutover requires a real-history backtest and Corey’s approval.

## Inventory and rehearsal

Resolve the replica URL at runtime with `psql "$(mull secrets get byte/arena/neon-readonly/url)" -X -v ON_ERROR_STOP=1`. Run the following in one snapshot. Require no integrity errors. Missing historical public values are expected between expansion and replay.

```sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SELECT (SELECT count(*) FROM leaderboard_games) games,
       (SELECT count(*) FROM leaderboard_game_results) results,
       (SELECT count(*) FROM leaderboard_entries) entries;
WITH survivors AS (
  SELECT leaderboard_game_id,count(*) n FROM leaderboard_game_results GROUP BY 1
), seats AS (
  SELECT game_id,count(*) n FROM game_battlesnakes GROUP BY 1
)
SELECT s.n survivors,b.n seats,count(*) games
FROM leaderboard_games g LEFT JOIN survivors s USING (leaderboard_game_id)
LEFT JOIN seats b USING (game_id) GROUP BY 1,2 ORDER BY 1,2;
SELECT r.leaderboard_game_id,r.leaderboard_entry_id,count(*),min(placement)
FROM leaderboard_game_results r JOIN leaderboard_games g USING (leaderboard_game_id)
JOIN leaderboard_entries e USING (leaderboard_entry_id)
GROUP BY 1,2,g.leaderboard_id,e.leaderboard_id,g.season_id,e.season_id
HAVING count(*)<>1 OR min(placement)<=0 OR g.season_id IS NULL OR e.season_id IS NULL
 OR g.season_id IS DISTINCT FROM e.season_id OR g.leaderboard_id IS DISTINCT FROM e.leaderboard_id;
SELECT e.leaderboard_entry_id,e.games_played,count(r.leaderboard_game_result_id)
FROM leaderboard_entries e LEFT JOIN leaderboard_game_results r USING (leaderboard_entry_id)
GROUP BY 1 HAVING e.season_id IS NULL OR count(r.leaderboard_game_result_id)<>e.games_played;
COMMIT;
```

On December 12 there were 1,432 singletons, 519 depleted multi-seat groups and 513,951 complete games. The replay inventory counts games with results but no seats or more results than seats separately under `missing_or_insufficient_seats`. Check those groups against the preflight counts. Entry deletion can remove history. A singleton carries its prior, multiple survivors retain original ranks including gaps and ties, and empty games contribute nothing. Missing opponents can change the outcome. Investigate counter mismatches without editing live history.

Before merge, rehearse the reviewed release on a seeded local or CI database meeting or exceeding all three counts with comparable group sizes and indexes. Time the entire command through commit, sample pg_locks for EXCLUSIVE duration, check disk free space and WAL growth (pg_wal_lsn_diff across the run). Post counts, timings, disk and WAL headroom and verification evidence only in PR 1 comments. Require completion within nine minutes. Otherwise profile, revise and repeat.

If rehearsal approaches nine minutes, profile the replay page query first. Run `EXPLAIN (ANALYZE, BUFFERS)` on the rehearsal database for the initial ID sort and early and late ordinal pages. Check for repeated scans and sorts across pages. The existing index on `(season_id, created_at DESC)` lacks the game UUID and only partially matches the ascending replay order.

## Expansion and replay

For historical reproduction, use the Dec 22 report’s original binary revision. Review the DEV-3163 split simulation and rerun
`backtest-ratings` on a read-only snapshot. Compare improvers and regressors
separately on μ and raw μ−3σ. Increased uncertainty can lower the conservative
score even when μ improves.
Check for ten distinct snakes and ten versions at 50 games and again among
improvers completing 200 with held-out pairs. Below either threshold, flag thin
evidence and treat the enabled choice as provisional. Review disabled alongside
eligible enabled policies and record both snapshot exposure counts.

Keep every stored `public_tau` and absolute `boost_until_sequence` through replay.
The new peak applies to future games including unexpired boosts. Only subsequent
activations use the new duration. Pairing and rankings now use the public pair.

The arena-public-rank-track coordinator merges under its merge grant. Confirm all old writers retired and check the migrations and both indexes below. Repeat replica preflight and check coverage. Get separate approval from Corey. Start with at least 15 minutes until the next :20. Run the matching release binary `arena replay-public-ratings` with `DATABASE_URL` injected at runtime from `byte/arena/neon-readonly/url` with its `-pooler` host swapped for the direct host (the `byte_readonly` role has write grants; there is no separate writer secret). Never route the replay through the pooler. Plain reads continue while workers wait. Allow ten minutes total including one minute reserved for transaction completion. Check job recovery after release.

On failure hold the next release. For uncertain completion confirm the logged backend has exited via pg_stat_activity and holds no pg_locks, then verify persisted writer state before any retry or switch. Correct the cause and rerun the full command in a safe window. Replay sorts once per run (about 16 MB of UUIDs per million games). Within each season, legacy games with NULL public_apply_order come first by creation time and game UUID. That prefix cannot recover historical completion order or deleted opponents. Verify it on a restored snapshot before relying on exact recovery. Reconcile discrepancies, including games_played differing from result counts, before rollout. Never silently renumber boost endpoints.

Drain old rating writers outside the hourly game window before enabling the new writer. New games take public_apply_order after acquiring sorted entry locks, so overlapping games replay in application order. Sequence gaps are harmless. Each result stores public_tau (0.01 for legacy rows). Replay uses that input independently of current boost windows, toggles and version history. Fix forward after activation because rollback drops these inputs. History and terminals are rebuilt together.

### Public result audit expansion (DEV-3326)

Migration `20261222000100_public_result_audit` adds four nullable `float8`
columns to `leaderboard_game_results`: `public_mu_before`, `public_sigma_before`,
`public_mu_after` and `public_sigma_after`. They are the τ=0.01 public-track
pair before and after the game, next to the existing `public_tau`,
`public_sequence` and `public_score_after`. There are no defaults and no backfill,
so the `ALTER TABLE` is metadata-only (it runs under `lock_timeout = '5s'`). The
live writer fills them on every new result and `arena replay-public-ratings`
fills them for history. `public_sigma_before` is the un-inflated stored σ, like
`sigma_before`. A pre-game prediction must inflate it with the row's
`public_tau` (√(σ²+τ²) via `rating_math::inflate`, as the highlights win
probabilities do); never use it directly. Invariants: `public_score_after =
public_mu_after − 3·public_sigma_after`, an entry's first row starts at
(25, 8.333), each later row's before pair equals the previous row's after pair,
and the highest-sequence row's after pair equals the entry's
`public_mu`/`public_sigma`. Since DEV-3111 the entry game history, the
activity feed and the highlights digest read these columns and fail rather than
fall back when a value is missing.

Deploy order:

1. Merge only after Corey's go on DEV-3135, in an open window (Dec 22–23 or Dec 27
   ET, outside :20–:45; migrations are held Dec 28–Jan 2). Merging to main
   auto-deploys.
2. During rollout the previous revision keeps inserting safely: its INSERT omits
   the new nullable columns, so its rows land with NULL pairs.
3. Confirm every pre-expansion revision is drained (Cloud Run traffic at 100% on
   the new revision and no instance serving the old one) before the #242 replay.
4. Run the replay with the expansion binary only. An older binary leaves the four
   columns NULL and its verification does not check them.

Cold boot and rollback: do not redeploy the pre-expansion image, because Arena
migrates at boot without `ignore_missing` and would fail with VersionMissing.
Fix forward. Any code revert keeps
`migrations/20261222000100_public_result_audit.{up,down}.sql`. Never run the
down migration on production; it drops replayed data.

Post-deploy writer check: right after the drain, record
`SELECT last_value FROM public_rating_apply_seq` as the watermark. After at
least one later round, run on the writer:

```sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SELECT version, success FROM _sqlx_migrations WHERE version = 20261222000100;
SELECT count(*) AS results,
       count(*) FILTER (WHERE r.public_mu_before IS NULL OR r.public_sigma_before IS NULL
                           OR r.public_mu_after IS NULL OR r.public_sigma_after IS NULL) AS missing,
       count(*) FILTER (WHERE r.public_score_after IS NULL) AS missing_score,
       count(*) FILTER (WHERE abs(r.public_score_after-(r.public_mu_after-3*r.public_sigma_after))>1e-9) AS inconsistent
FROM leaderboard_game_results r JOIN leaderboard_games g USING (leaderboard_game_id)
WHERE g.public_apply_order > :watermark;
COMMIT;
```

Require the migration row with `success = true`, `results > 0`, `missing = 0`,
`missing_score = 0` and `inconsistent = 0`. Before the replay, rows below the
watermark are mixed: older rows are NULL and rows that new revisions wrote during
the rollout overlap may already be populated. Both are expected; the replay
rewrites all of them.

## Expansion checks and writer verification

Run on the replica after expansion and on the writer after replay. Require three successes, two ready valid indexes and zero exceptions before unblocking DEV-3111. For a failed concurrent build, stop rollout, inspect migration status, drop the invalid index concurrently outside a transaction and retry the pending migration. For an already recorded migration recreate its exact index concurrently. Recheck both catalogs.

```sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SELECT version,success FROM _sqlx_migrations WHERE version BETWEEN 20261213000100 AND 20261213000102;
SELECT indexrelid::regclass,indisready,indisvalid FROM pg_index
WHERE indexrelid IN (to_regclass('idx_leaderboard_entries_season_public'),
                     to_regclass('idx_leaderboard_game_results_entry_public_sequence'));
SELECT e.leaderboard_entry_id,e.games_played,count(r.leaderboard_game_result_id),
 count(r.public_score_after),count(DISTINCT public_sequence),min(public_sequence),max(public_sequence)
FROM leaderboard_entries e LEFT JOIN leaderboard_game_results r USING (leaderboard_entry_id)
GROUP BY 1 HAVING count(r.leaderboard_game_result_id)<>e.games_played
 OR count(r.public_score_after)<>e.games_played OR count(DISTINCT public_sequence)<>e.games_played
 OR min(public_sequence)<>1 OR max(public_sequence)<>e.games_played
 OR max(abs(public_score_after))>='Infinity'::float8 OR abs(e.public_score)>='Infinity'::float8
 OR abs(max(public_score_after) FILTER (WHERE public_sequence=e.games_played)-e.public_score)>1e-9;
COMMIT;
```

After the replay, also run the persisted audit-pair check on the writer,
including after an uncertain completion such as a commit timeout.
`public_rating_replay::verify` runs the same checks inside the replay
transaction; this SQL is the persisted check for when completion is uncertain.
Require the migration row with `success = true` and zero rows from the pair
query, in addition to the per-entry scalar check above, before unblocking
DEV-3111.

```sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SELECT version, success FROM _sqlx_migrations WHERE version = 20261222000100;
SELECT leaderboard_entry_id, public_sequence FROM (
  SELECT r.leaderboard_entry_id, r.public_sequence, r.public_score_after,
         r.public_mu_before, r.public_sigma_before, r.public_mu_after, r.public_sigma_after,
         lag(r.public_mu_after)    OVER w AS prev_mu,
         lag(r.public_sigma_after) OVER w AS prev_sigma,
         row_number() OVER w AS n,
         count(*) OVER (PARTITION BY r.leaderboard_entry_id) AS total,
         e.public_mu AS entry_mu, e.public_sigma AS entry_sigma
  FROM leaderboard_game_results r JOIN leaderboard_entries e USING (leaderboard_entry_id)
  WINDOW w AS (PARTITION BY r.leaderboard_entry_id ORDER BY r.public_sequence)
) x
WHERE NOT coalesce(abs(public_mu_before)    < 'Infinity'::float8, false)
   OR NOT coalesce(abs(public_sigma_before) < 'Infinity'::float8, false)
   OR NOT coalesce(abs(public_mu_after)     < 'Infinity'::float8, false)
   OR NOT coalesce(abs(public_sigma_after)  < 'Infinity'::float8, false)
   OR NOT coalesce(abs(public_score_after)  < 'Infinity'::float8, false)
   OR NOT coalesce(public_sigma_before > 0 AND public_sigma_after > 0, false)
   OR abs(public_score_after - (public_mu_after - 3 * public_sigma_after)) > 1e-9
   OR (n = 1 AND (abs(public_mu_before - 25) > 1e-9 OR abs(public_sigma_before - 8.333) > 1e-9))
   OR (n > 1 AND (abs(public_mu_before - prev_mu) > 1e-9 OR abs(public_sigma_before - prev_sigma) > 1e-9))
   OR (n = total AND (abs(entry_mu - public_mu_after) > 1e-9 OR abs(entry_sigma - public_sigma_after) > 1e-9));
COMMIT;
```

## Public-only writer boundary

Migration 20261222000102 permits null legacy audit fields. A running 70b8460
writer can still supply them during revision overlap. Verify migration records,
startup, traffic and job ownership. A cold start with an older migration set
can fail with VersionMissing. Keep all applied migrations in recovery builds.

From the first public-only write, recover forward with public readers and
writers. Legacy entry ratings freeze, so 70b8460 would pair on stale scores.
Never restore smoothing or run the down migration in production. Reserve it
for unused disposable schemas. Retain all columns, tables and indexes until
DEV-3112 confirms that old revisions, workers and rollback targets have retired.
