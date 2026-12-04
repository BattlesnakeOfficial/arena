-- DEV-2851: passkey login methods + server-side WebAuthn challenge state.
CREATE TABLE passkey_credentials (
    passkey_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES users (user_id) ON DELETE CASCADE,
    -- base64url(webauthn credential id) — unpadded URL-safe alphabet,
    -- matching webauthn-rs Base64UrlSafeData's serialization.
    credential_id TEXT NOT NULL UNIQUE,
    -- Serialized webauthn_rs::prelude::Passkey: the COSE public key, sign
    -- counter, transports, UV/backup flags as one unit (webauthn-rs 0.5's
    -- Passkey has private fields; the unit is its sanctioned storage form).
    passkey JSONB NOT NULL,
    name TEXT NOT NULL DEFAULT 'Passkey',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ
);

CREATE INDEX passkey_credentials_user_id_idx ON passkey_credentials (user_id);

CREATE TABLE webauthn_challenges (
    session_id UUID PRIMARY KEY REFERENCES sessions (session_id) ON DELETE CASCADE,
    -- The account that started a registration ceremony (NULL for login
    -- ceremonies: the signer is identified by the asserted credential).
    -- consume_registration_challenge only matches rows whose user_id
    -- equals the current user, so a ceremony can never be finished under
    -- a different account than the one that started it. logout keeps the
    -- session row (only rotation deletes it) — this column makes the
    -- guarantee hold by construction, not by rotation.
    user_id UUID REFERENCES users (user_id) ON DELETE CASCADE,
    -- serde JSON of PasskeyRegistration (kind='registration') or
    -- DiscoverableAuthentication (kind='authentication').
    state TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('registration', 'authentication')),
    is_cli_auth BOOLEAN NOT NULL DEFAULT FALSE,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
