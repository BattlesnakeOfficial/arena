-- The public ranking score: trailing SMOOTHED_SCORE_WINDOW_DAYS-day mean of
-- the Weng-Lin display score. Raw display_score (mu-3sigma) stays the
-- matchmaking input. Populated by the recompute_smoothed_scores procedure
-- (next migrations) -- deliberately NOT backfilled here: sqlx runs a
-- migration file in one transaction, so a backfill in this file would hold
-- the ALTER's ACCESS EXCLUSIVE lock on leaderboard_entries for the whole
-- aggregate.
SET LOCAL lock_timeout = '5s';

ALTER TABLE leaderboard_entries
    ADD COLUMN smoothed_score DOUBLE PRECISION NOT NULL DEFAULT 0.0;
