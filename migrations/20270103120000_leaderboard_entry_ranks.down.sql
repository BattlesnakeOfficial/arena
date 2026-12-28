SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

DELETE FROM jobs WHERE name = 'BestRankJob';
DELETE FROM crons WHERE name = 'BestRankJob';
DELETE FROM notification_preferences WHERE kind = 'new_best_rank';
DROP TABLE leaderboard_entry_ranks;
