-- Mirror of the unlock-codes down migration: delete the new source's rows
-- BEFORE restoring the narrower CHECK (ADD CONSTRAINT validates existing
-- rows). No challenge grants can exist in prod while the registry is
-- empty; dev/test DBs are recreated per test.
DELETE FROM customization_grants WHERE source = 'challenge';

ALTER TABLE customization_grants DROP CONSTRAINT customization_grants_source_check;
ALTER TABLE customization_grants ADD CONSTRAINT customization_grants_source_check
    CHECK (source IN ('pre_token', 'play_import', 'admin', 'token', 'achievement', 'code'));

DROP TABLE IF EXISTS challenge_clears;
DROP TABLE IF EXISTS challenge_attempts;
