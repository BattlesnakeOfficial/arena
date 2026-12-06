-- DEV-2853: passkey account recovery via email magic link (rollback).
ALTER TABLE notification_emails DROP CONSTRAINT notification_email_request_exclusive;
ALTER TABLE notification_emails ADD CONSTRAINT notification_email_request_exclusive
    CHECK (num_nonnulls(claim_imported_account_id, notification_email_request_id) <= 1);
ALTER TABLE notification_emails DROP CONSTRAINT notification_email_verification;
ALTER TABLE notification_emails ADD CONSTRAINT notification_email_verification
    CHECK ((text IS NULL) = (num_nonnulls(claim_imported_account_id, notification_email_request_id) = 1));
ALTER TABLE notification_emails DROP COLUMN recovery_user_id;
ALTER TABLE sessions DROP COLUMN pending_recovery;
DROP TABLE recovery_attempts;
DROP TABLE recovery_tokens;
