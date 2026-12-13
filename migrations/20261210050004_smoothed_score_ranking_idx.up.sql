-- no-transaction
-- Concurrent index DDL is the sole statement to avoid blocking game writes.
-- Serves the ranked-standings ORDER BY (WHERE season_id = … ORDER BY
-- smoothed_score DESC LIMIT …). The old partial index on
-- (leaderboard_id, display_score DESC) stays for matchmaking-shaped queries.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_leaderboard_entries_season_smoothed
    ON leaderboard_entries (season_id, smoothed_score DESC);
