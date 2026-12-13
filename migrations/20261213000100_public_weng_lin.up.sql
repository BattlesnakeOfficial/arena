SET LOCAL lock_timeout = '5s';

ALTER TABLE leaderboard_entries
    ADD COLUMN public_mu double precision NOT NULL DEFAULT 25.0,
    ADD COLUMN public_sigma double precision NOT NULL DEFAULT 8.333,
    ADD COLUMN public_score double precision GENERATED ALWAYS AS (public_mu - 3.0 * public_sigma) STORED NOT NULL;

ALTER TABLE leaderboard_game_results
    ADD COLUMN public_score_after double precision,
    ADD COLUMN public_sequence bigint;
