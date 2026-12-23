WITH linked AS MATERIALIZED (
    (SELECT gb.game_id, gb.game_battlesnake_id, gb.created_at AS seat_at, 1 AS arm
     FROM game_battlesnakes gb
     WHERE gb.battlesnake_id = $4
       AND (gb.created_at, gb.game_battlesnake_id) < ($6::timestamptz, $7::uuid)
       AND EXISTS (SELECT 1 FROM leaderboard_games lg
                   WHERE lg.game_id = gb.game_id
                     AND lg.leaderboard_id = $1
                     AND lg.season_id = $2)
     ORDER BY gb.created_at DESC, gb.game_battlesnake_id DESC
     LIMIT (SELECT 500))
    UNION ALL
    SELECT lb.game_id, lb.game_battlesnake_id, lb.seat_at, 2 AS arm
    FROM leaderboard_entries le
    CROSS JOIN LATERAL (
        SELECT gb.game_id, gb.game_battlesnake_id, gb.created_at AS seat_at
        FROM game_battlesnakes gb
        WHERE gb.leaderboard_entry_id = le.leaderboard_entry_id
          AND (gb.created_at, gb.game_battlesnake_id) < ($8::timestamptz, $9::uuid)
          AND EXISTS (SELECT 1 FROM leaderboard_games lg
                      WHERE lg.game_id = gb.game_id
                        AND lg.leaderboard_id = $1
                        AND lg.season_id = $2)
        ORDER BY gb.created_at DESC, gb.game_battlesnake_id DESC
        LIMIT (SELECT 500)
    ) lb
    WHERE le.leaderboard_id = $1
      AND le.season_id = $2
      AND le.battlesnake_id = $4
)
SELECT p.game_id AS "game_id?", p.status AS "status?", p.board_size AS "board_size?",
       p.game_type AS "game_type?", p.created_at AS "created_at?", p.updated_at AS "updated_at?",
       p.finished_at AS "finished_at?", p.linked_at AS "linked_at?",
       m.direct_rows AS "direct_rows!", m.direct_floor AS "direct_floor?",
       m.direct_last_id AS "direct_last_id?",
       m.entry_rows AS "entry_rows!", m.entry_floor AS "entry_floor?",
       m.entry_last_id AS "entry_last_id?"
FROM (SELECT (SELECT count(*) FROM linked WHERE arm = 1) AS direct_rows,
             (SELECT min(seat_at) FROM linked WHERE arm = 1) AS direct_floor,
             (SELECT game_battlesnake_id FROM linked WHERE arm = 1
              ORDER BY seat_at, game_battlesnake_id LIMIT 1) AS direct_last_id,
             (SELECT count(*) FROM linked WHERE arm = 2) AS entry_rows,
             (SELECT min(seat_at) FROM linked WHERE arm = 2) AS entry_floor,
             (SELECT game_battlesnake_id FROM linked WHERE arm = 2
              ORDER BY seat_at, game_battlesnake_id LIMIT 1) AS entry_last_id) m
LEFT JOIN (
    SELECT g.game_id, g.status, g.board_size, g.game_type,
           g.created_at, g.updated_at, g.finished_at, c.linked_at
    FROM (SELECT game_id, max(seat_at) AS linked_at FROM linked GROUP BY game_id) c
    JOIN games g ON g.game_id = c.game_id
    WHERE g.status <> 'failed'
      AND ($3::text IS NULL OR g.status = $3)
    ORDER BY c.linked_at DESC, g.game_id
    LIMIT $5
) p ON TRUE
