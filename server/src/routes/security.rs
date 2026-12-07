//! Settings > Security (DEV-2851): a user's login methods — their linked
//! GitHub identity and their passkeys — plus add/rename/revoke for
//! passkeys and link/unlink for GitHub (DEV-2854). Removing a method
//! refuses to remove the last login method.

use axum::{
    Form,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono_humanize::HumanTime;
use color_eyre::eyre::Context as _;
use maud::html;
use uuid::Uuid;
use webauthn_rs::prelude::{
    CreationChallengeResponse, CredentialID, PasskeyRegistration, RegisterPublicKeyCredential,
};
use webauthn_rs_proto::ResidentKeyRequirement;

use crate::{
    components::page_factory::PageFactory,
    email::messages,
    errors::{ServerError, ServerResult},
    flasher::Flasher,
    models::{
        github_identity::{self, UnlinkOutcome},
        passkey::{self, RevokeOutcome},
    },
    notifications::{self, NotificationKind},
    routes::auth::{CurrentUser, CurrentUserWithSession},
    state::AppState,
};

pub(crate) const SECURITY_PATH: &str = "/settings/security";
const ADD_FAILED_MESSAGE: &str = "Adding that passkey didn't work. Try again.";

/// GET /settings/security — login-method management.
pub async fn security_page(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let identity = github_identity::get_by_user_id(&state.db, user.user_id).await?;
    let passkeys = passkey::credentials_for_user(&state.db, user.user_id).await?;
    let now = chrono::Utc::now();

    let page = page_factory.create_page(
        "Security".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "Security" }
                div class="sub" { "How you sign in to Battlesnake." }
            }

            section class="section" aria-label="Login methods" {
                h2 { "Login methods" }

                @if let Some(identity) = &identity {
                    article class="login-method" style="margin: 12px 0;" {
                        h3 style="margin: 0;" { "GitHub — @" (identity.github_login) }
                        span class="badge" { "linked " (identity.created_at.format("%b %d, %Y")) }
                        p class="help" { "Managed by GitHub sign-in." }
                        form method="post" style="margin-top: 12px;" action="/settings/security/github/unlink" {
                            button type="submit" class="btn danger" style="min-height: 44px; font-size: 16px;"
                                data-confirm="Unlink GitHub? You'll no longer be able to sign in with it. Signing in with GitHub afterwards would create a separate account — re-link it here instead." {
                                "Unlink GitHub"
                            }
                        }
                    }
                } @else {
                    p class="help" { "GitHub isn't linked." }
                    form method="post" style="margin-top: 12px;" action="/settings/security/github/link" {
                        button type="submit" class="btn" style="min-height: 44px; font-size: 16px;" { "Link GitHub" }
                    }
                }

                @for pk in &passkeys {
                    article class="login-method passkey-row" style="margin: 18px 0;" aria-label=(pk.name) {
                        h3 style="margin: 0;" { (pk.name) }
                        span class="badge" { "added " (pk.created_at.format("%b %d, %Y")) }
                        p class="help" {
                            "last used "
                            @match pk.last_used_at {
                                Some(at) => { (HumanTime::from(at - now)) }
                                None => { "never" }
                            }
                        }
                        form method="post" class="form-stack" style="max-width: 480px;"
                            action=(format!("/settings/security/passkeys/{}/rename", pk.passkey_id)) {
                            div class="field" {
                                label for=(format!("passkey-name-{}", pk.passkey_id)) { "Name" }
                                input type="text" id=(format!("passkey-name-{}", pk.passkey_id))
                                    name="name" maxlength="100" value=(pk.name)
                                    style="min-height: 44px; font-size: 16px;";
                            }
                            button type="submit" class="btn" style="min-height: 44px; font-size: 16px;" { "Save" }
                        }
                        form method="post" style="margin-top: 12px;"
                            action=(format!("/settings/security/passkeys/{}/revoke", pk.passkey_id)) {
                            button type="submit" class="btn danger"
                                style="min-height: 44px; font-size: 16px;"
                                data-confirm="Remove this passkey? You can't sign in with it afterward." {
                                "Remove passkey"
                            }
                        }
                    }
                }
            }

            section class="section" aria-label="Add a passkey" {
                h2 { "Add a passkey" }
                p class="help" {
                    "Works with Touch ID, Windows Hello, phone screens, and security keys. "
                    "Your browser will ask you to confirm."
                }
                form id="passkey-add-form" class="form-stack" style="max-width: 480px;"
                    method="post" action="/settings/security/passkeys/finish" {
                    input type="hidden" name="credential" value="";
                    div class="field" {
                        label for="passkey-add-name" { "Name this passkey (optional)" }
                        input type="text" id="passkey-add-name" name="name" maxlength="100"
                            style="min-height: 44px; font-size: 16px;";
                    }
                    p id="passkey-error" class="help" role="alert" {}
                    button type="button" id="passkey-add-btn" class="btn solid"
                        style="min-height: 44px; font-size: 16px;" { "Add a passkey" }
                }
            }
            script src=(crate::arena_assets::asset_url("passkeys.js")) defer {}
        }),
    );
    Ok(page)
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct PasskeyRegisterStartRequest {}

