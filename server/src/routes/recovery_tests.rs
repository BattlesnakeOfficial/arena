//! Route tests for the passkey-recovery flow (DEV-2853): the "Lost your
//! passkey?" form, enumeration-safe link requests, rate limits, the
//! restricted session, and the full redeem → enroll → rotate happy path,
//! all through the real router with a software authenticator.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::passkey_auth_tests::{Fx, authenticator, body_string, origin, user_of_session};
use crate::{
    jobs::SendNotificationEmailJob,
    models::recovery,
    routes::test_support::{create_native_user, create_native_user_session, create_user_session},
};
use cja::jobs::Job as _;

/// POST a form with one extra header (XFF for the rate-limit tests),
/// mirroring signup_tests::post_json_with_header.
async fn post_form_with_header(
    fx: &Fx,
    path: &str,
    session_id: Uuid,
    fields: &[(&str, &str)],
    name: &'static str,
    value: &str,
) -> axum::response::Response {
    let body = serde_urlencoded::to_string(fields).unwrap();
    fx.app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::COOKIE, fx.cookie(session_id))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(name, value)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// One POST /recover (no XFF → no by-IP charge).
async fn request_link(fx: &Fx, session_id: Uuid, identifier: &str) -> axum::response::Response {
    fx.post_form("/recover", session_id, &[("identifier", identifier)])
        .await
}

/// One POST /recover carrying an XFF client IP.
async fn request_link_from_ip(
    fx: &Fx,
    session_id: Uuid,
    identifier: &str,
    ip: &str,
) -> axum::response::Response {
    post_form_with_header(
        fx,
        "/recover",
        session_id,
        &[("identifier", identifier)],
        "x-forwarded-for",
        ip,
    )
    .await
}

/// The standard recoverable-user seed: a native user with a verified email
/// and one (opaque) passkey row.
async fn seed_recoverable(pool: &PgPool, username: &str, email: &str) -> Uuid {
    let user_id = create_native_user(pool, username).await;
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        user_id,
        email,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query!(
        "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
         VALUES ($1, $2, $3, 'Key')",
        user_id,
        base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            format!("cred-{username}")
        ),
        serde_json::json!({}),
    )
    .execute(pool)
    .await
    .unwrap();
    user_id
}

async fn notification_count(fx: &Fx, kind: &str) -> i64 {
    sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE kind = $1"#,
        kind,
    )
    .fetch_one(fx.db())
    .await
    .unwrap()
}

/// Recovery-link emails enqueued for one account.
async fn user_recovery_count(fx: &Fx, user_id: Uuid) -> i64 {
    sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE kind = 'passkey_recovery' AND user_id = $1"#,
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap()
}

/// The notice page's discriminating copy (presence AND absence — the
/// enumeration-safety contract is about what the page doesn't say).
fn assert_notice_page(body: &str) {
    assert!(body.contains("Check your email"), "{body}");
    assert!(!body.contains("That link didn't work"), "{body}");
}

