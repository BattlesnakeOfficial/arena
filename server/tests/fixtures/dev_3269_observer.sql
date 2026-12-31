-- Only installed on disposable CI databases with the service administrator.
CREATE SCHEMA audit;
CREATE TABLE audit.events (seq bigserial, phase text, tag text, object_name text, statement text);
CREATE FUNCTION audit.record_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
    -- The INSERT below would assign a transaction ID, and DROP INDEX
    -- CONCURRENTLY must be the first action in its transaction. The drop is
    -- still recorded by sql_drop.
    IF tg_event = 'ddl_command_start' AND tg_tag = 'DROP INDEX' THEN
        RETURN;
    ELSIF tg_event = 'ddl_command_start' THEN
        INSERT INTO audit.events(phase, tag, statement) VALUES (tg_event, tg_tag, current_query());
    ELSIF tg_event = 'ddl_command_end' THEN
        INSERT INTO audit.events(phase, tag, object_name, statement)
        SELECT tg_event, command_tag, object_identity, current_query()
        FROM pg_event_trigger_ddl_commands();
    ELSE
        INSERT INTO audit.events(phase, tag, object_name, statement)
        SELECT tg_event, tg_tag, object_identity, current_query()
        FROM pg_event_trigger_dropped_objects();
    END IF;
END
$$;
CREATE EVENT TRIGGER audit_start ON ddl_command_start EXECUTE FUNCTION audit.record_ddl();
CREATE EVENT TRIGGER audit_end ON ddl_command_end EXECUTE FUNCTION audit.record_ddl();
CREATE EVENT TRIGGER audit_drop ON sql_drop EXECUTE FUNCTION audit.record_ddl();
