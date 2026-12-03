SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

-- One row per (game, moment, tier, user): a qualifying hit (passed) or a
-- recorded detector error. Clean fails leave NO row — re-evaluation is
-- deterministic and award-free; at ladder volume, fail rows would be
-- ~30M/year. The awarding idempotency anchor: awarding only happens on a
-- hit, and a hit always leaves a row. The production registry is empty
-- until DEV-2742, so this table starts (and stays) empty.
CREATE TABLE moment_attempts (
    moment_attempt_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    game_id UUID NOT NULL REFERENCES games(game_id) ON DELETE CASCADE,
    moment TEXT NOT NULL CHECK (moment <> ''),
    tier TEXT NOT NULL CHECK (tier IN ('base', 'hard')),
    user_id UUID NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    battlesnake_id UUID REFERENCES battlesnakes(battlesnake_id) ON DELETE SET NULL,
    passed BOOLEAN NOT NULL,
    -- First turn the detector fired for this user's snake; the clip turn.
    cleared_turn INTEGER,
    -- Set only when the check errored; awards nothing, retried only by
    -- the errored-only admin retry.
    error TEXT,
    evaluated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (game_id, moment, tier, user_id),
    CHECK (NOT passed OR cleared_turn IS NOT NULL),
    CHECK (error IS NULL OR passed = FALSE)
);

CREATE INDEX moment_attempts_moment_idx
    ON moment_attempts (moment, tier, evaluated_at DESC);
-- Admin retry finds errored attempts; partial index keeps it tiny.
CREATE INDEX moment_attempts_error_idx
    ON moment_attempts (evaluated_at) WHERE error IS NOT NULL;
-- NthGame count tiers scan a user's passed base attempts.
CREATE INDEX moment_attempts_user_moment_idx
    ON moment_attempts (user_id, moment, tier) WHERE passed;

-- One clear per (user, moment, tier): the notify-once anchor, independent
-- of cosmetic grants. Mirrors challenge_clears; live-only, no backfill.
CREATE TABLE moment_clears (
    moment_clear_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    moment TEXT NOT NULL CHECK (moment <> ''),
    tier TEXT NOT NULL CHECK (tier IN ('base', 'hard')),
    battlesnake_id UUID REFERENCES battlesnakes(battlesnake_id) ON DELETE SET NULL,
    game_id UUID REFERENCES games(game_id) ON DELETE SET NULL,
    turn_number INTEGER,
    earned_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (user_id, moment, tier)
);

CREATE INDEX moment_clears_moment_idx ON moment_clears (moment, tier, earned_at);

-- Grant provenance for moment rewards. 'moment' keeps moment
-- grants out of the achievement-earn inference paths (record_earns,
-- backfill_earns_from_grants), which treat source = 'achievement' as
-- proof an Achievement rule fired. Same drop/re-add pattern as
-- 20261130212824_challenge_framework.
ALTER TABLE customization_grants DROP CONSTRAINT customization_grants_source_check;
ALTER TABLE customization_grants ADD CONSTRAINT customization_grants_source_check
    CHECK (source IN ('pre_token', 'play_import', 'admin', 'token', 'achievement', 'code', 'challenge', 'moment'));
