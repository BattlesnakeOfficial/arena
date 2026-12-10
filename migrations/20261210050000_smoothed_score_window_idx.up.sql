-- no-transaction
-- Concurrent index DDL is the sole statement to avoid blocking game writes
-- (same pattern as 20261209042707 on this table). Serves the per-entry
-- trailing-window aggregate in update_smoothed_score and the backfill
-- procedure's per-entry MAX(created_at)/AVG subqueries, whose predicate is
-- leaderboard_entry_id = $1 AND created_at >= <window start>; without it the
-- recompute heap-fetches the entry's whole season history on every game.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_leaderboard_game_results_entry_created_at
    ON leaderboard_game_results (leaderboard_entry_id, created_at DESC);
