-- Local inverse only. Never undo AddSessions for recovery.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'sessions'::regclass
               AND tgname = 'update_sessions_updated_at_legacy' AND NOT tgisinternal)
       AND NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'sessions'::regclass
                       AND tgname = 'update_sessions_updated_at' AND NOT tgisinternal) THEN
        ALTER TRIGGER update_sessions_updated_at_legacy ON sessions RENAME TO update_sessions_updated_at;
    END IF;
END
$$;
