-- no-transaction
-- Concurrent index DDL is the sole statement to avoid blocking game writes.
-- Serves the leaderboard entry page's leaderboard_entry_id-filtered queries
-- (history, count, rating chart, recent form), which seq-scan the table
-- without it (DEV-3004).
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_leaderboard_game_results_entry_id ON leaderboard_game_results (leaderboard_entry_id);
