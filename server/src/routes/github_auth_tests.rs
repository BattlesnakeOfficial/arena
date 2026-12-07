//! The CLI login callback must never put the minted API token secret in a
//! URL. The token page renders as the callback's own 200 response (marked
//! `no-store`), the old `/auth/cli-token` route is gone, and replaying the
//! callback (refresh/back) fails the OAuth state check instead of re-showing
//! or re-minting a token.

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

use crate::{
    github::auth::GitHubOAuthConfig,
    models::session::{self, SESSION_COOKIE_NAME},
    routes::test_support::{create_user_session, signed_session_cookie},
    state::AppState,
};

const MOCK_GITHUB_ID: i64 = 424242;

/// Static GitHub endpoints on a wiremock server: token exchange and user
/// fetch. Both live under the server root; the callback only ever hits
/// `token_url` and `{api_url}/user`.
async fn github_mocks() -> MockServer {
    github_mocks_with_login("cli-login").await
}

/// Same, with a configurable GitHub login (the reserved-name tests use
/// `Support` — a name no seeded user holds, so the refusal can only come
/// from the reserved check, not the unique index).
async fn github_mocks_with_login(login: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "mock_token_xyz",
            "token_type": "bearer",
            "scope": "",
        })))
        .mount(&server)
        .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": MOCK_GITHUB_ID,
            "login": login,
            "name": "CLI User",
            "email": null,
            "avatar_url": "https://example.com/a.png",
        })))
        .mount(&server)
        .await;
    server
}

struct Fixture {
    state: AppState,
    session_id: Uuid,
    app: axum::Router,
}

impl Fixture {
    /// Real router plus an anonymous session primed with the OAuth state.
    /// `is_cli` picks the CLI or web login branch.
    async fn new(pool: PgPool, github: &MockServer, is_cli: bool) -> Self {
        let state = Self::state(pool.clone(), github);
        let session = session::create_session(&pool).await.unwrap();
        let session_id = session.session_id;
        session::set_github_oauth_state_with_cli(
            &pool,
            session_id,
            "test-state".to_string(),
            is_cli,
        )
        .await
        .unwrap();

        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        Self {
            state,
            session_id,
            app,
        }
    }

    fn state(pool: PgPool, github: &MockServer) -> AppState {
        let mut state = AppState::test_from_pool(pool);
        // test_from_pool builds a uniquely-owned Arc<AppConfig>, so get_mut
        // succeeds (precedent: snake_health_sweeper tests).
        let config = std::sync::Arc::get_mut(&mut state.config).expect("unique config Arc");
        config.github = Some(GitHubOAuthConfig {
            client_id: "client".into(),
            client_secret: "secret".into(),
            redirect_uri: "https://arena.example/auth/github/callback".into(),
            oauth_url: format!("{}/authorize", github.uri()),
            token_url: format!("{}/login/oauth/access_token", github.uri()),
            api_url: github.uri(),
        });
        state
    }

    /// Signed-in native link target; tests prime ceremony state explicitly.
    async fn new_signed_in(pool: PgPool, github: &MockServer) -> (Self, Uuid) {
        let state = Self::state(pool.clone(), github);
        let session_id = super::test_support::create_native_user_session(&pool, "link-user").await;
        let uid = super::test_support::session_user_id(&pool, session_id).await;
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        (
            Self {
                state,
                session_id,
                app,
            },
            uid,
        )
    }

    fn link_start_request(&self) -> Request<Body> {
        Request::post("/settings/security/github/link")
            .header(
                header::COOKIE,
                format!(
                    "{}={}",
                    SESSION_COOKIE_NAME,
                    signed_session_cookie(&self.state, self.session_id)
                ),
            )
            .body(Body::empty())
            .unwrap()
    }

    fn callback_request(&self) -> Request<Body> {
        Request::get("/auth/github/callback?code=mock_code_1&state=test-state")
            .header(
                header::COOKIE,
                format!(
                    "{}={}",
                    SESSION_COOKIE_NAME,
                    signed_session_cookie(&self.state, self.session_id)
                ),
            )
            .body(Body::empty())
            .unwrap()
    }
}

/// All maximal runs of exactly 64 ASCII hex characters in `body`.
///
/// The token secret is a 64-hex string bracketed by HTML tag characters in
/// the token box, so it appears as exactly one such run. Everything else on
/// the page (CSS colors, UUIDs, timestamps) is too short or hex-broken.
fn hex_runs(body: &str) -> Vec<&str> {
    body.split(|c: char| !c.is_ascii_hexdigit())
        .filter(|run| run.len() == 64)
        .collect()
}

async fn body_string(response: axum::response::Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[sqlx::test(migrations = "../migrations")]
async fn cli_callback_renders_token_page_without_url_secret(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, true).await;

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers().get(header::LOCATION).is_none(),
        "token must never travel in a redirect URL"
    );
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");

    let body = body_string(response).await;
    assert!(body.contains("CLI Authentication Successful"), "{body}");
    assert!(body.contains("only be shown once"), "{body}");
    assert!(!body.contains("/auth/cli-token"), "{body}");
    // The nav renders logged in: the inline PageFactory carries the user.
    assert!(body.contains("cli-login"), "{body}");

    let runs = hex_runs(&body);
    assert_eq!(
        runs.len(),
        1,
        "expected exactly the token secret in the page: {runs:?}"
    );
    let secret = runs[0];

    // The shown secret is the freshly minted, valid token.
    let user_id: Uuid = sqlx::query_scalar!(
        "SELECT user_id FROM github_identities WHERE github_id = $1",
        MOCK_GITHUB_ID
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let validated = crate::models::api_token::authenticate_token(&pool, secret)
        .await
        .unwrap();
    let (validated_user, validated_permissions) = validated
        .map(|auth| (Some(auth.user_id), auth.permissions.len()))
        .unwrap_or((None, 0));
    assert_eq!(validated_user, Some(user_id));
    // CLI tokens are full-power: all 12 non-admin permissions (the fixture
    // user is not an admin).
    assert_eq!(validated_permissions, 12);
}

