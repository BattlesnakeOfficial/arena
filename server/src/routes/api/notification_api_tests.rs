//! The Battlesnake app's endpoints: phones, switches and read marks
//! (DEV-3536). Who may call them is `route_coverage_tests`' job.

use axum::http::StatusCode;
use cja::jobs::Job as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

use crate::{
    apple_push::{ApplePush, test_support::TestKey},
    jobs::SendNotificationPhoneJob,
    models::{
        oauth::OauthClient,
        phone::{
            AppleEnvironment, MAX_PHONES_PER_USER,
            test_support::{
                SignIn, add_phone, configure_app, phone_exists, public_client, push_token, sign_in,
            },
        },
    },
    notifications::{self, EmailRecipient, NewEmail, NewNotification, NotificationKind},
    routes::test_support::{api_app, create_user, send_api},
    state::AppState,
};

struct Player {
    user_id: Uuid,
    app: SignIn,
}

struct Fixture {
    pool: PgPool,
    state: AppState,
    client: OauthClient,
    router: axum::Router,
    me: Player,
    other: Player,
}

impl Fixture {
    async fn new(pool: &PgPool) -> Self {
        let mut state = AppState::test_from_pool(pool.clone());
        let client = configure_app(&mut state).await;
        let mut players = Vec::new();
        for github_id in [3_536_101, 3_536_102] {
            let user_id = create_user(pool, github_id, false).await;
            let app = sign_in(pool, &client, user_id).await;
            players.push(Player { user_id, app });
        }
        let other = players.pop().unwrap();
        let me = players.pop().unwrap();
        Self {
            pool: pool.clone(),
            router: api_app(&state),
            state,
            client,
            me,
            other,
        }
    }

    async fn call(
        &self,
        player: &Player,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, String) {
        send_api(&self.router, method, path, Some(&player.app.secret), body).await
    }

    async fn register(&self, player: &Player, token: &str) -> (StatusCode, String) {
        let body = json!({ "token": token, "environment": "production" });
        self.call(player, "POST", "/api/phones", Some(body)).await
    }

    async fn register_ok(&self, player: &Player, token: &str) -> Uuid {
        let (status, body) = self.register(player, token).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        body["id"].as_str().unwrap().parse().unwrap()
    }

