use axum::{
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use color_eyre::eyre::{Context as _, eyre};
use maud::html;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;

use crate::{
    components::{flash::Flash, page_factory::PageFactory},
    errors::{ServerError, ServerResult},
    flasher::Flasher,
    github::auth::{GitHubAuthParams, GitHubTokenResponse, GitHubUser},
    models::{
        api_token::{self, Permission, SnakeAccess},
        session::{
            clear_github_oauth_state, clear_post_login_redirect, disassociate_user_from_session,
            set_github_oauth_state_with_cli, take_post_login_redirect,
        },
        user::{self, GithubLoginOutcome},
    },
    state::AppState,
};

use super::auth::CurrentSession;

/// Query parameters for initiating GitHub OAuth
#[derive(Debug, Deserialize)]
pub struct GitHubAuthQuery {
    /// If true, this is a CLI authentication request
    #[serde(default)]
    pub cli: bool,
    /// If true, this login was started by a page that saved a post-login
    /// redirect (/oauth/authorize, /welcome-back): keep it rather than clear it.
    #[serde(default)]
    pub resume: bool,
}

// Route handler for initiating GitHub OAuth flow
pub async fn github_auth(
    State(state): State<AppState>,
    current_session: CurrentSession,
    Query(query): Query<GitHubAuthQuery>,
) -> ServerResult<Redirect, StatusCode> {
    // Check if OAuth is configured
    let oauth_config = state.config.github.as_ref().ok_or_else(|| {
        ServerError(
            eyre!("GitHub OAuth is not configured"),
            StatusCode::SERVICE_UNAVAILABLE,
        )
    })?;

    // Generate a random state for CSRF protection
    let oauth_state = format!("{}", uuid::Uuid::new_v4());

    // Store the state in the session along with CLI auth flag
    set_github_oauth_state_with_cli(
        &state.db,
        current_session.session.session_id,
        oauth_state.clone(),
        query.cli,
    )
    .await
    .wrap_err("Failed to store OAuth state in session")?;

    // Unless this login resumes a saved page, drop any saved post-login
    // redirect so an abandoned consent can't hijack this login.
    if !query.resume
        && let Err(e) =
            clear_post_login_redirect(&state.db, current_session.session.session_id).await
    {
        tracing::warn!(?e, "Failed to clear post-login redirect");
    }

    let auth_url = authorization_url(oauth_config, &oauth_state);

    Ok(Redirect::to(&auth_url))
}

fn authorization_url(
    oauth_config: &crate::github::auth::GitHubOAuthConfig,
    oauth_state: &str,
) -> String {
    format!(
        "{}?client_id={}&redirect_uri={}&state={}",
        oauth_config.oauth_url,
        oauth_config.client_id,
        urlencoding::encode(&oauth_config.redirect_uri),
        oauth_state,
    )
}

// Route handler for GitHub OAuth callback
pub async fn github_auth_callback(
    State(state): State<AppState>,
    Query(params): Query<GitHubAuthParams>,
    current_session: CurrentSession,
    cookie_jar: cja::server::cookies::CookieJar<AppState>,
) -> ServerResult<Response, StatusCode> {
    // No `Flasher` extractor here: it would capture the pre-login session
    // id, which login rotation below deletes — the web branch builds a
    // flasher bound to the rotated session instead (DEV-2185).
    // Check if OAuth is configured
    let oauth_config = state.config.github.as_ref().ok_or_else(|| {
        ServerError(
            eyre!("GitHub OAuth is not configured"),
            StatusCode::SERVICE_UNAVAILABLE,
        )
    })?;

    // Verify the state parameter to prevent CSRF attacks
    let session_oauth_state = current_session.session.github_oauth_state;

    let session_state = match session_oauth_state {
        Some(state) => state,
        None => {
            return Err(ServerError(
                eyre!("GitHub OAuth state not found in session"),
                StatusCode::BAD_REQUEST,
            ));
        }
    };

    if params.state != session_state {
        return Err(ServerError(
            eyre!("GitHub OAuth state mismatch"),
            StatusCode::BAD_REQUEST,
        ));
    }

    // Check if this is a CLI authentication request
    let is_cli_auth = current_session.session.is_cli_auth;

    // Clear the state from the session since it's no longer needed
    clear_github_oauth_state(&state.db, current_session.session.session_id)
        .await
        .wrap_err("Failed to clear OAuth state from session")?;

    // Exchange code for access token
    let client = reqwest::Client::new();
    let token_response = client
        .post(&oauth_config.token_url)
        .json(&serde_json::json!({
            "client_id": oauth_config.client_id,
            "client_secret": oauth_config.client_secret,
            "code": params.code,
            "redirect_uri": oauth_config.redirect_uri,
        }))
        .header(ACCEPT, "application/json")
        .send()
        .await
        .wrap_err("Failed to send token request to GitHub")?
        .json::<GitHubTokenResponse>()
        .await
        .wrap_err("Failed to parse GitHub token response")?;

    // Get user data from GitHub
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", token_response.access_token))
            .wrap_err("Failed to create Authorization header")?,
    );
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github.v3+json"),
    );
    headers.insert(USER_AGENT, HeaderValue::from_static("arena-app"));

    let github_user = client
        .get(format!("{}/user", oauth_config.api_url))
        .headers(headers.clone())
        .send()
        .await
        .wrap_err("Failed to send user request to GitHub")?
        .json::<GitHubUser>()
        .await
        .wrap_err("Failed to parse GitHub user response")?;

    let (user, identity, is_new_user) = match user::login_with_github(&state.db, github_user)
        .await
        .wrap_err("Failed to log in with GitHub")?
    {
        GithubLoginOutcome::Created { user, identity } => (user, identity, true),
        GithubLoginOutcome::Existing { user, identity } => (user, identity, false),
        GithubLoginOutcome::UsernameTaken { login } => {
            // Refused, not a 500: no rows exist, the session is not rotated,
            // and no token is minted — this returns before the CLI branch,
            // so a CLI login simply times out on its own.
            Flasher::new(current_session.session.session_id, state.db.clone())
                .error(format!(
                    "Could not create your account: the username \"{login}\" is already taken on Battlesnake."
                ))
                .await?;
            return Ok(Redirect::to("/").into_response());
        }
    };

    // Zero-friction migration path: if an imported play account carries
    // this GitHub ID, claim it now. Errors are logged, not fatal — login
    // must not break because migration data is off, and the claim retries
    // on the next login since the account stays unclaimed.
    let auto_claim = match crate::models::imported_account::try_auto_claim(
        &state.db,
        user.user_id,
        identity.github_id,
    )
    .await
    {
        Ok(summary) => summary,
        Err(e) => {
            tracing::error!(
                user_id = %user.user_id,
                error = %e,
                "Auto-claim of imported play account failed"
            );
            None
        }
    };
    if let Some(summary) = &auto_claim {
        cja::product_event!(
            name: "play_claim_succeeded",
            user_id: Some(&user.user_id),
            message: "play account auto-claimed via GitHub link",
            properties: {
                snakes = summary.snakes_created,
                grants = summary.grants_created,
            }
        );
        state
            .discord
            .notify_account_claimed(&summary.username, summary.snakes_created);
    }

    if is_new_user {
        state.discord.notify_user_signup(&user.username);
    }

    // Rotate the session at login (DEV-2185): a fresh session id, a fresh
    // 30-day expiry, and a re-issued cookie in this response — the
    // pre-login id dies with the request (no fixation) and the cookie's
    // max-age always agrees with the DB `expires_at`. The old row's saved
    // post-login redirect carries over; its form draft deliberately does
    // not (see `rotate_session`).
    let new_session = crate::models::session::rotate_session(
        &state.db,
        current_session.session.session_id,
        user.user_id,
    )
    .await
    .wrap_err("Failed to rotate session at login")?;
    cookie_jar.add(super::auth::build_session_cookie(new_session.session_id));

    cja::product_event!(
        name: "user_authenticated",
        user_id: Some(&user.user_id),
        message: "user authenticated via GitHub OAuth",
        properties: {
            auth_type = if is_cli_auth { "cli" } else { "web" },
            new_user = is_new_user,
        }
    );

    // If CLI auth, create an API token and render the token page directly as
    // this response. Never put the secret in a URL (redirect Location, query,
    // or fragment): browser history, proxies, and Cloud Run request logs all
    // capture URLs, and this token can call every /api/* route.
    if is_cli_auth {
        // Full power: all access, every permission; `admin` only for admins.
        let mut permissions = Permission::ALL.to_vec();
        if !user.is_admin {
            permissions.retain(|p| *p != Permission::Admin);
        }
        let new_token = api_token::create_api_token(
            &state.db,
            user.user_id,
            "arena-cli",
            &permissions,
            SnakeAccess::All,
            &[],
        )
        .await
        .wrap_err("Failed to create API token for CLI")?;

        let secret = new_token.secret;
        let page_factory = PageFactory {
            flash: Flash {
                message: None,
                flash_type: None,
            },
            user: Some(user),
            path: "/auth/github/callback".to_string(),
            base_url: state.config.base_url.clone(),
            unread_count: None,
        };
        let page = page_factory.create_page(
            "CLI Authentication Complete".to_string(),
            Box::new(html! {
                div style="max-width: 600px; margin: 40px auto; padding: 20px;" {
                    h1 { "CLI Authentication Successful" }

                    div class="alert alert-success" style="margin: 20px 0;" {
                        "You have successfully authenticated with GitHub!"
                    }

                    div style="background: #f5f5f5; border: 1px solid #ddd; border-radius: 8px; padding: 20px; margin: 20px 0;" {
                        h3 style="margin-top: 0;" { "Your API Token" }
                        p style="color: #666; margin-bottom: 10px;" {
                            "Copy this token and paste it into the CLI when prompted:"
                        }

                        div style="background: #fff; border: 1px solid #ccc; border-radius: 4px; padding: 15px; font-family: monospace; word-break: break-all; font-size: 14px;" {
                            (secret)
                        }

                        p style="color: #856404; background: #fff3cd; border: 1px solid #ffc107; border-radius: 4px; padding: 10px; margin-top: 15px;" {
                            strong { "Important: " }
                            "This token will only be shown once. Make sure to copy it now!"
                        }
                    }

                    div style="margin-top: 20px;" {
                        p { "You can close this browser tab and return to the CLI." }
                        a href="/" class="btn btn-secondary" { "Go to Home" }
                    }
                }
            }),
        );
        return Ok(([(header::CACHE_CONTROL, "no-store")], page).into_response());
    }

    // Redirect to home page with success message. The flasher targets the
    // rotated session: the extractor-captured one would write to a deleted
    // row and 500 (DEV-2185).
    let flasher = Flasher::new(new_session.session_id, state.db.clone());
    if let Some(summary) = auto_claim {
        flasher
            .add_flash(format!(
                "Welcome back, {}! Your play.battlesnake.com account was linked: {} snake(s) and {} customization unlock(s) migrated.",
                summary.username, summary.snakes_created, summary.grants_created
            ))
            .await?;
    } else {
        flasher
            .add_flash("Successfully logged in with GitHub!")
            .await?;
    }

    // Resume a saved page: an OAuth consent flow parked by /oauth/authorize,
    // /welcome-back, an unlisted tournament's sign-in button, or a solo
    // Challenge run page (a guest's sign-in CTA stores the canonical
    // /challenges/{slug} path). The allowlist is the second half of the open-redirect
    // guard. CLI logins never get here (they returned above). Rotation
    // carried the saved path onto the new row; the take consumes it there.
    let resume = take_post_login_redirect(&state.db, new_session.session_id)
        .await
        .wrap_err("Failed to take post-login redirect")?;
    if let Some(path) = resume
        && is_resumable_post_login_path(&path)
    {
        return Ok(Redirect::to(&path).into_response());
    }

    Ok(Redirect::to("/").into_response())
}

