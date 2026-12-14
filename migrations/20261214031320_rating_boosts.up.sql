SET LOCAL lock_timeout = '5s';
ALTER TABLE battlesnakes ADD COLUMN auto_rating_boost boolean NOT NULL DEFAULT true,
    ADD COLUMN last_rating_boost_at timestamptz;
ALTER TABLE leaderboard_entries ADD COLUMN boost_until_sequence bigint NOT NULL DEFAULT 0 CHECK (boost_until_sequence >= 0);
ALTER TABLE leaderboard_games ADD COLUMN public_apply_order bigint;
CREATE SEQUENCE public_rating_apply_seq AS bigint START 1 CACHE 1 OWNED BY leaderboard_games.public_apply_order;
ALTER TABLE leaderboard_game_results ADD COLUMN public_tau double precision NOT NULL DEFAULT 0.01;
ALTER TABLE leaderboard_game_results ADD CONSTRAINT leaderboard_game_results_public_tau_valid
    CHECK (public_tau >= 0.01 AND public_tau < 'Infinity'::double precision) NOT VALID;
