SET LOCAL lock_timeout = '5s';

-- Global player rankings: spread-normalized board scores instead of raw
-- per-board scores. Each board contributes a point value to a player, not a
-- raw score: med = median of the board's ranked field, p90 = 90th percentile
-- (percentile_cont, linear interpolation), and
--   board_score = GREATEST(0, 50 + 40 * (s - med) / (p90 - med))
-- with 50 returned when p90 = med (all tied / N=1). No upper cap: a big lead
-- still counts. Global = SUM of board scores over boards the player is
-- ranked on. No rating math is touched; this layer only reads each board's
-- ranking score (today leaderboard_entries.smoothed_score with
-- games_played >= min_games, the same column and floor the board page sorts
-- by — DEV-3135 swaps this one line later).

CREATE OR REPLACE FUNCTION board_spread_score(
    s double precision,
    med double precision,
    p90 double precision
) RETURNS double precision
LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT CASE
        WHEN p90 = med THEN 50.0
        ELSE GREATEST(0.0, 50.0 + 40.0 * (s - med) / (p90 - med))
    END
$$;

CREATE FUNCTION global_active_boards()
RETURNS TABLE (season_id uuid, leaderboard_id uuid, name text)
LANGUAGE sql STABLE AS $$
        SELECT s.season_id, s.leaderboard_id, l.name::text AS name
        FROM leaderboard_seasons s
        JOIN leaderboards l ON l.leaderboard_id = s.leaderboard_id
        WHERE s.starts_at <= clock_timestamp()
          AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at)
          AND l.disabled_at IS NULL
          AND l.visibility = 'public'
$$;

CREATE FUNCTION global_board_field(min_games integer)
RETURNS TABLE (user_id uuid, leaderboard_id uuid, best_score double precision,
               med double precision, p90 double precision, pts double precision, board_name text)
LANGUAGE sql STABLE AS $$
    WITH active_boards AS (SELECT * FROM global_active_boards()),
    best_per_board AS (
        SELECT b.user_id AS user_id, le.leaderboard_id AS leaderboard_id,
               MAX(le.smoothed_score) AS best_score
        FROM leaderboard_entries le
        JOIN active_boards ab ON ab.season_id = le.season_id AND ab.leaderboard_id = le.leaderboard_id
        JOIN battlesnakes b ON b.battlesnake_id = le.battlesnake_id
        JOIN leaderboard_registrations r ON r.leaderboard_id = le.leaderboard_id
                                       AND r.battlesnake_id = le.battlesnake_id
        WHERE r.disabled_at IS NULL
          AND b.deleted_at IS NULL
          AND le.games_played >= min_games
        GROUP BY b.user_id, le.leaderboard_id
    ),
    stats AS (
        SELECT bb.leaderboard_id AS leaderboard_id,
               percentile_cont(0.5) WITHIN GROUP (ORDER BY bb.best_score) AS med,
               percentile_cont(0.9) WITHIN GROUP (ORDER BY bb.best_score) AS p90
        FROM best_per_board bb
        GROUP BY bb.leaderboard_id
    )
        SELECT bb.user_id AS user_id, bb.leaderboard_id AS leaderboard_id,
               bb.best_score, st.med, st.p90,
               board_spread_score(bb.best_score, st.med, st.p90) AS pts,
               ab.name AS board_name
        FROM best_per_board bb
        JOIN stats st ON st.leaderboard_id = bb.leaderboard_id
        JOIN active_boards ab ON ab.leaderboard_id = bb.leaderboard_id
$$;

CREATE OR REPLACE FUNCTION global_player_score_details(min_games integer)
RETURNS TABLE (
    user_id uuid,
    best_scores double precision[],
    total_score double precision,
    enabled_leaderboards bigint,
    board_names text[],
    unranked_names text[]
) LANGUAGE sql STABLE AS $$
    WITH active_boards AS (SELECT * FROM global_active_boards()),
    per_owner AS (
        SELECT pbp.user_id AS user_id,
               ARRAY_AGG(pbp.pts ORDER BY pbp.leaderboard_id) AS best_scores,
               SUM(pbp.pts ORDER BY pbp.pts) AS total_score,
               ARRAY_AGG(pbp.board_name ORDER BY pbp.leaderboard_id) AS board_names,
               ARRAY_AGG(pbp.leaderboard_id ORDER BY pbp.leaderboard_id) AS board_ids
        FROM global_board_field($1) pbp
        GROUP BY pbp.user_id
    )
    SELECT po.user_id,
           po.best_scores,
           po.total_score,
           (SELECT COUNT(*) FROM active_boards)::bigint AS enabled_leaderboards,
           po.board_names,
           COALESCE(
               (SELECT array_agg(ab.name ORDER BY ab.leaderboard_id)
                FROM active_boards ab
                WHERE NOT (ab.leaderboard_id = ANY(po.board_ids))),
               '{}'::text[]
           ) AS unranked_names
    FROM per_owner po
$$;

-- Keep the exact 4-column signature so callers (and the Cloud Run revision
-- still serving during rollout) are unaffected: best_scores now carries
-- board points (still ordered by leaderboard_id), total_score their SUM.
CREATE OR REPLACE FUNCTION global_player_scores(min_games integer)
RETURNS TABLE (
    user_id uuid,
    best_scores double precision[],
    total_score double precision,
    enabled_leaderboards bigint
) LANGUAGE sql STABLE AS $$
    SELECT
        d.user_id,
        d.best_scores,
        d.total_score,
        d.enabled_leaderboards
    FROM global_player_score_details($1) d
$$;
