-- DEV-2852: Battlesnake-native signup (rollback).
DROP INDEX signup_attempts_email_idx;
DROP INDEX signup_attempts_ip_hash_idx;
DROP TABLE signup_attempts;
ALTER TABLE sessions DROP COLUMN pending_github_signup;
