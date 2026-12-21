-- Local inverse only. Never undo AddSessions for recovery.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'sessions'::regclass
               AND tgname = 'update_sessions_updated_at' AND NOT tgisinternal)
       AND NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'sessions'::regclass
                       AND tgname = 'update_sessions_updated_at_legacy' AND NOT tgisinternal) THEN
        CREATE TRIGGER update_sessions_updated_at_legacy BEFORE UPDATE ON sessions FOR EACH ROW EXECUTE FUNCTION update_updated_at_column();
    END IF;
END
$$;
