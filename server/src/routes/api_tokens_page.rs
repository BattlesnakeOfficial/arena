//! Settings → API tokens (DEV-2993): create a named personal token, see its
//! secret exactly once, list active tokens, and revoke them.
//!
//! Minting goes through the same [`create_token_for`] as `POST /api/tokens`,
//! authorized as the signed-in browser session, so the two surfaces enforce
//! identical rules. Every form carries an HMAC CSRF token bound to the
//! current user and session (on top of the SameSite=Lax session cookie),
//! and every response refuses framing.

use axum::{
    extract::{Path, RawForm, State},
    http::{StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use color_eyre::eyre::Context as _;
use maud::{Markup, html};
use uuid::Uuid;

use crate::{
    components::page_factory::PageFactory,
    errors::{ServerResult, WithStatus},
    flasher::Flasher,
    models::{
        api_token::{self, Permission, SnakeAccess, TokenSummary},
        battlesnake::{self, Battlesnake},
        user::User,
    },
    routes::{
        api::tokens::{CreateTokenRequest, CreateTokenResponse, create_token_for},
        auth::{ApiAuth, CurrentUserWithSession},
        oauth::{mint_consent_csrf, verify_consent_csrf},
    },
    state::AppState,
};

pub(crate) const API_TOKENS_PATH: &str = "/settings/api-tokens";

/// Permissions offered on the form, grouped for display. `admin` is never
/// offered here (admins can still mint one through the API).
const READ_PERMISSIONS: [Permission; 4] = [
    Permission::ProfileRead,
    Permission::SnakesRead,
    Permission::GamesRead,
    Permission::EmailRead,
];
const WRITE_PERMISSIONS: [Permission; 3] = [
    Permission::SnakesCreate,
    Permission::GamesCreate,
    Permission::TokensManage,
];
/// The only permissions the token's snake access limits (they go through
/// `AuthUser::require_snake`). Everything else is account-wide, so the
/// snake picker sits with these and only shows once one is checked.
const PER_SNAKE_PERMISSIONS: [Permission; 5] = [
    Permission::SnakeUrlRead,
    Permission::SnakeUrlWrite,
    Permission::SnakeEdit,
    Permission::SnakeCompete,
    Permission::SnakeDelete,
];

/// Checked by default: read-only, and nothing a player might consider
/// private (email, snake URLs).
const DEFAULT_PERMISSIONS: [Permission; 3] = [
    Permission::ProfileRead,
    Permission::SnakesRead,
    Permission::GamesRead,
];

/// What a personal token with this permission can do. Worded for a token
/// the player holds themselves, not a third-party app (unlike
/// [`Permission::description`]).
fn permission_label(permission: Permission) -> &'static str {
    match permission {
        Permission::ProfileRead => "Read your profile",
        Permission::EmailRead => "Read your email address",
        Permission::SnakesRead => "List your battlesnakes (not their URLs)",
        Permission::SnakesCreate => "Create battlesnakes",
        Permission::GamesRead => "Read games",
        Permission::GamesCreate => "Start games with your battlesnakes",
        Permission::TokensManage => "Create, list, and revoke API tokens",
        Permission::Admin => "Administrator API",
        Permission::SnakeUrlRead => "Read your battlesnakes' URLs",
        Permission::SnakeUrlWrite => "Change your battlesnakes' URLs",
        Permission::SnakeEdit => "Edit your battlesnakes' name, visibility, and region",
        Permission::SnakeDelete => "Delete your battlesnakes",
        Permission::SnakeCompete => "Enter and leave leaderboards",
    }
}

/// Domain-separated HMAC key for this page's forms, derived from the cookie
/// key's master bytes (the `consent_csrf_key` pattern) with its own label,
/// so a token minted for one surface never verifies on another.
fn csrf_key(state: &AppState) -> ring::hmac::Key {
    let root = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, state.cookie_key.master());
    let digest = ring::hmac::sign(&root, b"arena.settings-api-tokens.v1");
    ring::hmac::Key::new(ring::hmac::HMAC_SHA256, digest.as_ref())
}

/// Bound to the user AND the session: a form rendered for user A stops
/// verifying after A logs out and B signs in on the same browser.
fn csrf_message(user_id: Uuid, session_id: Uuid) -> String {
    format!("{user_id}\n{session_id}")
}

