//! Passkey account recovery (DEV-2853): the "Lost your passkey?" flow.
//!
//! Enter a username or email → every recovery-eligible account that matches
//! (verified email AND at least one passkey) gets a single-use magic link
//! → the link opens a RESTRICTED recovery session whose only allowed
//! action is enrolling a new passkey → finishing rotates into a normal
//! signed-in session. Existing passkeys are kept; the user revokes them
//! later from the Security page.
//!
//! Handler rules for this file (probe traffic is routine here):
//! (a) `Ok(None)`/empty lookups render a uniform page, `Err` propagates to
//! a 500 — collapsing them would mask DB outages as "invalid link";
//! (b) uniform pages are ordinary 200 responses, never `ServerError` (its
//! `into_response` logs every non-404 at ERROR, and scanner probes must
//! not be able to manufacture ERROR lines);
//! (c) never put the raw token, the full link URL, or the typed identifier
//! in any `tracing` event — the URI already lands in Eyes telemetry, and
//! the identifier leaks account-existence into logs.

use crate::{
    components::page_factory::PageFactory,
    email::messages,
    errors::ServerResult,
    flasher::Flasher,
    models::{passkey, rate_limit, recovery, user::get_user_by_id},
    notifications::{self, EmailRecipient, NewEmail, NewNotification, NotificationKind},
    routes::{
        auth::{CurrentSession, OptionalUser},
        login::{LoginCompletion, complete_login_after_rotation},
        signup::client_ip,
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

const ADD_FAILED_MESSAGE: &str = "Adding that passkey didn't work. Try again.";
const PASSKEY_TAKEN_MESSAGE: &str =
    "That passkey is already registered on Battlesnake — sign in with it instead.";

#[derive(Debug, Default, serde::Deserialize)]
pub struct RecoveryRequestForm {
    #[serde(default)]
    pub identifier: String,
}

/// A plain 200 page with one message and one link — the shape the uniform
/// recovery pages use (never a flash, never a ServerError).
fn message_page(
    page_factory: PageFactory,
    title: &str,
    copy: &'static str,
    back: (&'static str, &'static str),
) -> Response {
    page_factory
        .create_page(
            title.to_string(),
            Box::new(html! {
                div class="page-head" {
                    h1 { (title) }
                }
                section class="section" style="max-width: 480px;" {
                    p { (copy) }
                    a href=(back.0) class="btn" style="min-height: 44px; font-size: 16px" {
                        (back.1)
                    }
                }
            }),
        )
        .into_response()
}

/// The enumeration-safe notice for identifier-dependent /recover outcomes —
/// known account, unknown identifier, no verified email, no passkey, and
/// per-IP rate-limited alike (byte-identical by construction).
fn check_your_email_page(page_factory: PageFactory) -> Response {
    message_page(
        page_factory,
        "Check your email",
        "If an account matches that username or email and has a verified email, we sent a link to it. The link works once and expires in 15 minutes.",
        ("/login", "Back to sign in"),
    )
}

/// The uniform failure page for every unredeemable link (unknown, expired,
/// used, retired-sibling, no-longer-eligible).
fn invalid_link_page(page_factory: PageFactory) -> Response {
    message_page(
        page_factory,
        "That link didn't work",
        "The recovery link is invalid, expired, or already used. You can request a fresh one.",
        ("/recover", "Request a new link"),
    )
}

/// GET /recover — the "Lost your passkey?" form. Signed-in visitors bounce
/// home.
pub async fn recovery_page(
    OptionalUser(user): OptionalUser,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    let page = page_factory.create_page(
        "Recover your account".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "Recover your account" }
                div class="sub" { "Lost your passkey? We'll email you a link to add a new one." }
            }
            section class="section" style="max-width: 480px;" {
                form class="form-stack" method="post" action="/recover" {
                    div class="field" {
                        label for="recovery-identifier" { "Username or email" }
                        input type="text" id="recovery-identifier" name="identifier"
                            maxlength="254" style="min-height: 44px; font-size: 16px;";
                    }
                    button type="submit" class="btn solid"
                        style="min-height: 44px; font-size: 16px;" { "Send recovery link" }
                }
                p class="help" {
                    "GitHub-only accounts recover by signing in with GitHub."
                }
                p class="help" { "Have your passkey? " a href="/login" { "Sign in" } }
            }
        }),
    );
    Ok(page.into_response())
}

