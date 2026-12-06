-- DEV-2854: link/unlink GitHub on native accounts. Ceremony intent bit
-- for the GitHub OAuth callback: TRUE = the callback attaches the fetched
-- identity to the signed-in user (link) instead of logging in. Written
-- with github_oauth_state, reset with it (see models/session.rs) — the
-- is_cli_auth pattern.
ALTER TABLE sessions ADD COLUMN github_link_intent BOOLEAN NOT NULL DEFAULT FALSE;
