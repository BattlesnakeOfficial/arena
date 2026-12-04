-- DEV-2850 (contract third): the relax revision serves 100% of traffic and
-- its code neither reads nor writes the legacy GitHub columns (verified by
-- the grep gates). Mirror of DEV-2206's drop-after-expand-stop.
DO $$
DECLARE
    missing INTEGER;
BEGIN
    SELECT COUNT(*) INTO missing
    FROM users u
    WHERE NOT EXISTS (SELECT 1 FROM github_identities gi WHERE gi.user_id = u.user_id);
    IF missing > 0 THEN
        RAISE EXCEPTION 'DEV-2850: % user(s) have no github_identities row; refusing to drop users.github_*', missing;
    END IF;
END $$;

DROP TRIGGER fill_users_username ON users;
DROP FUNCTION fill_users_username_from_github_login();

ALTER TABLE users
    DROP COLUMN external_github_id,   -- drops users_external_github_id_key with it
    DROP COLUMN github_login,
    DROP COLUMN github_avatar_url,
    DROP COLUMN github_name,
    DROP COLUMN github_email;