/// POST /recover — request the magic link(s). Enumeration-safe: one uniform
/// response page for identifier-dependent outcomes. A global cap returns
/// 429 regardless of identifier. Charging: ONE `request` row per
/// validated POST counts against the global and per-IP caps; per account,
/// only emails actually enqueued are controlled — by the resend-spacing rule, checked
/// and written in the same transaction as the enqueue — so a refused
/// request can never burn a victim's budget (the lockout bug).
pub async fn request_recovery_link(
    State(state): State<AppState>,
    CurrentSession { user, .. }: CurrentSession,
    headers: HeaderMap,
    page_factory: PageFactory,
    Form(form): Form<RecoveryRequestForm>,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    if form
        .identifier
        .bytes()
        .any(|byte| byte == b'\r' || byte == b'\n')
    {
        return Ok(recovery_form_error(
            page_factory,
            "Enter a valid username or email address.",
        ));
    }
    let identifier = form.identifier.trim();
    if identifier.is_empty() || identifier.len() > 254 {
        return Ok(recovery_form_error(
            page_factory,
            "Enter a valid username or email address.",
        ));
    }

    // Global then per-IP: one 'request' row per validated POST, counted before
    // any target resolution. Record-before-check keeps the cap race-safe;
    // an over-cap request writes NO per-account state and enqueues
    // nothing (the lockout fix: there is no per-account request budget to
    // burn — per-account control is the spacing rule below).
    let counts =
        recovery::record_and_count_requests(&state.db, client_ip(&headers).as_deref()).await?;

    let limit = state.config.signup_global_max_per_hour;
    if counts.global > limit {
        tracing::warn!(
            event_type = "recovery_global_cap",
            count = counts.global,
            limit,
            "Recovery request refused by global cap"
        );
        match rate_limit::claim_global_cap_alert(&state.db, "recovery").await {
            Ok(true) => state.discord.notify_global_cap_tripped("recovery", limit),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "Failed to claim recovery global-cap alert"),
        }
        return Ok(recovery_throttled_page(page_factory));
    }

    if counts.by_ip > recovery::MAX_RECOVERY_PER_IP_PER_HOUR {
        // Counts and outcomes only — never the typed identifier.
        tracing::warn!(
            event_type = "recovery_rate_limited",
            by_ip = counts.by_ip,
            "Recovery request refused by per-IP rate limit"
        );
        return Ok(check_your_email_page(page_factory));
    }

    // Every eligible account matching the identifier. Empty covers an
    // unknown identifier, no verified email, and no passkey alike.
    let targets = recovery::find_recovery_targets(&state.db, identifier).await?;

    // ONE transaction: per account (under its users-row lock), the spacing
    // check, the 'sent' row, and the enqueue commit together — a rollback
    // charges nothing, and two concurrent requests for the same account
    // serialize on the lock so at most one email lands per spacing window.
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin recovery request tx")?;
    let mut receipts = Vec::new();
    let mut skipped_spacing = 0_usize;
    for target in &targets {
        let locked = sqlx::query_scalar!(
            "SELECT user_id FROM users WHERE user_id = $1 FOR UPDATE",
            target.user_id,
        )
        .fetch_optional(&mut *tx)
        .await?;
        if locked.is_none() {
            // The account vanished between resolution and the lock —
            // nothing to enqueue (refused requests write nothing).
            continue;
        }
        if recovery::sent_recently(&mut tx, target.user_id).await? {
            // A link sent within the spacing window is still in the
            // owner's inbox (spacing is bounded by the token TTL), so the
            // refusal writes nothing against the account and the other
            // targets still send.
            skipped_spacing += 1;
            continue;
        }
        recovery::record_sent(&mut tx, target.user_id).await?;
        let receipt = notifications::record_in_tx(
            &mut tx,
            NewNotification {
                user_id: target.user_id,
                kind: NotificationKind::PasskeyRecovery,
                title: "Passkey recovery link".into(),
                body: "A passkey recovery link was requested for your account.".into(),
                link: None,
                email: Some(NewEmail {
                    subject: None,
                    text: None,
                    html_body: None,
                    recipient: EmailRecipient::Override(target.verified_email.clone()),
                    claim_imported_account_id: None,
                    notification_email_request_id: None,
                    recovery_user_id: Some(target.user_id),
                }),
            },
        )
        .await?;
        receipts.push(receipt);
    }
    tx.commit()
        .await
        .wrap_err("Failed to commit recovery request tx")?;
    for receipt in &receipts {
        receipt.log_enqueued();
    }
    // Counts and outcomes only — never the typed identifier.
    tracing::info!(
        event_type = "recovery_link_requested",
        resolved = targets.len(),
        enqueued = receipts.len(),
        skipped_spacing,
        "Recovery link request accepted"
    );

    Ok(check_your_email_page(page_factory))
}