fn assert_invalid_link_page(body: &str) {
    assert!(body.contains("That link didn't work"), "{body}");
    assert!(!body.contains("Check your email"), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn request_link_is_enumeration_safe(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;
    let known = seed_recoverable(fx.db(), "enum-known", "enum-known@example.com").await;

    // A passkey user with NO verified email.
    create_native_user(fx.db(), "enum-no-email").await;
    sqlx::query!(
        "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
         VALUES ((SELECT user_id FROM users WHERE username = 'enum-no-email'),
                 'cred-enum-no-email', $1, 'Key')",
        serde_json::json!({}),
    )
    .execute(fx.db())
    .await
    .unwrap();

    // A GitHub-ONLY user with a confirmed email — the case the passkey
    // predicate exists for.
    let github_session = create_user_session(fx.db(), 2_853_001, false).await;
    let github_user = user_of_session(fx.db(), github_session).await;
    sqlx::query!(
        "UPDATE users SET notification_email = 'gh-confirmed@example.com' WHERE user_id = $1",
        github_user,
    )
    .execute(fx.db())
    .await
    .unwrap();

    let known_response = request_link(&fx, session_id, "enum-known").await;
    assert_eq!(known_response.status(), StatusCode::OK);
    let known_body = body_string(known_response).await;
    let unknown_body = body_string(request_link(&fx, session_id, "enum-unknown").await).await;
    let no_email_body = body_string(request_link(&fx, session_id, "enum-no-email").await).await;
    let github_only_body =
        body_string(request_link(&fx, session_id, "gh-confirmed@example.com").await).await;

    // Byte-identical across all four outcomes.
    assert_eq!(known_body, unknown_body);
    assert_eq!(known_body, no_email_body);
    assert_eq!(known_body, github_only_body);
    assert_notice_page(&known_body);

    // Only the eligible account got a notification.
    assert_eq!(notification_count(&fx, "passkey_recovery").await, 1);
    let row = sqlx::query!("SELECT user_id FROM notifications WHERE kind = 'passkey_recovery'",)
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(row.user_id, known);
    // The typed identifier never persists anywhere: recovery_attempts has
    // no identifier column, and each validated POST writes exactly one
    // 'request' row that is never tied to an account.
    let attempts: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_attempts WHERE user_id IS NULL"#,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(attempts, 4, "one account-less 'request' row per POST");
    // No XFF → no client IP → no ip_hash stored; only the eligible
    // account's email wrote a 'sent' row.
    let (request_rows, sent_rows): (i64, i64) = sqlx::query!(
        r#"SELECT
            (SELECT COUNT(*) FROM recovery_attempts WHERE kind = 'request' AND ip_hash IS NOT NULL) AS "request_rows!",
            (SELECT COUNT(*) FROM recovery_attempts WHERE kind = 'sent' AND user_id IS NOT NULL) AS "sent_rows!""#,
    )
    .fetch_one(fx.db())
    .await
    .map(|row| (row.request_rows, row.sent_rows))
    .unwrap();
    assert_eq!((request_rows, sent_rows), (0, 1));
}

#[sqlx::test(migrations = "../migrations")]
async fn request_link_enqueues_recovery_email(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = fx.anonymous_session().await;
    let known = seed_recoverable(fx.db(), "enqueue-me", "enqueue-me@example.com").await;

    let response = request_link(&fx, session_id, "ENQUEUE-ME").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_notice_page(&body_string(response).await);

    // The three-table join signup_tests uses: notification + outbox + job.
    let row = sqlx::query!(
        r#"SELECT n.notification_id, e.recipient_override, e.recovery_user_id,
                  (e.subject IS NULL AND e.text IS NULL AND e.html_body IS NULL) AS "contentless!",
                  j.name
         FROM notifications n
         JOIN notification_emails e USING (notification_id)
         JOIN jobs j ON j.payload->>'notification_id' = n.notification_id::text
         WHERE n.kind = 'passkey_recovery'"#,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(
        row.recipient_override.as_deref(),
        Some("enqueue-me@example.com")
    );
    assert_eq!(row.recovery_user_id, Some(known));
    assert!(row.contentless, "content renders at delivery");
    assert_eq!(row.name, "SendNotificationEmailJob");

    // Validation failures re-render the form (422), never a flash.
    let bad = request_link(&fx, session_id, "").await;
    assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body_string(bad)
            .await
            .contains("Enter a valid username or email address")
    );
    let too_long = request_link(&fx, session_id, &"x".repeat(255)).await;
    assert_eq!(too_long.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(notification_count(&fx, "passkey_recovery").await, 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn request_link_rate_limits_and_spacing(pool: PgPool) {
    let fx = Fx::new(pool);

    // --- Per-IP: eleven distinct users, one IP. The 10th ENQUEUES (the
    // exactly-max boundary), the 11th is refused with the SAME page.
    let per_ip_session = fx.anonymous_session().await;
    let mut accepted_body = String::new();
    for n in 1..=10 {
        seed_recoverable(
            fx.db(),
            &format!("ip-user-{n}"),
            &format!("ip-user-{n}@example.com"),
        )
        .await;
        let response =
            request_link_from_ip(&fx, per_ip_session, &format!("ip-user-{n}"), "203.0.113.10")
                .await;
        assert_eq!(response.status(), StatusCode::OK);
        accepted_body = body_string(response).await;
        assert_notice_page(&accepted_body);
    }
    assert_eq!(
        notification_count(&fx, "passkey_recovery").await,
        10,
        "the exactly-max request still enqueues"
    );
    seed_recoverable(fx.db(), "ip-user-11", "ip-user-11@example.com").await;
    let refused = request_link_from_ip(&fx, per_ip_session, "ip-user-11", "203.0.113.10").await;
    assert_eq!(refused.status(), StatusCode::OK);
    let refused_body = body_string(refused).await;
    // Byte-identical to the accepted notice page (a refusal-specific line
    // must never slip through — the enumeration-safety contract).
    assert_eq!(refused_body, accepted_body);
    assert_eq!(
        notification_count(&fx, "passkey_recovery").await,
        10,
        "the over-cap request enqueues nothing"
    );

    // --- Per-IP is charged ONCE per request, not per resolved account: a
    // shared-email request resolving to two accounts records ONE
    // 'request' row (the ip charge) and two 'sent' rows (the per-account
    // spacing clocks) — one per email actually enqueued.
    let shared = "shared-charge@example.com";
    let charge_a = seed_recoverable(fx.db(), "charge-a", shared).await;
    let charge_b = seed_recoverable(fx.db(), "charge-b", shared).await;
    let charge_session = fx.anonymous_session().await;
    request_link_from_ip(&fx, charge_session, shared, "198.51.100.1").await;
    let (request_rows, sent_rows): (i64, i64) = sqlx::query!(
        r#"SELECT
            (SELECT COUNT(*) FROM recovery_attempts WHERE kind = 'request' AND ip_hash IS NOT NULL) AS "request_rows!",
            (SELECT COUNT(*) FROM recovery_attempts WHERE kind = 'sent' AND user_id IS NOT NULL) AS "sent_rows!""#,
    )
    .fetch_one(fx.db())
    .await
    .map(|row| (row.request_rows, row.sent_rows))
    .unwrap();
    // 11 'request' rows from the per-IP section (10 accepted + 1
    // refused-but-recorded) + this fan-out request; the 10 accepted
    // per-IP requests + the fan-out's two accounts wrote 'sent' rows.
    assert_eq!((request_rows, sent_rows), (12, 12));
    assert_ne!(charge_a, charge_b);

    // --- Per-account spacing (replaces the old hourly per-account cap):
    // at most one email per account per RECOVERY_RESEND_SPACING_MINUTES,
    // and a spacing refusal writes NOTHING against the account — so
    // repeated requests can never block the owner's recovery (usernames
    // are public; the lockout regression).
    let a = seed_recoverable(fx.db(), "spacing-a", "spacing-a@example.com").await;
    let spacing_session = fx.anonymous_session().await;
    // 50 requests inside the hour, mixed fresh IPs and no XFF (so the
    // per-IP cap never fires): exactly ONE email enqueued.
    for n in 0..50 {
        if n % 2 == 0 {
            request_link(&fx, spacing_session, "spacing-a").await;
        } else {
            request_link_from_ip(
                &fx,
                spacing_session,
                "spacing-a",
                &format!("192.0.2.{}", n % 5 + 1),
            )
            .await;
        }
    }
    assert_eq!(
        user_recovery_count(&fx, a).await,
        1,
        "50 requests in the hour enqueue exactly one email"
    );

    // Backdate the account's 'sent' row past the spacing window: the next
    // request enqueues a second one (drive expiry with data, never
    // sleeps).
    sqlx::query!(
        "UPDATE recovery_attempts SET attempted_at = NOW() - make_interval(mins => $2)
         WHERE kind = 'sent' AND user_id = $1",
        a,
        (recovery::RECOVERY_RESEND_SPACING_MINUTES + 1) as i32,
    )
    .execute(fx.db())
    .await
    .unwrap();
    request_link_from_ip(&fx, spacing_session, "spacing-a", "192.0.2.90").await;
    assert_eq!(
        user_recovery_count(&fx, a).await,
        2,
        "a fresh spacing window sends again"
    );

    // --- A request refused by the per-IP cap writes zero 'sent' rows and
    // enqueues nothing; the victim's next request from a fresh IP still
    // sends.
    let b = seed_recoverable(fx.db(), "spacing-b", "spacing-b@example.com").await;
    request_link_from_ip(&fx, spacing_session, "spacing-b", "203.0.113.10").await;
    let b_sent: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_attempts WHERE kind = 'sent' AND user_id = $1"#,
        b,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(b_sent, 0, "the IP-capped request writes no 'sent' row");
    assert_eq!(
        user_recovery_count(&fx, b).await,
        0,
        "the IP-capped request enqueues nothing"
    );
    request_link_from_ip(&fx, spacing_session, "spacing-b", "192.0.2.91").await;
    assert_eq!(
        user_recovery_count(&fx, b).await,
        1,
        "the victim's next request from a fresh IP still sends"
    );

    // --- Two concurrent requests for the same account: the users-row lock
    // serializes the spacing check + 'sent' row + enqueue in one tx, so
    // exactly one email lands.
    let c = seed_recoverable(fx.db(), "spacing-c", "spacing-c@example.com").await;
    let s1 = fx.anonymous_session().await;
    let s2 = fx.anonymous_session().await;
    let (r1, r2) = tokio::join!(
        request_link_from_ip(&fx, s1, "spacing-c", "192.0.2.101"),
        request_link_from_ip(&fx, s2, "spacing-c", "192.0.2.102"),
    );
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        user_recovery_count(&fx, c).await,
        1,
        "concurrent requests land exactly one email"
    );

    // --- Independent per-account spacing under fan-out: backdate only
    // B's spacing clock, then a shared-email request enqueues ONLY B's
    // row — A is still inside its window, and its refusal writes nothing.
    let fanout_shared = "fanout@example.com";
    let fa = seed_recoverable(fx.db(), "fanout-a", fanout_shared).await;
    let fb = seed_recoverable(fx.db(), "fanout-b", fanout_shared).await;
    let fanout_session = fx.anonymous_session().await;
    request_link_from_ip(&fx, fanout_session, fanout_shared, "192.0.2.110").await;
    assert_eq!(
        user_recovery_count(&fx, fa).await,
        1,
        "fan-out sends to every eligible account"
    );
    assert_eq!(user_recovery_count(&fx, fb).await, 1);
    sqlx::query!(
        "UPDATE recovery_attempts SET attempted_at = NOW() - make_interval(mins => $2)
         WHERE kind = 'sent' AND user_id = $1",
        fb,
        (recovery::RECOVERY_RESEND_SPACING_MINUTES + 1) as i32,
    )
    .execute(fx.db())
    .await
    .unwrap();
    request_link_from_ip(&fx, fanout_session, fanout_shared, "192.0.2.111").await;
    assert_eq!(
        user_recovery_count(&fx, fb).await,
        2,
        "B's fresh window sends again"
    );
    assert_eq!(
        user_recovery_count(&fx, fa).await,
        1,
        "A stays skipped inside its spacing window under fan-out"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn token_single_use_and_expiry_at_the_route(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "route-token", "route-token@example.com").await;

    // GET renders the confirmation page WITHOUT consuming.
    let session_id = fx.anonymous_session().await;
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();
    let get = fx
        .get(&format!("/recover/verify?token={secret}"), session_id)
        .await;
    assert_eq!(get.status(), StatusCode::OK);
    assert!(body_string(get).await.contains("Set a new passkey"));

    // POST redeems: 303 into the restricted session.
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");

    // Replay on a fresh session: the uniform failure page.
    let replay_session = fx.anonymous_session().await;
    let replay = fx
        .post_form("/recover/verify", replay_session, &[("token", &secret)])
        .await;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_invalid_link_page(&body_string(replay).await);

    // An expired token: same page.
    let expired_secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();
    sqlx::query!(
        "UPDATE recovery_tokens SET expires_at = NOW() - INTERVAL '1 second' WHERE token_hash = $1",
        recovery::hash_secret(&expired_secret),
    )
    .execute(fx.db())
    .await
    .unwrap();
    let expired_session = fx.anonymous_session().await;
    let expired = fx
        .post_form(
            "/recover/verify",
            expired_session,
            &[("token", &expired_secret)],
        )
        .await;
    assert_eq!(expired.status(), StatusCode::OK);
    assert_invalid_link_page(&body_string(expired).await);
}

#[sqlx::test(migrations = "../migrations")]
async fn signed_in_session_cannot_enter_recovery(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "signed-in", "signed-in@example.com").await;
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();

    let signed_in = create_native_user_session(fx.db(), "signed-in-clicker").await;
    let response = fx
        .post_form("/recover/verify", signed_in, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(body.contains("Sign out first"), "{body}");
    assert!(body.contains("reopen the recovery link"), "{body}");
    // No pending recovery was stashed.
    let pending: Option<serde_json::Value> = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        signed_in,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert!(pending.is_none());

    // The token was NOT consumed: redeeming it on an anonymous session
    // still works.
    let anonymous = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", anonymous, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");
}

#[sqlx::test(migrations = "../migrations")]
async fn restricted_session_cannot_do_anything_but_enroll(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "restricted", "restricted@example.com").await;
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();

    let session_id = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");

    // Every authed route sees an ANONYMOUS session (user_id stays NULL).
    let me = fx.get("/me", session_id).await;
    assert_eq!(me.status(), StatusCode::UNAUTHORIZED);
    assert!(body_string(me).await.contains("Sign in required"));

    let security = fx.get("/settings/security", session_id).await;
    assert_eq!(security.status(), StatusCode::UNAUTHORIZED);

    let (status, body) = crate::routes::test_support::send_api_with_cookie(
        &fx.app,
        "GET",
        "/api/me",
        &crate::routes::test_support::signed_session_cookie(&fx.state, session_id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    let start = fx
        .post_json(
            "/settings/security/passkeys/start",
            Some(session_id),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(start.status(), StatusCode::UNAUTHORIZED);

    // The recovery page itself works and shows the username.
    let recovery_page = fx.get("/recover/passkey", session_id).await;
    assert_eq!(recovery_page.status(), StatusCode::OK);
    let body = body_string(recovery_page).await;
    assert!(body.contains("Add a new passkey"), "{body}");
    assert!(body.contains("@restricted"), "{body}");

    // A fresh anonymous session with no pending: redirect to /login with
    // the expiry flash.
    let fresh = fx.anonymous_session().await;
    let response = fx.get("/recover/passkey", fresh).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert_eq!(
        fx.flash(fresh).await.as_deref(),
        Some("Your recovery session expired — request a new link.")
    );
}

/// A wiremock-Mailed state sharing the fixture's pool, for driving
/// `SendNotificationEmailJob` in tests.
async fn mailgun_state(fx: &Fx) -> (wiremock::MockServer, crate::state::AppState) {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let mut state = fx.state.clone();
    state.mailer = crate::email::Mailer::new(
        Some(crate::email::MailgunConfig {
            api_key: "test".into(),
            domain: "mg.example.com".into(),
            from: "Arena <reply@example.com>".into(),
            base_url: server.uri(),
        }),
        reqwest::Client::new(),
    );
    (server, state)
}

fn delivered_forms(
    requests: &[wiremock::Request],
) -> Vec<std::collections::HashMap<String, String>> {
    requests
        .iter()
        .map(|request| {
            url::form_urlencoded::parse(&request.body)
                .into_owned()
                .collect()
        })
        .collect()
}

/// The recovery secret inside a delivered email's text body.
fn secret_of(form: &std::collections::HashMap<String, String>) -> String {
    let text = form.get("text").expect("text part");
    let after = text.split("token=").nth(1).expect("recovery link in text");
    after
        .split(|c: char| c.is_whitespace())
        .next()
        .expect("token then whitespace")
        .to_string()
}

/// The recovery secret from the delivered email naming `username` —
/// delivery order is not account order, and the tokens are random per
/// account, so they must be paired with their account through the email
/// body (sorting them would assign tokens to accounts by chance).
fn secret_naming(forms: &[std::collections::HashMap<String, String>], username: &str) -> String {
    let form = forms
        .iter()
        .find(|form| form.get("text").is_some_and(|text| text.contains(username)))
        .unwrap_or_else(|| panic!("delivered email naming {username}"));
    secret_of(form)
}

#[sqlx::test(migrations = "../migrations")]
async fn recovery_happy_path_end_to_end(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();

    // A user with a verified email and one existing passkey, seeded through
    // the REAL registration flow; the recovery runs from a separate
    // anonymous session.
    let owner_session = create_native_user_session(fx.db(), "recover-me").await;
    let user_id = user_of_session(fx.db(), owner_session).await;
    let existing_credential = fx
        .register(owner_session, &mut authenticator, "Old Key")
        .await;
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        user_id,
        "recover-me@example.com",
    )
    .execute(fx.db())
    .await
    .unwrap();

    // Request the link.
    let anonymous = fx.anonymous_session().await;
    request_link(&fx, anonymous, "recover-me").await;
    let notification_id: Uuid = sqlx::query_scalar!(
        "SELECT notification_id FROM notifications WHERE kind = 'passkey_recovery'",
    )
    .fetch_one(fx.db())
    .await
    .unwrap();

    // Deliver it against a wiremock Mailgun: exactly one request.
    let (server, state) = mailgun_state(&fx).await;
    SendNotificationEmailJob { notification_id }
        .run(state)
        .await
        .unwrap();
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 1);
    let forms = delivered_forms(&requests);
    assert_eq!(forms[0]["to"], "recover-me@example.com");
    let secret = secret_of(&forms[0]);

    // Redeem on an anonymous session.
    let response = fx
        .post_form("/recover/verify", anonymous, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");

    let recovery_page = fx.get("/recover/passkey", anonymous).await;
    assert_eq!(recovery_page.status(), StatusCode::OK);
    assert!(body_string(recovery_page).await.contains("@recover-me"));

    // Start the ceremony: the challenge excludes the EXISTING passkey.
    let start = fx
        .post_json(
            "/recover/passkey/start",
            Some(anonymous),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(start.status(), StatusCode::OK);
    let ccr: serde_json::Value = serde_json::from_str(&body_string(start).await).unwrap();
    let excluded = ccr["publicKey"]["excludeCredentials"].as_array().unwrap();
    assert!(
        excluded
            .iter()
            .any(|entry| entry["id"].as_str() == Some(existing_credential.as_str())),
        "{excluded:?} vs {existing_credential}"
    );

    // Finish: verify, enroll, rotate into a normal session.
    let credential = authenticator
        .do_registration(origin(), serde_json::from_value(ccr).unwrap())
        .unwrap();
    let credential_json = serde_json::to_string(&credential).unwrap();
    let response = fx
        .post_form(
            "/recover/passkey/finish",
            anonymous,
            &[("name", "New Key"), ("credential", &credential_json)],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");

    // The anonymous session rotated into a signed-in one.
    assert!(
        !fx.session_exists(anonymous).await,
        "complete_login rotated the session"
    );
    let signed_in = fx.newest_session_of(user_id).await.unwrap();
    assert_ne!(signed_in, owner_session);
    let me = fx.get("/me", signed_in).await;
    assert_eq!(me.status(), StatusCode::OK);
    assert!(body_string(me).await.contains("recover-me"));

    // BOTH the old and the new passkey rows exist — recovery never removes.
    let passkeys: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM passkey_credentials WHERE user_id = $1"#,
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(passkeys, 2);

    // Both security notices fired, with rendered content at record time.
    let rows = sqlx::query!(
        r#"SELECT n.kind, e.recipient_override, e.text, e.recovery_user_id
         FROM notifications n JOIN notification_emails e USING (notification_id)
         WHERE n.kind IN ('security_recovery_used', 'security_passkey_added')"#,
    )
    .fetch_all(fx.db())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        assert_eq!(
            row.recipient_override.as_deref(),
            Some("recover-me@example.com")
        );
        assert!(row.text.as_deref().is_some_and(|text| !text.is_empty()));
        assert!(row.recovery_user_id.is_none());
    }
    assert!(rows.iter().any(|row| row.kind == "security_recovery_used"));
    assert!(rows.iter().any(|row| {
        row.kind == "security_passkey_added"
            && row
                .text
                .as_deref()
                .is_some_and(|text| text.contains("New Key"))
    }));
}

#[sqlx::test(migrations = "../migrations")]
async fn recovery_finish_refuses_duplicate_credential(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let known = seed_recoverable(fx.db(), "dup-finish", "dup-finish@example.com").await;

    // Redeem into a restricted session.
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();
    let session_id = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");

    // Run the ceremony, then register the produced credential id under
    // ANOTHER user before finishing (the duplicate_registration technique).
    let start = fx
        .post_json(
            "/recover/passkey/start",
            Some(session_id),
            serde_json::json!({}),
        )
        .await;
    let ccr: serde_json::Value = serde_json::from_str(&body_string(start).await).unwrap();
    let credential = authenticator
        .do_registration(origin(), serde_json::from_value(ccr).unwrap())
        .unwrap();
    let credential_id = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        credential.raw_id.as_ref(),
    );
    let other = create_native_user(fx.db(), "dup-finish-other").await;
    sqlx::query!(
        "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
         VALUES ($1, $2, $3, 'Theirs')",
        other,
        credential_id,
        serde_json::json!({}),
    )
    .execute(fx.db())
    .await
    .unwrap();

    let credential_json = serde_json::to_string(&credential).unwrap();
    let response = fx
        .post_form(
            "/recover/passkey/finish",
            session_id,
            &[("name", "Mine"), ("credential", &credential_json)],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey is already registered on Battlesnake — sign in with it instead.")
    );
    // Zero new rows for the user, no notifications.
    let passkeys: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM passkey_credentials WHERE user_id = $1"#,
        known,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(passkeys, 1, "the original seed only");
    assert_eq!(notification_count(&fx, "security_recovery_used").await, 0);
    assert_eq!(notification_count(&fx, "security_passkey_added").await, 0);
    assert!(
        fx.session_exists(session_id).await,
        "no rotation on refusal"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn passkey_removed_between_mint_and_redeem_refuses(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "dekeyed", "dekeyed@example.com").await;
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();

    // The GitHub-fallback revoke outcome: no passkeys left.
    sqlx::query!("DELETE FROM passkey_credentials WHERE user_id = $1", known)
        .execute(fx.db())
        .await
        .unwrap();

    let session_id = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_invalid_link_page(&body_string(response).await);
    let pending: Option<serde_json::Value> = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert!(pending.is_none());
}

/// Round 2 (BLOCKER): a delivered link dies when its verified-email anchor
/// is REMOVED — the clear path retires outstanding tokens in the same tx
/// under the users-row lock, and redemption re-requires the anchor. A
/// GitHub+passkey hybrid that clears its address from settings leaves no
/// live link behind for the old inbox.
#[sqlx::test(migrations = "../migrations")]
async fn redeem_refused_after_verified_email_removed(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "email-clearer", "old@example.com").await;
    // GitHub-linked, so the clear is allowed (passkey-only is refused).
    crate::routes::test_support::set_github_email(fx.db(), known, None).await;

    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();

    // The production clear path (same tx, under the users-row lock).
    let mut tx = fx.db().begin().await.unwrap();
    let outcome =
        crate::models::notification_email::clear_unless_sole_verified_email(&mut tx, known)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        outcome,
        crate::models::notification_email::ClearOutcome::ClearedNotified { .. }
    ));

    // The clear retired the outstanding tokens.
    let live: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens
           WHERE user_id = $1 AND used_at IS NULL"#,
        known,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(live, 0, "the clear retires outstanding tokens");

    // And even a hand-revived token would hit the missing anchor: the
    // refusal is the uniform failure page, not a session.
    let session_id = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_invalid_link_page(&body_string(response).await);
    let pending: Option<serde_json::Value> = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert!(pending.is_none());
}

/// Round 2 (BLOCKER): a delivered link dies when the verified email is
/// REPLACED — the swap path (notification_email::consume) retires
/// outstanding tokens in the same tx under the users-row lock. The anchor
/// check alone would NOT catch this case (the account still HAS a verified
/// email — a different one), so this test pins the retirement itself.
#[sqlx::test(migrations = "../migrations")]
async fn redeem_refused_after_verified_email_replaced(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "email-swapper", "old@example.com").await;

    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();

    // The production swap path: request confirmation for the new address,
    // hand-set its pending token, consume. The old inbox keeps its link.
    let mut tx = fx.db().begin().await.unwrap();
    crate::models::notification_email::request_confirmation(&mut tx, known, "new@example.com")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let swap_secret = crate::models::notification_email::new_secret();
    sqlx::query!(
        "UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours'
         WHERE request_id = (SELECT pending_notification_email_request_id FROM users WHERE user_id = $1)",
        known,
        crate::models::recovery::hash_secret(&swap_secret),
    )
    .execute(fx.db())
    .await
    .unwrap();
    assert!(
        crate::models::notification_email::consume(fx.db(), known, &swap_secret)
            .await
            .unwrap()
    );
    let confirmed: Option<String> = sqlx::query_scalar!(
        "SELECT notification_email FROM users WHERE user_id = $1",
        known,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(confirmed.as_deref(), Some("new@example.com"));

    // The old link is dead even though a (new) verified email exists.
    let live: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens
           WHERE user_id = $1 AND used_at IS NULL"#,
        known,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(live, 0, "the swap retires outstanding tokens");

    let session_id = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_invalid_link_page(&body_string(response).await);
    let pending: Option<serde_json::Value> = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert!(pending.is_none());
}

#[sqlx::test(migrations = "../migrations")]
async fn redeem_failure_rolls_back_token_so_link_survives(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "boom-redeem", "boom-redeem@example.com").await;
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();
    let session_id = fx.anonymous_session().await;

    // Force a mid-redeem failure: the restricted-session stash aborts, so
    // the whole redemption (consume + sibling retirement) must roll back
    // and the link survive (the claim-link rollback rule; DDL through
    // `query!` is precedented — claim.rs does exactly this pair).
    sqlx::query!(
        "CREATE FUNCTION sessions_recover_boom() RETURNS trigger
         LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''boom''; END'"
    )
    .execute(fx.db())
    .await
    .unwrap();
    sqlx::query!(
        "CREATE TRIGGER fail_pending_recovery_stash BEFORE UPDATE ON sessions
         FOR EACH ROW WHEN (NEW.pending_recovery IS NOT NULL)
         EXECUTE FUNCTION sessions_recover_boom()"
    )
    .execute(fx.db())
    .await
    .unwrap();

    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    // The link survived: the redemption was rolled back with the stash.
    let unused: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens
           WHERE used_at IS NULL"#,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(unused, 1, "transient redeem failure burned the link");

    // With the failure gone, the same token redeems normally.
    sqlx::query!("DROP TRIGGER fail_pending_recovery_stash ON sessions")
        .execute(fx.db())
        .await
        .unwrap();
    sqlx::query!("DROP FUNCTION sessions_recover_boom()")
        .execute(fx.db())
        .await
        .unwrap();
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");
}

#[sqlx::test(migrations = "../migrations")]
async fn redeem_kills_sibling_tokens(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "siblings", "siblings@example.com").await;
    let first = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();
    let second = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();

    let session_id = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", session_id, &[("token", &first)])
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");

    let other_session = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", other_session, &[("token", &second)])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_invalid_link_page(&body_string(response).await);

    let used: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM recovery_tokens WHERE used_at IS NOT NULL"#,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(used, 2, "both rows retired by the first redemption");
}

