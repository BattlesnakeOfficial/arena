SELECT g.game_id, g.status, g.board_size, g.game_type,
                    g.created_at, g.updated_at, g.finished_at
             FROM leaderboard_games lg
             JOIN games g ON g.game_id = lg.game_id
             WHERE lg.leaderboard_id = $1
               AND lg.season_id = $2
               AND g.status <> 'failed'
               AND ($3::text IS NULL OR g.status = $3)
               AND lg.game_id IN (
                   SELECT gb.game_id
                   FROM game_battlesnakes gb
                   JOIN leaderboard_entries le
                     ON le.leaderboard_entry_id = gb.leaderboard_entry_id
                   WHERE le.leaderboard_id = $1
                     AND le.season_id = $2
                     AND le.battlesnake_id = $4
                   UNION ALL
                   SELECT gb.game_id
                   FROM game_battlesnakes gb
                   WHERE gb.battlesnake_id = $4
               )
             ORDER BY g.created_at DESC, g.game_id
             LIMIT $5