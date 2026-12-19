-- DEV-3269: bracket cja AddSessions (20250413182934). The renamed
-- trigger maintains timestamps until the replacement is verified.
DO $$
BEGIN
    LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE;
    IF (SELECT count(*) FROM pg_trigger
        WHERE tgrelid = 'sessions'::regclass AND NOT tgisinternal) <> 2
       OR (SELECT count(*) FROM pg_trigger
           WHERE tgrelid = 'sessions'::regclass AND NOT tgisinternal
             AND tgname IN ('update_sessions_updated_at', 'update_sessions_updated_at_legacy')
             AND tgenabled = 'O' AND tgtype = 19
             AND tgfoid = 'update_updated_at_column()'::regprocedure
             AND tgqual IS NULL AND tgattr = ''::int2vector
             AND tgnargs = 0 AND tgconstraint = 0) <> 2 THEN
        RAISE EXCEPTION 'unexpected sessions trigger set during cja adoption';
    END IF;
    DROP TRIGGER update_sessions_updated_at_legacy ON sessions;
END
$$;
