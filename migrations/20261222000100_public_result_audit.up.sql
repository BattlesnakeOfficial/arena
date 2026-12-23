-- DEV-3326: public-track (tau=0.01) audit pairs on every game result.
-- Nullable, no default and no backfill, so this is metadata-only. New results
-- get them from the live writer; `arena replay-public-ratings` fills history.
-- public_sigma_before is the un-inflated stored sigma (like sigma_before): a
-- pre-game prediction must inflate it with the row's public_tau,
-- sqrt(sigma^2 + public_tau^2) (cf. scoring::weng_lin::pre_game_sigma), never
-- use it directly.
SET LOCAL lock_timeout = '5s';
ALTER TABLE leaderboard_game_results
    ADD COLUMN public_mu_before double precision,
    ADD COLUMN public_sigma_before double precision,
    ADD COLUMN public_mu_after double precision,
    ADD COLUMN public_sigma_after double precision;
