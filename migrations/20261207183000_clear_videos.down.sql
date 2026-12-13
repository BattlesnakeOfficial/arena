-- DEV-2870 down: clear videos are re-creatable by the sweep, so the
-- down migration just drops the table.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

DROP TABLE IF EXISTS clear_videos;
