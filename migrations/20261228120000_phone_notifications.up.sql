SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

-- DEV-3536: phones that get push messages. A phone belongs to the OAuth grant
-- that registered it. Sends check that the grant is still live.
CREATE TABLE phones (
    phone_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    oauth_grant_id UUID NOT NULL REFERENCES oauth_grants(id) ON DELETE CASCADE,
    push_token TEXT NOT NULL UNIQUE,
    environment TEXT NOT NULL CHECK (environment IN ('sandbox', 'production')),
    -- Changes on transfer to another account, grant replacement or
    -- environment change. An ordinary refresh preserves it.
    registration_version UUID NOT NULL DEFAULT gen_random_uuid(),
    registered_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX phones_user_id_idx ON phones (user_id);
CREATE INDEX phones_oauth_grant_id_idx ON phones (oauth_grant_id);

-- Push tokens are not kept after consent ends. A trigger, not Rust code, so
-- that a grant revoked by the previous revision during a deploy counts too.
CREATE FUNCTION delete_phones_of_revoked_grant() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM phones WHERE oauth_grant_id = NEW.id;
    RETURN NULL;
END
$$;
CREATE TRIGGER delete_phones_of_revoked_grant
    AFTER UPDATE OF revoked_at ON oauth_grants
    FOR EACH ROW
    WHEN (OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL)
    EXECUTE FUNCTION delete_phones_of_revoked_grant();

-- The phone twin of notification_emails: a text snapshot and one overall
-- outcome per notification.
CREATE TABLE notification_pushes (
    notification_id UUID PRIMARY KEY REFERENCES notifications(notification_id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    collapse_id TEXT CHECK (octet_length(collapse_id) BETWEEN 1 AND 64),
    outcome TEXT CONSTRAINT notification_push_outcome_values
        CHECK (outcome IN ('sent', 'opted_out', 'transport_disabled', 'no_phone', 'expired', 'superseded', 'failed')),
    finished_at TIMESTAMPTZ,
    CONSTRAINT notification_push_outcome CHECK ((outcome IS NULL) = (finished_at IS NULL))
);

-- Recipients frozen when the notification is recorded.
-- phone_id has no foreign key on purpose: the outcome outlives the phone.
CREATE TABLE notification_push_deliveries (
    notification_id UUID NOT NULL REFERENCES notification_pushes(notification_id) ON DELETE CASCADE,
    phone_id UUID NOT NULL,
    registration_version UUID NOT NULL,
    environment TEXT NOT NULL CHECK (environment IN ('sandbox', 'production')),
    outcome TEXT CONSTRAINT notification_push_delivery_outcome_values
        CHECK (outcome IN ('no_phone', 'transport_disabled', 'opted_out', 'accepted', 'dead_token', 'rejected', 'expired', 'superseded', 'failed')),
    status INTEGER,
    reason TEXT,
    finished_at TIMESTAMPTZ,
    CHECK ((outcome IS NULL) = (finished_at IS NULL)),
    PRIMARY KEY (notification_id, phone_id)
);
CREATE INDEX notification_push_accepted_phone_idx
    ON notification_push_deliveries (phone_id, notification_id) WHERE outcome = 'accepted';

ALTER TABLE notification_preferences
    DROP CONSTRAINT notification_preferences_channel_check,
    ADD CONSTRAINT notification_preferences_channel_values
        CHECK (channel IN ('in_app', 'email', 'phone'));
