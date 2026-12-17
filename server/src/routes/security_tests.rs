//! Settings > Security routes (DEV-2851): page, registration start/finish,
//! rename, revoke.

use axum::http::{StatusCode, header};
use sqlx::PgPool;
use uuid::Uuid;

use super::passkey_auth_tests::{Fx, authenticator, body_string, user_of_session};
use crate::{
    models::passkey,
    routes::test_support::{create_native_user_session, create_user_session, session_user_id},
};

/// A user with no `github_identities` row, signed in on a fresh session.
/// Returns (user_id, session_id). (DEV-2852: the shared test-support
/// helper now creates this shape.)
async fn identityless_user_session(pool: &PgPool, username: &str) -> (Uuid, Uuid) {
    let session_id = create_native_user_session(pool, username).await;
    let user_id = session_user_id(pool, session_id).await;
    (user_id, session_id)
}

/// A stored passkey row (opaque JSON — enough for page/rename/revoke).
async fn seed_passkey(pool: &PgPool, user_id: Uuid, credential_id: &str, name: &str) -> Uuid {
    match passkey::insert_credential(pool, user_id, credential_id, &serde_json::json!({}), name)
        .await
        .unwrap()
    {
        passkey::InsertOutcome::Inserted { passkey_id } => passkey_id,
        passkey::InsertOutcome::AlreadyRegistered => panic!("duplicate {credential_id}"),
    }
}

