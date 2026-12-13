-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_leaderboard_game_results_entry_public_sequence ON leaderboard_game_results (leaderboard_entry_id, public_sequence DESC);
