//! Battlesnake-native signup (DEV-2852): a visitor picks a username and
//! email, creates a passkey, and gets a logged-in account in one atomic
//! step — no GitHub required.
//!
//! The user row is created at ceremony FINISH, atomically with the passkey
//! and the verification request — not at challenge start — so the account
//! either exists whole (passkey = login method #1) or not at all. The
//! WebAuthn user handle is a `Uuid::new_v4()` generated at start and
//! inserted as `users.user_id` at finish, exactly what
//! `passkey_auth.rs::finish` checks at login. Signup challenges ride the
//! existing single `webauthn_challenges` slot (`kind='registration'`,
//! `user_id NULL` — the NULL/non-NULL split keeps the two consume paths
//! disjoint). The account exists immediately but is gated (no snakes, no
//! ladders — web or API) until the email is verified through the existing
//! `notification_email_requests` token flow.

use axum::{
    Form,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use color_eyre::eyre::{Context as _, eyre};
use maud::html;
use uuid::Uuid;
use webauthn_rs::prelude::RegisterPublicKeyCredential;
use webauthn_rs_proto::ResidentKeyRequirement;

use crate::{
    components::page_factory::PageFactory,
    errors::{ServerError, ServerResult},
    flasher::Flasher,
    models::{
        notification_email, passkey,
        rate_limit::{self, MAX_SIGNUPS_PER_EMAIL_PER_DAY, MAX_SIGNUPS_PER_IP_PER_HOUR},
        session::clear_post_login_redirect,
        user::get_user_by_id,
        username::{username_available, validate_username},
    },
    routes::{
        auth::{CurrentSession, OptionalUser},
        login::{LoginCompletion, complete_login},
    },
    state::AppState,
};

const EXPIRED_MESSAGE: &str = "Your signup request expired — try again.";
const FAILED_MESSAGE: &str = "Creating your passkey didn't work — try again.";
const USERNAME_TAKEN_MESSAGE: &str = "That username is taken — pick another.";
const PASSKEY_TAKEN_MESSAGE: &str =
    "That passkey is already registered on Battlesnake — sign in with it instead.";

/// GET /signup — the native account form (passkey-first). Signed-in
/// visitors are bounced home.
pub async fn signup_page(
    OptionalUser(user): OptionalUser,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    let page = page_factory.create_page(
        "Create an account".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "Create an account" }
                div class="sub" { "Pick a username, add your email, and create a passkey." }
            }
            section class="section" style="max-width: 480px;" {
                form id="passkey-signup-form" class="form-stack" method="post" action="/signup/passkey/finish" {
                    input type="hidden" name="credential" value="";
                    div class="field" {
                        label for="signup-username" { "Username" }
                        input type="text" id="signup-username" name="username"
                            autocomplete="username" maxlength="39"
                            style="min-height: 44px; font-size: 16px;";
                        p class="help" { "Letters, numbers, and hyphens. At most 39 characters." }
                    }
                    div class="field" {
                        label for="signup-email" { "Email" }
                        input type="email" id="signup-email" name="email" autocomplete="email"
                            style="min-height: 44px; font-size: 16px;";
                        p class="help" { "We'll send a verification link — verifying lets you create snakes, start games, and join ladders and tournaments." }
                    }
                    p id="passkey-error" class="help" role="alert" {}
                    button type="button" id="passkey-signup-btn" class="btn solid"
                        style="min-height: 44px; font-size: 16px;" { "Create account" }
                }
                p class="help" { "Already have an account? " a href="/login" { "Sign in" } }
            }
            script src=(crate::arena_assets::asset_url("passkeys.js")) defer {}
        }),
    );
    Ok(page.into_response())
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct SignupStartRequest {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub email: String,
}

/// The second-to-last non-blank XFF entry is the LB-appended real client
/// IP when arena's Cloud Run ingress is INGRESS_TRAFFIC_INTERNAL_LOAD_BALANCER
/// (infrastructure gcp/terraform/arena.tf, DEV-2910), closing the *.run.app
/// path. The Cloud Run frontend appends the last entry. If ingress is ever
/// widened again, XFF is attacker-controlled and the by-IP cap is bypassable;
/// the Postgres global cap is the backstop. A single entry is returned as-is
/// for direct-exposure tests/dev; absent or all-blank headers return None.
pub(crate) fn client_ip(headers: &HeaderMap) -> Option<String> {
    let header = headers.get("x-forwarded-for")?.to_str().ok()?.trim();
    if header.is_empty() {
        return None;
    }
    let entries: Vec<&str> = header
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    match entries.len() {
        0 => None,
        1 => Some(entries[0].to_string()),
        n => Some(entries[n - 2].to_string()),
    }
}

