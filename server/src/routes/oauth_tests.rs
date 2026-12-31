//! OAuth provider route tests: the full authorize → approve → code → token
//! → API flow, plus every negative path from the task's success criteria.

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use lazy_regex::{Lazy, Regex, lazy_regex};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::models::api_token::{Permission, SnakeAccess, list_user_tokens};
use crate::models::oauth::{self, NATIVE_REDIRECT_URI as NATIVE, OauthClient};
use crate::routes::oauth::{consent_csrf_key, consent_csrf_message, mint_consent_csrf};
use crate::routes::test_support::{
    api_app, create_user_session, send_api, session_user_id, signed_session_cookie,
};
use crate::state::AppState;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::{Digest, Sha256};

const REDIRECT_URI: &str = "https://client.example/cb";

async fn make_client(db: &PgPool, name: &str, uris: &[&str]) -> oauth::NewOauthClient {
    oauth::create_client(
        db,
        oauth::CreateOauthClientInput {
            name: name.to_string(),
            logo_url: Some("https://client.example/logo.png".to_string()),
            homepage_url: Some("https://client.example".to_string()),
            onboarding_url: None,
            description: None,
            kind: oauth::OauthClientKind::Standard,
            redirect_uris: uris.iter().map(|u| u.to_string()).collect(),
            hosting_domains: vec![],
        },
    )
    .await
    .unwrap()
}

/// A PKCE pair: verifier (43+ chars) and its S256 challenge.
fn make_verifier_pair() -> (String, String) {
    let verifier = "a".repeat(64);
    let challenge = oauth::pkce_s256(&verifier);
    (verifier, challenge)
}

fn authorize_uri(
    client: &OauthClient,
    redirect_uri: &str,
    scope: &str,
    state: &str,
    challenge: &str,
) -> String {
    format!(
        "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        client.public_client_id,
        urlencoding::encode(redirect_uri),
        urlencoding::encode(scope),
        urlencoding::encode(state),
        challenge,
    )
}

