//! The phone job against fake Apple servers (DEV-3536).

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use cja::jobs::Job as _;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};

use super::{AppState, Jobs, SendNotificationPhoneJob};
use crate::{
    apple_push::{ApplePush, TOPIC, test_support::TestKey},
    models::{
        api_token, notification,
        oauth::{self, OauthClient},
        phone::{
            self, AppleEnvironment,
            test_support::{
                SignIn, add_phone, configure_app, phone_exists, public_client, push_token, sign_in,
                wait_for_blocked,
            },
        },
    },
    notifications::{
        self, EmailRecipient, NewEmail, NewNotification, NotificationChannel, NotificationKind,
        PhoneText,
    },
    routes::test_support::{api_app, create_user, send_api},
};

use AppleEnvironment::{Production, Sandbox};

struct Fixture {
    pool: PgPool,
    state: AppState,
    client: OauthClient,
    user_id: Uuid,
    app: SignIn,
    production: MockServer,
    sandbox: MockServer,
    production_key: TestKey,
    sandbox_key: TestKey,
}

impl Fixture {
    /// A player signed in to the app, without a phone yet. Both environments
    /// have a key.
    async fn new(pool: &PgPool) -> Self {
        let mut state = AppState::test_from_pool(pool.clone());
        let client = configure_app(&mut state).await;
        let user_id = create_user(pool, 3_536_001, false).await;
        let app = sign_in(pool, &client, user_id).await;
        let mut fixture = Self {
            pool: pool.clone(),
            state,
            client,
            user_id,
            app,
            production: MockServer::start().await,
            sandbox: MockServer::start().await,
            production_key: TestKey::generate("PRODKEY001"),
            sandbox_key: TestKey::generate("SANDKEY001"),
        };
        fixture.set_keys(true, true);
        fixture
    }

    fn set_keys(&mut self, production: bool, sandbox: bool) {
        self.state.phone_push = ApplePush::for_tests(
            &self.production.uri(),
            &self.sandbox.uri(),
            production.then_some(&self.production_key),
            sandbox.then_some(&self.sandbox_key),
        );
    }

    async fn phone(&self, n: u8, environment: AppleEnvironment) -> Uuid {
        add_phone(&self.pool, self.app.grant_id, &push_token(n), environment).await
    }

