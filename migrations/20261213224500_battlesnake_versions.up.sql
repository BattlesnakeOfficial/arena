CREATE TABLE battlesnake_versions (
    battlesnake_version_id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    battlesnake_id uuid NOT NULL REFERENCES battlesnakes(battlesnake_id) ON DELETE CASCADE,
    version text NOT NULL CHECK (
        char_length(version) BETWEEN 1 AND 64 AND version = btrim(version) AND version <> '(not set)'
    ),
    first_seen_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    first_seen_game_id uuid REFERENCES games(game_id) ON DELETE SET NULL
);

CREATE INDEX battlesnake_versions_snake_seen_idx ON battlesnake_versions (battlesnake_id, first_seen_at);
