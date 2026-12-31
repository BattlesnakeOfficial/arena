-- no-transaction
-- Restores the schema only. The dropped ratings are not recovered.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_leaderboard_entries_season_smoothed
    ON leaderboard_entries (season_id, smoothed_score DESC);