/// The global refusal depends on no identifier, so it can return a real
/// 429 without revealing account existence or claiming an email was sent.
fn recovery_throttled_page(page_factory: PageFactory) -> Response {
    let mut response = recovery_form_error(
        page_factory,
        "Too many recovery requests right now — try again later.",
    );
    *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    response
}

/// The re-rendered form for input validation failures — an inline error
/// (never a flash, so the typed value isn't echoed back or parked on the
/// session).
fn recovery_form_error(page_factory: PageFactory, copy: &'static str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        page_factory.create_page(
            "Recover your account".to_string(),
            Box::new(html! {
                div class="page-head" {
                    h1 { "Recover your account" }
                    div class="sub" { "Lost your passkey? We'll email you a link to add a new one." }
                }
                section class="section" style="max-width: 480px;" {
                    p class="alert alert-error" { (copy) }
                    form class="form-stack" method="post" action="/recover" {
                        div class="field" {
                            label for="recovery-identifier" { "Username or email" }
                            input type="text" id="recovery-identifier" name="identifier"
                                maxlength="254" style="min-height: 44px; font-size: 16px;";
                        }
                        button type="submit" class="btn solid"
                            style="min-height: 44px; font-size: 16px;" { "Send recovery link" }
                    }
                    p class="help" {
                        "GitHub-only accounts recover by signing in with GitHub."
                    }
                    p class="help" { "Have your passkey? " a href="/login" { "Sign in" } }
                }
            }),
        ),
    )
        .into_response()
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct RecoveryTokenQuery {
    #[serde(default)]
    pub token: String,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct RecoveryTokenForm {
    #[serde(default)]
    pub token: String,
}

/// GET /recover/verify?token=… — the confirmation page; consumes nothing
/// (mail scanner prefetch safety, same as /claim/email/verify).
pub async fn recovery_verify_page(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    page_factory: PageFactory,
    axum::extract::Query(query): axum::extract::Query<RecoveryTokenQuery>,
) -> ServerResult<Response, StatusCode> {
    if user.is_none()
        && recovery::pending_recovery(&state.db, session.session_id)
            .await?
            .is_some()
    {
        return Ok(Redirect::to("/recover/passkey").into_response());
    }
    let page = page_factory.create_page(
        "Set a new passkey".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "Set a new passkey" }
            }
            section class="section" style="max-width: 480px;" {
                p {
                    "This link lets you add a new passkey to your Battlesnake account. "
                    "Your existing passkeys keep working — you can remove any of them later "
                    "from Security settings."
                }
                form class="form-stack" method="post" action="/recover/verify" {
                    input type="hidden" name="token" value=(&query.token);
                    button type="submit" class="btn solid"
                        style="min-height: 44px; font-size: 16px;" { "Continue" }
                }
            }
        }),
    );
    Ok(page.into_response())
}

