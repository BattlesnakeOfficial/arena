-- DEV-2853: passkey account recovery via email magic link.
CREATE TABLE recovery_tokens (
    recovery_token_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- hex(sha256(secret)); the raw secret only ever lives in the email link.
    token_hash TEXT NOT NULL UNIQUE,
    user_id UUID NOT NULL REFERENCES users (user_id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL,
    used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX recovery_tokens_user_id_idx ON recovery_tokens (user_id, created_at);

CREATE TABLE recovery_attempts (
    recovery_attempt_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- hex(sha256(salt || ip)), same no-persisted-IP policy as signup_attempts.
    -- NULL on the per-account rows: only ONE row per request (the one with
    -- NULL user_id) carries the ip hash, so a request is charged once
    -- against the per-IP cap however many accounts it resolved to.
    ip_hash TEXT,
    -- The account the identifier resolved to (NULL on the per-IP row and
    -- when the identifier didn't resolve). The typed identifier is never
    -- persisted.
    user_id UUID REFERENCES users (user_id) ON DELETE SET NULL,
    attempted_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX recovery_attempts_ip_hash_idx ON recovery_attempts (ip_hash, attempted_at);
CREATE INDEX recovery_attempts_user_id_idx ON recovery_attempts (user_id, attempted_at);

ALTER TABLE sessions ADD COLUMN pending_recovery JSONB;

ALTER TABLE notification_emails ADD COLUMN recovery_user_id UUID REFERENCES users (user_id) ON DELETE CASCADE;
ALTER TABLE notification_emails DROP CONSTRAINT notification_email_verification;
ALTER TABLE notification_emails ADD CONSTRAINT notification_email_verification
    CHECK ((text IS NULL) = (num_nonnulls(claim_imported_account_id, notification_email_request_id, recovery_user_id) = 1));
ALTER TABLE notification_emails DROP CONSTRAINT notification_email_request_exclusive;
ALTER TABLE notification_emails ADD CONSTRAINT notification_email_request_exclusive
    CHECK (num_nonnulls(claim_imported_account_id, notification_email_request_id, recovery_user_id) <= 1);
