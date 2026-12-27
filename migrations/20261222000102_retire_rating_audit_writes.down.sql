SET LOCAL lock_timeout = '5s';

DO $$ BEGIN
    IF EXISTS (SELECT FROM leaderboard_game_results WHERE mu_before IS NULL OR mu_after IS NULL OR sigma_before IS NULL OR sigma_after IS NULL OR display_score_change IS NULL) THEN
        RAISE EXCEPTION 'Public-only results exist. Recover forward.';
    END IF;
END $$;

ALTER TABLE leaderboard_game_results
    ALTER COLUMN mu_before SET NOT NULL,
    ALTER COLUMN mu_after SET NOT NULL,
    ALTER COLUMN sigma_before SET NOT NULL,
    ALTER COLUMN sigma_after SET NOT NULL,
    ALTER COLUMN display_score_change SET NOT NULL;