/// POST /recover/verify — redeem the token, enter the restricted session.
pub async fn start_recovery(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    page_factory: PageFactory,
    Form(form): Form<RecoveryTokenForm>,
) -> ServerResult<Response, StatusCode> {
    // Refuse BEFORE consuming: signing out and re-clicking the link still
    // works.
    if user.is_some() {
        return Ok(message_page(
            page_factory,
            "Sign out first",
            "You're signed in on this browser. Sign out, then reopen the recovery link from your email.",
            ("/login", "Back to sign in"),
        ));
    }

    // Same input guard as `consume_token`: truncated ~7-char scanner
    // probes are the measured COMMON junk input, not a corner case.
    if form.token.len() != 64 || !form.token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(invalid_link_page(page_factory));
    }

    // One transaction, redeem-to-stash. The users row is locked FIRST —
    // through the token join, BEFORE the token is consumed — so a
    // verified-email change (notification_email::consume swap /
    // clear_unless_sole_verified_email removal) and a redemption
    // serialize on the same users-row lock both sides take: whichever
    // commits first wins, and a link minted for the old address can
    // never survive the change (the change retires outstanding tokens
    // under its lock; the redemption re-requires the anchor). Then:
    // consume (CAS), retire this account's sibling links (at most one
    // link per account from any email wave can start a session; a
    // shared-email sibling account's tokens are untouched), re-check
    // eligibility, and stash the restricted-session state — all commit
    // together, so a transient failure rolls the redemption back and the
    // link survives (the claim-link rollback rule). Only the deliberate
    // refusal branches commit the burn.
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin recovery redeem tx")?;
    let row = sqlx::query!(
        r#"SELECT u.user_id, u.username, u.notification_email,
                  EXISTS(SELECT 1 FROM passkey_credentials pc
                         WHERE pc.user_id = u.user_id) AS "has_passkey!"
           FROM recovery_tokens rt
           JOIN users u ON u.user_id = rt.user_id
           WHERE rt.token_hash = $1
             AND rt.used_at IS NULL
             AND rt.expires_at > NOW()
           FOR NO KEY UPDATE OF u"#,
        recovery::hash_secret(&form.token),
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        // Unknown, already-used, expired, or the account is gone (its
        // tokens cascade with it): nothing left to redeem — the uniform
        // failure page.
        tx.commit()
            .await
            .wrap_err("Failed to commit recovery redeem tx")?;
        return Ok(invalid_link_page(page_factory));
    };

    // The CAS under the users-row lock. It cannot fail for a row the
    // locked SELECT just validated (all retirement paths hold this lock
    // first; NOW() is fixed inside one tx), but the refusal stays honest.
    let redeemed = recovery::consume_token(&mut tx, &form.token).await?;
    let Some(user_id) = redeemed else {
        tx.commit()
            .await
            .wrap_err("Failed to commit recovery redeem tx")?;
        return Ok(invalid_link_page(page_factory));
    };
    recovery::invalidate_outstanding_tokens(&mut tx, user_id).await?;

    // Eligibility under the lock (the third enforcement point): the
    // verified-email anchor must still exist AND the account must still
    // have a passkey — an account that dropped its last passkey since
    // mint (e.g. revoked in favor of GitHub) recovers via GitHub instead,
    // and an account whose verified email was removed or replaced has no
    // recovery channel left for THIS link. Same predicate as the delivery
    // arm in SendNotificationEmailJob.
    let username = match row.notification_email.is_some() && row.has_passkey {
        // Deliberate refusal (anchor gone or no passkey left): the burn
        // stands — the token is already retired, which is correct — and
        // the page is the uniform failure page.
        false => None,
        true => Some(row.username),
    };
    let Some(username) = username else {
        tx.commit()
            .await
            .wrap_err("Failed to commit recovery redeem tx")?;
        return Ok(invalid_link_page(page_factory));
    };

    recovery::set_pending_recovery(&mut tx, session.session_id, user_id, &username).await?;
    tx.commit()
        .await
        .wrap_err("Failed to commit recovery redeem tx")?;
    Ok(Redirect::to("/recover/passkey").into_response())
}

