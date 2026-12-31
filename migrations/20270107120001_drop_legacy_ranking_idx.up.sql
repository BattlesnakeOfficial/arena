-- no-transaction
-- DEV-3112: the index of the retired display score. Sole statement, so it can run concurrently.
DROP INDEX CONCURRENTLY IF EXISTS idx_leaderboard_entries_ranking;
