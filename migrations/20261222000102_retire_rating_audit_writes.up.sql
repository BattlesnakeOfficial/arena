SET LOCAL lock_timeout = '5s';

ALTER TABLE leaderboard_game_results
    ALTER COLUMN mu_before DROP NOT NULL,
    ALTER COLUMN mu_after DROP NOT NULL,
    ALTER COLUMN sigma_before DROP NOT NULL,
    ALTER COLUMN sigma_after DROP NOT NULL,
    ALTER COLUMN display_score_change DROP NOT NULL;