/// Paths a login may return to from the session's saved post-login redirect.
fn is_resumable_post_login_path(path: &str) -> bool {
    path.starts_with("/oauth/authorize")
        || path.starts_with("/challenges/")
        || path == crate::routes::welcome_back::PATH
        || is_tournament_page_path(path)
}

/// `/tournaments/{uuid}` exactly — what an unlisted tournament's sign-in
/// button saves. No query, no extra segments.
fn is_tournament_page_path(path: &str) -> bool {
    path.strip_prefix("/tournaments/")
        .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
}

// Route handler for logging out
pub async fn logout(
    State(state): State<AppState>,
    current_session: CurrentSession,
    flasher: Flasher,
) -> impl IntoResponse {
    // Disassociate user from the session (if logged in). On failure, log
    // and skip the success flash — "You have been logged out" would be a
    // lie while the session is still signed in (DEV-2185).
    if current_session.user.is_some()
        && let Err(err) =
            disassociate_user_from_session(&state.db, current_session.session.session_id).await
    {
        tracing::error!(error = %format!("{err:#}"), "Failed to sign out session");
        return Redirect::to("/");
    }

    // Add flash message, but don't fail the request if it doesn't work
    if let Err(err) = flasher.add_flash("You have been logged out").await {
        tracing::warn!(?err, "Failed to set logout flash message");
    }

    Redirect::to("/")
}