#[sqlx::test(migrations = "../migrations")]
async fn cli_callback_refresh_does_not_regrant(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, true).await;

    let first = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);

    // Refreshing the callback re-submits code+state; the state was cleared
    // by the first request, so this must fail without minting or showing a
    // token.
    let replay = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    let body = body_string(replay).await;
    assert!(
        hex_runs(&body).is_empty(),
        "no token secret may appear on refresh: {body}"
    );

    // Exactly one token was ever minted.
    let tokens = sqlx::query_scalar!("SELECT COUNT(*) FROM api_tokens WHERE name = 'arena-cli'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tokens, Some(1));
}

#[sqlx::test(migrations = "../migrations")]
async fn cli_token_route_is_gone(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool, &github, true).await;

    let response = fx
        .app
        .clone()
        .oneshot(
            Request::get("/auth/cli-token?token=abc123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// DEV-2185: login rotates the session — new id, old row deleted, fresh
/// 30-day cookie re-issued on the response, saved post-login redirect
/// carried, form draft deliberately NOT carried.
#[sqlx::test(migrations = "../migrations")]
async fn web_login_rotates_session_and_reissues_cookie(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, false).await;

    // Park state on the OLD session: a saved redirect plus a sentinel form
    // draft (nothing clears it before login, so its absence on the new row
    // pins rotation's own omission).
    session::set_post_login_redirect(&pool, fx.session_id, "/welcome-back".to_string())
        .await
        .unwrap();
    session::set_error_flash_with_form_data(
        &pool,
        fx.session_id,
        "validation failed".to_string(),
        serde_json::json!({"name": "sentinel"}),
    )
    .await
    .unwrap();

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();

    // The redirect was carried by rotation and consumed by the callback.
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/welcome-back");

    // Find the rotated row.
    let new_session_id: Uuid = sqlx::query_scalar!(
        "SELECT s.session_id FROM sessions s
         JOIN github_identities gi ON gi.user_id = s.user_id
         WHERE gi.github_id = $1
         ORDER BY s.created_at DESC
         LIMIT 1",
        MOCK_GITHUB_ID
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_ne!(new_session_id, fx.session_id, "login must rotate the id");

    let rotated = session::get_active_session_by_id(&pool, new_session_id)
        .await
        .unwrap()
        .expect("rotated session exists");
    assert!(rotated.user_id.is_some());
    assert!(rotated.expires_at > chrono::Utc::now() + chrono::Duration::days(29));
    let rotated_row = sqlx::query!(
        "SELECT post_login_redirect::text, pending_form_data::jsonb FROM sessions WHERE session_id = $1",
        new_session_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        rotated_row.post_login_redirect.is_none(),
        "redirect consumed by the callback: {:?}",
        rotated_row.post_login_redirect
    );
    assert!(
        rotated_row.pending_form_data.is_none(),
        "form draft must NOT carry across rotation"
    );

    // The old row is gone.
    let old: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM sessions WHERE session_id = $1"#,
        fx.session_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(old, 0);

    // A fresh cookie naming the new session rides the response.
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("session Set-Cookie on login");
    assert!(set_cookie.starts_with("arena_session_id="), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=2592000"), "{set_cookie}");
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
    let parsed = tower_cookies::Cookie::parse(set_cookie.to_string()).unwrap();
    let cookies = tower_cookies::Cookies::default();
    // The Set-Cookie value is ALREADY encrypted by the server. Add it to
    // the plain jar so it is stored as-is; only the private `.get` below
    // decrypts. (Going through `private(...).add` would encrypt it a
    // second time and the read would return ciphertext — PR review r1.)
    cookies.add(parsed);
    let decoded = cookies
        .private(&fx.state.cookie_key.0)
        .get(SESSION_COOKIE_NAME)
        .expect("decodable signed cookie");
    assert_eq!(decoded.value(), new_session_id.to_string());

    // The rotation actually logged the browser in: /me renders the mock
    // user's login when driven with the new session id.
    let cookie = signed_session_cookie(&fx.state, new_session_id);
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::get("/me")
                .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(body.contains("cli-login"), "{body}");
}

/// DEV-2185: a failed sign-out must not show "You have been logged out".
/// The trigger scopes the failure to the sign-out transition ONLY
/// (user_id -> NULL): set_flash_message is also an UPDATE on sessions and
/// must keep working — that's what makes this test discriminate.
#[sqlx::test(migrations = "../migrations")]
async fn logout_failure_logs_and_shows_no_success_flash(pool: PgPool) {
    let state = AppState::test_from_pool(pool.clone());
    let app = crate::routes::routes(state.clone())
        .expect("asset router")
        .into_router();
    let session_id = create_user_session(&pool, 424243, false).await;
    let cookie = signed_session_cookie(&state, session_id);

    sqlx::query!(
        "CREATE FUNCTION sessions_signout_boom() RETURNS trigger
         LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''boom''; END'"
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query!(
        "CREATE TRIGGER fail_sessions_signout BEFORE UPDATE ON sessions
         FOR EACH ROW
         WHEN (OLD.user_id IS NOT NULL AND NEW.user_id IS NULL)
         EXECUTE FUNCTION sessions_signout_boom()"
    )
    .execute(&pool)
    .await
    .unwrap();

    let response = app
        .clone()
        .oneshot(
            Request::get("/auth/logout")
                .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");

    // Sign-out really failed, and no success flash was written.
    let failed = sqlx::query!(
        "SELECT user_id::uuid, flash_message FROM sessions WHERE session_id = $1",
        session_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        failed.user_id.is_some(),
        "sign-out failed, user must still be attached"
    );
    assert_eq!(
        failed.flash_message, None,
        "no 'You have been logged out' flash on failure"
    );
}

/// DEV-2185 happy-path sibling: a successful logout clears the user, the
/// form draft, and writes the flash.
#[sqlx::test(migrations = "../migrations")]
async fn logout_success_writes_flash(pool: PgPool) {
    let state = AppState::test_from_pool(pool.clone());
    let app = crate::routes::routes(state.clone())
        .expect("asset router")
        .into_router();
    let session_id = create_user_session(&pool, 424244, false).await;
    let cookie = signed_session_cookie(&state, session_id);

    let response = app
        .clone()
        .oneshot(
            Request::get("/auth/logout")
                .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");

    let logged_out = sqlx::query!(
        "SELECT user_id::uuid, flash_message, pending_form_data::jsonb FROM sessions WHERE session_id = $1",
        session_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(logged_out.user_id.is_none());
    assert_eq!(
        logged_out.flash_message.as_deref(),
        Some("You have been logged out")
    );
    assert!(logged_out.pending_form_data.is_none());
}

#[sqlx::test(migrations = "../migrations")]
async fn web_callback_still_redirects_home(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, false).await;

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");

    // Web login mints no arena-cli token.
    let tokens = sqlx::query_scalar!("SELECT COUNT(*) FROM api_tokens WHERE name = 'arena-cli'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tokens, Some(0));
}

/// DEV-2061: the `user_authenticated` event carries `new_user` — `true` on
/// the first callback for a GitHub identity (INSERT path: created_at ==
/// updated_at), `false` on the second (the UPDATE trigger has since moved
/// updated_at). Asserted through the shared global capture, filtered by
/// the user's id.
#[sqlx::test(migrations = "../migrations")]
async fn user_authenticated_event_carries_new_user(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let github = github_mocks().await;

    // First callback: fresh user.
    let fx = Fixture::new(pool.clone(), &github, false).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let user_id: Uuid = sqlx::query_scalar!(
        "SELECT user_id FROM github_identities WHERE github_id = $1",
        MOCK_GITHUB_ID
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let events = capture.events("user_authenticated", user_id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].get("new_user").map(String::as_str),
        Some("true"),
        "{events:?}"
    );
    assert_eq!(events[0].get("auth_type").map(String::as_str), Some("web"));
    assert!(!events[0].contains_key("github_login"));

    // Second callback for the same GitHub identity: a fresh session+state,
    // but an existing user.
    let fx2 = Fixture::new(pool.clone(), &github, false).await;
    let response = fx2
        .app
        .clone()
        .oneshot(fx2.callback_request())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let events = capture.events("user_authenticated", user_id);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(
        events[1].get("new_user").map(String::as_str),
        Some("false"),
        "{events:?}"
    );
    assert_eq!(events[1].get("auth_type").map(String::as_str), Some("web"));
    assert!(!events[1].contains_key("github_login"));
}

#[sqlx::test(migrations = "../migrations")]
async fn github_callback_auto_claim_emits_play_claim_event(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, false).await;

    let imported_account_id: Uuid = sqlx::query_scalar!(
        "INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, github_uid)
         VALUES ('github-auto-claim', 'github-auto-claim', 'play-auto@example.com', 'play-auto', $1)
         RETURNING imported_account_id",
        MOCK_GITHUB_ID,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query!(
        "INSERT INTO imported_snakes (imported_account_id, play_snake_id, name, url)
         VALUES ($1, 'github-auto-snake', 'Auto Snake', 'https://example.com/snake')",
        imported_account_id,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query!(
        "INSERT INTO imported_grants (imported_account_id, customization_type, slug)
         VALUES ($1, 'head', 'alligator')",
        imported_account_id,
    )
    .execute(&pool)
    .await
    .unwrap();

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let user_id: Uuid = sqlx::query_scalar!(
        "SELECT user_id FROM github_identities WHERE github_id = $1",
        MOCK_GITHUB_ID,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let claimed_by: Option<Uuid> = sqlx::query_scalar!(
        "SELECT claimed_by_user_id FROM imported_accounts WHERE imported_account_id = $1",
        imported_account_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(claimed_by, Some(user_id));

    let events = capture.events("play_claim_succeeded", user_id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].get("snakes").map(String::as_str), Some("1"));
    assert_eq!(events[0].get("grants").map(String::as_str), Some("1"));
    assert!(!events[0].contains_key("play_username"));
}

/// A user already holding `username` (no GitHub identity linked).
async fn seed_user_with_username(pool: &PgPool, username: &str) -> Uuid {
    sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ($1)
         RETURNING user_id",
        username,
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn flash_of(pool: &PgPool, session_id: Uuid) -> Option<String> {
    sqlx::query_scalar!(
        "SELECT flash_message FROM sessions WHERE session_id = $1",
        session_id,
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn count_users(pool: &PgPool) -> i64 {
    sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: i64" FROM users"#)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count_api_tokens(pool: &PgPool) -> i64 {
    sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: i64" FROM api_tokens"#)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count_cli_tokens(pool: &PgPool) -> i64 {
    sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM api_tokens WHERE name = 'arena-cli'"#
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../migrations")]
async fn first_login_creates_user_and_identity_named_after_the_login(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, false).await;

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let identity = sqlx::query!(
        "SELECT u.username, gi.github_login, gi.github_avatar_url
         FROM github_identities gi JOIN users u ON u.user_id = gi.user_id
         WHERE gi.github_id = $1",
        MOCK_GITHUB_ID,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(identity.username, "cli-login");
    assert_eq!(identity.github_login, "cli-login");
    assert_eq!(
        identity.github_avatar_url.as_deref(),
        Some("https://example.com/a.png")
    );
    assert_eq!(count_users(&pool).await, 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn returning_login_refreshes_identity_but_never_renames_the_user(pool: PgPool) {
    let github = github_mocks().await;
    // The arena user already exists under a different handle, linked to the
    // mock GitHub account whose login has since changed to `cli-login`.
    let user_id = seed_user_with_username(&pool, "old-handle").await;
    sqlx::query!(
        "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, 'old-handle')",
        user_id,
        MOCK_GITHUB_ID,
    )
    .execute(&pool)
    .await
    .unwrap();

    let fx = Fixture::new(pool.clone(), &github, false).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let username: String =
        sqlx::query_scalar!("SELECT username FROM users WHERE user_id = $1", user_id,)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        username, "old-handle",
        "decision 5: GitHub renames never rename"
    );
    let identity_login: String = sqlx::query_scalar!(
        "SELECT github_login FROM github_identities WHERE user_id = $1",
        user_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(identity_login, "cli-login");
    assert_eq!(count_users(&pool).await, 1);
}

/// Shared assertions for an anonymous login whose GitHub login collides
/// with an existing arena username (DEV-2852): instead of today's flat
/// refusal, the verified identity is stashed on the session and the
/// browser is sent to the pick-a-username prompt. The stash carries the
/// CLI bit even though the callback already reset the session row's flag.
async fn assert_username_taken_stash(pool: &PgPool, is_cli: bool) {
    let github = github_mocks().await;
    seed_user_with_username(pool, "CLI-Login").await;
    let fx = Fixture::new(pool.clone(), &github, is_cli).await;

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/auth/github/username"
    );
    // No flash on the stash-redirect (the prompt page carries the context).
    assert_eq!(flash_of(pool, fx.session_id).await, None);

    let pending: serde_json::Value = sqlx::query_scalar!(
        "SELECT pending_github_signup FROM sessions WHERE session_id = $1",
        fx.session_id,
    )
    .fetch_one(pool)
    .await
    .unwrap()
    .unwrap_or(serde_json::Value::Null);
    assert_eq!(
        pending["github_id"].as_i64(),
        Some(MOCK_GITHUB_ID),
        "{pending}"
    );
    assert_eq!(
        pending["github_login"].as_str(),
        Some("cli-login"),
        "{pending}"
    );
    assert_eq!(
        pending["is_cli_auth"].as_bool(),
        Some(is_cli),
        "the CLI bit must ride the stash: {pending}"
    );
    // ...even though the session row's own flag was reset by the callback.
    let session_cli: bool = sqlx::query_scalar!(
        "SELECT is_cli_auth FROM sessions WHERE session_id = $1",
        fx.session_id,
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!session_cli);

    let identities = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM github_identities WHERE github_id = $1"#,
        MOCK_GITHUB_ID,
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(identities, 0);
    // Only the seeded `CLI-Login` holder exists: no user was created.
    assert_eq!(count_users(pool).await, 1);
    // No token minted: the collision itself mints nothing (pre-prompt).
    assert_eq!(count_api_tokens(pool).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn web_login_whose_username_is_taken_redirects_to_the_prompt(pool: PgPool) {
    assert_username_taken_stash(&pool, false).await;
}

#[sqlx::test(migrations = "../migrations")]
async fn cli_login_whose_username_is_taken_mints_no_token(pool: PgPool) {
    assert_username_taken_stash(&pool, true).await;
}

impl Fixture {
    /// A request to the prompt with this fixture's session cookie.
    fn prompt_request(&self, method: &str, body: Option<String>) -> Request<Body> {
        let builder = Request::builder()
            .method(method)
            .uri("/auth/github/username")
            .header(
                header::COOKIE,
                format!(
                    "{}={}",
                    SESSION_COOKIE_NAME,
                    signed_session_cookie(&self.state, self.session_id)
                ),
            );
        match body {
            Some(body) => builder
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        }
    }
}

/// Drive the callback that stashes a pending (anonymous session), and
/// return the fixture.
async fn colliding_fixture(pool: &PgPool, github: &MockServer, is_cli: bool) -> Fixture {
    seed_user_with_username(pool, "CLI-Login").await;
    let fx = Fixture::new(pool.clone(), github, is_cli).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(
        response.headers()[header::LOCATION],
        "/auth/github/username"
    );
    fx
}

#[sqlx::test(migrations = "../migrations")]
async fn github_username_prompt_completes_signup(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let github = github_mocks().await;
    let fx = colliding_fixture(&pool, &github, false).await;

    // The prompt page names the colliding GitHub login and carries the form.
    let get = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("GET", None))
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    let body = body_string(get).await;
    assert!(body.contains("cli-login"), "{body}");
    assert!(body.contains(r#"action="/auth/github/username""#), "{body}");

    let post = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("POST", Some("username=fresh-handle".into())))
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::SEE_OTHER);
    assert_eq!(post.headers()[header::LOCATION], "/");

    // The user exists under the chosen name; the identity kept the login.
    let user_id: Uuid =
        sqlx::query_scalar!("SELECT user_id FROM users WHERE username = 'fresh-handle'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let identity = sqlx::query!(
        "SELECT github_login, user_id FROM github_identities WHERE github_id = $1",
        MOCK_GITHUB_ID,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(identity.github_login, "cli-login");
    assert_eq!(identity.user_id, user_id);

    // The session rotated and is signed in as the new user.
    assert!(
        sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM sessions WHERE session_id = $1"#,
            fx.session_id,
        )
        .fetch_one(&pool)
        .await
        .unwrap()
            == 0,
        "the prompt POST must rotate the session"
    );
    let new_session: Uuid = sqlx::query_scalar!(
        "SELECT session_id FROM sessions WHERE user_id = $1 LIMIT 1",
        user_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let events = capture.events("user_authenticated", user_id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].get("new_user").map(String::as_str), Some("true"));
    assert_eq!(events[0].get("method").map(String::as_str), Some("github"));
    assert_eq!(events[0].get("auth_type").map(String::as_str), Some("web"));

    // Web ceremony: no CLI token.
    assert_eq!(count_cli_tokens(&pool).await, 0);
    // The rotated session renders the user's /me.
    let cookie = signed_session_cookie(&fx.state, new_session);
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::get("/me")
                .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(body.contains("fresh-handle"), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn github_username_prompt_completes_cli_login_and_mints_the_token(pool: PgPool) {
    let github = github_mocks().await;
    let fx = colliding_fixture(&pool, &github, true).await;

    // The pending carries the CLI bit (asserted by the stash test); this
    // test proves it survives into the completion: the POST renders the
    // token page as its OWN 200 response — without the bit, the POST would
    // 303-home and the CLI would hang.
    let post = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("POST", Some("username=fresh-handle".into())))
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::OK);
    assert!(post.headers().get(header::LOCATION).is_none());
    assert_eq!(post.headers()[header::CACHE_CONTROL], "no-store");
    let body = body_string(post).await;
    assert!(body.contains("CLI Authentication Successful"), "{body}");

    let runs = hex_runs(&body);
    assert_eq!(runs.len(), 1, "{runs:?}");
    let secret = runs[0];

    let user_id: Uuid =
        sqlx::query_scalar!("SELECT user_id FROM users WHERE username = 'fresh-handle'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let auth = crate::models::api_token::authenticate_token(&pool, secret)
        .await
        .unwrap()
        .expect("minted token authenticates");
    assert_eq!(auth.user_id, user_id);

    let tokens: i64 = count_cli_tokens(&pool).await;
    assert_eq!(tokens, 1);

    // The old session row is gone (rotated away) and the new one is signed
    // in as the new user.
    assert!(
        sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM sessions WHERE session_id = $1"#,
            fx.session_id,
        )
        .fetch_one(&pool)
        .await
        .unwrap()
            == 0
    );
    let rotated = sqlx::query!(
        "SELECT session_id, pending_github_signup FROM sessions WHERE user_id = $1 LIMIT 1",
        user_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        rotated.pending_github_signup.is_none(),
        "the rotated session carries no pending"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn github_username_prompt_rejects_taken_and_invalid(pool: PgPool) {
    let github = github_mocks().await;
    let fx = colliding_fixture(&pool, &github, false).await;

    // A taken name (case-variant of the seeded user): back to the prompt,
    // flash names the tried name, pending is RESTORED so the user retries.
    let post = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("POST", Some("username=CLI-Login".into())))
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::SEE_OTHER);
    assert_eq!(post.headers()[header::LOCATION], "/auth/github/username");
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert_eq!(flash, "That username is taken — pick another.");
    assert_eq!(count_users(&pool).await, 1);
    assert_eq!(
        pending_of(&pool, fx.session_id).await["github_id"].as_i64(),
        Some(MOCK_GITHUB_ID)
    );

    // A reserved name: same shape.
    let post = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("POST", Some("username=admin".into())))
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::SEE_OTHER);
    assert_eq!(post.headers()[header::LOCATION], "/auth/github/username");
    assert_eq!(
        flash_of(&pool, fx.session_id).await.as_deref(),
        Some("That username is reserved.")
    );
    assert_eq!(
        pending_of(&pool, fx.session_id).await["github_id"].as_i64(),
        Some(MOCK_GITHUB_ID),
        "validation failures re-store the pending"
    );
    assert_eq!(count_users(&pool).await, 1);

    // A fresh session with no pending: expired flash + /login.
    let fresh = session::create_session(&pool).await.unwrap();
    let state = fx.state.clone();
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/auth/github/username")
                .header(
                    header::COOKIE,
                    format!(
                        "{SESSION_COOKIE_NAME}={}",
                        signed_session_cookie(&state, fresh.session_id)
                    ),
                )
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("username=fresh-handle"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert_eq!(
        flash_of(&pool, fresh.session_id).await.as_deref(),
        Some("Your GitHub signup expired — start again from the sign-in page.")
    );
    assert_eq!(count_users(&pool).await, 1);
}

/// The account-switch guard: a pending stashed for an anonymous visitor
/// must not be consumable after a DIFFERENT user logs into that same
/// browser session (arena logout only disassociates; the session id
/// survives).
#[sqlx::test(migrations = "../migrations")]
async fn github_username_prompt_refuses_signed_in_sessions(pool: PgPool) {
    let github = github_mocks().await;
    let fx = colliding_fixture(&pool, &github, false).await;

    let other = seed_user_with_username(&pool, "Other-User").await;
    sqlx::query!(
        "UPDATE sessions SET user_id = $1 WHERE session_id = $2",
        other,
        fx.session_id,
    )
    .execute(&pool)
    .await
    .unwrap();

    let post = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("POST", Some("username=fresh-handle".into())))
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::SEE_OTHER);
    assert_eq!(post.headers()[header::LOCATION], "/");
    // Nothing was created: the seeded CLI-Login holder and Other-User only.
    assert_eq!(count_users(&pool).await, 2);
    assert_eq!(github_identities_of(&pool, MOCK_GITHUB_ID).await, 0);
}

/// Signed-in users keep today's flash refusal — no prompt, no stash, no
/// second account mid-session.
#[sqlx::test(migrations = "../migrations")]
async fn signed_in_user_colliding_with_own_username_keeps_the_flash_refusal(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, false).await;
    // Sign the fixture's session in as a user whose username collides with
    // the mock GitHub login ("cli-login").
    let colliding = seed_user_with_username(&pool, "Cli-Login").await;
    sqlx::query!(
        "UPDATE sessions SET user_id = $1 WHERE session_id = $2",
        colliding,
        fx.session_id,
    )
    .execute(&pool)
    .await
    .unwrap();

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
    let flash = flash_of(&pool, fx.session_id).await.unwrap_or_default();
    assert!(flash.contains("isn't available"), "flash: {flash:?}");
    assert!(flash.contains("cli-login"), "flash: {flash:?}");

    // No pending was stashed, and no rows were created.
    assert_eq!(
        pending_of(&pool, fx.session_id).await,
        serde_json::Value::Null
    );
    assert_eq!(github_identities_of(&pool, MOCK_GITHUB_ID).await, 0);
    assert_eq!(count_users(&pool).await, 1);
}

async fn pending_of(pool: &PgPool, session_id: Uuid) -> serde_json::Value {
    sqlx::query_scalar!(
        "SELECT pending_github_signup FROM sessions WHERE session_id = $1",
        session_id,
    )
    .fetch_one(pool)
    .await
    .unwrap()
    .unwrap_or(serde_json::Value::Null)
}

async fn github_identities_of(pool: &PgPool, github_id: i64) -> i64 {
    sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM github_identities WHERE github_id = $1"#,
        github_id,
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Reserved names (DEV-2852 round-1 follow-up): a brand-new GitHub signup
/// whose login IS a reserved name — even though NO user holds that name —
/// is sent to the pick-a-username prompt instead of being created. Mixed
/// case (`Support`) proves the check is case-insensitive, and no seeded
/// user means the refusal can only come from the reserved check, never
/// the unique index.
#[sqlx::test(migrations = "../migrations")]
async fn github_login_that_is_reserved_redirects_to_the_prompt(pool: PgPool) {
    let github = github_mocks_with_login("Support").await;
    let fx = Fixture::new(pool.clone(), &github, false).await;

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/auth/github/username"
    );

    // No user row was created, and the pending is stashed.
    assert_eq!(count_users(&pool).await, 0);
    assert_eq!(github_identities_of(&pool, MOCK_GITHUB_ID).await, 0);
    let pending = pending_of(&pool, fx.session_id).await;
    assert_eq!(
        pending["github_login"].as_str(),
        Some("Support"),
        "{pending}"
    );
    assert_eq!(
        pending["github_id"].as_i64(),
        Some(MOCK_GITHUB_ID),
        "{pending}"
    );

    // The prompt page names the GitHub login and the new copy.
    let get = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("GET", None))
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    let body = body_string(get).await;
    assert!(body.contains("Support"), "{body}");
    assert!(body.contains("isn't available on Battlesnake"), "{body}");
}

/// Completing the reserved-name prompt with a normal name creates the
/// user under that name, with the GitHub identity attached.
#[sqlx::test(migrations = "../migrations")]
async fn reserved_login_prompt_completes_with_a_normal_name(pool: PgPool) {
    let github = github_mocks_with_login("Support").await;
    let fx = Fixture::new(pool.clone(), &github, false).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(
        response.headers()[header::LOCATION],
        "/auth/github/username"
    );

    let post = fx
        .app
        .clone()
        .oneshot(fx.prompt_request("POST", Some("username=support-fan".into())))
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::SEE_OTHER);
    assert_eq!(post.headers()[header::LOCATION], "/");

    let user_id: Uuid = sqlx::query_scalar!(
        "SELECT user_id FROM users WHERE username = $1",
        "support-fan"
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let identity = sqlx::query!(
        "SELECT github_login, user_id FROM github_identities WHERE github_id = $1",
        MOCK_GITHUB_ID,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(identity.github_login, "Support");
    assert_eq!(identity.user_id, user_id);
    assert_eq!(count_users(&pool).await, 1);
}

/// A pre-list account whose arena user already holds a reserved name
/// (direct DB insert: username `staff` plus the identity row — the shape
/// a pre-list account would have) still logs in normally: the identity
/// lookup wins before the reserved check can run.
#[sqlx::test(migrations = "../migrations")]
async fn existing_reserved_named_user_still_logs_in(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, false).await;

    let legacy = seed_user_with_username(&pool, "staff").await;
    sqlx::query!(
        "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, 'cli-login')",
        legacy,
        MOCK_GITHUB_ID,
    )
    .execute(&pool)
    .await
    .unwrap();

    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
    assert_eq!(count_users(&pool).await, 1);
    let username: String =
        sqlx::query_scalar!("SELECT username FROM users WHERE user_id = $1", legacy,)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(username, "staff");
}

async fn prime_link(pool: &PgPool, fx: &Fixture) {
    session::set_github_oauth_state_for_link(pool, fx.session_id, "test-state".into())
        .await
        .unwrap();
}

async fn link_email(pool: &PgPool, uid: Uuid) {
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        uid,
        "link@example.com"
    )
    .execute(pool)
    .await
    .unwrap();
}

fn assert_link_redirect(response: &axum::response::Response) {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/settings/security");
}

#[sqlx::test(migrations = "../migrations")]
async fn link_callback_attaches_the_identity_without_logging_in(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let github = github_mocks().await;
    let (fx, uid) = Fixture::new_signed_in(pool.clone(), &github).await;
    link_email(&pool, uid).await;
    prime_link(&pool, &fx).await;
    let before = count_users(&pool).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_link_redirect(&response);
    let identity = crate::models::github_identity::get_by_user_id(&pool, uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(identity.user_id, uid);
    assert_eq!(identity.github_id, MOCK_GITHUB_ID);
    assert_eq!(identity.github_login, "cli-login");
    assert_eq!(count_users(&pool).await, before);
    let session = session::get_active_session_by_id(&pool, fx.session_id)
        .await
        .unwrap()
        .expect("same live session");
    assert_eq!(session.user_id, Some(uid));
    assert!(session.github_oauth_state.is_none());
    assert!(!session.github_link_intent);
    assert!(!session.is_cli_auth);
    let flash = session.flash_message.unwrap();
    assert!(flash.contains("GitHub linked"), "{flash}");
    assert!(!flash.contains("Successfully logged in"), "{flash}");
    assert!(capture.events("user_authenticated", uid).is_empty());
    assert_eq!(count_api_tokens(&pool).await, 0);
    let row = sqlx::query!(
        "SELECT e.text, e.recipient_override
         FROM notifications n JOIN notification_emails e USING (notification_id)
         WHERE n.user_id = $1 AND n.kind = 'security_github_linked'",
        uid,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.recipient_override.as_deref(), Some("link@example.com"));
    assert!(
        row.text
            .as_deref()
            .is_some_and(|text| text.contains("@cli-login")),
        "{:?}",
        row.text
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn link_callback_refuses_a_github_id_owned_by_another_user(pool: PgPool) {
    let github = github_mocks().await;
    let owner = super::test_support::create_user(&pool, MOCK_GITHUB_ID, false).await;
    let original = crate::models::github_identity::get_by_user_id(&pool, owner)
        .await
        .unwrap()
        .unwrap();
    let (fx, uid) = Fixture::new_signed_in(pool.clone(), &github).await;
    link_email(&pool, uid).await;
    prime_link(&pool, &fx).await;
    let before = count_users(&pool).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_link_redirect(&response);
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("already linked to another"), "{flash}");
    assert!(!flash.contains("GitHub linked —"), "{flash}");
    assert!(
        !flash.contains(&format!("test-user-{MOCK_GITHUB_ID}")),
        "{flash}"
    );
    assert!(
        crate::models::github_identity::get_by_user_id(&pool, uid)
            .await
            .unwrap()
            .is_none()
    );
    let retained = crate::models::github_identity::get_by_user_id(&pool, owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.github_id, original.github_id);
    assert_eq!(retained.github_login, original.github_login);
    assert_eq!(retained.github_avatar_url, original.github_avatar_url);
    assert_eq!(count_users(&pool).await, before);
    let notices = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE user_id = $1 AND kind = 'security_github_linked'"#, uid)
        .fetch_one(&pool).await.unwrap();
    assert_eq!(notices, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn link_callback_auto_claims_the_play_account(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let github = github_mocks().await;
    let (fx, uid) = Fixture::new_signed_in(pool.clone(), &github).await;
    prime_link(&pool, &fx).await;
    let imported_account_id = sqlx::query_scalar!(
        "INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, github_uid)
         VALUES ('github-auto-claim', 'github-auto-claim', 'play-auto@example.com', 'play-auto', $1)
         RETURNING imported_account_id",
        MOCK_GITHUB_ID,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query!(
        "INSERT INTO imported_snakes (imported_account_id, play_snake_id, name, url)
         VALUES ($1, 'github-auto-snake', 'Auto Snake', 'https://example.com/snake')",
        imported_account_id,
    )
    .execute(&pool)
    .await
    .unwrap();
    // Distinct nonzero counts catch swapped snakes/grants event properties.
    sqlx::query!(
        "INSERT INTO imported_grants (imported_account_id, customization_type, slug)
         VALUES ($1, 'head', 'alligator'), ($1, 'tail', 'alligator')",
        imported_account_id,
    )
    .execute(&pool)
    .await
    .unwrap();
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_link_redirect(&response);
    let claimed_by = sqlx::query_scalar!(
        "SELECT claimed_by_user_id FROM imported_accounts WHERE imported_account_id = $1",
        imported_account_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(claimed_by, Some(uid));
    let events = capture.events("play_claim_succeeded", uid);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].get("snakes").map(String::as_str), Some("1"));
    assert_eq!(events[0].get("grants").map(String::as_str), Some("2"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(
        flash.contains("play-auto") && flash.contains("was claimed"),
        "{flash}"
    );
    assert!(!flash.contains("you can now sign in with it"), "{flash}");
}

#[sqlx::test(migrations = "../migrations")]
async fn link_callback_on_an_anonymous_session_refuses_without_logging_in(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool.clone(), &github, false).await;
    prime_link(&pool, &fx).await;
    let before = count_users(&pool).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert_eq!(count_users(&pool).await, before);
    assert!(
        crate::models::github_identity::get_by_github_id(&pool, MOCK_GITHUB_ID)
            .await
            .unwrap()
            .is_none()
    );
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("link expired"), "{flash}");
    assert!(!flash.contains("GitHub linked —"), "{flash}");
}

#[sqlx::test(migrations = "../migrations")]
async fn link_callback_when_the_user_already_holds_another_identity_flashes_already_linked(
    pool: PgPool,
) {
    let github = github_mocks().await;
    let (fx, uid) = Fixture::new_signed_in(pool.clone(), &github).await;
    sqlx::query!(
        "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, $3)",
        uid,
        555000_i64,
        "old-login"
    )
    .execute(&pool)
    .await
    .unwrap();
    prime_link(&pool, &fx).await;
    let response = fx.app.clone().oneshot(fx.callback_request()).await.unwrap();
    assert_link_redirect(&response);
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("already linked"), "{flash}");
    assert!(!flash.contains("GitHub linked —"), "{flash}");
    assert_eq!(
        crate::models::github_identity::get_by_user_id(&pool, uid)
            .await
            .unwrap()
            .unwrap()
            .github_id,
        555000
    );
    assert!(
        crate::models::github_identity::get_by_github_id(&pool, MOCK_GITHUB_ID)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn github_link_start_requires_sign_in(pool: PgPool) {
    let github = github_mocks().await;
    let fx = Fixture::new(pool, &github, false).await;
    let response = fx
        .app
        .clone()
        .oneshot(fx.link_start_request())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = body_string(response).await;
    assert!(body.contains("Sign in required"), "{body}");
    assert!(body.contains(r#"href="/login""#), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn github_link_start_redirects_to_github_and_primes_the_session(pool: PgPool) {
    let github = github_mocks().await;
    let (fx, _) = Fixture::new_signed_in(pool.clone(), &github).await;
    session::set_github_oauth_state_with_cli(&pool, fx.session_id, "old-cli-state".into(), true)
        .await
        .unwrap();
    // GET cannot initiate account mutation with a cross-site Lax cookie.
    let mut get = fx.link_start_request();
    *get.method_mut() = axum::http::Method::GET;
    let rejected = fx.app.clone().oneshot(get).await.unwrap();
    assert_eq!(rejected.status(), StatusCode::METHOD_NOT_ALLOWED);
    let response = fx
        .app
        .clone()
        .oneshot(fx.link_start_request())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(
        location.starts_with(&format!("{}/authorize?client_id=client&", github.uri())),
        "{location}"
    );
    let session = session::get_active_session_by_id(&pool, fx.session_id)
        .await
        .unwrap()
        .unwrap();
    let oauth_state = session.github_oauth_state.unwrap();
    assert!(
        location.contains(&format!("state={oauth_state}")),
        "{location}"
    );
    assert!(session.github_link_intent);
    assert!(!session.is_cli_auth);
}

#[sqlx::test(migrations = "../migrations")]
async fn github_link_start_refuses_when_already_linked(pool: PgPool) {
    let github = github_mocks().await;
    let (fx, uid) = Fixture::new_signed_in(pool.clone(), &github).await;
    sqlx::query!(
        "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, $3)",
        uid,
        MOCK_GITHUB_ID,
        "existing"
    )
    .execute(&pool)
    .await
    .unwrap();
    let response = fx
        .app
        .clone()
        .oneshot(fx.link_start_request())
        .await
        .unwrap();
    assert_link_redirect(&response);
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("already linked"), "{flash}");
    assert!(!flash.contains("GitHub linked —"), "{flash}");
    let session = session::get_active_session_by_id(&pool, fx.session_id)
        .await
        .unwrap()
        .unwrap();
    assert!(session.github_oauth_state.is_none());
    assert!(!session.github_link_intent);
}
