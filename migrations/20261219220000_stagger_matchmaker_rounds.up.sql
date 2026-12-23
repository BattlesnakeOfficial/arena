SET LOCAL lock_timeout = '5s';
ALTER TABLE leaderboards ADD COLUMN matchmaker_last_round_at timestamptz;
CREATE TABLE leaderboard_rotation (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    generation bigint NOT NULL DEFAULT 0,
    cursor_id uuid,
    visited_at timestamptz,
    pause_until timestamptz,
    -- Admission waits for a post-commit check against the previous expiry.
    renewal_from timestamptz,
    activated_at timestamptz,
    drained_at timestamptz
);
INSERT INTO leaderboard_rotation DEFAULT VALUES;
