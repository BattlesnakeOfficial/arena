-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_leaderboard_entries_season_public ON leaderboard_entries (season_id, public_score DESC);
