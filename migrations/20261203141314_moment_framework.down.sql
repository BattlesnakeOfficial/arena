-- Mirror of the challenge-framework down migration: delete the new
-- source's rows BEFORE restoring the narrower CHECK (ADD CONSTRAINT
-- validates existing rows). No moment grants can exist in prod while the
-- registry is empty; dev/test DBs are recreated per test.
DELETE FROM customization_grants WHERE source = 'moment';

ALTER TABLE customization_grants DROP CONSTRAINT customization_grants_source_check;
ALTER TABLE customization_grants ADD CONSTRAINT customization_grants_source_check
    CHECK (source IN ('pre_token', 'play_import', 'admin', 'token', 'achievement', 'code', 'challenge'));

DROP TABLE IF EXISTS moment_clears;
DROP TABLE IF EXISTS moment_attempts;
