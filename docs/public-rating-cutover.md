# Public rating cutover

Byte owns rollout outside the hourly :20–:45 game window. Keep smoothing active through expansion and verification. The single-track cutover requires a real-history backtest and Corey’s approval.

## Inventory and rehearsal

Resolve the replica URL at runtime with `PGDATABASE="$(mull secrets get byte/arena/neon-readonly/url)" psql -X -v ON_ERROR_STOP=1`. Run the following in one snapshot. Require no integrity errors. Missing historical public values are expected between expansion and replay.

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

Before Corey decides on DEV-3135, review the DEV-3163 split simulation and rerun
`backtest-ratings` on a read-only snapshot. Compare improvers and regressors
separately on μ and raw μ−3σ. Increased uncertainty can lower the conservative
score even when μ improves. Distinguish this from seven-day smoothed ranks.
Check for ten distinct snakes and ten versions at 50 games and again among
improvers completing 200 with held-out pairs. Below either threshold, flag thin
evidence and treat the enabled choice as provisional. Review disabled alongside
eligible enabled policies and record both snapshot exposure counts.

Keep every stored `public_tau` and absolute `boost_until_sequence` through replay.
The new peak applies to future games including unexpired boosts. Only subsequent
activations use the new duration. Until Corey approves cutover, matchmaking,
smoothing and displayed scores stay on τ=0.05.

Corey merges for normal deployment. Confirm all old writers retired and check the migrations and both indexes below. Repeat replica preflight and check coverage. Get separate approval from Corey. Start with at least 15 minutes until the next :20. Run the matching release binary `arena replay-public-ratings` with writer DATABASE_URL injected at runtime. Plain reads continue while workers wait. Allow ten minutes total including one minute reserved for transaction completion. Check job recovery after release.

On failure keep PR 1 and smoothing active. For uncertain completion confirm the logged backend has exited via pg_stat_activity and holds no pg_locks, then verify persisted writer state before any retry or switch. Correct the cause and rerun the full command in a safe window. Replay sorts once per run (about 16 MB of UUIDs per million games). Within each season, legacy games with NULL public_apply_order come first by creation time and game UUID. That prefix cannot recover historical completion order or deleted opponents. Verify it on a restored snapshot before relying on exact recovery. Reconcile discrepancies, including games_played differing from result counts, before rollout. Never silently renumber boost endpoints.

Drain old rating writers outside the hourly game window before enabling the new writer. New games take public_apply_order after acquiring sorted entry locks, so overlapping games replay in application order. Sequence gaps are harmless. Each result stores public_tau (0.01 for legacy rows). Replay uses that input independently of current boost windows, toggles and version history. Fix forward after activation because rollback drops these inputs. History and terminals are rebuilt together.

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