async fn passkey_name(pool: &PgPool, passkey_id: Uuid) -> Option<String> {
    sqlx::query_scalar!(
        "SELECT name FROM passkey_credentials WHERE passkey_id = $1",
        passkey_id,
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn passkey_count(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM passkey_credentials WHERE user_id = $1"#,
        user_id,
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn start_json(fx: &Fx, session_id: Uuid) -> serde_json::Value {
    let response = fx
        .post_json(
            "/settings/security/passkeys/start",
            Some(session_id),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_str(&body_string(response).await).unwrap()
}

fn assert_back_to_security(response: &axum::response::Response) {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/settings/security");
}

#[sqlx::test(migrations = "../migrations")]
async fn security_page_requires_sign_in(pool: PgPool) {
    let fx = Fx::new(pool);
    let response = fx.get_anonymous("/settings/security").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = body_string(response).await;
    assert!(body.contains("Sign in required"), "{body}");
    assert!(body.contains(r#"href="/login""#), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn security_page_lists_github_and_passkeys(pool: PgPool) {
    let fx = Fx::new(pool);

    // GitHub-linked user with two passkeys.
    let session_id = create_user_session(fx.db(), 2_851_201, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;
    let laptop = seed_passkey(fx.db(), user_id, "cred-page-a", "Laptop").await;
    let phone = seed_passkey(fx.db(), user_id, "cred-page-b", "Phone").await;
    sqlx::query!(
        "UPDATE passkey_credentials SET last_used_at = NOW() - INTERVAL '2 hours' WHERE passkey_id = $1",
        phone,
    )
    .execute(fx.db())
    .await
    .unwrap();

    let response = fx.get("/settings/security", session_id).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(body.contains("GitHub — @test-user-2851201"), "{body}");
    assert!(body.contains("Managed by GitHub sign-in."), "{body}");
    assert!(!body.contains("GitHub isn't linked."), "{body}");
    for (id, name) in [(laptop, "Laptop"), (phone, "Phone")] {
        assert!(body.contains(name), "{body}");
        assert!(
            body.contains(&format!(
                r#"action="/settings/security/passkeys/{id}/rename""#
            )),
            "{body}"
        );
        assert!(
            body.contains(&format!(
                r#"action="/settings/security/passkeys/{id}/revoke""#
            )),
            "{body}"
        );
    }
    assert!(body.contains("last used never"), "{body}");
    assert!(body.contains("2 hours ago"), "{body}");
    assert!(body.contains(r#"id="passkey-add-btn""#), "{body}");
    super::passkey_auth_tests::assert_passkey_controller(&body);

    // Identity-less user: the note, plus their passkey still renders.
    let (other, other_session) = identityless_user_session(fx.db(), "no-github-page").await;
    let key = seed_passkey(fx.db(), other, "cred-page-c", "Security Key").await;
    let body = body_string(fx.get("/settings/security", other_session).await).await;
    assert!(body.contains("GitHub isn't linked."), "{body}");
    assert!(!body.contains("Managed by GitHub sign-in."), "{body}");
    assert!(body.contains("Security Key"), "{body}");
    assert!(
        body.contains(&format!(
            r#"action="/settings/security/passkeys/{key}/revoke""#
        )),
        "{body}"
    );
    assert!(!body.contains("Laptop"), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn register_start_requires_sign_in_and_returns_exclude_list_and_discoverable_hint(
    pool: PgPool,
) {
    let fx = Fx::new(pool);
    let anonymous = fx
        .post_json(
            "/settings/security/passkeys/start",
            None,
            serde_json::json!({}),
        )
        .await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let session_id = create_user_session(fx.db(), 2_851_202, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;
    // A real base64url credential id ("AQID" = [1, 2, 3]).
    seed_passkey(fx.db(), user_id, "AQID", "Old key").await;

    let ccr = start_json(&fx, session_id).await;
    let exclude = ccr["publicKey"]["excludeCredentials"].as_array().unwrap();
    assert_eq!(exclude.len(), 1, "{ccr}");
    assert_eq!(exclude[0]["id"], "AQID");
    let selection = &ccr["publicKey"]["authenticatorSelection"];
    assert_eq!(selection["residentKey"], "preferred", "{ccr}");
    assert_eq!(selection["requireResidentKey"], false, "{ccr}");
    // The challenge row is a registration bound to this user.
    let bound_row = sqlx::query!(
        r#"SELECT kind, user_id FROM webauthn_challenges WHERE session_id = $1"#,
        session_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(bound_row.kind, "registration");
    assert_eq!(bound_row.user_id, Some(user_id));

    // 21 passkeys: the exclude list is capped at exactly 20 (the newest).
    for n in 0..20 {
        let id = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            [n as u8 + 10, 0xAB],
        );
        seed_passkey(fx.db(), user_id, &id, "More").await;
    }
    sqlx::query!(
        "UPDATE passkey_credentials SET created_at = NOW() - INTERVAL '1 day' WHERE credential_id = 'AQID'"
    )
    .execute(fx.db())
    .await
    .unwrap();
    let ccr = start_json(&fx, session_id).await;
    let exclude = ccr["publicKey"]["excludeCredentials"].as_array().unwrap();
    assert_eq!(exclude.len(), passkey::EXCLUDE_CREDENTIALS_LIMIT as usize);
    assert!(
        exclude.iter().all(|c| c["id"] != "AQID"),
        "the oldest key is the one dropped: {ccr}"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn register_finish_without_challenge_flashes(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_user_session(fx.db(), 2_851_203, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;

    let response = fx
        .post_form(
            "/settings/security/passkeys/finish",
            session_id,
            &[("name", "Key"), ("credential", "{}")],
        )
        .await;
    assert_back_to_security(&response);
    assert_eq!(passkey_count(fx.db(), user_id).await, 0);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Your add-passkey request expired — try again.")
    );
}

/// The registration finish names the passkey with the shared name rule and
/// refuses a too-long name without storing anything.
#[sqlx::test(migrations = "../migrations")]
async fn register_finish_applies_the_name_rule(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_user_session(fx.db(), 2_851_207, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;
    let mut authenticator = authenticator();

    let blank = fx.register(session_id, &mut authenticator, "   ").await;
    let name: String = sqlx::query_scalar!(
        "SELECT name FROM passkey_credentials WHERE credential_id = $1",
        blank,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(name, "Passkey");
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Passkey added.")
    );

    // Too long: a full valid ceremony, refused on the name.
    let start = fx
        .post_json(
            "/settings/security/passkeys/start",
            Some(session_id),
            serde_json::json!({}),
        )
        .await;
    let ccr = serde_json::from_str(&body_string(start).await).unwrap();
    let credential = authenticator
        .do_registration(super::passkey_auth_tests::origin(), ccr)
        .unwrap();
    let long = "x".repeat(passkey::MAX_PASSKEY_NAME_LEN + 1);
    let response = fx
        .post_form(
            "/settings/security/passkeys/finish",
            session_id,
            &[
                ("name", long.as_str()),
                ("credential", &serde_json::to_string(&credential).unwrap()),
            ],
        )
        .await;
    assert_back_to_security(&response);
    assert_eq!(passkey_count(fx.db(), user_id).await, 1);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Passkey names can be at most 100 characters.")
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn register_finish_rechecks_expiry_after_session_lock_wait(pool: PgPool) -> cja::Result<()> {
    use std::time::Duration;

    let fx = Fx::new(pool);
    let (owner, sid) = identityless_user_session(fx.db(), "expiring-session").await;
    sqlx::query("UPDATE users SET notification_email=$2 WHERE user_id=$1")
        .bind(owner)
        .bind("expiring@example.com")
        .execute(fx.db())
        .await?;
    let options = serde_json::from_value(start_json(&fx, sid).await)?;
    let answer = authenticator()
        .do_registration(super::passkey_auth_tests::origin(), options)
        .unwrap();
    let raw = serde_json::to_string(&answer)?;

    // Commit the deadline before taking the lock. Updating the tuple in the
    // holder would force Postgres to re-evaluate even a pre-lock predicate.
    sqlx::query(
        "UPDATE sessions SET expires_at=clock_timestamp()+interval '3 seconds' WHERE session_id=$1",
    )
    .bind(sid)
    .execute(fx.db())
    .await?;
    let mut holder = fx.db().begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM sessions WHERE session_id=$1 FOR UPDATE")
            .bind(sid)
            .fetch_one(&mut *holder)
            .await?;
    let release_after_expiry = async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
             WHERE datname=current_database() AND wait_event_type='Lock'
             AND query LIKE '%FROM sessions%FOR UPDATE%' AND $1=ANY(pg_blocking_pids(pid)))",
        )
        .bind(pid)
        .fetch_one(fx.db())
        .await?
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let live = "SELECT expires_at > clock_timestamp() FROM sessions WHERE session_id=$1";
        assert!(
            sqlx::query_scalar::<_, bool>(live)
                .bind(sid)
                .fetch_one(&mut *holder)
                .await?
        );
        while sqlx::query_scalar::<_, bool>(live)
            .bind(sid)
            .fetch_one(&mut *holder)
            .await?
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        holder.commit().await
    };
    let fields = [("credential", raw.as_str())];
    let finish = fx.post_form("/settings/security/passkeys/finish", sid, &fields);
    let (response, released) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(finish, release_after_expiry)
    })
    .await?;
    released?;
    assert_back_to_security(&response);
    assert_eq!(passkey_count(fx.db(), owner).await, 0);
    let notices: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notifications WHERE user_id=$1 AND kind='security_passkey_added'",
    )
    .bind(owner)
    .fetch_one(fx.db())
    .await?;
    assert_eq!(notices, 0);
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn register_finish_survives_user_switch(pool: PgPool) {
    let fx = Fx::new(pool);
    let alice_session = create_user_session(fx.db(), 2_851_204, false).await;
    let alice = user_of_session(fx.db(), alice_session).await;
    let bob_session = create_user_session(fx.db(), 2_851_214, false).await;
    let bob = user_of_session(fx.db(), bob_session).await;

    // A real registration state started by alice, sitting on bob's session
    // (a ceremony started before the session's user changed).
    fx.state
        .webauthn
        .start_enrollment(
            fx.db(),
            bob_session,
            alice,
            cja_passkey::Enrollment::Add,
            "alice",
            "alice",
        )
        .await
        .unwrap();

    let response = fx
        .post_form(
            "/settings/security/passkeys/finish",
            bob_session,
            &[("name", "Key"), ("credential", "{}")],
        )
        .await;
    assert_back_to_security(&response);
    assert_eq!(
        fx.flash(bob_session).await.as_deref(),
        Some("Your add-passkey request expired — try again.")
    );
    assert_eq!(passkey_count(fx.db(), bob).await, 0);
    assert_eq!(passkey_count(fx.db(), alice).await, 0);
    // The refused consume left alice's ceremony in place (bound, unburnt).
    let remaining: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM webauthn_challenges WHERE session_id = $1"#,
        bob_session,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(remaining, 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn duplicate_registration_is_refused(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_user_session(fx.db(), 2_851_208, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;
    let mut authenticator = authenticator();

    let start = fx
        .post_json(
            "/settings/security/passkeys/start",
            Some(session_id),
            serde_json::json!({}),
        )
        .await;
    let ccr = serde_json::from_str(&body_string(start).await).unwrap();
    let credential = authenticator
        .do_registration(super::passkey_auth_tests::origin(), ccr)
        .unwrap();
    let credential_id = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        credential.raw_id.as_ref(),
    );
    // Someone already holds this credential id.
    let other = crate::routes::test_support::create_user(fx.db(), 2_851_218, false).await;
    seed_passkey(fx.db(), other, &credential_id, "Theirs").await;

    let response = fx
        .post_form(
            "/settings/security/passkeys/finish",
            session_id,
            &[
                ("name", "Mine"),
                ("credential", &serde_json::to_string(&credential).unwrap()),
            ],
        )
        .await;
    assert_back_to_security(&response);
    assert_eq!(passkey_count(fx.db(), user_id).await, 0);
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey is already registered on Battlesnake.")
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn rename_and_revoke_route_round_trip(pool: PgPool) {
    let fx = Fx::new(pool);
    let session_id = create_user_session(fx.db(), 2_851_205, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;
    let mine = seed_passkey(fx.db(), user_id, "cred-rt-a", "Old name").await;
    let other = crate::routes::test_support::create_user(fx.db(), 2_851_215, false).await;
    let theirs = seed_passkey(fx.db(), other, "cred-rt-b", "Theirs").await;
    let rename = |id: Uuid| format!("/settings/security/passkeys/{id}/rename");
    let revoke = |id: Uuid| format!("/settings/security/passkeys/{id}/revoke");

    let response = fx
        .post_form(&rename(mine), session_id, &[("name", " Laptop ")])
        .await;
    assert_back_to_security(&response);
    assert_eq!(passkey_name(fx.db(), mine).await.as_deref(), Some("Laptop"));
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Passkey renamed.")
    );

    let response = fx
        .post_form(&rename(mine), session_id, &[("name", "")])
        .await;
    assert_back_to_security(&response);
    assert_eq!(
        passkey_name(fx.db(), mine).await.as_deref(),
        Some("Passkey")
    );

    let exactly_max = "y".repeat(passkey::MAX_PASSKEY_NAME_LEN);
    fx.post_form(&rename(mine), session_id, &[("name", &exactly_max)])
        .await;
    assert_eq!(passkey_name(fx.db(), mine).await, Some(exactly_max.clone()));

    let too_long = "z".repeat(passkey::MAX_PASSKEY_NAME_LEN + 1);
    let response = fx
        .post_form(&rename(mine), session_id, &[("name", &too_long)])
        .await;
    assert_back_to_security(&response);
    assert_eq!(passkey_name(fx.db(), mine).await, Some(exactly_max));
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Passkey names can be at most 100 characters.")
    );

    // Someone else's passkey: untouched.
    let response = fx
        .post_form(&rename(theirs), session_id, &[("name", "Mine now")])
        .await;
    assert_back_to_security(&response);
    assert_eq!(
        passkey_name(fx.db(), theirs).await.as_deref(),
        Some("Theirs")
    );
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey no longer exists.")
    );
    let response = fx.post_form(&revoke(theirs), session_id, &[]).await;
    assert_back_to_security(&response);
    assert!(passkey_name(fx.db(), theirs).await.is_some());
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("That passkey no longer exists.")
    );

    // Own passkey (the user also has GitHub): removed.
    let response = fx.post_form(&revoke(mine), session_id, &[]).await;
    assert_back_to_security(&response);
    assert!(passkey_name(fx.db(), mine).await.is_none());
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("Passkey removed. You can no longer sign in with it.")
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn revoke_last_method_is_refused_on_the_page(pool: PgPool) {
    let fx = Fx::new(pool);
    let (user_id, session_id) = identityless_user_session(fx.db(), "only-passkey").await;
    let only = seed_passkey(fx.db(), user_id, "cred-only", "Only key").await;

    let response = fx
        .post_form(
            &format!("/settings/security/passkeys/{only}/revoke"),
            session_id,
            &[],
        )
        .await;
    assert_back_to_security(&response);
    assert!(passkey_name(fx.db(), only).await.is_some());
    assert_eq!(
        fx.flash(session_id).await.as_deref(),
        Some("You can't remove your last login method — add another passkey first.")
    );
}

/// DEV-2853: a successful add enqueues the SecurityPasskeyAdded notice
/// atomically with the insert; a user with no verified email gets the
/// action but no notification (nothing to send to).
#[sqlx::test(migrations = "../migrations")]
async fn register_finish_notifies_added_passkey(pool: PgPool) {
    let fx = Fx::new(pool);
    let mut authenticator = authenticator();
    let session_id = create_user_session(fx.db(), 2_851_220, false).await;
    let user_id = user_of_session(fx.db(), session_id).await;
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        user_id,
        "notified@example.com",
    )
    .execute(fx.db())
    .await
    .unwrap();

    fx.register(session_id, &mut authenticator, "Laptop Key")
        .await;

    let row = sqlx::query!(
        "SELECT e.text, e.recipient_override
         FROM notifications n JOIN notification_emails e USING (notification_id)
         WHERE n.user_id = $1 AND n.kind = 'security_passkey_added'",
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(
        row.recipient_override.as_deref(),
        Some("notified@example.com")
    );
    assert!(
        row.text
            .as_deref()
            .is_some_and(|text| text.contains("Laptop Key")),
        "{:?}",
        row.text
    );

    // No verified email: the add still succeeds, no notification row.
    let bare_session = create_native_user_session(fx.db(), "no-notice").await;
    let bare_user = user_of_session(fx.db(), bare_session).await;
    fx.register(bare_session, &mut authenticator, "Bare Key")
        .await;
    let bare_rows: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE user_id = $1 AND kind = 'security_passkey_added'"#,
        bare_user,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(bare_rows, 0);
    assert_eq!(
        passkey_count(fx.db(), bare_user).await,
        1,
        "the add itself succeeded"
    );
}

/// DEV-2853: revoking one of several passkeys enqueues the
/// SecurityPasskeyRemoved notice; a refused last-method revoke changes
/// nothing and notifies nothing.
#[sqlx::test(migrations = "../migrations")]
async fn revoke_notifies_removed_passkey(pool: PgPool) {
    let fx = Fx::new(pool);
    let (user_id, session_id) = identityless_user_session(fx.db(), "revoke-notice").await;
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        user_id,
        "revoke-notify@example.com",
    )
    .execute(fx.db())
    .await
    .unwrap();
    let first = seed_passkey(fx.db(), user_id, "cred-notice-a", "First").await;
    let second = seed_passkey(fx.db(), user_id, "cred-notice-b", "Second").await;

    let response = fx
        .post_form(
            &format!("/settings/security/passkeys/{second}/revoke"),
            session_id,
            &[],
        )
        .await;
    assert_back_to_security(&response);
    let row = sqlx::query!(
        "SELECT e.text, e.recipient_override
         FROM notifications n JOIN notification_emails e USING (notification_id)
         WHERE n.user_id = $1 AND n.kind = 'security_passkey_removed'",
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(
        row.recipient_override.as_deref(),
        Some("revoke-notify@example.com")
    );
    assert!(
        row.text
            .as_deref()
            .is_some_and(|text| text.contains("Second")),
        "{:?}",
        row.text
    );

    // The refused last-method revoke (nothing changed) notifies nothing.
    sqlx::query!("DELETE FROM notifications WHERE user_id = $1", user_id)
        .execute(fx.db())
        .await
        .unwrap();
    let response = fx
        .post_form(
            &format!("/settings/security/passkeys/{first}/revoke"),
            session_id,
            &[],
        )
        .await;
    assert_back_to_security(&response);
    assert!(passkey_name(fx.db(), first).await.is_some());
    let rows: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE user_id = $1 AND kind = 'security_passkey_removed'"#,
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(rows, 0);
}

/// DEV-2853: the removed-passkey notice is best-effort — a failure to
/// record it (here: the jobs table refuses the enqueue) must not turn the
/// revoke into a 500; the row is gone and the success flash renders.
#[sqlx::test(migrations = "../migrations")]
async fn revoke_notice_failure_does_not_block_the_revoke(pool: PgPool) {
    let fx = Fx::new(pool);
    let (user_id, session_id) = identityless_user_session(fx.db(), "revoke-notice-fail").await;
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        user_id,
        "revoke-fail@example.com",
    )
    .execute(fx.db())
    .await
    .unwrap();
    let first = seed_passkey(fx.db(), user_id, "cred-fail-a", "First").await;
    let second = seed_passkey(fx.db(), user_id, "cred-fail-b", "Second").await;
    sqlx::query!("ALTER TABLE jobs ADD CONSTRAINT reject_notification_job CHECK (name <> 'SendNotificationEmailJob')")
        .execute(fx.db())
        .await
        .unwrap();

    let response = fx
        .post_form(
            &format!("/settings/security/passkeys/{second}/revoke"),
            session_id,
            &[],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/settings/security");
    // The revoke itself succeeded.
    assert!(passkey_name(fx.db(), second).await.is_none());
    assert!(passkey_name(fx.db(), first).await.is_some());
    // The notice is absent (and no notification row leaked).
    let rows: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE user_id = $1"#,
        user_id,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(rows, 0);
}

async fn identity_row(pool: &PgPool, user_id: Uuid, github_id: i64) {
    sqlx::query!(
        "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, $3)",
        user_id,
        github_id,
        format!("gh-{github_id}"),
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn unlink_email(pool: &PgPool, user_id: Uuid) {
    sqlx::query!(
        "UPDATE users SET notification_email = $2 WHERE user_id = $1",
        user_id,
        "unlink@example.com"
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn unlink_notice_count(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE user_id = $1 AND kind = 'security_github_unlinked'"#, user_id)
        .fetch_one(pool).await.unwrap()
}

#[sqlx::test(migrations = "../migrations")]
async fn security_page_shows_link_github_when_no_identity(pool: PgPool) {
    let fx = Fx::new(pool);
    let (_, sid) = identityless_user_session(fx.db(), "link-page").await;
    let response = fx.get("/settings/security", sid).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(
        body.contains(r#"action="/settings/security/github/link""#),
        "{body}"
    );
    assert!(body.contains("Link GitHub"), "{body}");
    assert!(!body.contains("Unlink GitHub"), "{body}");
    assert!(body.contains(r#"<form method="post" style="margin-top: 12px;" action="/settings/security/github/link""#), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn security_page_shows_unlink_when_identity_linked(pool: PgPool) {
    let fx = Fx::new(pool);
    let sid = create_user_session(fx.db(), 285421, false).await;
    let response = fx.get("/settings/security", sid).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    assert!(
        body.contains(r#"action="/settings/security/github/unlink""#),
        "{body}"
    );
    assert!(body.contains("Unlink GitHub"), "{body}");
    assert!(
        !body.contains(r#"action="/settings/security/github/link""#),
        "{body}"
    );
    assert!(body.contains("separate account"), "{body}");
}

#[sqlx::test(migrations = "../migrations")]
async fn github_unlink_route_round_trip(pool: PgPool) {
    let fx = Fx::new(pool);
    let (uid, sid) = identityless_user_session(fx.db(), "unlink").await;
    identity_row(fx.db(), uid, 285422).await;
    seed_passkey(fx.db(), uid, "unlink-key", "Key").await;
    unlink_email(fx.db(), uid).await;
    let response = fx
        .post_form("/settings/security/github/unlink", sid, &[])
        .await;
    assert_back_to_security(&response);
    assert!(
        crate::models::github_identity::get_by_user_id(fx.db(), uid)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(passkey_count(fx.db(), uid).await, 1);
    let flash = fx.flash(sid).await.unwrap();
    assert!(flash.contains("GitHub unlinked"), "{flash}");
    assert!(!flash.contains("last login method"), "{flash}");
    let row = sqlx::query!(
        "SELECT e.text, e.recipient_override
         FROM notifications n JOIN notification_emails e USING (notification_id)
         WHERE n.user_id = $1 AND n.kind = 'security_github_unlinked'",
        uid,
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(
        row.recipient_override.as_deref(),
        Some("unlink@example.com")
    );
    assert!(
        row.text
            .as_deref()
            .is_some_and(|text| text.contains("@gh-285422")),
        "{:?}",
        row.text
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn github_unlink_route_refuses_the_last_method(pool: PgPool) {
    let fx = Fx::new(pool);
    let (uid, sid) = identityless_user_session(fx.db(), "unlink-last").await;
    identity_row(fx.db(), uid, 285423).await;
    unlink_email(fx.db(), uid).await;
    let response = fx
        .post_form("/settings/security/github/unlink", sid, &[])
        .await;
    assert_back_to_security(&response);
    assert!(
        crate::models::github_identity::get_by_user_id(fx.db(), uid)
            .await
            .unwrap()
            .is_some()
    );
    let flash = fx.flash(sid).await.unwrap();
    assert!(flash.contains("last login method"), "{flash}");
    assert!(!flash.contains("GitHub unlinked"), "{flash}");
    assert_eq!(unlink_notice_count(fx.db(), uid).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn github_unlink_route_refuses_without_a_verified_email(pool: PgPool) {
    let fx = Fx::new(pool);
    let (uid, sid) = identityless_user_session(fx.db(), "unlink-email").await;
    identity_row(fx.db(), uid, 285424).await;
    seed_passkey(fx.db(), uid, "email-key", "Key").await;
    let response = fx
        .post_form("/settings/security/github/unlink", sid, &[])
        .await;
    assert_back_to_security(&response);
    assert!(
        crate::models::github_identity::get_by_user_id(fx.db(), uid)
            .await
            .unwrap()
            .is_some()
    );
    let flash = fx.flash(sid).await.unwrap();
    assert!(flash.contains("verified email"), "{flash}");
    assert!(!flash.contains("last login method"), "{flash}");
    assert!(!flash.contains("GitHub unlinked"), "{flash}");
    assert_eq!(unlink_notice_count(fx.db(), uid).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn github_unlink_route_not_found_when_not_linked(pool: PgPool) {
    let fx = Fx::new(pool);
    let (uid, sid) = identityless_user_session(fx.db(), "unlink-missing").await;
    seed_passkey(fx.db(), uid, "missing-key", "Key").await;
    unlink_email(fx.db(), uid).await;
    let response = fx
        .post_form("/settings/security/github/unlink", sid, &[])
        .await;
    assert_back_to_security(&response);
    let flash = fx.flash(sid).await.unwrap();
    assert!(flash.contains("isn't linked"), "{flash}");
    assert!(!flash.contains("GitHub unlinked"), "{flash}");
    assert_eq!(passkey_count(fx.db(), uid).await, 1);
    assert_eq!(unlink_notice_count(fx.db(), uid).await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn github_unlink_notice_failure_does_not_block_the_unlink(pool: PgPool) {
    let fx = Fx::new(pool);
    let (uid, sid) = identityless_user_session(fx.db(), "unlink-notice-failure").await;
    identity_row(fx.db(), uid, 285426).await;
    seed_passkey(fx.db(), uid, "failure-key", "Key").await;
    unlink_email(fx.db(), uid).await;
    sqlx::query!("ALTER TABLE jobs ADD CONSTRAINT reject_notification_job CHECK (name <> 'SendNotificationEmailJob')")
        .execute(fx.db()).await.unwrap();
    let response = fx
        .post_form("/settings/security/github/unlink", sid, &[])
        .await;
    assert_back_to_security(&response);
    assert!(
        crate::models::github_identity::get_by_user_id(fx.db(), uid)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(passkey_count(fx.db(), uid).await, 1);
    let flash = fx.flash(sid).await.unwrap();
    assert!(flash.contains("GitHub unlinked"), "{flash}");
    assert!(!flash.contains("last login method"), "{flash}");
    let notices = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM notifications WHERE user_id = $1"#,
        uid
    )
    .fetch_one(fx.db())
    .await
    .unwrap();
    assert_eq!(notices, 0);
}
