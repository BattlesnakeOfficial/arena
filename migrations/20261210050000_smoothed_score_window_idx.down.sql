-- no-transaction
-- Concurrent index DDL is the sole statement to avoid blocking game writes.
DROP INDEX CONCURRENTLY IF EXISTS idx_leaderboard_game_results_entry_created_at;