/// POST /signup/passkey/start — anonymous JSON endpoint: validate the
/// username/email, rate-limit, and mint a registration challenge bound to
/// a fresh `user_handle`. Friendly rejections are `Ok((status, Json(..)))`
/// (never `ServerError` — its `into_response` logs every non-404 at ERROR,
/// and a public endpoint must not let anyone write ERROR log lines at
/// will).
pub async fn passkey_start(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    headers: HeaderMap,
    axum::Json(body): axum::Json<SignupStartRequest>,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok((
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({"error": "You're already signed in."})),
        )
            .into_response());
    }

    let username = match validate_username(&body.username) {
        Ok(username) => username,
        Err(message) => {
            return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, message));
        }
    };
    if !username_available(&state.db, &username).await? {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "That username is taken.",
        ));
    }

    if body
        .email
        .bytes()
        .any(|byte| byte == b'\r' || byte == b'\n')
    {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Enter a valid email address.",
        ));
    }
    let email = body.email.trim();
    if email.is_empty() || !notification_email::valid_mailbox(email) {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Enter a valid email address.",
        ));
    }

    // Record-before-check, rejected attempts still count (same pattern as
    // the other attempt tables). The by-IP cap trusts the LB with
    // INGRESS_TRAFFIC_INTERNAL_LOAD_BALANCER (infrastructure
    // gcp/terraform/arena.tf, DEV-2910); the global cap is the backstop
    // if widened ingress ever makes XFF attacker-controlled again.
    let counts = rate_limit::record_and_count_signup_attempts(
        &state.db,
        client_ip(&headers).as_deref(),
        email,
    )
    .await?;
    let limit = state.config.signup_global_max_per_hour;
    if counts.global > limit {
        tracing::warn!(
            event_type = "signup_global_cap",
            count = counts.global,
            limit,
            "Signup start refused by global cap"
        );
        match rate_limit::claim_global_cap_alert(&state.db, "signup").await {
            Ok(true) => state.discord.notify_global_cap_tripped("signup", limit),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "Failed to claim signup global-cap alert"),
        }
        return Ok(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Signups are temporarily paused — please try again later.",
        ));
    }
    if counts.by_ip > MAX_SIGNUPS_PER_IP_PER_HOUR || counts.by_email > MAX_SIGNUPS_PER_EMAIL_PER_DAY
    {
        return Ok(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many signups from this address or email — try again later.",
        ));
    }

    // Same hijack guard as the login options routes: an abandoned consent
    // can't hijack this signup's login.
    if let Err(e) = clear_post_login_redirect(&state.db, session.session_id).await {
        tracing::warn!(?e, "Failed to clear post-login redirect");
    }

    let user_handle = Uuid::new_v4();
    let (mut ccr, reg_state) = state
        .webauthn
        .start_passkey_registration(user_handle, &username, &username, None)
        .wrap_err("Failed to start passkey registration")?;
    // Ask for a discoverable credential (same as `security::register_start`):
    // without `resident_key: "preferred"` an authenticator may create a
    // non-discoverable credential that `/login`'s discoverable-only flow
    // can't use.
    if let Some(selection) = ccr.public_key.authenticator_selection.as_mut() {
        selection.resident_key = Some(ResidentKeyRequirement::Preferred);
    }

    passkey::store_signup_challenge(
        &state.db,
        session.session_id,
        &passkey::SignupChallenge {
            user_handle,
            username,
            email: email.to_string(),
            registration: reg_state,
        },
    )
    .await?;

    Ok(axum::Json(ccr).into_response())
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(serde_json::json!({"error": message}))).into_response()
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct SignupFinishForm {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub email: String,
    pub credential: String,
}