/// GET /recover/passkey — the one allowed action of the restricted session.
pub async fn recovery_passkey_page(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    let Some(pending) = recovery::pending_recovery(&state.db, session.session_id).await? else {
        Flasher::new(session.session_id, state.db.clone())
            .error("Your recovery session expired — request a new link.")
            .await?;
        return Ok(Redirect::to("/login").into_response());
    };
    let page = page_factory.create_page(
        "Add a new passkey".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "Add a new passkey" }
                div class="sub" { "You're recovering the account " "@" (pending.username) "." }
            }
            section class="section" style="max-width: 480px;" {
                form id="passkey-add-form" class="form-stack" method="post"
                    action="/recover/passkey/finish" {
                    input type="hidden" name="credential" value="";
                    div class="field" {
                        label for="passkey-add-name" { "Name this passkey (optional)" }
                        input type="text" id="passkey-add-name" name="name" maxlength="100"
                            style="min-height: 44px; font-size: 16px;";
                    }
                    p id="passkey-error" class="help" role="alert" {}
                    button type="button" id="passkey-add-btn" class="btn solid"
                        data-start-url="/recover/passkey/start"
                        style="min-height: 44px; font-size: 16px;" { "Add a new passkey" }
                }
                form method="post" action="/recover/cancel" style="margin-top: 12px;" {
                    button type="submit" class="btn"
                        style="min-height: 44px; font-size: 16px;" { "Cancel" }
                }
            }
            script data-passkeys-module="/assets/passkeys.mjs" src=(crate::arena_assets::asset_url("passkeys.js")) defer {}
        }),
    );
    Ok(page.into_response())
}

/// POST /recover/passkey/start — JSON; the registration challenge for the
/// pending-recovery user (mirrors security::register_start).
pub async fn recovery_passkey_start(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    axum::Json(_body): axum::Json<super::security::PasskeyRegisterStartRequest>,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok((
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({"error": "You're already signed in."})),
        )
            .into_response());
    }
    let Some(pending) = recovery::pending_recovery(&state.db, session.session_id).await? else {
        return Ok(recovery_start_json_error(
            "No recovery session — request a new link from /recover.",
        ));
    };
    let Some(user) = get_user_by_id(&state.db, pending.user_id).await? else {
        return Ok(recovery_start_json_error(
            "No recovery session — request a new link from /recover.",
        ));
    };

    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("starting").await;
    // One connection holds the session against grant replacement while
    // the crate stores options on another. Leave room for that second checkout.
    static START: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let retry = || recovery_start_json_error("Recovery busy — try again.");
    if state.db.options().get_max_connections() < 2 {
        return Ok(retry());
    }
    let Ok(Ok(_permit)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), START.acquire()).await
    else {
        return Ok(retry());
    };
    let mut tx = state.db.begin().await?;
    if !recovery::lock_grant(&mut tx, session.session_id, &pending, true).await? {
        return Ok(retry());
    }
    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("locked").await;
    let Ok(result) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.webauthn.start_enrollment(
            &state.db,
            session.session_id,
            user.user_id,
            cja_passkey::Enrollment::Recovery,
            &user.username,
            user.public_name(),
        ),
    )
    .await
    else {
        return Ok(retry());
    };
    tx.commit().await?;
    let ccr = result.map_err(passkey::internal)?;
    Ok(([("cache-control", "no-store")], axum::Json(ccr)).into_response())
}

fn recovery_start_json_error(message: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        axum::Json(serde_json::json!({"error": message})),
    )
        .into_response()
}

