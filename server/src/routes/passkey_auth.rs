//! Passkey sign-in (DEV-2851): the public discoverable-credential login
//! ceremony. Options hands the browser a challenge; finish verifies the
//! assertion and hands off to the shared post-login tail
//! ([`super::login::complete_login_after_rotation`]), so a passkey login behaves exactly
//! like a GitHub login afterwards (rotation, CLI token page, resume).

use crate::{
    errors::ServerResult,
    flasher::Flasher,
    models::{passkey, session::clear_post_login_redirect, user::get_user_by_id},
    state::AppState,
};
use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cja_passkey::PublicKeyCredential;
use color_eyre::eyre::eyre;
use uuid::Uuid;

use super::{
    auth::CurrentSession,
    login::{LoginCompletion, complete_login_after_rotation},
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
) -> ServerResult<Response, StatusCode> {
    let session_id = current_session.session.session_id;

    // Unless this login resumes a saved page, drop any saved post-login
    // redirect so an abandoned consent can't hijack this login — exactly
    // what the GitHub initiator does.
    if !body.resume
        && let Err(e) = clear_post_login_redirect(&state.db, session_id).await
    {
        tracing::warn!(?e, "Failed to clear post-login redirect");
    }

    let rcr = state
        .webauthn
        .start_login(&state.db, session_id, body.cli)
        .await
        .map_err(passkey::internal)?;
    Ok(([("cache-control", "no-store")], axum::Json(rcr)).into_response())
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

    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("extracted").await;
    let Ok(credential) = serde_json::from_str::<PublicKeyCredential>(&form.credential) else {
        passkey::discard(&state.db, session_id, "authentication", None).await?;
        return refuse(&state, session_id, EXPIRED_MESSAGE).await;
    };
    let id = URL_SAFE_NO_PAD.encode(credential.get_credential_id());
    let handle = credential
        .get_user_unique_id()
        .map(|h| Uuid::from_slice(h).ok());
    let attempt = match state
        .webauthn
        .consume_login(&state.db, session_id, credential)
        .await
    {
        Ok(a) => a,
        Err(cja_passkey::Error::Refused) => {
            return refuse(&state, session_id, EXPIRED_MESSAGE).await;
        }
        Err(e) => return Err(passkey::internal(e).into()),
    };
    let mut tx = state.db.begin().await?;
    let auth = match attempt.verify(&mut tx).await {
        Ok(a) => a,
        Err(cja_passkey::Error::Refused) => {
            tx.rollback().await?;
            // Presentation only. Never retry the assertion against a different key.
            let owner: Option<Uuid> = sqlx::query_scalar(
                "SELECT user_id FROM passkey_credentials WHERE credential_id=$1",
            )
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
            let message = if owner.is_none() || handle.is_some_and(|h| h != owner) {
                UNKNOWN_PASSKEY_MESSAGE
            } else {
                FAILED_MESSAGE
            };
            return refuse(&state, session_id, message).await;
        }
        Err(e) => return Err(passkey::internal(e).into()),
    };
    tx.commit().await?;
    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("verified").await;
    let user = get_user_by_id(&state.db, auth.user_id)
        .await?
        .ok_or_else(|| eyre!("Missing passkey owner"))?;
    let mut tx = state.db.begin().await?;
    let Some(fresh) = crate::models::session::rotate_session_in_tx(
        &mut tx,
        session_id,
        auth.user_id,
        crate::models::session::RotationSource::Passkey {
            expected_user_id: current_session.session.user_id,
        },
    )
    .await?
    else {
        tx.rollback().await?;
        return Ok(Redirect::to("/login").into_response());
    };
    tx.commit().await?;
    complete_login_after_rotation(
        &state,
        cookie_jar,
        fresh,
        LoginCompletion {
            user,
            method: "passkey",
            is_cli_auth: auth.is_cli_auth,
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
        .passkey_error(message)
        .await?;
    Ok(Redirect::to("/login").into_response())
}