/// POST /signup/passkey/finish — form POST. The user row, passkey, and
/// verification request commit atomically: any failure (username race,
/// passkey duplicate, anything else) aborts the whole transaction, leaving
/// zero rows. Finish-time failures never refill the form — no
/// query-string prefill, because the email would land in request logs.
pub async fn passkey_finish(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    cookie_jar: cja::server::cookies::CookieJar<AppState>,
    Form(form): Form<SignupFinishForm>,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    let session_id = session.session_id;

    // Consume BEFORE verifying: single use, fail closed. A stale finish
    // burns the ceremony; the user just retries.
    let Some(envelope) = passkey::consume_signup_challenge(&state.db, session_id).await? else {
        return refuse(&state, session_id, EXPIRED_MESSAGE).await;
    };

    // The form's username/email must match the envelope exactly: the
    // client froze them (read-only) between start and submit, so a
    // mismatch means tampering with an expired hand-off.
    if form.username.trim() != envelope.username || form.email.trim() != envelope.email {
        return refuse(&state, session_id, EXPIRED_MESSAGE).await;
    }

    let credential = match serde_json::from_str::<RegisterPublicKeyCredential>(&form.credential) {
        Ok(credential) => credential,
        Err(e) => {
            tracing::warn!(error = %e, "Unparseable passkey signup attestation");
            return refuse(&state, session_id, FAILED_MESSAGE).await;
        }
    };
    let pk = match state
        .webauthn
        .finish_passkey_registration(&credential, &envelope.registration)
    {
        Ok(pk) => pk,
        Err(e) => {
            tracing::warn!(error = %e, "Passkey signup registration refused");
            return refuse(&state, session_id, FAILED_MESSAGE).await;
        }
    };

    // One transaction: user + passkey + verification request, or nothing.
    let credential_id = URL_SAFE_NO_PAD.encode(pk.cred_id().as_ref());
    let pk_json = serde_json::to_value(&pk).wrap_err("Failed to serialize passkey")?;
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin signup tx")?;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (user_id, username) VALUES ($1, $2) RETURNING user_id",
        envelope.user_handle,
        envelope.username,
    )
    .fetch_one(&mut *tx)
    .await;
    let inserted = match user_id {
        Ok(user_id) => passkey::insert_credential_tx(
            &mut tx,
            user_id,
            &credential_id,
            &pk_json,
            passkey::DEFAULT_PASSKEY_NAME,
        )
        .await
        .map(|()| user_id),
        Err(err) => Err(cja::color_eyre::eyre::Report::from(err)),
    };
    let requested = match inserted {
        Ok(user_id) => {
            // A fresh user can't hit RateLimited (or MatchesConfirmed /
            // AlreadyPending); any error aborts the whole signup.
            notification_email::request_confirmation(&mut tx, user_id, &envelope.email)
                .await
                .map(|_| user_id)
        }
        Err(err) => Err(err),
    };
    let user_id = match requested {
        Ok(user_id) => user_id,
        Err(err) => {
            // Classify the aborting violation; the rolled-back tx left
            // zero rows either way.
            if crate::tournament_match::is_unique_violation(&err, "users_username_lower_unique") {
                return refuse(&state, session_id, USERNAME_TAKEN_MESSAGE).await;
            }
            if crate::tournament_match::is_unique_violation(
                &err,
                "passkey_credentials_credential_id_key",
            ) {
                return refuse(&state, session_id, PASSKEY_TAKEN_MESSAGE).await;
            }
            return Err(ServerError(err, StatusCode::INTERNAL_SERVER_ERROR));
        }
    };
    tx.commit().await.wrap_err("Failed to commit signup tx")?;

    let user = get_user_by_id(&state.db, user_id)
        .await?
        .ok_or_else(|| eyre!("user {user_id} missing right after signup"))?;
    state.discord.notify_user_signup(&user.username);

    complete_login(
        &state,
        cookie_jar,
        session_id,
        LoginCompletion {
            user,
            method: "passkey",
            is_cli_auth: false,
            is_new_user: true,
            flash: format!(
                "Welcome to Battlesnake! We sent a verification link to {} — verify your email to create snakes, start games, and join ladders and tournaments.",
                envelope.email
            ),
        },
    )
    .await
}

/// A refused signup: error flash on the (unrotated) session, back to
/// /signup — same shape as `passkey_auth::refuse`.
async fn refuse(
    state: &AppState,
    session_id: Uuid,
    message: &str,
) -> ServerResult<Response, StatusCode> {
    Flasher::new(session_id, state.db.clone())
        .error(message)
        .await?;
    Ok(Redirect::to("/signup").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;

    #[test]
    fn client_ip_parses_xff_entries() {
        let mut headers = HeaderMap::new();
        assert_eq!(client_ip(&headers), None);

        headers.insert(
            "x-forwarded-for",
            header::HeaderValue::from_static("203.0.113.10"),
        );
        assert_eq!(client_ip(&headers).as_deref(), Some("203.0.113.10"));

        headers.insert("x-forwarded-for", header::HeaderValue::from_static("a, b"));
        assert_eq!(client_ip(&headers).as_deref(), Some("a"));

        headers.insert(
            "x-forwarded-for",
            header::HeaderValue::from_static("a, b, c"),
        );
        assert_eq!(client_ip(&headers).as_deref(), Some("b"));

        headers.insert("x-forwarded-for", header::HeaderValue::from_static("   "));
        assert_eq!(client_ip(&headers), None);

        // Blank entries are skipped, not counted.
        headers.insert(
            "x-forwarded-for",
            header::HeaderValue::from_static("  , 203.0.113.10 , 10.0.0.1"),
        );
        assert_eq!(client_ip(&headers).as_deref(), Some("203.0.113.10"));

        // Only blank entries → no client IP at all.
        headers.insert("x-forwarded-for", header::HeaderValue::from_static(","));
        assert_eq!(client_ip(&headers), None);

        // A trailing blank is dropped before indexing, so the sole real
        // entry is chosen (second-to-last of the filtered list).
        headers.insert("x-forwarded-for", header::HeaderValue::from_static("a,"));
        assert_eq!(client_ip(&headers).as_deref(), Some("a"));

        // A blank in the middle never becomes the pick.
        headers.insert(
            "x-forwarded-for",
            header::HeaderValue::from_static("a, , b"),
        );
        assert_eq!(client_ip(&headers).as_deref(), Some("a"));
    }
}
