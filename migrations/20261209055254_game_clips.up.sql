-- DEV-2886: on-demand game window clips for social posts — one row per
-- (game, resolved window, variant, render version). The POST /api/admin
-- game-clips route is the driver (no sweep): it inserts/claims rows and
-- enqueues RenderGameClipJob. Render failures are terminal on their
-- first attempt; --retry is the re-render driver (attempts counts
-- claims since the last request/reset). Rendered MP4s live in the
-- game-backups bucket under videos/games/. game_id is ALWAYS the
-- canonical arena id (resolved by get_game_row_by_any_id), never the
-- caller's input id.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

CREATE TABLE game_clips (
    game_clip_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    game_id UUID NOT NULL REFERENCES games(game_id) ON DELETE CASCADE,
    -- The RESOLVED (clamped) window: the cache key's window axis.
    from_turn INTEGER NOT NULL,
    to_turn INTEGER NOT NULL,
    variant TEXT NOT NULL CHECK (variant IN ('square', 'vertical')),
    -- Bump GAME_CLIP_RENDER_VERSION to re-render after encoder changes;
    -- old rows/objects are inert (lookups filter on the current version).
    render_version INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'rendered', 'failed')),
    attempts INTEGER NOT NULL DEFAULT 0,
    byte_size INTEGER,
    render_ms INTEGER,
    last_attempt_at TIMESTAMPTZ,
    rendered_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CHECK (from_turn >= 0),
    CHECK (to_turn >= from_turn),
    CHECK (to_turn - from_turn + 1 <= 150),
    CHECK (status <> 'rendered'
           OR (byte_size IS NOT NULL AND render_ms IS NOT NULL AND rendered_at IS NOT NULL)),
    UNIQUE (game_id, from_turn, to_turn, variant, render_version)
);

CREATE INDEX game_clips_pending_idx
    ON game_clips (updated_at)
    WHERE status = 'pending';

CREATE TRIGGER update_game_clips_updated_at
    BEFORE UPDATE ON game_clips
    FOR EACH ROW EXECUTE FUNCTION update_updated_at_column();
