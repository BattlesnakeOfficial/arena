//! Passkey sign-in through the real router with a software authenticator
//! (DEV-2851). Every login drives the REAL `/auth/passkey/options` route and
//! answers its challenge; see [`passkey_login_credential`].

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;
use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
use webauthn_rs::prelude::{
    CreationChallengeResponse, DiscoverableAuthentication, RequestChallengeResponse,
};

use crate::{
    models::session::{self, SESSION_COOKIE_NAME},
    routes::test_support::{create_user_session, send_api_with_cookie, signed_session_cookie},
    state::AppState,
};

pub(super) type Authenticator = WebauthnAuthenticator<SoftPasskey>;

pub(super) fn origin() -> url::Url {
    url::Url::parse("http://localhost:3000").unwrap()
}

pub(super) fn authenticator() -> Authenticator {
    WebauthnAuthenticator::new(SoftPasskey::new(true))
}

pub(super) struct Fx {
    pub state: AppState,
    pub app: axum::Router,
}

impl Fx {
    pub fn new(pool: PgPool) -> Self {
        Self::with_state(AppState::test_from_pool(pool))
    }

    pub fn with_state(state: AppState) -> Self {
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        Self { state, app }
    }

    pub fn db(&self) -> &PgPool {
        &self.state.db
    }

    pub fn cookie(&self, session_id: Uuid) -> String {
        format!(
            "{SESSION_COOKIE_NAME}={}",
            signed_session_cookie(&self.state, session_id)
        )
    }

    pub async fn anonymous_session(&self) -> Uuid {
        session::create_session(self.db()).await.unwrap().session_id
    }

    /// Replay the winning response as a browser would after both finishes.
    pub async fn assert_winner_cookie(&self, headers: &axum::http::HeaderMap, owner: Uuid) -> Uuid {
        let mut session_cookies = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| tower_cookies::Cookie::parse(value.to_str().unwrap().to_owned()).unwrap())
            .filter(|cookie| cookie.name() == SESSION_COOKIE_NAME);
        let cookie = session_cookies.next().expect("missing session cookie");
        assert!(session_cookies.next().is_none(), "multiple session cookies");
        let (status, body) =
            send_api_with_cookie(&self.app, "GET", "/api/me", cookie.value(), None).await;
        assert_eq!(status, StatusCode::OK);
        let profile: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(profile["id"], owner.to_string());

        let (status, _) =
            send_api_with_cookie(&self.app, "GET", "/settings/security", cookie.value(), None)
                .await;
        assert_eq!(status, StatusCode::OK);

