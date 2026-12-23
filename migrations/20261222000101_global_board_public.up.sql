SET LOCAL lock_timeout = '5s';

-- DEV-3111: board points read each board's public ranking score
-- (leaderboard_entries.public_score, μ−3σ on the τ=0.01 public track), the
-- same column and games floor the board page now sorts by. Only the input
-- column changes: the body is #488's global_board_field from
-- 20261215093000_global_scores_spread verbatim, and the details and wrapper
-- functions are untouched.

CREATE OR REPLACE FUNCTION global_board_field(min_games integer)
RETURNS TABLE (user_id uuid, leaderboard_id uuid, best_score double precision,
               med double precision, p90 double precision, pts double precision, board_name text)
LANGUAGE sql STABLE AS $$
    WITH active_boards AS (SELECT * FROM global_active_boards()),
    best_per_board AS (
        SELECT b.user_id AS user_id, le.leaderboard_id AS leaderboard_id,
               MAX(le.public_score) AS best_score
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
