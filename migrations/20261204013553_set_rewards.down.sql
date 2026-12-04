-- Mirror of the challenge/moment framework down migrations: delete the
-- new source's rows BEFORE restoring the narrower CHECK (ADD CONSTRAINT
-- validates existing rows). The DELETE is load-bearing forever, not just
-- pre-launch: this PR ships a NON-empty set registry, so from Jan 1
-- 2027 on, rolling back deletes real players' earned set grants — they
-- are not re-derivable afterwards (set_clears drops below, and there is
-- no re-earn sweep) — and their set_clears completion rows go with the
-- table. Dev/test DBs are recreated per test.
DELETE FROM customization_grants WHERE source = 'set';

ALTER TABLE customization_grants DROP CONSTRAINT customization_grants_source_check;
ALTER TABLE customization_grants ADD CONSTRAINT customization_grants_source_check
    CHECK (source IN ('pre_token', 'play_import', 'admin', 'token', 'achievement', 'code', 'challenge', 'moment'));

DROP TABLE IF EXISTS set_clears;