/// POST /recover/passkey/finish — verify, insert, notify, rotate into a
/// normal session (mirrors security::register_finish + complete_login_after_rotation).
pub async fn recovery_passkey_finish(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    cookie_jar: cja::server::cookies::CookieJar<AppState>,
    Form(form): Form<super::security::PasskeyRegisterFinishForm>,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    let session_id = session.session_id;

    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("extracted").await;
    let Some(pending) = recovery::pending_recovery(&state.db, session_id).await? else {
        return refuse(
            &state,
            session_id,
            "Your recovery session expired — request a new link.",
            "/login",
        )
        .await;
    };

    let proof = match passkey::registration(
        &state.db,
        session_id,
        Some(pending.user_id),
        &form.credential,
        ADD_FAILED_MESSAGE,
        "Your add-passkey request expired — try again.",
        |answer| {
            state.webauthn.finish_enrollment(
                &state.db,
                session_id,
                pending.user_id,
                cja_passkey::Enrollment::Recovery,
                answer,
            )
        },
    )
    .await?
    {
        Ok(proof) => proof,
        Err(message) => {
            return refuse(&state, session_id, message, "/recover/passkey").await;
        }
    };
    let name = match passkey::normalize_passkey_name(&form.name) {
        Ok(name) => name,
        Err(message) => {
            return refuse(&state, session_id, message, "/recover/passkey").await;
        }
    };

    // One transaction: the credential + both security notices, or nothing.
    #[cfg(test)]
    super::passkey_auth_tests::checkpoint("verified").await;
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin recovery finish tx")?;
    if !passkey::lock_owner(&mut tx, pending.user_id).await?
        || !recovery::lock_grant(&mut tx, session_id, &pending, false).await?
    {
        tx.rollback().await?;
        return Ok(Redirect::to("/login").into_response());
    }
    recovery::clear_locked(&mut tx, session_id).await?;
    let inserted = proof.insert(&mut tx, &name).await;
    let recorded = match inserted {
        Ok(_) => {
            // If the verified email vanished between redeem and finish, skip
            // both notices but still enroll — the user just proved email
            // ownership of some past verified address; the credential insert
            // is the recovery promise, the email is best-effort.
            let verified: Option<String> = sqlx::query_scalar!(
                "SELECT notification_email FROM users WHERE user_id = $1",
                pending.user_id,
            )
            .fetch_one(&mut *tx)
            .await?;
            match verified {
                Some(verified) => {
                    let security_url = format!(
                        "{}/settings/security",
                        state.config.base_url.trim_end_matches('/')
                    );
                    let recovery_receipt = notifications::record_security_notice_in_tx(
                        &mut tx,
                        pending.user_id,
                        NotificationKind::SecurityRecoveryUsed,
                        "Your recovery link was used to add a new passkey.".into(),
                        messages::security_recovery_used(&security_url),
                        &verified,
                    )
                    .await?;
                    let added_receipt = notifications::record_security_notice_in_tx(
                        &mut tx,
                        pending.user_id,
                        NotificationKind::SecurityPasskeyAdded,
                        format!("A passkey \"{name}\" was added to your account."),
                        messages::security_passkey_added(&name, &security_url),
                        &verified,
                    )
                    .await?;
                    Ok((Some(recovery_receipt), Some(added_receipt)))
                }
                None => Ok((None, None)),
            }
        }
        Err(err) => Err(err),
    };
    let (recovery_receipt, added_receipt) = match recorded {
        Ok(receipts) => receipts,
        Err(err) => {
            tx.rollback().await?;
            if matches!(err, cja_passkey::Error::DuplicateCredential) {
                return refuse(&state, session_id, PASSKEY_TAKEN_MESSAGE, "/login").await;
            }
            return Err(passkey::internal(err).into());
        }
    };
    let Some(fresh) = crate::models::session::rotate_session_in_tx(
        &mut tx,
        session_id,
        pending.user_id,
        crate::models::session::RotationSource::Passkey {
            expected_user_id: None,
        },
    )
    .await?
    else {
        tx.rollback().await?;
        return Ok(Redirect::to("/login").into_response());
    };
    tx.commit()
        .await
        .wrap_err("Failed to commit recovery finish tx")?;
    if let Some(receipt) = recovery_receipt {
        receipt.log_enqueued();
    }
    if let Some(receipt) = added_receipt {
        receipt.log_enqueued();
    }

    let user = get_user_by_id(&state.db, pending.user_id)
        .await?
        .ok_or_else(|| eyre!("user {} missing right after recovery", pending.user_id))?;

    complete_login_after_rotation(
        &state,
        cookie_jar,
        fresh,
        LoginCompletion {
            user,
            method: "recovery",
            is_cli_auth: false,
            is_new_user: false,
            flash: "Passkey added — you're signed in.".to_string(),
        },
    )
    .await
}

/// POST /recover/cancel — abandon recovery.
pub async fn recovery_cancel(
    State(state): State<AppState>,
    CurrentSession { session, .. }: CurrentSession,
    flasher: Flasher,
) -> ServerResult<Redirect, StatusCode> {
    recovery::clear_pending_recovery(&state.db, session.session_id).await?;
    flasher.info("Recovery cancelled.").await?;
    Ok(Redirect::to("/login"))
}

/// A refused recovery finish: error flash on the (unrotated) session, back
/// to `target` — same shape as signup.rs::refuse.
async fn refuse(
    state: &AppState,
    session_id: Uuid,
    message: &str,
    target: &str,
) -> ServerResult<Response, StatusCode> {
    Flasher::new(session_id, state.db.clone())
        .passkey_error(message)
        .await?;
    Ok(Redirect::to(target).into_response())
}
