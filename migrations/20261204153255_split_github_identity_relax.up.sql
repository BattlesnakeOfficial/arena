-- DEV-2850 (relax third): the expand revision now serves 100% of traffic.
-- (1) Catch up identity rows for users the pre-expand revision created
--     during the expand rollout window (users row with external_github_id,
--     no github_identities row). The guard on external_github_id IS NOT
--     NULL keeps the INSERT ... SELECT from ever feeding a NULL github_id
--     (github_identities.github_id is NOT NULL).
-- (2) Relax the legacy columns so this PR's code can stop writing them.
--     The UNIQUE on external_github_id stays until the drop migration —
--     the expand revision's INSERT still names it, and NULLs don't
--     participate in a unique constraint anyway.
INSERT INTO github_identities (user_id, github_id, github_login,
                               github_avatar_url, github_name, github_email)
SELECT u.user_id, u.external_github_id, u.github_login,
       u.github_avatar_url, u.github_name, u.github_email
FROM users u
WHERE u.external_github_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM github_identities gi WHERE gi.user_id = u.user_id);

ALTER TABLE users
    ALTER COLUMN external_github_id DROP NOT NULL,
    ALTER COLUMN github_login DROP NOT NULL;