fn mint_csrf(state: &AppState, user_id: Uuid, session_id: Uuid) -> String {
    mint_consent_csrf(&csrf_key(state), &csrf_message(user_id, session_id))
}

fn csrf_ok(state: &AppState, user_id: Uuid, session_id: Uuid, form: &[(String, String)]) -> bool {
    form_field(form, "csrf").is_some_and(|token| {
        verify_consent_csrf(&csrf_key(state), &csrf_message(user_id, session_id), token)
    })
}

fn parse_form(bytes: &[u8]) -> Vec<(String, String)> {
    url::form_urlencoded::parse(bytes)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn form_field<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    form.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn form_values(form: &[(String, String)], name: &str) -> Vec<String> {
    form.iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .collect()
}

/// Anti-framing on every response: the page creates credentials.
fn no_framing(response: impl IntoResponse) -> Response {
    (
        [
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
        ],
        response,
    )
        .into_response()
}

fn csrf_rejected() -> Response {
    no_framing((
        StatusCode::FORBIDDEN,
        "This form expired or didn't come from Battlesnake. Reload the page and try again.",
    ))
}

/// GET /settings/api-tokens
pub async fn api_tokens_page(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    render_page(&state, &user, session.session_id, page_factory, None).await
}

/// POST /settings/api-tokens — mint a token, then render the page with its
/// secret. The secret is never stored or flashed: this response is the only
/// place it appears, and it is marked `no-store`.
pub async fn create_token_from_form(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    flasher: Flasher,
    page_factory: PageFactory,
    RawForm(form_bytes): RawForm,
) -> ServerResult<Response, StatusCode> {
    let form = parse_form(&form_bytes);
    if !csrf_ok(&state, user.user_id, session.session_id, &form) {
        return Ok(csrf_rejected());
    }

    let snake_access = form_field(&form, "snake_access").unwrap_or("all");
    let snake_ids = if snake_access == SnakeAccess::Selected.as_str() {
        Some(form_values(&form, "snake_ids"))
    } else {
        None
    };
    let request = CreateTokenRequest {
        name: form_field(&form, "name").map(|name| name.trim().to_string()),
        permissions: Some(form_values(&form, "permissions")),
        snake_access: Some(snake_access.to_string()),
        snake_ids,
    };

    match create_token_for(&state, &ApiAuth::session(user.clone()), request).await {
        Ok(created) => {
            let page = render_page(
                &state,
                &user,
                session.session_id,
                page_factory,
                Some(created),
            )
            .await?;
            Ok(([(header::CACHE_CONTROL, "no-store")], page).into_response())
        }
        Err((status, message)) if status.is_client_error() => {
            flasher
                .error(format!("Couldn't create the token: {message}."))
                .await
                .wrap_err("Failed to flash")?;
            Ok(no_framing(Redirect::to(API_TOKENS_PATH)))
        }
        Err((status, message)) => Err(color_eyre::eyre::eyre!(message)).with_status(status),
    }
}

/// POST /settings/api-tokens/{id}/revoke — revoke one of the user's
/// personal tokens. Unknown, foreign, OAuth, and already-revoked tokens are
/// all 404, so the response reveals nothing about other users' tokens.
pub async fn revoke_api_token(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    flasher: Flasher,
    Path(token_id): Path<Uuid>,
    RawForm(form_bytes): RawForm,
) -> ServerResult<Response, StatusCode> {
    let form = parse_form(&form_bytes);
    if !csrf_ok(&state, user.user_id, session.session_id, &form) {
        return Ok(csrf_rejected());
    }

    let Some(token) = api_token::get_personal_token(&state.db, user.user_id, token_id).await?
    else {
        return Err(color_eyre::eyre::eyre!("API token not found"))
            .with_status(StatusCode::NOT_FOUND);
    };
    if !api_token::revoke_token(&state.db, token_id, user.user_id).await? {
        return Err(color_eyre::eyre::eyre!("API token not found"))
            .with_status(StatusCode::NOT_FOUND);
    }

    flasher
        .success(format!(
            "Revoked \u{201c}{}\u{201d}. It stops working immediately.",
            token.token.name
        ))
        .await
        .wrap_err("Failed to flash")?;
    Ok(no_framing(Redirect::to(API_TOKENS_PATH)))
}

async fn render_page(
    state: &AppState,
    user: &User,
    session_id: Uuid,
    page_factory: PageFactory,
    created: Option<CreateTokenResponse>,
) -> ServerResult<Response, StatusCode> {
    let tokens = api_token::list_personal_tokens(&state.db, user.user_id).await?;
    let snakes = battlesnake::get_battlesnakes_by_user_id(&state.db, user.user_id).await?;
    let csrf = mint_csrf(state, user.user_id, session_id);

    let flash = page_factory.flash.clone();
    let page = page_factory.create_page_with_flash(
        "API Tokens".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "API Tokens" }
                div class="sub" {
                    "Personal tokens for scripts and tools that use the Battlesnake API. "
                    "Send one as " code { "Authorization: Bearer <token>" } "."
                }
            }

            @if let Some(created) = &created {
                (created_banner(created))
            }

            section class="section" aria-labelledby="new-token-heading" {
                h2 id="new-token-heading" { "Create a token" }
                (create_form(&csrf, &snakes))
            }

            section class="section" aria-labelledby="tokens-heading" {
                h2 id="tokens-heading" { "Your tokens" }
                @if tokens.is_empty() {
                    p class="empty-state" { "You don't have any API tokens yet." }
                }
                @for token in &tokens {
                    (token_card(token, &snakes, &csrf))
                }
                p class="help" style="margin-top: 24px;" {
                    "Apps you've signed in to with Battlesnake are managed under "
                    a href="/settings/authorized-apps" { "Authorized Apps" } "."
                }
            }
        }),
        flash,
    );
    Ok(no_framing(page))
}