        // The wire value is already encrypted. Only decrypt on read.
        let cookies = tower_cookies::Cookies::default();
        cookies.add(cookie);
        let decoded = cookies
            .private(&self.state.cookie_key.0)
            .get(SESSION_COOKIE_NAME)
            .unwrap();
        let fresh = self.newest_session_of(owner).await.unwrap();
        assert_eq!(decoded.value().parse::<Uuid>().unwrap(), fresh);
        fresh
    }

    pub async fn get(&self, path: &str, session_id: Uuid) -> Response {
        self.app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::COOKIE, self.cookie(session_id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    pub async fn get_anonymous(&self, path: &str) -> Response {
        self.app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    pub async fn post_json(
        &self,
        path: &str,
        session_id: Option<Uuid>,
        body: serde_json::Value,
    ) -> Response {
        let mut builder = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        if let Some(session_id) = session_id {
            builder = builder.header(header::COOKIE, self.cookie(session_id));
        }
        self.app
            .clone()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    pub async fn post_form(
        &self,
        path: &str,
        session_id: Uuid,
        fields: &[(&str, &str)],
    ) -> Response {
        let body = serde_urlencoded::to_string(fields).unwrap();
        self.app
            .clone()
            .oneshot(
                Request::post(path)
                    .header(header::COOKIE, self.cookie(session_id))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// Register a passkey for the user signed in on `session_id` through
    /// the real start/finish routes; returns the stored credential id.
    pub async fn register(
        &self,
        session_id: Uuid,
        authenticator: &mut Authenticator,
        name: &str,
    ) -> String {
        let start = self
            .post_json(
                "/settings/security/passkeys/start",
                Some(session_id),
                serde_json::json!({}),
            )
            .await;
        assert_eq!(start.status(), StatusCode::OK);
        let ccr: CreationChallengeResponse =
            serde_json::from_str(&body_string(start).await).unwrap();
        let credential = authenticator.do_registration(origin(), ccr).unwrap();
        let credential_json = serde_json::to_string(&credential).unwrap();
        let response = self
            .post_form(
                "/settings/security/passkeys/finish",
                session_id,
                &[("name", name), ("credential", &credential_json)],
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/settings/security");
        let expected_id = URL_SAFE_NO_PAD.encode(credential.raw_id.as_ref());
        let stored: String = sqlx::query_scalar!(
            "SELECT credential_id FROM passkey_credentials WHERE credential_id = $1",
            expected_id,
        )
        .fetch_one(self.db())
        .await
        .expect("registered credential stored");
        stored
    }

    /// Drive the REAL /auth/passkey/options route, then have the SoftPasskey
    /// answer it by injecting the credential id into the request's
    /// allowCredentials (client-side only — a browser would pick the
    /// credential from its own store; the server state is untouched and
    /// finish_discoverable_authentication injects the DB passkey itself).
    /// Returns the JSON of the PublicKeyCredential to POST.
    pub async fn passkey_login_credential(
        &self,
        session_id: Uuid,
        body: serde_json::Value,
        credential_id_b64url: &str,
        authenticator: &mut Authenticator,
    ) -> String {
        let response = self
            .post_json("/auth/passkey/options", Some(session_id), body)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut rcr: serde_json::Value =
            serde_json::from_str(&body_string(response).await).unwrap();

        // The stored state is production's discoverable login state.
        let row = sqlx::query!(
            "SELECT state, kind FROM webauthn_challenges WHERE session_id = $1",
            session_id,
        )
        .fetch_one(self.db())
        .await
        .unwrap();
        let (state, kind) = (row.state, row.kind);
        assert_eq!(kind, "authentication");
        serde_json::from_str::<DiscoverableAuthentication>(&state)
            .expect("stored state is a DiscoverableAuthentication");

        assert!(
            rcr["publicKey"]["allowCredentials"].is_null()
                || rcr["publicKey"]["allowCredentials"] == serde_json::json!([])
        );
        rcr["publicKey"]["allowCredentials"] =
            serde_json::json!([{ "type": "public-key", "id": credential_id_b64url }]);
        let rcr: RequestChallengeResponse = serde_json::from_value(rcr).unwrap();
        let credential = authenticator.do_authentication(origin(), rcr).unwrap();
        serde_json::to_string(&credential).unwrap()
    }

    pub async fn finish_login(&self, session_id: Uuid, credential_json: &str) -> Response {
        self.post_form(
            "/auth/passkey/finish",
            session_id,
            &[("credential", credential_json)],
        )
        .await
    }

    pub async fn flash(&self, session_id: Uuid) -> Option<String> {
        sqlx::query_scalar!(
            r#"SELECT flash_message AS "flash?" FROM sessions WHERE session_id = $1"#,
            session_id,
        )
        .fetch_optional(self.db())
        .await
        .unwrap()
        .flatten()
    }

    pub async fn session_exists(&self, session_id: Uuid) -> bool {
        sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM sessions WHERE session_id = $1"#,
            session_id
        )
        .fetch_one(self.db())
        .await
        .unwrap()
            == 1
    }

    /// Newest session logged in as `user_id`.
    pub async fn newest_session_of(&self, user_id: Uuid) -> Option<Uuid> {
        sqlx::query_scalar!(
            "SELECT session_id FROM sessions WHERE user_id = $1 ORDER BY created_at DESC LIMIT 1",
            user_id,
        )
        .fetch_optional(self.db())
        .await
        .unwrap()
    }

    pub async fn session_count_of(&self, user_id: Uuid) -> i64 {
        sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM sessions WHERE user_id = $1"#,
            user_id
        )
        .fetch_one(self.db())
        .await
        .unwrap()
    }
}

pub(super) async fn body_string(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(super) async fn user_of_session(pool: &PgPool, session_id: Uuid) -> Uuid {
    crate::routes::test_support::session_user_id(pool, session_id).await
}

/// A GitHub-linked user signed in on a fresh session, with one passkey
/// registered by `authenticator`. Returns (user_id, credential_id).
async fn user_with_passkey(
    fx: &Fx,
    github_id: i64,
    authenticator: &mut Authenticator,
) -> (Uuid, String) {
    let session_id = create_user_session(fx.db(), github_id, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;
    let credential_id = fx.register(session_id, authenticator, "YubiKey").await;
    (user_id, credential_id)
}

/// All maximal runs of exactly 64 ASCII hex characters in `body` (the CLI
/// token secret; same helper shape as github_auth_tests).
fn hex_runs(body: &str) -> Vec<&str> {
    body.split(|c: char| !c.is_ascii_hexdigit())
        .filter(|run| run.len() == 64)
        .collect()
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn options_returns_a_discoverable_conditional_challenge(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;

    let response = fx
        .post_json(
            "/auth/passkey/options",
            Some(session_id),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let rcr: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(rcr["publicKey"]["allowCredentials"], serde_json::json!([]));
    assert_eq!(rcr["mediation"], "conditional");
    assert_eq!(rcr["publicKey"]["rpId"], "localhost");

    let row = sqlx::query!(
        r#"SELECT user_id, kind, is_cli_auth,
                EXTRACT(EPOCH FROM (expires_at - NOW()))::float8 AS "ttl_secs!"
         FROM webauthn_challenges WHERE session_id = $1"#,
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    let (user_id, kind, is_cli, ttl_secs): (Option<Uuid>, String, bool, f64) =
        (row.user_id, row.kind, row.is_cli_auth, row.ttl_secs);
    assert_eq!(user_id, None);
    assert_eq!(kind, "authentication");
    assert!(!is_cli);
    assert!((290.0..=300.0).contains(&ttl_secs), "{ttl_secs}");

    // `cli: true` rides the challenge row.
    fx.post_json(
        "/auth/passkey/options",
        Some(session_id),
        serde_json::json!({"cli": true}),
    )
    .await;
    let is_cli: bool = sqlx::query_scalar!(
        "SELECT is_cli_auth FROM webauthn_challenges WHERE session_id = $1",
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert!(is_cli);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn options_clears_saved_redirect_unless_resume(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;
    let saved = |fx: &Fx| {
        let db = fx.db().clone();
        async move {
            sqlx::query_scalar!(
                r#"SELECT post_login_redirect AS "redirect?" FROM sessions WHERE session_id = $1"#,
                session_id,
            )
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };

    session::set_post_login_redirect(fx.db(), session_id, "/welcome-back".to_string())
        .await
        .unwrap();
    fx.post_json(
        "/auth/passkey/options",
        Some(session_id),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(saved(&fx).await, None);

    session::set_post_login_redirect(fx.db(), session_id, "/welcome-back".to_string())
        .await
        .unwrap();
    fx.post_json(
        "/auth/passkey/options",
        Some(session_id),
        serde_json::json!({"resume": true}),
    )
    .await;
    assert_eq!(saved(&fx).await.as_deref(), Some("/welcome-back"));
}

/// The full flow through the production path: register via the Security
/// routes, then sign in on a fresh anonymous session.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn registration_then_login_with_a_software_authenticator(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let owner_session = create_user_session(fx.db(), 2_851_101, false).await;
    let user_id = user_of_session(fx.db(), owner_session).await;

    // The registration options ask for a discoverable-capable credential.
    let start = fx
        .post_json(
            "/settings/security/passkeys/start",
            Some(owner_session),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(start.status(), StatusCode::OK);
    let ccr: serde_json::Value = serde_json::from_str(&body_string(start).await).unwrap();
    let selection = &ccr["publicKey"]["authenticatorSelection"];
    assert_eq!(selection["residentKey"], "preferred");
    assert_eq!(selection["requireResidentKey"], false);

    let credential_id = fx
        .register(owner_session, &mut authenticator, "YubiKey")
        .await;
    let row = sqlx::query!(
        "SELECT user_id, name FROM passkey_credentials WHERE credential_id = $1",
        credential_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    let (owner, name): (Uuid, String) = (row.user_id, row.name);
    assert_eq!(owner, user_id);
    assert_eq!(name, "YubiKey");

    // Login on a fresh anonymous session.
    let session_id = fx.anonymous_session().await;
    let sessions_before = fx.session_count_of(user_id).await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx.finish_login(session_id, &credential).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("session Set-Cookie on login")
        .to_string();
    assert!(set_cookie.starts_with("arena_session_id="), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=2592000"), "{set_cookie}");

    // Rotated: the old row is gone, a new one is signed in as the user.
    assert!(
        !fx.session_exists(session_id).await,
        "login must rotate the id"
    );
    assert_eq!(fx.session_count_of(user_id).await, sessions_before + 1);
    let new_session_id = fx.newest_session_of(user_id).await.unwrap();
    assert_ne!(new_session_id, session_id);
    let rotated = session::get_active_session_by_id(fx.db(), new_session_id)
        .await
        .unwrap()
        .expect("rotated session exists");
    assert_eq!(rotated.user_id, Some(user_id));
    assert!(rotated.expires_at > chrono::Utc::now() + chrono::Duration::days(29));
    assert_eq!(
        fx.flash(new_session_id).await.as_deref(),
        Some("Successfully logged in with a passkey!")
    );
    // The challenge was consumed (it died with the rotated session).
    let challenges: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM webauthn_challenges"#)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(challenges, 0);

    let events = capture.events("user_authenticated", user_id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].get("method").map(String::as_str), Some("passkey"));
    assert_eq!(events[0].get("auth_type").map(String::as_str), Some("web"));
    assert_eq!(events[0].get("new_user").map(String::as_str), Some("false"));

    // The rotated session renders the user's /me.
    let me = fx.get("/me", new_session_id).await;
    assert_eq!(me.status(), StatusCode::OK);
    let body = body_string(me).await;
    assert!(body.contains("test-user-2851101"), "{body}");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn login_counter_updates_and_last_used_stamps(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (_user_id, credential_id) = user_with_passkey(&fx, 2_851_102, &mut authenticator).await;

    let counter = |fx: &Fx| {
        let db = fx.db().clone();
        let credential_id = credential_id.clone();
        async move {
            let row = sqlx::query!(
                r#"SELECT (passkey->'cred'->>'counter')::bigint AS "counter!", last_used_at
                 FROM passkey_credentials WHERE credential_id = $1"#,
                credential_id,
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (row.counter, row.last_used_at)
        }
    };
    let (before, last_used) = counter(&fx).await;
    assert_eq!(last_used, None);

    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx.finish_login(session_id, &credential).await;
    assert_eq!(response.headers()[header::LOCATION], "/");

    let (after, last_used) = counter(&fx).await;
    assert!(after > before, "counter {before} -> {after}");
    assert!(last_used.is_some());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn login_replay_is_refused(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (user_id, credential_id) = user_with_passkey(&fx, 2_851_103, &mut authenticator).await;

    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let first = fx.finish_login(session_id, &credential).await;
    assert_eq!(first.headers()[header::LOCATION], "/");
    let sessions_after_login = fx.session_count_of(user_id).await;
    let rotated = fx.newest_session_of(user_id).await.unwrap();

    // Replay the same assertion on the now-logged-in session: the challenge
    // was consumed, so it's refused without a second rotation.
    let replay = fx.finish_login(rotated, &credential).await;
    assert_eq!(replay.status(), StatusCode::SEE_OTHER);
    assert_eq!(replay.headers()[header::LOCATION], "/login");
    assert!(fx.session_exists(rotated).await, "no second rotation");
    assert_eq!(fx.session_count_of(user_id).await, sessions_after_login);
    assert_eq!(
        fx.flash(rotated).await.as_deref(),
        Some("Your sign-in request expired — try again.")
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn finish_without_a_challenge_is_refused(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;
    let response = fx.finish_login(session_id, "{}").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert!(fx.session_exists(session_id).await);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Your sign-in request expired — try again.")
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn unknown_passkey_is_refused(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (_user_id, credential_id) = user_with_passkey(&fx, 2_851_108, &mut authenticator).await;
    // The credential is revoked out from under the authenticator.
    sqlx::query!(
        "DELETE FROM passkey_credentials WHERE credential_id = $1",
        credential_id
    )
    .execute(fx.db())
    .await
    .unwrap();

    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx.finish_login(session_id, &credential).await;
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert!(fx.session_exists(session_id).await);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey isn't registered on Battlesnake.")
    );
}

/// Verification must refuse a credential revoked while waiting to lock it.
/// Hold the row until the shared verifier blocks on SELECT FOR UPDATE,
/// then delete it and commit before verification can read the credential.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn login_is_refused_when_the_credential_is_revoked_mid_ceremony(pool: PgPool) {
    let fx = Fx::new(pool.clone());
    let mut authenticator = authenticator();
    let (user_id, credential_id) = user_with_passkey(&fx, 2_851_115, &mut authenticator).await;
    let sessions_before = fx.session_count_of(user_id).await;

    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let passkey_id: Uuid = sqlx::query_scalar!(
        "SELECT passkey_id FROM passkey_credentials WHERE credential_id = $1",
        credential_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();

    let mut holder = pool.begin().await.unwrap();
    sqlx::query!(
        "SELECT passkey_id FROM passkey_credentials WHERE passkey_id = $1 FOR UPDATE",
        passkey_id,
    )
    .fetch_one(&mut *holder)
    .await
    .unwrap();

    let app = fx.app.clone();
    let cookie = fx.cookie(session_id);
    let finish = tokio::spawn(async move {
        let body = serde_urlencoded::to_string([("credential", credential.as_str())]).unwrap();
        app.oneshot(
            Request::post("/auth/passkey/finish")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
    });

    // Wait until the finish is blocked on the credential row lock (scoped
    // to THIS test database; deadline-bounded poll — a one-shot snapshot
    // flakes under parallel siblings).
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE datname=current_database() AND wait_event_type='Lock'
                 AND query LIKE '%FROM passkey_credentials%FOR UPDATE%')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("finish blocked on the credential row lock");

    // Commit the revoke while the verifier is blocked.
    sqlx::query!(
        "DELETE FROM passkey_credentials WHERE passkey_id = $1",
        passkey_id
    )
    .execute(&mut *holder)
    .await
    .unwrap();
    holder.commit().await.unwrap();

    let response = finish.await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey isn't registered on Battlesnake.")
    );
    // The refused login never rotated: the anonymous session survived and
    // the user gained no session.
    assert!(
        fx.session_exists(session_id).await,
        "no rotation on refusal"
    );
    assert_eq!(fx.session_count_of(user_id).await, sessions_before);
    let remaining: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM passkey_credentials WHERE credential_id = $1"#,
        credential_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(remaining, 0, "the revoke deleted the credential");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn tampered_assertion_is_refused(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (user_id, credential_id) = user_with_passkey(&fx, 2_851_104, &mut authenticator).await;

    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    // Corrupt the signature's second-to-last base64url character: always a
    // full 6 bits inside the S integer, so the DER still parses and
    // verification (not decoding) fails.
    let mut value: serde_json::Value = serde_json::from_str(&credential).unwrap();
    let signature = value["response"]["signature"].as_str().unwrap().to_string();
    let mut chars: Vec<char> = signature.chars().collect();
    let i = chars.len() - 2;
    chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
    value["response"]["signature"] = serde_json::Value::String(chars.into_iter().collect());
    URL_SAFE_NO_PAD
        .decode(value["response"]["signature"].as_str().unwrap())
        .unwrap();

    let response = fx.finish_login(session_id, &value.to_string()).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert!(
        fx.session_exists(session_id).await,
        "no rotation on refusal"
    );
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey didn't work — try again.")
    );
    assert!(capture.events("user_authenticated", user_id).is_empty());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn cli_login_via_passkey_renders_token_page(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (user_id, credential_id) = user_with_passkey(&fx, 2_851_105, &mut authenticator).await;

    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({"cli": true}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx.finish_login(session_id, &credential).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::LOCATION).is_none());
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = body_string(response).await;
    assert!(body.contains("CLI Authentication Successful"), "{body}");
    assert!(
        body.contains("You have successfully signed in to Battlesnake!"),
        "{body}"
    );
    assert!(!body.contains("authenticated with GitHub"), "{body}");

    let runs = hex_runs(&body);
    assert_eq!(runs.len(), 1, "{runs:?}");
    let auth = crate::models::api_token::authenticate_token(fx.db(), runs[0])
        .await
        .unwrap()
        .expect("minted token authenticates");
    assert_eq!(auth.user_id, user_id);
}

/// A web (non-CLI) passkey login mints no token — the other side of the
/// is_cli_auth guard.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn web_login_via_passkey_mints_no_token(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (_user_id, credential_id) = user_with_passkey(&fx, 2_851_109, &mut authenticator).await;
    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx.finish_login(session_id, &credential).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let tokens: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM api_tokens WHERE name = 'arena-cli'"#
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(tokens, 0);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn oauth_consent_resume_via_passkey(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (_user_id, credential_id) = user_with_passkey(&fx, 2_851_106, &mut authenticator).await;

    let client = crate::models::oauth::create_client(
        fx.db(),
        crate::models::oauth::CreateOauthClientInput {
            name: "Resume App".to_string(),
            logo_url: None,
            homepage_url: Some("https://client.example".to_string()),
            onboarding_url: None,
            description: None,
            kind: crate::models::oauth::OauthClientKind::Standard,
            redirect_uris: vec!["https://client.example/cb".to_string()],
            hosting_domains: vec![],
        },
    )
    .await
    .unwrap()
    .client;
    let challenge = crate::models::oauth::pkce_s256(&"a".repeat(64));
    let authorize = format!(
        "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope=profile.read&state=st&code_challenge={challenge}&code_challenge_method=S256",
        client.public_client_id,
        urlencoding::encode("https://client.example/cb"),
    );

    // Signed out: /oauth/authorize parks the request and sends us to /login.
    let session_id = fx.anonymous_session().await;
    let parked = fx.get(&authorize, session_id).await;
    assert_eq!(parked.status(), StatusCode::SEE_OTHER);
    assert_eq!(parked.headers()[header::LOCATION], "/login?resume=true");

    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({"resume": true}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx.finish_login(session_id, &credential).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(location, authorize);

    // The rotated session lands on the consent screen.
    let rotated = fx.newest_session_of(_user_id).await.unwrap();
    let consent = fx.get(&location, rotated).await;
    assert_eq!(consent.status(), StatusCode::OK);
    let body = body_string(consent).await;
    assert!(body.contains("Resume App"), "{body}");
    assert!(
        body.contains(r#"action="/oauth/authorize/decision""#),
        "{body}"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn userhandle_mismatch_is_refused(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (user_id, credential_id) = user_with_passkey(&fx, 2_851_107, &mut authenticator).await;
    let other_user = crate::routes::test_support::create_user(fx.db(), 2_851_117, false).await;

    let with_handle = |credential: &str, handle: Uuid| {
        let mut value: serde_json::Value = serde_json::from_str(credential).unwrap();
        value["response"]["userHandle"] =
            serde_json::Value::String(URL_SAFE_NO_PAD.encode(handle.as_bytes()));
        value.to_string()
    };

    // Another user's handle: refused, no rotation.
    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx
        .finish_login(session_id, &with_handle(&credential, other_user))
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert!(fx.session_exists(session_id).await);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey isn't registered on Battlesnake.")
    );

    // The owner's own handle (what a real discoverable assertion carries):
    // accepted.
    let session_id = fx.anonymous_session().await;
    let credential = fx
        .passkey_login_credential(
            session_id,
            serde_json::json!({}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx
        .finish_login(session_id, &with_handle(&credential, user_id))
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/");
    assert!(!fx.session_exists(session_id).await);
}

pub(super) fn assert_passkey_controller(body: &str) {
    let mut scripts = body
        .split("<script ")
        .skip(1)
        .filter_map(|part| part.split_once('>'))
        .map(|(attributes, _)| attributes)
        .filter(|attributes| attributes.contains(r#"src="/assets/passkeys."#));
    let controller = scripts.next().expect("missing passkey controller");
    assert!(scripts.next().is_none(), "duplicate passkey controller");
    let src = format!(r#"src="{}""#, crate::arena_assets::asset_url("passkeys.js"));
    assert!(controller.contains(&src));
    assert!(controller.contains(r#"data-passkeys-module="/assets/passkeys.mjs""#));
    assert!(controller.split_whitespace().any(|attr| attr == "defer"));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn get_login_page_renders_both_methods(pool: PgPool) {
    let fx = Fx::new(pool);

    let response = fx.get_anonymous("/login").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(body.contains("Sign in with passkey"), "{body}");
    assert!(body.contains("Sign in with GitHub"), "{body}");
    assert!(!body.contains("login-username"), "{body}");
    assert!(!body.contains("webauthn\""), "{body}");
    assert!(body.contains(r#"id="passkey-login-btn""#), "{body}");
    assert_passkey_controller(&body);
    assert!(body.contains(r#"href="/signup""#), "{body}");
    assert!(body.contains(r#"href="/auth/github""#), "{body}");
    assert!(body.contains(r#"href="/recover""#), "{body}");
    assert!(body.contains(r#"data-cli="false""#), "{body}");

    let response = fx.get_anonymous("/login?cli=true&resume=true").await;
    let body = body_string(response).await;
    assert!(
        body.contains(r#"href="/auth/github?cli=true&amp;resume=true""#),
        "{body}"
    );
    assert!(body.contains(r#"data-cli="true""#), "{body}");
    assert!(body.contains(r#"data-resume="true""#), "{body}");
}

/// Button-only passkey login (DEV-2896): the passkey form carries no
/// visible text input — the browser's discoverable picker needs no
/// username.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn login_passkey_form_has_no_text_input(pool: PgPool) {
    let fx = Fx::new(pool);

    let response = fx.get_anonymous("/login").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    let start = body
        .find(r#"id="passkey-login-form""#)
        .expect("passkey form in body");
    let end = start + body[start..].find("</form>").expect("passkey form closes");
    let form = &body[start..end];
    assert!(!form.contains(r#"type="text""#), "{form}");
}

fn legacy_verifier() -> webauthn_rs::prelude::Webauthn {
    webauthn_rs::prelude::WebauthnBuilder::new("localhost", &origin())
        .unwrap()
        .rp_name("Battlesnake")
        .build()
        .unwrap()
}

fn legacy_registration(
    owner: Uuid,
    auth: &mut Authenticator,
) -> (
    webauthn_rs::prelude::PasskeyRegistration,
    cja_passkey::RegisterPublicKeyCredential,
) {
    let (options, state) = legacy_verifier()
        .start_passkey_registration(owner, "legacy", "legacy", None)
        .unwrap();
    let mut options = serde_json::to_value(options).unwrap();
    options["publicKey"]["authenticatorSelection"]["residentKey"] = serde_json::json!("preferred");
    let answer = auth
        .do_registration(origin(), serde_json::from_value(options).unwrap())
        .unwrap();
    (state, answer)
}

fn legacy_assertion(
    options: RequestChallengeResponse,
    id: &str,
    auth: &mut Authenticator,
) -> cja_passkey::PublicKeyCredential {
    let mut options = serde_json::to_value(options).unwrap();
    let allow = &mut options["publicKey"]["allowCredentials"];
    assert!(allow.is_null() || *allow == serde_json::json!([]));
    *allow = serde_json::json!([{"type":"public-key","id":id}]);
    auth.do_authentication(origin(), serde_json::from_value(options).unwrap())
        .unwrap()
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn legacy_key_upgrade_and_rollback(pool: PgPool) -> cja::Result<()> {
    use webauthn_rs::prelude::{DiscoverableKey, Passkey};
    let fx = Fx::new(pool);
    let old = legacy_verifier();
    let mut auth = authenticator();
    let account = create_user_session(fx.db(), 3211001, false).await;
    let owner = user_of_session(fx.db(), account).await;
    let (state, answer) = legacy_registration(owner, &mut auth);
    let pk = old.finish_passkey_registration(&answer, &state)?;
    let id = URL_SAFE_NO_PAD.encode(pk.cred_id().as_ref());
    let key:Uuid=sqlx::query_scalar(
            "INSERT INTO passkey_credentials(user_id,credential_id,passkey,name) VALUES($1,$2,$3,'Legacy')
            RETURNING passkey_id",
        ).bind(owner).bind(&id).bind(serde_json::to_value(pk)?).fetch_one(fx.db()).await?;
    let sid = fx.anonymous_session().await;
    let assertion = fx
        .passkey_login_credential(sid, serde_json::json!({}), &id, &mut auth)
        .await;
    let response = fx.finish_login(sid, &assertion).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
    assert!(!fx.session_exists(sid).await);
    assert_eq!(fx.session_count_of(owner).await, 2);
    let fresh = fx.newest_session_of(owner).await.unwrap();
    assert_ne!(fresh, account);
    assert_eq!(user_of_session(fx.db(), fresh).await, owner);
    let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT passkey_id,credential_id,last_used_at IS NOT NULL
            FROM passkey_credentials
            WHERE user_id=$1",
    )
    .bind(owner)
    .fetch_all(fx.db())
    .await?;
    assert_eq!(rows, vec![(key, id.clone(), true)]);
    let mut second = authenticator();
    let new_id = fx.register(fresh, &mut second, "New").await;
    for (encoded, device) in [(&id, &mut auth), (&new_id, &mut second)] {
        let json: serde_json::Value = sqlx::query_scalar(
            "SELECT passkey FROM passkey_credentials WHERE user_id=$1 AND credential_id=$2",
        )
        .bind(owner)
        .bind(encoded)
        .fetch_one(fx.db())
        .await?;
        let stored: Passkey = serde_json::from_value(json)?;
        let (options, challenge) = old.start_discoverable_authentication()?;
        let assertion = legacy_assertion(options, encoded, device);
        old.finish_discoverable_authentication(
            &assertion,
            challenge,
            &[DiscoverableKey::from(stored)],
        )?;
    }
    // Cross-revision in-flight login with a CLI hint.
    let sid = fx.anonymous_session().await;
    let (options, challenge) = old.start_discoverable_authentication()?;
    sqlx::query(
        "INSERT INTO webauthn_challenges(session_id,state,kind,is_cli_auth,expires_at)
             VALUES($1,$2,'authentication',true,clock_timestamp()+interval '300 seconds')",
    )
    .bind(sid)
    .bind(serde_json::to_string(&challenge)?)
    .execute(fx.db())
    .await?;
    let answer = legacy_assertion(options, &id, &mut auth);
    let response = fx.finish_login(sid, &serde_json::to_string(&answer)?).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    let tokens = hex_runs(&body);
    assert_eq!(tokens.len(), 1);
    assert_eq!(
        crate::models::api_token::authenticate_token(fx.db(), tokens[0])
            .await?
            .unwrap()
            .user_id,
        owner
    );
    assert!(!fx.session_exists(sid).await);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn legacy_registration_slots_restart_without_writes(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let account = create_user_session(fx.db(), 3211002, false).await;
    let owner = user_of_session(fx.db(), account).await;
    let recovery = fx.anonymous_session().await;
    crate::models::recovery::set_pending_recovery(
        &mut *fx.db().acquire().await?,
        recovery,
        owner,
        "legacy",
    )
    .await?;
    let signup = fx.anonymous_session().await;
    for (sid, path, target) in [
        (signup, "/signup/passkey/finish", "/signup"),
        (
            account,
            "/settings/security/passkeys/finish",
            "/settings/security",
        ),
        (recovery, "/recover/passkey/finish", "/recover/passkey"),
    ] {
        let handle = if sid == signup { Uuid::new_v4() } else { owner };
        let (state, answer) = legacy_registration(handle, &mut authenticator());
        let json = if sid == signup {
            serde_json::json!({"user_handle":handle,"username":"legacy","email":"legacy@example.com","registration":state})
        } else {
            serde_json::to_value(state)?
        };
        sqlx::query(
            "INSERT INTO webauthn_challenges(session_id,user_id,state,kind,is_cli_auth,expires_at)
             VALUES($1,$2,$3,'registration',false,clock_timestamp()+interval '300 seconds')",
        )
        .bind(sid)
        .bind((sid != signup).then_some(owner))
        .bind(json.to_string())
        .execute(fx.db())
        .await?;
        let response = fx
            .post_form(
                path,
                sid,
                &[
                    ("username", "legacy"),
                    ("email", "legacy@example.com"),
                    ("credential", &serde_json::to_string(&answer)?),
                ],
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], target);
        assert!(fx.flash(sid).await.unwrap().contains("expired"));
        assert!(fx.session_exists(sid).await);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM webauthn_challenges WHERE session_id=$1"
            )
            .bind(sid)
            .fetch_one(fx.db())
            .await?,
            0
        );
    }
    assert!(
        crate::models::recovery::pending_recovery(fx.db(), recovery)
            .await?
            .is_some()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT
            (SELECT count(*) FROM users
            WHERE username='legacy')
            +(SELECT count(*) FROM passkey_credentials)
            +(SELECT count(*) FROM notification_email_requests)
            +(SELECT count(*) FROM notifications)",
        )
        .fetch_one(fx.db())
        .await?,
        0
    );
    fx.register(account, &mut authenticator(), "Restart").await;
    for (sid, base) in [(signup, "/signup/passkey"), (recovery, "/recover/passkey")] {
        let start = fx
            .post_json(
                &format!("{base}/start"),
                Some(sid),
                serde_json::json!({"username":"legacy","email":"legacy@example.com"}),
            )
            .await;
        assert_eq!(start.status(), StatusCode::OK);
        let options = serde_json::from_str(&body_string(start).await)?;
        let answer = authenticator().do_registration(origin(), options).unwrap();
        let response = fx
            .post_form(
                &format!("{base}/finish"),
                sid,
                &[
                    ("username", "legacy"),
                    ("email", "legacy@example.com"),
                    ("credential", &serde_json::to_string(&answer)?),
                ],
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/");
        assert!(!fx.session_exists(sid).await);
    }
    Ok(())
}

// Scope the rendezvous to one request so parallel sqlx tests cannot interfere.
tokio::task_local! {
    static PAUSE: (&'static str, std::sync::Arc<tokio::sync::Barrier>);
}
pub(super) async fn checkpoint(point: &str) {
    if let Ok((wanted, gate)) = PAUSE.try_with(Clone::clone)
        && point == wanted
    {
        gate.wait().await;
        gate.wait().await;
    }
}
pub(super) async fn race<A, B>(point: &'static str, first: A, second: B) -> (Response, B::Output)
where
    A: std::future::Future<Output = Response>,
    B: std::future::Future,
{
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let paused = PAUSE.scope((point, gate.clone()), first);
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(paused, async {
            gate.wait().await;
            let response = second.await;
            gate.wait().await;
            response
        })
    })
    .await
    .expect("competing requests timed out")
}
pub(super) fn assert_lost(response: Response, path: &str) {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], path);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn competing_logins_only_rotate_once(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let mut auth = authenticator();
    let (owner, id) = user_with_passkey(&fx, 3211003, &mut auth).await;
    for (point, cli) in [("extracted", true), ("verified", true), ("verified", false)] {
        let sid = fx.anonymous_session().await;
        let sessions = fx.session_count_of(owner).await;
        let tokens = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM api_tokens WHERE name='arena-cli'")
                .fetch_one(fx.db())
        };
        let before = tokens().await?;
        let answer = fx
            .passkey_login_credential(sid, serde_json::json!({"cli":true}), &id, &mut auth)
            .await;
        session::set_post_login_redirect(fx.db(), sid, "/welcome-back".into()).await?;
        let (loser, winner) = race(point, fx.finish_login(sid, &answer), async {
            let b = if point == "verified" {
                fx.passkey_login_credential(
                    sid,
                    serde_json::json!({"cli":cli,"resume":true}),
                    &id,
                    &mut auth,
                )
                .await
            } else {
                answer.clone()
            };
            let result = fx.finish_login(sid, &b).await;
            assert!(!fx.session_exists(sid).await);
            result
        })
        .await;
        assert_lost(loser, "/login");
        let fresh = fx.assert_winner_cookie(winner.headers(), owner).await;
        if cli {
            assert_eq!(winner.status(), StatusCode::OK);
            assert_eq!(hex_runs(&body_string(winner).await).len(), 1);
        } else {
            assert_eq!(winner.status(), StatusCode::SEE_OTHER);
            assert_eq!(winner.headers()[header::LOCATION], "/welcome-back");
        }
        assert_eq!(tokens().await?, before + i64::from(cli));
        assert_eq!(fx.session_count_of(owner).await, sessions + 1);
        if !cli {
            assert!(
                session::take_post_login_redirect(fx.db(), fresh)
                    .await?
                    .is_none()
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn malformed_cli_answer_consumes_slot_without_login(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let mut auth = authenticator();
    let (owner, id) = user_with_passkey(&fx, 3211004, &mut auth).await;
    let sid = fx.anonymous_session().await;
    let valid = fx
        .passkey_login_credential(sid, serde_json::json!({"cli":true}), &id, &mut auth)
        .await;
    for raw in ["{", &valid] {
        assert_lost(fx.finish_login(sid, raw).await, "/login");
        assert!(fx.flash(sid).await.unwrap().contains("expired"));
    }
    assert_eq!(fx.session_count_of(owner).await, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM api_tokens")
            .fetch_one(fx.db())
            .await?,
        0
    );
    Ok(())
}

// Force the final guarded DELETE to lose after the new session INSERT.
// The update and all business writes must roll back together.
pub(super) async fn expire_during_rotation(pool: &PgPool) -> cja::Result<()> {
    sqlx::query(
        "CREATE FUNCTION expire_sources() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
            UPDATE sessions SET expires_at=clock_timestamp()-interval '1 second'
            WHERE user_id IS NULL;
            RETURN NEW;
         END $$",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER expire_sources BEFORE INSERT ON sessions
         FOR EACH ROW WHEN (NEW.user_id IS NOT NULL) EXECUTE FUNCTION expire_sources()",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn login_expiring_at_delete_records_use_without_token(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let mut auth = authenticator();
    let (owner, id) = user_with_passkey(&fx, 3211006, &mut auth).await;
    let sid = fx.anonymous_session().await;
    let valid = fx
        .passkey_login_credential(sid, serde_json::json!({"cli":true}), &id, &mut auth)
        .await;
    expire_during_rotation(fx.db()).await?;
    assert_lost(fx.finish_login(sid, &valid).await, "/login");
    assert_eq!(fx.session_count_of(owner).await, 1);
    assert!(
        session::get_active_session_by_id(fx.db(), sid)
            .await?
            .is_some()
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT last_used_at IS NOT NULL FROM passkey_credentials WHERE user_id=$1"
        )
        .bind(owner)
        .fetch_one(fx.db())
        .await?
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM api_tokens")
            .fetch_one(fx.db())
            .await?,
        0
    );
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn browser_module_served_by_site_router(pool: PgPool) {
    let response = Fx::new(pool).get_anonymous("/assets/passkeys.mjs").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/javascript");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(body_string(response).await, cja_passkey::CLIENT_JS);
}