/// POST /settings/security/passkeys/start — registration challenge
/// (exclude_credentials = the user's newest 20 credential ids).
pub async fn register_start(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    axum::Json(_body): axum::Json<PasskeyRegisterStartRequest>,
) -> ServerResult<axum::Json<CreationChallengeResponse>, StatusCode> {
    let ids = passkey::credential_ids_for_user(
        &state.db,
        user.user_id,
        passkey::EXCLUDE_CREDENTIALS_LIMIT,
    )
    .await?;
    let id_bytes: Vec<CredentialID> = ids
        .iter()
        .filter_map(|id| URL_SAFE_NO_PAD.decode(id).ok())
        .map(CredentialID::from)
        .collect();
    let (mut ccr, reg_state) = state
        .webauthn
        .start_passkey_registration(
            user.user_id,
            &user.username,
            user.public_name(),
            Some(id_bytes),
        )
        .wrap_err("Failed to start passkey registration")?;
    // start_passkey_registration hardcodes require_resident_key(false), which
    // serializes as residentKey "discouraged" — authenticators honoring that
    // hint create NON-discoverable credentials, invisible to /login's
    // discoverable-only flow. Ask for "preferred" instead. require_resident_key
    // stays false — SoftPasskey refuses that boolean, and
    // finish_passkey_registration never checks the RK hint.
    if let Some(selection) = ccr.public_key.authenticator_selection.as_mut() {
        selection.resident_key = Some(ResidentKeyRequirement::Preferred);
    }
    let state_json =
        serde_json::to_string(&reg_state).wrap_err("Failed to serialize registration state")?;
    passkey::store_registration_challenge(&state.db, session.session_id, user.user_id, &state_json)
        .await?;
    Ok(axum::Json(ccr))
}

#[derive(Debug, serde::Deserialize)]
pub struct PasskeyRegisterFinishForm {
    #[serde(default)]
    pub name: String,
    /// JSON-encoded RegisterPublicKeyCredential.
    pub credential: String,
}

