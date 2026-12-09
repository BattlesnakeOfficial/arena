-- DEV-3011: Discord account linking so #social-feed can @-mention players.
-- One row per arena user; the UNIQUE discord_user_id arbitrates "already
-- linked to another Battlesnake account". No login-method semantics.
CREATE TABLE discord_identities (
    user_id UUID PRIMARY KEY REFERENCES users (user_id) ON DELETE CASCADE,
    discord_user_id BIGINT NOT NULL UNIQUE,
    discord_username TEXT NOT NULL,
    linked_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- CSRF state for the Discord OAuth connect ceremony (the
-- github_oauth_state pattern; a separate column so the two ceremonies
-- never clobber each other).
ALTER TABLE sessions ADD COLUMN discord_oauth_state TEXT;
