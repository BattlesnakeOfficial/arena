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

use crate::{
    components::page_factory::PageFactory,
    errors::ServerResult,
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
        login::{LoginCompletion, complete_login_after_rotation},
    },
    state::AppState,
};
use axum::{
    Form,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use color_eyre::eyre::{Context as _, eyre};
use maud::html;
use uuid::Uuid;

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
                        aria-describedby="signup-age-note"
                        style="min-height: 44px; font-size: 16px;" { "Create account" }
                    div class="field" {
                        p id="signup-age-note" class="help" {
                            "By creating an account, you confirm you're 13 or older and agree to the "
                            a href="/terms" style="text-decoration: underline;" { "Terms" }
                            "."
                        }
                    }
                }
                p class="help" { "Already have an account? " a href="/login" { "Sign in" } }
            }
            script data-passkeys-module="/assets/passkeys.mjs" src=(crate::arena_assets::asset_url("passkeys.js")) defer {}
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
    let ccr = state
        .webauthn
        .start_signup(
            &state.db,
            session.session_id,
            user_handle,
            &username,
            &username,
            serde_json::json!({"username":username,"email":email}),
        )
        .await
        .map_err(passkey::internal)?;
    Ok(([("cache-control", "no-store")], axum::Json(ccr)).into_response())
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

    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("extracted").await;
    let (proof, context) = match passkey::registration(
        &state.db,
        session_id,
        None,
        &form.credential,
        FAILED_MESSAGE,
        EXPIRED_MESSAGE,
        |answer| state.webauthn.finish_signup(&state.db, session_id, answer),
    )
    .await?
    {
        Ok(pair) => pair,
        Err(message) => return refuse(&state, session_id, message).await,
    };
    let (Some(username), Some(email)) = (context["username"].as_str(), context["email"].as_str())
    else {
        return refuse(&state, session_id, EXPIRED_MESSAGE).await;
    };
    if username != form.username.trim() || email != form.email.trim() {
        return refuse(&state, session_id, EXPIRED_MESSAGE).await;
    }
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin signup tx")?;
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (user_id, username) VALUES ($1, $2) RETURNING user_id",
        proof.handle(),
        username,
    )
    .fetch_one(&mut *tx)
    .await;
    let user_id = match user_id {
        Ok(id) => id,
        Err(e) => {
            tx.rollback().await?;
            let err = color_eyre::Report::from(e);
            if crate::tournament_match::is_unique_violation(&err, "users_username_lower_unique") {
                return refuse(&state, session_id, USERNAME_TAKEN_MESSAGE).await;
            }
            return Err(err.into());
        }
    };
    if let Err(e) = proof.insert(&mut tx, passkey::DEFAULT_PASSKEY_NAME).await {
        tx.rollback().await?;
        if matches!(e, cja_passkey::Error::DuplicateCredential) {
            return refuse(&state, session_id, PASSKEY_TAKEN_MESSAGE).await;
        }
        return Err(passkey::internal(e).into());
    }
    notification_email::request_confirmation(&mut tx, user_id, email).await?;
    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("verified").await;
    let Some(fresh) = crate::models::session::rotate_session_in_tx(
        &mut tx,
        session_id,
        user_id,
        crate::models::session::RotationSource::Passkey {
            expected_user_id: None,
        },
    )
    .await?
    else {
        tx.rollback().await?;
        return Ok(Redirect::to("/signup").into_response());
    };
    tx.commit().await.wrap_err("Failed to commit signup tx")?;

    let user = get_user_by_id(&state.db, user_id)
        .await?
        .ok_or_else(|| eyre!("user {user_id} missing right after signup"))?;
    state.discord.notify_user_signup(&user.username);

    complete_login_after_rotation(
        &state,
        cookie_jar,
        fresh,
        LoginCompletion {
            user,
            method: "passkey",
            is_cli_auth: false,
            is_new_user: true,
            flash: format!(
                "Welcome to Battlesnake! We sent a verification link to {} — verify your email to create snakes, start games, and join ladders and tournaments.",
                email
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
        .passkey_error(message)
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