/// POST /settings/security/passkeys/finish — form POST; 303 back to
/// /settings/security with a success or error flash.
pub async fn register_finish(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    flasher: Flasher,
    Form(form): Form<PasskeyRegisterFinishForm>,
) -> ServerResult<Redirect, StatusCode> {
    let back = Redirect::to(SECURITY_PATH);

    // Consume BEFORE verifying (single use), and only for the account that
    // started the ceremony.
    let Some(state_json) =
        passkey::consume_registration_challenge(&state.db, session.session_id, user.user_id)
            .await?
    else {
        flasher
            .error("Your add-passkey request expired — try again.")
            .await?;
        return Ok(back);
    };

    let credential = match serde_json::from_str::<RegisterPublicKeyCredential>(&form.credential) {
        Ok(credential) => credential,
        Err(e) => {
            tracing::warn!(error = %e, "Unparseable passkey registration");
            flasher.error(ADD_FAILED_MESSAGE).await?;
            return Ok(back);
        }
    };
    let reg_state: PasskeyRegistration =
        serde_json::from_str(&state_json).wrap_err("Failed to decode registration state")?;
    let pk = match state
        .webauthn
        .finish_passkey_registration(&credential, &reg_state)
    {
        Ok(pk) => pk,
        Err(e) => {
            tracing::warn!(error = %e, "Passkey registration refused");
            flasher.error(ADD_FAILED_MESSAGE).await?;
            return Ok(back);
        }
    };

    let name = match passkey::normalize_passkey_name(&form.name) {
        Ok(name) => name,
        Err(message) => {
            flasher.error(message).await?;
            return Ok(back);
        }
    };

    let credential_id = URL_SAFE_NO_PAD.encode(pk.cred_id().as_ref());
    let pk_json = serde_json::to_value(&pk).wrap_err("Failed to serialize passkey")?;
    // One transaction: the credential + the SecurityPasskeyAdded notice,
    // or nothing (DEV-2853) — a passkey must never land without its
    // security email.
    let mut tx = state
        .db
        .begin()
        .await
        .wrap_err("Failed to begin add-passkey tx")?;
    let inserted =
        passkey::insert_credential_tx(&mut tx, user.user_id, &credential_id, &pk_json, &name).await;
    let recorded = match inserted {
        Ok(()) => {
            let verified: Option<String> = sqlx::query_scalar!(
                "SELECT notification_email FROM users WHERE user_id = $1",
                user.user_id,
            )
            .fetch_one(&mut *tx)
            .await?;
            match verified {
                Some(verified) => {
                    let security_url = format!(
                        "{}/settings/security",
                        state.config.base_url.trim_end_matches('/')
                    );
                    let receipt = notifications::record_security_notice_in_tx(
                        &mut tx,
                        user.user_id,
                        NotificationKind::SecurityPasskeyAdded,
                        format!("A passkey \"{name}\" was added to your account."),
                        messages::security_passkey_added(&name, &security_url),
                        &verified,
                    )
                    .await?;
                    Ok(Some(receipt))
                }
                None => Ok(None),
            }
        }
        Err(err) => Err(err),
    };
    let receipt = match recorded {
        Ok(receipt) => receipt,
        Err(err) => {
            if crate::tournament_match::is_unique_violation(
                &err,
                "passkey_credentials_credential_id_key",
            ) {
                flasher
                    .error("That passkey is already registered on Battlesnake.")
                    .await?;
                return Ok(back);
            }
            return Err(ServerError(err, StatusCode::INTERNAL_SERVER_ERROR));
        }
    };
    tx.commit()
        .await
        .wrap_err("Failed to commit add-passkey tx")?;
    if let Some(receipt) = receipt {
        receipt.log_enqueued();
    }
    // credProps.rk is an unsigned browser hint — advisory only.
    let maybe_not_discoverable =
        credential.extensions.cred_props.and_then(|cp| cp.rk) == Some(false);
    if maybe_not_discoverable {
        flasher
            .warning(
                "Passkey added — but this key may not appear in the passkey sign-in list. \
                 If it doesn't, sign in with your other method.",
            )
            .await?;
    } else {
        flasher.success("Passkey added.").await?;
    }
    Ok(back)
}

#[derive(Debug, serde::Deserialize)]
pub struct RenamePasskeyForm {
    #[serde(default)]
    pub name: String,
}

/// POST /settings/security/passkeys/{id}/rename
pub async fn rename_passkey(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    flasher: Flasher,
    Path(passkey_id): Path<Uuid>,
    Form(form): Form<RenamePasskeyForm>,
) -> ServerResult<Redirect, StatusCode> {
    let name = match passkey::normalize_passkey_name(&form.name) {
        Ok(name) => name,
        Err(message) => {
            flasher.error(message).await?;
            return Ok(Redirect::to(SECURITY_PATH));
        }
    };
    if passkey::rename(&state.db, user.user_id, passkey_id, &name).await? {
        flasher.success("Passkey renamed.").await?;
    } else {
        flasher.error("That passkey no longer exists.").await?;
    }
    Ok(Redirect::to(SECURITY_PATH))
}