async fn make_snake(db: &PgPool, user: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar(
        r#"INSERT INTO battlesnakes (user_id, name, url)
           VALUES ($1, $2, 'https://snake.example') RETURNING battlesnake_id"#,
    )
    .bind(user)
    .bind(name)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn body_string(response: axum::response::Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

struct Fixture {
    state: AppState,
    app: axum::Router,
    cookie: String,
    session_id: Uuid,
    user_id: Uuid,
    client: OauthClient,
    secret: String,
    snakes: [Uuid; 3],
}

impl Fixture {
    async fn new(pool: &PgPool) -> Self {
        let state = AppState::test_from_pool(pool.clone());
        let app = api_app(&state);
        let session_id = create_user_session(pool, 9922001, false).await;
        let user_id = session_user_id(pool, session_id).await;
        let new_client = make_client(pool, "Test Client", &[REDIRECT_URI]).await;
        let snakes = [
            make_snake(pool, user_id, "oauth-a").await,
            make_snake(pool, user_id, "oauth-b").await,
            make_snake(pool, user_id, "oauth-c").await,
        ];
        Self {
            cookie: signed_session_cookie(&state, session_id),
            state,
            app,
            session_id,
            user_id,
            client: new_client.client,
            secret: new_client.secret.expect("standard secret"),
            snakes,
        }
    }

    fn cookie_header(&self) -> (&'static str, String) {
        (
            "cookie",
            format!(
                "{}={}",
                crate::models::session::SESSION_COOKIE_NAME,
                self.cookie
            ),
        )
    }

    fn consent_csrf(&self, challenge: &str, scope: &str) -> String {
        self.consent_csrf_for(REDIRECT_URI, challenge, scope, "xyz")
    }

    fn consent_csrf_for(
        &self,
        redirect_uri: &str,
        challenge: &str,
        scope: &str,
        state: &str,
    ) -> String {
        mint_consent_csrf(
            &consent_csrf_key(self.state.cookie_key.master()),
            &consent_csrf_message(
                self.user_id,
                self.session_id,
                &self.client.public_client_id,
                redirect_uri,
                challenge,
                scope,
                Some(state),
            ),
        )
    }

    /// GET the authorize screen: (status, Location, body, headers).
    async fn get_authorize(
        &self,
        uri: &str,
    ) -> (StatusCode, Option<String>, String, axum::http::HeaderMap) {
        let (name, value) = self.cookie_header();
        let response = self
            .app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header(name, value)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let location = headers
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .map(str::to_string);
        let body = body_string(response).await;
        (status, location, body, headers)
    }

    /// POST the consent decision: (status, Location, body).
    async fn post_decision(&self, fields: &[(&str, &str)]) -> (StatusCode, Option<String>, String) {
        let body = form_encode(fields);
        let (name, value) = self.cookie_header();
        let response = self
            .app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize/decision")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(name, value)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let location = headers
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .map(str::to_string);
        let body = body_string(response).await;
        (status, location, body)
    }

    /// post_decision, but authenticated as a specific session id (the
    /// decision test rotates the session mid-test, DEV-2185).
    async fn post_decision_as(
        &self,
        session_id: Uuid,
        fields: &[(&str, &str)],
    ) -> (StatusCode, Option<String>, String) {
        let body = form_encode(fields);
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            signed_session_cookie(&self.state, session_id)
        );
        let response = self
            .app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize/decision")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let location = headers
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .map(str::to_string);
        let body = body_string(response).await;
        (status, location, body)
    }

    /// Approve with a valid CSRF and the given scope/snakes; returns the raw
    /// code from the redirect.
    async fn approve(
        &self,
        scope: &str,
        challenge: &str,
        snake_access: &str,
        snake_ids: &[Uuid],
        check_email: bool,
    ) -> String {
        let mut fields: Vec<(&str, String)> = vec![
            ("client_id", self.client.public_client_id.clone()),
            ("redirect_uri", REDIRECT_URI.to_string()),
            ("state", "xyz".to_string()),
            ("code_challenge", challenge.to_string()),
            ("scope", scope.to_string()),
            ("csrf", self.consent_csrf(challenge, scope)),
            ("decision", "approve".to_string()),
            ("snake_access", snake_access.to_string()),
        ];
        if check_email {
            fields.push(("email_read", "on".to_string()));
        }
        let mut body = fields
            .iter()
            .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        for id in snake_ids {
            body.push_str(&format!(
                "&snake_ids={}",
                urlencoding::encode(&id.to_string())
            ));
        }

        let (name, value) = self.cookie_header();
        let response = self
            .app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize/decision")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(name, value)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let headers = response.headers().clone();
        let location = headers
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(location.starts_with(REDIRECT_URI), "{location}");
        let code = query_param(&location, "code").expect("code in redirect");
        assert_eq!(query_param(&location, "state").as_deref(), Some("xyz"));
        code
    }

    /// POST the token endpoint: (status, JSON, headers).
    async fn post_token(
        &self,
        fields: &[(&str, &str)],
        basic: Option<(&str, &str)>,
    ) -> (StatusCode, serde_json::Value, axum::http::HeaderMap) {
        let body = form_encode(fields);
        let mut builder = Request::post("/oauth/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some((id, secret)) = basic {
            let credentials = BASE64.encode(format!("{id}:{secret}"));
            builder = builder.header(header::AUTHORIZATION, format!("Basic {credentials}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = body_string(response).await;
        let json = serde_json::from_str(&body).unwrap_or(serde_json::Value::String(body));
        (status, json, headers)
    }

    /// authorize → approve → exchange; returns the access token secret.
    async fn full_flow(&self, scope: &str, snake_access: &str, snake_ids: &[Uuid]) -> String {
        let (verifier, challenge) = make_verifier_pair();
        let code = self
            .approve(scope, &challenge, snake_access, snake_ids, false)
            .await;
        self.exchange(&code, &verifier).await
    }

    /// Exchange a code with the fixture client's credentials.
    async fn exchange(&self, code: &str, verifier: &str) -> String {
        let (status, json, _headers) = self
            .post_token(
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", REDIRECT_URI),
                    ("code_verifier", verifier),
                ],
                Some((&self.client.public_client_id, &self.secret)),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        json["access_token"].as_str().unwrap().to_string()
    }

    async fn active_grant(&self, pool: &PgPool) -> Uuid {
        sqlx::query_scalar!(
            "SELECT id FROM oauth_grants WHERE user_id = $1 AND oauth_client_id = $2 AND revoked_at IS NULL",
            self.user_id,
            self.client.id
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// POST the authorized-apps snake edit; returns the response status.
    async fn post_grant_snake_edit(
        &self,
        grant_id: Uuid,
        snake_access: &str,
        snake_ids: &[Uuid],
    ) -> StatusCode {
        let mut body = form_encode(&[("snake_access", snake_access)]);
        for id in snake_ids {
            body.push_str(&format!(
                "&snake_ids={}",
                urlencoding::encode(&id.to_string())
            ));
        }
        let (name, value) = self.cookie_header();
        let response = self
            .app
            .clone()
            .oneshot(
                Request::post(format!("/settings/authorized-apps/{grant_id}/snakes"))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(name, value)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        response.status()
    }
}

/// Owned-string form encoder for posts built from dynamic values.
fn form_encode_owned(fields: Vec<(String, String)>) -> String {
    let borrowed: Vec<(&str, &str)> = fields
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    form_encode(&borrowed)
}

fn form_encode(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

// ---------------------------------------------------------------------------
// Happy path
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.screen]
// r[verify oauth.approval.email]
// r[verify oauth.access.permissions]
// r[verify oauth.access.selected]
// r[verify oauth.access.account-wide]
async fn full_flow_authorize_to_api(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let scope = "profile.read email.read snakes.read snake.url.read snake.url.write";
    let uri = authorize_uri(&fx.client, REDIRECT_URI, scope, "xyz", &challenge);

    // 1. The approval screen.
    let (status, location, body, headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::OK);
    assert!(location.is_none());
    // Rendered through the full site layout (viewport meta, styles, header)
    // — a bare fragment would lay out at ~980px on phones.
    assert!(
        body.contains("viewport"),
        "consent screen must use the site layout: {body}"
    );
    assert!(body.contains("Test Client"), "{body}");
    for text in [
        Permission::ProfileRead.description(),
        Permission::EmailRead.description(),
        Permission::SnakesRead.description(),
        Permission::SnakeUrlRead.description(),
        Permission::SnakeUrlWrite.description(),
    ] {
        assert!(
            body.contains(text),
            "missing permission line {text:?}: {body}"
        );
    }
    // Exactly one permission checkbox (email.read), default checked; every
    // other permission line is static text.
    assert_eq!(body.matches("name=\"email_read\"").count(), 1, "{body}");
    assert!(checked(&body, "email_read", None));
    assert!(!body.contains("Nothing was approved."));
    assert!(
        body.contains("take control of where your snake runs"),
        "{body}"
    );
    assert!(
        body.contains("It does not limit seeing your snakes or starting games"),
        "{body}"
    );
    assert!(body.contains("min-height: 44px"), "{body}");
    assert_eq!(body.matches("name=\"snake_ids\"").count(), 3, "{body}");
    assert!(body.contains("name=\"csrf\""), "{body}");
    assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
    assert!(
        headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );

    // 2. Approve WITHOUT the email_read key (box unchecked), selected [A, B]
    //    — two snake_ids values prove the RawForm parse.
    let code = fx
        .approve(
            scope,
            &challenge,
            "selected",
            &[fx.snakes[0], fx.snakes[1]],
            false,
        )
        .await;

    // 3. Exchange.
    let (status, json, headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["token_type"], "Bearer");
    assert_eq!(
        json["scope"],
        "profile.read snakes.read snake.url.read snake.url.write"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::PRAGMA], "no-cache");
    let access_token = json["access_token"].as_str().unwrap().to_string();

    // 4. /api/me: 200, email absent (no email.read).
    let (status, body) = send_api(&fx.app, "GET", "/api/me", Some(&access_token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let me: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        me.get("email")
            .map(serde_json::Value::is_null)
            .unwrap_or(true),
        "email must be absent without email.read: {me}"
    );

    // 5. /api/snakes: A and B have url, C (unselected) doesn't.
    let (status, body) = send_api(&fx.app, "GET", "/api/snakes", Some(&access_token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snakes: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    let by_name = |name: &str| {
        snakes
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing: {snakes:?}"))
            .clone()
    };
    let a = by_name("oauth-a");
    let b = by_name("oauth-b");
    let c = by_name("oauth-c");
    assert!(a.get("url").is_some(), "{a}");
    assert!(b.get("url").is_some(), "{b}");
    assert!(
        c.get("url").is_none(),
        "unselected snake url must be redacted: {c}"
    );

    // 6. A forbidden endpoint: 403 (well-formed body so the JSON extractor
    //    passes and the permission check is what fires).
    let (status, body) = send_api(
        &fx.app,
        "POST",
        "/api/games",
        Some(&access_token),
        Some(serde_json::json!({"snakes": []})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "missing permission: games.create");

    // 7. DB invariants: one active grant; its token bound; one live token;
    //    code permissions = the granted set (no email.read).
    let grant = fx.active_grant(&pool).await;
    let token = sqlx::query!(
        "SELECT id, oauth_grant_id FROM api_tokens WHERE user_id = $1 AND revoked_at IS NULL",
        fx.user_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(token.oauth_grant_id, Some(grant));
    let live: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM api_tokens WHERE oauth_grant_id = $1 AND revoked_at IS NULL"#,
        grant
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(live, 1);
    let code_permissions: Vec<String> = sqlx::query_scalar!(
        r#"SELECT p.permission FROM oauth_authorization_code_permissions p
           JOIN oauth_authorization_codes c ON c.id = p.oauth_authorization_code_id
           ORDER BY p.permission"#
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(!code_permissions.contains(&"email.read".to_string()));
    assert!(code_permissions.contains(&"profile.read".to_string()));
}

// ---------------------------------------------------------------------------
// Consent-decision behavior
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.email]
async fn decision_ignores_non_email_permission_subset(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let scope = "profile.read snakes.read";
    let csrf = fx.consent_csrf(&challenge, scope);

    // A stray permissions= key carrying a subset — ignored outright: the
    // code's permissions are the full requested scope.
    let (status, location, _body) = fx
        .post_decision(&[
            ("client_id", &fx.client.public_client_id),
            ("redirect_uri", REDIRECT_URI),
            ("state", "xyz"),
            ("code_challenge", &challenge),
            ("scope", scope),
            ("csrf", &csrf),
            ("decision", "approve"),
            ("snake_access", "all"),
            ("permissions", "profile.read"),
        ])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let code = query_param(&location.unwrap(), "code").unwrap();

    let count: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64"
           FROM oauth_authorization_code_permissions p
           JOIN oauth_authorization_codes c ON c.id = p.oauth_authorization_code_id
           WHERE p.permission = 'snakes.read'"#
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1, "snakes.read must survive the stray subset key");

    // And after exchange the token's scope is the full requested set.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["scope"], "profile.read snakes.read");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.explicit]
async fn decision_rejects_missing_or_forged_csrf(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    let scope = "profile.read";

    let valid_csrf = fx.consent_csrf(&challenge, scope);
    let minted_over_other_challenge = {
        let other = "b".repeat(64);
        fx.consent_csrf(&oauth::pkce_s256(&other), scope)
    };
    let minted_over_other_scope = fx.consent_csrf(&challenge, "profile.read snakes.read");

    let other_session_csrf = mint_consent_csrf(
        &consent_csrf_key(fx.state.cookie_key.master()),
        &consent_csrf_message(
            fx.user_id,
            Uuid::new_v4(),
            &fx.client.public_client_id,
            REDIRECT_URI,
            &challenge,
            scope,
            Some("xyz"),
        ),
    );

    let base = |csrf: &str| {
        vec![
            ("client_id".to_string(), fx.client.public_client_id.clone()),
            ("redirect_uri".to_string(), REDIRECT_URI.to_string()),
            ("state".to_string(), "xyz".to_string()),
            ("code_challenge".to_string(), challenge.clone()),
            ("scope".to_string(), scope.to_string()),
            ("csrf".to_string(), csrf.to_string()),
            ("decision".to_string(), "approve".to_string()),
            ("snake_access".to_string(), "all".to_string()),
        ]
    };

    // (a) csrf absent; (b) different session; (c) different challenge;
    // (d) hidden scope tampered (csrf minted over a wider scope).
    let mut cases: Vec<(&str, Vec<(String, String)>)> = Vec::new();
    let mut no_csrf = base(&valid_csrf);
    no_csrf.retain(|(k, _)| k != "csrf");
    cases.push(("no csrf", no_csrf));
    cases.push(("other session", base(&other_session_csrf)));
    cases.push(("other challenge", base(&minted_over_other_challenge)));
    cases.push(("tampered scope", base(&minted_over_other_scope)));

    for (label, fields) in cases {
        let refs: Vec<(&str, &str)> = fields
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let body = form_encode(&refs);
        let (name, value) = fx.cookie_header();
        let response = fx
            .app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize/decision")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(name, value)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let has_location = headers.contains_key(header::LOCATION);
        let body = body_string(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert!(!has_location, "{label} must never redirect");
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY", "{label}");
    }

    // No code row was created by any variant.
    let codes: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_authorization_codes"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(codes, 0);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.explicit]
async fn decision_rejects_consent_minted_for_another_user(pool: PgPool) {
    use crate::models::session::rotate_session;

    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    let scope = "profile.read";

    // The consent token is minted (rendered) for user A on session S.
    let csrf = fx.consent_csrf(&challenge, scope);

    // A logs out and B logs in on the same browser: logout keeps the row
    // anonymous, and B's login rotates it to a fresh session (DEV-2185) —
    // so A's consent csrf, minted for (A, old session), is doubly stale
    // for B on the new row.
    let user_b = crate::routes::test_support::create_user(&pool, 9922021, false).await;
    let bob_session = rotate_session(&pool, fx.session_id, user_b).await.unwrap();

    // B posts A's form fields and csrf: the token is bound to A's user id,
    // so verification fails — the no-redirect error page, no code minted
    // for B.
    let fields = [
        ("client_id", fx.client.public_client_id.clone()),
        ("redirect_uri", REDIRECT_URI.to_string()),
        ("state", "xyz".to_string()),
        ("code_challenge", challenge.clone()),
        ("scope", scope.to_string()),
        ("csrf", csrf),
        ("decision", "approve".to_string()),
        ("snake_access", "all".to_string()),
    ];
    let refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (status, location, body) = fx.post_decision_as(bob_session.session_id, &refs).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(location.is_none(), "must never redirect");

    let codes: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_authorization_codes"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(codes, 0);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.email]
// r[verify oauth.access.permissions]
async fn only_email_read_may_be_withheld_and_empty_scope_is_valid(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();

    // A request of only email.read, unchecked: a valid zero-permission token.
    let code = fx
        .approve("email.read", &challenge, "all", &[], false)
        .await;
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["scope"], "");

    let token = json["access_token"].as_str().unwrap();
    // The token authenticates (a valid zero-permission token exists) but
    // holds nothing: /api/me names the missing permission.
    let (status, body) = send_api(&fx.app, "GET", "/api/me", Some(token), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "missing permission: profile.read");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.email]
async fn email_read_checked_grants_email(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    crate::routes::test_support::set_github_email(&pool, fx.user_id, Some("dev1766@example.com"))
        .await;
    let (verifier, challenge) = make_verifier_pair();

    // email.read left CHECKED: it is granted, and /api/me returns the email.
    let code = fx
        .approve("profile.read email.read", &challenge, "all", &[], true)
        .await;
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["scope"], "profile.read email.read");
    let token = json["access_token"].as_str().unwrap();
    let (status, body) = send_api(&fx.app, "GET", "/api/me", Some(token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let me: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(me["email"], "dev1766@example.com", "{me}");
}

fn consent_input<'a>(body: &'a str, name: &str, value: Option<&str>) -> &'a str {
    let name = format!("name=\"{name}\"");
    let value = value.map(|v| format!("value=\"{v}\""));
    body.split("<input ")
        .skip(1)
        .map(|rest| rest.split_once('>').unwrap().0)
        .find(|tag| tag.contains(&name) && value.as_ref().is_none_or(|v| tag.contains(v)))
        .expect("missing consent input")
}

fn checked(body: &str, name: &str, value: Option<&str>) -> bool {
    consent_input(body, name, value)
        .split_ascii_whitespace()
        .any(|attr| attr == "checked" || attr.starts_with("checked="))
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn decision_rejects_all_with_checked_snakes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let scope = "snakes.read snake.url.read email.read";
    let csrf = fx.consent_csrf(&challenge, scope);
    let request = [
        ("client_id", fx.client.public_client_id.as_str()),
        ("redirect_uri", REDIRECT_URI),
        ("state", "xyz"),
        ("code_challenge", &challenge),
        ("scope", scope),
        ("csrf", &csrf),
    ];
    let ids = fx.snakes.map(|id| id.to_string());
    let mut fields = request.to_vec();
    fields.extend([("snake_access", "all"), ("decision", "approve")]);
    let mut retry = String::new();
    for (index, id) in ids[..2].iter().enumerate() {
        fields.push(("snake_ids", id));
        let (status, location, body) = fx.post_decision(&fields).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(location.is_none());
        assert!(body.contains("Nothing was approved. You checked snakes while All was selected."));
        assert!(body.contains("/oauth-consent."));
        assert!(checked(&body, "snake_access", Some("selected")));
        assert!(!checked(&body, "snake_access", Some("all")));
        assert!(!checked(&body, "email_read", None));
        for (i, snake) in ids.iter().enumerate() {
            assert_eq!(checked(&body, "snake_ids", Some(snake)), i <= index);
        }
        for (name, value) in request {
            consent_input(&body, name, Some(value));
        }
        retry = body;
    }

    // The retry keeps email checked when the player left it checked.
    let mut with_email = fields.clone();
    with_email.push(("email_read", "on"));
    let (status, location, body) = fx.post_decision(&with_email).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(location.is_none());
    assert!(checked(&body, "email_read", None));

    fields.retain(|(key, _)| *key != "decision");
    fields.push(("decision", "deny"));
    let (status, location, _) = fx.post_decision(&fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = location.unwrap();
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("access_denied")
    );
    assert_eq!(query_param(&location, "state").as_deref(), Some("xyz"));
    assert!(query_param(&location, "code").is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_authorization_codes")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    assert!(
        list_user_tokens(&pool, fx.user_id)
            .await
            .unwrap()
            .is_empty()
    );

    let mut corrected = request
        .map(|(key, _)| {
            let tag = consent_input(&retry, key, None);
            (
                key,
                tag.split_once("value=\"")
                    .unwrap()
                    .1
                    .split('"')
                    .next()
                    .unwrap(),
            )
        })
        .to_vec();
    corrected.extend([
        ("decision", "approve"),
        ("snake_access", "selected"),
        ("snake_ids", &ids[0]),
        ("snake_ids", &ids[1]),
    ]);
    let (status, location, _) = fx.post_decision(&corrected).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let code = query_param(&location.unwrap(), "code").unwrap();
    fx.exchange(&code, &verifier).await;
    let tokens = list_user_tokens(&pool, fx.user_id).await.unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].token.snake_access, SnakeAccess::Selected);
    assert_eq!(
        tokens[0].snake_ids,
        fx.snakes[..2].iter().copied().collect()
    );
    assert!(!tokens[0].permissions.contains(&Permission::EmailRead));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn decision_preserves_valid_snake_modes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    for (mode, ids, expected) in [
        ("all", &fx.snakes[..0], SnakeAccess::All),
        ("selected", &fx.snakes[..1], SnakeAccess::Selected),
        ("selected", &fx.snakes[..0], SnakeAccess::Selected),
    ] {
        fx.full_flow("snakes.read snake.url.read", mode, ids).await;
        let tokens = list_user_tokens(&pool, fx.user_id).await.unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].token.snake_access, expected);
        assert_eq!(tokens[0].snake_ids, ids.iter().copied().collect());
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn decision_rejects_foreign_or_deleted_snakes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    let scope = "snakes.read snake.url.read";

    // Another user's snake.
    let other_session = create_user_session(&pool, 9922003, false).await;
    let other_user = session_user_id(&pool, other_session).await;
    let foreign_snake = make_snake(&pool, other_user, "not-yours").await;

    // One of the user's own snakes, soft-deleted.
    sqlx::query!(
        "UPDATE battlesnakes SET deleted_at = NOW() WHERE battlesnake_id = $1",
        fx.snakes[2]
    )
    .execute(&pool)
    .await
    .unwrap();

    for (label, snake_id) in [
        ("foreign snake", foreign_snake),
        ("own soft-deleted snake", fx.snakes[2]),
    ] {
        let csrf = fx.consent_csrf(&challenge, scope);
        let body = form_encode(&[
            ("client_id", &fx.client.public_client_id),
            ("redirect_uri", REDIRECT_URI),
            ("state", "xyz"),
            ("code_challenge", &challenge),
            ("scope", scope),
            ("csrf", &csrf),
            ("decision", "approve"),
            ("snake_access", "selected"),
        ]) + "&snake_ids="
            + &urlencoding::encode(&snake_id.to_string());
        let (name, value) = fx.cookie_header();
        let response = fx
            .app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize/decision")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(name, value)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let has_location = response.headers().contains_key(header::LOCATION);
        let body = body_string(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert!(!has_location, "{label} must never redirect");

        let codes: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_authorization_codes"#
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(codes, 0, "{label}: no code row");
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.deny]
async fn decision_deny_redirects_without_code(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    let scope = "profile.read";
    let csrf = fx.consent_csrf(&challenge, scope);

    let (status, location, _body) = fx
        .post_decision(&[
            ("client_id", &fx.client.public_client_id),
            ("redirect_uri", REDIRECT_URI),
            ("state", "xyz"),
            ("code_challenge", &challenge),
            ("scope", scope),
            ("csrf", &csrf),
            ("decision", "deny"),
            ("snake_access", "all"),
        ])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = location.unwrap();
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("access_denied")
    );
    assert_eq!(query_param(&location, "state").as_deref(), Some("xyz"));

    let codes: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_authorization_codes"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(codes, 0, "deny must not create a code");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.explicit]
async fn decision_requires_explicit_approve(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    let scope = "profile.read";

    for (label, decision) in [
        ("missing decision", None),
        ("unknown decision", Some("maybe")),
    ] {
        let csrf = fx.consent_csrf(&challenge, scope);
        let mut fields: Vec<(&str, &str)> = vec![
            ("client_id", &fx.client.public_client_id),
            ("redirect_uri", REDIRECT_URI),
            ("state", "xyz"),
            ("code_challenge", &challenge),
            ("scope", scope),
            ("csrf", &csrf),
            ("snake_access", "all"),
        ];
        if let Some(decision) = decision {
            fields.push(("decision", decision));
        }
        let (status, location, _body) = fx.post_decision(&fields).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}");
        assert!(
            location.is_none(),
            "{label} must never redirect: {location:?}"
        );
    }

    let codes: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_authorization_codes"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(codes, 0, "no decision value may approve implicitly");
}

// ---------------------------------------------------------------------------
// Negative tests: authorize
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.request.redirect]
async fn unknown_client_no_redirect(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    let uri = authorize_uri(&fx.client, REDIRECT_URI, "profile.read", "xyz", &challenge).replacen(
        &fx.client.public_client_id,
        "deadbeefdeadbeefdeadbeefdeadbeef",
        1,
    );
    let (status, location, body, headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(location.is_none(), "{location:?}");
    assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
    // The error page doesn't leak whether the client exists.
    assert!(!body.contains("Test Client"), "{body}");

    // A missing client_id is the same error page.
    let (status, location, _body, _headers) = fx
        .get_authorize("/oauth/authorize?redirect_uri=https%3A%2F%2Fclient.example%2Fcb&response_type=code&scope=profile.read&code_challenge=whatever&code_challenge_method=S256")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(location.is_none());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.request.redirect]
async fn unregistered_redirect_uri_no_redirect(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    for bad_uri in [
        "https://evil.example/cb",      // different host
        "https://client.example/cb/",   // trailing slash
        "https://client.example/other", // different path
    ] {
        let uri = authorize_uri(&fx.client, bad_uri, "profile.read", "xyz", &challenge);
        let (status, location, body, headers) = fx.get_authorize(&uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_uri}: {body}");
        assert!(
            location.is_none(),
            "{bad_uri} must never redirect: {location:?}"
        );
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
    }

    // Missing redirect_uri entirely: same error page.
    let uri = format!(
        "/oauth/authorize?client_id={}&response_type=code&scope=profile.read&code_challenge={challenge}&code_challenge_method=S256",
        fx.client.public_client_id
    );
    let (status, location, _body, _headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(location.is_none());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.request.errors]
// r[verify oauth.request.pkce]
async fn missing_challenge_and_plain_method_redirect(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();

    // code_challenge absent → invalid_request, state echoed.
    let uri = format!(
        "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope=profile.read&state=st1&code_challenge_method=S256",
        fx.client.public_client_id,
        urlencoding::encode(REDIRECT_URI),
    );
    let (status, location, _body, _headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = location.unwrap();
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("invalid_request")
    );
    assert_eq!(query_param(&location, "state").as_deref(), Some("st1"));

    // code_challenge_method=plain → invalid_request too.
    let uri = format!(
        "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope=profile.read&state=st2&code_challenge={challenge}&code_challenge_method=plain",
        fx.client.public_client_id,
        urlencoding::encode(REDIRECT_URI),
    );
    let (status, location, _body, _headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = location.unwrap();
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("invalid_request")
    );
    assert_eq!(query_param(&location, "state").as_deref(), Some("st2"));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.request.errors]
// r[verify oauth.request.scopes]
async fn banned_scope_is_invalid_scope(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    for scope in ["tokens.manage profile.read", "admin", "profile.read nope"] {
        let uri = authorize_uri(&fx.client, REDIRECT_URI, scope, "s", &challenge);
        let (status, location, _body, _headers) = fx.get_authorize(&uri).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{scope}");
        assert_eq!(
            query_param(&location.unwrap(), "error").as_deref(),
            Some("invalid_scope"),
            "{scope}"
        );
    }
}

// ---------------------------------------------------------------------------
// Negative tests: token exchange
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.binding]
async fn wrong_verifier_leaves_code_reusable(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    let (status, json, headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &"c".repeat(64)), // wrong verifier
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    // Verifier failure precedes the consume: the same code still works with
    // the right verifier.
    let token = fx.exchange(&code, &verifier).await;
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.replay]
async fn replayed_code_revokes_issued_token(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;
    let token = fx.exchange(&code, &verifier).await;

    // Token works…
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);

    // …then the same code is replayed.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    // The replay revoked the issued token AND its grant.
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let revoked: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar!(
        "SELECT revoked_at FROM oauth_grants WHERE user_id = $1",
        fx.user_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(revoked.is_some(), "no zombie grant after replay");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.lifetime]
async fn expired_code(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    let code_hash = {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(code.as_bytes());
        hex::encode(digest)
    };
    sqlx::query!(
        "UPDATE oauth_authorization_codes SET expires_at = NOW() - INTERVAL '1 second' WHERE code_hash = $1",
        code_hash
    )
    .execute(&pool)
    .await
    .unwrap();

    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.binding]
async fn client_b_cannot_redeem_client_a_code(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let other = make_client(&pool, "Other Client", &["https://other.example/cb"]).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    // B redeems A's unconsumed code: plain invalid_grant (not invalid_client),
    // no side effects.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((
                &other.client.public_client_id,
                other.secret.as_deref().expect("standard secret"),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    // A's code is still unconsumed and redeemable.
    let token = fx.exchange(&code, &verifier).await;
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);

    // Consumed variant: B redeems A's CONSUMED code → invalid_grant with NO
    // revocation of A's token (client check precedes replay).
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((
                &other.client.public_client_id,
                other.secret.as_deref().expect("standard secret"),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "client B must not trigger replay revocation"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.binding]
async fn wrong_redirect_uri_at_exchange(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    // Register a second URI on the fixture client.
    let alt_uri = "https://client.example/cb2";
    sqlx::query!(
        "INSERT INTO oauth_client_redirect_uris (oauth_client_id, uri) VALUES ($1, $2)",
        fx.client.id,
        alt_uri
    )
    .execute(&pool)
    .await
    .unwrap();

    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    // The code was issued for REDIRECT_URI; presenting the (also
    // registered) alt URI is invalid_grant — and the code is NOT consumed,
    // so the right URI still works.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", alt_uri),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    let token = fx.exchange(&code, &verifier).await;
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.request.redirect]
// r[verify oauth.revoke.disabled]
async fn disabled_client_and_revival(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let token = fx.full_flow("profile.read", "all", &[]).await;

    // One successful call stamps last_used_at.
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let used_before: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar!(
        "SELECT last_used_at FROM api_tokens WHERE user_id = $1 AND revoked_at IS NULL",
        fx.user_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(used_before.is_some());

    // A code approved while the client is live (for the exchange below).
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    oauth::set_client_disabled(&pool, fx.client.id, true)
        .await
        .unwrap();

    // (a) authorize shows the error page.
    let uri = authorize_uri(&fx.client, REDIRECT_URI, "profile.read", "xyz", &challenge);
    let (status, location, _body, _headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(location.is_none());

    // The decision handler re-validates too: a disabled client gets the
    // no-redirect error page, never a code.
    let csrf = fx.consent_csrf(&challenge, "profile.read");
    let fields = [
        ("client_id", fx.client.public_client_id.clone()),
        ("redirect_uri", REDIRECT_URI.to_string()),
        ("state", "xyz".to_string()),
        ("code_challenge", challenge.clone()),
        ("scope", "profile.read".to_string()),
        ("csrf", csrf),
        ("decision", "approve".to_string()),
        ("snake_access", "all".to_string()),
    ];
    let refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (status, location, _body) = fx.post_decision(&refs).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(location.is_none());

    // (b) exchange of the pre-disable code is invalid_client.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    assert_eq!(json["error"], "invalid_client");

    // (c) the previously issued token is rejected with no last_used_at bump.
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let used_after: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar!(
        "SELECT last_used_at FROM api_tokens WHERE user_id = $1 AND revoked_at IS NULL",
        fx.user_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        used_before, used_after,
        "rejected token must not stamp last_used_at"
    );

    // Revival: enabling the client revives the same token; revoked_at stays
    // NULL throughout (disable never revokes rows).
    oauth::set_client_disabled(&pool, fx.client.id, false)
        .await
        .unwrap();
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let revoked: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar!(
        "SELECT revoked_at FROM api_tokens WHERE user_id = $1",
        fx.user_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(revoked.is_none());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.revoke.player]
async fn revoked_grant_token_dies(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let token = fx.full_flow("profile.read", "all", &[]).await;
    let grant = fx.active_grant(&pool).await;

    let (name, value) = fx.cookie_header();
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/settings/authorized-apps/{grant}/revoke"))
                .header(name, value)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let revoked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar!("SELECT revoked_at FROM oauth_grants WHERE id = $1", grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(revoked.is_some());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.superseded]
async fn revoke_grant_invalidates_outstanding_codes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    // A live grant via an earlier exchange (the Authorized apps revoke only
    // reaches an existing grant).
    let _token = fx.full_flow("profile.read", "all", &[]).await;
    let grant = fx.active_grant(&pool).await;

    // A second approval, not yet exchanged — the code a client could be
    // holding when the player revokes.
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    let (name, value) = fx.cookie_header();
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/settings/authorized-apps/{grant}/revoke"))
                .header(name, value)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    // The outstanding code cannot resurrect the grant.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    let active: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_grants WHERE user_id = $1 AND oauth_client_id = $2 AND revoked_at IS NULL"#,
        fx.user_id,
        fx.client.id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 0, "no active grant may survive the revoke");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn earlier_code_cannot_supersede_newer_exchange(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    // Approve broad → exchange, then approve narrower → exchange. With
    // create-time deletion, two outstanding codes for one (user, client)
    // can no longer coexist, so this pins the replay half of the name:
    // replaying the old, consumed code must not touch the newer
    // grant/token the second exchange minted. (The exchange-time kill of
    // a coexisting outstanding code — reachable today only via direct
    // SQL — is pinned by `exchange_deletes_coexisting_outstanding_code`
    // below.)
    let earlier = fx
        .approve("profile.read snakes.read", &challenge, "all", &[], false)
        .await;
    let _first_token = fx.exchange(&earlier, &verifier).await;

    let later = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;
    let token = fx.exchange(&later, &verifier).await;

    // The earlier (now consumed) code cannot supersede the newer exchange.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &earlier),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    // The newer exchange's grant and token are still live.
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let active: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_grants WHERE user_id = $1 AND oauth_client_id = $2 AND revoked_at IS NULL"#,
        fx.user_id,
        fx.client.id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 1);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn exchange_deletes_coexisting_outstanding_code(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    // A naturally approved, still-outstanding code.
    let live = fx
        .approve("profile.read snakes.read", &challenge, "all", &[], false)
        .await;

    // Create-time deletion means a second outstanding code can only
    // exist via direct SQL — which is exactly the defense-in-depth line
    // this pins: if the create-time guard ever regresses, exchanging one
    // code must still kill the coexisting one (`delete_outstanding_codes`
    // inside the exchange transaction). The inserted code is fully valid
    // (own verifier/challenge, unexpired, real scope) so the only thing
    // that can fail its redemption is deletion.
    let (other_verifier, other_challenge) = make_verifier_pair();
    let other_code = "0123456789abcdef".repeat(4);
    let other_hash = hex::encode(Sha256::digest(other_code.as_bytes()));
    let other_id: Uuid = sqlx::query_scalar!(
        r#"
        INSERT INTO oauth_authorization_codes
            (oauth_client_id, user_id, redirect_uri, code_hash, code_challenge, snake_access, expires_at)
        VALUES ($1, $2, $3, $4, $5, 'all', NOW() + INTERVAL '10 minutes')
        RETURNING id
        "#,
        fx.client.id,
        fx.user_id,
        REDIRECT_URI,
        other_hash,
        other_challenge
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query!(
        "INSERT INTO oauth_authorization_code_permissions (oauth_authorization_code_id, permission) VALUES ($1, 'profile.read')",
        other_id
    )
    .execute(&pool)
    .await
    .unwrap();

    // Exchanging the live code must delete the coexisting one.
    let token = fx.exchange(&live, &verifier).await;

    let remaining: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_authorization_codes WHERE code_hash = $1"#,
        other_hash
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        remaining, 0,
        "exchange must delete coexisting outstanding codes"
    );

    // The killed code no longer redeems (with its own valid verifier),
    // and — its row being gone, unlike a consumed code — the failed
    // redemption cannot revoke anything.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &other_code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &other_verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    // The exchange's grant and token survive the killed code's failed
    // redemption untouched.
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.superseded]
async fn newer_consent_kills_older_code(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    // Approve broad, then approve narrower — the newer consent must win:
    // the older code dies at approval time, not at exchange time.
    let broad = fx
        .approve("profile.read snakes.read", &challenge, "all", &[], false)
        .await;
    let narrow = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    // The broad code is gone: only one outstanding code per (user, client).
    let outstanding: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64"
           FROM oauth_authorization_codes
           WHERE user_id = $1 AND oauth_client_id = $2 AND consumed_at IS NULL"#,
        fx.user_id,
        fx.client.id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        outstanding, 1,
        "the newer approval must kill the older code"
    );

    // Exchanging the broad code is invalid_grant; the narrow one exchanges
    // and mints exactly the narrower scope.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &broad),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &narrow),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["scope"], "profile.read");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.superseded]
async fn grant_snake_edit_invalidates_outstanding_codes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    // A live grant narrowed to [A], via an earlier exchange.
    let _token = fx
        .full_flow("snakes.read snake.url.read", "selected", &[fx.snakes[0]])
        .await;
    let grant = fx.active_grant(&pool).await;

    // A pre-edit approval selecting [A, B] — the code that could undo the
    // narrowing below.
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve(
            "snakes.read snake.url.read",
            &challenge,
            "selected",
            &[fx.snakes[0], fx.snakes[1]],
            false,
        )
        .await;

    // Re-narrow the live grant to [A].
    let status = fx
        .post_grant_snake_edit(grant, "selected", &[fx.snakes[0]])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // The pre-edit code is dead.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    // The live grant's selection is still exactly [A].
    let rows: Vec<Uuid> = sqlx::query_scalar!(
        "SELECT battlesnake_id FROM api_token_snakes s\n         JOIN api_tokens t ON t.id = s.api_token_id\n         WHERE t.oauth_grant_id = $1 AND t.revoked_at IS NULL",
        grant
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![fx.snakes[0]]);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn edit_grant_can_remove_and_widen_selection(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let token = fx
        .full_flow(
            "snakes.read snake.url.read",
            "selected",
            &[fx.snakes[0], fx.snakes[1]],
        )
        .await;
    let grant = fx.active_grant(&pool).await;

    let url_of = |token: &str, name: &str| {
        let app = fx.app.clone();
        let token = token.to_string();
        let name = name.to_string();
        async move {
            let (status, body) = send_api(&app, "GET", "/api/snakes", Some(&token), None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let snakes: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
            snakes
                .iter()
                .find(|s| s["name"] == name)
                .unwrap()
                .get("url")
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        }
    };

    // Before: both visible.
    assert!(url_of(&token, "oauth-a").await.is_string());
    assert!(url_of(&token, "oauth-b").await.is_string());

    // REMOVING: selected {A, B} → {A} — B's url is redacted on the same
    // token.
    let status = fx
        .post_grant_snake_edit(grant, "selected", &[fx.snakes[0]])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(url_of(&token, "oauth-a").await.is_string());
    assert!(
        url_of(&token, "oauth-b").await.is_null(),
        "removal must take effect on the SAME token"
    );

    // WIDENING: selected → all.
    let status = fx.post_grant_snake_edit(grant, "all", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(url_of(&token, "oauth-a").await.is_string());
    assert!(url_of(&token, "oauth-b").await.is_string());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn grant_snake_edit_rejects_foreign_snake(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let _token = fx
        .full_flow("snakes.read snake.url.read", "selected", &[fx.snakes[0]])
        .await;
    let grant = fx.active_grant(&pool).await;

    let other_session = create_user_session(&pool, 9922004, false).await;
    let other_user = session_user_id(&pool, other_session).await;
    let foreign_snake = make_snake(&pool, other_user, "still-not-yours").await;

    // The edit tries to add another user's snake: rejected (flash error +
    // redirect), and the selection is unchanged.
    let status = fx
        .post_grant_snake_edit(grant, "selected", &[fx.snakes[0], foreign_snake])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let rows: Vec<Uuid> = sqlx::query_scalar!(
        "SELECT battlesnake_id FROM api_token_snakes s\n         JOIN api_tokens t ON t.id = s.api_token_id\n         WHERE t.oauth_grant_id = $1 AND t.revoked_at IS NULL",
        grant
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![fx.snakes[0]], "selection must be unchanged");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn grant_snake_edit_rejects_foreign_grant(pool: PgPool) {
    let fx = Fixture::new(&pool).await;

    // Another user's grant, created through the model layer directly.
    let other_session = create_user_session(&pool, 9922005, false).await;
    let other_user = session_user_id(&pool, other_session).await;
    let other_snake = make_snake(&pool, other_user, "their-snake").await;
    let (verifier, challenge) = make_verifier_pair();
    let code = oauth::create_authorization_code(
        &pool,
        oauth::NewAuthorizationCode {
            client_db_id: fx.client.id,
            user_id: other_user,
            redirect_uri: REDIRECT_URI,
            code_challenge: &challenge,
            permissions: &[Permission::SnakesRead, Permission::SnakeUrlRead],
            snake_access: crate::models::api_token::SnakeAccess::Selected,
            snake_ids: &[other_snake],
        },
    )
    .await
    .unwrap();
    oauth::exchange_authorization_code(&pool, &fx.client, &code, REDIRECT_URI, &verifier)
        .await
        .unwrap()
        .unwrap();
    let other_grant: Uuid = sqlx::query_scalar!(
        "SELECT id FROM oauth_grants WHERE user_id = $1 AND revoked_at IS NULL",
        other_user
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // The fixture user POSTs an edit against the other user's grant
    // (IDOR): rejected, and the other user's grant is untouched.
    let status = fx.post_grant_snake_edit(other_grant, "all", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let rows: Vec<Uuid> = sqlx::query_scalar!(
        "SELECT battlesnake_id FROM api_token_snakes s\n         JOIN api_tokens t ON t.id = s.api_token_id\n         WHERE t.oauth_grant_id = $1 AND t.revoked_at IS NULL",
        other_grant
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![other_snake],
        "the other user's grant must be unchanged"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn grant_snake_edit_waits_for_lock_and_fails_on_revoked_token(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    // Live grant G and token T with snake_access = all.
    let _token = fx.full_flow("snakes.read snake.url.read", "all", &[]).await;
    let grant = fx.active_grant(&pool).await;
    let token_id: Uuid = sqlx::query_scalar!(
        "SELECT id FROM api_tokens WHERE oauth_grant_id = $1 AND revoked_at IS NULL",
        grant
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // Hold the exact (user, client) advisory lock `lock_user_client`
    // builds on a dedicated connection, so the spawned edit must queue
    // behind it — proving the edit takes the lock before writing.
    let key = oauth::user_client_advisory_key(fx.user_id, fx.client.id);
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))",
        key
    )
    .execute(&mut *blocker)
    .await
    .unwrap();

    let user_id = fx.user_id;
    let snake = fx.snakes[0];
    let edit = {
        let pool = pool.clone();
        tokio::spawn(async move {
            oauth::set_grant_snakes(
                &pool,
                grant,
                user_id,
                crate::models::api_token::SnakeAccess::Selected,
                &[snake],
            )
            .await
        })
    };

    // Wait (bounded) until the edit's backend is blocked on the advisory
    // lock — same pg_stat_activity shape as the customizations and
    // play_import deadlock tests.
    let waiting = async {
        loop {
            let waiting: i64 = sqlx::query_scalar!(
                r#"SELECT COUNT(*)::bigint AS "count!" FROM pg_stat_activity WHERE query LIKE 'SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))%' AND wait_event_type = 'Lock' AND datname = current_database()"#
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), waiting)
        .await
        .expect("snake edit never queued on the advisory lock");

    // On a third connection, revoke T while the edit still waits on the
    // lock.
    sqlx::query!(
        "UPDATE api_tokens SET revoked_at = NOW() WHERE id = $1",
        token_id
    )
    .execute(&pool)
    .await
    .unwrap();

    // Release the lock: the edit proceeds, finds no live token (the
    // `revoked_at IS NULL` lookup), and must fail cleanly instead of
    // writing the new selection onto the dead row.
    blocker.commit().await.unwrap();
    let edited = edit.await.unwrap().unwrap();
    assert!(
        !edited,
        "edit must report failure when the token died while it waited"
    );

    let access = sqlx::query_scalar!(
        r#"SELECT snake_access AS "snake_access: crate::models::api_token::SnakeAccess" FROM api_tokens WHERE id = $1"#,
        token_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(access, crate::models::api_token::SnakeAccess::All);
    let rows: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM api_token_snakes WHERE api_token_id = $1"#,
        token_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 0, "nothing was written onto the dead token");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.access.delete]
async fn oauth_delete_only_own_snakes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    // OAuth token with snake.delete (all access, so every snake passes the
    // access check and the creator guard is what decides).
    let token = fx.full_flow("snakes.create snake.delete", "all", &[]).await;

    // DELETE on the player-made C is 403: the client didn't create it.
    let (status, body) = send_api(
        &fx.app,
        "DELETE",
        &format!("/api/snakes/{}", fx.snakes[2]),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "battlesnake was not created by this app");

    // A snake created THROUGH the OAuth token deletes fine, and carries the
    // creator stamp.
    let (status, body) = send_api(
        &fx.app,
        "POST",
        "/api/snakes",
        Some(&token),
        Some(serde_json::json!({
            "name": "app-made",
            "url": "https://app-made.example",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created: Uuid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let stamp: Option<Uuid> = sqlx::query_scalar!(
        "SELECT created_by_oauth_client_id FROM battlesnakes WHERE battlesnake_id = $1",
        created
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stamp, Some(fx.client.id));

    let (status, _body) = send_api(
        &fx.app,
        "DELETE",
        &format!("/api/snakes/{created}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // A missing snake is a 404, not 403.
    let (status, _body) = send_api(
        &fx.app,
        "DELETE",
        &format!("/api/snakes/{}", Uuid::new_v4()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Another user's live snake is ALSO a 404 (never a 403 "not created by
    // this app" — that would be an existence oracle), and the snake
    // survives untouched.
    let other_session = create_user_session(&pool, 9922013, false).await;
    let other_user = session_user_id(&pool, other_session).await;
    let foreign = make_snake(&pool, other_user, "not-yours-either").await;
    let (status, _body) = send_api(
        &fx.app,
        "DELETE",
        &format!("/api/snakes/{foreign}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let owner: Uuid = sqlx::query_scalar!(
        "SELECT user_id FROM battlesnakes WHERE battlesnake_id = $1 AND deleted_at IS NULL",
        foreign
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(owner, other_user, "the foreign snake must survive");

    // Contrast: a personal token with snake.delete deletes the player-made C.
    let personal = crate::models::api_token::create_api_token(
        &pool,
        fx.user_id,
        "personal",
        &[Permission::SnakeDelete],
        crate::models::api_token::SnakeAccess::All,
        &[],
    )
    .await
    .unwrap()
    .secret;
    let (status, _body) = send_api(
        &fx.app,
        "DELETE",
        &format!("/api/snakes/{}", fx.snakes[2]),
        Some(&personal),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

// ---------------------------------------------------------------------------
// Grant lifecycle
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn exchange_is_atomic_code_not_consumed_on_failure(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    // Make the token mint fail mid-transaction.
    sqlx::query!(
        "CREATE FUNCTION fail_token_insert() RETURNS trigger
         LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''injected failure''; END'"
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query!(
        "CREATE TRIGGER fail_token_insert BEFORE INSERT ON api_token_permissions
         FOR EACH ROW EXECUTE FUNCTION fail_token_insert()"
    )
    .execute(&pool)
    .await
    .unwrap();

    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{json}");

    // The whole transaction rolled back: the code is still unconsumed.
    let consumed: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar!("SELECT consumed_at FROM oauth_authorization_codes")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(consumed.is_none(), "consume must roll back with the mint");

    // Drop the fault; the same code exchanges successfully.
    sqlx::query!("DROP TRIGGER fail_token_insert ON api_token_permissions")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query!("DROP FUNCTION fail_token_insert")
        .execute(&pool)
        .await
        .unwrap();
    let token = fx.exchange(&code, &verifier).await;
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn exchange_after_selected_snake_deleted(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve(
            "snakes.read snake.url.read",
            &challenge,
            "selected",
            &[fx.snakes[0], fx.snakes[1]],
            false,
        )
        .await;

    // Snake B is soft-deleted between approve and exchange: the exchange
    // filters soft-deleted snakes out when copying the code's selection
    // into the token (snakes are soft-deleted, so the FK cascade never
    // fires).
    sqlx::query!(
        "UPDATE battlesnakes SET deleted_at = NOW() WHERE battlesnake_id = $1",
        fx.snakes[1]
    )
    .execute(&pool)
    .await
    .unwrap();

    let token = fx.exchange(&code, &verifier).await;
    let (status, body) = send_api(&fx.app, "GET", "/api/snakes", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snakes: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    let a = snakes.iter().find(|s| s["name"] == "oauth-a").unwrap();
    assert!(a.get("url").is_some(), "{a}");
    let c = snakes.iter().find(|s| s["name"] == "oauth-c").unwrap();
    assert!(c.get("url").is_none(), "{c}");

    // The token's snake selection is EXACTLY {A} — the soft-deleted B was
    // dropped at exchange, not carried into api_token_snakes.
    let rows: Vec<Uuid> = sqlx::query_scalar!(
        "SELECT battlesnake_id FROM api_token_snakes s
         JOIN api_tokens t ON t.id = s.api_token_id
         WHERE t.revoked_at IS NULL"
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![fx.snakes[0]],
        "soft-deleted snake must not be copied into the token"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.revoke.replaced]
async fn reauthorize_replaces_grant_and_token(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let first_code = fx
        .approve("profile.read snakes.read", &challenge, "all", &[], false)
        .await;
    let first_token = fx.exchange(&first_code, &verifier).await;

    // Second authorization, narrower scope, exchanged after the first.
    let second_code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;
    let second_token = fx.exchange(&second_code, &verifier).await;

    // The first token died with the rotation; the second works.
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&first_token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send_api(&fx.app, "GET", "/api/snakes", Some(&second_token), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}"); // no snakes.read
    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&second_token), None).await;
    assert_eq!(status, StatusCode::OK);

    // Exactly one active grant; the old grant row is revoked.
    let active: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_grants
           WHERE user_id = $1 AND oauth_client_id = $2 AND revoked_at IS NULL"#,
        fx.user_id,
        fx.client.id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 1);
    let total: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_grants WHERE user_id = $1"#,
        fx.user_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(total, 2);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.revoke.selection]
async fn edit_grant_snakes_takes_effect_immediately(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let token = fx
        .full_flow("snakes.read snake.url.read", "selected", &[fx.snakes[0]])
        .await;
    let token_row = fx.active_grant(&pool).await;
    let token_id: Uuid = sqlx::query_scalar!(
        "SELECT id FROM api_tokens WHERE oauth_grant_id = $1 AND revoked_at IS NULL",
        token_row
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // Before: A visible, B redacted.
    let url_of = |token: &str, name: &str| {
        let app = fx.app.clone();
        let token = token.to_string();
        let name = name.to_string();
        async move {
            let (status, body) = send_api(&app, "GET", "/api/snakes", Some(&token), None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let snakes: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
            snakes
                .iter()
                .find(|s| s["name"] == name)
                .unwrap()
                .get("url")
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        }
    };
    assert!(url_of(&token, "oauth-a").await.is_string());
    assert!(url_of(&token, "oauth-b").await.is_null());

    // Edit the selection to BOTH A and B (repeated keys prove the parse).
    let (name, value) = fx.cookie_header();
    let body = form_encode(&[
        ("snake_access", "selected"),
        ("snake_ids", &fx.snakes[0].to_string()),
    ]) + "&snake_ids="
        + &urlencoding::encode(&fx.snakes[1].to_string());
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/settings/authorized-apps/{token_row}/snakes"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(name, value)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    // Same token secret, same row: now B's url is visible too.
    assert!(url_of(&token, "oauth-a").await.is_string());
    assert!(
        url_of(&token, "oauth-b").await.is_string(),
        "edit must take effect on the SAME token"
    );
    let token_id_after: Uuid = sqlx::query_scalar!(
        "SELECT id FROM api_tokens WHERE oauth_grant_id = $1 AND revoked_at IS NULL",
        token_row
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(token_id, token_id_after, "no re-issue");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn edit_grant_can_switch_all_to_selected(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let token = fx.full_flow("snakes.read snake.url.read", "all", &[]).await;
    let grant = fx.active_grant(&pool).await;

    // All → selected [A].
    let (name, value) = fx.cookie_header();
    let body = form_encode(&[
        ("snake_access", "selected"),
        ("snake_ids", &fx.snakes[0].to_string()),
    ]);
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/settings/authorized-apps/{grant}/snakes"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(name, value)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let (status, body) = send_api(&fx.app, "GET", "/api/snakes", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snakes: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    let a = snakes.iter().find(|s| s["name"] == "oauth-a").unwrap();
    let b = snakes.iter().find(|s| s["name"] == "oauth-b").unwrap();
    assert!(a.get("url").is_some(), "{a}");
    assert!(b.get("url").is_none(), "{b}");

    let access: String = sqlx::query_scalar!(
        "SELECT snake_access FROM api_tokens WHERE oauth_grant_id = $1 AND revoked_at IS NULL",
        grant
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(access, "selected");
    let rows: Vec<Uuid> = sqlx::query_scalar!(
        "SELECT battlesnake_id FROM api_token_snakes s
         JOIN api_tokens t ON t.id = s.api_token_id
         WHERE t.oauth_grant_id = $1 AND t.revoked_at IS NULL",
        grant
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![fx.snakes[0]]);
}

const NO_AUTHORIZED_APPS: &str = "You haven't authorized any applications.";
static GRANT_REVOKE_FORM: Lazy<Regex> =
    lazy_regex!(r#"<form\b[^>]*\saction="/settings/authorized-apps/[^"/]+/revoke""#);

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn authorized_apps_page_renders(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    fx.full_flow("profile.read snake.url.read", "selected", &[fx.snakes[0]])
        .await;

    let (status, _location, body, headers) = fx.get_authorize("/settings/authorized-apps").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains(NO_AUTHORIZED_APPS));
    assert!(GRANT_REVOKE_FORM.is_match(&body));
    assert!(body.contains("Test Client"), "{body}");
    assert!(body.contains("oauth-a"), "{body}");
    assert!(
        body.contains(Permission::SnakeUrlRead.description()),
        "{body}"
    );
    // Anti-framing: the page (and its POSTs) refuse framing.
    assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
    assert!(
        headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'"),
        "authorized apps page must refuse framing"
    );

    // Another user's session: not listed, and their revoke 404s.
    let other_session = create_user_session(&pool, 9922002, false).await;
    let grant = fx.active_grant(&pool).await;
    let cookie = signed_session_cookie(&fx.state, other_session);
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::get("/settings/authorized-apps")
                .header(
                    header::COOKIE,
                    format!("{}={cookie}", crate::models::session::SESSION_COOKIE_NAME),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_string(response).await;
    assert!(!body.contains("Test Client"), "{body}");

    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/settings/authorized-apps/{grant}/revoke"))
                .header(
                    header::COOKIE,
                    format!("{}={cookie}", crate::models::session::SESSION_COOKIE_NAME),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.revoke.player]
async fn token_revoke_via_api_kills_grant(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let token = fx.full_flow("profile.read", "all", &[]).await;
    let grant = fx.active_grant(&pool).await;
    let token_id: Uuid = sqlx::query_scalar!(
        "SELECT id FROM api_tokens WHERE oauth_grant_id = $1 AND revoked_at IS NULL",
        grant
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // DELETE /api/tokens/{id} with a session: the grant dies inside
    // models::api_token::revoke_token.
    let (name, value) = fx.cookie_header();
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::delete(format!("/api/tokens/{token_id}"))
                .header(name, value)
                .header(header::ORIGIN, "https://example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let (status, _body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let revoked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar!("SELECT revoked_at FROM oauth_grants WHERE id = $1", grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(revoked.is_some());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.superseded]
async fn token_revoke_invalidates_outstanding_codes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    // Approve → exchange → token T.
    let _token = fx.full_flow("profile.read", "all", &[]).await;
    let grant = fx.active_grant(&pool).await;
    let token_id: Uuid = sqlx::query_scalar!(
        "SELECT id FROM api_tokens WHERE oauth_grant_id = $1 AND revoked_at IS NULL",
        grant
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // Approve again → C2, still outstanding.
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    // DELETE /api/tokens/{T} with a personal token holding tokens.manage
    // (superset scope so the token-revocation guard allows it).
    let manager = crate::models::api_token::create_api_token(
        &pool,
        fx.user_id,
        "manager",
        &[Permission::TokensManage, Permission::ProfileRead],
        crate::models::api_token::SnakeAccess::All,
        &[],
    )
    .await
    .unwrap()
    .secret;
    let (status, body) = send_api(
        &fx.app,
        "DELETE",
        &format!("/api/tokens/{token_id}"),
        Some(&manager),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // The outstanding code cannot re-mint the revoked grant.
    let (status, json, _headers) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", &verifier),
            ],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_grant");

    let active: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_grants WHERE user_id = $1 AND oauth_client_id = $2 AND revoked_at IS NULL"#,
        fx.user_id,
        fx.client.id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 0);
}

// ---------------------------------------------------------------------------
// Token-endpoint client auth
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.token.credentials]
async fn token_endpoint_basic_auth_and_dual_method(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;

    let exchange_fields = |code: &str| {
        vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", REDIRECT_URI.to_string()),
            ("code_verifier", verifier.clone()),
        ]
    };

    // Form-body credentials work with no Basic header.
    let fields = exchange_fields(&code);
    let refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut with_client = refs.clone();
    with_client.push(("client_id", &fx.client.public_client_id));
    with_client.push(("client_secret", &fx.secret));
    let (status, json, _headers) = fx.post_token(&with_client, None).await;
    assert_eq!(status, StatusCode::OK, "{json}");

    // A new code for the Basic-auth variants.
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;
    let fields = exchange_fields(&code);
    let refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // Basic with percent-encoded halves authenticates.
    let encoded_id = urlencoding::encode(&fx.client.public_client_id).to_string();
    let encoded_secret = urlencoding::encode(&fx.secret).to_string();
    let basic: Option<(&str, &str)> = Some((encoded_id.as_str(), encoded_secret.as_str()));
    let (status, json, _headers) = fx.post_token(&refs, basic).await;
    assert_eq!(status, StatusCode::OK, "{json}");

    // Both Basic header AND body credentials → 400 invalid_request.
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;
    let fields = exchange_fields(&code);
    let mut refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    refs.push(("client_id", &fx.client.public_client_id));
    let (status, json, _headers) = fx.post_token(&refs, basic).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_request");

    // Malformed base64 → 401 invalid_client.
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::AUTHORIZATION, "Basic !!!not-base64!!!")
                .body(Body::from(form_encode(&[])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // No colon in the decoded value → 401 invalid_client.
    let no_colon = BASE64.encode("id-without-colon");
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::AUTHORIZATION, format!("Basic {no_colon}"))
                .body(Body::from(form_encode(&[])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Wrong secret → 401 invalid_client.
    let code = fx
        .approve("profile.read", &challenge, "all", &[], false)
        .await;
    let fields = exchange_fields(&code);
    let refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (status, json, headers) = fx
        .post_token(&refs, Some((&fx.client.public_client_id, "wrong-secret")))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    assert_eq!(json["error"], "invalid_client");
    assert_eq!(headers[header::WWW_AUTHENTICATE], "Basic");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    // Missing grant_type → unsupported_grant_type; missing params →
    // invalid_request. (Order: client auth first.)
    let (status, json, _headers) = fx
        .post_token(&[], Some((&fx.client.public_client_id, &fx.secret)))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "unsupported_grant_type");
    let (status, json, _headers) = fx
        .post_token(
            &[("grant_type", "authorization_code")],
            Some((&fx.client.public_client_id, &fx.secret)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_request");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn token_endpoint_rejects_malformed_bodies(pool: PgPool) {
    let fx = Fixture::new(&pool).await;

    // A duplicate parameter fails serde_urlencoded parsing → invalid_request,
    // not invalid_client/unsupported_grant_type.
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=authorization_code&grant_type=authorization_code",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = body_string(response).await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_request");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    // A JSON body (with a JSON content type) → invalid_request too.
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    "{\"grant_type\":\"authorization_code\",\"code\":\"x\"}",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_string(response).await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_request");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn token_endpoint_invalid_utf8_still_returns_json_error(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(vec![0xff]))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = body_string(response).await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["error"], "invalid_request");
}

// ---------------------------------------------------------------------------
// Admin
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn oauth_client_admin_lifecycle(pool: PgPool) {
    let fx = Fixture::new(&pool).await;

    // Non-admin session: 403.
    let (status, location, _body, _headers) = fx.get_authorize("/admin/oauth-clients").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(location.is_none());

    // Admin session drives the real forms.
    let admin_session = create_user_session(&pool, 9922010, true).await;
    let admin_cookie = signed_session_cookie(&fx.state, admin_session);
    let cookie = format!(
        "{}={admin_cookie}",
        crate::models::session::SESSION_COOKIE_NAME
    );

    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/admin/oauth-clients")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, cookie.clone())
                .body(Body::from(form_encode(&[
                    ("name", "Admin Made"),
                    ("kind", "hosting_provider"),
                    ("logo_url", "https://made.example/logo.png"),
                    ("homepage_url", "https://made.example"),
                    (
                        "redirect_uris",
                        "https://made.example/cb\nhttps://made.example/cb2\n\n",
                    ),
                    ("onboarding_url", "https://made.example/start"),
                    ("description", "We run your snake"),
                    ("hosting_domains", "made.com\nsub.made.com"),
                ])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = body_string(response).await;
    assert!(body.contains("client_secret"), "{body}");
    assert!(body.contains("shown once"), "{body}");

    // The created client verifies via authenticate_client and carries both
    // redirect URIs (blank lines skipped).
    let created = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, public_client_id FROM oauth_clients WHERE name = 'Admin Made'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let secret = body
        .split(|c: char| !c.is_ascii_hexdigit())
        .find(|run| run.len() == 64 && *run != created.1)
        .expect("one-time secret in page")
        .to_string();
    let authenticated = oauth::authenticate_client(&pool, &created.1, Some(&secret))
        .await
        .unwrap();
    assert!(authenticated.is_some());
    assert_eq!(
        authenticated.unwrap().kind,
        oauth::OauthClientKind::HostingProvider
    );
    let uris = oauth::get_client_with_uris(&pool, created.0)
        .await
        .unwrap()
        .unwrap()
        .redirect_uris;
    assert_eq!(
        uris,
        vec![
            "https://made.example/cb".to_string(),
            "https://made.example/cb2".to_string()
        ]
    );
    let stored = oauth::get_client_with_uris(&pool, created.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.hosting_domains,
        vec!["made.com".to_string(), "sub.made.com".to_string()],
        "hosting domains are stored and ordered"
    );
    assert_eq!(
        stored.client.onboarding_url.as_deref(),
        Some("https://made.example/start")
    );
    assert_eq!(
        stored.client.description.as_deref(),
        Some("We run your snake")
    );

    // Rotate: the old secret stops working, the new one works.
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/admin/oauth-clients/{}/rotate", created.0))
                .header(header::COOKIE, cookie.clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let rotate_body = body_string(response).await;
    let new_secret = rotate_body
        .split(|c: char| !c.is_ascii_hexdigit())
        .find(|run| run.len() == 64 && *run != created.1 && *run != secret)
        .unwrap()
        .to_string();
    assert!(
        oauth::authenticate_client(&pool, &created.1, Some(&secret))
            .await
            .unwrap()
            .is_none(),
        "old secret must stop working"
    );
    assert!(
        oauth::authenticate_client(&pool, &created.1, Some(&new_secret))
            .await
            .unwrap()
            .is_some()
    );

    // Disable: authenticate_client returns None (even with the good secret).
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/admin/oauth-clients/{}/disable", created.0))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(
        oauth::authenticate_client(&pool, &created.1, Some(&new_secret))
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn admin_create_rejects_javascript_urls(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let admin_session = create_user_session(&pool, 9922011, true).await;
    let admin_cookie = signed_session_cookie(&fx.state, admin_session);
    let cookie = format!(
        "{}={admin_cookie}",
        crate::models::session::SESSION_COOKIE_NAME
    );

    for (label, logo_url, homepage_url) in [
        ("javascript homepage", "", "javascript:alert(1)"),
        ("javascript logo", "javascript:alert(1)", ""),
        ("data homepage", "", "data:text/html,alert(1)"),
    ] {
        let response = fx
            .app
            .clone()
            .oneshot(
                Request::post("/admin/oauth-clients")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::from(form_encode(&[
                        ("name", "XSS Client"),
                        ("kind", "standard"),
                        ("logo_url", logo_url),
                        ("homepage_url", homepage_url),
                        ("redirect_uris", "https://xss.example/cb"),
                    ])))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "{label}: rejected with a flash redirect"
        );

        let count: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_clients WHERE name = 'XSS Client'"#
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "{label}: no client row may be created");
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.app.redirect-uris]
async fn admin_create_validates_redirect_uris(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let admin_session = create_user_session(&pool, 9922012, true).await;
    let admin_cookie = signed_session_cookie(&fx.state, admin_session);
    let cookie = format!(
        "{}={admin_cookie}",
        crate::models::session::SESSION_COOKIE_NAME
    );

    let post_create = |uris: &str| {
        let app = fx.app.clone();
        let cookie = cookie.clone();
        let uris = uris.to_string();
        async move {
            app.oneshot(
                Request::post("/admin/oauth-clients")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(form_encode(&[
                        ("name", "URI Test Client"),
                        ("kind", "standard"),
                        ("logo_url", ""),
                        ("homepage_url", ""),
                        ("redirect_uris", &uris),
                    ])))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    // Rejected: non-loopback http, fragment, unparseable, and loopback
    // lookalikes (a subdomain or userinfo trick must not pass as loopback).
    for uris in [
        "http://example.com/cb",
        "https://x.example/cb#frag",
        "not a uri at all",
        "http://localhost.evil.com/cb",
        "http://127.0.0.1.evil.com/cb",
        "http://localhost@evil.com/cb",
    ] {
        let response = post_create(uris).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{uris}");
        let count: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_clients WHERE name = 'URI Test Client'"#
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "{uris}: no client row");
    }

    // Accepted: loopback http (for local development).
    let response = post_create("http://127.0.0.1:8080/cb").await;
    assert_eq!(response.status(), StatusCode::OK);
    let client = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, public_client_id FROM oauth_clients WHERE name = 'URI Test Client'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let uris = oauth::get_client_with_uris(&pool, client.0)
        .await
        .unwrap()
        .unwrap()
        .redirect_uris;
    assert_eq!(uris, vec!["http://127.0.0.1:8080/cb".to_string()]);

    // Duplicate lines collapse to one registration (a duplicate would hit
    // the composite PK and 500).
    let response = post_create("https://dup.example/cb\nhttps://dup.example/cb").await;
    assert_eq!(response.status(), StatusCode::OK);
    let dup = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, public_client_id FROM oauth_clients WHERE name = 'URI Test Client' ORDER BY created_at DESC",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_ne!(dup.0, client.0);
    let uris = oauth::get_client_with_uris(&pool, dup.0)
        .await
        .unwrap()
        .unwrap()
        .redirect_uris;
    assert_eq!(
        uris,
        vec!["https://dup.example/cb".to_string()],
        "duplicate lines must collapse"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn admin_hosting_create_requires_and_validates_domains(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let admin_session = create_user_session(&pool, 9922013, true).await;
    let admin_cookie = signed_session_cookie(&fx.state, admin_session);
    let cookie = format!(
        "{}={admin_cookie}",
        crate::models::session::SESSION_COOKIE_NAME
    );

    let app = fx.app.clone();
    let post = |fields: Vec<(String, String)>| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            app.oneshot(
                Request::post("/admin/oauth-clients")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(form_encode_owned(fields)))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    // Hosting kind with no domains at all: flash redirect, no client row.
    let response = post(vec![
        ("name".to_string(), "No Domains".to_string()),
        ("kind".to_string(), "hosting_provider".to_string()),
        ("logo_url".to_string(), "".to_string()),
        ("homepage_url".to_string(), "".to_string()),
        (
            "redirect_uris".to_string(),
            "https://nd.example/cb".to_string(),
        ),
        (
            "onboarding_url".to_string(),
            "https://nd.example/start".to_string(),
        ),
        ("hosting_domains".to_string(), "".to_string()),
    ])
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_clients WHERE name = 'No Domains'"#
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 0);

    // Missing onboarding URL: rejected too.
    let response = post(vec![
        ("name".to_string(), "No Onboarding".to_string()),
        ("kind".to_string(), "hosting_provider".to_string()),
        ("logo_url".to_string(), "".to_string()),
        ("homepage_url".to_string(), "".to_string()),
        (
            "redirect_uris".to_string(),
            "https://no.example/cb".to_string(),
        ),
        ("hosting_domains".to_string(), "no.example".to_string()),
    ])
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_clients WHERE name = 'No Onboarding'"#
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 0);

    // Invalid domain shapes: `-bad.com` (leading hyphen), `nodot` (one
    // label), `s%ftmax.com` (bad char). NOTE `softmax.com.evil.io` is
    // VALID-shaped — it's a matching concern, not a shape concern, and the
    // endpoint tests cover it.
    for domain in ["-bad.com", "nodot", "s%ftmax.com"] {
        let response = post(vec![
            ("name".to_string(), "Bad Domain".to_string()),
            ("kind".to_string(), "hosting_provider".to_string()),
            ("logo_url".to_string(), "".to_string()),
            ("homepage_url".to_string(), "".to_string()),
            (
                "redirect_uris".to_string(),
                "https://bd.example/cb".to_string(),
            ),
            (
                "onboarding_url".to_string(),
                "https://bd.example/start".to_string(),
            ),
            ("hosting_domains".to_string(), domain.to_string()),
        ])
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{domain}");
        let count: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_clients WHERE name = 'Bad Domain'"#
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "{domain}: no client row");
    }

    // Non-ASCII domain (Cyrillic \u{0430}): rejected. The flash names the
    // punycode form — read it back through the session's error flash.
    let response = post(vec![
        ("name".to_string(), "IDN Domain".to_string()),
        ("kind".to_string(), "hosting_provider".to_string()),
        ("logo_url".to_string(), "".to_string()),
        ("homepage_url".to_string(), "".to_string()),
        (
            "redirect_uris".to_string(),
            "https://idn.example/cb".to_string(),
        ),
        (
            "onboarding_url".to_string(),
            "https://idn.example/start".to_string(),
        ),
        (
            "hosting_domains".to_string(),
            "softm\u{0430}x.com".to_string(),
        ),
    ])
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_clients WHERE name = 'IDN Domain'"#
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "non-ASCII domain must be rejected");
    let admin_session_id = sqlx::query_scalar!(
        "SELECT session_id FROM sessions WHERE user_id = (SELECT user_id FROM github_identities WHERE github_id = 9922013)"
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let flash = sqlx::query_scalar!(
        "SELECT flash_message FROM sessions WHERE session_id = $1",
        admin_session_id
    )
    .fetch_one(&pool)
    .await
    .unwrap()
    .unwrap_or_default();
    assert!(flash.contains("ASCII"), "flash: {flash}");
    assert!(flash.contains("xn--softmx-7nf.com"), "flash: {flash}");

    // IP-shaped domain (1.2.3.4): rejected — no real TLD is numeric.
    let response = post(vec![
        ("name".to_string(), "IP Domain".to_string()),
        ("kind".to_string(), "hosting_provider".to_string()),
        ("logo_url".to_string(), "".to_string()),
        ("homepage_url".to_string(), "".to_string()),
        (
            "redirect_uris".to_string(),
            "https://ip.example/cb".to_string(),
        ),
        (
            "onboarding_url".to_string(),
            "https://ip.example/start".to_string(),
        ),
        ("hosting_domains".to_string(), "1.2.3.4".to_string()),
    ])
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM oauth_clients WHERE name = 'IP Domain'"#
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "IP-shaped domain must be rejected");
    let admin_session_id = sqlx::query_scalar!(
        "SELECT session_id FROM sessions WHERE user_id = (SELECT user_id FROM github_identities WHERE github_id = 9922013)"
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let flash = sqlx::query_scalar!(
        "SELECT flash_message FROM sessions WHERE session_id = $1",
        admin_session_id
    )
    .fetch_one(&pool)
    .await
    .unwrap()
    .unwrap_or_default();
    assert!(flash.contains("IP address"), "flash: {flash}");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn admin_standard_kind_ignores_or_omits_hosting_fields(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let admin_session = create_user_session(&pool, 9922014, true).await;
    let admin_cookie = signed_session_cookie(&fx.state, admin_session);
    let cookie = format!(
        "{}={admin_cookie}",
        crate::models::session::SESSION_COOKIE_NAME
    );

    let app = fx.app.clone();
    let post = |fields: Vec<(String, String)>| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            app.oneshot(
                Request::post("/admin/oauth-clients")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(form_encode_owned(fields)))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    // Omitted entirely (the pre-hosting form shape): still creates — pins
    // the `#[serde(default)]` on hosting_domains.
    let response = post(vec![
        ("name".to_string(), "Plain Standard".to_string()),
        ("kind".to_string(), "standard".to_string()),
        ("logo_url".to_string(), "".to_string()),
        ("homepage_url".to_string(), "".to_string()),
        (
            "redirect_uris".to_string(),
            "https://plain.example/cb".to_string(),
        ),
    ])
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Present but blank: fields ignored for standard kind.
    let response = post(vec![
        ("name".to_string(), "Blank Fields Standard".to_string()),
        ("kind".to_string(), "standard".to_string()),
        ("logo_url".to_string(), "".to_string()),
        ("homepage_url".to_string(), "".to_string()),
        (
            "redirect_uris".to_string(),
            "https://blank.example/cb".to_string(),
        ),
        ("onboarding_url".to_string(), "".to_string()),
        ("description".to_string(), "".to_string()),
        ("hosting_domains".to_string(), "".to_string()),
    ])
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Neither standard client carries hosting data.
    for name in ["Plain Standard", "Blank Fields Standard"] {
        let client = sqlx::query_as::<_, (Uuid,)>("SELECT id FROM oauth_clients WHERE name = $1")
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap();
        let stored = oauth::get_client_with_uris(&pool, client.0)
            .await
            .unwrap()
            .unwrap();
        assert!(stored.hosting_domains.is_empty(), "{name}");
        assert!(stored.client.onboarding_url.is_none(), "{name}");
        assert!(stored.client.description.is_none(), "{name}");
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn admin_hosting_create_collapses_domains_after_normalization(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let admin_session = create_user_session(&pool, 9922015, true).await;
    let admin_cookie = signed_session_cookie(&fx.state, admin_session);
    let cookie = format!(
        "{}={admin_cookie}",
        crate::models::session::SESSION_COOKIE_NAME
    );

    let response = fx
        .app
        .oneshot(
            Request::post("/admin/oauth-clients")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, cookie)
                .body(Body::from(form_encode_owned(vec![
                    ("name".to_string(), "Case Folded Host".to_string()),
                    ("kind".to_string(), "hosting_provider".to_string()),
                    (
                        "redirect_uris".to_string(),
                        "https://host.example/cb".to_string(),
                    ),
                    (
                        "onboarding_url".to_string(),
                        "https://host.example/start".to_string(),
                    ),
                    (
                        "hosting_domains".to_string(),
                        "softmax.com\nSoftMax.com".to_string(),
                    ),
                ])))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let domains: Vec<String> = sqlx::query_scalar(
        "SELECT domain FROM oauth_client_hosting_domains d JOIN oauth_clients c ON c.id = d.oauth_client_id WHERE c.name = $1",
    )
    .bind("Case Folded Host")
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(domains, vec!["softmax.com"]);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn consent_screen_renders_no_javascript_urls(pool: PgPool) {
    let fx = Fixture::new(&pool).await;

    // A row inserted directly with javascript: URLs (bypassing admin
    // validation) must not reach href/src on the consent screen — defense
    // in depth at render.
    let public_client_id = "cafe0000deadbeefcafe0000deadbeef".to_string();
    sqlx::query!(
        r#"
        INSERT INTO oauth_clients (public_client_id, secret_hash, name, logo_url, homepage_url)
        VALUES ($1, 'never-authenticated', 'Evil Client', 'javascript:alert(1)', 'javascript:alert(1)')
        "#,
        public_client_id
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query!(
        "INSERT INTO oauth_client_redirect_uris (oauth_client_id, uri) SELECT id, $2 FROM oauth_clients WHERE public_client_id = $1",
        public_client_id,
        REDIRECT_URI
    )
    .execute(&pool)
    .await
    .unwrap();

    let (_verifier, challenge) = make_verifier_pair();
    let uri = format!(
        "/oauth/authorize?client_id={public_client_id}&redirect_uri={}&response_type=code&scope=profile.read&code_challenge={challenge}&code_challenge_method=S256",
        urlencoding::encode(REDIRECT_URI),
    );
    let (status, _location, body, headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Evil Client"), "{body}");
    assert!(
        !body.contains("href=\"javascript:"),
        "javascript: homepage must not render as a link: {body}"
    );
    assert!(
        !body.contains("src=\"javascript:"),
        "javascript: logo must not render as an image: {body}"
    );
    assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
}

// ---------------------------------------------------------------------------
// Login resume
// ---------------------------------------------------------------------------

mod resume {
    use super::*;
    use crate::github::auth::GitHubOAuthConfig;
    use crate::models::session;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    async fn github_mocks() -> MockServer {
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
                "id": 424299,
                "login": "resume-login",
                "name": "Resume User",
                "email": null,
                "avatar_url": "https://example.com/a.png",
            })))
            .mount(&server)
            .await;
        server
    }

    struct ResumeFixture {
        app: axum::Router,
        state: AppState,
        session_id: Uuid,
        pool: PgPool,
    }

    impl ResumeFixture {
        async fn new(pool: PgPool, github: &MockServer) -> Self {
            let mut state = AppState::test_from_pool(pool.clone());
            let config = std::sync::Arc::get_mut(&mut state.config).expect("unique config Arc");
            config.github = Some(GitHubOAuthConfig {
                client_id: "client".into(),
                client_secret: "secret".into(),
                redirect_uri: "https://arena.example/auth/github/callback".into(),
                oauth_url: github.uri(),
                token_url: format!("{}/login/oauth/access_token", github.uri()),
                api_url: github.uri(),
            });
            let session = session::create_session(&pool).await.unwrap();
            let app = crate::routes::routes(state.clone())
                .expect("asset router")
                .into_router();
            Self {
                app,
                state,
                session_id: session.session_id,
                pool,
            }
        }

        fn cookie(&self) -> String {
            format!(
                "{}={}",
                crate::models::session::SESSION_COOKIE_NAME,
                signed_session_cookie(&self.state, self.session_id)
            )
        }

        async fn login_round_trip(&mut self, with_marker: bool) -> Option<String> {
            // The initiator (with or without the resume marker).
            let initiate = if with_marker {
                "/auth/github?resume=true"
            } else {
                "/auth/github"
            };
            let response = self
                .app
                .clone()
                .oneshot(
                    Request::get(initiate)
                        .header(header::COOKIE, self.cookie())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            // The GitHub authorize redirect carries a state we don't know;
            // set it directly like the callback tests do.
            session::set_github_oauth_state_with_cli(
                &self.pool,
                self.session_id,
                "test-state".to_string(),
                false,
            )
            .await
            .unwrap();

            let response = self
                .app
                .clone()
                .oneshot(
                    Request::get("/auth/github/callback?code=mock_code_1&state=test-state")
                        .header(header::COOKIE, self.cookie())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == StatusCode::SEE_OTHER {
                // DEV-2185: login rotates the session. Follow it so the
                // next round primes state on the row the browser now
                // holds (the ORDER BY keeps the follow deterministic
                // regardless of surviving rows).
                self.session_id = sqlx::query_scalar!(
                    "SELECT s.session_id FROM sessions s
                     JOIN github_identities gi ON gi.user_id = s.user_id
                     WHERE gi.github_id = $1
                     ORDER BY s.created_at DESC
                     LIMIT 1",
                    424299_i64
                )
                .fetch_one(&self.pool)
                .await
                .unwrap();
                response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .map(str::to_string)
            } else {
                None
            }
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    // r[verify oauth.request.login]
    async fn login_resume_returns_to_authorize(pool: PgPool) {
        let github = github_mocks().await;
        let mut fx = ResumeFixture::new(pool.clone(), &github).await;
        let client = make_client(&pool, "Resume Client", &[REDIRECT_URI]).await;
        let (_verifier, challenge) = make_verifier_pair();
        let authorize_uri = authorize_uri(
            &client.client,
            REDIRECT_URI,
            "profile.read",
            "xyz",
            &challenge,
        );

        // Anonymous authorize → 303 to the login initiator; the request is
        // stored on the session.
        let response = fx
            .app
            .clone()
            .oneshot(
                Request::get(authorize_uri.clone())
                    .header(header::COOKIE, fx.cookie())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(location, "/login?resume=true");
        let stored: Option<String> = sqlx::query_scalar!(
            "SELECT post_login_redirect FROM sessions WHERE session_id = $1",
            fx.session_id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.as_deref(), Some(authorize_uri.as_str()));

        // Login WITH the marker: the callback lands back on the authorize URI.
        let final_location = fx.login_round_trip(true).await.expect("303 callback");
        assert_eq!(final_location, authorize_uri);
        let cleared: Option<String> = sqlx::query_scalar!(
            "SELECT post_login_redirect FROM sessions WHERE session_id = $1",
            fx.session_id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(cleared.is_none(), "take clears the stored path");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn stale_resume_is_cleared_by_normal_login(pool: PgPool) {
        let github = github_mocks().await;
        let mut fx = ResumeFixture::new(pool.clone(), &github).await;
        let client = make_client(&pool, "Resume Client", &[REDIRECT_URI]).await;
        let (_verifier, challenge) = make_verifier_pair();
        let authorize_uri = authorize_uri(
            &client.client,
            REDIRECT_URI,
            "profile.read",
            "xyz",
            &challenge,
        );

        // An abandoned consent parks its request…
        session::set_post_login_redirect(&pool, fx.session_id, authorize_uri)
            .await
            .unwrap();

        // …then an unrelated login (no marker) wipes it and lands on /.
        let final_location = fx.login_round_trip(false).await.expect("303 callback");
        assert_eq!(final_location, "/");
        let cleared: Option<String> = sqlx::query_scalar!(
            "SELECT post_login_redirect FROM sessions WHERE session_id = $1",
            fx.session_id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(cleared.is_none());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn welcome_back_login_returns_to_welcome_back(pool: PgPool) {
        let github = github_mocks().await;
        let mut fx = ResumeFixture::new(pool.clone(), &github).await;

        // A signed-out visit parks /welcome-back on the session…
        let response = fx
            .app
            .clone()
            .oneshot(
                Request::get(crate::routes::welcome_back::PATH)
                    .header(header::COOKIE, fx.cookie())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // …and its sign-in button (which carries the marker) comes back to it.
        let final_location = fx.login_round_trip(true).await.expect("303 callback");
        assert_eq!(final_location, crate::routes::welcome_back::PATH);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn saved_paths_outside_the_allowlist_are_not_resumed(pool: PgPool) {
        let github = github_mocks().await;
        let mut fx = ResumeFixture::new(pool.clone(), &github).await;

        for path in [
            "/me",
            "/welcome-back/../admin",
            "/welcome-backdoor",
            "//evil.example/oauth/authorize",
            "https://evil.example/welcome-back",
        ] {
            session::set_post_login_redirect(&pool, fx.session_id, path.to_string())
                .await
                .unwrap();
            let final_location = fx.login_round_trip(true).await.expect("303 callback");
            assert_eq!(final_location, "/", "resumed to {path}");
        }
    }
}

async fn native_fixture(pool: &PgPool) -> Fixture {
    let mut fx = Fixture::new(pool).await;
    let created = oauth::create_client(
        pool,
        oauth::CreateOauthClientInput {
            name: "Native".into(),
            logo_url: None,
            homepage_url: None,
            onboarding_url: None,
            description: None,
            hosting_domains: vec![],
            kind: oauth::OauthClientKind::Public,
            redirect_uris: vec![NATIVE.into()],
        },
    )
    .await
    .unwrap();
    assert!(created.secret.is_none());
    assert!(created.client.secret_hash.is_none());
    fx.client = created.client;
    fx
}

/// POST the native client's consent decision with an explicit choice
/// (approve/deny, all/selected, optional snake ids); returns the redirect
/// location. Denials land here too: the location carries `error=…`
/// instead of a `code`.
async fn native_decision_with(
    fx: &Fixture,
    scope: &str,
    challenge: &str,
    decision: &str,
    snake_access: &str,
    snake_ids: &[Uuid],
) -> String {
    let csrf = fx.consent_csrf_for(NATIVE, challenge, scope, "xyz");
    // The id strings must outlive `fields`, which borrows them.
    let ids: Vec<String> = snake_ids.iter().map(Uuid::to_string).collect();
    let mut fields = vec![
        ("client_id", fx.client.public_client_id.as_str()),
        ("redirect_uri", NATIVE),
        ("code_challenge", challenge),
        ("state", "xyz"),
        ("scope", scope),
        ("csrf", csrf.as_str()),
        ("decision", decision),
        ("snake_access", snake_access),
    ];
    for id in &ids {
        fields.push(("snake_ids", id.as_str()));
    }
    let (status, location, body) = fx.post_decision(&fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let location = location.unwrap();
    assert!(location.starts_with(&format!("{NATIVE}?")));
    assert_eq!(query_param(&location, "state").as_deref(), Some("xyz"));
    location
}

async fn native_decision(fx: &Fixture, scope: &str, challenge: &str) -> String {
    native_decision_with(fx, scope, challenge, "approve", "all", &[]).await
}

/// authorize → approve → exchange for the native client; returns the access
/// token. `scope` must be in canonical `Permission::ALL` order — the token
/// response's `scope` is asserted to equal it.
async fn native_token(fx: &Fixture, scope: &str, snake_access: &str, snake_ids: &[Uuid]) -> String {
    let (verifier, challenge) = make_verifier_pair();
    let location =
        native_decision_with(fx, scope, &challenge, "approve", snake_access, snake_ids).await;
    let code = query_param(&location, "code").expect("code in redirect");
    let (status, json, _) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", NATIVE),
                ("code_verifier", verifier.as_str()),
                ("client_id", fx.client.public_client_id.as_str()),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["scope"], scope);
    json["access_token"].as_str().unwrap().to_string()
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_authorization_limits(pool: PgPool) {
    let fx = native_fixture(&pool).await;
    let (_, challenge) = make_verifier_pair();
    let uri = authorize_uri(&fx.client, NATIVE, "profile.read", "xyz", &challenge);
    for bad in [
        uri.replace("S256", "plain"),
        uri.replace(&format!("&code_challenge={challenge}"), ""),
    ] {
        let (status, location, _, _) = fx.get_authorize(&bad).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            query_param(&location.unwrap(), "error").as_deref(),
            Some("invalid_request")
        );
    }
    let wrong = authorize_uri(&fx.client, REDIRECT_URI, "profile.read", "xyz", &challenge);
    for registered in [false, true] {
        if registered {
            sqlx::query(
                "INSERT INTO oauth_client_redirect_uris (oauth_client_id, uri) VALUES ($1,$2)",
            )
            .bind(fx.client.id)
            .bind(REDIRECT_URI)
            .execute(&pool)
            .await
            .unwrap();
        }
        let (status, location, body, _) = fx.get_authorize(&wrong).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(location.is_none());
        assert!(body.contains("Authorization error"));
    }
    // A public client may now request several write scopes; an allowed one
    // must not rescue a refused one in the same request.
    for extra in ["email.read", "snake.delete", "tokens.manage", "admin"] {
        let scope = format!("profile.read games.create {extra}");
        let (status, location, _, _) = fx
            .get_authorize(&authorize_uri(
                &fx.client, NATIVE, &scope, "xyz", &challenge,
            ))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        for url in [
            location.unwrap(),
            native_decision(&fx, &scope, &challenge).await,
        ] {
            assert_eq!(query_param(&url, "error").as_deref(), Some("invalid_scope"));
            assert!(query_param(&url, "code").is_none());
        }
    }
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM oauth_authorization_codes WHERE oauth_client_id=$1)"
        )
        .bind(fx.client.id)
        .fetch_one(&pool)
        .await
        .unwrap()
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_verifier_length_limits(pool: PgPool) {
    let fx = native_fixture(&pool).await;
    for (length, expected) in [
        (42, StatusCode::BAD_REQUEST),
        (43, StatusCode::OK),
        (128, StatusCode::OK),
        (129, StatusCode::BAD_REQUEST),
    ] {
        // Match the challenge even outside the allowed range to isolate the length check.
        let verifier = "a".repeat(length);
        let challenge = oauth::pkce_s256(&verifier);
        let location = native_decision(&fx, "profile.read", &challenge).await;
        let code = query_param(&location, "code").unwrap();
        let (status, json, _) = fx
            .post_token(
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", NATIVE),
                    ("code_verifier", &verifier),
                    ("client_id", &fx.client.public_client_id),
                ],
                None,
            )
            .await;
        assert_eq!(status, expected, "verifier length {length}");
        if expected == StatusCode::OK {
            assert!(json["access_token"].is_string());
        } else {
            assert_eq!(json["error"], "invalid_grant");
        }
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_exchange_requires_pkce_and_no_credentials(pool: PgPool) {
    let fx = native_fixture(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let scope = "profile.read snakes.read games.read";
    let (status, _, body, _) = fx
        .get_authorize(&authorize_uri(&fx.client, NATIVE, scope, "xyz", &challenge))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("name=\"csrf\""));
    assert!(checked(&body, "snake_access", Some("all")));
    assert!(!checked(&body, "snake_access", Some("selected")));
    for id in fx.snakes {
        assert!(!checked(&body, "snake_ids", Some(&id.to_string())));
    }
    assert!(body.contains("/oauth-consent."));
    assert!(!body.contains("Nothing was approved."));
    let code = query_param(&native_decision(&fx, scope, &challenge).await, "code").unwrap();
    let id = fx.client.public_client_id.as_str();
    let fields = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", NATIVE),
        ("code_verifier", verifier.as_str()),
        ("client_id", id),
    ];
    for secret in ["", "attempt"] {
        let mut form = fields.to_vec();
        form.push(("client_secret", secret));
        let (status, json, _) = fx.post_token(&form, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json["error"], "invalid_client");
        let (status, json, headers) = fx.post_token(&fields[..4], Some((id, secret))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json["error"], "invalid_client");
        assert_eq!(headers[header::WWW_AUTHENTICATE], "Basic");
    }
    let (status, json, _) = fx.post_token(&fields, Some((id, "attempt"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"], "invalid_request");
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::AUTHORIZATION, "Bearer invalid")
                .body(Body::from(form_encode(&fields)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body_string(response).await).unwrap()["error"],
        "invalid_client"
    );
    let mut missing = fields.to_vec();
    missing.remove(3);
    let (status, json, _) = fx.post_token(&missing, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"], "invalid_request");
    let wrong = "b".repeat(64);
    for (index, value) in [(2, REDIRECT_URI), (3, wrong.as_str())] {
        let mut bad = fields;
        bad[index].1 = value;
        let (status, json, _) = fx.post_token(&bad, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["error"], "invalid_grant");
    }
    assert!(
        oauth::set_client_disabled(&pool, fx.client.id, true)
            .await
            .unwrap()
    );
    let (status, json, _) = fx.post_token(&fields, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json["error"], "invalid_client");
    assert!(
        oauth::set_client_disabled(&pool, fx.client.id, false)
            .await
            .unwrap()
    );
    let (status, json, headers) = fx.post_token(&fields, None).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(json["scope"], scope);
    let token = json["access_token"].as_str().unwrap();
    let (status, body) = send_api(&fx.app, "GET", "/api/me", Some(token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["email"].is_null());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_replay_requires_redirect_and_verifier(pool: PgPool) {
    let fx = native_fixture(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = query_param(
        &native_decision(&fx, "profile.read", &challenge).await,
        "code",
    )
    .unwrap();
    let fields = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("client_id", fx.client.public_client_id.as_str()),
        ("redirect_uri", NATIVE),
        ("code_verifier", verifier.as_str()),
    ];
    let (status, json, _) = fx.post_token(&fields, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["scope"], "profile.read");
    let token = json["access_token"].as_str().unwrap();
    let grant = fx.active_grant(&pool).await;
    let wrong = "b".repeat(64);
    for (uri, proof, revoke) in [
        (NATIVE, wrong.as_str(), false),
        (REDIRECT_URI, verifier.as_str(), false),
        (NATIVE, verifier.as_str(), true),
    ] {
        if revoke {
            sqlx::query("UPDATE oauth_authorization_codes SET expires_at=NOW() - interval '1 second' WHERE oauth_client_id=$1").bind(fx.client.id).execute(&pool).await.unwrap();
        }
        let mut retry = fields;
        retry[3].1 = uri;
        retry[4].1 = proof;
        let (status, json, _) = fx.post_token(&retry, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["error"], "invalid_grant");
        let (status, _) = send_api(&fx.app, "GET", "/api/me", Some(token), None).await;
        assert_eq!(
            status,
            if revoke {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::OK
            }
        );
        assert_eq!(
            sqlx::query_scalar::<_, bool>(
                "SELECT revoked_at IS NOT NULL FROM oauth_grants WHERE id=$1"
            )
            .bind(grant)
            .fetch_one(&pool)
            .await
            .unwrap(),
            revoke
        );
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.approval.screen]
async fn native_consent_lists_write_permissions(pool: PgPool) {
    let fx = native_fixture(&pool).await;
    let (_, challenge) = make_verifier_pair();
    let scope = Permission::OAUTH_PUBLIC_REQUESTABLE
        .iter()
        .map(|permission| permission.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let (status, location, body, _) = fx
        .get_authorize(&authorize_uri(
            &fx.client, NATIVE, &scope, "xyz", &challenge,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(location.is_none());
    for permission in Permission::OAUTH_PUBLIC_REQUESTABLE {
        assert!(
            body.contains(permission.description()),
            "missing consent line for {}: {body}",
            permission.as_str()
        );
    }
    // The snake picker is always rendered: both access modes, one checkbox
    // per fixture snake.
    assert!(
        body.contains(r#"name="snake_access" value="all""#),
        "{body}"
    );
    assert!(
        body.contains(r#"name="snake_access" value="selected""#),
        "{body}"
    );
    assert_eq!(body.matches(r#"name="snake_ids""#).count(), 3, "{body}");
    // email.read and snake.delete stay refused for public clients: their
    // lines (and the email checkbox) must not appear on the screen.
    assert!(
        !body.contains(Permission::EmailRead.description()),
        "{body}"
    );
    assert!(
        !body.contains(Permission::SnakeDelete.description()),
        "{body}"
    );
    assert!(!body.contains(r#"name="email_read""#), "{body}");
}

async fn assert_native_game_created(fx: &Fixture, token: &str) {
    let (status, body) = send_api(
        &fx.app,
        "POST",
        "/api/games",
        Some(token),
        Some(serde_json::json!({ "snakes": [fx.snakes[0]] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let game: serde_json::Value = serde_json::from_str(&body).unwrap();
    Uuid::parse_str(game["id"].as_str().expect("game id")).expect("valid game UUID");
}

async fn assert_native_profile(fx: &Fixture, token: &str) {
    let (status, body) = send_api(&fx.app, "GET", "/api/me", Some(token), None).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let profile: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(profile["id"], fx.user_id.to_string());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_write_permissions_work_on_their_endpoints(pool: PgPool) {
    let fx = native_fixture(&pool).await;

    // Each token is revoked by the next exchange, so each is used before
    // the next one is minted. Only the listed scope is requested, proving
    // each permission alone.

    // games.create: any of the player's snakes (the picker never narrows
    // game creation).
    let token = native_token(&fx, "games.create", "all", &[]).await;
    assert_native_game_created(&fx, &token).await;

    // snakes.create: the app registers a snake for the player.
    let token = native_token(&fx, "snakes.create", "all", &[]).await;
    let (status, body) = send_api(
        &fx.app,
        "POST",
        "/api/snakes",
        Some(&token),
        Some(serde_json::json!({
            "name": "app-made",
            "url": "https://app-made.example"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(created["name"], "app-made");
    assert!(created.get("url").is_none(), "{created}");

    // snake.url.read (with the snakes.read the list endpoint requires):
    // every snake's url is present, the created one included.
    let token = native_token(&fx, "snakes.read snake.url.read", "all", &[]).await;
    let (status, body) = send_api(&fx.app, "GET", "/api/snakes", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    assert_eq!(list.len(), 4, "three fixture snakes plus app-made: {body}");
    let mut urls = std::collections::BTreeMap::new();
    for snake in &list {
        assert!(snake["url"].is_string(), "url missing: {snake}");
        urls.insert(
            snake["name"].as_str().unwrap().to_string(),
            snake["url"].as_str().unwrap().to_string(),
        );
    }
    assert_eq!(
        urls.get("app-made").map(String::as_str),
        Some("https://app-made.example")
    );
    assert_eq!(
        urls.get("oauth-a").map(String::as_str),
        Some("https://snake.example")
    );

    // snake.url.write: move where a snake runs.
    let token = native_token(&fx, "snake.url.write", "all", &[]).await;
    let (status, body) = send_api(
        &fx.app,
        "PUT",
        &format!("/api/snakes/{}", fx.snakes[0]),
        Some(&token),
        Some(serde_json::json!({ "url": "https://moved.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
    let snake_id = fx.snakes[0].to_string();
    assert_eq!(updated["id"], snake_id);
    assert!(updated.get("url").is_none(), "{updated}");

    // The write-only token cannot see the URL. Read it back with a fresh grant.
    let token = native_token(&fx, "snakes.read snake.url.read", "all", &[]).await;
    let (status, body) = send_api(&fx.app, "GET", "/api/snakes", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    let moved = list
        .iter()
        .find(|snake| snake["id"] == snake_id)
        .expect("updated snake");
    assert_eq!(moved["url"], "https://moved.example");

    // snake.edit: rename a snake (url untouched).
    let token = native_token(&fx, "snake.edit", "all", &[]).await;
    let (status, body) = send_api(
        &fx.app,
        "PUT",
        &format!("/api/snakes/{}", fx.snakes[0]),
        Some(&token),
        Some(serde_json::json!({ "name": "renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let renamed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(renamed["id"], snake_id);
    assert_eq!(renamed["name"], "renamed");

    // snake.compete: enter a leaderboard.
    let leaderboard_id: Uuid =
        sqlx::query_scalar("SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let token = native_token(&fx, "snake.compete", "all", &[]).await;
    let (status, body) = send_api(
        &fx.app,
        "POST",
        &format!("/api/leaderboards/{leaderboard_id}/entries"),
        Some(&token),
        Some(serde_json::json!({ "battlesnake_id": fx.snakes[0] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let entry: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(entry["battlesnake_id"], snake_id);
    assert!(
        entry["active"].as_bool().expect("entry active flag"),
        "{entry}"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.revoke.replaced]
async fn native_upgrade_keeps_old_token_until_exchange(pool: PgPool) {
    let fx = native_fixture(&pool).await;
    let read_only = "profile.read snakes.read games.read";
    let upgrade = "profile.read snakes.read games.read games.create";
    let old_token = native_token(&fx, read_only, "all", &[]).await;

    assert_native_profile(&fx, &old_token).await;
    let (status, body) = send_api(
        &fx.app,
        "POST",
        "/api/games",
        Some(&old_token),
        Some(serde_json::json!({ "snakes": [fx.snakes[0]] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
    assert_eq!(body, "missing permission: games.create");

    // Denying the upgrade: access_denied, no code, and the old token (a
    // second device) keeps working.
    let (_, challenge) = make_verifier_pair();
    let denied = native_decision_with(&fx, upgrade, &challenge, "deny", "all", &[]).await;
    assert_eq!(
        query_param(&denied, "error").as_deref(),
        Some("access_denied")
    );
    assert!(query_param(&denied, "code").is_none());
    assert_native_profile(&fx, &old_token).await;

    // Approving without exchanging: the old token is still the live one —
    // replacement happens at the exchange, not at approval.
    let (verifier, challenge) = make_verifier_pair();
    let approved = native_decision_with(&fx, upgrade, &challenge, "approve", "all", &[]).await;
    let code = query_param(&approved, "code").expect("code in redirect");
    assert_native_profile(&fx, &old_token).await;

    // Exchanging: the new token gains games.create; the old one 401s.
    let (status, json, _) = fx
        .post_token(
            &[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", NATIVE),
                ("code_verifier", verifier.as_str()),
                ("client_id", fx.client.public_client_id.as_str()),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["scope"], upgrade);
    let new_token = json["access_token"].as_str().unwrap();
    assert_native_profile(&fx, new_token).await;
    assert_native_game_created(&fx, new_token).await;
    let (status, body) = send_api(&fx.app, "GET", "/api/me", Some(&old_token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");
    assert_eq!(body, "Invalid or revoked token");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.access.selected]
async fn native_selected_token_covers_snakes_it_creates(pool: PgPool) {
    let fx = native_fixture(&pool).await;
    let token = native_token(
        &fx,
        "snakes.create snake.url.read snake.edit",
        "selected",
        &[fx.snakes[0]],
    )
    .await;

    // A snake created by a selected token joins that token's selection:
    // assert on the 201 itself (the scope was loaded before the snake
    // existed, so a regression here would redact `url`).
    let (status, body) = send_api(
        &fx.app,
        "POST",
        "/api/snakes",
        Some(&token),
        Some(serde_json::json!({
            "name": "app-made",
            "url": "https://app-made.example"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(created["url"], "https://app-made.example", "body: {body}");
    let created_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // The created snake is in the selection: editing it succeeds.
    let (status, body) = send_api(
        &fx.app,
        "PUT",
        &format!("/api/snakes/{created_id}"),
        Some(&token),
        Some(serde_json::json!({ "name": "app-renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let renamed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(renamed["id"], created_id.to_string());
    assert_eq!(renamed["name"], "app-renamed");

    // snakes[1] was neither picked nor created through this token.
    let (status, body) = send_api(
        &fx.app,
        "PUT",
        &format!("/api/snakes/{}", fx.snakes[1]),
        Some(&token),
        Some(serde_json::json!({ "name": "outside" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
    assert_eq!(
        body,
        format!("battlesnake {} is not in this token's access", fx.snakes[1])
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.token.credentials]
async fn confidential_clients_still_require_secrets(pool: PgPool) {
    let mut fx = Fixture::new(&pool).await;
    let (verifier, challenge) = make_verifier_pair();
    for hosting in [false, true] {
        if hosting {
            let created = oauth::create_client(
                &pool,
                oauth::CreateOauthClientInput {
                    name: "Provider".into(),
                    logo_url: None,
                    homepage_url: None,
                    onboarding_url: Some("https://made.example/start".into()),
                    description: Some("We run your snake".into()),
                    hosting_domains: vec!["made.com".into()],
                    kind: oauth::OauthClientKind::HostingProvider,
                    redirect_uris: vec![REDIRECT_URI.into()],
                },
            )
            .await
            .unwrap();
            fx.client = created.client;
            fx.secret = created.secret.expect("hosting secret");
        }
        for basic in [false, true] {
            let code = fx
                .approve("games.create", &challenge, "all", &[], false)
                .await;
            let id = fx.client.public_client_id.as_str();
            let mut fields = vec![
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", REDIRECT_URI),
                ("code_verifier", verifier.as_str()),
            ];
            let credentials = if basic {
                Some((id, fx.secret.as_str()))
            } else {
                fields.push(("client_id", id));
                for secret in [None, Some("wrong")] {
                    let mut bad = fields.clone();
                    if let Some(secret) = secret {
                        bad.push(("client_secret", secret));
                    }
                    let (status, json, _) = fx.post_token(&bad, None).await;
                    assert_eq!(status, StatusCode::UNAUTHORIZED);
                    assert_eq!(json["error"], "invalid_client");
                }
                fields.push(("client_secret", &fx.secret));
                None
            };
            let (status, json, _) = fx.post_token(&fields, credentials).await;
            assert_eq!(status, StatusCode::OK, "{json}");
            assert_eq!(json["scope"], "games.create");
            assert!(json["access_token"].is_string());
        }
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn public_admin_lifecycle(pool: PgPool) {
    let mut fx = Fixture::new(&pool).await;
    fx.cookie = signed_session_cookie(&fx.state, create_user_session(&pool, 9922010, true).await);
    let (_, cookie) = fx.cookie_header();
    let list = "/admin/oauth-clients";
    let (status, _, page, _) = fx.get_authorize(list).await;
    assert_eq!(status, StatusCode::OK);
    let (_, create) = page
        .split_once(r#"action="/admin/oauth-clients""#)
        .expect("create form");
    let (create, _) = create.split_once("</form>").unwrap();
    let (_, kind) = create
        .split_once(r#"<select id="oc-kind" name="kind">"#)
        .expect("client kind selector");
    let (kind, _) = kind.split_once("</select>").unwrap();
    assert!(kind.contains(r#"<option value="standard" selected>"#));
    assert!(kind.contains(r#"<option value="public">"#));
    assert!(create.contains(&format!(
        "Public clients require only <code>{NATIVE}</code>"
    )));

    let before = oauth::list_clients(&pool).await.unwrap().len();
    for (uris, valid) in [
        ("http://localhost/cb".to_owned(), false),
        ("https://arena.battlesnake.com/wrong".to_owned(), false),
        (format!("{NATIVE}/"), false),
        (format!("{NATIVE}\n{REDIRECT_URI}"), false),
        (format!(" {NATIVE} \n{NATIVE}"), true),
    ] {
        let response = fx
            .app
            .clone()
            .oneshot(
                Request::post(list)
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form_encode(&[
                        ("name", "Native"),
                        ("kind", "public"),
                        ("redirect_uris", &uris),
                    ])))
                    .unwrap(),
            )
            .await
            .unwrap();
        let clients = oauth::list_clients(&pool).await.unwrap();
        if !valid {
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()[header::LOCATION], list);
            assert_eq!(clients.len(), before);
            continue;
        }
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(clients.len(), before + 1);
        let entry = clients.iter().find(|c| c.client.name == "Native").unwrap();
        let client = &entry.client;
        assert_eq!(client.kind, oauth::OauthClientKind::Public);
        assert!(client.secret_hash.is_none());
        assert_eq!(entry.redirect_uris, [NATIVE]);
        let base = format!("{list}/{}", client.id);
        for body in [body_string(response).await, fx.get_authorize(list).await.2] {
            assert!(body.contains(&client.public_client_id));
            assert!(body.contains(NATIVE));
            assert!(!body.contains("client_secret"));
            assert!(!body.contains(&format!("{base}/rotate")));
            assert!(body.contains(&format!("{base}/disable")));
            assert!(body.contains(&format!("{list}/{}/rotate", fx.client.id)));
        }
        for action in ["rotate", "disable", "enable"] {
            let response = fx
                .app
                .clone()
                .oneshot(
                    Request::post(format!("{base}/{action}"))
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if action == "rotate" {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            } else {
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(response.headers()[header::LOCATION], list);
            }
            let stored = oauth::get_client_by_id(&pool, client.id)
                .await
                .unwrap()
                .unwrap();
            assert!(stored.secret_hash.is_none());
            assert_eq!(stored.disabled_at.is_some(), action == "disable");
            if action == "disable" {
                assert!(
                    fx.get_authorize(list)
                        .await
                        .2
                        .contains(&format!("{base}/enable"))
                );
            }
        }
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn anonymous_apple_association_only_claims_callback(pool: PgPool) {
    let app = api_app(&AppState::test_from_pool(pool));
    let response = app
        .oneshot(
            Request::get("/.well-known/apple-app-site-association")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert!(!response.headers().contains_key(header::LOCATION));
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let json: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "webcredentials":{"apps":["2U6LPQ7AH5.com.coreyja.battlesnake"]},
            "applinks":{"details":[{"appIDs":["2U6LPQ7AH5.com.coreyja.battlesnake"],"components":[{"/":"/oauth/native/callback"}]}]}
        })
    );
    assert_eq!(
        NATIVE,
        "https://arena.battlesnake.com/oauth/native/callback"
    );
    assert_eq!(
        json["applinks"]["details"][0]["components"][0]["/"],
        url::Url::parse(NATIVE).unwrap().path()
    );
}

async fn native_standings(pool: &PgPool, scope: &str) -> ([Uuid; 3], StatusCode, String) {
    let fx = native_fixture(pool).await;
    let (verifier, challenge) = make_verifier_pair();
    let code = query_param(&native_decision(&fx, scope, &challenge).await, "code").unwrap();
    let fields = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", NATIVE),
        ("code_verifier", verifier.as_str()),
        ("client_id", fx.client.public_client_id.as_str()),
    ];
    let (status, json, _) = fx.post_token(&fields, None).await;
    assert_eq!(status, StatusCode::OK);
    let token = json["access_token"].as_str().unwrap();
    let (status, body) = send_api(&fx.app, "GET", "/api/snakes/standings", Some(token), None).await;
    (fx.snakes, status, body)
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_standings_requires_snakes_read(pool: PgPool) {
    let (_, status, body) = native_standings(&pool, "profile.read").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, "missing permission: snakes.read");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_standings_account(pool: PgPool) {
    let (mut snakes, status, body) = native_standings(&pool, "snakes.read").await;
    assert_eq!(status, StatusCode::OK);
    snakes.sort();
    let groups: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        groups,
        serde_json::json!(snakes.map(|id| serde_json::json!({"battlesnake_id":id,"standings":[]})))
    );
}

// The rendered anchor: <a href="/settings/authorized-apps" class="btn">Authorized Apps</a>
// Attribute-order tolerant, and requires the label — a plain link elsewhere
// cannot substitute for the button.
static AUTHORIZED_APPS_BUTTON: Lazy<Regex> =
    lazy_regex!(r#"<a\s[^>]*href="/settings/authorized-apps"[^>]*>Authorized Apps</a>"#);

fn profile_actions_slice(body: &str) -> &str {
    let marker = r#"<div class="profile-actions">"#;
    let start = body
        .find(marker)
        .map(|i| i + marker.len())
        .unwrap_or_else(|| panic!("profile-actions div missing"));
    let end = body[start..]
        .find("</div>")
        .map(|i| start + i)
        .unwrap_or_else(|| panic!("profile-actions div unterminated"));
    &body[start..end]
}

/// One assertion for every profile response: 200, the adjacent API Tokens
/// button, and the expected Authorized Apps count — a redirect or 500
/// renders zero links, so the count can never stand alone.
fn assert_profile_actions(status: StatusCode, body: &str, expected_buttons: usize) {
    assert_eq!(status, StatusCode::OK);
    let slice = profile_actions_slice(body);
    assert!(
        slice.contains(r#"href="/settings/api-tokens""#),
        "adjacent API Tokens button missing"
    );
    let count = AUTHORIZED_APPS_BUTTON.find_iter(slice).count();
    assert_eq!(count, expected_buttons, "Authorized Apps button count");
}

/// A second active grant for `user_id` from a freshly-inserted synthetic
/// client — direct rows, bypassing the flow (whose helpers are bound to
/// the Fixture's client). Returns the grant id.
async fn insert_synthetic_grant(
    pool: &PgPool,
    user_id: Uuid,
    public_client_id: &str,
    name: &str,
) -> Uuid {
    let client: Uuid = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO oauth_clients (public_client_id, secret_hash, name) VALUES ($1, 'unused', $2) RETURNING id",
    )
    .bind(public_client_id)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    let grant: Uuid = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO oauth_grants (user_id, oauth_client_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(user_id)
    .bind(client)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO api_tokens (user_id, token_hash, name, snake_access, oauth_grant_id) VALUES ($1, $2, $3, 'all', $4)",
    )
    .bind(user_id)
    .bind(format!("synthetic-{public_client_id}"))
    .bind(name)
    .bind(grant)
    .execute(pool)
    .await
    .unwrap();
    grant
}

/// GET `/me` as the fixture user, asserting the profile-actions state.
async fn assert_me_buttons(fx: &Fixture, expected_buttons: usize) {
    let (status, _location, body, _headers) = fx.get_authorize("/me").await;
    assert_profile_actions(status, &body, expected_buttons);
}

/// POST the authorized-apps revoke for `grant` as the fixture user.
async fn revoke_grant_via_route(fx: &Fixture, grant: Uuid) {
    let (name, value) = fx.cookie_header();
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(format!("/settings/authorized-apps/{grant}/revoke"))
                .header(name, value)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/settings/authorized-apps"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn profile_authorized_apps_button_hidden_without_grants(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    // A personal API token never qualifies.
    crate::models::api_token::create_api_token(
        &pool,
        fx.user_id,
        "personal",
        &[Permission::ProfileRead],
        crate::models::api_token::SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();
    assert_me_buttons(&fx, 0).await;

    // The page itself stays reachable and shows the empty state.
    let (status, _location, body, _headers) = fx.get_authorize("/settings/authorized-apps").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(NO_AUTHORIZED_APPS));
    assert!(!GRANT_REVOKE_FORM.is_match(&body));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn profile_authorized_apps_button_hidden_for_other_users_grants(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    fx.full_flow("profile.read", "all", &[]).await;
    assert_me_buttons(&fx, 1).await;

    let other_session = create_user_session(&pool, 9922107, false).await;
    let cookie = signed_session_cookie(&fx.state, other_session);
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::get("/me")
                .header(
                    header::COOKIE,
                    format!("{}={cookie}", crate::models::session::SESSION_COOKIE_NAME),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_string(response).await;
    assert_profile_actions(status, &body, 0);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn profile_authorized_apps_button_renders_once_with_multiple_grants(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    fx.full_flow("profile.read", "all", &[]).await;
    insert_synthetic_grant(
        &pool,
        fx.user_id,
        "dev29770000000000000000000000000",
        "Second Client",
    )
    .await;
    assert_me_buttons(&fx, 1).await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn profile_authorized_apps_button_hidden_after_final_revocation(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    fx.full_flow("profile.read", "all", &[]).await;
    let grant_a = fx.active_grant(&pool).await;
    let grant_b = insert_synthetic_grant(
        &pool,
        fx.user_id,
        "dev29770000000000000000000000001",
        "Second Client",
    )
    .await;
    assert_me_buttons(&fx, 1).await;

    revoke_grant_via_route(&fx, grant_a).await;
    assert_me_buttons(&fx, 1).await;

    revoke_grant_via_route(&fx, grant_b).await;
    assert_me_buttons(&fx, 0).await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn profile_authorized_apps_button_hidden_when_token_revoked(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    fx.full_flow("profile.read", "all", &[]).await;
    let grant_id = fx.active_grant(&pool).await;
    // Real revoke_token also revokes the grant, so write the token row directly.
    let affected = sqlx::query(
        "UPDATE api_tokens SET revoked_at = NOW() WHERE oauth_grant_id = $1 AND revoked_at IS NULL",
    )
    .bind(grant_id)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);
    let grant_revoked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM oauth_grants WHERE id = $1")
            .bind(grant_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(grant_revoked.is_none(), "grant must still be live");
    assert_me_buttons(&fx, 0).await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn profile_authorized_apps_button_hidden_when_grant_revoked(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    fx.full_flow("profile.read", "all", &[]).await;
    let grant_id = fx.active_grant(&pool).await;
    let affected = sqlx::query(
        "UPDATE oauth_grants SET revoked_at = NOW() WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(grant_id)
    .bind(fx.user_id)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);
    let token_revoked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM api_tokens WHERE oauth_grant_id = $1")
            .bind(grant_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(token_revoked.is_none(), "token must still be live");
    assert_me_buttons(&fx, 0).await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.app.admin-only]
async fn only_admins_register_apps(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let before = oauth::list_clients(&pool).await.unwrap().len();
    let (name, value) = fx.cookie_header();
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post("/admin/oauth-clients")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(name, value)
                .body(Body::from(form_encode(&[
                    ("name", "Not Allowed"),
                    ("kind", "standard"),
                    ("logo_url", ""),
                    ("homepage_url", ""),
                    ("redirect_uris", REDIRECT_URI),
                ])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(oauth::list_clients(&pool).await.unwrap().len(), before);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.request.errors]
async fn wrong_response_type_redirects_with_error(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    let uri = authorize_uri(&fx.client, REDIRECT_URI, "profile.read", "xyz", &challenge)
        .replace("response_type=code", "response_type=token");
    let (status, location, _body, _headers) = fx.get_authorize(&uri).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = location.unwrap();
    assert!(location.starts_with(REDIRECT_URI), "{location}");
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("unsupported_response_type")
    );
    assert_eq!(query_param(&location, "state").as_deref(), Some("xyz"));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.code.lifetime]
async fn codes_last_ten_minutes(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let (_verifier, challenge) = make_verifier_pair();
    fx.approve("profile.read", &challenge, "all", &[], false)
        .await;
    // Both columns are set from the same transaction's NOW().
    let ten_minutes: bool = sqlx::query_scalar(
        "SELECT expires_at = created_at + INTERVAL '10 minutes' FROM oauth_authorization_codes",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(ten_minutes);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify oauth.token.no-expiry]
async fn old_tokens_still_work(pool: PgPool) {
    let fx = Fixture::new(&pool).await;
    let token = fx.full_flow("profile.read", "all", &[]).await;
    for age in [
        "UPDATE api_tokens SET created_at = created_at - INTERVAL '10 years'",
        "UPDATE oauth_grants SET created_at = created_at - INTERVAL '10 years'",
    ] {
        let aged = sqlx::query(age).execute(&pool).await.unwrap();
        assert_eq!(aged.rows_affected(), 1, "{age}");
    }
    let (status, body) = send_api(&fx.app, "GET", "/api/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
