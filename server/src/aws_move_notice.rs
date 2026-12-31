//! Emails owners whose snake we keep off AWS until its pin ends (DEV-3656).
//!
//! Every 5 minutes a sweep looks for ending pins (see
//! [`crate::proxy_backend`]) whose owner hasn't been told. It records one email
//! per owner in the notification outbox and marks the pins, in one
//! transaction, so a repeated or overlapping sweep never sends a second one.
//! The text is rendered again right before sending, because an operator can
//! change or clear a pin in between.

use cja::app_state::AppState as _;
use cja::jobs::Job;
use color_eyre::eyre::Context as _;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    config::AppConfig,
    email::messages::{self, EmailContent},
    models::{battlesnake::EngineRegion, notification_email},
    notifications::{self, NotificationKind, RecordResult},
    proxy_backend::{PinnedSnake, ProxyRouting, load_weights},
    state::AppState,
};

/// Cron job that emails owners about ending pins.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AwsMoveNoticeJob;

#[async_trait::async_trait]
impl Job<AppState> for AwsMoveNoticeJob {
    const NAME: &'static str = "AwsMoveNoticeJob";

    async fn run(&self, app_state: AppState) -> cja::Result<()> {
        run_sweep(&app_state).await
    }
}

/// One sweep over every owner who hasn't been told yet.
pub async fn run_sweep(app_state: &AppState) -> cja::Result<()> {
    let owners = sqlx::query_scalar!(
        "SELECT DISTINCT s.user_id
         FROM battlesnakes s JOIN engine_proxy_pins p ON p.battlesnake_id = s.battlesnake_id
         WHERE p.owner_notice_at IS NULL AND p.ends_at > now()
           AND s.deleted_at IS NULL AND s.retired_at IS NULL"
    )
    .fetch_all(&app_state.db)
    .await
    .wrap_err("Failed to load owners with ending pins")?;
    if owners.is_empty() {
        return Ok(());
    }
    let weights = load_weights(&app_state.db).await?;
    for owner_id in owners {
        match notify_owner(app_state, &weights, owner_id).await {
            Ok(Some(receipt)) => {
                receipt.log_enqueued();
                // The email job was inserted without cja's `enqueue`, which
                // would have woken an idle worker.
                app_state.job_enqueued();
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(user_id = %owner_id, ?error, "Failed to record AWS move notice");
            }
        }
    }
    Ok(())
}