#[sqlx::test(migrations = "../migrations")]
async fn cancel_clears_recovery(pool: PgPool) {
    let fx = Fx::new(pool);
    let known = seed_recoverable(fx.db(), "canceller", "canceller@example.com").await;
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();
    let session_id = fx.anonymous_session().await;
    fx.post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;

    let response = fx.post_form("/recover/cancel", session_id, &[]).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
    let pending: Option<serde_json::Value> = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert!(pending.is_none());
    // A later /recover/passkey GET redirects to /login.
    let response = fx.get("/recover/passkey", session_id).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login");
}

#[sqlx::test(migrations = "../migrations")]
async fn shared_email_fans_out_per_account_and_redeems_independently(pool: PgPool) {
    let fx = Fx::new(pool);
    let shared = "twin@example.com";
    let a = seed_recoverable(fx.db(), "twin-a", shared).await;
    let b = seed_recoverable(fx.db(), "twin-b", shared).await;

    // One request by the shared EMAIL: two notification rows — one per
    // account, each with its own recovery_user_id pin.
    let session_id = fx.anonymous_session().await;
    request_link(&fx, session_id, shared).await;
    let rows = sqlx::query!(
        r#"SELECT n.user_id, e.recipient_override, e.recovery_user_id
         FROM notifications n JOIN notification_emails e USING (notification_id)
         WHERE n.kind = 'passkey_recovery'"#,
    )
    .fetch_all(fx.db())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        assert_eq!(row.recipient_override.as_deref(), Some(shared));
        assert_eq!(row.recovery_user_id, Some(row.user_id));
    }
    assert!(rows.iter().any(|row| row.user_id == a));
    assert!(rows.iter().any(|row| row.user_id == b));

    // Reset both spacing clocks (16 minutes back — past the window) so
    // the username request below can actually enqueue (drive expiry with
    // data, never sleeps).
    sqlx::query!(
        "UPDATE recovery_attempts SET attempted_at = NOW() - make_interval(mins => $1)
         WHERE kind = 'sent'",
        (recovery::RECOVERY_RESEND_SPACING_MINUTES + 1) as i32,
    )
    .execute(fx.db())
    .await
    .unwrap();

    // A request by A's USERNAME enqueues only A's row.
    let username_session = fx.anonymous_session().await;
    request_link(&fx, username_session, "twin-a").await;
    let a_rows: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE kind = 'passkey_recovery' AND user_id = $1"#,
        a,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    let b_rows: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE kind = 'passkey_recovery' AND user_id = $1"#,
        b,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!((a_rows, b_rows), (2, 1));

    // Deliver BOTH through a wiremock Mailgun: two requests, both to the
    // shared address, each naming its own username.
    let (server, state) = mailgun_state(&fx).await;
    for user_id in [a, b] {
        let notification_id: Uuid = sqlx::query_scalar!(
            "SELECT notification_id FROM notifications WHERE user_id = $1 AND kind = 'passkey_recovery'",
            user_id,
        )
        .fetch_one(fx.db())
        .await
        .unwrap();
        SendNotificationEmailJob { notification_id }
            .run(state.clone())
            .await
            .unwrap();
    }
    let requests = server.received_requests().await.expect("wiremock requests");
    assert_eq!(requests.len(), 2);
    let forms = delivered_forms(&requests);
    for form in &forms {
        assert_eq!(form["to"], shared);
    }
    // Pair each secret with the account it belongs to via the username in
    // ITS email body — delivery order is not account order, and the
    // tokens are random per account, so pairing them by anything else
    // (sorting) would assign tokens to accounts by chance.
    let a_secret = secret_naming(&forms, "twin-a");
    let b_secret = secret_naming(&forms, "twin-b");
    assert_ne!(a_secret, b_secret, "each account mints its own token");
    let texts: Vec<&String> = forms.iter().map(|f| f.get("text").unwrap()).collect();
    assert!(
        texts
            .iter()
            .any(|text| text.contains("twin-a") && !text.contains("twin-b")),
        "disambiguating username copy: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.contains("twin-b") && !text.contains("twin-a")),
        "disambiguating username copy: {texts:?}"
    );

    // Redeem A's token: A enters recovery, B's token stays live.
    let a_session = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", a_session, &[("token", &a_secret)])
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");
    let a_pending = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        a_session,
    )
    .fetch_one(fx.db())
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        pending_user_id(a_pending),
        a,
        "the secret from A's email opens A's account"
    );

    let b_session = fx.anonymous_session().await;
    let response = fx
        .post_form("/recover/verify", b_session, &[("token", &b_secret)])
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");
    let b_pending = sqlx::query_scalar!(
        r#"SELECT pending_recovery AS "pending?" FROM sessions WHERE session_id = $1"#,
        b_session,
    )
    .fetch_one(fx.db())
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        pending_user_id(b_pending),
        b,
        "B's token is STILL live — sibling retirement is per-account"
    );
}

