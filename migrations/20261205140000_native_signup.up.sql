-- DEV-2852: Battlesnake-native signup.
CREATE TABLE signup_attempts (
    signup_attempt_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- hex(sha256(salt || ip)) — a salted digest for counting, pruned at
    -- 24h. Arena policy: no persisted raw IPs; the salt is a discriminator
    -- (not a secret) that keeps the stored value from being a plain
    -- raw-IP digest.
    ip_hash TEXT,
    email TEXT NOT NULL,
    attempted_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX signup_attempts_ip_hash_idx ON signup_attempts (ip_hash, attempted_at);
CREATE INDEX signup_attempts_email_idx ON signup_attempts (lower(email), attempted_at);
ALTER TABLE sessions ADD COLUMN pending_github_signup JSONB;
