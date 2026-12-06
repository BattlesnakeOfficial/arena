-- DEV-2867 down: restore achievement_clips from the carried rows and drop
-- the generalized table. Challenge/moment clip state is discarded (their
-- sweep re-creates it).
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

CREATE TABLE achievement_clips (
    achievement_earn_id UUID PRIMARY KEY
        REFERENCES achievement_earns(achievement_earn_id) ON DELETE CASCADE,
    status TEXT NOT NULL CHECK (status IN ('pending', 'rendered', 'failed')),
    attempts INTEGER NOT NULL DEFAULT 0,
    byte_size INTEGER,
    render_ms INTEGER,
    last_attempt_at TIMESTAMPTZ,
    rendered_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CHECK (status <> 'rendered'
           OR (byte_size IS NOT NULL AND render_ms IS NOT NULL AND rendered_at IS NOT NULL))
);

INSERT INTO achievement_clips (achievement_earn_id, status, attempts, byte_size,
                               render_ms, last_attempt_at, rendered_at, created_at, updated_at)
SELECT achievement_earn_id, status, attempts, byte_size,
       render_ms, last_attempt_at, rendered_at, created_at, updated_at
FROM clips
WHERE source = 'achievement';

CREATE INDEX achievement_clips_pending_idx
    ON achievement_clips (updated_at)
    WHERE status = 'pending';

CREATE TRIGGER update_achievement_clips_updated_at
    BEFORE UPDATE ON achievement_clips
    FOR EACH ROW EXECUTE FUNCTION update_updated_at_column();

DROP TABLE clips;
