-- The catch-up rows are exactly what the expand revision's login would
-- create on each user's next login, so they are deliberately kept. The
-- NOT NULLs are restored for schema symmetry; this is only valid on a
-- fresh/rolled-back DB where no username-only INSERT has run (prod is
-- roll-forward only).
ALTER TABLE users
    ALTER COLUMN external_github_id SET NOT NULL,
    ALTER COLUMN github_login SET NOT NULL;
