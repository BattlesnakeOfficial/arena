-- DEV-2850 (expand third of the identity split): users.username becomes the
-- arena-owned handle (unique, case-insensitive), backfilled from
-- github_login; GitHub-owned profile data moves to github_identities.
-- From here on a GitHub rename never renames the arena user (decision 5).
-- The five users.github_* columns STAY: the previous revision still serves
-- during rollout and reads/writes them — the drop is a later PR, after this
-- revision serves 100% of traffic (the DEV-2185/DEV-2206 pattern).

-- 1) github_identities, copied from the current users columns.
CREATE TABLE github_identities (
    user_id UUID PRIMARY KEY REFERENCES users (user_id) ON DELETE CASCADE,
    github_id BIGINT NOT NULL UNIQUE,
    github_login TEXT NOT NULL,
    github_avatar_url TEXT,
    github_name TEXT,
    github_email TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TRIGGER update_github_identities_updated_at
    BEFORE UPDATE ON github_identities
    FOR EACH ROW
    EXECUTE FUNCTION update_updated_at_column();

INSERT INTO github_identities (user_id, github_id, github_login,
                               github_avatar_url, github_name, github_email)
SELECT user_id, external_github_id, github_login,
       github_avatar_url, github_name, github_email
FROM users;

-- 2) users.username, backfilled from github_login, deduplicated.
ALTER TABLE users ADD COLUMN username TEXT;

-- Trigger disabled around the maintenance write so it doesn't bump every
-- user's updated_at (shown on /me) — same pattern as
-- 20261108183050_drop_github_token_columns.
ALTER TABLE users DISABLE TRIGGER update_users_updated_at;

DO $$
DECLARE
    collisions INTEGER;
BEGIN
    UPDATE users SET username = github_login;

    -- GitHub logins were never unique in arena (renames, case variants),
    -- but usernames are: keep the earliest-created login verbatim and
    -- suffix later colliders. Loop to a fixed point because a suffixed
    -- name can itself collide with an organic login.
    --
    -- "Earliest wins" applies per iteration of the loop: a suffixed
    -- collider can keep `foo-2` over a later-created organic `foo-2`,
    -- which then becomes `foo-2-2`.
    LOOP
        WITH ranked AS (
            SELECT user_id, username,
                   ROW_NUMBER() OVER (
                       PARTITION BY LOWER(username)
                       ORDER BY created_at, user_id
                   ) AS rn
            FROM users
        )
        UPDATE users u
        SET username = r.username || '-' || r.rn
        FROM ranked r
        WHERE r.user_id = u.user_id AND r.rn > 1;

        SELECT COUNT(*) INTO collisions
        FROM (SELECT 1 FROM users GROUP BY LOWER(username) HAVING COUNT(*) > 1) c;
        EXIT WHEN collisions = 0;
    END LOOP;
END $$;

ALTER TABLE users ENABLE TRIGGER update_users_updated_at;

ALTER TABLE users ALTER COLUMN username SET NOT NULL;
CREATE UNIQUE INDEX users_username_lower_unique ON users (LOWER(username));

-- 3) Rollout-window bridge: the previous revision's INSERT INTO users does
-- not know the username column. Fill it from github_login with the same
-- dedupe scheme the backfill used, so username stays NOT NULL while the
-- old revision can still create users. Dropped by the drop PR.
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
