-- DEV-3601: the private random seed behind a Royale game's hazard sides, saved
-- so a restarted game keeps its hazards. SECRET while the game runs: anyone who
-- has it can compute every future shrink, so never log or serve it. The u64 is
-- stored bit for bit, so negative values are normal. NULL means the game is not
-- Royale, or the row was written by a binary from before this column.
-- Alone in its file so the exclusive lock on this hot table covers one
-- catalog-only statement.
SET LOCAL lock_timeout = '5s';

ALTER TABLE game_resume_states ADD COLUMN royale_hazard_seed BIGINT;
