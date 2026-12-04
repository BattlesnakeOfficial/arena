SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

-- One row per (user, set): the notify-once anchor for set completion
-- (DEV-2742). A set is a code-defined group of base-tier clears across
-- the challenge and moment families; whichever member finishes the set,
-- one row lands here and the set's reward items are granted. "set" is
-- reserved SQL, hence set_slug.
CREATE TABLE set_clears (
    set_clear_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    set_slug TEXT NOT NULL CHECK (set_slug <> ''),
    completed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (user_id, set_slug)
);

-- Set-reward provenance; keeps set grants out of achievement-earn
-- inference (only source = 'achievement' is treated as proof an
-- Achievement rule fired). Same drop/re-add pattern as the challenge
-- and moment frameworks.
ALTER TABLE customization_grants DROP CONSTRAINT customization_grants_source_check;
ALTER TABLE customization_grants ADD CONSTRAINT customization_grants_source_check
    CHECK (source IN ('pre_token', 'play_import', 'admin', 'token', 'achievement', 'code', 'challenge', 'moment', 'set'));
