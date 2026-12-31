SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

-- DEV-3537: public ranks as each 15-minute check saw them, for "new best rank".
-- An entry is one snake in one season of one ladder.
-- No foreign key on purpose: its check would lock every ranked entry against
-- rating updates. BestRankJob deletes rows whose entry or season is gone.
CREATE TABLE leaderboard_entry_ranks (
    leaderboard_entry_id UUID NOT NULL,
    recorded_at TIMESTAMPTZ NOT NULL,
    rank INTEGER NOT NULL CHECK (rank > 0),
    PRIMARY KEY (leaderboard_entry_id, recorded_at)
);
