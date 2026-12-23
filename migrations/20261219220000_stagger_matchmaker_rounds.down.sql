SET LOCAL lock_timeout = '5s';
DROP TABLE leaderboard_rotation;
ALTER TABLE leaderboards DROP COLUMN matchmaker_last_round_at;
