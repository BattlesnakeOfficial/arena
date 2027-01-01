SET LOCAL lock_timeout = '5s';

-- DEV-3693: one row per snake, the latest region comparison. Separate from
-- snake_test_runs so a Test Snake run doesn't replace it.
CREATE TABLE snake_region_runs (
    run_id uuid PRIMARY KEY,
    battlesnake_id uuid NOT NULL UNIQUE REFERENCES battlesnakes (battlesnake_id) ON DELETE CASCADE,
    status text NOT NULL CHECK (status IN ('running', 'finished', 'error')),
    tested_url text NOT NULL,
    tested_region text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    started_at timestamptz, -- set once, by the only attempt that may call the snake
    finished_at timestamptz
);

CREATE TABLE snake_region_run_calls (
    run_id uuid NOT NULL REFERENCES snake_region_runs (run_id) ON DELETE CASCADE,
    seq int NOT NULL CHECK (seq >= 0), -- order of the calls in the run
    region text NOT NULL,
    step text NOT NULL CHECK (step IN ('start', 'warmup', 'move', 'end')),
    status text NOT NULL CHECK (status IN ('healthy', 'warning', 'snake_failure', 'proxy_fault')),
    http_status int,
    latency_ms bigint,
    summary text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (run_id, seq)
);
