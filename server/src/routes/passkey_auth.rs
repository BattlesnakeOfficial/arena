//! Passkey sign-in (DEV-2851): the public discoverable-credential login
//! ceremony. Options hands the browser a challenge; finish verifies the
//! assertion and hands off to the shared post-login tail
//! ([`super::login::complete_login`]), so a passkey login behaves exactly
//! like a GitHub login afterwards (rotation, CLI token page, resume).

use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use color_eyre::eyre::{Context as _, eyre};
use uuid::Uuid;
use webauthn_rs::prelude::{
    DiscoverableAuthentication, DiscoverableKey, PublicKeyCredential, RequestChallengeResponse,
};

use crate::{
    errors::ServerResult,
    flasher::Flasher,
    models::{passkey, session::clear_post_login_redirect, user::get_user_by_id},
    state::AppState,
};

use super::{
    auth::CurrentSession,
    login::{LoginCompletion, complete_login},
};

const EXPIRED_MESSAGE: &str = "Your sign-in request expired — try again.";
const UNKNOWN_PASSKEY_MESSAGE: &str = "That passkey isn't registered on Battlesnake.";
const FAILED_MESSAGE: &str = "That passkey didn't work — try again.";

#[derive(Debug, Default, serde::Deserialize)]
pub struct PasskeyOptionsRequest {
    /// Keep the saved post-login redirect.
    #[serde(default)]
    pub resume: bool,
    /// CLI handoff: finish mints an API token.
    #[serde(default)]
    pub cli: bool,
}

/// POST /auth/passkey/options — discoverable login challenge. Response body
/// is webauthn-rs's `RequestChallengeResponse` JSON (`publicKey` object,
/// `allowCredentials: []`, `mediation: "conditional"`, which the login page
/// ignores: it runs a modal ceremony from the button).
pub async fn options(
    State(state): State<AppState>,
    current_session: CurrentSession,
    axum::Json(body): axum::Json<PasskeyOptionsRequest>,
) -> ServerResult<axum::Json<RequestChallengeResponse>, StatusCode> {
    let session_id = current_session.session.session_id;

    // Unless this login resumes a saved page, drop any saved post-login
    // redirect so an abandoned consent can't hijack this login — exactly
    // what the GitHub initiator does.
    if !body.resume
        && let Err(e) = clear_post_login_redirect(&state.db, session_id).await
    {
        tracing::warn!(?e, "Failed to clear post-login redirect");
    }

    let (rcr, auth_state) = state
        .webauthn
        .start_discoverable_authentication()
        .wrap_err("Failed to start passkey authentication")?;
    let state_json =
        serde_json::to_string(&auth_state).wrap_err("Failed to serialize passkey login state")?;
    passkey::store_authentication_challenge(&state.db, session_id, &state_json, body.cli).await?;

    Ok(axum::Json(rcr))
}

#[derive(Debug, serde::Deserialize)]
pub struct PasskeyFinishForm {
    /// JSON-encoded PublicKeyCredential (the page's JS builds it).
    pub credential: String,
}

/// POST /auth/passkey/finish — form POST; navigates exactly like the GitHub
/// callback (303 to "/" or the saved post-login path; CLI logins render the
/// token page). Failure: error flash on the unrotated session + 303 to
/// /login.
pub async fn finish(
    State(state): State<AppState>,
    current_session: CurrentSession,
    cookie_jar: cja::server::cookies::CookieJar<AppState>,
    Form(form): Form<PasskeyFinishForm>,
) -> ServerResult<Response, StatusCode> {
    let session_id = current_session.session.session_id;

    // Consume BEFORE verifying: single use, fail closed. A bogus finish
    // burns the in-flight ceremony; the user just retries.
    let Some(challenge) = passkey::consume_authentication_challenge(&state.db, session_id).await?
    else {
        tracing::warn!(%session_id, "Passkey finish with no pending challenge");
        return refuse(&state, session_id, EXPIRED_MESSAGE).await;
    };

    let credential = match serde_json::from_str::<PublicKeyCredential>(&form.credential) {
        Ok(credential) => credential,
        Err(e) => {
            tracing::warn!(error = %e, "Unparseable passkey assertion");
            return refuse(&state, session_id, EXPIRED_MESSAGE).await;
        }
    };

    // Identify the signer by the asserted credential id.
    let credential_id = URL_SAFE_NO_PAD.encode(credential.get_credential_id());
    let Some(row) = passkey::find_by_credential_id(&state.db, &credential_id).await? else {
        tracing::warn!(%credential_id, "Passkey finish with an unregistered credential");
        return refuse(&state, session_id, UNKNOWN_PASSKEY_MESSAGE).await;
    };
    // Registration stores user_unique_id = users.user_id; an assertion that
    // names a different user handle is refused.
    if let Some(handle) = credential.get_user_unique_id()
        && Uuid::from_slice(handle).ok() != Some(row.user_id)
    {
        tracing::warn!(passkey_id = %row.passkey_id, "Passkey user handle mismatch");
        return refuse(&state, session_id, UNKNOWN_PASSKEY_MESSAGE).await;
    }

    // Corrupt stored state is a 500, not a login refusal.
    let discoverable_state: DiscoverableAuthentication =
        serde_json::from_str(&challenge.state).wrap_err("Failed to decode passkey login state")?;
    let mut stored = row.passkey()?;
    let result = match state.webauthn.finish_discoverable_authentication(
        &credential,
        discoverable_state,
        &[DiscoverableKey::from(stored.clone())],
    ) {
        Ok(result) => result,
        Err(e) => {
            tracing::warn!(error = %e, passkey_id = %row.passkey_id, "Passkey assertion refused");
            return refuse(&state, session_id, FAILED_MESSAGE).await;
        }
    };

    stored.update_credential(&result);
    let stored_json = serde_json::to_value(&stored).wrap_err("Failed to serialize passkey")?;
    // Revocation wins the race: a concurrent revoke that deleted this
    // credential between the lookup above and this update leaves the
    // UPDATE affecting zero rows — refuse the login instead of rotating
    // the session (or minting a CLI token) on a revoked credential.
    if !passkey::record_use(&state.db, row.user_id, row.passkey_id, &stored_json).await? {
        tracing::warn!(passkey_id = %row.passkey_id, "Passkey revoked mid-ceremony");
        return refuse(&state, session_id, UNKNOWN_PASSKEY_MESSAGE).await;
    }

    let user = get_user_by_id(&state.db, row.user_id)
        .await?
        .ok_or_else(|| eyre!("Passkey {} has no user", row.passkey_id))?;

    complete_login(
        &state,
        cookie_jar,
        session_id,
        LoginCompletion {
            user,
            method: "passkey",
            is_cli_auth: challenge.is_cli_auth,
            is_new_user: false,
            flash: "Successfully logged in with a passkey!".to_string(),
        },
    )
    .await
}

/// A refused login: error flash on the (unrotated) session, back to /login.
async fn refuse(
    state: &AppState,
    session_id: Uuid,
    message: &str,
) -> ServerResult<Response, StatusCode> {
    Flasher::new(session_id, state.db.clone())
        .error(message)
        .await?;
    Ok(Redirect::to("/login").into_response())
}
