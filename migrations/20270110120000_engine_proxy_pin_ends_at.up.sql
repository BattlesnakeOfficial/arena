-- DEV-3656: pins that end. Operator SQL: docs/engine-proxy.md.
-- ends_at: when the pin stops applying. NULL means it never ends. Finite only:
-- the site can't show 'infinity' as a date.
-- owner_on_aws: the owner moved the snake to AWS before the end.
-- owner_notice_at: when the owner's email was handled. Without an
-- owner_notice_id the owner had no address.
SET LOCAL lock_timeout = '5s';

ALTER TABLE engine_proxy_pins
    ADD COLUMN ends_at timestamptz CHECK (isfinite(ends_at)),
    ADD COLUMN owner_on_aws boolean NOT NULL DEFAULT false,
    ADD COLUMN owner_notice_at timestamptz,
    ADD COLUMN owner_notice_id uuid REFERENCES notifications (notification_id) ON DELETE SET NULL,
    ADD CONSTRAINT engine_proxy_pins_notice CHECK (owner_notice_id IS NULL OR owner_notice_at IS NOT NULL);