/// A pending-recovery JSON's user_id.
fn pending_user_id(value: serde_json::Value) -> Uuid {
    serde_json::from_value::<crate::models::recovery::PendingRecovery>(value)
        .unwrap()
        .user_id
}

/// The exclude_credentials cap is a client-side cliff: seed more than the
/// limit and assert the returned challenge stays capped (Chromium refuses
/// past 64 descriptors; the server caps at 20).
#[sqlx::test(migrations = "../migrations")]
async fn recovery_start_caps_exclude_credentials(pool: PgPool) {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let fx = Fx::new(pool);
    let known = create_native_user(fx.db(), "cap-user").await;
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        known,
        "cap@example.com",
    )
    .execute(fx.db())
    .await
    .unwrap();
    // Encoded (round-trippable) ids: recovery_passkey_start drops ids that
    // don't decode as unpadded base64url, so raw "cred-cap-{n}" strings
    // would silently shrink the exclude list.
    for n in 0..66 {
        sqlx::query!(
            "INSERT INTO passkey_credentials (user_id, credential_id, passkey, name)
             VALUES ($1, $2, $3, 'Key')",
            known,
            URL_SAFE_NO_PAD.encode(format!("cap-{n}")),
            serde_json::json!({}),
        )
        .execute(fx.db())
        .await
        .unwrap();
    }
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), known)
        .await
        .unwrap();
    let session_id = fx.anonymous_session().await;
    fx.post_form("/recover/verify", session_id, &[("token", &secret)])
        .await;

    let start = fx
        .post_json(
            "/recover/passkey/start",
            Some(session_id),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(start.status(), StatusCode::OK);
    let ccr: serde_json::Value = serde_json::from_str(&body_string(start).await).unwrap();
    let excluded = ccr["publicKey"]["excludeCredentials"].as_array().unwrap();
    assert_eq!(
        excluded.len() as i64,
        crate::models::passkey::EXCLUDE_CREDENTIALS_LIMIT,
        "{excluded:?}"
    );
}

