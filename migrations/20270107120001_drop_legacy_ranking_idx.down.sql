-- no-transaction
-- Restores the schema only. The dropped ratings are not recovered.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_leaderboard_entries_ranking
    ON leaderboard_entries (leaderboard_id, display_score DESC)
    WHERE disabled_at IS NULL;
