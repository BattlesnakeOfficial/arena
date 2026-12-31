-- Restores the schema only, never the data: entries get the column defaults,
-- result columns are NULL (nullable, as 20261222000102 left them) and
-- weng_lin_ratings is empty. Never run this in production.
SET LOCAL lock_timeout = '5s';

ALTER TABLE leaderboard_entries
    ADD COLUMN mu DOUBLE PRECISION NOT NULL DEFAULT 25.0,
    ADD COLUMN sigma DOUBLE PRECISION NOT NULL DEFAULT 8.333,
    ADD COLUMN display_score DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    ADD COLUMN smoothed_score DOUBLE PRECISION NOT NULL DEFAULT 0.0;

ALTER TABLE leaderboard_game_results
    ADD COLUMN mu_before DOUBLE PRECISION,
    ADD COLUMN mu_after DOUBLE PRECISION,
    ADD COLUMN sigma_before DOUBLE PRECISION,
    ADD COLUMN sigma_after DOUBLE PRECISION,
    ADD COLUMN display_score_change DOUBLE PRECISION;

CREATE TABLE weng_lin_ratings (
    weng_lin_rating_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    leaderboard_entry_id UUID NOT NULL REFERENCES leaderboard_entries(leaderboard_entry_id) ON DELETE CASCADE,
    mu DOUBLE PRECISION NOT NULL DEFAULT 25.0,
    sigma DOUBLE PRECISION NOT NULL DEFAULT 8.333,
    display_score DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (leaderboard_entry_id)
);