fn created_banner(created: &CreateTokenResponse) -> Markup {
    html! {
        div role="status" data-testid="new-token" style="margin: 16px 0; background: var(--pink-wash); border: 1px solid var(--pink); color: var(--ink); padding: 12px 16px; border-radius: 12px; font-size: 16px;" {
            p style="margin: 0 0 8px;" {
                strong { "Token \u{201c}" (created.name) "\u{201d} created." }
                " Copy it now \u{2014} you won't be able to see it again."
            }
            code id="new-token-secret" data-testid="new-token-secret"
                aria-label="Your new token"
                style="display: block; padding: 10px 12px; font-size: 16px; line-height: 1.5; overflow-wrap: anywhere; user-select: all; background: var(--card); border: 1px solid var(--hairline-dark); border-radius: 10px;" {
                (created.secret)
            }
        }
    }
}

fn permission_checkbox(permission: Permission) -> Markup {
    html! {
        li {
            label style="display: flex; gap: 12px; align-items: center; font-size: 16px; min-height: 44px; cursor: pointer;" {
                input type="checkbox" name="permissions" value=(permission.as_str())
                    checked[DEFAULT_PERMISSIONS.contains(&permission)]
                    data-per-snake[PER_SNAKE_PERMISSIONS.contains(&permission)]
                    style="width: 22px; height: 22px; flex: none;";
                span {
                    (permission_label(permission))
                    " " code style="font-size: 13px;" { (permission.as_str()) }
                }
            }
        }
    }
}

/// Matches `.field label` so group legends read like the other field labels.
const LEGEND_STYLE: &str = "font-family: var(--mono); font-size: 11.5px; text-transform: uppercase; \
    letter-spacing: .12em; color: var(--muted); margin-bottom: 7px; padding: 0;";

