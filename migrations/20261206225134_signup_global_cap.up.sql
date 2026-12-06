CREATE INDEX signup_attempts_attempted_at_idx ON signup_attempts (attempted_at);
CREATE INDEX recovery_attempts_attempted_at_idx ON recovery_attempts (attempted_at);
CREATE TABLE global_cap_alerts (
    kind TEXT NOT NULL,
    window_start TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (kind, window_start)
);
