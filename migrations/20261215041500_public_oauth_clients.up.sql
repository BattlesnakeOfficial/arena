SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

ALTER TABLE oauth_clients
    DROP CONSTRAINT oauth_clients_kind_check,
    ALTER COLUMN secret_hash DROP NOT NULL,
    ADD CONSTRAINT oauth_clients_kind_check CHECK (kind IN ('standard', 'hosting_provider', 'public')),
    ADD CONSTRAINT oauth_clients_secret_kind_check CHECK ((kind = 'public') = (secret_hash IS NULL));
