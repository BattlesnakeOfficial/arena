-- DEV-2886: revert on-demand game window clips.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

DROP TABLE IF EXISTS game_clips;
