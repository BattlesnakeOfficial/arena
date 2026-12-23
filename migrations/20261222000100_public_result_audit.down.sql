SET LOCAL lock_timeout = '5s';
ALTER TABLE leaderboard_game_results
    DROP COLUMN public_mu_before,
    DROP COLUMN public_sigma_before,
    DROP COLUMN public_mu_after,
    DROP COLUMN public_sigma_after;
