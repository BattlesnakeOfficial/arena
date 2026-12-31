# Public rating cutover

The cutover is finished. This is a short record of it, plus the checks and rules that still apply.

## Status

Arena has one rating: `public_mu`, `public_sigma` and the generated `public_score`. Matchmaking, ladder ranks and global rankings have used it since arena#519 (`b4a63e0`), live and verified 2026-12-27 13:11Z.

The production replay ran once, 2026-12-23 23:48Z to 23:52Z. It must not run again without new approval from Corey.

DEV-3112 dropped the old rating storage:

- `leaderboard_entries`: `mu`, `sigma`, `display_score`, `smoothed_score`
- `leaderboard_game_results`: `mu_before`, `mu_after`, `sigma_before`, `sigma_after`, `display_score_change`
- the table `weng_lin_ratings`
- the indexes `idx_leaderboard_entries_season_smoothed` and `idx_leaderboard_entries_ranking`

The drops are permanent. The old ratings cannot be recomputed exactly. The API field `display_score` is not the dropped column: it is filled from `public_score` and stays.

## Rollback

Arena cannot be rolled back past DEV-3112. An older build does not know the new migrations and fails at boot with `VersionMissing`. Fix forward.

A code revert must keep every migration file. Never run the down migrations in production. They restore the schema, not the data.

## Connecting

`byte/arena/neon-readonly/url` is not a replica, and it is not read-only by permission: its role, `byte_readonly`, has write grants. For checks, run `SET default_transaction_read_only = on` first, or use the `READ ONLY` transactions below.

Resolve the URL at runtime and never write it to disk:

```sh
psql "$(mull secrets get byte/arena/neon-readonly/url)" -X -v ON_ERROR_STOP=1
```

When you need the writer, swap the `-pooler` host for the direct host.

## What the columns mean

Each row in `leaderboard_game_results` stores the entry's public pair before and after the game. These always hold:

- `public_score_after = public_mu_after − 3·public_sigma_after`.
- An entry's first row starts at (25, 8.333).
- Each later row's before pair equals the previous row's after pair.
- The last row's after pair equals the entry's `public_mu` and `public_sigma`.

`public_sigma_before` is the stored σ, not inflated. A pre-game prediction must first inflate it with the row's `public_tau`: √(σ²+τ²), via `rating_math::inflate`.

`public_apply_order` is the order in which games changed ratings. A game takes its number after it locks its entries, so overlapping games replay in the order they were applied. Gaps in the sequence are harmless.

Never renumber `boost_until_sequence` or change a stored `public_tau`. A replay uses both as they are.

## Checks that still work

These read only public columns.

### Inventory and integrity

The first two queries report counts. The last two must return no rows, except for entries whose `games_played` differs from their result count because history was deleted. Investigate those without editing live history.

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

### Entry consistency

Expect zero rows.

```sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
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

### Persisted audit pairs

Expect the migration row with `success = true`, and zero rows from the pair query. `public_rating_replay::verify` runs the same pair checks inside a replay.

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

## If another replay is ever approved

- Get Corey's approval first.
- Use the direct host, never the pooler.
- Start at least 15 minutes before the next :20. The hourly game window is :20 to :45.
- Allow ten minutes in total.
- If the outcome is uncertain, confirm in `pg_stat_activity` that the logged backend has exited before any retry. Then run the entry and audit-pair checks above.

Legacy games with a NULL `public_apply_order` come first in each season, ordered by creation time and game UUID. That order is an approximation: it cannot recover the original completion order or deleted opponents.
