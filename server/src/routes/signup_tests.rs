//! Native signup through the real router with a software authenticator
//! (DEV-2852). Reuses the `Fx`/authenticator helpers from
//! `passkey_auth_tests` — same parent module.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;
use webauthn_rs::prelude::CreationChallengeResponse;

use crate::{
    models::api_token::{Permission, SnakeAccess},
    routes::test_support::create_user_session,
};

use super::passkey_auth_tests::{Authenticator, Fx, authenticator, body_string, origin};

/// POST JSON with an extra header (XFF for the rate-limit tests).
async fn post_json_with_header(
    fx: &Fx,
    path: &str,
    session_id: Uuid,
    body: serde_json::Value,
    name: &'static str,
    value: &str,
) -> axum::response::Response {
    fx.app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, fx.cookie(session_id))
                .header(name, value)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn start(fx: &Fx, session_id: Uuid, username: &str, email: &str) -> axum::response::Response {
    fx.post_json(
        "/signup/passkey/start",
        Some(session_id),
        serde_json::json!({"username": username, "email": email}),
    )
    .await
}

/// The full happy-path signup; returns (user_id, new_signed_in_session, credential_id).
async fn signup(
    fx: &Fx,
    authenticator: &mut Authenticator,
    username: &str,
    email: &str,
) -> (Uuid, Uuid, String) {
    let session_id = fx.anonymous_session().await;
    let response = start(fx, session_id, username, email).await;
    assert_eq!(response.status(), StatusCode::OK);
    let ccr: CreationChallengeResponse =
        serde_json::from_str(&body_string(response).await).unwrap();
    let credential = authenticator.do_registration(origin(), ccr).unwrap();
    let credential_id = URL_SAFE_NO_PAD.encode(credential.raw_id.as_ref());
    let credential_json = serde_json::to_string(&credential).unwrap();
    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", username),
                ("email", email),
                ("credential", &credential_json),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{username}");
    assert_eq!(response.headers()[header::LOCATION], "/");
    let user_id: Uuid =
        sqlx::query_scalar!("SELECT user_id FROM users WHERE username = $1", username,)
            .fetch_one(fx.db())
            .await
            .unwrap();
    let new_session = fx.newest_session_of(user_id).await.unwrap();
    (user_id, new_session, credential_id)
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signed_out_verification_link_returns_after_passkey_login(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (user_id, _desktop_session, credential_id) = signup(
        &fx,
        &mut authenticator,
        "confirm-resume",
        "confirm-resume@example.com",
    )
    .await;
    let secret = crate::models::notification_email::new_secret();
    sqlx::query!("UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours' WHERE request_id = (SELECT pending_notification_email_request_id FROM users WHERE user_id = $1)", user_id, crate::models::notification_email::hash_secret(&secret)).execute(fx.db()).await?;

    // The email is opened in a different browser from the signup session.
    let phone = fx.anonymous_session().await;
    let confirm_url = format!("/settings/notification-email/confirm?token={secret}");
    let response = fx.get(&confirm_url, phone).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_string(response).await;
    assert!(html.contains("href=\"/login?resume=true\""));
    assert!(!html.contains("name=\"token\""));
    assert!(!html.contains(&secret));
    let redirect = sqlx::query_scalar!(
        r#"SELECT post_login_redirect AS "redirect?" FROM sessions WHERE session_id = $1"#,
        phone
    )
    .fetch_one(fx.db())
    .await?;
    assert_eq!(redirect.as_deref(), Some(confirm_url.as_str()));

    let credential = fx
        .passkey_login_credential(
            phone,
            serde_json::json!({"resume": true}),
            &credential_id,
            &mut authenticator,
        )
        .await;
    let response = fx.finish_login(phone, &credential).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], confirm_url);

    let signed_in = fx.newest_session_of(user_id).await.unwrap();
    let response = fx.get(&confirm_url, signed_in).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_string(response).await;
    assert!(html.contains("name=\"token\""));
    assert!(html.contains(&format!("value=\"{secret}\"")));
    assert!(html.contains(">Confirm email</button>"));
    assert!(!html.contains("to finish confirming this email"));

    let response = fx
        .post_form(
            "/settings/notification-email/confirm",
            signed_in,
            &[("token", secret.as_str())],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/me");
    let email = sqlx::query_scalar!(
        "SELECT notification_email FROM users WHERE user_id = $1",
        user_id
    )
    .fetch_one(fx.db())
    .await?;
    assert_eq!(email.as_deref(), Some("confirm-resume@example.com"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn verification_link_rejects_a_different_signed_in_account(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let mut authenticator_a = authenticator();
    let (user_a, _session_a, _credential_a) = signup(
        &fx,
        &mut authenticator_a,
        "confirm-owner",
        "owner@example.com",
    )
    .await;
    let secret_a = crate::models::notification_email::new_secret();
    sqlx::query!("UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours' WHERE request_id = (SELECT pending_notification_email_request_id FROM users WHERE user_id = $1)", user_a, crate::models::notification_email::hash_secret(&secret_a)).execute(fx.db()).await?;

    let mut authenticator_b = authenticator();
    let (user_b, _session_b, credential_b) = signup(
        &fx,
        &mut authenticator_b,
        "confirm-other",
        "other@example.com",
    )
    .await;
    let phone = fx.anonymous_session().await;
    let confirm_url = format!("/settings/notification-email/confirm?token={secret_a}");
    let response = fx.get(&confirm_url, phone).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_string(response).await;
    assert!(html.contains("to finish confirming this email"));
    assert!(!html.contains("name=\"token\""));
    assert!(!html.contains(&secret_a));

    // Signing in as B may resume A's link, but must never verify it.
    let credential = fx
        .passkey_login_credential(
            phone,
            serde_json::json!({"resume": true}),
            &credential_b,
            &mut authenticator_b,
        )
        .await;
    let response = fx.finish_login(phone, &credential).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], confirm_url);
    let signed_in = fx.newest_session_of(user_b).await.unwrap();
    let response = fx
        .post_form(
            "/settings/notification-email/confirm",
            signed_in,
            &[("token", secret_a.as_str())],
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_string(response).await,
        "Invalid or expired confirmation link"
    );
    for user_id in [user_a, user_b] {
        let email = sqlx::query_scalar!(
            "SELECT notification_email FROM users WHERE user_id = $1",
            user_id
        )
        .fetch_one(fx.db())
        .await?;
        assert_eq!(email, None);
    }
    let unused: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM notification_email_requests WHERE user_id = $1 AND used_at IS NULL",
    )
    .bind(user_a)
    .fetch_one(fx.db())
    .await?;
    assert_eq!(unused, 1, "A's request was not consumed");
    Ok(())
}