/// POST /settings/security/passkeys/{id}/revoke
pub async fn revoke_passkey(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    flasher: Flasher,
    Path(passkey_id): Path<Uuid>,
) -> ServerResult<Redirect, StatusCode> {
    // The passkey's name is needed for the removal notice; fetch it before
    // the revoke deletes the row.
    let name: Option<String> = sqlx::query_scalar!(
        "SELECT name FROM passkey_credentials WHERE passkey_id = $1 AND user_id = $2",
        passkey_id,
        user.user_id,
    )
    .fetch_optional(&state.db)
    .await?;
    let name = name.unwrap_or_else(|| passkey::DEFAULT_PASSKEY_NAME.to_string());
    match passkey::revoke(&state.db, user.user_id, passkey_id).await? {
        RevokeOutcome::Revoked => {
            // Best-effort notice; the revoke already committed, so a failure
            // is logged and the success flash still renders (claim.rs
            // precedent).
            let notice: cja::Result<()> = async {
                let mut tx = state.db.begin().await?;
                let verified: Option<String> = sqlx::query_scalar!(
                    "SELECT notification_email FROM users WHERE user_id = $1",
                    user.user_id,
                )
                .fetch_one(&mut *tx)
                .await?;
                let security_url = format!(
                    "{}/settings/security",
                    state.config.base_url.trim_end_matches('/')
                );
                match verified {
                    Some(verified) => {
                        let receipt = notifications::record_security_notice_in_tx(
                            &mut tx,
                            user.user_id,
                            NotificationKind::SecurityPasskeyRemoved,
                            format!("The passkey \"{name}\" was removed from your account."),
                            messages::security_passkey_removed(&name, &security_url),
                            &verified,
                        )
                        .await?;
                        tx.commit().await?;
                        receipt.log_enqueued();
                    }
                    None => {
                        drop(tx);
                    }
                }
                cja::Result::Ok(())
            }
            .await;
            if let Err(error) = notice {
                tracing::error!(user_id = %user.user_id, error = %format!("{error:#}"),
                    "Failed to record passkey-removed security notice");
            }
            flasher
                .success("Passkey removed. You can no longer sign in with it.")
                .await?;
        }
        RevokeOutcome::RefusedLastLoginMethod => {
            flasher
                .error("You can't remove your last login method — add another passkey first.")
                .await?;
        }
        RevokeOutcome::NotFound => {
            flasher.error("That passkey no longer exists.").await?;
        }
    }
    Ok(Redirect::to(SECURITY_PATH))
}

/// Remove GitHub only when a passkey and verified email remain. Removal
/// notices are best-effort after commit, matching revoke_passkey: a notice
/// failure cannot turn a successful removal into a misleading 500.
pub async fn github_unlink(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    flasher: Flasher,
) -> ServerResult<Redirect, StatusCode> {
    match github_identity::unlink(&state.db, user.user_id).await? {
        UnlinkOutcome::Unlinked { github_login } => {
            let notice: cja::Result<()> = async {
                let mut tx = state.db.begin().await?;
                let verified: Option<String> = sqlx::query_scalar!(
                    "SELECT notification_email FROM users WHERE user_id = $1",
                    user.user_id,
                )
                .fetch_one(&mut *tx)
                .await?;
                if let Some(verified) = verified {
                    let security_url = format!(
                        "{}/settings/security",
                        state.config.base_url.trim_end_matches('/')
                    );
                    let receipt = notifications::record_security_notice_in_tx(
                        &mut tx,
                        user.user_id,
                        NotificationKind::SecurityGithubUnlinked,
                        format!(
                            "The GitHub account @{github_login} was unlinked from your account."
                        ),
                        messages::security_github_unlinked(&github_login, &security_url),
                        &verified,
                    )
                    .await?;
                    tx.commit().await?;
                    receipt.log_enqueued();
                } else {
                    // Defensive: unlink requires a verified email.
                    drop(tx);
                }
                cja::Result::Ok(())
            }
            .await;
            if let Err(error) = notice {
                tracing::error!(user_id = %user.user_id, error = %format!("{error:#}"), "Failed to record GitHub-unlinked security notice");
            }
            flasher.success("GitHub unlinked — you can no longer sign in with it. Signing in with GitHub now would create a separate account; re-link from Security settings if you want it back.").await?;
        }
        UnlinkOutcome::RefusedLastLoginMethod => {
            flasher
                .error("You can't remove your last login method — add another passkey first.")
                .await?;
        }
        UnlinkOutcome::RefusedNoVerifiedEmail => {
            // The passkey.rs revoke caveat: the stored Passkey cannot tell
            // discoverability. Verified email keeps a non-discoverable last
            // passkey from stranding the user: /recover enrolls a new one.
            flasher.error("Add a verified email before unlinking GitHub — it's how you'd recover your account. Set one on your profile page (/me) first.").await?;
        }
        UnlinkOutcome::NotFound => {
            flasher
                .error("GitHub isn't linked to your account.")
                .await?;
        }
    }
    Ok(Redirect::to(SECURITY_PATH))
}
