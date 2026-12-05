use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use color_eyre::eyre::{Context as _, eyre};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;

use crate::{
    errors::{ServerError, ServerResult},
    flasher::Flasher,
    github::auth::{GitHubAuthParams, GitHubTokenResponse, GitHubUser},
    models::{
        session::{
            PendingGithubSignup, clear_github_oauth_state, clear_post_login_redirect,
            disassociate_user_from_session, get_pending_github_signup,
            set_github_oauth_state_with_cli, set_pending_github_signup,
            take_pending_github_signup,
        },
        user::{self, GithubLoginOutcome},
    },
    state::AppState,
};

use super::auth::CurrentSession;
use super::login::complete_login;
use crate::components::page_factory::PageFactory;
use crate::models::username::validate_username;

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

    // Check if this is a CLI authentication request. Captured BEFORE
    // clear_github_oauth_state (which resets it on the session row) so a
    // collision-stash can carry the bit: without it, a CLI login that hits
    // the prompt would complete as a web login, mint no CLI token, and the
    // CLI would poll until timeout — a silent half-success where today it's
    // a clean refusal.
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

    // Stash the identity BEFORE the login call — the call moves
    // `github_user` (and GitHubUser isn't Clone), and the stash is needed
    // when the login collides with an existing username.
    let pending = PendingGithubSignup {
        github_id: github_user.id,
        github_login: github_user.login.clone(),
        github_name: github_user.name.clone(),
        github_email: github_user.email.clone(),
        github_avatar_url: github_user.avatar_url.clone(),
        is_cli_auth,
    };

    let (user, identity, is_new_user) =
        match user::login_with_github(&state.db, github_user, None)
            .await
            .wrap_err("Failed to log in with GitHub")?
        {
            GithubLoginOutcome::Created { user, identity } => (user, identity, true),
            GithubLoginOutcome::Existing { user, identity } => (user, identity, false),
            GithubLoginOutcome::UsernameTaken { login } => {
                if current_session.user.is_some() {
                    // Signed-in users keep today's refusal: creating a second
                    // account mid-session is out of scope (decision 1: no
                    // merges in v1).
                    Flasher::new(current_session.session.session_id, state.db.clone())
                        .error(format!(
                            "Could not create your account: the username \"{login}\" is already taken on Battlesnake."
                        ))
                        .await?;
                    return Ok(Redirect::to("/").into_response());
                }
                // Anonymous visitors get the pick-a-username prompt instead:
                // the verified GitHub identity rides the session until the
                // prompt's POST completes the signup (the same auto-claim +
                // complete_login tail, CLI bit included).
                set_pending_github_signup(
                    &state.db,
                    current_session.session.session_id,
                    &pending,
                )
                .await?;
                return Ok(Redirect::to("/auth/github/username").into_response());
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

    let flash = match auto_claim {
        Some(summary) => format!(
            "Welcome back, {}! Your play.battlesnake.com account was linked: {} snake(s) and {} customization unlock(s) migrated.",
            summary.username, summary.snakes_created, summary.grants_created
        ),
        None => "Successfully logged in with GitHub!".to_string(),
    };

    super::login::complete_login(
        &state,
        cookie_jar,
        current_session.session.session_id,
        super::login::LoginCompletion {
            user,
            method: "github",
            is_cli_auth,
            is_new_user,
            flash,
        },
    )
    .await
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct UsernamePromptForm {
    #[serde(default)]
    pub username: String,
}

/// GET /auth/github/username — pick a username for a colliding GitHub
/// signup. Only for ANONYMOUS sessions with a stashed pending identity
/// (signed-in users keep the flash refusal — no second account
/// mid-session); the signed-in redirect also stops a pending stashed for
/// visitor A from being consumed after a DIFFERENT user logs into that
/// same browser session (arena logout only disassociates, the session id
/// survives).
pub async fn username_prompt_page(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    let Some(pending) = get_pending_github_signup(&state.db, session.session_id).await? else {
        let page = page_factory.create_page(
            "Pick a username".to_string(),
            Box::new(maud::html! {
                div class="form-page" style="max-width: 480px;" {
                    h1 { "No GitHub signup in progress" }
                    p { "Start again from the sign-in page." }
                    a href="/login" class="btn" style="min-height: 44px; font-size: 16px;" { "Sign in" }
                }
            }),
        );
        return Ok(page.into_response());
    };
    let page = page_factory.create_page(
        "Pick a username".to_string(),
        Box::new(maud::html! {
            div class="form-page" style="max-width: 480px;" {
                div class="page-head" {
                    h1 { "Pick a username" }
                }
                p class="lede" {
                    "Your GitHub name " strong { "@" (pending.github_login) }
                    " is already taken on Battlesnake. Choose a different username for your account — you'll still sign in with GitHub as "
                    "@" (pending.github_login) "."
                }
                form class="form-stack" method="post" action="/auth/github/username" {
                    div class="field" {
                        label for="github-username" { "Username" }
                        input type="text" id="github-username" name="username" autocomplete="username"
                            maxlength="39" required
                            style="min-height: 44px; font-size: 16px;";
                        p class="help" { "Letters, numbers, and hyphens. At most 39 characters." }
                    }
                    button type="submit" class="btn solid" style="min-height: 44px; font-size: 16px;" { "Continue" }
                }
            }
        }),
    );
    Ok(page.into_response())
}

/// POST /auth/github/username — complete the colliding GitHub signup under
/// the chosen username, with the same auto-claim + `complete_login` tail as
/// a normal callback. `take_pending_github_signup` is an atomic
/// read-and-clear, so double-POSTs resolve to one completion; validation
/// failures RE-STORE the pending so the user can retry the prompt. For a
/// CLI ceremony, `complete_login`'s CLI branch renders the token page as
/// this POST's own 200 response — exactly the shape the CLI poller
/// expects (`pending.is_cli_auth` is what carries the bit).
pub async fn username_prompt_submit(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    cookie_jar: cja::server::cookies::CookieJar<AppState>,
    flasher: Flasher,
    Form(form): Form<UsernamePromptForm>,
) -> ServerResult<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    let session_id = session.session_id;

    let Some(pending) = take_pending_github_signup(&state.db, session_id).await? else {
        flasher
            .error("Your GitHub signup expired — start again from the sign-in page.")
            .await?;
        return Ok(Redirect::to("/login").into_response());
    };

    let username = match validate_username(&form.username) {
        Ok(username) => username,
        Err(message) => {
            set_pending_github_signup(&state.db, session_id, &pending).await?;
            flasher.error(message).await?;
            return Ok(Redirect::to("/auth/github/username").into_response());
        }
    };

    let (user, identity, is_new_user) =
        match user::login_with_github(&state.db, GitHubUser::from(&pending), Some(&username))
            .await
            .wrap_err("Failed to log in with GitHub")?
        {
            GithubLoginOutcome::Created { user, identity } => (user, identity, true),
            GithubLoginOutcome::Existing { user, identity } => (user, identity, false),
            GithubLoginOutcome::UsernameTaken { .. } => {
                set_pending_github_signup(&state.db, session_id, &pending).await?;
                flasher
                    .error("That username is taken — pick another.")
                    .await?;
                return Ok(Redirect::to("/auth/github/username").into_response());
            }
        };

    // Zero-friction migration path, same as the callback: claim any
    // unaccount for this GitHub ID. Errors are logged, not fatal.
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

    let flash = match auto_claim {
        Some(summary) => format!(
            "Welcome back, {}! Your play.battlesnake.com account was linked: {} snake(s) and {} customization unlock(s) migrated.",
            summary.username, summary.snakes_created, summary.grants_created
        ),
        None => "Successfully logged in with GitHub!".to_string(),
    };

    complete_login(
        &state,
        cookie_jar,
        session_id,
        super::login::LoginCompletion {
            user,
            method: "github",
            is_cli_auth: pending.is_cli_auth,
            is_new_user,
            flash,
        },
    )
    .await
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