    /// Record a "snake is out" message in the lock-screen slot `slot`.
    async fn record(&self, slot: &str) -> cja::Result<Uuid> {
        let mut tx = self.pool.begin().await?;
        let receipt = notifications::record_with_phone_text_in_tx(
            &mut tx,
            paused_event(self.user_id),
            Some(PhoneText {
                title: "Hobbs is out".into(),
                body: "It gets no games.".into(),
                collapse_id: Some(slot.into()),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(receipt.notification_id)
    }

    async fn run(&self, notification_id: Uuid) -> cja::Result<()> {
        SendNotificationPhoneJob { notification_id }
            .run(self.state.clone())
            .await
    }

    /// Run the job and make `change` between the moment it chose its phones
    /// and its last look at each of them. That look reads `oauth_clients`, so
    /// holding the table stops the job exactly there. `change` must not use
    /// that table itself.
    async fn run_with_change(
        &self,
        notification_id: Uuid,
        change: impl Future<Output = cja::Result<()>>,
    ) -> cja::Result<()> {
        let mut gate = self.pool.begin().await?;
        sqlx::query("LOCK TABLE oauth_clients IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *gate)
            .await?;
        let steer = async move {
            wait_for_blocked(&self.pool, "oauth_clients").await?;
            change.await?;
            gate.commit().await?;
            Ok::<_, cja::color_eyre::Report>(())
        };
        let (ran, steered) = tokio::join!(self.run(notification_id), steer);
        steered?;
        ran
    }

    async fn delivery(
        &self,
        notification_id: Uuid,
        phone_id: Uuid,
    ) -> cja::Result<(Option<String>, Option<i32>, Option<String>)> {
        Ok(sqlx::query_as(
            "SELECT outcome, status, reason FROM notification_push_deliveries
             WHERE notification_id = $1 AND phone_id = $2",
        )
        .bind(notification_id)
        .bind(phone_id)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn delivery_outcome(
        &self,
        notification_id: Uuid,
        phone_id: Uuid,
    ) -> cja::Result<Option<String>> {
        Ok(self.delivery(notification_id, phone_id).await?.0)
    }

    async fn outcome(&self, notification_id: Uuid) -> cja::Result<Option<String>> {
        Ok(
            sqlx::query_scalar(
                "SELECT outcome FROM notification_pushes WHERE notification_id = $1",
            )
            .bind(notification_id)
            .fetch_one(&self.pool)
            .await?,
        )
    }

    async fn set_created_at(&self, id: Uuid, created_at: DateTime<Utc>) -> cja::Result<()> {
        sqlx::query("UPDATE notifications SET created_at = $2 WHERE notification_id = $1")
            .bind(id)
            .bind(created_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Run the real job worker until no job is left, without waiting for its
    /// retry delays.
    async fn work_off_jobs(&self, max_retries: i32) -> cja::Result<()> {
        let mut state = self.state.clone();
        let job = &mut Arc::make_mut(&mut state.config).job;
        job.max_retries = max_retries;
        job.poll_interval_ms = 20;
        sqlx::query("DELETE FROM jobs WHERE name <> 'SendNotificationPhoneJob'")
            .execute(&self.pool)
            .await?;
        let shutdown = CancellationToken::new();
        let worker =
            crate::job_worker_future(state, Jobs, shutdown.clone(), Duration::from_secs(10));
        let observe = async {
            let _stop_worker = shutdown.drop_guard();
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let left = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs")
                        .fetch_one(&self.pool)
                        .await?;
                    if left == 0 {
                        return Ok::<_, cja::color_eyre::Report>(());
                    }
                    sqlx::query("UPDATE jobs SET run_at = now() WHERE locked_by IS NULL")
                        .execute(&self.pool)
                        .await?;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await?
        };
        let (worked, observed) = tokio::join!(worker, observe);
        worked?;
        observed
    }
}

fn paused_event(user_id: Uuid) -> NewNotification {
    NewNotification {
        user_id,
        kind: NotificationKind::SnakeMatchmakingPaused,
        title: "Panel title".into(),
        body: "Panel body".into(),
        link: Some("/battlesnakes/one/profile".into()),
        email: Some(NewEmail {
            subject: Some("Paused".into()),
            text: Some("body".into()),
            html_body: Some("<p>body</p>".into()),
            recipient: EmailRecipient::User,
            claim_imported_account_id: None,
            notification_email_request_id: None,
            recovery_user_id: None,
        }),
    }
}

fn answer(status: u16, reason: &str) -> ResponseTemplate {
    let response = ResponseTemplate::new(status);
    if reason.is_empty() {
        response
    } else {
        response.set_body_json(serde_json::json!({ "reason": reason }))
    }
}

/// How `server` answers for `push_token` from now on. An earlier call for the
/// same token wins until its `times` are used up.
async fn mount(server: &MockServer, push_token: &str, response: ResponseTemplate, times: u64) {
    Mock::given(path(format!("/3/device/{push_token}")))
        .respond_with(response)
        .up_to_n_times(times)
        .mount(server)
        .await;
}

async fn always(server: &MockServer, push_token: &str, status: u16, reason: &str) {
    mount(server, push_token, answer(status, reason), u64::MAX).await;
}

async fn once(server: &MockServer, push_token: &str, status: u16, reason: &str) {
    mount(server, push_token, answer(status, reason), 1).await;
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap()
}

/// How often `server` was asked to send to `push_token`.
async fn sends_to(server: &MockServer, push_token: &str) -> usize {
    let wanted = format!("/3/device/{push_token}");
    requests(server)
        .await
        .iter()
        .filter(|request| request.url.path() == wanted)
        .count()
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .get(name)
        .map(|value| value.to_str().unwrap())
}

fn jwt(request: &Request) -> &str {
    header(request, "authorization")
        .and_then(|value| value.strip_prefix("bearer "))
        .unwrap()
}

fn some(value: &str) -> Option<String> {
    Some(value.to_owned())
}

/// The address of a server that refuses connections.
fn refused_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn accepted_message_has_the_exact_request(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    once(&f.production, &push_token(1), 503, "ServiceUnavailable").await;
    always(&f.production, &push_token(1), 200, "").await;
    let id = f.record("snake:one").await?;
    // A round time, and one where "now + 6 h" would be visibly wrong.
    let created_at = DateTime::from_timestamp(Utc::now().timestamp() - 1800, 0).unwrap();
    f.set_created_at(id, created_at).await?;

    assert!(f.run(id).await.is_err(), "503 means try again");
    assert_eq!(f.delivery(id, phone_id).await?, (None, None, None));
    assert_eq!(f.outcome(id).await?, None);
    f.run(id).await?;

    let sent = requests(&f.production).await;
    assert_eq!(sent.len(), 2);
    for request in &sent {
        assert_eq!(
            request.url.path(),
            format!("/3/device/{}", push_token(1)),
            "only the token is in the path"
        );
        assert_eq!(request.method.as_str(), "POST");
        assert_eq!(header(request, "apns-topic"), Some(TOPIC));
        assert_eq!(header(request, "apns-push-type"), Some("alert"));
        assert_eq!(header(request, "apns-priority"), Some("10"));
        assert_eq!(header(request, "apns-collapse-id"), Some("snake:one"));
        // Six hours after the event, on the retry too.
        let expiration = (created_at.timestamp() + 21_600).to_string();
        assert_eq!(
            header(request, "apns-expiration"),
            Some(expiration.as_str())
        );
        let payload: serde_json::Value = serde_json::from_slice(&request.body)?;
        assert_eq!(
            payload,
            serde_json::json!({
                "aps": {
                    "alert": { "title": "Hobbs is out", "body": "It gets no games." },
                    "sound": "default",
                },
                "notification_id": id,
                "kind": "snake_matchmaking_paused",
                "link": "/battlesnakes/one/profile",
            })
        );
    }
    assert_eq!(
        f.delivery(id, phone_id).await?,
        (some("accepted"), Some(200), None)
    );
    assert_eq!(f.outcome(id).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn dead_tokens_remove_the_phone_and_keep_the_receipt(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    for (n, reason) in [(1, "Unregistered"), (2, "ExpiredToken")] {
        let phone_id = f.phone(n, Production).await;
        always(&f.production, &push_token(n), 410, reason).await;
        let id = f.record("snake:one").await?;
        f.run(id).await?;
        assert!(!phone_exists(&pool, phone_id).await, "{reason}");
        assert_eq!(
            f.delivery(id, phone_id).await?,
            (some("dead_token"), Some(410), some(reason))
        );
        assert_eq!(f.outcome(id).await?, some("failed"));
    }
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_phone_that_registers_again_meanwhile_survives_a_410(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    let slow = answer(410, "Unregistered").set_delay(Duration::from_secs(2));
    mount(&f.production, &push_token(1), slow, 1).await;
    let id = f.record("snake:one").await?;
    let register_again = async {
        while requests(&f.production).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        f.phone(1, Production).await
    };
    let (ran, again) = tokio::join!(f.run(id), register_again);
    ran?;
    assert_eq!(again, phone_id);
    assert!(phone_exists(&pool, phone_id).await);
    assert_eq!(
        f.delivery_outcome(id, phone_id).await?,
        some("dead_token"),
        "the answer did arrive"
    );
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn refused_messages_keep_the_phone(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    for (status, reason) in [
        (400, "BadDeviceToken"),
        (403, "InvalidProviderToken"),
        (403, "BadEnvironmentKeyIdInToken"),
        (400, "TopicDisallowed"),
        (400, "DeviceTokenNotForTopic"),
    ] {
        once(&f.production, &push_token(1), status, reason).await;
        let id = f.record("snake:one").await?;
        f.run(id).await?;
        assert_eq!(
            f.delivery(id, phone_id).await?,
            (some("rejected"), Some(i32::from(status)), some(reason))
        );
        assert_eq!(f.outcome(id).await?, some("failed"));
        assert!(phone_exists(&pool, phone_id).await, "{reason}");
    }
    assert_eq!(requests(&f.production).await.len(), 5, "no retries");
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_phone_in_the_wrong_environment_is_fixed_by_registering(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Sandbox).await;
    always(&f.sandbox, &push_token(1), 400, "BadDeviceToken").await;
    always(&f.production, &push_token(1), 200, "").await;
    let first = f.record("snake:one").await?;
    f.run(first).await?;
    assert_eq!(f.delivery_outcome(first, phone_id).await?, some("rejected"));

    assert_eq!(f.phone(1, Production).await, phone_id);
    let second = f.record("snake:one").await?;
    f.run(second).await?;
    assert_eq!(
        f.delivery_outcome(second, phone_id).await?,
        some("accepted")
    );
    assert_eq!(sends_to(&f.sandbox, &push_token(1)).await, 1);
    assert_eq!(sends_to(&f.production, &push_token(1)).await, 1);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn temporary_failures_are_tried_again(pool: PgPool) -> cja::Result<()> {
    let mut f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    once(&f.production, &push_token(1), 429, "TooManyRequests").await;
    once(&f.production, &push_token(1), 503, "ServiceUnavailable").await;
    always(&f.production, &push_token(1), 200, "").await;
    let id = f.record("snake:one").await?;

    let working = f.state.phone_push.clone();
    f.state.phone_push = ApplePush::for_tests(
        &refused_url(),
        "http://unused",
        Some(&f.production_key),
        None,
    );
    let error = f.run(id).await.unwrap_err().to_string();
    assert!(error.contains("connection_failed"), "{error}");
    f.state.phone_push = working;
    for reason in ["TooManyRequests", "ServiceUnavailable"] {
        let error = f.run(id).await.unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
        assert_eq!(f.delivery_outcome(id, phone_id).await?, None);
    }
    f.run(id).await?;
    assert_eq!(f.delivery_outcome(id, phone_id).await?, some("accepted"));
    assert_eq!(f.outcome(id).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn old_messages_are_not_sent(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    let old = f.record("snake:one").await?;
    f.set_created_at(old, Utc::now() - TimeDelta::hours(6))
        .await?;
    f.run(old).await?;
    assert_eq!(f.delivery_outcome(old, phone_id).await?, some("expired"));
    assert_eq!(f.outcome(old).await?, some("expired"));
    assert!(requests(&f.production).await.is_empty());

    let almost = f.record("snake:one").await?;
    f.set_created_at(almost, Utc::now() - TimeDelta::minutes(355))
        .await?;
    f.run(almost).await?;
    assert_eq!(f.outcome(almost).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_message_that_expires_while_the_job_works_is_not_sent(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    let id = f.record("snake:one").await?;
    let deadline = Utc::now() + TimeDelta::seconds(5);
    f.set_created_at(id, deadline - TimeDelta::hours(6)).await?;
    f.run_with_change(id, async {
        assert!(Utc::now() < deadline, "the job started in time");
        let left = (deadline - Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(left + Duration::from_millis(100)).await;
        Ok(())
    })
    .await?;
    assert_eq!(f.delivery_outcome(id, phone_id).await?, some("expired"));
    assert!(requests(&f.production).await.is_empty());
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn the_last_attempt_ends_as_failed_not_as_a_dead_letter(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    always(&f.production, &push_token(1), 503, "ServiceUnavailable").await;
    let id = f.record("snake:one").await?;
    f.work_off_jobs(1).await?;
    assert_eq!(requests(&f.production).await.len(), 2, "one retry");
    assert_eq!(
        f.delivery(id, phone_id).await?,
        (some("failed"), Some(503), some("ServiceUnavailable"))
    );
    assert_eq!(f.outcome(id).await?, some("failed"));

    // With a second phone that accepts, the message counts as sent.
    let second = f.phone(2, Production).await;
    always(&f.production, &push_token(2), 200, "").await;
    let id = f.record("snake:one").await?;
    f.work_off_jobs(1).await?;
    assert_eq!(f.delivery_outcome(id, phone_id).await?, some("failed"));
    assert_eq!(f.delivery_outcome(id, second).await?, some("accepted"));
    assert_eq!(f.outcome(id).await?, some("sent"));
    assert_eq!(sends_to(&f.production, &push_token(2)).await, 1);

    let dead = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM dead_letter_jobs")
        .fetch_one(&pool)
        .await?;
    assert_eq!(dead, 0);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn expired_final_lease_preserves_accepted_push_outcome(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    let id = f.record("snake:final-lease").await?;
    let mut conn = pool.acquire().await?;
    phone::finish_delivery(
        &mut conn,
        id,
        phone_id,
        phone::DeliveryOutcome::Accepted,
        Some(200),
        None,
    )
    .await?;
    drop(conn);
    let claimed = sqlx::query(
        "UPDATE jobs SET locked_by = 'lost-worker', locked_at = now() - interval '1 day',
         error_count = 1 WHERE name = 'SendNotificationPhoneJob'
         AND payload->>'notification_id' = $1",
    )
    .bind(id.to_string())
    .execute(&pool)
    .await?;
    assert_eq!(claimed.rows_affected(), 1);
    f.work_off_jobs(1).await?;
    let outcome = sqlx::query_scalar::<_, Option<String>>(
        "SELECT outcome FROM notification_pushes WHERE notification_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(outcome.as_deref(), Some("sent"));
    assert!(f.production.received_requests().await.unwrap().is_empty());
    assert_eq!(
        f.delivery(id, phone_id).await?,
        (some("accepted"), Some(200), None)
    );
    let dead = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM dead_letter_jobs WHERE name = 'SendNotificationPhoneJob'
         AND payload->>'notification_id' = $1",
    )
    .bind(id.to_string())
    .fetch_one(&pool)
    .await?;
    assert_eq!(dead, 1);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn expired_final_lease_fails_only_pending_phones(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let first = f.phone(1, Production).await;
    let second = f.phone(2, Sandbox).await;
    let mixed = f.record("snake:partial").await?;
    let pending = notifications::record(&pool, paused_event(f.user_id))
        .await?
        .notification_id;
    let mut conn = pool.acquire().await?;
    phone::finish_delivery(
        &mut conn,
        mixed,
        first,
        phone::DeliveryOutcome::Accepted,
        Some(200),
        None,
    )
    .await?;
    drop(conn);
    let claimed = sqlx::query(
        "UPDATE jobs SET locked_by = 'lost-worker', locked_at = now() - interval '1 day',
         error_count = 1 WHERE name = 'SendNotificationPhoneJob'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(claimed.rows_affected(), 2);
    f.work_off_jobs(1).await?;
    assert_eq!(
        f.delivery(mixed, first).await?,
        (some("accepted"), Some(200), None)
    );
    assert_eq!(
        f.delivery(mixed, second).await?,
        (some("failed"), None, None)
    );
    assert_eq!(f.outcome(mixed).await?, some("sent"));
    for phone in [first, second] {
        assert_eq!(f.delivery_outcome(pending, phone).await?, some("failed"));
    }
    assert_eq!(f.outcome(pending).await?, some("failed"));
    assert!(requests(&f.production).await.is_empty());
    assert!(requests(&f.sandbox).await.is_empty());
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn expired_final_lease_leaves_a_live_duplicate_to_send(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone = f.phone(1, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    let id = f.record("snake:duplicate").await?;
    // The expired copy is claimed first. The original still has its full budget.
    let duplicate = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO jobs (job_id, name, payload, context, priority, locked_by, locked_at, error_count)
         SELECT gen_random_uuid(), name, payload, context, priority + 1, 'lost-worker',
                now() - interval '1 day', 1 FROM jobs
         WHERE name = 'SendNotificationPhoneJob' AND payload->>'notification_id' = $1
         RETURNING job_id",
    ).bind(id.to_string()).fetch_one(&pool).await?;
    f.work_off_jobs(1).await?;
    let dead = sqlx::query_scalar::<_, Uuid>(
        "SELECT original_job_id FROM dead_letter_jobs WHERE name = 'SendNotificationPhoneJob'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(dead, duplicate);
    assert_eq!(f.outcome(id).await?, some("sent"));
    assert_eq!(f.delivery_outcome(id, phone).await?, some("accepted"));
    assert_eq!(requests(&f.production).await.len(), 1);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn an_older_message_never_follows_a_newer_one(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone_id = f.phone(1, Production).await;
    once(&f.production, &push_token(1), 503, "ServiceUnavailable").await;
    always(&f.production, &push_token(1), 200, "").await;
    let older = f.record("snake:one").await?;
    let other_snake = f.record("snake:two").await?;
    assert!(f.run(older).await.is_err());

    // The newer one is hidden from the web panel. That changes nothing here.
    let newer = f.record("snake:one").await?;
    sqlx::query("UPDATE notifications SET in_app_visible = false WHERE notification_id = $1")
        .bind(newer)
        .execute(&pool)
        .await?;
    f.run(newer).await?;
    assert_eq!(f.delivery_outcome(newer, phone_id).await?, some("accepted"));

    f.run(older).await?;
    assert_eq!(
        f.delivery_outcome(older, phone_id).await?,
        some("superseded")
    );
    assert_eq!(f.outcome(older).await?, some("superseded"));
    assert_eq!(sends_to(&f.production, &push_token(1)).await, 2);

    f.run(other_snake).await?;
    assert_eq!(f.outcome(other_snake).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_phone_without_the_newer_message_still_gets_the_older(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let first = f.phone(1, Production).await;
    let second = f.phone(2, Production).await;
    let older = f.record("snake:one").await?;
    let newer = f.record("snake:one").await?;
    always(&f.production, &push_token(1), 200, "").await;
    once(&f.production, &push_token(2), 400, "BadDeviceToken").await;
    always(&f.production, &push_token(2), 200, "").await;
    f.run(newer).await?;
    assert_eq!(f.delivery_outcome(newer, second).await?, some("rejected"));

    f.run(older).await?;
    assert_eq!(f.delivery_outcome(older, first).await?, some("superseded"));
    assert_eq!(f.delivery_outcome(older, second).await?, some("accepted"));
    assert_eq!(f.outcome(older).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn messages_of_the_same_moment_are_ordered_by_id(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    f.phone(1, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    let mut ids = [f.record("snake:one").await?, f.record("snake:one").await?];
    ids.sort_unstable();
    let [lower, higher] = ids;
    let moment = Utc::now();
    f.set_created_at(lower, moment).await?;
    f.set_created_at(higher, moment).await?;
    f.run(higher).await?;
    f.run(lower).await?;
    assert_eq!(f.outcome(higher).await?, some("sent"));
    assert_eq!(f.outcome(lower).await?, some("superseded"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn an_interrupted_run_repeats_only_unanswered_phones(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let fast = f.phone(1, Production).await;
    let slow = f.phone(2, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    let delayed = answer(200, "").set_delay(Duration::from_secs(5));
    mount(&f.production, &push_token(2), delayed, 1).await;
    always(&f.production, &push_token(2), 200, "").await;
    let id = f.record("snake:one").await?;

    let interrupted = tokio::time::timeout(Duration::from_secs(2), f.run(id)).await;
    assert!(interrupted.is_err());
    assert_eq!(f.delivery_outcome(id, fast).await?, some("accepted"));
    assert_eq!(f.delivery_outcome(id, slow).await?, None);

    f.run(id).await?;
    assert_eq!(f.delivery_outcome(id, slow).await?, some("accepted"));
    assert_eq!(sends_to(&f.production, &push_token(1)).await, 1);
    assert_eq!(sends_to(&f.production, &push_token(2)).await, 2);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_duplicated_job_sends_once(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    f.phone(1, Production).await;
    let slow = answer(200, "").set_delay(Duration::from_millis(500));
    mount(&f.production, &push_token(1), slow, u64::MAX).await;

    let id = f.record("snake:one").await?;
    f.run(id).await?;
    f.run(id).await?;
    assert_eq!(requests(&f.production).await.len(), 1);

    let id = f.record("snake:one").await?;
    let (first, second) = tokio::join!(f.run(id), f.run(id));
    first?;
    second?;
    assert_eq!(requests(&f.production).await.len(), 2);
    assert_eq!(f.outcome(id).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_retry_skips_phones_that_accepted(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let first = f.phone(1, Production).await;
    let second = f.phone(2, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    once(&f.production, &push_token(2), 503, "ServiceUnavailable").await;
    always(&f.production, &push_token(2), 200, "").await;
    let id = f.record("snake:one").await?;
    assert!(f.run(id).await.is_err());
    assert_eq!(f.delivery_outcome(id, first).await?, some("accepted"));
    assert_eq!(f.outcome(id).await?, None);
    f.run(id).await?;
    assert_eq!(f.delivery_outcome(id, second).await?, some("accepted"));
    assert_eq!(f.outcome(id).await?, some("sent"));
    assert_eq!(sends_to(&f.production, &push_token(1)).await, 1);
    assert_eq!(sends_to(&f.production, &push_token(2)).await, 2);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn each_environment_uses_its_own_key(pool: PgPool) -> cja::Result<()> {
    let mut f = Fixture::new(&pool).await;
    let production = f.phone(1, Production).await;
    let sandbox = f.phone(2, Sandbox).await;
    always(&f.production, &push_token(1), 200, "").await;
    always(&f.sandbox, &push_token(2), 200, "").await;

    let id = f.record("snake:one").await?;
    f.run(id).await?;
    let (to_production, to_sandbox) = (requests(&f.production).await, requests(&f.sandbox).await);
    assert_eq!((to_production.len(), to_sandbox.len()), (1, 1));
    // `verify` checks the signature with that key.
    let (head, _) = f.production_key.verify(jwt(&to_production[0]));
    assert_eq!(head["kid"], "PRODKEY001");
    let (head, _) = f.sandbox_key.verify(jwt(&to_sandbox[0]));
    assert_eq!(head["kid"], "SANDKEY001");

    for (keys, expected, overall) in [
        ((true, false), ["accepted", "transport_disabled"], "sent"),
        ((false, true), ["transport_disabled", "accepted"], "sent"),
        (
            (false, false),
            ["transport_disabled", "transport_disabled"],
            "transport_disabled",
        ),
    ] {
        let before = (
            requests(&f.production).await.len(),
            requests(&f.sandbox).await.len(),
        );
        f.set_keys(keys.0, keys.1);
        let id = f.record("snake:one").await?;
        f.run(id).await?;
        assert_eq!(
            f.delivery_outcome(id, production).await?,
            some(expected[0]),
            "{keys:?}"
        );
        assert_eq!(
            f.delivery_outcome(id, sandbox).await?,
            some(expected[1]),
            "{keys:?}"
        );
        assert_eq!(f.outcome(id).await?, some(overall));
        let after = (
            requests(&f.production).await.len(),
            requests(&f.sandbox).await.len(),
        );
        assert_eq!(
            after,
            (
                before.0 + usize::from(keys.0),
                before.1 + usize::from(keys.1)
            )
        );
    }
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn without_push_everything_else_still_works(pool: PgPool) -> cja::Result<()> {
    let mut f = Fixture::new(&pool).await;
    f.state.phone_push = ApplePush::disabled();
    let phone_id = f.phone(1, Production).await;
    let id = f.record("snake:one").await?;
    f.run(id).await?;
    assert_eq!(f.outcome(id).await?, some("transport_disabled"));
    assert!(phone_exists(&pool, phone_id).await);
    Ok(())
}

/// Phone 1 accepts, phone 2 has to wait, then the player signs in again and
/// phone 1 registers under the new sign-in.
async fn retry_after_new_sign_in(pool: &PgPool, with_newer: bool) -> cja::Result<()> {
    let f = Fixture::new(pool).await;
    let first = f.phone(1, Production).await;
    let second = f.phone(2, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    always(&f.production, &push_token(2), 503, "ServiceUnavailable").await;
    let id = f.record("snake:one").await?;
    assert!(f.run(id).await.is_err());

    let again = sign_in(pool, &f.client, f.user_id).await;
    let replaced = add_phone(pool, again.grant_id, &push_token(1), Production).await;
    let mut expected_sends = 1;
    if with_newer {
        let newer = f.record("snake:one").await?;
        f.run(newer).await?;
        assert_eq!(f.delivery_outcome(newer, replaced).await?, some("accepted"));
        expected_sends = 2;
    }
    f.run(id).await?;
    assert_eq!(
        sends_to(&f.production, &push_token(1)).await,
        expected_sends,
        "the old message isn't repeated to the new registration"
    );
    assert_eq!(sends_to(&f.production, &push_token(2)).await, 1);
    assert_eq!(f.delivery_outcome(id, first).await?, some("accepted"));
    assert_eq!(f.delivery_outcome(id, second).await?, some("no_phone"));
    assert_eq!(f.outcome(id).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_new_sign_in_gets_no_repeat(pool: PgPool) -> cja::Result<()> {
    retry_after_new_sign_in(&pool, false).await
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_new_sign_in_gets_no_repeat_after_a_newer_message(pool: PgPool) -> cja::Result<()> {
    retry_after_new_sign_in(&pool, true).await
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn recipients_are_frozen_at_the_event(pool: PgPool) -> cja::Result<()> {
    let mut f = Fixture::new(&pool).await;
    always(&f.production, &push_token(1), 200, "").await;
    let phone_id = f.phone(1, Production).await;
    // The app refreshes its registration on every start.
    let refreshed = f.record("snake:one").await?;
    assert_eq!(f.phone(1, Production).await, phone_id);
    f.run(refreshed).await?;
    assert_eq!(f.outcome(refreshed).await?, some("sent"));

    let pending = f.record("snake:one").await?;
    f.app = sign_in(&pool, &f.client, f.user_id).await;
    f.phone(1, Production).await;
    f.run(pending).await?;
    assert_eq!(f.outcome(pending).await?, some("no_phone"));
    assert_eq!(requests(&f.production).await.len(), 1);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn changes_after_the_phones_were_chosen_still_count(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    for server in [&f.production, &f.sandbox] {
        always(server, &push_token(1), 200, "").await;
    }
    let other_user = create_user(&pool, 3_536_002, false).await;
    let other = sign_in(&pool, &f.client, other_user).await;
    let token = push_token(1);
    let register = async |grant_id, environment| {
        phone::register(&pool, grant_id, &token, environment)
            .await
            .map(|_| ())
    };

    // Without a change the message is sent, so the gate itself is harmless.
    let phone_id = f.phone(1, Production).await;
    let id = f.record("snake:one").await?;
    f.run_with_change(id, async { Ok(()) }).await?;
    assert_eq!(f.outcome(id).await?, some("sent"));
    assert_eq!(requests(&f.production).await.len(), 1);

    let id = f.record("snake:one").await?;
    f.run_with_change(id, register(other.grant_id, Production))
        .await?;
    assert_eq!(f.outcome(id).await?, some("no_phone"), "moved away");

    f.phone(1, Production).await;
    let id = f.record("snake:one").await?;
    f.run_with_change(id, async {
        register(other.grant_id, Production).await?;
        register(f.app.grant_id, Production).await
    })
    .await?;
    assert_eq!(f.outcome(id).await?, some("no_phone"), "away and back");

    let id = f.record("snake:one").await?;
    f.run_with_change(id, register(f.app.grant_id, Sandbox))
        .await?;
    assert_eq!(f.outcome(id).await?, some("no_phone"), "other environment");

    f.phone(1, Production).await;
    let id = f.record("snake:one").await?;
    f.run_with_change(id, async {
        let mut connection = pool.acquire().await?;
        notification::set_preference(
            &mut connection,
            f.user_id,
            NotificationKind::SnakeMatchmakingPaused,
            NotificationChannel::Phone,
            false,
        )
        .await
    })
    .await?;
    assert_eq!(f.outcome(id).await?, some("opted_out"), "switched off");
    sqlx::query("DELETE FROM notification_preferences")
        .execute(&pool)
        .await?;

    let id = f.record("snake:one").await?;
    f.run_with_change(id, async {
        sqlx::query("UPDATE oauth_grants SET revoked_at = now() WHERE id = $1")
            .bind(f.app.grant_id)
            .execute(&pool)
            .await?;
        Ok(())
    })
    .await?;
    assert_eq!(f.outcome(id).await?, some("no_phone"), "revoked");
    assert_eq!(f.delivery_outcome(id, phone_id).await?, some("no_phone"));

    assert_eq!(requests(&f.production).await.len(), 1);
    assert!(requests(&f.sandbox).await.is_empty());
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn switches_are_read_when_sending(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    f.phone(1, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    let switch = async |channel, enabled| -> cja::Result<()> {
        let mut connection = pool.acquire().await?;
        notification::set_preference(
            &mut connection,
            f.user_id,
            NotificationKind::SnakeMatchmakingPaused,
            channel,
            enabled,
        )
        .await
    };
    let id = f.record("snake:one").await?;
    switch(NotificationChannel::Phone, false).await?;
    f.run(id).await?;
    assert_eq!(f.outcome(id).await?, some("opted_out"));
    let visible = async |id: Uuid| {
        sqlx::query_scalar::<_, bool>(
            "SELECT in_app_visible FROM notifications WHERE notification_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
    };
    assert!(visible(id).await?, "the panel still has it");
    assert!(requests(&f.production).await.is_empty());

    switch(NotificationChannel::Phone, true).await?;
    switch(NotificationChannel::InApp, false).await?;
    let id = f.record("snake:one").await?;
    f.run(id).await?;
    assert!(!visible(id).await?);
    assert_eq!(f.outcome(id).await?, some("sent"));
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn default_off_kinds_honor_their_own_switch_at_dispatch(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let phone = f.phone(1, Production).await;
    let switch = async |kind, enabled| -> cja::Result<()> {
        let mut conn = pool.acquire().await?;
        notification::set_preference(
            &mut conn,
            f.user_id,
            kind,
            NotificationChannel::Phone,
            enabled,
        )
        .await
    };
    switch(NotificationKind::SnakeMatchmakingPaused, false).await?;
    for (kind, link) in [
        (
            NotificationKind::SnakeMatchmakingResumed,
            "/battlesnakes/one/profile",
        ),
        (
            NotificationKind::AchievementEarned,
            "/customizations/achievements",
        ),
    ] {
        always(&f.production, &push_token(1), 200, "").await;
        let record = async || {
            notifications::record(
                &pool,
                NewNotification {
                    kind,
                    link: Some(link.into()),
                    ..paused_event(f.user_id)
                },
            )
            .await
        };
        let off = record().await?.notification_id;
        f.run(off).await?;
        assert_eq!(f.outcome(off).await?, some("opted_out"));
        assert_eq!(f.delivery_outcome(off, phone).await?, some("opted_out"));
        assert!(requests(&f.production).await.is_empty());

        let on = record().await?.notification_id;
        switch(kind, true).await?;
        f.run(on).await?;
        assert_eq!(f.outcome(on).await?, some("sent"));
        assert_eq!(f.delivery_outcome(on, phone).await?, some("accepted"));
        let sent = requests(&f.production).await;
        assert_eq!(sent.len(), 1);
        let payload: serde_json::Value = serde_json::from_slice(&sent[0].body)?;
        assert_eq!(payload["kind"], kind.key());
        assert_eq!(payload["link"], link);
        assert_eq!(payload["notification_id"], on.to_string());
        assert!(requests(&f.sandbox).await.is_empty());
        f.production.reset().await;
    }
    Ok(())
}

/// Signing in on a second device ends the first device's sign-in.
/// Run the best rank check for a player with a phone and a new best rank, then
/// work off the job it queued. Returns the message's id and link.
async fn best_rank_message(f: &Fixture) -> cja::Result<(Uuid, String)> {
    f.phone(1, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    crate::best_rank::test_support::promising(&f.pool, f.user_id).await?;
    super::BestRankJob.run(f.state.clone()).await?;
    f.work_off_jobs(3).await?;
    Ok(
        sqlx::query_as("SELECT notification_id, link FROM notifications WHERE user_id = $1")
            .bind(f.user_id)
            .fetch_one(&f.pool)
            .await?,
    )
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_new_best_rank_is_one_phone_message(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let (id, link) = best_rank_message(&f).await?;
    assert_eq!(f.outcome(id).await?, some("sent"));
    let sent = requests(&f.production).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(header(&sent[0], "apns-collapse-id"), Some("best_rank"));
    let payload: serde_json::Value = serde_json::from_slice(&sent[0].body)?;
    assert_eq!(
        payload,
        serde_json::json!({
            "aps": {
                "alert": {
                    "title": "Hobbs is #2 on Standard",
                    "body": "Its best rank in 7 days. Its best before that was #5.",
                },
                "sound": "default",
            },
            "notification_id": id,
            "kind": "new_best_rank",
            "link": link,
        })
    );
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_new_best_rank_honors_the_phone_switch(pool: PgPool) -> cja::Result<()> {
    let f = Fixture::new(&pool).await;
    let mut conn = pool.acquire().await?;
    notification::set_preference(
        &mut conn,
        f.user_id,
        NotificationKind::NewBestRank,
        NotificationChannel::Phone,
        false,
    )
    .await?;
    drop(conn);
    let (id, _) = best_rank_message(&f).await?;
    assert_eq!(f.outcome(id).await?, some("opted_out"));
    assert!(requests(&f.production).await.is_empty());
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn only_the_device_signed_in_last_gets_messages(pool: PgPool) -> cja::Result<()> {
    let mut f = Fixture::new(&pool).await;
    always(&f.production, &push_token(1), 200, "").await;
    always(&f.production, &push_token(2), 200, "").await;
    let first = f.phone(1, Production).await;
    let first_secret = f.app.secret.clone();
    f.app = sign_in(&pool, &f.client, f.user_id).await;
    let second = f.phone(2, Production).await;

    assert!(!phone_exists(&pool, first).await);
    let router = api_app(&f.state);
    let settings = "/api/notifications/settings";
    for (secret, expected) in [(&first_secret, 401), (&f.app.secret, 200)] {
        let (status, _) = send_api(&router, "GET", settings, Some(secret), None).await;
        assert_eq!(status.as_u16(), expected);
    }
    let id = f.record("snake:one").await?;
    f.run(id).await?;
    assert_eq!(f.delivery_outcome(id, second).await?, some("accepted"));
    assert_eq!(sends_to(&f.production, &push_token(1)).await, 0);
    assert_eq!(sends_to(&f.production, &push_token(2)).await, 1);
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum SignInEnds {
    RevokedInSettings,
    TokenRevoked,
    NewSignIn,
    CodeReplayed,
    GrantRowOnly,
    TokenRowOnly,
    ClientDisabled,
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn nothing_is_sent_after_a_sign_in_ended(pool: PgPool) -> cja::Result<()> {
    let mut f = Fixture::new(&pool).await;
    always(&f.production, &push_token(1), 200, "").await;
    for end in [
        SignInEnds::RevokedInSettings,
        SignInEnds::TokenRevoked,
        SignInEnds::NewSignIn,
        SignInEnds::CodeReplayed,
        SignInEnds::GrantRowOnly,
        SignInEnds::TokenRowOnly,
        SignInEnds::ClientDisabled,
    ] {
        f.app = sign_in(&pool, &f.client, f.user_id).await;
        let phone_id = f.phone(1, Production).await;
        let id = f.record("snake:one").await?;
        let phone_goes = match end {
            SignInEnds::RevokedInSettings => {
                assert!(oauth::revoke_grant(&pool, f.app.grant_id, f.user_id).await?);
                true
            }
            SignInEnds::TokenRevoked => {
                assert!(api_token::revoke_token(&pool, f.app.token_id, f.user_id).await?);
                true
            }
            SignInEnds::NewSignIn => {
                sign_in(&pool, &f.client, f.user_id).await;
                true
            }
            SignInEnds::CodeReplayed => {
                oauth::revoke_token_issued_by_code(&pool, &f.app.code).await?;
                true
            }
            // What the previous revision does while a deploy runs.
            SignInEnds::GrantRowOnly => {
                sqlx::query("UPDATE oauth_grants SET revoked_at = now() WHERE id = $1")
                    .bind(f.app.grant_id)
                    .execute(&pool)
                    .await?;
                true
            }
            SignInEnds::TokenRowOnly => {
                sqlx::query("UPDATE api_tokens SET revoked_at = now() WHERE id = $1")
                    .bind(f.app.token_id)
                    .execute(&pool)
                    .await?;
                false
            }
            SignInEnds::ClientDisabled => {
                assert!(oauth::set_client_disabled(&pool, f.client.id, true).await?);
                false
            }
        };
        assert_eq!(!phone_exists(&pool, phone_id).await, phone_goes, "{end:?}");
        f.run(id).await?;
        assert_eq!(f.outcome(id).await?, some("no_phone"), "{end:?}");
        assert!(requests(&f.production).await.is_empty(), "{end:?}");

        if phone_goes {
            let mut tx = pool.begin().await?;
            let next = notifications::record_in_tx(&mut tx, paused_event(f.user_id)).await?;
            tx.commit().await?;
            assert!(next.phone_job_id.is_none(), "{end:?}");
        }
    }

    // Enabling the client again is enough: the phone is still registered.
    assert!(oauth::set_client_disabled(&pool, f.client.id, false).await?);
    let id = f.record("snake:one").await?;
    f.run(id).await?;
    assert_eq!(f.outcome(id).await?, some("sent"));

    let id = f.record("snake:one").await?;
    sqlx::query("DELETE FROM users WHERE user_id = $1")
        .bind(f.user_id)
        .execute(&pool)
        .await?;
    f.run(id).await?;
    let phones = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM phones")
        .fetch_one(&pool)
        .await?;
    assert_eq!(phones, 0);
    assert_eq!(requests(&f.production).await.len(), 1);
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn only_the_configured_app_gets_messages(pool: PgPool) -> cja::Result<()> {
    let mut f = Fixture::new(&pool).await;
    f.phone(1, Production).await;
    always(&f.production, &push_token(1), 200, "").await;
    let other = public_client(&pool, "Another app").await;
    for client_id in [None, Some(other.public_client_id)] {
        Arc::make_mut(&mut f.state.config).app_oauth_client_id = client_id;
        let id = f.record("snake:one").await?;
        f.run(id).await?;
        assert_eq!(f.outcome(id).await?, some("no_phone"));
    }
    assert!(requests(&f.production).await.is_empty());
    Ok(())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn logs_name_the_phone_and_never_its_token(pool: PgPool) -> cja::Result<()> {
    let capture = crate::test_capture::Capture::shared();
    let mut f = Fixture::new(&pool).await;
    // Unique, because the capture is shared with every other test.
    let tokens: Vec<String> = (0..3)
        .map(|_| Uuid::new_v4().simple().to_string().repeat(2))
        .collect();
    f.state.phone_push = ApplePush::for_tests(
        &f.production.uri(),
        &refused_url(),
        Some(&f.production_key),
        Some(&f.sandbox_key),
    );
    let accepted = add_phone(&pool, f.app.grant_id, &tokens[0], Production).await;
    let rejected = add_phone(&pool, f.app.grant_id, &tokens[1], Production).await;
    let failed = add_phone(&pool, f.app.grant_id, &tokens[2], Sandbox).await;
    always(&f.production, &tokens[0], 200, "").await;
    always(&f.production, &tokens[1], 403, "InvalidProviderToken").await;
    let id = f.record("snake:one").await?;
    let error = format!("{:?}", f.run(id).await.unwrap_err());

    for (phone_id, message, reason) in [
        (accepted, "Apple accepted the phone message", None),
        (
            rejected,
            "Apple rejected the phone message; check the push key and topic",
            Some("InvalidProviderToken"),
        ),
        (
            failed,
            "Apple didn't take the phone message yet",
            Some("connection_failed"),
        ),
    ] {
        let lines = capture.log_lines_containing(&phone_id.to_string());
        let line = lines
            .iter()
            .find(|line| line.get("message").map(String::as_str) == Some(message))
            .unwrap_or_else(|| panic!("no line {message:?} in {lines:?}"));
        assert_eq!(line.get("reason").map(String::as_str), reason);
        assert_eq!(line.get("notification_id"), Some(&id.to_string()));
    }
    let connection_lines = capture.log_lines_containing(&id.to_string());
    assert!(
        connection_lines
            .iter()
            .any(|line| line.get("message").map(String::as_str) == Some("No answer from Apple")),
        "the failed connection itself was logged: {connection_lines:?}"
    );
    let sent = requests(&f.production).await;
    let mut secrets = tokens;
    secrets.push(jwt(&sent[0]).to_owned());
    for secret in &secrets {
        assert!(capture.log_lines_containing(secret).is_empty());
        assert!(!error.contains(secret));
    }
    // No JWT of the sandbox key either: they all start like this.
    assert!(
        !connection_lines
            .iter()
            .flat_map(|line| line.values())
            .any(|value| value.contains("eyJ"))
    );
    Ok(())
}
