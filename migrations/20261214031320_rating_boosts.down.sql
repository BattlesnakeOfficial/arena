SET LOCAL lock_timeout = '5s';
ALTER TABLE leaderboard_game_results DROP COLUMN public_tau;
ALTER TABLE leaderboard_games DROP COLUMN public_apply_order;
ALTER TABLE leaderboard_entries DROP COLUMN boost_until_sequence;
ALTER TABLE battlesnakes DROP COLUMN auto_rating_boost, DROP COLUMN last_rating_boost_at;