async fn error_of(response: axum::response::Response) -> String {
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    body["error"].as_str().unwrap_or_default().to_string()
}

async fn leaderboard_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar!("SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// POST with a Bearer token through the full app router.
async fn post_api_bearer(
    fx: &Fx,
    path: &str,
    bearer: &str,
    body: serde_json::Value,
) -> (StatusCode, String) {
    let response = fx
        .app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "https://example.com")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_string(response).await;
    (status, body)
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_page_renders_form_and_links_login(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;

    let response = fx.get("/signup", session_id).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(body.contains(r#"id="passkey-signup-form""#), "{body}");
    assert!(
        body.contains(r#"action="/signup/passkey/finish""#),
        "{body}"
    );
    assert!(body.contains(r#"name="username""#), "{body}");
    assert!(body.contains(r#"type="email""#), "{body}");
    assert!(body.contains(r#"id="passkey-signup-btn""#), "{body}");
    assert!(body.contains(r#"href="/login""#), "{body}");
    assert_eq!(
        body.matches(r#"src="/assets/passkeys."#).count(),
        1,
        "{body}"
    );
    assert!(body.contains(r#" defer></script>"#), "{body}");

    // The age note sits after the button, inside the form. Its Terms link is
    // checked within the note because the footer links /terms on every page.
    let (_, form) = body.split_once(r#"id="passkey-signup-form""#).unwrap();
    let (form, _) = form.split_once("</form>").unwrap();
    let (_, after_button) = form.split_once(r#"id="passkey-signup-btn""#).unwrap();
    let (_, note) = after_button
        .split_once(r#"id="signup-age-note""#)
        .expect("age note after the Create account button");
    let (note, _) = note.split_once("</p>").unwrap();
    assert!(
        note.contains("By creating an account, you confirm you're 13 or older and agree to the "),
        "{note}"
    );
    assert!(note.contains(r#"href="/terms""#), "{note}");
    assert!(note.contains(">Terms</a>."), "{note}");
    assert!(!form.contains(r#"type="checkbox""#), "{form}");

    // Signed-in: bounced home.
    let signed_in = create_user_session(fx.db(), 2_852_101, false).await;
    let response = fx.get("/signup", signed_in).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn full_signup_with_a_software_authenticator(pool: PgPool) {
    let capture = crate::test_capture::Capture::shared();
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let session_id = fx.anonymous_session().await;

    let response = start(&fx, session_id, "native-one", "native@example.com").await;
    assert_eq!(response.status(), StatusCode::OK);
    let ccr: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(
        ccr["publicKey"]["user"]["name"].as_str(),
        Some("native-one"),
        "{ccr}"
    );
    // The ceremony asks for a discoverable credential.
    assert_eq!(
        ccr["publicKey"]["authenticatorSelection"]["residentKey"].as_str(),
        Some("preferred"),
        "{ccr}"
    );
    let ccr: CreationChallengeResponse = serde_json::from_value(ccr).unwrap();
    let credential = authenticator.do_registration(origin(), ccr).unwrap();
    let credential_json = serde_json::to_string(&credential).unwrap();

    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", "native-one"),
                ("email", "native@example.com"),
                ("credential", &credential_json),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");

    // The user row, the passkey, and the verification request all exist.
    let user_id: Uuid =
        sqlx::query_scalar!("SELECT user_id FROM users WHERE username = 'native-one'")
            .fetch_one(fx.db())
            .await
            .unwrap();
    let credential_id = URL_SAFE_NO_PAD.encode(credential.raw_id.as_ref());
    let passkey_owner: Uuid = sqlx::query_scalar!(
        "SELECT user_id FROM passkey_credentials WHERE credential_id = $1",
        credential_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(passkey_owner, user_id);
    let pending_request_email: String = sqlx::query_scalar!(
        "SELECT r.email FROM notification_email_requests r
         JOIN users u ON u.pending_notification_email_request_id = r.request_id
         WHERE u.user_id = $1",
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(pending_request_email, "native@example.com");

    // The verification email is queued (same join the claim tests use).
    let queued = sqlx::query!(
        "SELECT n.kind, e.recipient_override, j.name
         FROM notifications n
         JOIN notification_emails e USING (notification_id)
         JOIN jobs j ON j.payload->>'notification_id' = n.notification_id::text
         WHERE n.user_id = $1 AND n.kind = 'notification_email_confirmation'",
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(queued.kind, "notification_email_confirmation");
    assert_eq!(
        queued.recipient_override.as_deref(),
        Some("native@example.com")
    );
    assert_eq!(queued.name, "SendNotificationEmailJob");

    // The session was rotated and is signed in as the new user.
    assert!(
        !fx.session_exists(session_id).await,
        "signup must rotate the session"
    );
    assert_eq!(fx.session_count_of(user_id).await, 1);
    let new_session = fx.newest_session_of(user_id).await.unwrap();
    assert_ne!(new_session, session_id);
    assert_eq!(
        fx.flash(new_session).await.as_deref(),
        Some(
            "Welcome to Battlesnake! We sent a verification link to native@example.com — verify your email to create snakes, start games, and join ladders and tournaments."
        )
    );

    let events = capture.events("user_authenticated", user_id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].get("new_user").map(String::as_str), Some("true"));
    assert_eq!(events[0].get("method").map(String::as_str), Some("passkey"));
    assert_eq!(events[0].get("auth_type").map(String::as_str), Some("web"));

    // The challenge died with the rotated session.
    let challenges: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM webauthn_challenges"#)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(challenges, 0);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_start_rejects_taken_reserved_and_invalid_names(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;
    sqlx::query!("INSERT INTO users (username) VALUES ('alice')")
        .execute(fx.db())
        .await
        .unwrap();

    let cases: &[(&str, &str, &str)] = &[
        // (username, email, expected message)
        ("ALICE", "x@example.com", "That username is taken."),
        ("admin", "x@example.com", "That username is reserved."),
        (
            "no spaces",
            "x@example.com",
            "Use letters, numbers, and hyphens.",
        ),
        (
            "-lead",
            "x@example.com",
            "Usernames can't start or end with a hyphen.",
        ),
        (
            "double--hyphen",
            "x@example.com",
            "Usernames can't contain two hyphens in a row.",
        ),
        (
            &"x".repeat(40),
            "x@example.com",
            "Usernames are at most 39 characters.",
        ),
        ("fine-name", "a@", "Enter a valid email address."),
        ("fine-name", "a b@c.com", "Enter a valid email address."),
        ("fine-name", "", "Enter a valid email address."),
        ("fine-name", "a\r\nb@c.com", "Enter a valid email address."),
    ];
    for (username, email, message) in cases {
        let response = start(&fx, session_id, username, email).await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{username}"
        );
        assert_eq!(error_of(response).await, *message, "{username}/{email}");
    }

    // No challenge was ever stored for a rejected start.
    let challenges: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM webauthn_challenges WHERE session_id = $1"#,
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(challenges, 0);
    // The anonymous session survives (no rotation, same cookie works).
    assert!(fx.session_exists(session_id).await);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_start_is_rate_limited_per_ip_and_per_email(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;

    // Per-IP: ten distinct emails from one IP pass; the eleventh is 429.
    for n in 0..10 {
        let response = post_json_with_header(
            &fx,
            "/signup/passkey/start",
            session_id,
            serde_json::json!({"username": format!("ip-user-{n}"), "email": format!("ip{n}@example.com")}),
            "x-forwarded-for",
            "203.0.113.10",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "start {n}");
    }
    let response = post_json_with_header(
        &fx,
        "/signup/passkey/start",
        session_id,
        serde_json::json!({"username": "ip-user-10", "email": "ip10@example.com"}),
        "x-forwarded-for",
        "203.0.113.10",
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        error_of(response).await,
        "Too many signups from this address or email — try again later."
    );

    // Per-email: probe the ACCEPTED boundary with real starts — ten starts
    // sharing one email, each from a distinct IP (every IP bucket holds one
    // attempt, so only the email bucket accumulates), must all succeed.
    // Seeding ten rows and checking only the rejection would stay green if
    // the cap silently dropped to nine.
    for n in 0..10 {
        let response = post_json_with_header(
            &fx,
            "/signup/passkey/start",
            session_id,
            serde_json::json!({"username": format!("email-user-{n}"), "email": "native@example.com"}),
            "x-forwarded-for",
            &format!("198.51.100.{n}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "per-email start {n}");
    }
    // The eleventh with that email is 429 from a fresh IP whose own bucket
    // is empty — the cap fired by email, not by IP.
    let response = post_json_with_header(
        &fx,
        "/signup/passkey/start",
        session_id,
        serde_json::json!({"username": "email-budget", "email": "native@example.com"}),
        "x-forwarded-for",
        "198.51.100.99",
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        error_of(response).await,
        "Too many signups from this address or email — try again later."
    );
    // A different email from a fresh IP still succeeds.
    let response = post_json_with_header(
        &fx,
        "/signup/passkey/start",
        session_id,
        serde_json::json!({"username": "email-other", "email": "elsewhere@example.com"}),
        "x-forwarded-for",
        "198.51.100.100",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_finish_requires_a_live_challenge_and_matching_fields(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();

    // No start at all: expired flash.
    let session_id = fx.anonymous_session().await;
    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", "ghost"),
                ("email", "g@example.com"),
                ("credential", "{}"),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/signup");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Your signup request expired — try again.")
    );

    // A real ceremony, finished with an edited username: the hand-off is
    // stale, the challenge was consumed, nothing is created.
    let session_id = fx.anonymous_session().await;
    let response = start(&fx, session_id, "envelope-name", "envelope@example.com").await;
    assert_eq!(response.status(), StatusCode::OK);
    let ccr: CreationChallengeResponse =
        serde_json::from_str(&body_string(response).await).unwrap();
    let credential = authenticator.do_registration(origin(), ccr).unwrap();
    let credential_json = serde_json::to_string(&credential).unwrap();
    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", "tampered-name"),
                ("email", "envelope@example.com"),
                ("credential", &credential_json),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/signup");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Your signup request expired — try again.")
    );
    let users: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM users"#)
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(users, 0);

    // An edited email fails the same way.
    let response = start(&fx, session_id, "envelope-name", "envelope@example.com").await;
    assert_eq!(response.status(), StatusCode::OK);
    let ccr: CreationChallengeResponse =
        serde_json::from_str(&body_string(response).await).unwrap();
    let credential = authenticator.do_registration(origin(), ccr).unwrap();
    let credential_json = serde_json::to_string(&credential).unwrap();
    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", "envelope-name"),
                ("email", "tampered@example.com"),
                ("credential", &credential_json),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/signup");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Your signup request expired — try again.")
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_finish_username_race_flashes_taken(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let session_id = fx.anonymous_session().await;

    let response = start(&fx, session_id, "racer", "racer@example.com").await;
    assert_eq!(response.status(), StatusCode::OK);
    let ccr: CreationChallengeResponse =
        serde_json::from_str(&body_string(response).await).unwrap();
    let credential = authenticator.do_registration(origin(), ccr).unwrap();
    let credential_json = serde_json::to_string(&credential).unwrap();

    // Someone else takes the username between start and finish.
    sqlx::query!("INSERT INTO users (username) VALUES ('racer')")
        .execute(fx.db())
        .await
        .unwrap();

    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", "racer"),
                ("email", "racer@example.com"),
                ("credential", &credential_json),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/signup");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That username is taken — pick another.")
    );
    // The whole signup aborted: only the racing winner's row exists, and no
    // passkey or email request landed either.
    let users: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM users"#)
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(users, 1);
    let passkeys: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM passkey_credentials"#)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(passkeys, 0);
    let requests: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM notification_email_requests"#)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(requests, 0);
}

/// The finish handler's `passkey_credentials_credential_id_key` branch:
/// a second signup whose credential id is ALREADY registered (a cloned
/// or re-restored authenticator re-issuing the same credential) is
/// refused with the sign-in hint, and the whole signup aborts — no
/// second user row, no second credential, no email request.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_finish_duplicate_passkey_flashes_already_registered(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();

    // First signup completes: the credential is registered on Battlesnake.
    let (first_user, _first_session, _first_credential) = signup(
        &fx,
        &mut authenticator,
        "dup-first",
        "dup-first@example.com",
    )
    .await;

    // A second ceremony produces a fresh, valid attestation — whose
    // credential id is already taken (registered again here under the
    // first user, simulating an authenticator that re-issues an existing
    // credential). The finish's insert must trip the unique constraint.
    let session_id = fx.anonymous_session().await;
    let response = start(&fx, session_id, "dup-second", "dup-second@example.com").await;
    assert_eq!(response.status(), StatusCode::OK);
    let ccr: CreationChallengeResponse =
        serde_json::from_str(&body_string(response).await).unwrap();
    let credential = authenticator.do_registration(origin(), ccr).unwrap();
    let credential_json = serde_json::to_string(&credential).unwrap();
    let credential_id = URL_SAFE_NO_PAD.encode(credential.raw_id.as_ref());
    match crate::models::passkey::insert_credential(
        fx.db(),
        first_user,
        &credential_id,
        &serde_json::json!({}),
        "Clone",
    )
    .await
    .unwrap()
    {
        crate::models::passkey::InsertOutcome::Inserted { .. } => {}
        crate::models::passkey::InsertOutcome::AlreadyRegistered => {
            panic!("seeding the duplicate must insert");
        }
    }

    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", "dup-second"),
                ("email", "dup-second@example.com"),
                ("credential", &credential_json),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/signup");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey is already registered on Battlesnake — sign in with it instead.")
    );

    // The whole second signup aborted: no second user row, no second
    // credential owner, no email request for it.
    let users: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM users"#)
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(users, 1);
    let second: Option<Uuid> = sqlx::query_scalar!(
        "SELECT user_id FROM users WHERE username = $1",
        "dup-second"
    )
    .fetch_optional(fx.db())
    .await
    .unwrap();
    assert_eq!(second, None);
    let requests: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM notification_email_requests"#)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(requests, 1, "only the first signup's request");
}

fn tournament_form() -> [(&'static str, &'static str); 9] {
    [
        ("name", "Verified Tournament"),
        ("description", "Email gate test"),
        ("game_type", "standard"),
        ("board_size", "11x11"),
        ("match_style", "single_game"),
        ("registration_status", "open"),
        ("visibility", "public"),
        ("max_snakes_per_user", "2"),
        ("required_participants", "2"),
    ]
}

async fn creation_counts(fx: &Fx) -> (i64, i64, i64, i64) {
    (
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM games")
            .fetch_one(fx.db())
            .await
            .unwrap(),
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs")
            .fetch_one(fx.db())
            .await
            .unwrap(),
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tournaments")
            .fetch_one(fx.db())
            .await
            .unwrap(),
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM game_creation_attempts")
            .fetch_one(fx.db())
            .await
            .unwrap(),
    )
}

/// Positive controls use the exact same requests as the refusals, and check
/// the returned game id / tournament Location against persisted rows.
async fn assert_game_and_tournament_creation(
    fx: &Fx,
    user_id: Uuid,
    session_id: Uuid,
    secret: &str,
    snake: Uuid,
) {
    let before = creation_counts(fx).await;
    let (status, body) = post_api_bearer(
        fx,
        "/api/games",
        secret,
        serde_json::json!({"snakes": [snake], "board": "11x11", "game_type": "standard"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    let game_id = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
    assert_eq!(body["status"], "waiting");
    let creator: Uuid =
        sqlx::query_scalar("SELECT created_by_user_id FROM games WHERE game_id = $1")
            .bind(game_id)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(creator, user_id);
    let response = fx
        .post_form("/tournaments", session_id, &tournament_form())
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let tournament_id: Uuid = sqlx::query_scalar(
        "SELECT tournament_id FROM tournaments WHERE user_id = $1 AND name = 'Verified Tournament'",
    )
    .bind(user_id)
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/tournaments/{tournament_id}")
    );
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Tournament created successfully!")
    );
    let after = creation_counts(fx).await;
    assert_eq!(
        after,
        (before.0 + 1, before.1 + 1, before.2 + 1, before.3 + 1)
    );
    // Exercise the success side of all three tournament action gates.
    let detail_url = format!("/tournaments/{tournament_id}");
    let response = fx
        .post_form(
            &format!("{detail_url}/status"),
            session_id,
            &[("action", "open_registration")],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], detail_url);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Registration is now open!")
    );
    // Each account already has an owned snake; add another to make a real bracket.
    let first: Uuid = sqlx::query_scalar("SELECT battlesnake_id FROM battlesnakes WHERE user_id = $1 ORDER BY battlesnake_id LIMIT 1")
        .bind(user_id).fetch_one(fx.db()).await.unwrap();
    let second: Uuid = sqlx::query_scalar("INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, 'Second entrant', 'https://example.com/second') RETURNING battlesnake_id")
        .bind(user_id).fetch_one(fx.db()).await.unwrap();
    for (seed, snake_id) in [(1, first), (2, second)] {
        let response = fx
            .post_form(
                &format!("{detail_url}/register"),
                session_id,
                &[("battlesnake_id", &snake_id.to_string())],
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], detail_url);
        let name: String =
            sqlx::query_scalar("SELECT name FROM battlesnakes WHERE battlesnake_id = $1")
                .bind(snake_id)
                .fetch_one(fx.db())
                .await
                .unwrap();
        assert_eq!(
            fx.flash(session_id).await,
            Some(format!("Registered {name} (seed {seed})"))
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM tournament_registrations WHERE tournament_id = $1"
            )
            .bind(tournament_id)
            .fetch_one(fx.db())
            .await
            .unwrap(),
            i64::from(seed)
        );
    }
    let response = fx
        .post_form(&format!("{detail_url}/start"), session_id, &[])
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], detail_url);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Tournament started with 2 snakes! Use \"Run Round\" to play each round.")
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM tournaments WHERE tournament_id = $1")
            .bind(tournament_id)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(status, "in_progress");
    let response = fx
        .post_form(&format!("{detail_url}/run-round"), session_id, &[])
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("{detail_url}?watch_round=1")
    );
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Round 1 started")
    );
    assert_eq!(
        creation_counts(fx).await,
        (after.0, after.1 + 1, after.2, after.3)
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn unverified_native_user_cannot_create_snakes_or_join_ladders(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let (user_id, session_id, _credential_id) =
        signup(&fx, &mut authenticator, "gated-user", "gated@example.com").await;
    let board = leaderboard_id(fx.db()).await;

    // Web snake creation: flash + redirect, nothing created. The form is
    // complete and valid so the refusal provably comes from the gate, not
    // from form parsing.
    let response = fx
        .post_form(
            "/battlesnakes",
            session_id,
            &[
                ("name", "Gate Snake"),
                ("url", "https://example.com/snake"),
                ("visibility", "public"),
                ("engine_region", "us-west1"),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/battlesnakes/new");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Verify your email address before creating snakes.")
    );
    let snakes: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM battlesnakes"#)
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(snakes, 0);

    // API snake creation: 403.
    let new_token = crate::models::api_token::create_api_token(
        fx.db(),
        user_id,
        "test-token",
        &[
            Permission::SnakesCreate,
            Permission::SnakeCompete,
            Permission::GamesCreate,
        ],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();
    let (status, body) = post_api_bearer(
        &fx,
        "/api/snakes",
        &new_token.secret,
        serde_json::json!({"name": "API Snake", "url": "https://example.com/snake"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "Verify your email address before creating snakes.");
    let snakes: i64 = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM battlesnakes"#)
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(snakes, 0);

    // A claimed-materialized snake exists but can't join a ladder: API
    // opt-in is gated too.
    let seeded_snake: Uuid = sqlx::query_scalar!(
        "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, 'Seeded', 'https://example.com/snake') RETURNING battlesnake_id",
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    let (status, body) = post_api_bearer(
        &fx,
        &format!("/api/leaderboards/{board}/entries"),
        &new_token.secret,
        serde_json::json!({"battlesnake_id": seeded_snake}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "Verify your email address before joining a ladder.");
    let entries: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM leaderboard_registrations WHERE battlesnake_id = $1"#,
        seeded_snake,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(entries, 0);

    // Web ladder join: flash, no registration.
    let response = fx
        .post_form(
            &format!("/leaderboards/{board}/join"),
            session_id,
            &[("battlesnake_id", &seeded_snake.to_string())],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/leaderboards/{board}")
    );
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Verify your email address before joining a ladder.")
    );
    let entries: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM leaderboard_registrations WHERE battlesnake_id = $1"#,
        seeded_snake,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(entries, 0);

    // /me shows the verify banner.
    let me = fx.get("/me", session_id).await;
    let body = body_string(me).await;
    assert!(body.contains("Verify your email address"), "{body}");

    // Another player's public snake: no ownership is needed to select it.
    let victim = crate::routes::test_support::create_user(fx.db(), 2_911_001, false).await;
    let victim_snake: Uuid = sqlx::query_scalar(
        "INSERT INTO battlesnakes (user_id, name, url, visibility) VALUES ($1, 'Victim', 'https://example.com/victim', 'public') RETURNING battlesnake_id",
    ).bind(victim).fetch_one(fx.db()).await.unwrap();
    // Seed nonzero games/jobs/attempts through the actual API, so accidental
    // deletion and insertion both change the snapshot.
    let victim_token = crate::models::api_token::create_api_token(
        fx.db(),
        victim,
        "victim-token",
        &[Permission::GamesCreate],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();
    let game_body =
        serde_json::json!({"snakes": [victim_snake], "board": "11x11", "game_type": "standard"});
    let (status, body) =
        post_api_bearer(&fx, "/api/games", &victim_token.secret, game_body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let tournament_id: Uuid = sqlx::query_scalar(
        "INSERT INTO tournaments (user_id, name, status) VALUES ($1, 'Legacy tournament', 'registration') RETURNING tournament_id",
    ).bind(user_id).fetch_one(fx.db()).await.unwrap();
    sqlx::query("INSERT INTO tournament_registrations (tournament_id, battlesnake_id, user_id, seed) VALUES ($1, $2, $3, 2)")
        .bind(tournament_id).bind(victim_snake).bind(victim).execute(fx.db()).await.unwrap();
    let before = creation_counts(&fx).await;
    assert!(before.0 > 0 && before.1 > 0 && before.2 > 0 && before.3 > 0);

    let (status, body) =
        post_api_bearer(&fx, "/api/games", &new_token.secret, game_body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "Verify your email address before creating games.");
    assert_eq!(creation_counts(&fx).await, before);

    // Fx signs the session cookie; a raw UUID would give a meaningless 401.
    let response = fx
        .post_json("/api/games", Some(session_id), game_body)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_string(response).await,
        "Verify your email address before creating games."
    );
    assert_eq!(creation_counts(&fx).await, before);

    let flow = crate::models::flow::game_creation::GameCreationFlow::create_for_challenge(
        fx.db(),
        user_id,
        victim_snake,
    )
    .await
    .unwrap();
    // Bypass the convenience pre-check to pin the wrapped model error too.
    let error = flow
        .create_game_and_enqueue(fx.state.clone())
        .await
        .unwrap_err();
    assert!(
        error
            .downcast_ref::<crate::models::game::EmailVerificationRequired>()
            .is_some()
    );
    assert_eq!(creation_counts(&fx).await, before);
    let response = fx
        .post_form(
            &format!("/games/flow/{}/create", flow.flow_id),
            session_id,
            &[("board_size", "11x11"), ("game_type", "standard")],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/games/flow/{}", flow.flow_id)
    );
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Verify your email address before creating games.")
    );
    assert_eq!(creation_counts(&fx).await, before);

    let response = fx
        .post_form("/tournaments", session_id, &tournament_form())
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/tournaments/new");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Verify your email address before creating tournaments.")
    );
    assert_eq!(creation_counts(&fx).await, before);

    // Old/claimed materialized tournaments and snakes must not bypass the gates.
    let detail_url = format!("/tournaments/{tournament_id}");
    let response = fx
        .post_form(
            &format!("{detail_url}/register"),
            session_id,
            &[("battlesnake_id", &seeded_snake.to_string())],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], detail_url);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Verify your email address before registering snakes in tournaments.")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tournament_registrations")
            .fetch_one(fx.db())
            .await
            .unwrap(),
        1
    );
    assert_eq!(creation_counts(&fx).await, before);
    // A valid two-snake bracket setup ensures start isn't refused just for
    // insufficient registrations if its gate regresses.
    sqlx::query("INSERT INTO tournament_registrations (tournament_id, battlesnake_id, user_id, seed) VALUES ($1, $2, $3, 1)")
        .bind(tournament_id).bind(seeded_snake).bind(user_id).execute(fx.db()).await.unwrap();
    let response = fx
        .post_form(&format!("{detail_url}/start"), session_id, &[])
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], detail_url);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Verify your email address before starting tournaments.")
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM tournaments WHERE tournament_id = $1")
            .bind(tournament_id)
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(status, "registration");
    assert_eq!(creation_counts(&fx).await, before);
    sqlx::query("UPDATE tournaments SET status = 'in_progress' WHERE tournament_id = $1")
        .bind(tournament_id)
        .execute(fx.db())
        .await
        .unwrap();
    let response = fx
        .post_form(&format!("{detail_url}/run-round"), session_id, &[])
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], detail_url);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Verify your email address before running rounds of tournaments.")
    );
    assert_eq!(creation_counts(&fx).await, before);

    // Verify: seed the pending request's token, confirm, and everything
    // unblocks.
    let secret = crate::models::notification_email::new_secret();
    sqlx::query!(
        "UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours' WHERE request_id = (SELECT pending_notification_email_request_id FROM users WHERE user_id = $1)",
        user_id,
        crate::models::notification_email::hash_secret(&secret),
    )
    .execute(fx.db())
    .await
    .unwrap();
    let response = fx
        .post_form(
            "/settings/notification-email/confirm",
            session_id,
            &[("token", &secret)],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    // No play account matches this email → /me, not the claim offer.
    assert_eq!(response.headers()[header::LOCATION], "/me");

    let response = fx
        .post_form(
            "/battlesnakes",
            session_id,
            &[
                ("name", "Gate Snake"),
                ("url", "https://example.com/snake"),
                ("visibility", "public"),
                ("engine_region", "us-west1"),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
    let snakes: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM battlesnakes WHERE user_id = $1"#,
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(snakes, 2, "Seeded + newly created");

    // The WEB ladder join unblocks too: the just-created snake joins and
    // gets a registration row.
    let gate_snake: Uuid = sqlx::query_scalar!(
        "SELECT battlesnake_id FROM battlesnakes WHERE user_id = $1 AND name = $2",
        user_id,
        "Gate Snake",
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    let response = fx
        .post_form(
            &format!("/leaderboards/{board}/join"),
            session_id,
            &[("battlesnake_id", &gate_snake.to_string())],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/leaderboards/{board}")
    );
    let flash = fx.flash(session_id).await.unwrap_or_default();
    assert!(flash.contains("matchmaking rotation"), "flash: {flash}");
    let gate_entries: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM leaderboard_registrations WHERE battlesnake_id = $1"#,
        gate_snake,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(gate_entries, 1);

    let (status, body) = post_api_bearer(
        &fx,
        &format!("/api/leaderboards/{board}/entries"),
        &new_token.secret,
        serde_json::json!({"battlesnake_id": seeded_snake}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let entries: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM leaderboard_registrations WHERE battlesnake_id = $1"#,
        seeded_snake,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(entries, 1);

    // The banner is gone.
    let me = fx.get("/me", session_id).await;
    let body = body_string(me).await;
    assert!(!body.contains("Verify your email address"), "{body}");
    assert_game_and_tournament_creation(&fx, user_id, session_id, &new_token.secret, victim_snake)
        .await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn github_user_is_not_gated(pool: PgPool) {
    let fx = Fx::new(pool);
    // A GitHub-linked user with NO notification email: never gated.
    let session_id = create_user_session(fx.db(), 2_852_102, false).await;
    let user_id = crate::routes::test_support::session_user_id(fx.db(), session_id).await;
    let board = leaderboard_id(fx.db()).await;

    let response = fx
        .post_form(
            "/battlesnakes",
            session_id,
            &[
                ("name", "Free Snake"),
                ("url", "https://example.com/snake"),
                ("visibility", "public"),
                ("engine_region", "us-west1"),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
    let snakes: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM battlesnakes WHERE user_id = $1"#,
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(snakes, 1);

    // API ladder opt-in also succeeds (guards against over-broad gating).
    let new_token = crate::models::api_token::create_api_token(
        fx.db(),
        user_id,
        "test-token",
        &[
            Permission::SnakesCreate,
            Permission::SnakeCompete,
            Permission::GamesCreate,
        ],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();
    let snake: Uuid = sqlx::query_scalar!(
        "SELECT battlesnake_id FROM battlesnakes WHERE user_id = $1",
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    let (status, body) = post_api_bearer(
        &fx,
        &format!("/api/leaderboards/{board}/entries"),
        &new_token.secret,
        serde_json::json!({"battlesnake_id": snake}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    assert_game_and_tournament_creation(&fx, user_id, session_id, &new_token.secret, snake).await;

    // And the /me banner doesn't render for GitHub users.
    let me = fx.get("/me", session_id).await;
    let body = body_string(me).await;
    assert!(!body.contains("Verify your email address"), "{body}");
}

/// A signed-in visitor is bounced from both the page and the JSON start.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signed_in_visitor_is_refused(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_user_session(fx.db(), 2_852_103, false).await;

    let response = start(&fx, session_id, "already", "a@example.com").await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(error_of(response).await, "You're already signed in.");

    let response = fx
        .post_form(
            "/signup/passkey/finish",
            session_id,
            &[
                ("username", "x"),
                ("email", "x@example.com"),
                ("credential", "{}"),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
}

fn global_cap_state(pool: PgPool, limit: i64) -> crate::state::AppState {
    let mut state = crate::state::AppState::test_from_pool(pool);
    let mut config = (*state.config).clone();
    config.signup_global_max_per_hour = limit;
    state.config = std::sync::Arc::new(config);
    state
}

async fn global_cap_start(fx: &Fx, session_id: Uuid, n: u8) -> axum::response::Response {
    post_json_with_header(
        fx,
        "/signup/passkey/start",
        session_id,
        serde_json::json!({
            "username": format!("global-cap-{n}"),
            "email": format!("leak-check-{n}@example.com"),
        }),
        "x-forwarded-for",
        &format!("10.0.0.{n}, 10.1.0.{n}"),
    )
    .await
}

async fn assert_global_refusal(response: axum::response::Response) {
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        error_of(response).await,
        "Signups are temporarily paused — please try again later."
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_start_global_cap_ignores_xff_and_email(pool: PgPool) {
    let fx = Fx::with_state(global_cap_state(pool, 5));
    let session_id = fx.anonymous_session().await;
    for n in 1..=5 {
        let response = global_cap_start(&fx, session_id, n).await;
        assert_eq!(response.status(), StatusCode::OK);
        let challenge: CreationChallengeResponse =
            serde_json::from_str(&body_string(response).await).unwrap();
        assert!(!challenge.public_key.challenge.is_empty());
    }
    assert_global_refusal(global_cap_start(&fx, session_id, 6).await).await;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM users), (SELECT count(*) FROM notification_email_requests)",
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
    assert_global_refusal(start(&fx, session_id, "global-no-xff", "no-xff@example.com").await)
        .await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_global_cap_counts_rejected_attempts(pool: PgPool) {
    let fx = Fx::with_state(global_cap_state(pool, 5));
    let session_id = fx.anonymous_session().await;
    for n in 1..=8 {
        let response = global_cap_start(&fx, session_id, n).await;
        if n <= 5 {
            assert_eq!(response.status(), StatusCode::OK);
        } else {
            assert_global_refusal(response).await;
        }
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM signup_attempts")
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(count, 8);
}

async fn wait_for_webhooks(mock: &wiremock::MockServer, expected: usize) -> Vec<wiremock::Request> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let requests = mock.received_requests().await.unwrap();
            if requests.len() >= expected {
                return requests;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("spawned Discord send completed")
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_global_cap_alerts_once_per_window_without_pii(pool: PgPool) {
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(204))
        .expect(2)
        .mount(&mock)
        .await;
    let mut state = global_cap_state(pool, 1);
    state.discord = crate::discord::DiscordNotifier::new(
        Some(crate::discord::test_webhook_url(&mock.uri()).await),
        reqwest::Client::new(),
    );
    let fx = Fx::with_state(state);
    let session_id = fx.anonymous_session().await;
    assert_eq!(
        global_cap_start(&fx, session_id, 1).await.status(),
        StatusCode::OK
    );
    for n in 2..=4 {
        assert_global_refusal(global_cap_start(&fx, session_id, n).await).await;
    }
    wait_for_webhooks(&mock, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let payload: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        payload["content"],
        "⚠️ Global signup cap tripped: more than 1 in the last hour; new requests are being refused."
    );
    let body = String::from_utf8_lossy(&requests[0].body);
    for secret in ["leak-check", "@example.com", "10.0.0.", "10.1.0."] {
        assert!(!body.contains(secret), "{body}");
    }
    sqlx::query("DELETE FROM global_cap_alerts WHERE kind = 'signup'")
        .execute(fx.db())
        .await
        .unwrap();
    assert_global_refusal(global_cap_start(&fx, session_id, 5).await).await;
    assert_eq!(wait_for_webhooks(&mock, 2).await.len(), 2);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_global_cap_response_unchanged_when_webhook_fails(pool: PgPool) {
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .expect(1)
        .mount(&mock)
        .await;
    let mut state = global_cap_state(pool, 1);
    state.discord = crate::discord::DiscordNotifier::new(
        Some(crate::discord::test_webhook_url(&mock.uri()).await),
        reqwest::Client::new(),
    );
    let fx = Fx::with_state(state);
    let session_id = fx.anonymous_session().await;
    assert_eq!(
        global_cap_start(&fx, session_id, 1).await.status(),
        StatusCode::OK
    );
    assert_global_refusal(global_cap_start(&fx, session_id, 2).await).await;
    assert_eq!(wait_for_webhooks(&mock, 1).await.len(), 1);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_losing_rotation_rolls_back_every_write(pool: PgPool) -> cja::Result<()> {
    use super::passkey_auth_tests::{assert_lost, race};
    let fx = Fx::new(pool);
    let mut auth = authenticator();
    let existing = create_user_session(fx.db(), 3211101, false).await;
    let key = fx.register(existing, &mut auth, "Existing").await;
    for (point, name) in [("verified", "signup-loser"), ("extracted", "signup-winner")] {
        let sid = fx.anonymous_session().await;
        let email = format!("{name}@example.com");
        let options = start(&fx, sid, name, &email).await;
        let credential = authenticator()
            .do_registration(origin(), serde_json::from_str(&body_string(options).await)?)
            .unwrap();
        let raw = serde_json::to_string(&credential)?;
        let fields = [
            ("username", name),
            ("email", email.as_str()),
            ("credential", raw.as_str()),
        ];
        let finish = || fx.post_form("/signup/passkey/finish", sid, &fields);
        let (loser, winner) = race(point, finish(), async {
            if point == "extracted" {
                finish().await
            } else {
                let other = fx
                    .passkey_login_credential(sid, serde_json::json!({}), &key, &mut auth)
                    .await;
                fx.finish_login(sid, &other).await
            }
        })
        .await;
        assert_lost(loser, "/signup");
        assert_eq!(winner.status(), StatusCode::SEE_OTHER);
        assert_eq!(winner.headers()[header::LOCATION], "/");
        assert!(!fx.session_exists(sid).await);
        let (owner, expected_sessions) = if point == "extracted" {
            let new_user =
                sqlx::query_scalar::<_, Uuid>("SELECT user_id FROM users WHERE username=$1")
                    .bind(name)
                    .fetch_one(fx.db())
                    .await?;
            (new_user, 1)
        } else {
            (
                super::passkey_auth_tests::user_of_session(fx.db(), existing).await,
                2,
            )
        };
        let fresh = fx.assert_winner_cookie(winner.headers(), owner).await;
        assert_ne!(fresh, existing);
        let count = i64::from(point == "extracted");
        assert_eq!(fx.session_count_of(owner).await, expected_sessions);
        let rows: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT
            (SELECT count(*) FROM users
            WHERE username=$1),
            (SELECT count(*) FROM passkey_credentials),
            (SELECT count(*) FROM notification_email_requests),
            (SELECT count(*) FROM api_tokens)",
        )
        .bind(name)
        .fetch_one(fx.db())
        .await?;
        assert_eq!(rows, (count, 1 + count, count, 0));
    }
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn signup_expiry_and_confirmation_failure_leave_no_account(pool: PgPool) -> cja::Result<()> {
    use super::passkey_auth_tests::{assert_lost, expire_during_rotation};
    let fx = Fx::new(pool);
    let sid = fx.anonymous_session().await;
    expire_during_rotation(fx.db()).await?;
    for fail_email in [false, true] {
        if fail_email {
            sqlx::query("ALTER TABLE notification_email_requests ADD CONSTRAINT fail_confirmation CHECK (false)").execute(fx.db()).await?;
        }
        let name = "rollback-user";
        let email = "rollback@example.com";
        let response = start(&fx, sid, name, email).await;
        assert_eq!(response.status(), StatusCode::OK);
        let options = serde_json::from_str(&body_string(response).await)?;
        let answer = authenticator().do_registration(origin(), options).unwrap();
        let response = fx
            .post_form(
                "/signup/passkey/finish",
                sid,
                &[
                    ("username", name),
                    ("email", email),
                    ("credential", &serde_json::to_string(&answer)?),
                ],
            )
            .await;
        if fail_email {
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        } else {
            assert_lost(response, "/signup");
        }
        assert!(fx.session_exists(sid).await);
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM users WHERE username=$1),
                    (SELECT count(*) FROM passkey_credentials),
                    (SELECT count(*) FROM notification_email_requests)",
        )
        .bind(name)
        .fetch_one(fx.db())
        .await?;
        assert_eq!(counts, (0, 0, 0));
    }
    Ok(())
}
