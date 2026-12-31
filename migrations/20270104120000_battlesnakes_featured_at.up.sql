-- DEV-3639: set while the owner features this snake on their profile. NULL means
-- not featured; ascending order is the display order. This is an ordering
-- timestamp, kept later than the owner's other picks even if the clock moves
-- back. feature_battlesnake sets it and enforces the limit of 3 per owner.
-- Readers must also check deleted_at IS NULL.
-- Alone in its file so the exclusive lock covers one catalog-only statement.
SET LOCAL lock_timeout = '5s';

ALTER TABLE battlesnakes ADD COLUMN featured_at TIMESTAMPTZ;