#[cfg(test)]
mod private_email_guard {
    use std::path::Path;

    fn inspect(path: &Path) {
        for entry in std::fs::read_dir(path).expect("read server source") {
            let path = entry.expect("source entry").path();
            if path.is_dir() {
                inspect(&path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let source = std::fs::read_to_string(&path).expect("read Rust source");
                assert!(
                    !source.contains(&["/user", "/emails"].concat()),
                    "private email endpoint in {}",
                    path.display()
                );
                assert!(
                    !source.contains(&["user", ":email"].concat()),
                    "private email scope in {}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn production_source_never_requests_private_github_email() {
        inspect(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
        let config = crate::github::auth::GitHubOAuthConfig {
            client_id: "client".into(),
            client_secret: "secret".into(),
            redirect_uri: "https://arena.example/callback".into(),
            oauth_url: "https://github.example/authorize".into(),
            token_url: String::new(),
            api_url: String::new(),
        };
        let url = super::authorization_url(&config, "state");
        assert!(url.contains("state=state"));
        assert!(!url.contains("scope="));
    }
}

#[cfg(test)]
mod resume_path_tests {
    use super::is_resumable_post_login_path;

    #[test]
    fn tournament_pages_are_resumable_but_nothing_else_under_tournaments() {
        let id = uuid::Uuid::new_v4();
        assert!(is_resumable_post_login_path(&format!("/tournaments/{id}")));
        assert!(is_resumable_post_login_path("/welcome-back"));
        assert!(is_resumable_post_login_path("/oauth/authorize?client_id=x"));

        for path in [
            "/tournaments/".to_string(),
            "/tournaments/not-a-uuid".to_string(),
            format!("/tournaments/{id}/edit"),
            format!("/tournaments/{id}?x=1"),
            format!("/tournaments/{id}//evil.example"),
            format!("//evil.example/tournaments/{id}"),
            "/tournaments".to_string(),
            "https://evil.example".to_string(),
        ] {
            assert!(!is_resumable_post_login_path(&path), "{path}");
        }
    }

    #[test]
    fn challenge_pages_are_resumable_but_nothing_else_under_challenges() {
        // A guest's sign-in CTA stores the canonical registry slug
        // (validated [a-z0-9_]+ by validate_registry), so the prefix
        // allowlist can't become an open redirect.
        assert!(is_resumable_post_login_path("/challenges/survive_box"));

        for path in [
            "/challenges".to_string(),
            "//evil.com".to_string(),
            "https://evil.com".to_string(),
        ] {
            assert!(!is_resumable_post_login_path(&path), "{path}");
        }
    }
}
