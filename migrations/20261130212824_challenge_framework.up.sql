SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

-- One scoring record per (game, challenge, tier): the durable "this game
-- was scored" anchor. Errored checks record passed = false + error and
-- are never re-run except by admin retry (errored-only). The production
-- registry is empty until DEV-2742, so this table starts (and stays) empty.
CREATE TABLE challenge_attempts (
    challenge_attempt_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    game_id UUID NOT NULL REFERENCES games(game_id) ON DELETE CASCADE,
    challenge TEXT NOT NULL CHECK (challenge <> ''),
    tier TEXT NOT NULL CHECK (tier IN ('base', 'hard')),
    user_id UUID NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    battlesnake_id UUID REFERENCES battlesnakes(battlesnake_id) ON DELETE SET NULL,
    passed BOOLEAN NOT NULL,
    -- First frame the condition holds; the clip earning turn.
    cleared_turn INTEGER,
    -- Set only when the check errored; an errored check awards nothing
    -- and is the only kind admin retry may re-score.
    error TEXT,
    evaluated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (game_id, challenge, tier),
    CHECK (NOT passed OR cleared_turn IS NOT NULL),
    CHECK (error IS NULL OR passed = FALSE)
);

CREATE INDEX challenge_attempts_challenge_idx
    ON challenge_attempts (challenge, tier, evaluated_at DESC);
-- Admin retry finds errored attempts; partial index keeps it tiny.
CREATE INDEX challenge_attempts_error_idx
    ON challenge_attempts (evaluated_at) WHERE error IS NOT NULL;

-- One clear per (user, challenge, tier), independent of cosmetic grants,
-- so set rewards (DEV-2742) and season completion (DEV-2126) compute from
-- clears. Provenance mirrors achievement_earns; clears are live-only.
CREATE TABLE challenge_clears (
    challenge_clear_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    challenge TEXT NOT NULL CHECK (challenge <> ''),
    tier TEXT NOT NULL CHECK (tier IN ('base', 'hard')),
    battlesnake_id UUID REFERENCES battlesnakes(battlesnake_id) ON DELETE SET NULL,
    game_id UUID REFERENCES games(game_id) ON DELETE SET NULL,
    turn_number INTEGER,
    earned_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (user_id, challenge, tier)
);

CREATE INDEX challenge_clears_challenge_idx
    ON challenge_clears (challenge, tier, earned_at);

-- Grant provenance for challenge rewards. 'challenge' keeps challenge
-- grants out of the achievement-earn inference paths (record_earns,
-- backfill_earns_from_grants), which treat source = 'achievement' as
-- proof an Achievement rule fired. Same drop/re-add pattern as
-- 20261010190002_customization_unlock_codes.up.sql.
ALTER TABLE customization_grants DROP CONSTRAINT customization_grants_source_check;
ALTER TABLE customization_grants ADD CONSTRAINT customization_grants_source_check
    CHECK (source IN ('pre_token', 'play_import', 'admin', 'token', 'achievement', 'code', 'challenge'));
