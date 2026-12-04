-- Mirror of the challenge/moment framework down migrations: delete the
-- new source's rows BEFORE restoring the narrower CHECK (ADD CONSTRAINT
-- validates existing rows). No set grants can exist in prod while the
-- registry is empty; dev/test DBs are recreated per test.
DELETE FROM customization_grants WHERE source = 'set';

ALTER TABLE customization_grants DROP CONSTRAINT customization_grants_source_check;
ALTER TABLE customization_grants ADD CONSTRAINT customization_grants_source_check
    CHECK (source IN ('pre_token', 'play_import', 'admin', 'token', 'achievement', 'code', 'challenge', 'moment'));

DROP TABLE IF EXISTS set_clears;