    async fn phones_of(&self, player: &Player) -> Vec<String> {
        sqlx::query_scalar("SELECT push_token FROM phones WHERE user_id = $1 ORDER BY push_token")
            .bind(player.user_id)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    /// Give `player` the phones 1 to `count`.
    async fn fill(&self, player: &Player, count: i64) {
        for n in 1..=u8::try_from(count).unwrap() {
            add_phone(
                &self.pool,
                player.app.grant_id,
                &push_token(n),
                AppleEnvironment::Production,
            )
            .await;
        }
    }

    async fn record_for(&self, player: &Player) -> Uuid {
        let event = NewNotification {
            user_id: player.user_id,
            kind: NotificationKind::SnakeMatchmakingPaused,
            title: "Paused".into(),
            body: "body".into(),
            link: None,
            email: Some(NewEmail {
                subject: Some("Paused".into()),
                text: Some("text".into()),
                html_body: Some("<p>text</p>".into()),
                recipient: EmailRecipient::User,
                claim_imported_account_id: None,
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        };
        notifications::record(&self.pool, event)
            .await
            .unwrap()
            .notification_id
    }
}

/// POST /api/phones with a body that `send_api` can't express.
async fn register_raw(f: &Fixture, bearer: &str, body: &str) -> (StatusCode, String) {
    use tower::ServiceExt as _;

    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/phones")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_owned()))
        .unwrap();
    let response = f.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_phone_is_registered_refreshed_and_moved(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    // Upper case and lower case are the same token.
    let id = f.register_ok(&f.me, &"AB".repeat(32)).await;
    assert_eq!(f.register_ok(&f.me, &"ab".repeat(32)).await, id);
    assert_eq!(f.phones_of(&f.me).await, ["ab".repeat(32)]);

    f.register_ok(&f.other, &"ab".repeat(32)).await;
    assert!(f.phones_of(&f.me).await.is_empty());
    assert_eq!(f.phones_of(&f.other).await, ["ab".repeat(32)]);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn the_eleventh_phone_is_refused(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    f.fill(&f.me, MAX_PHONES_PER_USER - 1).await;
    f.register_ok(&f.me, &push_token(10)).await;
    let ten = f.phones_of(&f.me).await;
    assert_eq!(ten.len(), 10);

    let (status, _) = f.register(&f.me, &push_token(11)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(f.phones_of(&f.me).await, ten);
    // The app refreshes on every start, also with a full account.
    f.register_ok(&f.me, &push_token(3)).await;
    assert_eq!(f.phones_of(&f.me).await, ten);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn two_phones_cannot_both_become_the_tenth(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    f.fill(&f.me, MAX_PHONES_PER_USER - 1).await;
    let (tenth, eleventh) = (push_token(10), push_token(11));
    let (first, second) = tokio::join!(f.register(&f.me, &tenth), f.register(&f.me, &eleventh));
    let mut statuses = [first.0, second.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    assert_eq!(f.phones_of(&f.me).await.len(), 10);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn a_full_account_still_takes_the_phone_from_its_old_owner(pool: PgPool) {
    let mut f = Fixture::new(&pool).await;
    let apple = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&apple)
        .await;
    let key = TestKey::generate("PRODKEY001");
    f.state.phone_push = ApplePush::for_tests(&apple.uri(), "http://unused", Some(&key), None);
    f.fill(&f.me, MAX_PHONES_PER_USER).await;
    f.register_ok(&f.other, &push_token(11)).await;
    let notification_id = f.record_for(&f.other).await;

    let (status, _) = f.register(&f.me, &push_token(11)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(f.phones_of(&f.other).await.is_empty());
    assert_eq!(f.phones_of(&f.me).await.len(), 10);

    SendNotificationPhoneJob { notification_id }
        .run(f.state.clone())
        .await
        .unwrap();
    assert!(apple.received_requests().await.unwrap().is_empty());
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn two_accounts_claiming_one_phone_go_one_after_the_other(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let token = push_token(1);
    for _ in 0..5 {
        let (mine, theirs) = tokio::join!(f.register(&f.me, &token), f.register(&f.other, &token));
        assert_eq!((mine.0, theirs.0), (StatusCode::OK, StatusCode::OK));
        let owners = f.phones_of(&f.me).await.len() + f.phones_of(&f.other).await.len();
        assert_eq!(owners, 1);
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn bad_registrations_are_400_and_quote_nothing(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let token = push_token(1);
    let secret_part = "5ec2e7";
    for body in [
        json!({ "environment": "production" }).to_string(),
        json!({ "token": token }).to_string(),
        json!({ "token": "not hex", "environment": "production" }).to_string(),
        json!({ "token": token, "environment": "staging" }).to_string(),
        json!({ "token": 5, "environment": "production" }).to_string(),
        json!({ "token": [secret_part], "environment": "production" }).to_string(),
        format!("{{\"token\": \"{secret_part}\", "),
        String::new(),
    ] {
        let (status, answer) = register_raw(&f, &f.me.app.secret, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(!answer.contains(secret_part), "{answer}");
    }
    assert!(f.phones_of(&f.me).await.is_empty());

    // Another app learns that it is the wrong app, not that its body is bad.
    let another = public_client(&pool, "Another app").await;
    let wrong = sign_in(&pool, &another, f.me.user_id).await;
    let (status, _) = register_raw(&f, &wrong.secret, "{").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_ne!(another.id, f.client.id);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn only_own_phones_can_be_removed(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let id = f.register_ok(&f.me, &push_token(1)).await;
    let path = format!("/api/phones/{id}");
    let (status, _) = f.call(&f.other, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(phone_exists(&pool, id).await);

    let (status, _) = f.call(&f.me, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!phone_exists(&pool, id).await);
    for path in [path.as_str(), "/api/phones/not-an-id"] {
        let (status, _) = f.call(&f.me, "DELETE", path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn switches_are_listed_and_changed(pool: PgPool) {
    const PATH: &str = "/api/notifications/settings";
    let mut f = Fixture::new(&pool).await;
    let key = TestKey::generate("SANDKEY001");
    f.state.phone_push = ApplePush::for_tests("http://unused", "http://unused", None, Some(&key));
    f.router = api_app(&f.state);

    let (status, body) = f.call(&f.me, "GET", PATH, None).await;
    assert_eq!(status, StatusCode::OK);
    let settings: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        settings["push_enabled"],
        json!({ "production": false, "sandbox": true })
    );
    let kind = |kind: NotificationKind, phone: bool| {
        json!({
            "kind": kind.key(),
            "name": kind.name(),
            "description": kind.description(),
            "channels": [
                { "channel": "in_app", "name": "Website", "enabled": true },
                { "channel": "email", "name": "Email", "enabled": true },
                { "channel": "phone", "name": "Phone", "enabled": phone },
            ],
        })
    };
    let paused = kind(NotificationKind::SnakeMatchmakingPaused, true);
    let earned = kind(NotificationKind::AchievementEarned, false);
    // No email for this one: the channel is missing, not switched off.
    let best_rank = json!({
        "kind": "new_best_rank",
        "name": "New best rank",
        "description": NotificationKind::NewBestRank.description(),
        "channels": [
            { "channel": "in_app", "name": "Website", "enabled": true },
            { "channel": "phone", "name": "Phone", "enabled": true },
        ],
    });
    assert_eq!(
        settings["kinds"],
        json!([
            paused,
            kind(NotificationKind::SnakeMatchmakingResumed, false),
            earned,
            best_rank
        ])
    );

    let change =
        json!({ "kind": "snake_matchmaking_resumed", "channel": "phone", "enabled": true });
    let (status, body) = f.call(&f.me, "PUT", PATH, Some(change)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = kind(NotificationKind::SnakeMatchmakingResumed, true);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), resumed);
    let (_, body) = f.call(&f.me, "GET", PATH, None).await;
    let mine: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(mine["kinds"], json!([paused, resumed, earned, best_rank]));
    let (_, body) = f.call(&f.other, "GET", PATH, None).await;
    let theirs: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(theirs["kinds"], settings["kinds"], "only my switch changed");

    for bad in [
        json!({ "kind": "nope", "channel": "phone", "enabled": true }),
        json!({ "kind": "achievement_earned", "channel": "pigeon", "enabled": true }),
        // Security notices can't be switched, on any channel.
        json!({ "kind": "security_passkey_added", "channel": "email", "enabled": false }),
        json!({ "kind": "security_passkey_added", "channel": "phone", "enabled": true }),
        json!({ "kind": "new_best_rank", "channel": "email", "enabled": true }),
        json!({ "channel": "phone", "enabled": true }),
        json!({ "kind": "achievement_earned", "enabled": true }),
        json!({ "kind": "achievement_earned", "channel": "phone" }),
        json!({ "kind": "achievement_earned", "channel": "phone", "enabled": "yes" }),
    ] {
        let (status, _) = f.call(&f.me, "PUT", PATH, Some(bad.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let stored = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_preferences")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 1);
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn own_notifications_are_marked_read(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let read_at = async |id: Uuid| {
        sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT read_at FROM notifications WHERE notification_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let shown = f.record_for(&f.me).await;
    let hidden = f.record_for(&f.me).await;
    sqlx::query("UPDATE notifications SET in_app_visible = false WHERE notification_id = $1")
        .bind(hidden)
        .execute(&pool)
        .await
        .unwrap();
    let foreign = f.record_for(&f.other).await;

    for id in [shown, hidden] {
        let path = format!("/api/notifications/{id}/read");
        let (status, _) = f.call(&f.me, "POST", &path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let first = read_at(id).await;
        assert!(first.is_some());
        // Tapping twice is fine and keeps the first time.
        let (status, _) = f.call(&f.me, "POST", &path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(read_at(id).await, first);
    }
    for id in [
        foreign.to_string(),
        Uuid::new_v4().to_string(),
        "not-an-id".to_owned(),
    ] {
        let path = format!("/api/notifications/{id}/read");
        let (status, _) = f.call(&f.me, "POST", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
    }
    assert_eq!(read_at(foreign).await, None);
}
