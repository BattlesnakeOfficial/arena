-- Rollback to the relax state. Valid while every user has a
-- github_identities row (true until the native-signup PR of the accounts
-- effort ships). The columns come back NULLable — the relax revision's
-- INSERT omits them.
ALTER TABLE users
    ADD COLUMN external_github_id BIGINT,
    ADD COLUMN github_login TEXT,
    ADD COLUMN github_avatar_url TEXT,
    ADD COLUMN github_name TEXT,
    ADD COLUMN github_email TEXT;

-- Trigger disabled around the backfill so it doesn't bump every user's
-- updated_at (shown on /me) — symmetric with the expand migration.
ALTER TABLE users DISABLE TRIGGER update_users_updated_at;

UPDATE users u
SET external_github_id = gi.github_id,
    github_login = gi.github_login,
    github_avatar_url = gi.github_avatar_url,
    github_name = gi.github_name,
    github_email = gi.github_email
FROM github_identities gi
WHERE gi.user_id = u.user_id;

ALTER TABLE users ENABLE TRIGGER update_users_updated_at;

ALTER TABLE users ADD CONSTRAINT users_external_github_id_key UNIQUE (external_github_id);

-- Restore the expand state's fill trigger (the relax revision still
-- inserts users without a username) — byte-identical to the expand
-- migration's function.
CREATE OR REPLACE FUNCTION fill_users_username_from_github_login()
RETURNS TRIGGER AS $$
DECLARE
    candidate TEXT;
    suffix INTEGER;
BEGIN
    IF NEW.username IS NULL THEN
        candidate := NEW.github_login;
        IF EXISTS (SELECT 1 FROM users WHERE LOWER(username) = LOWER(candidate)) THEN
            suffix := 2;
            WHILE EXISTS (SELECT 1 FROM users
                          WHERE LOWER(username) = LOWER(NEW.github_login || '-' || suffix)) LOOP
                suffix := suffix + 1;
            END LOOP;
            candidate := NEW.github_login || '-' || suffix;
        END IF;
        NEW.username := candidate;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER fill_users_username
    BEFORE INSERT ON users
    FOR EACH ROW
    EXECUTE FUNCTION fill_users_username_from_github_login();
