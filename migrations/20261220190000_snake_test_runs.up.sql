SET LOCAL lock_timeout = '5s';

-- DEV-3304: Test Snake runs execute in a background job, one call at a time,
-- and persist each unit as it finishes. One row per snake: a new run replaces
-- the previous one (no history). UNIQUE (battlesnake_id) is the backstop for
-- "one active run per snake"; start_or_attach serializes on the battlesnake row.
CREATE TABLE snake_test_runs (
    run_id uuid PRIMARY KEY,
    battlesnake_id uuid NOT NULL UNIQUE REFERENCES battlesnakes (battlesnake_id) ON DELETE CASCADE,
    status text NOT NULL CHECK (status IN ('running', 'finished', 'error')),
    tested_url text NOT NULL,
    tested_region text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);

CREATE TABLE snake_test_run_games (
    run_id uuid NOT NULL REFERENCES snake_test_runs (run_id) ON DELETE CASCADE,
    game_index int NOT NULL CHECK (game_index >= 1),
    label text NOT NULL,
    game_type text NOT NULL,
    board_size text NOT NULL,
    snake_count int NOT NULL CHECK (snake_count BETWEEN 2 AND 4),
    source text NOT NULL CHECK (source IN ('arena', 'custom')),
    PRIMARY KEY (run_id, game_index)
);

CREATE TABLE snake_test_run_calls (
    run_id uuid NOT NULL REFERENCES snake_test_runs (run_id) ON DELETE CASCADE,
    game_index int NOT NULL CHECK (game_index >= 0), -- 0 = the GET / identity call
    seq int NOT NULL CHECK (seq >= 0),
    name text NOT NULL,
    status text NOT NULL CHECK (status IN ('healthy', 'warning', 'snake_failure', 'proxy_fault')),
    http_status int,
    latency_ms bigint,
    summary text NOT NULL,
    body_excerpt text,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (run_id, game_index, seq)
);
