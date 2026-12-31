-- DEV-3550: which engine proxy serves each region's snakes. Every snake stays
-- on Cloud Run until a weight or pin changes. Operator SQL: docs/engine-proxy.md.
-- Backend URLs are env config, never stored here: requests carry the proxy token.
SET LOCAL lock_timeout = '5s';

CREATE TABLE engine_proxy_regions (
    region text PRIMARY KEY CHECK (region IN ('us-east4', 'europe-west4')),
    swapped boolean NOT NULL DEFAULT false
);

CREATE TABLE engine_proxy_backends (
    backend text PRIMARY KEY,
    region text NOT NULL REFERENCES engine_proxy_regions (region),
    weight integer NOT NULL CHECK (weight BETWEEN 0 AND 100)
);

CREATE TABLE engine_proxy_pins (
    battlesnake_id uuid PRIMARY KEY REFERENCES battlesnakes (battlesnake_id) ON DELETE CASCADE,
    backend text NOT NULL REFERENCES engine_proxy_backends (backend),
    created_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO engine_proxy_regions (region) VALUES ('us-east4'), ('europe-west4');

INSERT INTO engine_proxy_backends (backend, region, weight) VALUES
    ('cloud-run-us-east4', 'us-east4', 100),
    ('aws-us-east-1', 'us-east4', 0),
    ('cloud-run-europe-west4', 'europe-west4', 100),
    ('aws-eu-west-1', 'europe-west4', 0);
