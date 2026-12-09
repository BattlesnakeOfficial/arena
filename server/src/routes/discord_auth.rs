//! Discord account linking routes (DEV-3011): connect/disconnect via
//! Discord OAuth2 (`identify` scope only). Identity only — not a login
//! method. The whole flow 404s while `AppState::discord_oauth` is None
//! (OAuth secrets absent from setec), so prod behaves as before until the
//! pair is loaded.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use color_eyre::eyre::{Context as _, eyre};
use reqwest::header::{AUTHORIZATION, USER_AGENT};
use std::time::Duration;

use crate::{
    discord::{DiscordCallbackParams, DiscordOAuthConfig, DiscordTokenResponse, DiscordUser},
    errors::{ServerError, ServerResult},
    flasher::Flasher,
    models::{
        discord_identity::{self, DiscordLinkOutcome},
        session,
    },
    state::AppState,
};

use super::auth::CurrentSession;

/// POST /settings/discord/connect — start a connect ceremony for the
/// signed-in user. A POST like `github_link_start`: a cross-site top-level
/// GET would carry SameSite=Lax cookies and could silently complete OAuth
/// for an already-authorized app. Does not refuse when already linked (the
/// callback replaces the row).
pub async fn discord_connect_start(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    _flasher: Flasher,
) -> ServerResult<Redirect, StatusCode> {
    let Some(config) = state.discord_oauth.clone() else {
        return Err(ServerError(
            eyre!("Discord linking is not configured"),
            StatusCode::NOT_FOUND,
        ));
    };
    if user.is_none() {
        return Ok(Redirect::to("/login"));
    }
    let oauth_state = uuid::Uuid::new_v4().to_string();
    session::set_discord_oauth_state(&state.db, session.session_id, oauth_state.clone())
        .await
        .wrap_err("Failed to store Discord OAuth state in session")?;
    Ok(Redirect::to(&authorization_url(&config, &oauth_state)))
}

fn authorization_url(config: &DiscordOAuthConfig, state: &str) -> String {
    format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope=identify&state={}",
        config.authorize_url,
        urlencoding::encode(config.client_id.current().as_str()),
        urlencoding::encode(&config.redirect_uri),
        state,
    )
}

/// GET /settings/discord/callback — complete the connect ceremony: verify
/// the CSRF state, exchange the code (form-urlencoded, Discord's
/// requirement — unlike GitHub's JSON exchange), fetch `/users/@me`, and
/// attach the identity. No OAuth tokens are stored; only the user id and
/// username persist.
pub async fn discord_connect_callback(
    State(state): State<AppState>,
    current_session: CurrentSession,
    Query(params): Query<DiscordCallbackParams>,
) -> ServerResult<Response, StatusCode> {
    // No `Flasher` extractor: there's no login rotation here, so a flasher
    // bound to this same live session row is exactly right — the
    // `complete_github_link` pattern.
    let flasher = Flasher::new(current_session.session.session_id, state.db.clone());

    let Some(config) = state.discord_oauth.clone() else {
        return Err(ServerError(
            eyre!("Discord linking is not configured"),
            StatusCode::NOT_FOUND,
        ));
    };
    let Some(user) = current_session.user else {
        flasher
            .error("Your Discord connect expired — sign in, then try again from your profile page.")
            .await?;
        return Ok(Redirect::to("/login").into_response());
    };

    // The state check runs BEFORE the error check: an unauthenticated
    // `?error=` must never clear a pending ceremony's state.
    if params.state.is_none() || params.state != current_session.session.discord_oauth_state {
        flasher
            .error("That Discord connect didn't match this browser session — try again from your profile.")
            .await?;
        return Ok(Redirect::to("/me").into_response());
    }

    if params.error.is_some() {
        // User denied consent (or any Discord error): neutral notice, no row.
        session::clear_discord_oauth_state(&state.db, current_session.session.session_id)
            .await
            .wrap_err("Failed to clear Discord OAuth state from session")?;
        flasher
            .info("Discord wasn't connected — you can try again anytime.")
            .await?;
        return Ok(Redirect::to("/me").into_response());
    }

    let Some(code) = params.code else {
        session::clear_discord_oauth_state(&state.db, current_session.session.session_id)
            .await
            .wrap_err("Failed to clear Discord OAuth state from session")?;
        flasher
            .error("Discord connect failed — no authorization code.")
            .await?;
        return Ok(Redirect::to("/me").into_response());
    };

    // The state is single use: clear before exchanging, so a replayed
    // callback fails the check above instead of re-linking.
    session::clear_discord_oauth_state(&state.db, current_session.session.session_id)
        .await
        .wrap_err("Failed to clear Discord OAuth state from session")?;

    let discord_user = match fetch_discord_user(&config, &code).await {
        Ok(discord_user) => discord_user,
        Err(err) => {
            // No client secret or access token in the logs; reqwest errors
            // are URL-cleaned so the token URL/query never prints.
            tracing::warn!(error = %format!("{err:#}"), "Discord OAuth exchange failed");
            flasher
                .error("We couldn't finish connecting Discord — try again in a moment.")
                .await?;
            return Ok(Redirect::to("/me").into_response());
        }
    };

    let Ok(discord_user_id) = discord_user.id.parse::<i64>() else {
        flasher
            .error("We couldn't finish connecting Discord — try again in a moment.")
            .await?;
        return Ok(Redirect::to("/me").into_response());
    };

    match discord_identity::link(
        &state.db,
        user.user_id,
        discord_user_id,
        &discord_user.username,
    )
    .await?
    {
        DiscordLinkOutcome::Linked { identity } => {
            flasher
                .success(format!(
                    "Discord connected as @{}.",
                    identity.discord_username
                ))
                .await?;
        }
        DiscordLinkOutcome::OwnedByAnother => {
            flasher
                .error("That Discord account is already linked to another Battlesnake account.")
                .await?;
        }
    }
    Ok(Redirect::to("/me").into_response())
}

