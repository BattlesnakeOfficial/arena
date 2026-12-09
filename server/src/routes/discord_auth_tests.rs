//! Discord account linking integration tests (DEV-3011). All Discord
//! HTTP endpoints (token exchange, `/users/@me`) are wiremock mocks; every
//! request goes through the real site router with a signed session cookie.
//!
//! Test queries use the function forms (sqlx::query*/bind) on purpose:
//! local `cargo sqlx prepare` runs only --lib --bins, so macro queries
//! inside #[cfg(test)] would need test-only .sqlx entries CI can't get.

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

use crate::{
    models::{
        api_token::{Permission, SnakeAccess, create_api_token},
        session::{self, SESSION_COOKIE_NAME},
    },
    routes::test_support::{
        api_app, create_native_user, create_native_user_session, create_user, send_api,
        session_user_id, signed_session_cookie,
    },
    state::AppState,
};

const MOCK_DISCORD_ID: i64 = 424_242_424_242_424_242;

/// The authorization code every callback request in these tests uses —
/// and which the token-exchange mock therefore requires on the wire.
const MOCK_CODE: &str = "mock_code";

/// The access token the mock token endpoint mints — and which the
/// `/users/@me` mock therefore requires as the Bearer credential.
const MOCK_DISCORD_TOKEN: &str = "mock_discord_token";

/// The redirect URI every configured fixture uses
/// (`test_oauth_config`), in the exact form-encoded spelling reqwest puts
/// on the wire: `form_urlencoded` percent-encodes `:` and `/`.
const MOCK_REDIRECT_URI_ENCODED: &str =
    "https%3A%2F%2Farena.example%2Fsettings%2Fdiscord%2Fcallback";

/// Static Discord endpoints on a wiremock server: token exchange and
/// `/users/@me`, answering with the given id/username. The token mock
/// only matches a well-formed authorization-code request (see
/// [`mount_token_exchange`]); `/users/@me` requires the Bearer token the
/// exchange minted.
async fn discord_mocks_with_user(id: &str, username: &str) -> MockServer {
    let server = MockServer::start().await;
    mount_token_exchange(&server, MOCK_CODE).await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path("/users/@me"))
        .and(matchers::bearer_token(MOCK_DISCORD_TOKEN))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": id,
            "username": username,
        })))
        .mount(&server)
        .await;
    server
}

/// Like [`discord_mocks_with_user`], but the first `/users/@me` call
/// answers with `first` and every later one with `second`: the earlier
/// mount is `up_to_n_times(1)`, so it goes out of scope after one hit and
/// the later mount answers (wiremock picks the first in-scope match in
/// mount order).
async fn discord_mocks_two_users(first: (&str, &str), second: (&str, &str)) -> MockServer {
    let server = MockServer::start().await;
    mount_token_exchange(&server, MOCK_CODE).await;
    for ((id, username), one_shot) in [(first, true), (second, false)] {
        let mock = Mock::given(matchers::method("GET"))
            .and(matchers::path("/users/@me"))
            .and(matchers::bearer_token(MOCK_DISCORD_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id,
                "username": username,
            })));
        let mock = if one_shot {
            mock.up_to_n_times(1)
        } else {
            mock
        };
        mock.mount(&server).await;
    }
    server
}

/// A server whose token endpoint always 500s: the exchange fails before
/// `/users/@me` is ever reached.
async fn discord_token_failure() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/oauth2/token"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal"))
        .mount(&server)
        .await;
    server
}

/// A server whose token exchange succeeds but `/users/@me` 500s.
async fn discord_users_me_failure() -> MockServer {
    let server = MockServer::start().await;
    mount_token_exchange(&server, MOCK_CODE).await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path("/users/@me"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal"))
        .mount(&server)
        .await;
    server
}

/// The token exchange, matching only a request Discord would accept: a
/// form-urlencoded authorization-code grant carrying every field the
/// handler must send — the fake setec client credentials
/// (`discord-client`/`discord-secret`), the callback's code, and the
/// configured redirect URI in its form-encoded spelling. A request that
/// omits or misstates any field matches nothing on the server and 404s,
/// so the happy-path tests fail (the exchange error path flashes) instead
/// of passing vacuously against a mock that accepts anything.
async fn mount_token_exchange(server: &MockServer, code: &str) {
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/oauth2/token"))
        .and(matchers::body_string_contains(
            "grant_type=authorization_code",
        ))
        .and(matchers::body_string_contains("client_id=discord-client"))
        .and(matchers::body_string_contains(
            "client_secret=discord-secret",
        ))
        .and(matchers::body_string_contains(format!("code={code}")))
        .and(matchers::body_string_contains(MOCK_REDIRECT_URI_ENCODED))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": MOCK_DISCORD_TOKEN,
            "token_type": "Bearer",
            "scope": "identify",
        })))
        .mount(server)
        .await;
}

