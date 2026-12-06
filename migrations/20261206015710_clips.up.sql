-- DEV-2867: one clip row per clip subject — an achievement earn, a
-- challenge clear, or a moment clear. achievement_clips is carried over
-- and dropped: same statuses and metrics, same object paths, one
-- sweep/render/store path parameterized by source (PR 2 of the Season 1
-- share/hype push).
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

CREATE TABLE clips (
    clip_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- Which kind of subject this clip belongs to; must agree with the
    -- exactly-one non-NULL subject column (enforced below).
    source TEXT NOT NULL CHECK (source IN ('achievement', 'challenge', 'moment')),
    achievement_earn_id UUID UNIQUE
        REFERENCES achievement_earns(achievement_earn_id) ON DELETE CASCADE,
    challenge_clear_id UUID UNIQUE
        REFERENCES challenge_clears(challenge_clear_id) ON DELETE CASCADE,
    moment_clear_id UUID UNIQUE
        REFERENCES moment_clears(moment_clear_id) ON DELETE CASCADE,
    -- pending: awaiting or retrying a render; rendered: object exists and
    -- serves; failed: attempts exhausted or nothing to render, terminal.
    status TEXT NOT NULL CHECK (status IN ('pending', 'rendered', 'failed')),
    attempts INTEGER NOT NULL DEFAULT 0,
    byte_size INTEGER,
    render_ms INTEGER,
    last_attempt_at TIMESTAMPTZ,
    rendered_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Exactly one subject column is set.
    CHECK (num_nonnulls(achievement_earn_id, challenge_clear_id, moment_clear_id) = 1),
    -- source agrees with the non-NULL column; together with
    -- num_nonnulls = 1 this pins the mapping both ways.
    CHECK (source <> 'achievement' OR achievement_earn_id IS NOT NULL),
    CHECK (source <> 'challenge' OR challenge_clear_id IS NOT NULL),
    CHECK (source <> 'moment' OR moment_clear_id IS NOT NULL),
    -- A rendered row always carries its result.
    CHECK (status <> 'rendered'
           OR (byte_size IS NOT NULL AND render_ms IS NOT NULL AND rendered_at IS NOT NULL))
);

-- Carry every achievement clip over: fresh clip_id (nothing external
-- references the old PK — object paths embed the earn id, not it), same
-- subject, status, attempts, and metrics. No re-render, no data loss.
-- Lock first: the draining old revision keeps writing achievement_clips
-- during a rolling deploy; a row committed after the INSERT's snapshot but
-- before DROP would otherwise be lost. ACCESS EXCLUSIVE up front (not
-- SHARE ROW EXCLUSIVE then DROP's upgrade) avoids a lock-upgrade deadlock;
-- DROP needs this lock anyway, so it adds no new wait, and lock_timeout
-- bounds it.
LOCK TABLE achievement_clips IN ACCESS EXCLUSIVE MODE;
INSERT INTO clips (source, achievement_earn_id, status, attempts, byte_size,
                   render_ms, last_attempt_at, rendered_at, created_at, updated_at)
SELECT 'achievement', achievement_earn_id, status, attempts, byte_size,
       render_ms, last_attempt_at, rendered_at, created_at, updated_at
FROM achievement_clips;

DROP TABLE achievement_clips;

-- The sweep's stale re-drive and terminal-fail steps both scan pending
-- rows by age (attempt filters evaluated in the query). Created after
-- the copy so the copy does not maintain it.
CREATE INDEX clips_pending_idx
    ON clips (updated_at)
    WHERE status = 'pending';

CREATE TRIGGER update_clips_updated_at
    BEFORE UPDATE ON clips
    FOR EACH ROW EXECUTE FUNCTION update_updated_at_column();