/// Token exchange + `/users/@me`. The access token lives only in this
/// call. Failures carry the status and body text (never the secret or
/// token).
async fn fetch_discord_user(config: &DiscordOAuthConfig, code: &str) -> cja::Result<DiscordUser> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .wrap_err("Failed to build Discord OAuth HTTP client")?;

    // Form-urlencoded — required by Discord's token endpoint, NOT JSON.
    let response = client
        .post(&config.token_url)
        .form(&[
            ("client_id", config.client_id.current().as_str()),
            ("client_secret", config.client_secret.current().as_str()),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", config.redirect_uri.as_str()),
        ])
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .wrap_err("Failed to send token request to Discord")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(eyre!("Discord token endpoint returned {status}: {body}"));
    }
    let token: DiscordTokenResponse = response
        .json()
        .await
        .map_err(reqwest::Error::without_url)
        .wrap_err("Failed to parse Discord token response")?;

    let authorization =
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.access_token))
            .wrap_err("Failed to create Authorization header")?;
    let response = client
        .get(format!("{}/users/@me", config.api_url))
        .header(AUTHORIZATION, authorization)
        .header(USER_AGENT, "arena-app")
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .wrap_err("Failed to send user request to Discord")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(eyre!("Discord /users/@me returned {status}: {body}"));
    }
    response
        .json::<DiscordUser>()
        .await
        .map_err(reqwest::Error::without_url)
        .wrap_err("Failed to parse Discord user response")
}

/// POST /settings/discord/disconnect — delete the user's link row.
pub async fn discord_disconnect(
    State(state): State<AppState>,
    CurrentSession { user, .. }: CurrentSession,
    flasher: Flasher,
) -> ServerResult<Redirect, StatusCode> {
    if state.discord_oauth.is_none() {
        return Err(ServerError(
            eyre!("Discord linking is not configured"),
            StatusCode::NOT_FOUND,
        ));
    }
    let Some(user) = user else {
        return Ok(Redirect::to("/login"));
    };
    if discord_identity::unlink(&state.db, user.user_id).await? {
        flasher
            .success("Discord disconnected — you won't be tagged in the community feed.")
            .await?;
    } else {
        flasher
            .error("Discord isn't connected to your account.")
            .await?;
    }
    Ok(Redirect::to("/me"))
}

/// The Discord section on `/me`. Pure function: empty markup while the
/// OAuth secrets are absent (feature dark), otherwise the connect form or
/// the linked state plus a disconnect form.
pub fn render_discord_section(
    configured: bool,
    identity: Option<&crate::models::discord_identity::DiscordIdentity>,
) -> maud::Markup {
    if !configured {
        return maud::html! {};
    }
    maud::html! {
        section class="block" style="margin: 1rem 0; font-size: 16px" aria-label="Discord" {
            h2 { "Discord" }
            @if let Some(identity) = identity {
                p {
                    "Connected as "
                    strong { "@" (identity.discord_username) }
                    " — linked " (identity.linked_at.format("%b %d, %Y"))
                }
                p class="help" { "We use it to tag you in the community Discord feed." }
                // Plain POST like the other /me forms; SameSite=Lax session cookie is the CSRF guard (DEV-3011 plan review).
                form method="post" action="/settings/discord/disconnect" {
                    button type="submit" class="btn danger" style="min-height: 44px; font-size: 16px;"
                        data-confirm="Disconnect Discord? You won't be tagged in the community feed." {
                        "Disconnect"
                    }
                }
            } @else {
                p class="help" { "Connect your Discord account so we can tag you in the community feed when your snakes show up." }
                // Plain POST like the other /me forms; SameSite=Lax session cookie is the CSRF guard (DEV-3011 plan review).
                form method="post" action="/settings/discord/connect" {
                    button type="submit" class="btn" style="min-height: 44px; font-size: 16px;" { "Connect Discord" }
                }
            }
        }
    }
}