/// Record one email about all of the owner's ending pins that haven't been
/// handled, and mark them. `None` if there is nothing to send.
async fn notify_owner(
    app_state: &AppState,
    weights: &ProxyRouting,
    owner_id: Uuid,
) -> cja::Result<Option<RecordResult>> {
    let mut tx = app_state
        .db
        .begin()
        .await
        .wrap_err("Failed to start AWS move notice")?;
    // An overlapping sweep waits here, then sees the marks and gets no rows.
    let rows = sqlx::query_as!(
        PinnedSnake,
        r#"SELECT s.battlesnake_id, s.name, s.engine_region AS "engine_region: EngineRegion",
                  p.backend, p.ends_at AS "ends_at!", p.owner_on_aws
           FROM battlesnakes s JOIN engine_proxy_pins p ON p.battlesnake_id = s.battlesnake_id
           WHERE s.user_id = $1 AND s.deleted_at IS NULL AND s.retired_at IS NULL AND p.ends_at > now()
             AND p.owner_notice_at IS NULL
           ORDER BY s.name, s.battlesnake_id
           FOR UPDATE OF p"#,
        owner_id
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to lock the owner's pins")?;
    // A pin whose region isn't on AWS yet stays unmarked for a later sweep.
    let snakes = weights.moving(&app_state.config.engine_proxy, rows);
    if snakes.is_empty() {
        return Ok(None);
    }

    // Looked up by owner, not by snake: a snake can be deleted after the query
    // above, and that must not count as "no address" for the others. Delivery
    // leaves the deleted one out.
    let address = notification_email::resolved_recipient(&mut tx, owner_id)
        .await
        .wrap_err("Failed to find the owner's address")?;
    let receipt = match address {
        Some(address) => Some(
            notifications::record_security_notice_in_tx(
                &mut tx,
                owner_id,
                NotificationKind::SnakeAwsMove,
                "Please take a look before it moves to AWS.".to_string(),
                messages::snake_aws_move(&snakes, &app_state.config.base_url),
                &address,
            )
            .await?,
        ),
        None => None,
    };
    let snake_ids: Vec<Uuid> = snakes.iter().map(|snake| snake.battlesnake_id).collect();
    sqlx::query!(
        "UPDATE engine_proxy_pins SET owner_notice_at = now(), owner_notice_id = $2
         WHERE battlesnake_id = ANY($1)",
        &snake_ids,
        receipt.as_ref().map(|receipt| receipt.notification_id)
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to mark pins as handled")?;
    tx.commit()
        .await
        .wrap_err("Failed to commit AWS move notice")?;
    if receipt.is_none() {
        tracing::warn!(
            user_id = %owner_id,
            snakes = snake_ids.len(),
            "Owner has no email address, skipping AWS move notice"
        );
    }
    Ok(receipt)
}

/// The email as it should read now, or `None` if none of its pins is ending
/// anymore. Pins that no longer are lose their mark, because their owner was
/// not told: if one is ending again later, the sweep emails about it.
pub async fn current_content(
    connection: &mut PgConnection,
    config: &AppConfig,
    notification_id: Uuid,
) -> cja::Result<Option<EmailContent>> {
    let rows = sqlx::query_as!(
        PinnedSnake,
        r#"SELECT s.battlesnake_id, s.name, s.engine_region AS "engine_region: EngineRegion",
                  p.backend, p.ends_at AS "ends_at!", p.owner_on_aws
           FROM battlesnakes s JOIN engine_proxy_pins p ON p.battlesnake_id = s.battlesnake_id
           WHERE p.owner_notice_id = $1 AND s.deleted_at IS NULL AND s.retired_at IS NULL AND p.ends_at > now()
           ORDER BY s.name, s.battlesnake_id"#,
        notification_id
    )
    .fetch_all(&mut *connection)
    .await
    .wrap_err("Failed to load the notice's pins")?;
    let snakes = load_weights(&mut *connection)
        .await?
        .moving(&config.engine_proxy, rows);
    let snake_ids: Vec<Uuid> = snakes.iter().map(|snake| snake.battlesnake_id).collect();
    sqlx::query!(
        "UPDATE engine_proxy_pins SET owner_notice_at = NULL, owner_notice_id = NULL
         WHERE owner_notice_id = $1 AND battlesnake_id <> ALL($2)",
        notification_id,
        &snake_ids
    )
    .execute(&mut *connection)
    .await
    .wrap_err("Failed to release pins that are no longer ending")?;
    Ok((!snakes.is_empty()).then(|| messages::snake_aws_move(&snakes, &config.base_url)))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use sqlx::PgPool;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;
    use crate::{
        email::{Mailer, MailgunConfig},
        jobs::SendNotificationEmailJob,
        notifications::NotificationChannel,
        routes::test_support::{create_native_user, set_github_email},
    };

    /// Copied from `docs/engine-proxy.md`.
    const BACK_OUT: &str = "
        BEGIN;
        UPDATE engine_proxy_backends SET weight = CASE WHEN backend LIKE 'cloud-run-%' THEN 100 ELSE 0 END;
        UPDATE engine_proxy_regions SET swapped = false;
        DELETE FROM engine_proxy_pins WHERE backend NOT LIKE 'cloud-run-%';
        UPDATE engine_proxy_pins SET ends_at = NULL, owner_on_aws = false;
        COMMIT;";
    const WEIGHTS_ON_CLOUD_RUN: &str = "UPDATE engine_proxy_backends
        SET weight = CASE WHEN backend LIKE 'cloud-run-%' THEN 100 ELSE 0 END";
    const WEIGHTS_ON_AWS: &str = "UPDATE engine_proxy_backends
        SET weight = CASE WHEN backend LIKE 'cloud-run-%' THEN 0 ELSE 100 END";
    /// Copied from `docs/engine-proxy.md`, for every pin.
    const RESEND: &str =
        "UPDATE engine_proxy_pins SET owner_notice_at = NULL, owner_notice_id = NULL";

    /// Both regions on AWS, and a Mailgun that accepts everything.
    struct Fixture {
        state: AppState,
        db: PgPool,
        mailgun: MockServer,
    }

    impl Fixture {
        async fn new(db: PgPool) -> Self {
            let mailgun = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mailgun)
                .await;
            let mut state = AppState::test_from_pool(db.clone());
            let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
            config.engine_proxy.token = Some("proxy-token".to_string());
            config.engine_proxy.us_east4_url = "https://gcp-proxy.invalid".to_string();
            config.engine_proxy.aws_us_east_1_url = Some("https://aws-proxy.invalid".to_string());
            state.mailer = Mailer::new(
                Some(MailgunConfig {
                    api_key: "test".into(),
                    domain: "mg.example.com".into(),
                    from: "Battlesnake <reply@example.com>".into(),
                    base_url: mailgun.uri(),
                }),
                reqwest::Client::new(),
            );
            let fixture = Self { state, db, mailgun };
            fixture.sql(WEIGHTS_ON_AWS).await;
            fixture
        }

        async fn sql(&self, sql: &'static str) {
            sqlx::raw_sql(sql).execute(&self.db).await.unwrap();
        }

        async fn owner(&self, username: &str, email: Option<&str>) -> Uuid {
            let owner = create_native_user(&self.db, username).await;
            set_github_email(&self.db, owner, email).await;
            owner
        }

        /// A us-east4 snake pinned to Cloud Run until `ends_at`.
        async fn snake(&self, owner: Uuid, name: &str, ends_at: Option<&str>) -> Uuid {
            let snake: Uuid = sqlx::query_scalar(
                "INSERT INTO battlesnakes (user_id, name, url, engine_region)
                 VALUES ($1, $2, 'https://snake.example', 'us-east4') RETURNING battlesnake_id",
            )
            .bind(owner)
            .bind(name)
            .fetch_one(&self.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
                 VALUES ($1, 'cloud-run-us-east4', $2::text::timestamptz)",
            )
            .bind(snake)
            .bind(ends_at)
            .execute(&self.db)
            .await
            .unwrap();
            snake
        }

        async fn set_end(&self, snake: Uuid, ends_at: Option<&str>) {
            sqlx::query(
                "UPDATE engine_proxy_pins SET ends_at = $2::text::timestamptz
                 WHERE battlesnake_id = $1",
            )
            .bind(snake)
            .bind(ends_at)
            .execute(&self.db)
            .await
            .unwrap();
        }

        async fn sweep(&self) {
            run_sweep(&self.state).await.unwrap();
        }

        /// Run the delivery job of every recorded email, finished or not.
        async fn deliver(&self) {
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "SELECT notification_id FROM notification_emails JOIN notifications USING (notification_id)
                 ORDER BY created_at, notification_id",
            )
            .fetch_all(&self.db)
            .await
            .unwrap();
            for notification_id in ids {
                SendNotificationEmailJob { notification_id }
                    .run(self.state.clone())
                    .await
                    .unwrap();
            }
        }

        /// The form of every request Mailgun got.
        async fn sent(&self) -> Vec<HashMap<String, String>> {
            self.mailgun
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|request| {
                    url::form_urlencoded::parse(&request.body)
                        .into_owned()
                        .collect()
                })
                .collect()
        }

        /// The outcome of every recorded email.
        async fn outcomes(&self) -> Vec<Option<String>> {
            sqlx::query_scalar(
                "SELECT outcome FROM notification_emails JOIN notifications USING (notification_id)
                 ORDER BY created_at, notification_id",
            )
            .fetch_all(&self.db)
            .await
            .unwrap()
        }

        /// (handled, has a notification)
        async fn mark(&self, snake: Uuid) -> (bool, bool) {
            sqlx::query_as(
                "SELECT owner_notice_at IS NOT NULL, owner_notice_id IS NOT NULL
                 FROM engine_proxy_pins WHERE battlesnake_id = $1",
            )
            .bind(snake)
            .fetch_one(&self.db)
            .await
            .unwrap()
        }
    }

    const UNMARKED: (bool, bool) = (false, false);
    const MARKED: (bool, bool) = (true, true);
    const JAN_8: Option<&str> = Some("2099-01-08 17:00+00");
    const JAN_9: Option<&str> = Some("2099-01-09 18:30+00");

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn one_owner_gets_one_email_about_all_their_snakes(db: PgPool) {
        use crate::models::phone::{
            AppleEnvironment,
            test_support::{add_phone, public_client, push_token, sign_in},
        };

        let f = Fixture::new(db).await;
        let owner = f.owner("two-snakes", Some("owner@example.com")).await;
        let client = public_client(&f.db, "Battlesnake").await;
        let app = sign_in(&f.db, &client, owner).await;
        add_phone(
            &f.db,
            app.grant_id,
            &push_token(1),
            AppleEnvironment::Production,
        )
        .await;
        let hobbs = f.snake(owner, "hobbs", JAN_8).await;
        let nagini = f.snake(owner, "nagini", JAN_9).await;

        f.sweep().await;
        assert_eq!(f.outcomes().await, vec![None::<String>]);
        for snake in [hobbs, nagini] {
            assert_eq!(f.mark(snake).await, MARKED);
        }
        f.deliver().await;
        assert_eq!(f.outcomes().await, [Some("sent".to_string())]);

        let sent = f.sent().await;
        assert_eq!(sent.len(), 1);
        let form = &sent[0];
        assert_eq!(form["to"], "owner@example.com");
        assert_eq!(
            form["subject"],
            "hobbs and nagini are having trouble with our move to AWS"
        );
        for part in ["text", "html"] {
            for expected in [
                "hobbs: January 8, 2099 at 17:00 UTC".to_string(),
                "nagini: January 9, 2099 at 18:30 UTC".to_string(),
                format!("/battlesnakes/{hobbs}/profile"),
                format!("/battlesnakes/{nagini}/profile"),
            ] {
                assert!(form[part].contains(&expected), "{part} lacks {expected}");
            }
            for secret in [
                "cloud-run-",
                "aws-us-east-1",
                "-proxy.invalid",
                "proxy-token",
            ] {
                assert!(!form[part].contains(secret), "{part} has {secret}");
            }
        }
        assert!(form.keys().all(|name| !name.contains("Unsubscribe")));

        // Nothing on the website or the phone.
        let (visible, phone_jobs): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications WHERE in_app_visible),
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationPhoneJob')",
        )
        .fetch_one(&f.db)
        .await
        .unwrap();
        assert_eq!((visible, phone_jobs), (0, 0));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn each_owner_gets_their_own_email(db: PgPool) {
        let f = Fixture::new(db).await;
        let one = f.owner("owner-one", Some("one@example.com")).await;
        let two = f.owner("owner-two", Some("two@example.com")).await;
        f.snake(one, "hobbs", JAN_8).await;
        let switched = f.snake(two, "nagini", JAN_8).await;
        // Already switched by its owner, but not emailed about yet.
        sqlx::query("UPDATE engine_proxy_pins SET owner_on_aws = true WHERE battlesnake_id = $1")
            .bind(switched)
            .execute(&f.db)
            .await
            .unwrap();

        f.sweep().await;
        f.deliver().await;

        let mut sent: Vec<(String, String)> = f
            .sent()
            .await
            .into_iter()
            .map(|form| (form["to"].clone(), form["subject"].clone()))
            .collect();
        sent.sort();
        assert_eq!(
            sent,
            [("one@example.com", "hobbs"), ("two@example.com", "nagini")].map(|(to, name)| (
                to.to_string(),
                format!("{name} is having trouble with our move to AWS")
            ))
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_pin_is_emailed_about_once(db: PgPool) {
        let f = Fixture::new(db).await;
        let owner = f.owner("once", Some("once@example.com")).await;
        let snake = f.snake(owner, "hobbs", JAN_8).await;

        let (first, second) = tokio::join!(run_sweep(&f.state), run_sweep(&f.state));
        first.unwrap();
        second.unwrap();
        f.deliver().await;
        assert_eq!(f.sent().await.len(), 1);

        f.sweep().await;
        f.set_end(snake, JAN_9).await;
        f.sweep().await;
        f.deliver().await;
        assert_eq!(f.outcomes().await.len(), 1);
        assert_eq!(f.sent().await.len(), 1);

        f.sql(RESEND).await;
        f.sweep().await;
        f.sweep().await;
        f.deliver().await;
        let sent = f.sent().await;
        assert_eq!(sent.len(), 2);
        assert!(sent[1]["text"].contains("January 9, 2099 at 18:30 UTC"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn only_ending_pins_are_emailed_about(db: PgPool) {
        let f = Fixture::new(db).await;
        let owner = f.owner("not-ending", Some("owner@example.com")).await;
        let permanent = f.snake(owner, "permanent", None).await;
        let retired = f.snake(owner, "retired", JAN_8).await;
        sqlx::query("UPDATE battlesnakes SET retired_at = now() WHERE battlesnake_id = $1")
            .bind(retired)
            .execute(&f.db)
            .await
            .unwrap();
        let waiting = f.snake(owner, "waiting", JAN_8).await;
        f.sql(WEIGHTS_ON_CLOUD_RUN).await;

        f.sweep().await;
        assert!(f.outcomes().await.is_empty());
        for snake in [permanent, retired, waiting] {
            assert_eq!(f.mark(snake).await, UNMARKED);
        }

        f.sql(WEIGHTS_ON_AWS).await;
        f.sweep().await;
        f.deliver().await;
        let sent = f.sent().await;
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["subject"],
            "waiting is having trouble with our move to AWS"
        );
        assert_eq!(f.mark(waiting).await, MARKED);
        for snake in [permanent, retired] {
            assert_eq!(f.mark(snake).await, UNMARKED);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn an_owner_without_an_address_is_logged_and_skipped(db: PgPool) {
        let capture = crate::test_capture::Capture::shared();
        let f = Fixture::new(db).await;
        let owner = f.owner("no-address", None).await;
        let snake = f.snake(owner, "hobbs", JAN_8).await;

        f.sweep().await;
        f.sweep().await;

        assert!(f.outcomes().await.is_empty());
        assert_eq!(f.mark(snake).await, (true, false));
        // The second sweep had nothing left to do.
        assert_eq!(capture.log_lines_containing(&owner.to_string()).len(), 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn preferences_do_not_stop_the_notice(db: PgPool) {
        let f = Fixture::new(db).await;
        let owner = f.owner("all-off", Some("owner@example.com")).await;
        for kind in NotificationKind::ALL {
            for channel in NotificationChannel::ALL {
                sqlx::query(
                    "INSERT INTO notification_preferences (user_id, kind, channel, enabled)
                     VALUES ($1, $2, $3, false)",
                )
                .bind(owner)
                .bind(kind.key())
                .bind(channel.key())
                .execute(&f.db)
                .await
                .unwrap();
            }
        }
        f.snake(owner, "hobbs", JAN_8).await;

        f.sweep().await;
        f.deliver().await;

        assert_eq!(f.sent().await.len(), 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_back_out_drops_the_queued_email(db: PgPool) {
        let f = Fixture::new(db).await;
        let owner = f.owner("back-out", Some("owner@example.com")).await;
        let snake = f.snake(owner, "hobbs", JAN_8).await;
        let dropped = Some("no_recipient".to_string());

        for (back_out, outcomes) in [(WEIGHTS_ON_CLOUD_RUN, 1), (BACK_OUT, 2)] {
            f.sweep().await;
            assert_eq!(f.mark(snake).await, MARKED);
            f.sql(back_out).await;
            f.deliver().await;
            assert!(f.sent().await.is_empty(), "{back_out}");
            assert_eq!(f.outcomes().await, vec![dropped.clone(); outcomes]);
            assert_eq!(f.mark(snake).await, UNMARKED);
            f.sql(WEIGHTS_ON_AWS).await;
        }

        // Never told, so a new end time is news.
        f.set_end(snake, JAN_9).await;
        f.sweep().await;
        f.deliver().await;
        assert_eq!(f.sent().await.len(), 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_email_leaves_out_a_pin_that_was_cleared(db: PgPool) {
        let f = Fixture::new(db).await;
        let owner = f.owner("one-cleared", Some("owner@example.com")).await;
        let cleared = f.snake(owner, "hobbs", JAN_8).await;
        let ending = f.snake(owner, "nagini", JAN_8).await;

        f.sweep().await;
        f.set_end(cleared, None).await;
        f.set_end(ending, JAN_9).await;
        f.deliver().await;

        let sent = f.sent().await;
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["subject"],
            "nagini is having trouble with our move to AWS"
        );
        assert!(sent[0]["text"].contains("January 9, 2099 at 18:30 UTC"));
        for part in ["text", "html"] {
            assert!(!sent[0][part].contains("hobbs"), "{part}");
        }
        assert_eq!(f.mark(cleared).await, UNMARKED);
        assert_eq!(f.mark(ending).await, MARKED);
    }

    /// A delete that lands while the sweep waits must not count as "no address".
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleting_one_snake_during_the_sweep_keeps_the_others_notice(db: PgPool) {
        let f = Fixture::new(db).await;
        let owner = f.owner("deletes-one", Some("owner@example.com")).await;
        let deleted = f.snake(owner, "hobbs", JAN_8).await;
        let kept = f.snake(owner, "nagini", JAN_8).await;

        let mut blocker = f.db.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM engine_proxy_pins WHERE battlesnake_id = $1 FOR UPDATE")
            .bind(deleted)
            .execute(&mut *blocker)
            .await
            .unwrap();
        let state = f.state.clone();
        let sweep = tokio::spawn(async move { run_sweep(&state).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND wait_event_type = 'Lock'
                       AND query LIKE '%FOR UPDATE OF p%' AND pid <> pg_backend_pid())",
                )
                .fetch_one(&f.db)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the sweep waits for the pin lock");

        // The delete doesn't touch the pin, so it doesn't wait.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::models::battlesnake::delete_battlesnake(&f.db, deleted, owner),
        )
        .await
        .expect("the delete doesn't wait for the sweep")
        .unwrap();
        blocker.commit().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), sweep)
            .await
            .expect("the sweep finishes")
            .unwrap()
            .unwrap();

        // The next sweep may pick up whatever the first one left.
        f.sweep().await;
        f.deliver().await;
        assert_eq!(f.mark(kept).await, MARKED);
        let sent = f.sent().await;
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["subject"],
            "nagini is having trouble with our move to AWS"
        );
    }

    /// The outbox row and the mark commit together or not at all.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_failed_transaction_leaves_the_notice_to_the_next_sweep(db: PgPool) {
        let f = Fixture::new(db).await;
        let owner = f.owner("rolled-back", Some("owner@example.com")).await;
        let snake = f.snake(owner, "hobbs", JAN_8).await;

        let mut tx = f.db.begin().await.unwrap();
        let receipt = notifications::record_security_notice_in_tx(
            &mut tx,
            owner,
            NotificationKind::SnakeAwsMove,
            "body".to_string(),
            EmailContent::from_text("subject".to_string(), "text".to_string()),
            "owner@example.com",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE engine_proxy_pins SET owner_notice_at = now(), owner_notice_id = $1")
            .bind(receipt.notification_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert!(f.outcomes().await.is_empty());
        assert_eq!(f.mark(snake).await, UNMARKED);

        f.sweep().await;
        f.deliver().await;
        assert_eq!(f.sent().await.len(), 1);
    }
}
