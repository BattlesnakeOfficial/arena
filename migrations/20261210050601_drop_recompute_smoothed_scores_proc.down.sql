SET LOCAL lock_timeout = '5s';

-- Batched, resumable backfill for smoothed_score (the DEV-2636 pattern:
-- migrations/20261121120400/500/800). Walks leaderboard_entries in
-- leaderboard_entry_id order in batches of 50, locks each batch FOR UPDATE
-- in that order -- the same total order rating transactions take entry locks
-- (leaderboard_ratings.rs, DEV-1519) -- and commits after each batch, so no
-- long-held or table-level locks ever appear. Idempotent: the
-- IS DISTINCT FROM guard skips rows already correct, so a failed run
-- retries cheaply (committed batches persist).
CREATE PROCEDURE recompute_smoothed_scores() LANGUAGE plpgsql AS $$
DECLARE
    last_entry UUID := '00000000-0000-0000-0000-000000000000';
    batch_end UUID;
BEGIN
    PERFORM set_config('lock_timeout', '5s', true);
    LOOP
        SELECT leaderboard_entry_id INTO batch_end FROM (
            SELECT leaderboard_entry_id FROM leaderboard_entries
            WHERE leaderboard_entry_id > last_entry
            ORDER BY leaderboard_entry_id LIMIT 50
        ) batch ORDER BY leaderboard_entry_id DESC LIMIT 1;
        EXIT WHEN batch_end IS NULL;

        -- Lock the batch in entry-id order (ascending), matching the rating
        -- transaction's lock order: two lockers taking the same total order
        -- cannot deadlock.
        PERFORM 1 FROM leaderboard_entries
        WHERE leaderboard_entry_id > last_entry
          AND leaderboard_entry_id <= batch_end
        ORDER BY leaderboard_entry_id
        FOR UPDATE;

        UPDATE leaderboard_entries le
        SET smoothed_score = w.mean_display
        FROM (
            SELECT e.leaderboard_entry_id,
                   AVG(lgr.mu_after - 3.0 * lgr.sigma_after) AS mean_display
            FROM leaderboard_entries e
            JOIN LATERAL (
                -- Window anchored at the entry's LAST game result (not now):
                -- an idle snake keeps its standing instead of decaying to 0.
                -- The NOT NULL join condition is load-bearing: it drops
                -- entries with no game results, which keep the 0.0 default
                -- (their mean would be NULL and violate the NOT NULL column).
                SELECT MAX(g.created_at) AS last_at
                FROM leaderboard_game_results g
                WHERE g.leaderboard_entry_id = e.leaderboard_entry_id
            ) anchor ON anchor.last_at IS NOT NULL
            JOIN LATERAL (
                SELECT r.mu_after, r.sigma_after
                FROM leaderboard_game_results r
                WHERE r.leaderboard_entry_id = e.leaderboard_entry_id
                  AND r.created_at >= anchor.last_at - interval '7 days'
                  -- ^ must equal SMOOTHED_SCORE_WINDOW_DAYS
                  --   (models/leaderboard.rs); pinned by the
                  --   recompute_procedure_matches_rust_writer test.
            ) lgr ON TRUE
            WHERE e.leaderboard_entry_id > last_entry
              AND e.leaderboard_entry_id <= batch_end
            GROUP BY e.leaderboard_entry_id
        ) w
        WHERE le.leaderboard_entry_id = w.leaderboard_entry_id
          AND le.smoothed_score IS DISTINCT FROM w.mean_display;

        last_entry := batch_end;
        COMMIT;
        PERFORM set_config('lock_timeout', '5s', true);
    END LOOP;
END;
$$;
