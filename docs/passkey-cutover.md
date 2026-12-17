# Arena passkey cutover

Arena `ed352723794b4016d7dbbb94955cd2069bb5fed2` and cja-passkey
`ea26bf2d44441e0de79efd5f990b4bd25bb9240d` share a login format in both directions.
Compare Arena’s old `models/passkey.rs` and `routes/passkey_auth.rs` with the
crate’s `authentication.rs` and `challenge.rs`. Both store raw
`DiscoverableAuthentication` JSON under kind `authentication`, with a NULL
owner and the `is_cli_auth` flag. The upgrade and rollback test exercises the
same RP, UUID handle bytes, unpadded base64url ID and complete 0.5.5 key JSON.
Keep all tables and rows in place. Skip the crate schema. Existing recovery
grants default to no `grant_id` and old readers ignore the new field.

Registration prompts change from `SignupChallenge` and raw `PasskeyRegistration`
to `signup-v1` and `existing-v1`. New handlers treat old prompts as expired.
A fresh start replaces the slot. An old instance reading a new registration
prompt during mixed traffic or rollback can return HTTP 500 on that attempt.
Restart the prompt once on the serving revision. Slots expire within 300 seconds.
This does not remove accounts, credentials or sessions.

## Release

Merge outside Arena’s 9:30am–4pm ET no-deploy window. Normal main CI
auto-deploys. Leave service configuration and the COOKIE_KEY reference unchanged.

Verify the Cloud Run revision is ready and latest receives 100% of traffic.
Check that GET `/assets/passkeys.mjs` returns 200 with a JavaScript MIME type.
Render login, signup, security and restricted recovery. When a synthetic account
with a pre-cutover passkey is available, sign in and check the same account ID.

## Rollback

Revert the merge with git revert on main and let normal CI auto-deploy the
revert. In-flight registrations may need one restart during the five-minute
window. Existing keys continue to work without reenrollment.
