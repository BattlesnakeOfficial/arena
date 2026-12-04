-- Back to the pre-expand shape. Valid on a fresh/rolled-back DB (the
-- round-trip test); prod is roll-forward only.
DROP TRIGGER fill_users_username ON users;
DROP FUNCTION fill_users_username_from_github_login();
ALTER TABLE users DROP COLUMN username;   -- drops users_username_lower_unique with it
DROP TRIGGER update_github_identities_updated_at ON github_identities;
DROP TABLE github_identities;
