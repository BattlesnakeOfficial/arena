-- DEV-3112: drop the rating storage that public_mu/public_sigma/public_score
-- replaced. Permanent: the old ratings cannot be recomputed exactly.
-- Catalog-only; no rows are rewritten. Entries lock before results, the same
-- order rating transactions use.
SET LOCAL lock_timeout = '5s';

ALTER TABLE leaderboard_entries
    DROP COLUMN mu,
    DROP COLUMN sigma,
    DROP COLUMN display_score,
    DROP COLUMN smoothed_score;

ALTER TABLE leaderboard_game_results
    DROP COLUMN mu_before,
    DROP COLUMN mu_after,
    DROP COLUMN sigma_before,
    DROP COLUMN sigma_after,
    DROP COLUMN display_score_change;

DROP TABLE weng_lin_ratings;
