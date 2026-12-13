//! Settings → API tokens (DEV-2993): create (secret shown once), list,
//! revoke, cross-user isolation, and CSRF.

use axum::http::{StatusCode, header};
use sqlx::PgPool;
use uuid::Uuid;

use super::passkey_auth_tests::{Fx, body_string};
use crate::{
    models::api_token::{self, Permission, SnakeAccess},
    routes::test_support::{
        create_native_user_session, create_user_session, send_api, session_user_id,
    },
};

const PAGE: &str = "/settings/api-tokens";

/// The CSRF token the page renders for this session.
async fn page_csrf(fx: &Fx, session_id: Uuid) -> String {
    let body = body_string(fx.get(PAGE, session_id).await).await;
    extract_after(&body, r#"name="csrf""#).expect("page renders a CSRF token")
}

/// The 64-hex value of the first `value="..."` after `marker`.
fn extract_after(body: &str, marker: &str) -> Option<String> {
    let start = body.find(marker)? + marker.len();
    let rest = &body[start..];
    let rest = &rest[rest.find("value=\"")? + "value=\"".len()..];
    let value: String = rest.chars().take_while(|c| *c != '"').collect();
    (value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())).then_some(value)
}

/// The secret rendered in the creation banner's `<code>` element.
fn new_secret(body: &str) -> Option<String> {
    let start = body.find(r#"id="new-token-secret""#)?;
    let rest = &body[start..];
    let rest = &rest[rest.find('>')? + 1..];
    let value: String = rest
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    (value.len() == 64).then_some(value)
}

async fn active_token_count(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens WHERE user_id = $1 AND revoked_at IS NULL")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn is_revoked(pool: &PgPool, token_id: Uuid) -> bool {
    sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
        "SELECT revoked_at FROM api_tokens WHERE id = $1",
    )
    .bind(token_id)
    .fetch_one(pool)
    .await
    .unwrap()
    .is_some()
}

