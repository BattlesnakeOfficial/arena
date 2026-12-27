SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '15s';

DELETE FROM jobs WHERE name = 'SendNotificationPhoneJob';
DELETE FROM notification_preferences WHERE channel = 'phone';

ALTER TABLE notification_preferences
    DROP CONSTRAINT notification_preferences_channel_values,
    ADD CONSTRAINT notification_preferences_channel_check
        CHECK (channel IN ('in_app', 'email'));

DROP TRIGGER delete_phones_of_revoked_grant ON oauth_grants;
DROP FUNCTION delete_phones_of_revoked_grant();

DROP TRIGGER finish_dead_lettered_phone_push ON dead_letter_jobs;
DROP FUNCTION finish_dead_lettered_phone_push();
DROP FUNCTION phone_push_outcome(text[]);

DROP TABLE notification_push_deliveries;
DROP TABLE notification_pushes;
DROP TABLE phones;
