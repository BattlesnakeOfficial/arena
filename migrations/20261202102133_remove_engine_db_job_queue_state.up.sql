-- DEV-1545: retire the engine-DB job types' queue state with the code.
-- Migrations run at boot inside AppState::from_config (setup_db_pool ->
-- run_migrations_with_lock), BEFORE the job and cron workers start, so the
-- new registry never claims one of the deleted jobs rows: cja would
-- otherwise release unknown-type rows uncharged and, once past its
-- 14-day UNKNOWN_JOB_MAX_AGE, dead-letter them.
-- The cron_pauses INSERTs pair with the crons DELETE because a Cloud Run
-- rolling replace keeps the OLD revision running (its cron worker still
-- has all three crons registered) until SIGKILL, and cja's claim_due
-- treats a cron with no crons row as never-run and fires it on the next
-- tick. claim_due checks cron_pauses BEFORE the crons row lock and the
-- first-row insert, so these pause rows block that re-fire from BOTH
-- revisions. They expire after 1 day and are inert afterwards (the new
-- registry never looks these names up; the later table-drop card can
-- remove them). A claim that already passed the pause check when this
-- migration commits can still fire once per cron; post-close all three
-- jobs are no-ops (0 games in the 4h window, walk complete 236,738/236,738,
-- repair queue 1,024/1,024 done).
-- cron_pauses is name-keyed (PRIMARY KEY) and deliberately not FK'd to
-- crons (20261110120000_AddCronPauses), so a pause row works with or
-- without a crons row. The crons rows for GameBackupJob are created
-- lazily by its first claim; PlayHistoryWalkJob and
-- DroppedFieldsRepairSweepJob rows were seeded by migrations
-- 20261105000000 / 20261114230000 (both stay unmodified).
-- Tables backup_batches, play_history_walk_cursor,
-- play_archive_exceptions, and dropped_fields_repair_queue are
-- INTENTIONALLY untouched: they are the historical record, and
-- dropped_fields_repair_queue.old_gcs_path is the DEV-2344 rollback
-- record.
DELETE FROM jobs
WHERE name IN (
    'GameBackupJob',
    'BackupSingleGameJob',
    'PlayHistoryWalkJob',
    'DroppedFieldsRepairSweepJob',
    'DroppedFieldsRepairGameJob'
);
DELETE FROM crons
WHERE name IN ('GameBackupJob', 'PlayHistoryWalkJob', 'DroppedFieldsRepairSweepJob');
INSERT INTO cron_pauses (name, paused_until) VALUES
    ('GameBackupJob', clock_timestamp() + INTERVAL '1 day'),
    ('PlayHistoryWalkJob', clock_timestamp() + INTERVAL '1 day'),
    ('DroppedFieldsRepairSweepJob', clock_timestamp() + INTERVAL '1 day')
ON CONFLICT (name) DO UPDATE SET paused_until = EXCLUDED.paused_until;
