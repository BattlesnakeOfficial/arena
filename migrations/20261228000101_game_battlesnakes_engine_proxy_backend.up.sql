-- DEV-3550: the engine proxy backend this snake used for this game. NULL means
-- a direct call, or a row from before this column. Alone in its file so the
-- exclusive lock on this hot table covers one catalog-only statement. No CHECK
-- or foreign key: validating one would scan the table under that lock.
SET LOCAL lock_timeout = '5s';

ALTER TABLE game_battlesnakes ADD COLUMN engine_proxy_backend text;