fn global_cap_state(pool: PgPool, limit: i64) -> crate::state::AppState {
    let mut state = crate::state::AppState::test_from_pool(pool);
    let mut config = (*state.config).clone();
    config.signup_global_max_per_hour = limit;
    state.config = std::sync::Arc::new(config);
    state
}

async fn assert_global_refusal(response: axum::response::Response) {
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_string(response).await;
    assert!(
        body.contains("Too many recovery requests right now — try again later."),
        "{body}"
    );
    assert!(body.contains(r#"action="/recover""#), "{body}");
    assert!(!body.contains("Check your email"), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn recovery_global_cap_ignores_xff_and_identifier(pool: PgPool) {
    let fx = Fx::with_state(global_cap_state(pool, 5));
    let session_id = fx.anonymous_session().await;
    let allowed = seed_recoverable(fx.db(), "global-allowed", "allowed@example.com").await;
    let refused = seed_recoverable(fx.db(), "global-refused", "refused@example.com").await;
    for n in 1..=5 {
        let identifier = if n == 1 {
            "global-allowed".to_string()
        } else {
            format!("unknown-{n}@example.com")
        };
        let response = request_link_from_ip(
            &fx,
            session_id,
            &identifier,
            &format!("10.0.0.{n}, 10.1.0.{n}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_notice_page(&body_string(response).await);
    }
    assert_eq!(user_recovery_count(&fx, allowed).await, 1);
    assert_global_refusal(
        request_link_from_ip(&fx, session_id, "global-refused", "10.0.0.6, 10.1.0.6").await,
    )
    .await;
    assert_global_refusal(request_link(&fx, session_id, "refused@example.com").await).await;
    assert_eq!(user_recovery_count(&fx, refused).await, 0);
    assert_eq!(notification_count(&fx, "passkey_recovery").await, 1);
    let emails: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notification_emails")
        .fetch_one(fx.db())
        .await
        .unwrap();
    assert_eq!(emails, 1);
    let requests: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM recovery_attempts WHERE kind = 'request'")
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(requests, 7);
    let null_ip: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM recovery_attempts WHERE kind = 'request' AND ip_hash IS NULL",
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(null_ip, 1);
    let sent: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM recovery_attempts WHERE kind = 'sent'")
            .fetch_one(fx.db())
            .await
            .unwrap();
    assert_eq!(sent, 1);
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

#[sqlx::test(migrations = "../migrations")]
async fn recovery_global_cap_alerts_once_without_pii(pool: PgPool) {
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
    let response = request_link_from_ip(
        &fx,
        session_id,
        "leak-check-1@example.com",
        "10.0.0.1, 10.1.0.1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_notice_page(&body_string(response).await);
    for n in 2..=4 {
        assert_global_refusal(
            request_link_from_ip(
                &fx,
                session_id,
                &format!("leak-check-{n}@example.com"),
                &format!("10.0.0.{n}, 10.1.0.{n}"),
            )
            .await,
        )
        .await;
    }
    wait_for_webhooks(&mock, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let payload: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        payload["content"],
        "⚠️ Global recovery cap tripped: more than 1 in the last hour; new requests are being refused."
    );
    let body = String::from_utf8_lossy(&requests[0].body);
    for secret in ["leak-check", "@example.com", "10.0.0.", "10.1.0."] {
        assert!(!body.contains(secret), "{body}");
    }
    sqlx::query("DELETE FROM global_cap_alerts WHERE kind = 'recovery'")
        .execute(fx.db())
        .await
        .unwrap();
    assert_global_refusal(request_link(&fx, session_id, "leak-check-next@example.com").await).await;
    assert_eq!(wait_for_webhooks(&mock, 2).await.len(), 2);
}

async fn redeem(fx: &Fx, sid: Uuid, owner: Uuid) -> Uuid {
    let secret = recovery::create_token(&mut fx.db().acquire().await.unwrap(), owner)
        .await
        .unwrap();
    let response = fx
        .post_form("/recover/verify", sid, &[("token", &secret)])
        .await;
    assert_eq!(response.headers()[header::LOCATION], "/recover/passkey");
    recovery::pending_recovery(fx.db(), sid)
        .await
        .unwrap()
        .unwrap()
        .grant_id
        .unwrap()
}

async fn recovery_answer(fx: &Fx, sid: Uuid) -> String {
    let start = fx
        .post_json("/recover/passkey/start", Some(sid), serde_json::json!({}))
        .await;
    assert_eq!(start.status(), StatusCode::OK);
    let options = serde_json::from_str(&body_string(start).await).unwrap();
    serde_json::to_string(&authenticator().do_registration(origin(), options).unwrap()).unwrap()
}

#[sqlx::test(migrations = "../migrations")]
async fn replacing_even_the_same_owner_invalidates_recovery_proofs(
    pool: PgPool,
) -> cja::Result<()> {
    use super::passkey_auth_tests::{assert_lost, race};
    let fx = Fx::new(pool);
    let owner = seed_recoverable(fx.db(), "grant-test", "grant@example.com").await;
    let sid = fx.anonymous_session().await;
    let mut grant = redeem(&fx, sid, owner).await;
    for mode in ["cancel", "replace", "starting", "verified"] {
        let raw = recovery_answer(&fx, sid).await;
        let fields = [("credential", raw.as_str())];
        let finish = || fx.post_form("/recover/passkey/finish", sid, &fields);
        let replace = async {
            if mode == "cancel" {
                fx.post_form("/recover/cancel", sid, &[]).await;
            }
            let token = recovery::create_token(&mut fx.db().acquire().await.unwrap(), owner)
                .await
                .unwrap();
            fx.post_form("/recover/verify", sid, &[("token", &token)])
                .await
        };
        match mode {
            "starting" => {
                let (stale, other) = race(
                    "starting",
                    fx.post_json("/recover/passkey/start", Some(sid), serde_json::json!({})),
                    replace,
                )
                .await;
                assert_eq!(other.headers()[header::LOCATION], "/recover/passkey");
                assert_eq!(stale.status(), StatusCode::UNPROCESSABLE_ENTITY);
                assert!(body_string(stale).await.contains("try again"));
            }
            "verified" => {
                let (stale, other) = race("verified", finish(), replace).await;
                assert_eq!(other.headers()[header::LOCATION], "/recover/passkey");
                assert_lost(stale, "/login");
            }
            _ => {
                assert_eq!(
                    replace.await.headers()[header::LOCATION],
                    "/recover/passkey"
                );
                assert_lost(finish().await, "/recover/passkey");
            }
        }
        let next = recovery::pending_recovery(fx.db(), sid)
            .await?
            .unwrap()
            .grant_id
            .unwrap();
        assert_ne!(grant, next);
        grant = next;
        assert_eq!(fx.session_count_of(owner).await, 0);
        assert_eq!(notification_count(&fx, "security_recovery_used").await, 0);
        assert_eq!(notification_count(&fx, "security_passkey_added").await, 0);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM passkey_credentials")
                .fetch_one(fx.db())
                .await?,
            1
        );
    }
    let raw = recovery_answer(&fx, sid).await;
    let fields = [("credential", raw.as_str())];
    let finish = || fx.post_form("/recover/passkey/finish", sid, &fields);
    let (loser, winner) = race("extracted", finish(), finish()).await;
    assert_lost(loser, "/login");
    assert_eq!(winner.headers()[header::LOCATION], "/");
    assert!(!fx.session_exists(sid).await);
    assert_eq!(fx.session_count_of(owner).await, 1);
    fx.assert_winner_cookie(winner.headers(), owner).await;
    assert_eq!(notification_count(&fx, "security_recovery_used").await, 1);
    assert_eq!(notification_count(&fx, "security_passkey_added").await, 1);
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn recovery_expiry_and_notice_failure_restore_grant(pool: PgPool) -> cja::Result<()> {
    use super::passkey_auth_tests::{assert_lost, expire_during_rotation};
    let fx = Fx::new(pool);
    let owner = seed_recoverable(fx.db(), "notice-test", "notice@example.com").await;
    let sid = fx.anonymous_session().await;
    let grant = redeem(&fx, sid, owner).await;
    expire_during_rotation(fx.db()).await?;
    for fail_notice in [false, true] {
        if fail_notice {
            sqlx::query("ALTER TABLE notifications ADD CONSTRAINT fail_notice CHECK (kind <> 'security_passkey_added')").execute(fx.db()).await?;
        }
        let raw = recovery_answer(&fx, sid).await;
        let response = fx
            .post_form("/recover/passkey/finish", sid, &[("credential", &raw)])
            .await;
        if fail_notice {
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        } else {
            assert_lost(response, "/login");
        }
        assert_eq!(
            recovery::pending_recovery(fx.db(), sid)
                .await?
                .unwrap()
                .grant_id,
            Some(grant)
        );
        assert_eq!(fx.session_count_of(owner).await, 0);
        assert_eq!(notification_count(&fx, "security_recovery_used").await, 0);
        assert_eq!(notification_count(&fx, "security_passkey_added").await, 0);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM passkey_credentials")
                .fetch_one(fx.db())
                .await?,
            1
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn cancellation_waits_for_start_and_removes_its_slot(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let owner = seed_recoverable(fx.db(), "start-cancel", "cancel@example.com").await;
    let sid = fx.anonymous_session().await;
    redeem(&fx, sid, owner).await;
    let cancel = recovery::clear_pending_recovery(fx.db(), sid);
    tokio::pin!(cancel);
    let waiter_query =
        "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database()
        AND wait_event_type='Lock' AND query LIKE '%SELECT pending_recovery%FOR NO KEY UPDATE%')";
    let (started, ()) = super::passkey_auth_tests::race(
        "locked",
        fx.post_json("/recover/passkey/start", Some(sid), serde_json::json!({})),
        async {
            // Poll cancellation only after start holds the lock. Keep the
            // same future pending until the race releases the start.
            loop {
                tokio::select! {
                    _ = &mut cancel => panic!("cancellation did not wait for start"),
                    waiting = sqlx::query_scalar::<_, bool>(waiter_query).fetch_one(fx.db()) => {
                        if waiting.unwrap() {
                            break;
                        }
                    }
                }
            }
        },
    )
    .await;
    assert_eq!(started.status(), StatusCode::OK);
    assert!(body_string(started).await.contains("publicKey"));
    tokio::time::timeout(std::time::Duration::from_secs(5), cancel).await??;
    assert!(recovery::pending_recovery(fx.db(), sid).await?.is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM webauthn_challenges WHERE session_id=$1"
        )
        .bind(sid)
        .fetch_one(fx.db())
        .await?,
        0
    );
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn recovery_proof_cannot_outlive_another_accounts_login(pool: PgPool) -> cja::Result<()> {
    let fx = Fx::new(pool);
    let owner = seed_recoverable(fx.db(), "proof-loser", "loser@example.com").await;
    let mut device = authenticator();
    let other = create_user_session(fx.db(), 3211201, false).await;
    let winner = user_of_session(fx.db(), other).await;
    let key = fx.register(other, &mut device, "Winner").await;
    let sid = fx.anonymous_session().await;
    redeem(&fx, sid, owner).await;
    let raw = recovery_answer(&fx, sid).await;
    let (a, b) = super::passkey_auth_tests::race(
        "verified",
        fx.post_form("/recover/passkey/finish", sid, &[("credential", &raw)]),
        async {
            let assertion = fx
                .passkey_login_credential(sid, serde_json::json!({}), &key, &mut device)
                .await;
            fx.finish_login(sid, &assertion).await
        },
    )
    .await;
    super::passkey_auth_tests::assert_lost(a, "/login");
    assert_eq!(b.headers()[header::LOCATION], "/");
    assert!(!fx.session_exists(sid).await);
    let fresh = fx.assert_winner_cookie(b.headers(), winner).await;
    assert_ne!(fresh, other);
    assert_eq!(fx.session_count_of(winner).await, 2);
    assert_eq!(fx.session_count_of(owner).await, 0);
    assert_eq!(notification_count(&fx, "security_recovery_used").await, 0);
    assert_eq!(notification_count(&fx, "security_passkey_added").await, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM passkey_credentials WHERE user_id=$1")
            .bind(owner)
            .fetch_one(fx.db())
            .await?,
        1
    );
    Ok(())
}
