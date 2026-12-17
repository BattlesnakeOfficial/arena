//! The sign-in page and the post-login tail shared by every login method
//! (GitHub OAuth callback and passkey finish, DEV-2851).

use axum::{
    extract::Query,
    http::{StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use color_eyre::eyre::Context as _;
use maud::html;
use uuid::Uuid;

use crate::{
    components::{flash::Flash, page_factory::PageFactory},
    errors::ServerResult,
    flasher::Flasher,
    models::{
        api_token::{self, Permission, SnakeAccess},
        session::take_post_login_redirect,
    },
    state::AppState,
};

use super::auth::build_session_cookie;

#[derive(Debug, Default, serde::Deserialize)]
pub struct LoginQuery {
    /// CLI handoff: the login ends on the API-token page.
    #[serde(default)]
    pub cli: bool,
    /// Keep the session's saved post-login redirect (/oauth/authorize,
    /// /welcome-back, challenges, unlisted tournaments).
    #[serde(default)]
    pub resume: bool,
}

/// GET /login — the sign-in page: a passkey button (discoverable login:
/// the browser's picker lists the user's passkeys, no username needed) and
/// GitHub side by side. `?cli=` / `?resume=` thread through to both methods.
pub async fn login_page(
    Query(query): Query<LoginQuery>,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    let mut github_params = Vec::new();
    if query.cli {
        github_params.push("cli=true");
    }
    if query.resume {
        github_params.push("resume=true");
    }
    let github_href = if github_params.is_empty() {
        "/auth/github".to_string()
    } else {
        format!("/auth/github?{}", github_params.join("&"))
    };
    let page = page_factory.create_page(
        "Sign in".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "Sign in to Battlesnake" }
                div class="sub" { "Use a passkey or your GitHub account." }
            }
            section class="section" style="max-width: 480px;" {
                form id="passkey-login-form" class="form-stack" method="post" action="/auth/passkey/finish" {
                    input type="hidden" name="credential" value="";
                    button type="button" id="passkey-login-btn" class="btn solid"
                        data-cli=(query.cli) data-resume=(query.resume)
                        style="min-height: 44px; font-size: 16px;" {
                        "Sign in with passkey"
                    }
                    p id="passkey-error" class="help" role="alert" {}
                    p class="help" { "Lost your passkey? " a href="/recover" { "Recover your account" } }
                }
                p class="help" style="margin: 18px 0 8px;" { "or" }
                a class="btn" href=(github_href) style="min-height: 44px; font-size: 16px;" {
                    "Sign in with GitHub"
                }
                p class="help" { "New to Battlesnake? " a href="/signup" { "Create an account" } }
            }
            script data-passkeys-module="/assets/passkeys.mjs" src=(crate::arena_assets::asset_url("passkeys.js")) defer {}
        }),
    );
    Ok(page.into_response())
}

/// Everything after a successful authentication, shared by the GitHub
/// callback and the passkey finish (DEV-2185 semantics, factored per
/// DEV-2851): session rotation, cookie re-issue, `user_authenticated` event,
/// the CLI token-page branch, the web flash + post-login-redirect resume.
pub(crate) struct LoginCompletion {
    pub user: crate::models::user::User,
    /// "github" | "passkey" — lands on the user_authenticated event.
    pub method: &'static str,
    pub is_cli_auth: bool,
    pub is_new_user: bool,
    /// Web-branch flash ("Successfully logged in with GitHub!" / ...passkey
    /// / play-claim welcome).
    pub flash: String,
}

pub(crate) async fn complete_login(
    state: &AppState,
    cookie_jar: cja::server::cookies::CookieJar<AppState>,
    old_session_id: Uuid,
    completion: LoginCompletion,
) -> ServerResult<Response, StatusCode> {
    // Rotate the session at login (DEV-2185): a fresh session id, a fresh
    // 30-day expiry, and a re-issued cookie in this response — the
    // pre-login id dies with the request (no fixation) and the cookie's
    // max-age always agrees with the DB `expires_at`. The old row's saved
    // post-login redirect carries over; its form draft deliberately does
    // not (see `rotate_session`).
    let new_session =
        crate::models::session::rotate_session(&state.db, old_session_id, completion.user.user_id)
            .await
            .wrap_err("Failed to rotate session at login")?;
    complete_login_after_rotation(state, cookie_jar, new_session, completion).await
}

pub(crate) async fn complete_login_after_rotation(
    state: &AppState,
    cookie_jar: cja::server::cookies::CookieJar<AppState>,
    new_session: crate::models::session::Session,
    completion: LoginCompletion,
) -> ServerResult<Response, StatusCode> {
    let LoginCompletion {
        user,
        method,
        is_cli_auth,
        is_new_user,
        flash,
    } = completion;

    cookie_jar.add(build_session_cookie(new_session.session_id));

    cja::product_event!(
        name: "user_authenticated",
        user_id: Some(&user.user_id),
        message: "user authenticated",
        properties: {
            auth_type = if is_cli_auth { "cli" } else { "web" },
            new_user = is_new_user,
            method = method,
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
            path: "/login".to_string(),
            base_url: state.config.base_url.clone(),
            unread_count: None,
        };
        let page = page_factory.create_page(
            "CLI Authentication Complete".to_string(),
            Box::new(html! {
                div style="max-width: 600px; margin: 40px auto; padding: 20px;" {
                    h1 { "CLI Authentication Successful" }

                    div class="alert alert-success" style="margin: 20px 0;" {
                        "You have successfully signed in to Battlesnake!"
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

    // The flasher targets the rotated session: the extractor-captured one
    // would write to a deleted row and 500 (DEV-2185).
    Flasher::new(new_session.session_id, state.db.clone())
        .add_flash(flash)
        .await?;

    // Resume a saved page: an OAuth consent flow parked by /oauth/authorize,
    // /welcome-back, an unlisted tournament's sign-in button, or a solo
    // Challenge run page (a guest's sign-in CTA stores the canonical
    // /challenges/{slug} path), or an emailed notification-email confirm
    // link. The allowlist is the second half of the
    // open-redirect guard. CLI logins never get here (they returned above).
    // Rotation carried the saved path onto the new row; the take consumes
    // it there.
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
/// Includes emailed notification-email confirmation links with their token query.
pub(crate) fn is_resumable_post_login_path(path: &str) -> bool {
    path.starts_with("/oauth/authorize")
        || path.starts_with("/challenges/")
        || path == crate::routes::welcome_back::PATH
        || is_tournament_page_path(path)
        || is_notification_email_confirm_path(path)
}

/// The emailed verification link's exact path, optionally followed by a query.
/// No extra segments: the handler stores a fixed path plus the original query.
fn is_notification_email_confirm_path(path: &str) -> bool {
    path.strip_prefix(crate::routes::settings::NOTIFICATION_EMAIL_CONFIRM_PATH)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('?'))
}

/// `/tournaments/{uuid}` exactly — what an unlisted tournament's sign-in
/// button saves. No query, no extra segments.
fn is_tournament_page_path(path: &str) -> bool {
    path.strip_prefix("/tournaments/")
        .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
}