fn create_form(csrf: &str, snakes: &[Battlesnake]) -> Markup {
    let list_style =
        "list-style: none; padding: 0; margin: 0; display: flex; flex-direction: column; gap: 2px;";
    let row_style = "display: flex; gap: 12px; align-items: center; font-size: 16px; min-height: 44px; cursor: pointer;";
    html! {
        form method="post" action=(API_TOKENS_PATH) class="form-stack" style="max-width: 560px;" {
            input type="hidden" name="csrf" value=(csrf);
            div class="field" {
                label for="token-name" { "Name" }
                input id="token-name" type="text" name="name" required maxlength="100"
                    placeholder="e.g. GIF exporter"
                    style="min-height: 44px; font-size: 16px;";
            }
            fieldset style="border: 0; padding: 0; margin: 0;" {
                legend style=(LEGEND_STYLE) { "Read permissions" }
                ul style=(list_style) {
                    @for permission in READ_PERMISSIONS { (permission_checkbox(permission)) }
                }
            }
            details class="perm-group" {
                summary class="perm-group-summary" {
                    "Write permissions"
                    span class="help" { "optional" }
                }
                fieldset style="border: 0; padding: 0; margin: 0;" {
                    legend class="visually-hidden" { "Write" }
                    ul style=(list_style) {
                        @for permission in WRITE_PERMISSIONS { (permission_checkbox(permission)) }
                    }
                }
            }
            details class="perm-group" {
                summary class="perm-group-summary" {
                    "Snake permissions"
                    span class="help" { "optional" }
                }
                fieldset style="border: 0; padding: 0; margin: 0;" {
                    legend class="visually-hidden" { "Snake permissions" }
                    ul style=(list_style) {
                        @for permission in PER_SNAKE_PERMISSIONS { (permission_checkbox(permission)) }
                    }
                }
                // Shown without JS; snake-access-toggle.js hides (and disables,
                // so the default "all" applies) until a snake permission is checked.
                fieldset id="snake-access" data-testid="snake-access"
                    style="border: 0; padding: 0; margin: 12px 0 0;" {
                    legend style=(LEGEND_STYLE) { "Which snakes can this token manage?" }
                    label style=(row_style) {
                        input type="radio" name="snake_access" value="all" checked
                            style="width: 22px; height: 22px; flex: none;";
                        span { "All of my snakes" }
                    }
                    label style=(row_style) {
                        input type="radio" name="snake_access" value="selected"
                            style="width: 22px; height: 22px; flex: none;";
                        span { "Only the snakes I pick" }
                    }
                    @if !snakes.is_empty() {
                        ul style=(list_style) {
                            @for snake in snakes {
                                li {
                                    label style=(row_style) {
                                        input type="checkbox" name="snake_ids" value=(snake.battlesnake_id)
                                            style="width: 22px; height: 22px; flex: none;";
                                        span { (snake.name) }
                                    }
                                }
                            }
                        }
                    }
                    p class="help" {
                        "Applies to reading/changing snake URLs, editing, deleting, and entering "
                        "leaderboards. Doesn't limit starting or reading games, which work with "
                        "any of your snakes."
                    }
                }
            }
            button type="submit" class="btn" style="min-height: 44px; font-size: 16px;" {
                "Create token"
            }
        }
        script src=(crate::arena_assets::asset_url("snake-access-toggle.js")) {}
    }
}

fn token_card(token: &TokenSummary, snakes: &[Battlesnake], csrf: &str) -> Markup {
    let selected_names: Vec<&str> = snakes
        .iter()
        .filter(|snake| token.snake_ids.contains(&snake.battlesnake_id))
        .map(|snake| snake.name.as_str())
        .collect();
    let permissions = &token.permissions;
    html! {
        article class="section" aria-label=(token.token.name) data-testid="api-token" {
            div style="display: flex; align-items: center; gap: 12px; flex-wrap: wrap;" {
                h3 style="margin: 0; overflow-wrap: anywhere;" { (token.token.name) }
                span class="badge" { "created " (token.token.created_at.format("%b %d, %Y")) }
                span class="badge" {
                    @match token.token.last_used_at {
                        Some(used) => { "last used " (used.format("%b %d, %Y")) }
                        None => { "never used" }
                    }
                }
            }
            p style="margin: 10px 0 4px;" {
                @if permissions.is_empty() {
                    "No permissions."
                } @else {
                    @for (index, permission) in permissions.iter().enumerate() {
                        @if index > 0 { ", " }
                        code style="font-size: 13px;" { (permission.as_str()) }
                    }
                }
            }
            p class="help" style="margin: 0;" {
                @match token.token.snake_access {
                    SnakeAccess::All => { "All of your snakes" }
                    SnakeAccess::Selected => {
                        @if selected_names.is_empty() {
                            "No snakes"
                        } @else {
                            "Snakes: " (selected_names.join(", "))
                        }
                    }
                }
            }
            form method="post" style="margin-top: 12px;"
                action=(format!("{API_TOKENS_PATH}/{}/revoke", token.token.id)) {
                input type="hidden" name="csrf" value=(csrf);
                button type="submit" class="btn danger" style="min-height: 44px; font-size: 16px;" {
                    "Revoke"
                }
            }
        }
    }
}
