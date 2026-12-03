-- The tournament Import-from-Leaderboard feature is gone (DEV-2779), so the
-- per-snake opt-out column is unused. Drop it.
SET LOCAL lock_timeout = '5s';

ALTER TABLE battlesnakes DROP COLUMN allow_tournament_import;
