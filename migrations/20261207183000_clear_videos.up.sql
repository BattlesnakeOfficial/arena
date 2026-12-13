-- DEV-2870: one row per (clear, variant) for the branded clear videos.
-- clips' shape plus the variant axis; achievement earns are out of scope
-- (a possible follow-up if wanted). PR 5 of the Season 1 share/hype push.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

CREATE TABLE clear_videos (
    clear_video_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- Which kind of clear this video belongs to; must agree with the
    -- exactly-one non-NULL subject column (enforced below).
    source TEXT NOT NULL CHECK (source IN ('challenge', 'moment')),
    challenge_clear_id UUID
        REFERENCES challenge_clears(challenge_clear_id) ON DELETE CASCADE,
    moment_clear_id UUID
        REFERENCES moment_clears(moment_clear_id) ON DELETE CASCADE,
    -- square (1080x1080) or vertical (1080x1920, 9:16).
    variant TEXT NOT NULL CHECK (variant IN ('square', 'vertical')),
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
    CHECK (num_nonnulls(challenge_clear_id, moment_clear_id) = 1),
    -- source agrees with the non-NULL column; together with
    -- num_nonnulls = 1 this pins the mapping both ways.
    CHECK (source <> 'challenge' OR challenge_clear_id IS NOT NULL),
    CHECK (source <> 'moment' OR moment_clear_id IS NOT NULL),
    -- A rendered row always carries its result.
    CHECK (status <> 'rendered'
           OR (byte_size IS NOT NULL AND render_ms IS NOT NULL AND rendered_at IS NOT NULL)),
    UNIQUE (challenge_clear_id, variant),
    UNIQUE (moment_clear_id, variant)
);

CREATE INDEX clear_videos_pending_idx
    ON clear_videos (updated_at)
    WHERE status = 'pending';

CREATE TRIGGER update_clear_videos_updated_at
    BEFORE UPDATE ON clear_videos
    FOR EACH ROW EXECUTE FUNCTION update_updated_at_column();
