SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

DO $$
BEGIN
    IF EXISTS (SELECT FROM oauth_clients WHERE kind = 'public') THEN
        RAISE EXCEPTION 'Resolve public OAuth registrations before rolling back';
    END IF;
END $$;

ALTER TABLE oauth_clients
    DROP CONSTRAINT oauth_clients_secret_kind_check,
    DROP CONSTRAINT oauth_clients_kind_check,
    ADD CONSTRAINT oauth_clients_kind_check CHECK (kind IN ('standard', 'hosting_provider')),
    ALTER COLUMN secret_hash SET NOT NULL;