async fn create_snake(pool: &PgPool, user_id: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO battlesnakes (user_id, name, url)
         VALUES ($1, $2, 'https://snake.example') RETURNING battlesnake_id",
    )
    .bind(user_id)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn mint(pool: &PgPool, user_id: Uuid, name: &str) -> Uuid {
    api_token::create_api_token(
        pool,
        user_id,
        name,
        &[Permission::ProfileRead],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap()
    .token
    .id
}

/// POST the create form with the page's defaults (read-only, all snakes).
async fn create_default(fx: &Fx, session_id: Uuid, name: &str) -> axum::response::Response {
    let csrf = page_csrf(fx, session_id).await;
    fx.post_form(
        PAGE,
        session_id,
        &[
            ("csrf", &csrf),
            ("name", name),
            ("permissions", "profile.read"),
            ("permissions", "snakes.read"),
            ("permissions", "games.read"),
            ("snake_access", "all"),
        ],
    )
    .await
}

#[sqlx::test(migrations = "../migrations")]
async fn page_requires_sign_in(pool: PgPool) {
    let fx = Fx::new(pool);
    let response = fx.get_anonymous(PAGE).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = fx
        .post_form(PAGE, fx.anonymous_session().await, &[("name", "x")])
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "../migrations")]
async fn page_defaults_to_read_only_and_refuses_framing(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_native_user_session(fx.db(), "native-reader").await;

    let response = fx.get(PAGE, session_id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
    let body = body_string(response).await;

    for permission in ["profile.read", "snakes.read", "games.read"] {
        assert!(
            body.contains(&format!(r#"value="{permission}" checked"#)),
            "{permission} should be checked by default"
        );
    }
    for permission in [
        "email.read",
        "snake.url.read",
        "snakes.create",
        "games.create",
        "snake.url.write",
        "snake.delete",
        "tokens.manage",
    ] {
        assert!(body.contains(&format!(r#"value="{permission}""#)));
        assert!(
            !body.contains(&format!(r#"value="{permission}" checked"#)),
            "{permission} must not be checked by default"
        );
    }
    assert!(!body.contains(r#"value="admin""#), "admin is never offered");
    assert!(body.contains("You don't have any API tokens yet."));
}

/// Snake access only limits the per-snake permissions, so only those mark
/// themselves for the picker toggle; account-wide ones (games.create) don't.
#[sqlx::test(migrations = "../migrations")]
async fn snake_picker_is_tied_to_per_snake_permissions(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_native_user_session(fx.db(), "snake-scoper").await;

    let body = body_string(fx.get(PAGE, session_id).await).await;

    for permission in [
        "snake.url.read",
        "snake.url.write",
        "snake.edit",
        "snake.compete",
        "snake.delete",
    ] {
        assert!(
            body.contains(&format!(r#"value="{permission}" data-per-snake"#)),
            "{permission} should toggle the snake picker"
        );
    }
    for permission in [
        "profile.read",
        "snakes.read",
        "games.read",
        "email.read",
        "snakes.create",
        "games.create",
        "tokens.manage",
    ] {
        assert!(
            !body.contains(&format!(r#"value="{permission}" data-per-snake"#))
                && !body.contains(&format!(r#"value="{permission}" checked data-per-snake"#)),
            "{permission} is account-wide"
        );
    }
    assert!(body.contains(r#"id="snake-access""#));
    assert!(body.contains("Which snakes can this token manage?"));
    assert!(body.contains("Doesn't limit starting or reading games"));
    assert!(body.contains("/snake-access-toggle."));
}

#[sqlx::test(migrations = "../migrations")]
async fn settings_nav_links_to_the_page(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_native_user_session(fx.db(), "nav-user").await;
    let body = body_string(fx.get("/me", session_id).await).await;
    assert!(body.contains(r#"href="/settings/api-tokens""#), "{body}");
}

/// Native (passkey/email) and GitHub accounts both get a working token,
/// shown exactly once.
#[sqlx::test(migrations = "../migrations")]
async fn create_shows_the_secret_once_for_native_and_github_accounts(pool: PgPool) {
    let fx = Fx::new(pool);
    let native = create_native_user_session(fx.db(), "native-maker").await;
    let github = create_user_session(fx.db(), 4242, false).await;

    for session_id in [native, github] {
        let user_id = session_user_id(fx.db(), session_id).await;
        let response = create_default(&fx, session_id, "GIF exporter").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
        let body = body_string(response).await;

        let secret = new_secret(&body).expect("secret shown after creation");
        assert_eq!(body.matches(&secret).count(), 1, "secret rendered once");
        assert!(body.contains("you won't be able to see it again"));

        // The plaintext is never stored.
        let stored: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM api_tokens WHERE token_hash = $1)")
                .bind(&secret)
                .fetch_one(fx.db())
                .await
                .unwrap();
        assert!(!stored);

        // Read-only scope, all snakes.
        let tokens = api_token::list_user_tokens(fx.db(), user_id).await.unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].token.name, "GIF exporter");
        assert_eq!(
            tokens[0].permissions.iter().copied().collect::<Vec<_>>(),
            vec![
                Permission::ProfileRead,
                Permission::SnakesRead,
                Permission::GamesRead
            ]
        );
        assert_eq!(tokens[0].token.snake_access, SnakeAccess::All);

        // The token works against the API...
        let (status, _) = send_api(&fx.app, "GET", "/api/me", Some(&secret), None).await;
        assert_eq!(status, StatusCode::OK);
        // ...and is read-only.
        let (status, _) = send_api(&fx.app, "GET", "/api/tokens", Some(&secret), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Reloading the page lists the token but never the secret again.
        let body = body_string(fx.get(PAGE, session_id).await).await;
        assert!(body.contains("GIF exporter"));
        assert!(!body.contains(&secret));
        assert!(new_secret(&body).is_none());
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn create_rejects_invalid_requests_without_minting(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_native_user_session(fx.db(), "invalid-maker").await;
    let user_id = session_user_id(fx.db(), session_id).await;
    let other = create_native_user_session(fx.db(), "snake-owner").await;
    let foreign_snake =
        create_snake(fx.db(), session_user_id(fx.db(), other).await, "theirs").await;
    let foreign_snake = foreign_snake.to_string();
    let csrf = page_csrf(&fx, session_id).await;

    let cases: [&[(&str, &str)]; 4] = [
        // Blank name.
        &[("name", "  "), ("permissions", "profile.read")],
        // Admin is refused for non-admins.
        &[("name", "boss"), ("permissions", "admin")],
        // Unknown permission.
        &[("name", "typo"), ("permissions", "games.delete")],
        // Someone else's snake.
        &[
            ("name", "sneaky"),
            ("permissions", "snake.url.read"),
            ("snake_access", "selected"),
            ("snake_ids", &foreign_snake),
        ],
    ];
    for fields in cases {
        let mut form = vec![("csrf", csrf.as_str())];
        form.extend_from_slice(fields);
        let response = fx.post_form(PAGE, session_id, &form).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{fields:?}");
        assert_eq!(response.headers()[header::LOCATION], PAGE);
        assert!(
            fx.flash(session_id)
                .await
                .is_some_and(|flash| flash.starts_with("Couldn't create the token")),
            "{fields:?}"
        );
        assert!(new_secret(&body_string(response).await).is_none());
    }
    assert_eq!(active_token_count(fx.db(), user_id).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn create_with_selected_snakes_scopes_the_token(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_native_user_session(fx.db(), "picker").await;
    let user_id = session_user_id(fx.db(), session_id).await;
    let mine = create_snake(fx.db(), user_id, "mine").await;
    let _other_mine = create_snake(fx.db(), user_id, "also-mine").await;
    let csrf = page_csrf(&fx, session_id).await;

    let response = fx
        .post_form(
            PAGE,
            session_id,
            &[
                ("csrf", &csrf),
                ("name", "one snake"),
                ("permissions", "snake.url.read"),
                ("snake_access", "selected"),
                ("snake_ids", &mine.to_string()),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let tokens = api_token::list_user_tokens(fx.db(), user_id).await.unwrap();
    assert_eq!(tokens[0].token.snake_access, SnakeAccess::Selected);
    assert_eq!(
        tokens[0].snake_ids.iter().copied().collect::<Vec<_>>(),
        vec![mine]
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn revoke_removes_the_token(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_native_user_session(fx.db(), "revoker").await;
    let user_id = session_user_id(fx.db(), session_id).await;
    let token_id = mint(fx.db(), user_id, "old laptop").await;
    let csrf = page_csrf(&fx, session_id).await;

    let response = fx
        .post_form(
            &format!("{PAGE}/{token_id}/revoke"),
            session_id,
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], PAGE);
    assert!(is_revoked(fx.db(), token_id).await);
    assert!(
        fx.flash(session_id)
            .await
            .is_some_and(|flash| flash.contains("old laptop"))
    );

    // The list no longer has the token (the name still appears once, in the
    // flash rendered on this load).
    let body = body_string(fx.get(PAGE, session_id).await).await;
    assert!(!body.contains(r#"data-testid="api-token""#), "{body}");
    assert!(body.contains("You don't have any API tokens yet."));
}

#[sqlx::test(migrations = "../migrations")]
async fn users_cannot_see_or_revoke_other_users_tokens(pool: PgPool) {
    let fx = Fx::new(pool);
    let alice = create_native_user_session(fx.db(), "alice").await;
    let bob = create_user_session(fx.db(), 777, false).await;
    let alice_id = session_user_id(fx.db(), alice).await;
    let alices_token = mint(fx.db(), alice_id, "alice-secret-script").await;

    // Bob's page doesn't list Alice's token.
    let body = body_string(fx.get(PAGE, bob).await).await;
    assert!(!body.contains("alice-secret-script"));
    assert!(!body.contains(&alices_token.to_string()));

    // Bob can't revoke it, even with a valid CSRF token of his own: same 404
    // as an unknown id.
    let csrf = page_csrf(&fx, bob).await;
    let response = fx
        .post_form(
            &format!("{PAGE}/{alices_token}/revoke"),
            bob,
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = fx
        .post_form(
            &format!("{PAGE}/{}/revoke", Uuid::new_v4()),
            bob,
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!is_revoked(fx.db(), alices_token).await);

    // Alice still sees it.
    let body = body_string(fx.get(PAGE, alice).await).await;
    assert!(body.contains("alice-secret-script"));
}

#[sqlx::test(migrations = "../migrations")]
async fn create_and_revoke_require_a_valid_csrf_token(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_native_user_session(fx.db(), "csrf-target").await;
    let user_id = session_user_id(fx.db(), session_id).await;
    let token_id = mint(fx.db(), user_id, "keep me").await;

    // Another session of the SAME user, and another user entirely: their
    // tokens must not verify for this session.
    let same_user_other_session: Uuid =
        sqlx::query_scalar("INSERT INTO sessions (user_id) VALUES ($1) RETURNING session_id")
            .bind(user_id)
            .fetch_one(fx.db())
            .await
            .unwrap();
    let other_user = create_native_user_session(fx.db(), "csrf-attacker").await;
    let other_session_csrf = page_csrf(&fx, same_user_other_session).await;
    let other_user_csrf = page_csrf(&fx, other_user).await;
    let own_csrf = page_csrf(&fx, session_id).await;
    let mut tampered = own_csrf.clone();
    tampered.replace_range(0..1, if own_csrf.starts_with('0') { "1" } else { "0" });

    let bad_tokens: [Option<&str>; 5] = [
        None,
        Some(""),
        Some(&tampered),
        Some(&other_session_csrf),
        Some(&other_user_csrf),
    ];
    for csrf in bad_tokens {
        let mut create = vec![("name", "csrf"), ("permissions", "profile.read")];
        let mut revoke = vec![];
        if let Some(csrf) = csrf {
            create.push(("csrf", csrf));
            revoke.push(("csrf", csrf));
        }

        let response = fx.post_form(PAGE, session_id, &create).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{csrf:?}");
        assert!(new_secret(&body_string(response).await).is_none());

        let response = fx
            .post_form(&format!("{PAGE}/{token_id}/revoke"), session_id, &revoke)
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{csrf:?}");
    }

    assert_eq!(active_token_count(fx.db(), user_id).await, 1);
    assert!(!is_revoked(fx.db(), token_id).await);
}
