SET LOCAL lock_timeout = '5s';
ALTER TABLE leaderboard_entries DROP COLUMN IF EXISTS smoothed_score;
