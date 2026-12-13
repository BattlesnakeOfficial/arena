-- no-transaction
-- Catch-up for entries rated by pre-expand revisions during PR 1's rollout:
-- their display_score moved but smoothed_score did not. Idempotent re-run of
-- PR 1's backfill (same window, same last-game anchor). The IS DISTINCT FROM
-- guard writes only genuinely-stale rows (and avoids bumping updated_at on
-- every entry via the BEFORE UPDATE trigger). Failure semantics: a
-- lock_timeout/deadlock raises, this migration fails, boot fails, Cloud Run
-- retries while the old revision serves, and committed batches persist.
CALL recompute_smoothed_scores();