async fn body_string(response: axum::response::Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

// --- DB helpers (function forms; no new test-only .sqlx entries) ---

async fn flash_of(pool: &PgPool, session_id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
        .bind(session_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn discord_state_of(pool: &PgPool, session_id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT discord_oauth_state FROM sessions WHERE session_id = $1")
        .bind(session_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The user's Discord identity row: (discord_user_id, discord_username).
async fn identity_of(pool: &PgPool, user_id: Uuid) -> Option<(i64, String)> {
    sqlx::query_as::<_, (i64, String)>(
        "SELECT discord_user_id, discord_username FROM discord_identities WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn count_identities(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM discord_identities")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Insert a fully valid link row (satisfies every NOT NULL).
async fn insert_identity(pool: &PgPool, user_id: Uuid, discord_id: i64, username: &str) {
    sqlx::query(
        "INSERT INTO discord_identities (user_id, discord_user_id, discord_username) VALUES ($1, $2, $3)",
    )
    .bind(user_id)
    .bind(discord_id)
    .bind(username)
    .execute(pool)
    .await
    .unwrap();
}

/// The `state` query param out of an authorize redirect Location.
fn state_param(location: &str) -> String {
    location
        .split('&')
        .find_map(|part| part.strip_prefix("state="))
        .expect("state param in authorize URL")
        .to_string()
}

// --- Fixture ---

struct Fixture {
    state: AppState,
    session_id: Uuid,
    app: axum::Router,
}

impl Fixture {
    /// Configured world, anonymous session.
    async fn new(pool: PgPool, discord: &MockServer) -> Self {
        let state = configured_state(pool.clone(), discord).await;
        let session_id = session::create_session(&pool).await.unwrap().session_id;
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        Self {
            state,
            session_id,
            app,
        }
    }

    /// Configured world, session signed in as a native user.
    async fn signed_in(pool: PgPool, discord: &MockServer, username: &str) -> Self {
        let state = configured_state(pool.clone(), discord).await;
        let session_id = create_native_user_session(&pool, username).await;
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        Self {
            state,
            session_id,
            app,
        }
    }

    /// Unconfigured world (`discord_oauth` None), session signed in.
    async fn unconfigured_signed_in(pool: PgPool, username: &str) -> Self {
        let state = AppState::test_from_pool(pool.clone());
        let session_id = create_native_user_session(&pool, username).await;
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        Self {
            state,
            session_id,
            app,
        }
    }

    fn cookie_header(&self) -> String {
        format!(
            "{}={}",
            SESSION_COOKIE_NAME,
            signed_session_cookie(&self.state, self.session_id)
        )
    }

    fn get(&self, path: &str) -> Request<Body> {
        Request::get(path)
            .header(header::COOKIE, self.cookie_header())
            .body(Body::empty())
            .unwrap()
    }

    fn post(&self, path: &str) -> Request<Body> {
        Request::post(path)
            .header(header::COOKIE, self.cookie_header())
            .body(Body::empty())
            .unwrap()
    }

    fn callback_request(&self, query: &str) -> Request<Body> {
        self.get(&format!("/settings/discord/callback?{query}"))
    }

    /// POST /settings/discord/connect; returns (status, Location).
    async fn connect(&self) -> (StatusCode, Option<String>) {
        let response = self
            .app
            .clone()
            .oneshot(self.post("/settings/discord/connect"))
            .await
            .unwrap();
        location_of(response)
    }

    /// GET the callback with code+state; returns (status, Location).
    async fn callback(&self, state: &str) -> (StatusCode, Option<String>) {
        let response = self
            .app
            .clone()
            .oneshot(self.callback_request(&format!("code={MOCK_CODE}&state={state}")))
            .await
            .unwrap();
        location_of(response)
    }
}

fn location_of(response: axum::response::Response) -> (StatusCode, Option<String>) {
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    (status, location)
}

async fn configured_state(pool: PgPool, discord: &MockServer) -> AppState {
    let mut state = AppState::test_from_pool(pool);
    state.discord_oauth = Some(
        crate::discord::test_oauth_config(
            &format!("{}/oauth2/authorize", discord.uri()),
            &format!("{}/oauth2/token", discord.uri()),
            &discord.uri(),
        )
        .await,
    );
    state
}

/// Drive a full connect ceremony: POST connect, return the primed state.
async fn prime_state(fx: &Fixture) -> String {
    let (status, location) = fx.connect().await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    state_param(&location.expect("connect redirects to Discord"))
}

// --- Route tests ---

#[sqlx::test(migrations = "../migrations")]
async fn me_page_renders_the_discord_section_only_when_configured(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "section-user").await;
    let response = fx.app.clone().oneshot(fx.get("/me")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(body.contains("Connect Discord"), "{body}");

    // Both directions: unconfigured hides the section entirely.
    let fx = Fixture::unconfigured_signed_in(pool, "section-user-2").await;
    let response = fx.app.clone().oneshot(fx.get("/me")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(!body.contains("Connect Discord"), "{body}");
    assert!(!body.contains("Discord"), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn connect_start_requires_sign_in(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::new(pool.clone(), &discord).await;

    let (status, location) = fx.connect().await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/login"));
    assert_eq!(discord_state_of(&pool, fx.session_id).await, None);
}

#[sqlx::test(migrations = "../migrations")]
async fn connect_start_redirects_to_discord_and_primes_state(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "connect-user").await;

    let (status, location) = fx.connect().await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = location.expect("connect redirects to Discord");
    assert!(
        location.starts_with(&format!(
            "{}/oauth2/authorize?client_id=discord-client&",
            discord.uri()
        )),
        "{location}"
    );
    assert!(location.contains("scope=identify"), "{location}");
    assert!(location.contains("response_type=code"), "{location}");
    assert!(location.contains("redirect_uri="), "{location}");
    let state = state_param(&location);
    // The primed state parses as a UUID.
    state.parse::<Uuid>().expect("state is a UUID");
    assert_eq!(
        discord_state_of(&pool, fx.session_id).await.as_deref(),
        Some(state.as_str())
    );

    // The connect path is POST-only.
    let response = fx
        .app
        .clone()
        .oneshot(fx.get("/settings/discord/connect"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[sqlx::test(migrations = "../migrations")]
async fn connect_and_callback_paths_404_when_unconfigured(pool: PgPool) {
    let fx = Fixture::unconfigured_signed_in(pool.clone(), "dark-user").await;

    let (status, _) = fx.connect().await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let response = fx
        .app
        .clone()
        .oneshot(fx.callback_request("code=mock_code&state=some-state"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = fx
        .app
        .clone()
        .oneshot(fx.post("/settings/discord/disconnect"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    assert_eq!(count_identities(&pool).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn full_round_trip_links_the_account(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "round-trip-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;

    let state = prime_state(&fx).await;
    let (status, location) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    assert_eq!(
        identity_of(&pool, uid).await,
        Some((MOCK_DISCORD_ID, "mockuser".to_string()))
    );
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(
        flash.contains("Discord connected as @mockuser."),
        "flash: {flash}"
    );
    assert_eq!(discord_state_of(&pool, fx.session_id).await, None);
}

#[sqlx::test(migrations = "../migrations")]
async fn callback_with_error_param_is_neutral_and_writes_no_row(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "deny-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;

    let state = prime_state(&fx).await;
    let response = fx
        .app
        .clone()
        .oneshot(fx.callback_request(&format!(
            "error=access_denied&error_description=user+denied&state={state}"
        )))
        .await
        .unwrap();
    let (status, location) = location_of(response);
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("wasn't connected"), "flash: {flash}");
    assert_eq!(identity_of(&pool, uid).await, None);
    assert_eq!(count_identities(&pool).await, 0);
    assert_eq!(discord_state_of(&pool, fx.session_id).await, None);
}

#[sqlx::test(migrations = "../migrations")]
async fn callback_with_missing_or_mismatched_state_writes_no_row(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "csrf-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;

    // Missing state param entirely.
    let response = fx
        .app
        .clone()
        .oneshot(fx.callback_request("code=mock_code"))
        .await
        .unwrap();
    let (status, location) = location_of(response);
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    assert_eq!(count_identities(&pool).await, 0);

    // Mismatched state with a primed ceremony: rejected without clearing
    // the primed state, so a pending newer ceremony survives a replay.
    let primed = prime_state(&fx).await;
    let response = fx
        .app
        .clone()
        .oneshot(fx.callback_request("code=mock_code&state=wrong"))
        .await
        .unwrap();
    let (status, location) = location_of(response);
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("didn't match"), "flash: {flash}");
    assert_eq!(identity_of(&pool, uid).await, None);
    assert_eq!(count_identities(&pool).await, 0);
    assert_eq!(
        discord_state_of(&pool, fx.session_id).await.as_deref(),
        Some(primed.as_str())
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn callback_replay_fails_the_state_check(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "replay-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;

    let state = prime_state(&fx).await;
    let (status, _) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        identity_of(&pool, uid).await,
        Some((MOCK_DISCORD_ID, "mockuser".to_string()))
    );

    // Replaying the same callback URL (back button / refresh) fails the
    // cleared state check and writes nothing.
    let (status, location) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("didn't match"), "flash: {flash}");
    assert_eq!(
        identity_of(&pool, uid).await,
        Some((MOCK_DISCORD_ID, "mockuser".to_string()))
    );
    assert_eq!(count_identities(&pool).await, 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn callback_when_the_discord_id_is_owned_by_another_user(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "owner-a").await;
    let a = session_user_id(&pool, fx.session_id).await;
    let b = create_native_user(&pool, "owner-b").await;
    insert_identity(&pool, b, MOCK_DISCORD_ID, "b-user").await;

    let state = prime_state(&fx).await;
    let (status, location) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(
        flash.contains("already linked to another Battlesnake account"),
        "flash: {flash}"
    );
    assert_eq!(identity_of(&pool, a).await, None);
    // B's row is unchanged.
    assert_eq!(
        identity_of(&pool, b).await,
        Some((MOCK_DISCORD_ID, "b-user".to_string()))
    );
    assert_eq!(count_identities(&pool).await, 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn reconnecting_replaces_the_users_own_row(pool: PgPool) {
    // First callback answers (X, "new"); the second (Y, "other").
    let discord = discord_mocks_two_users(
        ("424242424242424242", "new"),
        ("999999999999999999", "other"),
    )
    .await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "reconnect-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;
    insert_identity(&pool, uid, 424_242_424_242_424_242, "old").await;

    // Same id, new username.
    let state = prime_state(&fx).await;
    let (status, _) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        identity_of(&pool, uid).await,
        Some((424_242_424_242_424_242, "new".to_string()))
    );
    assert_eq!(count_identities(&pool).await, 1);

    // Different id, unowned elsewhere.
    let state = prime_state(&fx).await;
    let (status, _) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        identity_of(&pool, uid).await,
        Some((999_999_999_999_999_999, "other".to_string()))
    );
    assert_eq!(count_identities(&pool).await, 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn token_exchange_failure_flashes_and_writes_no_row(pool: PgPool) {
    let discord = discord_token_failure().await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "token-fail-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;

    let state = prime_state(&fx).await;
    let (status, location) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(
        flash.contains("couldn't finish connecting Discord"),
        "flash: {flash}"
    );
    assert_eq!(identity_of(&pool, uid).await, None);
    assert_eq!(count_identities(&pool).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn users_me_failure_flashes_and_writes_no_row(pool: PgPool) {
    let discord = discord_users_me_failure().await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "me-fail-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;

    let state = prime_state(&fx).await;
    let (status, location) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(
        flash.contains("couldn't finish connecting Discord"),
        "flash: {flash}"
    );
    assert_eq!(identity_of(&pool, uid).await, None);
    assert_eq!(count_identities(&pool).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn unparseable_discord_id_flashes_and_writes_no_row(pool: PgPool) {
    let discord = discord_mocks_with_user("not-a-number", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "bad-id-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;

    let state = prime_state(&fx).await;
    let (status, location) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(
        flash.contains("couldn't finish connecting Discord"),
        "flash: {flash}"
    );
    assert_eq!(identity_of(&pool, uid).await, None);
    assert_eq!(count_identities(&pool).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn signed_out_callback_redirects_to_login(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::new(pool.clone(), &discord).await;
    // Prime ceremony state directly: an anonymous session can hold one.
    session::set_discord_oauth_state(&pool, fx.session_id, "anon-state".to_string())
        .await
        .unwrap();

    let response = fx
        .app
        .clone()
        .oneshot(fx.callback_request("code=mock_code&state=anon-state"))
        .await
        .unwrap();
    let (status, location) = location_of(response);
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/login"));
    assert_eq!(count_identities(&pool).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn disconnect_deletes_the_row(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "disconnect-user").await;
    let uid = session_user_id(&pool, fx.session_id).await;
    insert_identity(&pool, uid, MOCK_DISCORD_ID, "mockuser").await;

    // /me shows the linked state, not the connect form.
    let response = fx.app.clone().oneshot(fx.get("/me")).await.unwrap();
    let body = body_string(response).await;
    assert!(body.contains("Connected as"), "{body}");
    assert!(body.contains("@mockuser"), "{body}");
    assert!(body.contains("Disconnect"), "{body}");
    assert!(!body.contains("Connect Discord"), "{body}");

    let response = fx
        .app
        .clone()
        .oneshot(fx.post("/settings/discord/disconnect"))
        .await
        .unwrap();
    let (status, location) = location_of(response);
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    assert_eq!(identity_of(&pool, uid).await, None);
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("Discord disconnected"), "flash: {flash}");

    // Repeating: nothing to disconnect.
    let response = fx
        .app
        .clone()
        .oneshot(fx.post("/settings/discord/disconnect"))
        .await
        .unwrap();
    let (status, location) = location_of(response);
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("isn't connected"), "flash: {flash}");
}

#[sqlx::test(migrations = "../migrations")]
async fn disconnect_requires_sign_in(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::new(pool.clone(), &discord).await;

    // A row that a signed-out disconnect must not touch: the guard
    // resolves no user, so nobody is unlinked.
    let other = create_native_user(&pool, "other-user").await;
    insert_identity(&pool, other, MOCK_DISCORD_ID, "mockuser").await;

    let response = fx
        .app
        .clone()
        .oneshot(fx.post("/settings/discord/disconnect"))
        .await
        .unwrap();
    let (status, location) = location_of(response);
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/login"));
    assert_eq!(
        identity_of(&pool, other).await,
        Some((MOCK_DISCORD_ID, "mockuser".to_string()))
    );
    assert_eq!(count_identities(&pool).await, 1);
}

/// The PR #273 shape: logout keeps the session id and only clears the user.
/// A ceremony primed before logout must not survive into whoever signs in
/// next on the same browser — the callback must fail the state check
/// instead of linking B's arena account to A's Discord.
#[sqlx::test(migrations = "../migrations")]
async fn callback_after_account_switch_writes_no_row(pool: PgPool) {
    let discord = discord_mocks_with_user("424242424242424242", "mockuser").await;
    let fx = Fixture::signed_in(pool.clone(), &discord, "switch-a").await;
    let a = session_user_id(&pool, fx.session_id).await;

    let state = prime_state(&fx).await;
    session::disassociate_user_from_session(&pool, fx.session_id)
        .await
        .unwrap();
    let b = create_native_user(&pool, "switch-b").await;
    sqlx::query("UPDATE sessions SET user_id = $2 WHERE session_id = $1")
        .bind(fx.session_id)
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();

    let (status, location) = fx.callback(&state).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/me"));
    let flash = flash_of(&pool, fx.session_id).await.unwrap();
    assert!(flash.contains("didn't match"), "flash: {flash}");
    assert_eq!(identity_of(&pool, a).await, None);
    assert_eq!(identity_of(&pool, b).await, None);
    assert_eq!(count_identities(&pool).await, 0);
}

// --- Lookup tests (GET /api/admin/discord-links) ---

async fn admin_token(pool: &PgPool, github_id: i64) -> String {
    let admin = create_user(pool, github_id, true).await;
    create_api_token(
        pool,
        admin,
        "lookup",
        &[Permission::Admin],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap()
    .secret
}

#[sqlx::test(migrations = "../migrations")]
async fn lookup_returns_linked_owners_only(pool: PgPool) {
    let linked = create_native_user(&pool, "linkeduser").await;
    let _unlinked = create_native_user(&pool, "unlinkeduser").await;
    insert_identity(&pool, linked, MOCK_DISCORD_ID, "linked-discord").await;

    let token = admin_token(&pool, 994_0001).await;
    let state = AppState::test_from_pool(pool.clone());
    let app = api_app(&state);

    let (status, body) = send_api(
        &app,
        "GET",
        "/api/admin/discord-links?usernames=linkeduser,unlinkeduser,ghost",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let entries: serde_json::Value = serde_json::from_str(&body).unwrap();
    let entries = entries.as_array().expect("JSON array").clone();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["user_id"].as_str().unwrap(), linked.to_string());
    assert_eq!(entries[0]["username"].as_str().unwrap(), "linkeduser");
    assert_eq!(
        entries[0]["discord_user_id"].as_str().unwrap(),
        "424242424242424242"
    );

    // Case-insensitive on both sides.
    let (status, body) = send_api(
        &app,
        "GET",
        "/api/admin/discord-links?usernames=LINKEDUSER",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let entries: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(entries.as_array().unwrap().len(), 1, "{entries}");
}

#[sqlx::test(migrations = "../migrations")]
async fn lookup_rejects_bad_callers(pool: PgPool) {
    let state = AppState::test_from_pool(pool.clone());
    let app = api_app(&state);
    let path = "/api/admin/discord-links?usernames=somebody";

    // No token: 401.
    let (status, body) = send_api(&app, "GET", path, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");

    // A non-admin user's token: 403.
    let regular = create_user(&pool, 994_0002, false).await;
    let token = create_api_token(
        &pool,
        regular,
        "lookup",
        &[Permission::Admin],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap()
    .secret;
    let (status, body) = send_api(&app, "GET", path, Some(&token), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
    assert!(body.contains("Admin access required"), "body: {body}");

    // An admin's zero-permission token: 403 naming the permission.
    let admin = create_user(&pool, 994_0003, true).await;
    let token = create_api_token(&pool, admin, "lookup", &[], SnakeAccess::All, &[])
        .await
        .unwrap()
        .secret;
    let (status, body) = send_api(&app, "GET", path, Some(&token), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
    assert!(body.contains("missing permission"), "body: {body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn lookup_validates_the_batch(pool: PgPool) {
    let token = admin_token(&pool, 994_0004).await;
    let state = AppState::test_from_pool(pool.clone());
    let app = api_app(&state);

    // Missing usernames entirely.
    let (status, body) =
        send_api(&app, "GET", "/api/admin/discord-links", Some(&token), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
    assert!(
        body.contains("usernames query parameter is required"),
        "body: {body}"
    );

    // Empty-after-trimming counts as missing.
    let (status, _) = send_api(
        &app,
        "GET",
        "/api/admin/discord-links?usernames=,,",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Exactly the 100-name cap is accepted (none linked: empty array).
    let names = (0..100)
        .map(|i| format!("user-{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let (status, body) = send_api(
        &app,
        "GET",
        &format!("/api/admin/discord-links?usernames={names}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let entries: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(entries.as_array().unwrap().len(), 0, "{entries}");

    // One past the cap is refused.
    let names = (0..101)
        .map(|i| format!("user-{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let (status, body) = send_api(
        &app,
        "GET",
        &format!("/api/admin/discord-links?usernames={names}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
    assert!(
        body.contains("at most 100 usernames per request"),
        "body: {body}"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn lookup_omits_users_disconnected_after_linking(pool: PgPool) {
    let was_linked = create_native_user(&pool, "waslinked").await;
    insert_identity(&pool, was_linked, MOCK_DISCORD_ID, "mockuser").await;
    let unlinked = crate::models::discord_identity::unlink(&pool, was_linked)
        .await
        .unwrap();
    assert!(unlinked);

    let token = admin_token(&pool, 994_0005).await;
    let state = AppState::test_from_pool(pool.clone());
    let app = api_app(&state);
    let (status, body) = send_api(
        &app,
        "GET",
        "/api/admin/discord-links?usernames=waslinked",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let entries: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(entries.as_array().unwrap().len(), 0, "{entries}");
}
