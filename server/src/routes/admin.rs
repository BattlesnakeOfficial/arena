use axum::extract::{RawForm, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{Form, Json, extract::Path, http::header, response::Redirect};
use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context as _, eyre};
use maud::{Markup, html};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::apple_push::{Answer, PushMessage};
use crate::components::page::Page;
use crate::components::page_factory::PageFactory;
use crate::customizations::{Head, Tail};
use crate::email::{SendOutcome, messages};
use crate::errors::{ServerError, ServerResult, WithStatus};
use crate::flasher::Flasher;
use crate::models::battlesnake::Visibility;
use crate::models::customization_unlock_code::{self as codes, CreateCode, ValidationError};
use crate::models::moderation_flag::{self, ModerationFlagListing};
use crate::models::phone::{self, AppleEnvironment, Eligibility, Target};
use crate::models::private_leaderboard::{
    self, BOARD_SIZES, CreatePrivateLeaderboard, GAME_TYPES, MATCH_SIZES,
};
use crate::models::{email_log, leaderboard, leaderboard_season, notification_email};
use crate::notifications::{self, NotificationChannel, NotificationKind};
use crate::routes::auth::{AdminApiUser, AdminUser, CurrentUserWithSession};
use crate::routes::oauth::{mint_consent_csrf, verify_consent_csrf};
use crate::state::AppState;

#[derive(Serialize)]
pub struct AdminMetrics {
    pub job_queue: JobQueueMetrics,
    pub jobs_by_name: Vec<JobNameCount>,
    pub game_counts: GameCountMetrics,
    pub games_created: TimeWindowMetrics,
    pub games_finished: TimeWindowMetrics,
    pub avg_game_duration_secs: Option<f64>,
    pub recent_errors: Vec<JobError>,
}

#[derive(Serialize)]
pub struct JobQueueMetrics {
    pub ready: i64,
    pub running: i64,
    pub scheduled: i64,
    pub total: i64,
}

#[derive(Serialize)]
pub struct JobNameCount {
    pub name: String,
    pub count: i64,
}

#[derive(Serialize)]
pub struct GameCountMetrics {
    pub waiting: i64,
    pub running: i64,
    pub finished: i64,
    pub total: i64,
}

#[derive(Serialize)]
pub struct TimeWindowMetrics {
    pub last_hour: i64,
    pub last_24h: i64,
    pub last_7d: i64,
}

#[derive(Serialize)]
pub struct JobError {
    pub name: String,
    pub error_count: i32,
    pub last_error_message: Option<String>,
    pub last_failed_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl AdminMetrics {
    async fn fetch(db: &PgPool) -> cja::Result<Self> {
        let job_queue = sqlx::query!(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE locked_at IS NULL AND run_at <= NOW()) as "ready!: i64",
                COUNT(*) FILTER (WHERE locked_at IS NOT NULL) as "running!: i64",
                COUNT(*) FILTER (WHERE locked_at IS NULL AND run_at > NOW()) as "scheduled!: i64",
                COUNT(*) as "total!: i64"
            FROM jobs
            "#
        )
        .fetch_one(db)
        .await?;

        let job_queue = JobQueueMetrics {
            ready: job_queue.ready,
            running: job_queue.running,
            scheduled: job_queue.scheduled,
            total: job_queue.total,
        };

        let jobs_by_name_rows = sqlx::query!(
            r#"
            SELECT name, COUNT(*) as "count!: i64"
            FROM jobs GROUP BY name ORDER BY COUNT(*) DESC
            "#
        )
        .fetch_all(db)
        .await?;

        let jobs_by_name = jobs_by_name_rows
            .into_iter()
            .map(|r| JobNameCount {
                name: r.name,
                count: r.count,
            })
            .collect();

        let game_counts = sqlx::query!(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE status = 'waiting') as "waiting!: i64",
                COUNT(*) FILTER (WHERE status = 'running') as "running!: i64",
                COUNT(*) FILTER (WHERE status = 'finished') as "finished!: i64",
                COUNT(*) as "total!: i64"
            FROM games
            "#
        )
        .fetch_one(db)
        .await?;

        let game_counts = GameCountMetrics {
            waiting: game_counts.waiting,
            running: game_counts.running,
            finished: game_counts.finished,
            total: game_counts.total,
        };

        let games_created = sqlx::query!(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE created_at > NOW() - INTERVAL '1 hour' AND engine_game_id IS NULL) as "last_hour!: i64",
                COUNT(*) FILTER (WHERE created_at > NOW() - INTERVAL '24 hours' AND engine_game_id IS NULL) as "last_24h!: i64",
                COUNT(*) FILTER (WHERE created_at > NOW() - INTERVAL '7 days' AND engine_game_id IS NULL) as "last_7d!: i64"
            FROM games
            "#
        )
        .fetch_one(db)
        .await?;

        let games_created = TimeWindowMetrics {
            last_hour: games_created.last_hour,
            last_24h: games_created.last_24h,
            last_7d: games_created.last_7d,
        };

        let games_finished = sqlx::query!(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE updated_at > NOW() - INTERVAL '1 hour' AND status = 'finished' AND engine_game_id IS NULL) as "last_hour!: i64",
                COUNT(*) FILTER (WHERE updated_at > NOW() - INTERVAL '24 hours' AND status = 'finished' AND engine_game_id IS NULL) as "last_24h!: i64",
                COUNT(*) FILTER (WHERE updated_at > NOW() - INTERVAL '7 days' AND status = 'finished' AND engine_game_id IS NULL) as "last_7d!: i64"
            FROM games
            "#
        )
        .fetch_one(db)
        .await?;

        let games_finished = TimeWindowMetrics {
            last_hour: games_finished.last_hour,
            last_24h: games_finished.last_24h,
            last_7d: games_finished.last_7d,
        };

        let avg_duration = sqlx::query!(
            r#"
            SELECT AVG(EXTRACT(EPOCH FROM (updated_at - created_at))) as "avg_duration_secs: f64"
            FROM games WHERE status = 'finished' AND updated_at > NOW() - INTERVAL '24 hours'
              AND engine_game_id IS NULL
            "#
        )
        .fetch_one(db)
        .await?;

        let recent_errors_rows = sqlx::query!(
            r#"
            SELECT name, error_count, last_error_message, last_failed_at
            FROM jobs WHERE error_count > 0
            ORDER BY last_failed_at DESC NULLS LAST LIMIT 10
            "#
        )
        .fetch_all(db)
        .await?;

        let recent_errors = recent_errors_rows
            .into_iter()
            .map(|r| JobError {
                name: r.name,
                error_count: r.error_count,
                last_error_message: r.last_error_message,
                last_failed_at: r.last_failed_at,
            })
            .collect();

        Ok(AdminMetrics {
            job_queue,
            jobs_by_name,
            game_counts,
            games_created,
            games_finished,
            avg_game_duration_secs: avg_duration.avg_duration_secs,
            recent_errors,
        })
    }
}

fn format_duration(secs: f64) -> String {
    if secs < 60.0 {
        format!("{:.1}s", secs)
    } else if secs < 3600.0 {
        format!("{:.1}m", secs / 60.0)
    } else {
        format!("{:.1}h", secs / 3600.0)
    }
}

pub async fn dashboard(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let metrics = AdminMetrics::fetch(&state.db).await?;

    Ok(page_factory.create_page(
        "Admin Dashboard".to_string(),
        Box::new(html! {
            div {
                h1 { "Admin Dashboard" }

                div style="display:flex;flex-wrap:wrap;gap:8px;margin-bottom:20px;" {
                    a href="/admin" style="display:inline-flex;align-items:center;min-height:44px;box-sizing:border-box;padding: 8px 16px; background: #0066cc; color: white; text-decoration: none; border-radius: 4px;" { "Refresh" }
                    a href="/admin/codes" style="display:inline-flex;align-items:center;min-height:44px;box-sizing:border-box;padding: 8px 16px; background: #666; color: white; text-decoration: none; border-radius: 4px;" { "Unlock codes" }
                    a href="/admin/leaderboards" style="display:inline-flex;align-items:center;min-height:44px;box-sizing:border-box;padding: 8px 16px; background: #666; color: white; text-decoration: none; border-radius: 4px;" { "Leaderboards" }
                    a href="/admin/moderation" style="display:inline-flex;align-items:center;min-height:44px;box-sizing:border-box;padding: 8px 16px; background: #666; color: white; text-decoration: none; border-radius: 4px;" { "Moderation queue" }
                    a href="/admin/emails" style="display:inline-flex;align-items:center;min-height:44px;padding:8px 16px;background:#666;color:white;text-decoration:none;border-radius:4px;box-sizing:border-box;" { "Emails" }
                    a href="/admin/play-notices" style="display:inline-flex;align-items:center;min-height:44px;padding:8px 16px;background:#666;color:white;text-decoration:none;border-radius:4px;box-sizing:border-box;" { "Play shutdown notices" }
                    a href="/admin/highlights" style="display:inline-flex;align-items:center;min-height:44px;padding:8px 16px;background:#666;color:white;text-decoration:none;border-radius:4px;box-sizing:border-box;" { "Highlights" }
                    a href="/admin/challenges" style="display:inline-flex;align-items:center;min-height:44px;padding:8px 16px;background:#666;color:white;text-decoration:none;border-radius:4px;box-sizing:border-box;" { "Challenges" }
                    a href="/admin/moments" style="display:inline-flex;align-items:center;min-height:44px;padding:8px 16px;background:#666;color:white;text-decoration:none;border-radius:4px;box-sizing:border-box;" { "Moments" }
                    a href="/admin/releases" style="display:inline-flex;align-items:center;min-height:44px;padding:8px 16px;background:#666;color:white;text-decoration:none;border-radius:4px;box-sizing:border-box;" { "Release preview" }
                    a href="/admin/oauth-clients" style="display:inline-flex;align-items:center;min-height:44px;box-sizing:border-box;padding: 8px 16px; background: #666; color: white; text-decoration: none; border-radius: 4px;" { "OAuth clients" }
                    a href="/stats" style="display:inline-flex;align-items:center;min-height:44px;box-sizing:border-box;padding: 8px 16px; background: #666; color: white; text-decoration: none; border-radius: 4px;" { "Stats" }
                }

                h2 { "Job Queue" }
                table style="border-collapse: collapse; width: 100%; max-width: 600px; margin-bottom: 20px;" {
                    tr {
                        th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Status" }
                        th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Count" }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Ready" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.job_queue.ready) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Running" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.job_queue.running) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Scheduled" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.job_queue.scheduled) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline); font-weight: bold;" { "Total" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); font-weight: bold;" { (metrics.job_queue.total) }
                    }
                }

                @if !metrics.jobs_by_name.is_empty() {
                    h3 { "Jobs by Type" }
                    table style="border-collapse: collapse; width: 100%; max-width: 600px; margin-bottom: 20px;" {
                        tr {
                            th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Job Name" }
                            th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Count" }
                        }
                        @for job in &metrics.jobs_by_name {
                            tr {
                                td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (job.name) }
                                td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (job.count) }
                            }
                        }
                    }
                }

                h2 { "Game Stats" }

                h3 { "By Status" }
                table style="border-collapse: collapse; width: 100%; max-width: 600px; margin-bottom: 20px;" {
                    tr {
                        th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Status" }
                        th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Count" }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Waiting" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.game_counts.waiting) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Running" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.game_counts.running) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Finished" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.game_counts.finished) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline); font-weight: bold;" { "Total" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); font-weight: bold;" { (metrics.game_counts.total) }
                    }
                }

                h3 { "Games Created" }
                table style="border-collapse: collapse; width: 100%; max-width: 600px; margin-bottom: 20px;" {
                    tr {
                        th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Window" }
                        th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Count" }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Last Hour" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.games_created.last_hour) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Last 24 Hours" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.games_created.last_24h) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Last 7 Days" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.games_created.last_7d) }
                    }
                }

                h3 { "Games Finished" }
                table style="border-collapse: collapse; width: 100%; max-width: 600px; margin-bottom: 20px;" {
                    tr {
                        th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Window" }
                        th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Count" }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Last Hour" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.games_finished.last_hour) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Last 24 Hours" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.games_finished.last_24h) }
                    }
                    tr {
                        td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { "Last 7 Days" }
                        td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (metrics.games_finished.last_7d) }
                    }
                }

                h3 { "Average Game Duration (last 24h)" }
                p {
                    @if let Some(secs) = metrics.avg_game_duration_secs {
                        (format_duration(secs))
                    } @else {
                        "N/A"
                    }
                }

                @if !metrics.recent_errors.is_empty() {
                    h2 { "Recent Job Errors" }
                    div class="table-scroll" {
                        table style="border-collapse: collapse; width: 100%; margin-bottom: 20px;" {
                            tr {
                                th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Job Name" }
                                th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Error Count" }
                                th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Last Error" }
                                th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Last Failed" }
                            }
                            @for err in &metrics.recent_errors {
                                tr {
                                    td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (err.name) }
                                    td style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline);" { (err.error_count) }
                                    td style="padding: 8px; border-bottom: 1px solid var(--hairline); max-width: 400px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;" {
                                        @if let Some(msg) = &err.last_error_message {
                                            (msg)
                                        } @else {
                                            "-"
                                        }
                                    }
                                    td style="padding: 8px; border-bottom: 1px solid var(--hairline);" {
                                        @if let Some(ts) = err.last_failed_at {
                                            (ts.format("%Y-%m-%d %H:%M:%S"))
                                        } @else {
                                            "-"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                div style="margin-top: 20px;" {
                    a href="/" { "Back to Home" }
                }
            }
        }),
    ))
}

fn email_kind(key: &str) -> ServerResult<NotificationKind, StatusCode> {
    NotificationKind::parse(key)
        .filter(|kind| kind.supports(NotificationChannel::Email))
        .ok_or_else(|| {
            ServerError(
                cja::color_eyre::eyre::eyre!("Unknown email kind"),
                StatusCode::NOT_FOUND,
            )
        })
}

fn sample_message(
    kind: NotificationKind,
    base_url: &str,
    to: &str,
) -> cja::Result<messages::EmailMessage> {
    let content = messages::sample_notification(kind, base_url)
        .ok_or_else(|| cja::color_eyre::eyre::eyre!("Email kind lacks a sample"))?;
    let unsubscribe = kind.toggleable().then(|| {
        format!(
            "{}/notifications/unsubscribe/sample-invalid-token",
            base_url.trim_end_matches('/')
        )
    });
    messages::finish(
        content,
        to.to_owned(),
        kind,
        base_url,
        unsubscribe.as_deref(),
    )
}

fn preview_content(
    kind: NotificationKind,
    message: &messages::EmailMessage,
    destination: Option<&str>,
    outcome: Option<&str>,
) -> Markup {
    let headers: Vec<_> = message
        .form_fields("")
        .into_iter()
        .filter(|(name, _)| name.starts_with("h:"))
        .collect();
    let path = format!("/admin/emails/{}", kind.key());
    html! {
        div style="min-width:0;max-width:100%;font-size:16px;overflow-wrap:anywhere;" {
            nav { a href="/admin/emails" { "← All emails" } }
            h1 { (kind.name()) }
            p { (kind.description()) }
            @if let Some(outcome) = outcome {
                p role="status" { (outcome) }
            }
            h2 { "Send test" }
            @if let Some(address) = destination {
                p { "Your resolved notification address: " (address) }
            } @else {
                p { "No notification address is available for your account. Add one before sending a test." }
            }
            form method="post" action=(format!("{path}/send-test")) {
                button type="submit" disabled[destination.is_none()] style="min-height:44px;padding:10px 18px;font-size:16px;" { "Send test to me" }
            }
            h2 { "Subject" }
            p { (message.subject) }
            h2 { "Sample recipient" }
            p { (message.to) }
            h2 { "Extra headers" }
            div style="max-width:100%;overflow-wrap:anywhere;" {
                @if headers.is_empty() { "None" }
                @for (name, value) in headers { p { (name) ": " (value) } }
            }
            h2 { "HTML" }
            iframe title="Email HTML preview" sandbox="" srcdoc=(message.html) style="display:block;width:100%;max-width:100%;height:600px;border:1px solid var(--hairline);box-sizing:border-box;" {}
            h2 { "Plain text" }
            pre style="white-space:pre-wrap;overflow-wrap:anywhere;max-width:100%;box-sizing:border-box;overflow-x:auto;font-size:16px;" { (message.text) }
        }
    }
}

pub async fn email_catalog(
    State(state): State<AppState>,
    AdminUser(user): AdminUser,
    CurrentUserWithSession { session, .. }: CurrentUserWithSession,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(email_catalog_page(&state, user.user_id, session.session_id, page_factory, None).await?)
}

/// The list of emails with the phone test above it. `results` has one line
/// per phone after a test.
async fn email_catalog_page(
    state: &AppState,
    user_id: Uuid,
    session_id: Uuid,
    page_factory: PageFactory,
    results: Option<&[String]>,
) -> cja::Result<Page> {
    let environments: Vec<AppleEnvironment> = {
        let mut connection = state.db.acquire().await?;
        phone::live_phones(
            &mut connection,
            user_id,
            state.config.app_oauth_client_id.as_deref(),
        )
        .await?
        .iter()
        .map(|phone| phone.environment)
        .collect()
    };
    let csrf = mint_consent_csrf(
        &phone_test_csrf_key(state),
        &phone_test_csrf_message(user_id, session_id),
    );
    Ok(page_factory.create_page("Emails".into(), Box::new(html! {
        (phone_test_section(state, &environments, &csrf, results))
        div style="min-width:0;max-width:100%;font-size:16px;overflow-wrap:anywhere;" {
            h1 { "Emails" }
            p { "Every email Battlesnake sends, with an inert sample preview." }
            @for kind in NotificationKind::ALL.into_iter().filter(|kind| kind.supports(NotificationChannel::Email)) {
                article style="padding:12px 0;border-bottom:1px solid var(--hairline);" {
                    a href=(format!("/admin/emails/{}", kind.key())) style="display:inline-flex;align-items:center;min-height:44px;" { (kind.name()) }
                    p style="margin:0 0 8px;" { (kind.description()) }
                }
            }
        }
    })))
}

fn phone_test_section(
    state: &AppState,
    environments: &[AppleEnvironment],
    csrf: &str,
    results: Option<&[String]>,
) -> Markup {
    let can_send = environments
        .iter()
        .any(|environment| state.phone_push.is_enabled(*environment));
    html! {
        section style="min-width:0;max-width:100%;font-size:16px;overflow-wrap:anywhere;" {
            h2 { "Phone" }
            @for environment in [AppleEnvironment::Production, AppleEnvironment::Sandbox] {
                p {
                    "Apple push key, " (environment.key()) ": "
                    @if state.phone_push.is_enabled(environment) { "loaded" } @else { "missing" }
                }
            }
            p { "Your phones: " (environments.len()) }
            @if let Some(results) = results {
                ul role="status" data-testid="phone-test-results" {
                    @if results.is_empty() { li { "No phone is signed in; no test was sent." } }
                    @for result in results { li { (result) } }
                }
            }
            form action="/admin/phone-notifications/send-test" method="post" {
                input type="hidden" name="csrf" value=(csrf);
                button type="submit" class="btn solid" disabled[!can_send] style="min-height:44px;font-size:16px;" { "Send test to my phones" }
            }
        }
    }
}

/// Domain-separated HMAC key for the phone test's form, so a token minted
/// for another surface never verifies here.
fn phone_test_csrf_key(state: &AppState) -> ring::hmac::Key {
    let root = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, state.cookie_key.master());
    let digest = ring::hmac::sign(&root, b"arena.admin-phone-test.v1");
    ring::hmac::Key::new(ring::hmac::HMAC_SHA256, digest.as_ref())
}

fn phone_test_csrf_message(user_id: Uuid, session_id: Uuid) -> String {
    format!("{user_id}\n{session_id}")
}

/// POST /admin/phone-notifications/send-test: a message to the admin's own
/// phones, with Apple's answer for each. Nothing is recorded.
pub async fn send_test_phone_message(
    State(state): State<AppState>,
    AdminUser(user): AdminUser,
    CurrentUserWithSession { session, .. }: CurrentUserWithSession,
    page_factory: PageFactory,
    RawForm(form): RawForm,
) -> ServerResult<impl IntoResponse, StatusCode> {
    // First of all: a test can remove phones.
    let csrf_ok = url::form_urlencoded::parse(&form)
        .find(|(name, _)| name == "csrf")
        .is_some_and(|(_, token)| {
            verify_consent_csrf(
                &phone_test_csrf_key(&state),
                &phone_test_csrf_message(user.user_id, session.session_id),
                &token,
            )
        });
    if !csrf_ok {
        return Err(eyre!("Missing or invalid CSRF token")).with_status(StatusCode::FORBIDDEN);
    }

    let targets: Vec<Target> = {
        let mut connection = state.db.acquire().await?;
        phone::live_phones(
            &mut connection,
            user.user_id,
            state.config.app_oauth_client_id.as_deref(),
        )
        .await?
        .iter()
        .map(Target::from)
        .collect()
    };
    let snake = sqlx::query!(
        "SELECT battlesnake_id, name FROM battlesnakes
         WHERE user_id = $1 AND deleted_at IS NULL
         ORDER BY created_at DESC, battlesnake_id DESC
         LIMIT 1",
        user.user_id
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to load the newest snake")?;
    let (name, link) = match &snake {
        Some(snake) => (
            snake.name.as_str(),
            format!("/battlesnakes/{}/profile", snake.battlesnake_id),
        ),
        None => ("your snake", "/battlesnakes".to_owned()),
    };
    let title = notifications::phone_title(&format!("Test: {name} is out"));
    let message = PushMessage {
        title: &title,
        body: "This is a test from the admin page.",
        collapse_id: None,
        notification_id: Uuid::new_v4(),
        kind: NotificationKind::SnakeMatchmakingPaused.key(),
        link: Some(&link),
        expires_at: Utc::now() + chrono::TimeDelta::hours(6),
    };
    let results = futures::future::try_join_all(
        targets
            .into_iter()
            .map(|target| test_one_phone(&state, user.user_id, target, &message)),
    )
    .await?;
    let page = email_catalog_page(
        &state,
        user.user_id,
        session.session_id,
        page_factory,
        Some(&results),
    )
    .await?;
    Ok((StatusCode::OK, [(header::CACHE_CONTROL, "no-store")], page))
}

/// Send the test to one phone, if it is still the admin's, and describe what
/// happened. No connection is held while Apple answers.
async fn test_one_phone(
    state: &AppState,
    user_id: Uuid,
    target: Target,
    message: &PushMessage<'_>,
) -> cja::Result<String> {
    let environment = target.environment.key();
    let eligibility = {
        let mut connection = state.db.acquire().await?;
        phone::eligibility(
            &mut connection,
            user_id,
            target,
            state.config.app_oauth_client_id.as_deref(),
            None,
        )
        .await?
    };
    let Eligibility::Send(phone) = eligibility else {
        return Ok(format!(
            "{environment}: not sent, this phone signed out or registered again"
        ));
    };
    let answer = state
        .phone_push
        .send(phone.environment, &phone.push_token, message)
        .await;
    answer.log(message.notification_id, phone.phone_id);
    Ok(match answer {
        Answer::Expired => format!("{environment}: not sent, expired"),
        Answer::TransportDisabled => {
            format!("{environment}: not sent, no Apple push key for this environment")
        }
        Answer::Accepted { status } => format!("{environment}: {status} accepted"),
        Answer::DeadToken { status, reason } => {
            let mut connection = state.db.acquire().await?;
            if phone::remove_dead(&mut connection, &phone).await? {
                format!("{environment}: {status} {reason}, phone removed")
            } else {
                format!("{environment}: {status} {reason}, registration changed or already gone")
            }
        }
        Answer::Rejected { status, reason } => format!("{environment}: {status} {reason}"),
        Answer::Retry { status, reason } => match status {
            Some(status) => format!("{environment}: {status} {reason}"),
            None => format!("{environment}: no answer, {reason}"),
        },
    })
}

pub async fn email_preview(
    State(state): State<AppState>,
    AdminUser(user): AdminUser,
    Path(key): Path<String>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let kind = email_kind(&key)?;
    let mut connection = state.db.acquire().await?;
    let address = notification_email::resolved_recipient(&mut connection, user.user_id).await?;
    let message = sample_message(kind, &state.config.base_url, "sample@example.com")?;
    Ok(page_factory.create_page(
        kind.name().into(),
        Box::new(preview_content(kind, &message, address.as_deref(), None)),
    ))
}

pub async fn send_test_email(
    State(state): State<AppState>,
    AdminUser(user): AdminUser,
    Path(key): Path<String>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let kind = email_kind(&key)?;
    // Scope the connection so it is released before the Mailgun call (which
    // takes up to 10s and acquires its own pool connection for the log
    // transaction inside `send_limited`).
    let address = {
        let mut connection = state.db.acquire().await?;
        notification_email::resolved_recipient(&mut connection, user.user_id).await?
    };
    let mut outcome = "No notification address is available; no test was sent.".to_string();
    if let Some(to) = &address {
        let message = sample_message(kind, &state.config.base_url, to)?;
        outcome = match state
            .mailer
            .send_limited(
                &state.db,
                state.config.email_per_recipient_hourly_limit,
                email_log::ADMIN_TEST_PURPOSE,
                &message,
            )
            .await
        {
            Ok(SendOutcome::Sent) => "Sent".into(),
            Ok(SendOutcome::Disabled) => "Disabled (no Mailgun config)".into(),
            Ok(SendOutcome::RateLimited) => "RateLimited".into(),
            Ok(SendOutcome::Failed) => {
                "Failed (Mailgun rejected the message; see server logs, event_type=email_rejected)"
                    .into()
            }
            Err(err) => {
                tracing::error!(error = %format!("{err:#}"), "Admin test email failed");
                format!("{err:#}")
            }
        };
    }
    let message = sample_message(kind, &state.config.base_url, "sample@example.com")?;
    let page = page_factory.create_page(
        kind.name().into(),
        Box::new(preview_content(
            kind,
            &message,
            address.as_deref(),
            Some(&outcome),
        )),
    );
    Ok((StatusCode::OK, [(header::CACHE_CONTROL, "no-store")], page))
}

/// GET /admin/moderation — unreviewed moderation flags, newest first.
/// Admin-gated via [`AdminUser`] like every other /admin route. This task
/// ships the list only; review actions (dismiss/confirm) are future work.
pub async fn moderation_queue(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let flags = moderation_flag::list_unreviewed(&state.db, 200).await?;

    let fmt = |v: Option<f64>| match v {
        Some(v) => format!("{v:.2}"),
        None => "—".to_string(),
    };
    let cell = |value: String| {
        maud::html! {
            td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (value) }
        }
    };
    let prob_cell = |v: Option<f64>| cell(fmt(v));

    let rows = flags.iter().map(|flag: &ModerationFlagListing| {
        maud::html! {
            tr {
                td style="padding: 8px; border-bottom: 1px solid var(--hairline); white-space: nowrap;" { (flag.created_at.format("%Y-%m-%d %H:%M")) }
                td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (flag.field_kind) }
                // maud escapes the text — the submitted string renders
                // inert even though it's attacker-controlled.
                td style="padding: 8px; border-bottom: 1px solid var(--hairline); max-width: 320px;" { (flag.text) }
                td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (flag.user_login) }
                td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (flag.decision) }
                (prob_cell(flag.action_confidence))
                (prob_cell(flag.action_block_mass))
                (prob_cell(flag.hate_or_slur))
                (prob_cell(flag.sexual_or_graphic))
                (prob_cell(flag.harassment_or_threat))
                (prob_cell(flag.impersonates_staff_or_platform))
                (prob_cell(flag.disguised_evasion))
                td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (flag.action_choice.as_deref().unwrap_or("—")) }
                td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (flag.model.as_deref().unwrap_or("—")) }
                td style="padding: 8px; border-bottom: 1px solid var(--hairline);" { (flag.subject_id.map(|id| id.to_string()).unwrap_or_else(|| "—".to_string())) }
            }
        }
    });

    Ok(page_factory
        .create_page(
            "Moderation Queue".to_string(),
            Box::new(maud::html! {
                div {
                    h1 { "Moderation Queue" }
                    div style="margin-bottom: 20px;" {
                        a href="/admin" style="padding: 8px 16px; background: #666; color: white; text-decoration: none; border-radius: 4px;" { "Back to Admin" }
                    }
                    @if flags.is_empty() {
                        p { "No unreviewed moderation flags." }
                    } @else {
                        div class="table-scroll" {
                            table style="border-collapse: collapse; width: 100%; font-size: 13px;" {
                                tr {
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Created" }
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Field" }
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Text" }
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Owner" }
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Decision" }
                                    th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Conf" }
                                    th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Block mass" }
                                    th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Hate" }
                                    th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Sexual" }
                                    th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Harass" }
                                    th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Impersonate" }
                                    th style="text-align: right; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Evasion" }
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Action" }
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Model" }
                                    th style="text-align: left; padding: 8px; border-bottom: 1px solid var(--hairline); background-color: var(--pill);" { "Subject" }
                                }
                                @for row in rows {
                                    (row)
                                }
                            }
                        }
                    }
                }
            }),
        )
        .into_response())
}

pub async fn stats_json(
    State(state): State<AppState>,
    AdminApiUser(_user): AdminApiUser,
) -> Result<impl IntoResponse, StatusCode> {
    let metrics = AdminMetrics::fetch(&state.db).await.map_err(|e| {
        tracing::error!("Failed to fetch admin metrics: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(metrics))
}

#[derive(Deserialize)]
pub struct CreateCodeForm {
    item: String,
    max_redemptions: String,
    expires_at: Option<String>,
    note: Option<String>,
}

fn code_error(page_factory: PageFactory, message: &str) -> axum::response::Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        page_factory.create_page(
            "Invalid unlock code".to_string(),
            Box::new(html! {
                h1 { "Invalid unlock code" }
                p role="alert" { (message) }
                a href="/admin/codes" { "Back to codes" }
            }),
        ),
    )
        .into_response()
}

pub async fn list_codes(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let listings = codes::list(&state.db).await?;
    Ok(page_factory.create_page("Unlock codes".to_string(), Box::new(html! {
        h1 { "Unlock codes" }
        form class="form-stack admin-code-form" method="post" action="/admin/codes" {
            div class="field" {
                label for="code-item" { "Item" }
                select id="code-item" name="item" required {
                @for head in Head::ALL.iter().filter(|h| !h.def().is_free()) {
                    option value=(format!("head:{}", head.slug())) {
                        (head.def().display_name) " (head, " (head.def().group.title()) ")"
                    }
                }
                @for tail in Tail::ALL.iter().filter(|t| !t.def().is_free()) {
                    option value=(format!("tail:{}", tail.slug())) {
                        (tail.def().display_name) " (tail, " (tail.def().group.title()) ")"
                    }
                }
                }
            }
            div class="field" {
                label for="code-max" { "Maximum redemptions" }
                input id="code-max" type="number" min="1" name="max_redemptions" required;
            }
            div class="field" {
                label for="code-expiry" { "Expiry (RFC3339 with timezone, optional)" }
                input id="code-expiry" type="text" name="expires_at" placeholder="2026-10-31T23:59:00-04:00";
            }
            div class="field" {
                label for="code-note" { "Internal note (optional)" }
                input id="code-note" type="text" name="note";
            }
            button type="submit" class="btn solid" { "Create code" }
        }
        div style="overflow-x:auto" { table {
            thead { tr { th { "Item" } th { "Note" } th { "Used / max" } th { "Expiry" } th { "Created" } th { "Status" } } }
            tbody {
                @for code in &listings {
                    tr {
                        td { (code.customization_type) ": " (code.slug) }
                        td { (code.note.as_deref().unwrap_or("—")) }
                        td { (code.redemptions_used) " / " (code.max_redemptions) }
                        td { (code.expires_at.map_or_else(|| "—".to_string(), |date| date.to_rfc3339())) }
                        td { (code.created_at.to_rfc3339()) }
                        td {
                            @if code.disabled_at.is_some() { "Disabled" }
                            @else {
                                form method="post" action=(format!("/admin/codes/{}/disable", code.code_id)) {
                                    button type="submit" { "Disable" }
                                }
                            }
                        }
                    }
                }
            }
        } }
    })))
}

pub async fn create_code(
    State(state): State<AppState>,
    AdminUser(user): AdminUser,
    page_factory: PageFactory,
    Form(form): Form<CreateCodeForm>,
) -> ServerResult<axum::response::Response, StatusCode> {
    let Some((kind, slug)) = form.item.split_once(':') else {
        return Ok(code_error(page_factory, "Choose a valid item"));
    };
    if slug.contains(':') {
        return Ok(code_error(page_factory, "Choose a valid item"));
    }
    let Ok(max_redemptions) = form.max_redemptions.parse::<i32>() else {
        return Ok(code_error(
            page_factory,
            "Maximum redemptions must be at least 1",
        ));
    };
    let expiry_text = form
        .expires_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let expires_at = match expiry_text.map(DateTime::parse_from_rfc3339).transpose() {
        Ok(value) => value.map(|date| date.with_timezone(&Utc)),
        Err(_) => {
            return Ok(code_error(
                page_factory,
                "Expiry must be RFC3339 with timezone",
            ));
        }
    };
    let input = CreateCode {
        customization_type: kind.to_string(),
        slug: slug.to_string(),
        max_redemptions,
        expires_at,
        note: form.note,
    };
    let code = match codes::create(&state.db, user.user_id, &input).await {
        Ok(code) => code,
        Err(error) => {
            if let Some(validation) = error.downcast_ref::<ValidationError>() {
                return Ok(code_error(page_factory, validation.0));
            }
            return Err(error.into());
        }
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        page_factory.create_page(
            "Unlock code created".to_string(),
            Box::new(html! {
                h1 { "Unlock code created" }
                p { "Copy this code now. It will not appear again." }
                code { (code) }
                a href="/admin/codes" { "Back to codes" }
            }),
        ),
    )
        .into_response())
}

pub async fn disable_code(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    Path(code_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    if !codes::disable(&state.db, code_id).await? {
        return Err("Unlock code not found".to_string()).with_status(StatusCode::NOT_FOUND);
    }
    Ok(Redirect::to("/admin/codes"))
}

/// GET /admin/challenges — recent solo Challenge scoring attempts,
/// newest first, errored ones with their error text and a retry action
/// (DEV-2117). Empty in production until successors ship definitions.
pub async fn list_challenge_attempts(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let attempts = sqlx::query_as::<_, ChallengeAttemptRow>(
        "SELECT challenge_attempt_id, game_id, challenge, tier, user_id, battlesnake_id, \
         passed, cleared_turn, error, evaluated_at FROM challenge_attempts \
         ORDER BY evaluated_at DESC, challenge_attempt_id LIMIT 200",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(page_factory.create_page(
        "Challenge attempts".to_string(),
        Box::new(html! {
            div class="crumb" { a href="/admin" { "Admin" } " / Challenge attempts" }
            div class="page-head" {
                h1 { "Challenge attempts" }
                div class="sub" {
                    "Solo Challenge scoring records, newest first. Errored checks can be \
                     re-scored; clean ones never re-run."
                }
            }
            @if attempts.is_empty() {
                p class="empty" { "No attempts recorded." }
            } @else {
                div style="overflow-x:auto" { table {
                    thead { tr {
                        th { "Challenge" } th { "Tier" } th { "Game" }
                        th { "Result" } th { "Evaluated" } th { "Retry" }
                    } }
                    tbody {
                        @for attempt in &attempts {
                            tr {
                                td { (attempt.challenge) }
                                td { (attempt.tier) }
                                td {
                                    a href=(format!("/games/{}", attempt.game_id)) {
                                        (attempt.game_id)
                                    }
                                }
                                td {
                                    @if let Some(error) = &attempt.error {
                                        "Errored: " (error)
                                    } @else if attempt.passed {
                                        "Passed on turn "
                                        (attempt.cleared_turn.map_or_else(|| "?".to_string(), |turn| turn.to_string()))
                                    } @else {
                                        "Failed"
                                    }
                                }
                                td { (attempt.evaluated_at.to_rfc3339()) }
                                td {
                                    @if attempt.error.is_some() {
                                        form method="post" action=(format!("/admin/challenges/attempts/{}/retry", attempt.challenge_attempt_id)) {
                                            button type="submit" style="min-height:44px" { "Retry" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } }
            }
            a href="/admin" style="display:inline-flex;align-items:center;min-height:44px" { "← Back to Admin" }
        }),
    ))
}

#[derive(sqlx::FromRow)]
struct ChallengeAttemptRow {
    challenge_attempt_id: Uuid,
    game_id: Uuid,
    challenge: String,
    tier: String,
    user_id: Uuid,
    battlesnake_id: Option<Uuid>,
    passed: bool,
    cleared_turn: Option<i32>,
    error: Option<String>,
    evaluated_at: DateTime<Utc>,
}

/// GET /admin/moments — recent Moment scoring attempts, newest first,
/// errored ones with their error text and a retry action (DEV-2122).
/// Empty in production until DEV-2742 ships definitions.
pub async fn list_moment_attempts(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let attempts = sqlx::query_as::<_, MomentAttemptRow>(
        "SELECT moment_attempt_id, game_id, moment, tier, user_id, battlesnake_id, \
         passed, cleared_turn, error, evaluated_at FROM moment_attempts \
         ORDER BY evaluated_at DESC, moment_attempt_id LIMIT 200",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(page_factory.create_page(
        "Moment attempts".to_string(),
        Box::new(html! {
            div class="crumb" { a href="/admin" { "Admin" } " / Moment attempts" }
            div class="page-head" {
                h1 { "Moment attempts" }
                div class="sub" {
                    "Moment scoring records, newest first. Errored checks can be \
                     re-scored; clean ones never re-run."
                }
            }
            @if attempts.is_empty() {
                p class="empty" { "No attempts recorded." }
            } @else {
                div style="overflow-x:auto" { table {
                    thead { tr {
                        th { "Moment" } th { "Tier" } th { "Game" }
                        th { "User" } th { "Result" } th { "Evaluated" } th { "Retry" }
                    } }
                    tbody {
                        @for attempt in &attempts {
                            tr {
                                td { (attempt.moment) }
                                td { (attempt.tier) }
                                td {
                                    a href=(format!("/games/{}", attempt.game_id)) {
                                        (attempt.game_id)
                                    }
                                }
                                td { (attempt.user_id) }
                                td {
                                    @if let Some(error) = &attempt.error {
                                        "Errored: " (error)
                                    } @else if attempt.passed {
                                        "Passed on turn "
                                        (attempt.cleared_turn.map_or_else(|| "?".to_string(), |turn| turn.to_string()))
                                    } @else {
                                        "Failed"
                                    }
                                }
                                td { (attempt.evaluated_at.to_rfc3339()) }
                                td {
                                    @if attempt.error.is_some() {
                                        form method="post" action=(format!("/admin/moments/attempts/{}/retry", attempt.moment_attempt_id)) {
                                            button type="submit" style="min-height:44px" { "Retry" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } }
            }
            a href="/admin" style="display:inline-flex;align-items:center;min-height:44px" { "← Back to Admin" }
        }),
    ))
}

#[derive(sqlx::FromRow)]
struct MomentAttemptRow {
    moment_attempt_id: Uuid,
    game_id: Uuid,
    moment: String,
    tier: String,
    user_id: Uuid,
    battlesnake_id: Option<Uuid>,
    passed: bool,
    cleared_turn: Option<i32>,
    error: Option<String>,
    evaluated_at: DateTime<Utc>,
}

/// POST /admin/moments/attempts/{id}/retry — re-score the game behind
/// one ERRORED moment attempt. Refuses unknown attempts (404),
/// non-errored attempts (400 — only checks that errored are
/// retryable), and attempts whose moment/tier is no longer defined
/// (404). All checks run before any mutation, so refused retries leave
/// the row untouched.
pub async fn retry_moment_attempt(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    Path(attempt_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let attempt = sqlx::query!(
        "SELECT moment, tier, error FROM moment_attempts WHERE moment_attempt_id = $1",
        attempt_id,
    )
    .fetch_optional(&state.db)
    .await?;
    let Some(attempt) = attempt else {
        return Err(ServerError(
            eyre!("Unknown moment attempt"),
            StatusCode::NOT_FOUND,
        ));
    };
    if attempt.error.is_none() {
        return Err(ServerError(
            eyre!("Only errored attempts can be retried"),
            StatusCode::BAD_REQUEST,
        ));
    }
    let registry = crate::customizations::moments::production_registry();
    let defined = registry
        .iter()
        .find(|def| def.slug == attempt.moment)
        .is_some_and(|def| match attempt.tier.as_str() {
            "base" => true,
            "hard" => def.hard.is_some(),
            _ => false,
        });
    if !defined {
        return Err(ServerError(
            eyre!("Moment {} is no longer defined", attempt.moment),
            StatusCode::NOT_FOUND,
        ));
    }
    crate::customizations::moments::retry_moment_attempt(
        &state.db,
        registry,
        crate::customizations::sets::production_registry(),
        attempt_id,
        &state.config.base_url,
        &state.config.highlights_house(),
    )
    .await?;
    Ok(Redirect::to("/admin/moments"))
}

/// POST /admin/challenges/attempts/{id}/retry — delete the recorded
/// ERRORED attempt and re-score its game. Refuses unknown attempts
/// (404), non-errored attempts (400 — only checks that errored are
/// retryable), and attempts whose challenge is no longer defined (404).
/// All checks run before any mutation, so refused retries leave the row
/// untouched.
pub async fn retry_challenge_attempt(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    Path(attempt_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let attempt = sqlx::query!(
        "SELECT challenge, tier, error FROM challenge_attempts WHERE challenge_attempt_id = $1",
        attempt_id,
    )
    .fetch_optional(&state.db)
    .await?;
    let Some(attempt) = attempt else {
        return Err(ServerError(
            eyre!("Unknown challenge attempt"),
            StatusCode::NOT_FOUND,
        ));
    };
    if attempt.error.is_none() {
        return Err(ServerError(
            eyre!("Only errored attempts can be retried"),
            StatusCode::BAD_REQUEST,
        ));
    }
    let registry = crate::customizations::challenges::production_registry();
    let defined = registry
        .iter()
        .find(|def| def.slug == attempt.challenge)
        .is_some_and(|def| match attempt.tier.as_str() {
            "base" => true,
            "hard" => def.hard.is_some(),
            _ => false,
        });
    if !defined {
        return Err(ServerError(
            eyre!("Challenge {} is no longer defined", attempt.challenge),
            StatusCode::NOT_FOUND,
        ));
    }
    crate::customizations::challenges::retry_attempt(
        &state.db,
        registry,
        crate::customizations::sets::production_registry(),
        attempt_id,
        &state.config.base_url,
    )
    .await?;
    Ok(Redirect::to("/admin/challenges"))
}

/// GET /admin/releases — preview scheduled (unreleased or teaser-window)
/// achievements, challenges, and moments with full details (DEV-2119,
/// DEV-2122). The one sanctioned place unreleased names, rules, and
/// rewards are visible.
pub async fn release_preview(
    State(_state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let now = Utc::now();
    let scheduled_achievements: Vec<crate::customizations::achievements::Achievement> =
        crate::customizations::achievements::Achievement::ALL
            .into_iter()
            .filter(|a| a.def().release.is_scheduled())
            .collect();
    // Grouped by state: hidden first, then teaser, then live (the plan's
    // hidden / teaser / live grouping, as a sort within one table).
    let state_rank = |release: &crate::customizations::release::Release| -> u8 {
        if release.live(now) {
            2
        } else if release.teaser(now) {
            1
        } else {
            0
        }
    };
    let mut challenges: Vec<&crate::customizations::challenges::ChallengeDef> =
        crate::customizations::challenges::production_registry()
            .iter()
            .collect();
    challenges.sort_by_key(|def| state_rank(&def.release));
    let mut moments: Vec<&crate::customizations::moments::MomentDef> =
        crate::customizations::moments::production_registry()
            .iter()
            .collect();
    moments.sort_by_key(|def| state_rank(&def.release));
    let mut sets: Vec<&crate::customizations::sets::SetDef> =
        crate::customizations::sets::production_registry()
            .iter()
            .collect();
    sets.sort_by_key(|def| state_rank(&def.release));

    let state_label = |release: &crate::customizations::release::Release| -> &'static str {
        if release.live(now) {
            "live"
        } else if release.teaser(now) {
            "teaser"
        } else {
            "hidden"
        }
    };

    Ok(page_factory.create_page(
        "Release preview".to_string(),
        Box::new(html! {
            div class="crumb" { a href="/admin" { "Admin" } " / Release preview" }
            div class="page-head" {
                h1 { "Release preview" }
                div class="sub" {
                    "Scheduled achievements, challenges, and moments with full details. \
                     This is the only place unreleased names, rules, and rewards \
                     are visible before release. Times are UTC."
                }
            }
            @if scheduled_achievements.is_empty()
                && challenges.is_empty()
                && moments.is_empty()
                && sets.is_empty()
            {
                p class="empty" { "No scheduled releases." }
            }
            @if !scheduled_achievements.is_empty() {
                h2 { "Achievements" }
                div style="overflow-x:auto" { table {
                    thead { tr {
                        th { "Slug" } th { "Name" } th { "Rule" } th { "Rewards" }
                        th { "Teaser" } th { "Release" } th { "State" }
                    } }
                    tbody {
                        @for achievement in &scheduled_achievements {
                            @let def = achievement.def();
                            @let release = &def.release;
                            tr {
                                td { code { (achievement.slug()) } }
                                td { (def.name) }
                                td { (def.description) }
                                td {
                                    code { (Head::KIND) ": " (def.head.slug()) }
                                    " — " (def.head.def().display_name)
                                    @if let Some(tail) = def.tail {
                                        " · " code { (Tail::KIND) ": " (tail.slug()) }
                                        " — " (tail.def().display_name)
                                    }
                                }
                                td { (release.schedule().and_then(|s| s.teaser_at).map_or_else(|| "—".to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (release.schedule().map_or_else(|| "live".to_string(), |s| s.release_at.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (state_label(release)) }
                            }
                        }
                    }
                } }
            }
            @if !challenges.is_empty() {
                h2 { "Challenges" }
                div style="overflow-x:auto" { table {
                    thead { tr {
                        th { "Slug" } th { "Name" } th { "Rule" } th { "Rewards" }
                        th { "Teaser" } th { "Release" } th { "State" }
                    } }
                    tbody {
                        @for def in challenges {
                            tr {
                                td { code { (def.slug) } }
                                td { (def.name) }
                                td { (def.description) }
                                td {
                                    @if let Some(reward) = def.reward {
                                        code { (Head::KIND) ": " (reward.head.slug()) }
                                        " — " (reward.head.def().display_name)
                                        @if let Some(tail) = reward.tail {
                                            " · " code { (Tail::KIND) ": " (tail.slug()) }
                                            " — " (tail.def().display_name)
                                        }
                                    } @else {
                                        "—"
                                    }
                                }
                                td { (def.release.schedule().and_then(|s| s.teaser_at).map_or_else(|| "—".to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (def.release.schedule().map_or_else(|| "live".to_string(), |s| s.release_at.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (state_label(&def.release)) }
                            }
                        }
                    }
                } }
            }
            @if !moments.is_empty() {
                h2 { "Moments" }
                div style="overflow-x:auto" { table {
                    thead { tr {
                        th { "Slug" } th { "Name" } th { "Rule" } th { "Rewards" }
                        th { "Teaser" } th { "Release" } th { "State" }
                    } }
                    tbody {
                        @for def in moments {
                            tr {
                                td { code { (def.slug) } }
                                td { (def.name) }
                                td { (def.description) }
                                td {
                                    @if let Some(reward) = def.reward {
                                        code { (Head::KIND) ": " (reward.head.slug()) }
                                        " — " (reward.head.def().display_name)
                                        @if let Some(tail) = reward.tail {
                                            " · " code { (Tail::KIND) ": " (tail.slug()) }
                                            " — " (tail.def().display_name)
                                        }
                                    } @else {
                                        "—"
                                    }
                                }
                                td { (def.release.schedule().and_then(|s| s.teaser_at).map_or_else(|| "—".to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (def.release.schedule().map_or_else(|| "live".to_string(), |s| s.release_at.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (state_label(&def.release)) }
                            }
                        }
                    }
                } }
            }
            @if !sets.is_empty() {
                h2 { "Sets" }
                div style="overflow-x:auto" { table {
                    thead { tr {
                        th { "Slug" } th { "Name" } th { "Members" } th { "Rewards" }
                        th { "Teaser" } th { "Release" } th { "State" }
                    } }
                    tbody {
                        @for def in sets {
                            tr {
                                td { code { (def.slug) } }
                                td { (def.name) }
                                td {
                                    @for member in def.members {
                                        div {
                                            code {
                                                (match member.family {
                                                    crate::customizations::sets::SetFamily::Challenge => "challenge",
                                                    crate::customizations::sets::SetFamily::Moment => "moment",
                                                })
                                                ": "
                                                (member.slug)
                                            }
                                        }
                                    }
                                }
                                td {
                                    code { (Head::KIND) ": " (def.reward.head.slug()) }
                                    " — " (def.reward.head.def().display_name)
                                    @if let Some(tail) = def.reward.tail {
                                        " · " code { (Tail::KIND) ": " (tail.slug()) }
                                        " — " (tail.def().display_name)
                                    }
                                }
                                td { (def.release.schedule().and_then(|s| s.teaser_at).map_or_else(|| "—".to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (def.release.schedule().map_or_else(|| "live".to_string(), |s| s.release_at.format("%Y-%m-%d %H:%M UTC").to_string())) }
                                td { (state_label(&def.release)) }
                            }
                        }
                    }
                } }
            }
            a href="/admin" style="display:inline-flex;align-items:center;min-height:44px" { "← Back to Admin" }
        }),
    ))
}

#[derive(Deserialize)]
pub struct CreateLeaderboardForm {
    name: String,
    game_type: String,
    board_size: String,
    match_size: i32,
}

/// GET /admin/leaderboards — every leaderboard (public and private) and the
/// form that creates private ones. Private leaderboards are unlisted
/// everywhere else, so this page is where their links and codes live.
pub async fn list_leaderboards(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let listings = private_leaderboard::list_for_admin(&state.db).await?;
    let (private, public): (Vec<_>, Vec<_>) = listings
        .iter()
        .partition(|lb| lb.visibility == Visibility::Private);
    let base_url = state.config.base_url.trim_end_matches('/');
    // The page shows live invite codes, so keep it out of caches.
    let page = page_factory.create_page(
        "Leaderboards".to_string(),
        Box::new(html! {
            div class="crumb" { a href="/admin" { "Admin" } " / Leaderboards" }
            div class="page-head" {
                h1 { "Leaderboards" }
                div class="sub" {
                    "Private leaderboards are unlisted: anyone with the link can view one, "
                    "and joining takes its invite code. Otherwise they run like any other ladder."
                }
            }

            div class="section" {
                h2 { "New private leaderboard" }
                form class="form-stack admin-lb-form" method="post" action="/admin/leaderboards" {
                    div class="field" {
                        label for="lb-name" { "Name" }
                        input id="lb-name" type="text" name="name" required maxlength="100";
                    }
                    div class="field" {
                        label for="lb-game-type" { "Game type" }
                        select id="lb-game-type" name="game_type" {
                            @for game_type in GAME_TYPES {
                                option value=(game_type) { (game_type) }
                            }
                        }
                    }
                    div class="field" {
                        label for="lb-board-size" { "Board size" }
                        select id="lb-board-size" name="board_size" {
                            @for size in BOARD_SIZES {
                                option value=(size) selected[*size == "11x11"] { (size) }
                            }
                        }
                    }
                    div class="field" {
                        label for="lb-match-size" { "Snakes per game" }
                        select id="lb-match-size" name="match_size" {
                            @for size in MATCH_SIZES {
                                option value=(size) selected[size == *MATCH_SIZES.end()] { (size) }
                            }
                        }
                    }
                    button type="submit" class="btn solid" { "Create private leaderboard" }
                }
            }

            // Cards, not table rows: the link and code are what an admin
            // copies, so they must fit a phone without sideways scrolling.
            div class="section" {
                h2 { "Private leaderboards" }
                @if private.is_empty() {
                    p class="empty" { "None yet." }
                }
                @for lb in &private {
                    @let path = format!("/leaderboards/{}", lb.leaderboard_id);
                    article class="admin-lb" aria-label=(lb.name) {
                        h3 {
                            a id={"lb-name-"(lb.leaderboard_id)} href=(path) { (lb.name) }
                            " "
                            @if lb.disabled_at.is_some() {
                                span class="badge" { "Inactive" }
                            } @else {
                                span class="badge ok" { "Active" }
                            }
                        }
                        dl class="meta-list" {
                            div { dt { "Link" } dd { (base_url) (path) } }
                            div { dt { "Invite code" } dd { code { (lb.invite_code.as_deref().unwrap_or_default()) } } }
                            div { dt { "Mode" } dd { (lb.game_type) " · " (lb.board_size) " · " (lb.match_size) " snakes" } }
                            div { dt { "Active snakes" } dd { (lb.active_entries) } }
                        }
                        // aria-describedby, not aria-label: an accessible name containing
                        // the league name would collide with the league link's name.
                        a class="btn" href=(format!("/admin/leaderboards/{}", lb.leaderboard_id)) aria-describedby={"lb-name-"(lb.leaderboard_id)} { "Seasons" }
                        form method="post" action=(format!("/admin/leaderboards/{}/invite-code", lb.leaderboard_id)) {
                            button type="submit" class="btn" aria-label={"Regenerate invite code for " (lb.name)} {
                                "Regenerate invite code"
                            }
                        }
                    }
                }
            }

            div class="section" {
                h2 { "Public leaderboards" }
                div class="table-scroll" {
                    table class="data" {
                        thead {
                            tr {
                                th { "Leaderboard" }
                                th { "Mode" }
                                th class="r" { "Active snakes" }
                                th class="r" { "Status" }
                                th class="r" { "Seasons" }
                            }
                        }
                        tbody {
                            @for lb in &public {
                                tr {
                                    td { a id={"lb-name-"(lb.leaderboard_id)} href={"/leaderboards/"(lb.leaderboard_id)} { (lb.name) } }
                                    td { (lb.game_type) " · " (lb.board_size) " · " (lb.match_size) }
                                    td class="r num" { (lb.active_entries) }
                                    td class="r" {
                                        @if lb.disabled_at.is_some() {
                                            span class="badge" { "Inactive" }
                                        } @else {
                                            span class="badge ok" { "Active" }
                                        }
                                    }
                                    td class="r" {
                                        a href={"/admin/leaderboards/"(lb.leaderboard_id)} aria-describedby={"lb-name-"(lb.leaderboard_id)} { "Seasons" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }),
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], page))
}

/// POST /admin/leaderboards — create a private leaderboard.
pub async fn create_private_leaderboard(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    flasher: Flasher,
    Form(form): Form<CreateLeaderboardForm>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let input = CreatePrivateLeaderboard {
        name: form.name,
        game_type: form.game_type,
        board_size: form.board_size,
        match_size: form.match_size,
    };
    match private_leaderboard::create(&state.db, &input).await {
        Ok(_) => {
            flasher
                .success(format!(
                    "Created {}. Share its link and invite code from the list below.",
                    input.name.trim()
                ))
                .await
                .wrap_err("Failed to flash")?;
        }
        Err(error) => {
            let Some(validation) = error.downcast_ref::<ValidationError>() else {
                return Err(error.into());
            };
            flasher
                .error(validation.0)
                .await
                .wrap_err("Failed to flash")?;
        }
    }
    Ok(Redirect::to("/admin/leaderboards"))
}

/// POST /admin/leaderboards/:id/invite-code — rotate a private leaderboard's
/// invite code. Existing members keep their place; the old code stops
/// admitting new ones.
pub async fn regenerate_invite_code(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    flasher: Flasher,
    Path(leaderboard_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    if !private_leaderboard::regenerate_invite_code(&state.db, leaderboard_id).await? {
        return Err("Private leaderboard not found".to_string()).with_status(StatusCode::NOT_FOUND);
    }
    flasher
        .success("New invite code generated. The old code no longer lets anyone join.")
        .await
        .wrap_err("Failed to flash")?;
    Ok(Redirect::to("/admin/leaderboards"))
}

// ---------------------------------------------------------------------------
// Leaderboard seasons
// ---------------------------------------------------------------------------

/// The season form's timezone when none is given.
pub const DEFAULT_SEASON_TIMEZONE: &str = "America/New_York";

#[derive(Debug, Deserialize)]
pub struct AdminLeaderboardQuery {
    /// IANA timezone the page shows and prefills times in.
    #[serde(default)]
    pub timezone: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateSeasonForm {
    pub name: String,
    pub starts_at: String,
    #[serde(default)]
    pub ends_at: Option<String>,
    pub timezone: String,
}

#[derive(Debug, Deserialize)]
pub struct EditSeasonForm {
    pub name: String,
    /// Only an upcoming season's form submits it.
    #[serde(default)]
    pub starts_at: Option<String>,
    /// Only upcoming and active seasons' forms submit it; empty = open-ended.
    #[serde(default)]
    pub ends_at: Option<String>,
    /// The stored instants the form was prefilled from (ISO UTC), so an
    /// unchanged time in a repeated DST hour passes through.
    #[serde(default)]
    pub starts_at_current: Option<String>,
    #[serde(default)]
    pub ends_at_current: Option<String>,
    pub timezone: String,
}

fn parse_hidden_instant(value: Option<&str>) -> Option<DateTime<Utc>> {
    value
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// Where a season form returns to: the league's admin page, keeping a
/// non-default timezone so times read the way they were typed.
fn season_admin_url(leaderboard_id: Uuid, timezone: Option<&chrono_tz::Tz>) -> String {
    match timezone {
        Some(tz) if tz.name() != DEFAULT_SEASON_TIMEZONE => {
            format!(
                "/admin/leaderboards/{leaderboard_id}?timezone={}",
                urlencoding::encode(tz.name())
            )
        }
        _ => format!("/admin/leaderboards/{leaderboard_id}"),
    }
}

/// Flash a season mutation's refusal; anything that isn't a validation
/// error propagates as a 500.
async fn flash_season_error(flasher: &Flasher, error: cja::color_eyre::Report) -> cja::Result<()> {
    let Some(validation) = error.downcast_ref::<leaderboard_season::ValidationError>() else {
        return Err(error);
    };
    flasher
        .error(validation.0)
        .await
        .wrap_err("Failed to flash")
}

/// GET /admin/leaderboards/{id} — league detail and season management.
#[allow(clippy::too_many_lines)]
pub async fn show_admin_leaderboard(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    Path(leaderboard_id): Path<Uuid>,
    axum::extract::Query(query): axum::extract::Query<AdminLeaderboardQuery>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let Some(lb) = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id).await? else {
        return Err("Leaderboard not found".to_string()).with_status(StatusCode::NOT_FOUND);
    };
    let leaderboard_season::SeasonLookup::Found(selection) =
        leaderboard_season::select_season(&state.db, leaderboard_id, None).await?
    else {
        return Err("Leaderboard not found".to_string()).with_status(StatusCode::NOT_FOUND);
    };
    let tz = query
        .timezone
        .as_deref()
        .and_then(|name| leaderboard_season::parse_timezone(name).ok())
        .unwrap_or(chrono_tz::America::New_York);
    let tz_name = tz.name();
    let base = format!("/admin/leaderboards/{leaderboard_id}");
    let fmt = |t: DateTime<Utc>| leaderboard_season::render_in_zone(t, &tz).replace('T', " ");

    let page = page_factory.create_page(
        format!("{} seasons", lb.name),
        Box::new(html! {
            div class="crumb" {
                a href="/admin" { "Admin" } " / "
                a href="/admin/leaderboards" { "Leaderboards" } " / " (lb.name)
            }
            div class="page-head" {
                h1 { (lb.name) }
                div class="sub" {
                    (lb.game_type) " · " (lb.board_size) " · " (lb.match_size) " snakes · "
                    a href={"/leaderboards/"(leaderboard_id)} { "View leaderboard" }
                }
            }

            div class="section" {
                h2 { "Seasons" }
                p class="empty" { "Times are shown in " (tz_name) "." }
                @for info in &selection.seasons {
                    @let season = &info.season;
                    @let action = format!("{base}/seasons/{}/edit", season.season_id);
                    article class="admin-lb admin-season" aria-label=(season.name) {
                        h3 {
                            (season.name) " "
                            @match info.phase {
                                leaderboard_season::SeasonPhase::Active => { span class="badge ok" { "Active" } }
                                leaderboard_season::SeasonPhase::Upcoming => { span class="badge" { "Upcoming" } }
                                leaderboard_season::SeasonPhase::Ended => { span class="badge" { "Ended" } }
                            }
                        }
                        dl class="meta-list" {
                            div { dt { "Starts" } dd { (fmt(season.starts_at)) } }
                            div { dt { "Ends" } dd {
                                @if let Some(end) = season.ends_at { (fmt(end)) } @else { "Open-ended" }
                            } }
                        }
                        form class="form-stack" method="post" action=(action) {
                            input type="hidden" name="timezone" value=(tz_name);
                            div class="field" {
                                label for={"name-"(season.season_id)} { "Name" }
                                input id={"name-"(season.season_id)} type="text" name="name" required maxlength="100" value=(season.name);
                            }
                            @if info.phase == leaderboard_season::SeasonPhase::Upcoming {
                                input type="hidden" name="starts_at_current" value=(season.starts_at.to_rfc3339());
                                div class="field" {
                                    label for={"starts-"(season.season_id)} { "Starts (" (tz_name) ")" }
                                    input id={"starts-"(season.season_id)} type="datetime-local" name="starts_at" required
                                        value=(leaderboard_season::render_in_zone(season.starts_at, &tz));
                                }
                            }
                            @if info.phase != leaderboard_season::SeasonPhase::Ended {
                                @if let Some(end) = season.ends_at {
                                    input type="hidden" name="ends_at_current" value=(end.to_rfc3339());
                                }
                                div class="field" {
                                    label for={"ends-"(season.season_id)} { "Ends (" (tz_name) ", blank = open-ended)" }
                                    input id={"ends-"(season.season_id)} type="datetime-local" name="ends_at"
                                        value=(season.ends_at.map(|end| leaderboard_season::render_in_zone(end, &tz)).unwrap_or_default());
                                }
                            }
                            button type="submit" class="btn" aria-label={"Save " (season.name)} { "Save" }
                        }
                        @if info.phase == leaderboard_season::SeasonPhase::Upcoming {
                            form method="post" action={(base) "/seasons/" (season.season_id) "/delete"} {
                                button type="submit" class="btn" aria-label={"Delete " (season.name)} { "Delete season" }
                            }
                        }
                    }
                }
            }

            div class="section" {
                h2 { "New season" }
                form class="form-stack" method="post" action={(base) "/seasons"} {
                    div class="field" {
                        label for="season-name" { "Name" }
                        input id="season-name" type="text" name="name" required maxlength="100";
                    }
                    div class="field" {
                        label for="season-starts" { "Starts" }
                        input id="season-starts" type="datetime-local" name="starts_at" required;
                    }
                    div class="field" {
                        label for="season-ends" { "Ends (blank = open-ended)" }
                        input id="season-ends" type="datetime-local" name="ends_at";
                    }
                    div class="field" {
                        label for="season-timezone" { "Timezone" }
                        input id="season-timezone" type="text" name="timezone" required value=(tz_name);
                    }
                    p class="empty" {
                        "Seasons can't overlap — to schedule the next one, first set the current season's end date."
                    }
                    button type="submit" class="btn solid" { "Create season" }
                }
            }
        }),
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], page))
}

/// POST /admin/leaderboards/{id}/seasons — schedule a new season.
pub async fn create_season(
    State(state): State<AppState>,
    AdminApiUser(_user): AdminApiUser,
    flasher: Flasher,
    Path(leaderboard_id): Path<Uuid>,
    Form(form): Form<CreateSeasonForm>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    if leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await?
        .is_none()
    {
        return Err("Leaderboard not found".to_string()).with_status(StatusCode::NOT_FOUND);
    }
    let tz = match leaderboard_season::parse_timezone(&form.timezone) {
        Ok(tz) => tz,
        Err(message) => {
            flasher.error(message).await.wrap_err("Failed to flash")?;
            return Ok(Redirect::to(&season_admin_url(leaderboard_id, None)));
        }
    };
    let redirect = Redirect::to(&season_admin_url(leaderboard_id, Some(&tz)));

    let starts_at = match leaderboard_season::parse_local_in_zone(&form.starts_at, &tz, None) {
        Ok(Some(t)) => t,
        Ok(None) => {
            flasher
                .error("A start time is required.")
                .await
                .wrap_err("Failed to flash")?;
            return Ok(redirect);
        }
        Err(message) => {
            flasher.error(message).await.wrap_err("Failed to flash")?;
            return Ok(redirect);
        }
    };
    let ends_at = match leaderboard_season::parse_local_in_zone(
        form.ends_at.as_deref().unwrap_or(""),
        &tz,
        None,
    ) {
        Ok(t) => t,
        Err(message) => {
            flasher.error(message).await.wrap_err("Failed to flash")?;
            return Ok(redirect);
        }
    };

    let input = leaderboard_season::NewSeason {
        name: form.name,
        starts_at,
        ends_at,
    };
    match leaderboard_season::create_season(&state.db, leaderboard_id, input).await {
        Ok(Some(season)) => {
            flasher
                .success(format!("Scheduled {}.", season.name))
                .await
                .wrap_err("Failed to flash")?;
        }
        Ok(None) => {
            flasher
                .error("A season can't start in the past.")
                .await
                .wrap_err("Failed to flash")?;
        }
        Err(error) => flash_season_error(&flasher, error).await?,
    }
    Ok(redirect)
}

/// POST /admin/leaderboards/{id}/seasons/{season_id}/edit
pub async fn edit_season(
    State(state): State<AppState>,
    AdminApiUser(_user): AdminApiUser,
    flasher: Flasher,
    Path((leaderboard_id, season_id)): Path<(Uuid, Uuid)>,
    Form(form): Form<EditSeasonForm>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let tz = match leaderboard_season::parse_timezone(&form.timezone) {
        Ok(tz) => tz,
        Err(message) => {
            flasher.error(message).await.wrap_err("Failed to flash")?;
            return Ok(Redirect::to(&season_admin_url(leaderboard_id, None)));
        }
    };
    let redirect = Redirect::to(&season_admin_url(leaderboard_id, Some(&tz)));

    let starts_current = parse_hidden_instant(form.starts_at_current.as_deref());
    let ends_current = parse_hidden_instant(form.ends_at_current.as_deref());

    let starts_at = match form.starts_at.as_deref() {
        None => None,
        Some(local) => match leaderboard_season::parse_local_in_zone(local, &tz, starts_current) {
            Ok(Some(t)) => Some(t),
            Ok(None) => {
                flasher
                    .error("A start time is required.")
                    .await
                    .wrap_err("Failed to flash")?;
                return Ok(redirect);
            }
            Err(message) => {
                flasher.error(message).await.wrap_err("Failed to flash")?;
                return Ok(redirect);
            }
        },
    };
    let ends_at = match form.ends_at.as_deref() {
        None => None,
        Some(local) => match leaderboard_season::parse_local_in_zone(local, &tz, ends_current) {
            Ok(t) => Some(t),
            Err(message) => {
                flasher.error(message).await.wrap_err("Failed to flash")?;
                return Ok(redirect);
            }
        },
    };

    let edit = leaderboard_season::SeasonEdit {
        name: form.name,
        starts_at,
        ends_at,
    };
    match leaderboard_season::update_season(&state.db, leaderboard_id, season_id, edit).await {
        Ok(Some(season)) => {
            flasher
                .success(format!("Saved {}.", season.name))
                .await
                .wrap_err("Failed to flash")?;
        }
        Ok(None) => {
            return Err("Season not found".to_string()).with_status(StatusCode::NOT_FOUND);
        }
        Err(error) => flash_season_error(&flasher, error).await?,
    }
    Ok(redirect)
}

/// POST /admin/leaderboards/{id}/seasons/{season_id}/delete — only a season
/// that hasn't started.
pub async fn delete_season(
    State(state): State<AppState>,
    AdminApiUser(_user): AdminApiUser,
    flasher: Flasher,
    Path((leaderboard_id, season_id)): Path<(Uuid, Uuid)>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    match leaderboard_season::delete_season(&state.db, leaderboard_id, season_id).await {
        Ok(true) => {
            flasher
                .success("Season deleted.")
                .await
                .wrap_err("Failed to flash")?;
        }
        Ok(false) => {
            return Err("Season not found".to_string()).with_status(StatusCode::NOT_FOUND);
        }
        Err(error) => flash_season_error(&flasher, error).await?,
    }
    Ok(Redirect::to(&season_admin_url(leaderboard_id, None)))
}

// ---------------------------------------------------------------------------
// OAuth clients (admin-created only; no self-serve registration)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CreateOauthClientForm {
    pub name: String,
    pub kind: String,
    pub logo_url: Option<String>,
    pub homepage_url: Option<String>,
    pub redirect_uris: String,
    pub onboarding_url: Option<String>,
    pub description: Option<String>,
    /// One hosting domain per line (hosting providers only). `serde(default)`
    /// so existing standard-kind posts without the field still deserialize —
    /// a missing required field would 422 before handler validation runs.
    #[serde(default)]
    pub hosting_domains: String,
}

/// A client's one-time credential reveal (create/rotate response only,
/// `Cache-Control: no-store`, never a redirect).
struct OneTimeClientSecret {
    client_name: String,
    public_client_id: String,
    secret: String,
}

/// Is this host a loopback host (allowed with plain http, for local
/// development)?
fn loopback_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

/// A valid registered redirect URI: parses, absolute, no fragment (RFC 6749
/// §3.1.2), and https — or http only on a loopback host, for local
/// development.
// r[impl oauth.app.redirect-uris]
fn valid_redirect_uri(uri: &str) -> bool {
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    if parsed.fragment().is_some() {
        return false;
    }
    match parsed.scheme() {
        "https" => true,
        "http" => loopback_host(&parsed),
        _ => false,
    }
}

/// A valid client logo/homepage URL: parses as an absolute https URL.
/// These values reach `href`/`src` on player-facing pages, so anything
/// else (`javascript:` in particular — arena serves no script-src CSP) is
/// rejected outright.
fn valid_client_url(uri: &str) -> bool {
    url::Url::parse(uri)
        .map(|parsed| parsed.scheme() == "https")
        .unwrap_or(false)
}

async fn render_oauth_clients_page(
    state: &AppState,
    one_time: Option<&OneTimeClientSecret>,
) -> cja::Result<Markup> {
    let clients = crate::models::oauth::list_clients(&state.db).await?;

    Ok(html! {
        div class="crumb" { a href="/admin" { "Admin" } " / OAuth Clients" }
        div class="page-head" {
            h1 { "OAuth Clients" }
            div class="sub" {
                "Registered third-party applications for the OAuth provider. Clients are "
                "admin-created only — a developer asks an admin; bring the name, logo and "
                "homepage URLs, and the exact redirect URIs."
            }
        }

        @if let Some(reveal) = one_time {
            div class="section" style="background: #f5f5f5; border: 1px solid #ddd; border-radius: 8px; padding: 20px; margin-top: 20px;" {
                h2 style="margin-top: 0;" { "Client secret for " (reveal.client_name) " — shown once" }
                p { "Copy the client secret now and hand it to the developer over a secure channel. It will not be shown again." }
                dl class="meta-list" {
                    div { dt { "client_id" } dd { code { (reveal.public_client_id) } } }
                    div { dt { "client_secret" } dd { code style="word-break: break-all;" { (reveal.secret) } } }
                }
            }
        }

        div class="section" {
            h2 { "New OAuth client" }
            form class="form-stack" method="post" action="/admin/oauth-clients" {
                div class="field" {
                    label for="oc-name" { "Name" }
                    input id="oc-name" type="text" name="name" required maxlength="100";
                }
                div class="field" {
                    label for="oc-kind" { "Kind" }
                    select id="oc-kind" name="kind" {
                        option value="standard" selected[true] { "standard" }
                        option value="public" { "public (native app)" }
                        option value="hosting_provider" { "hosting_provider" }
                    }
                }
                div class="field" {
                    label for="oc-logo" { "Logo URL" }
                    input id="oc-logo" type="url" name="logo_url" placeholder="https://…";
                }
                div class="field" {
                    label for="oc-home" { "Homepage URL" }
                    input id="oc-home" type="url" name="homepage_url" placeholder="https://…";
                }
                div class="field" {
                    label for="oc-uris" { "Redirect URIs" }
                    textarea id="oc-uris" name="redirect_uris" rows="3" placeholder="https://app.example/oauth/callback" {}
                    p class="help" { "One per line. Registered URIs match exactly. Public clients require only " code { (crate::models::oauth::NATIVE_REDIRECT_URI) } }
                }
                div class="field" {
                    label for="oc-onboarding" { "Onboarding URL" }
                    input id="oc-onboarding" type="url" name="onboarding_url" placeholder="https://…/start";
                    p class="help" { "Where the create-snake “Host with a partner” flow sends players. Hosting providers only." }
                }
                div class="field" {
                    label for="oc-desc" { "Description" }
                    textarea id="oc-desc" name="description" rows="2" placeholder="Let us run your snake for you." {}
                    p class="help" { "Short line shown on the create-snake fork. Hosting providers only." }
                }
                div class="field" {
                    label for="oc-domains" { "Hosting domains" }
                    textarea id="oc-domains" name="hosting_domains" rows="2" placeholder="softmax.com" {}
                    p class="help" { "One per line, ASCII only (use the punycode xn-- form for international domains). A snake URL matches when its host equals a domain or is a subdomain of one. Hosting providers only; at least one required." }
                }
                button type="submit" class="btn solid" { "Create OAuth client" }
            }
        }

        div class="section" {
            h2 { "Clients" }
            @if clients.is_empty() {
                p class="empty" { "None yet." }
            }
            @for entry in &clients {
                @let client = &entry.client;
                article class="admin-lb" aria-label=(client.name) {
                    h3 {
                        (client.name) " "
                        span class="badge" { (client.kind.as_str()) }
                        @if client.disabled_at.is_some() {
                            span class="badge" { "Inactive" }
                        } @else {
                            span class="badge ok" { "Active" }
                        }
                    }
                    dl class="meta-list" {
                        div { dt { "client_id" } dd { code { (client.public_client_id) } } }
                        @if let Some(homepage) = client.homepage_url.as_deref().filter(|h| !h.is_empty()) {
                            div {
                                dt { "Homepage" }
                                dd {
                                    @if crate::models::oauth::renderable_https_url(&Some(homepage.to_string())).is_some() {
                                        a href=(homepage) { (homepage) }
                                    } @else {
                                        (homepage)
                                    }
                                }
                            }
                        }
                        div {
                            dt { "Redirect URIs" }
                            dd {
                                @for uri in &entry.redirect_uris {
                                    code { (uri) } br;
                                }
                            }
                        }
                        @if client.kind == crate::models::oauth::OauthClientKind::HostingProvider {
                            @if let Some(onboarding) = client.onboarding_url.as_deref().filter(|u| !u.is_empty()) {
                                div {
                                    dt { "Onboarding URL" }
                                    dd { code { (onboarding) } }
                                }
                            }
                            @if let Some(description) = client.description.as_deref().filter(|d| !d.is_empty()) {
                                div {
                                    dt { "Description" }
                                    dd { (description) }
                                }
                            }
                            div {
                                dt { "Hosting domains" }
                                dd {
                                    @for domain in &entry.hosting_domains {
                                        code { (domain) } br;
                                    }
                                    @if entry.hosting_domains.is_empty() {
                                        em { "none" }
                                    }
                                }
                            }
                        }
                    }
                    div style="display: flex; gap: 12px; flex-wrap: wrap; margin-top: 10px;" {
                        @if client.kind != crate::models::oauth::OauthClientKind::Public {
                            form method="post" action=(format!("/admin/oauth-clients/{}/rotate", client.id)) {
                                button type="submit" class="btn" { "Rotate secret" }
                            }
                        }
                        @if client.disabled_at.is_some() {
                            form method="post" action=(format!("/admin/oauth-clients/{}/enable", client.id)) {
                                button type="submit" class="btn" { "Enable" }
                            }
                        } @else {
                            form method="post" action=(format!("/admin/oauth-clients/{}/disable", client.id)) {
                                button type="submit" class="btn danger" { "Disable" }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// GET /admin/oauth-clients — list clients + the create form.
pub async fn list_oauth_clients(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
) -> ServerResult<axum::response::Response, StatusCode> {
    let body = render_oauth_clients_page(&state, None).await?;
    let page = page_factory.create_page("OAuth Clients".to_string(), Box::new(body));
    Ok(([(header::CACHE_CONTROL, "no-store")], page).into_response())
}

/// POST /admin/oauth-clients — create a client. On success the list page is
/// rendered directly as this response with the secret panel for confidential clients (never
/// a redirect: the secret must not travel in a URL).
// r[impl oauth.app.admin-only]
pub async fn create_oauth_client(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
    flasher: Flasher,
    Form(form): Form<CreateOauthClientForm>,
) -> ServerResult<axum::response::Response, StatusCode> {
    let name = form.name.trim().to_string();
    if name.is_empty() {
        flasher
            .error("Name is required.")
            .await
            .wrap_err("Failed to flash")?;
        return Ok(Redirect::to("/admin/oauth-clients").into_response());
    }
    let kind = form
        .kind
        .parse::<crate::models::oauth::OauthClientKind>()
        .map_err(|e| ServerError(e, StatusCode::BAD_REQUEST))?;
    // Redirect URIs: absolute https URLs (http on loopback hosts for local
    // development), no fragments, byte-exact match at authorize time
    // (RFC 6749 §3.1.2). Identical lines are collapsed — a duplicate would
    // otherwise hit the composite PK and 500.
    let mut redirect_uris: Vec<String> = Vec::new();
    for line in form.redirect_uris.lines().map(str::trim) {
        if line.is_empty() || redirect_uris.iter().any(|uri| uri == line) {
            continue;
        }
        redirect_uris.push(line.to_string());
    }
    if redirect_uris.is_empty() || redirect_uris.iter().any(|uri| !valid_redirect_uri(uri)) {
        flasher
            .error("At least one redirect URI is required, each an absolute https URL without a fragment (http is allowed only on localhost/127.0.0.1).")
            .await
            .wrap_err("Failed to flash")?;
        return Ok(Redirect::to("/admin/oauth-clients").into_response());
    }
    if kind == crate::models::oauth::OauthClientKind::Public
        && redirect_uris != [crate::models::oauth::NATIVE_REDIRECT_URI]
    {
        flasher
            .error(format!(
                "Public clients require exactly {}",
                crate::models::oauth::NATIVE_REDIRECT_URI
            ))
            .await
            .wrap_err("Failed to flash")?;
        return Ok(Redirect::to("/admin/oauth-clients").into_response());
    }
    // Logo and homepage URLs become href/src on player-facing pages — they
    // must be absolute https URLs, never anything else.
    for (label, url) in [
        ("Logo URL", form.logo_url.as_deref()),
        ("Homepage URL", form.homepage_url.as_deref()),
    ] {
        if url
            .filter(|u| !u.trim().is_empty())
            .is_some_and(|u| !valid_client_url(u.trim()))
        {
            flasher
                .error(format!("{label} must be an absolute https URL."))
                .await
                .wrap_err("Failed to flash")?;
            return Ok(Redirect::to("/admin/oauth-clients").into_response());
        }
    }

    // Hosting-provider fields (create-time only — see docs/oauth.md for the
    // recreate-to-change cost). Standard clients ignore all three.
    let mut onboarding_url = None;
    let mut description = None;
    let mut hosting_domains: Vec<String> = Vec::new();
    if kind == crate::models::oauth::OauthClientKind::HostingProvider {
        let submitted = form
            .onboarding_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty());
        match submitted {
            Some(url) if valid_client_url(url) => onboarding_url = Some(url.to_string()),
            Some(_) => {
                flasher
                    .error(
                        "Hosting providers need an onboarding URL that is an absolute https URL.",
                    )
                    .await
                    .wrap_err("Failed to flash")?;
                return Ok(Redirect::to("/admin/oauth-clients").into_response());
            }
            None => {
                flasher
                    .error("Hosting providers need an onboarding URL (an absolute https URL).")
                    .await
                    .wrap_err("Failed to flash")?;
                return Ok(Redirect::to("/admin/oauth-clients").into_response());
            }
        }
        if let Some(desc) = form
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            if desc.chars().count() > 200 {
                flasher
                    .error("Description must be 200 characters or fewer.")
                    .await
                    .wrap_err("Failed to flash")?;
                return Ok(Redirect::to("/admin/oauth-clients").into_response());
            }
            description = Some(desc.to_string());
        }
        // One domain per line; blanks skipped. Validate and normalize each
        // line FIRST, then dedupe the canonical strings — comparing the raw
        // line against already-normalized entries lets `SoftMax.com` slip
        // past `softmax.com` and hit the composite PK (500).
        for line in form.hosting_domains.lines().map(str::trim) {
            if line.is_empty() {
                continue;
            }
            match crate::models::oauth::validate_hosting_domain(line) {
                Ok(domain) => {
                    if !hosting_domains.contains(&domain) {
                        hosting_domains.push(domain);
                    }
                }
                Err(e) => {
                    flasher.error(e).await.wrap_err("Failed to flash")?;
                    return Ok(Redirect::to("/admin/oauth-clients").into_response());
                }
            }
        }
        if hosting_domains.is_empty() {
            flasher
                .error("Hosting providers need at least one registered hosting domain (e.g. softmax.com, one per line).")
                .await
                .wrap_err("Failed to flash")?;
            return Ok(Redirect::to("/admin/oauth-clients").into_response());
        }
    }

    let created = crate::models::oauth::create_client(
        &state.db,
        crate::models::oauth::CreateOauthClientInput {
            name,
            logo_url: form
                .logo_url
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty()),
            homepage_url: form
                .homepage_url
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty()),
            onboarding_url,
            description,
            kind,
            redirect_uris,
            hosting_domains,
        },
    )
    .await?;

    let one_time = created.secret.map(|secret| OneTimeClientSecret {
        client_name: created.client.name.clone(),
        public_client_id: created.client.public_client_id.clone(),
        secret,
    });
    let body = render_oauth_clients_page(&state, one_time.as_ref()).await?;
    let page = page_factory.create_page("OAuth Clients".to_string(), Box::new(body));
    Ok(([(header::CACHE_CONTROL, "no-store")], page).into_response())
}

/// POST /admin/oauth-clients/{id}/rotate — new secret; the old one stops
/// authenticating. Renders the list page with the one-time reveal.
pub async fn rotate_oauth_client_secret(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    page_factory: PageFactory,
    Path(client_id): Path<Uuid>,
) -> ServerResult<axum::response::Response, StatusCode> {
    let Some(secret) = crate::models::oauth::rotate_client_secret(&state.db, client_id).await?
    else {
        return Err("OAuth client not found".to_string()).with_status(StatusCode::NOT_FOUND);
    };
    // Load the client for the reveal panel (it exists — rotate succeeded).
    let client = crate::models::oauth::get_client_with_uris(&state.db, client_id)
        .await?
        .ok_or_else(|| {
            ServerError(
                eyre!("rotated client {client_id} vanished"),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?
        .client;
    let one_time = OneTimeClientSecret {
        client_name: client.name,
        public_client_id: client.public_client_id,
        secret,
    };
    let body = render_oauth_clients_page(&state, Some(&one_time)).await?;
    let page = page_factory.create_page("OAuth Clients".to_string(), Box::new(body));
    Ok(([(header::CACHE_CONTROL, "no-store")], page).into_response())
}

/// POST /admin/oauth-clients/{id}/disable — a disabled client's tokens stop
/// working at auth time; its rows are never revoked (re-enabling revives
/// them by design).
pub async fn disable_oauth_client(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    flasher: Flasher,
    Path(client_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    if !crate::models::oauth::set_client_disabled(&state.db, client_id, true).await? {
        return Err("OAuth client not found".to_string()).with_status(StatusCode::NOT_FOUND);
    }
    flasher
        .success("Client disabled. Its tokens stop working immediately; enabling it later restores them.")
        .await
        .wrap_err("Failed to flash")?;
    Ok(Redirect::to("/admin/oauth-clients"))
}

/// POST /admin/oauth-clients/{id}/enable
pub async fn enable_oauth_client(
    State(state): State<AppState>,
    AdminUser(_user): AdminUser,
    flasher: Flasher,
    Path(client_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    if !crate::models::oauth::set_client_disabled(&state.db, client_id, false).await? {
        return Err("OAuth client not found".to_string()).with_status(StatusCode::NOT_FOUND);
    }
    flasher
        .success("Client enabled. Its existing tokens work again.")
        .await
        .wrap_err("Failed to flash")?;
    Ok(Redirect::to("/admin/oauth-clients"))
}

#[cfg(test)]
mod email_tests {
    use super::*;
    use crate::{
        email::{Mailer, MailgunConfig},
        routes::test_support::{create_user_session, session_user_id, signed_session_cookie},
    };
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use sqlx::PgPool;
    use std::collections::BTreeSet;
    use tower::ServiceExt as _;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    async fn request(
        state: &AppState,
        session: Option<Uuid>,
        method_name: &str,
        uri: &str,
        body: &str,
    ) -> axum::response::Response {
        let mut builder = Request::builder().method(method_name).uri(uri);
        if let Some(session) = session {
            builder = builder.header(
                header::COOKIE,
                format!(
                    "{}={}",
                    crate::models::session::SESSION_COOKIE_NAME,
                    signed_session_cookie(state, session)
                ),
            );
        }
        crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn body(response: axum::response::Response) -> String {
        String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    async fn domain_counts(pool: &PgPool) -> cja::Result<[i64; 8]> {
        let r = sqlx::query!(
            r#"SELECT
            (SELECT COUNT(*) FROM users) AS "users!",
            (SELECT COUNT(*) FROM games) AS "games!",
            (SELECT COUNT(*) FROM customization_grants) AS "grants!",
            (SELECT COUNT(*) FROM notifications) AS "notifications!",
            (SELECT COUNT(*) FROM notification_emails) AS "emails!",
            (SELECT COUNT(*) FROM notification_email_requests) AS "requests!",
            (SELECT COUNT(*) FROM claim_email_tokens) AS "tokens!",
            (SELECT COUNT(*) FROM jobs) AS "jobs!""#
        )
        .fetch_one(pool)
        .await?;
        Ok([
            r.users,
            r.games,
            r.grants,
            r.notifications,
            r.emails,
            r.requests,
            r.tokens,
            r.jobs,
        ])
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn catalog_and_previews_are_admin_only_and_escaped(pool: PgPool) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let admin = create_user_session(&pool, 1668001, true).await;
        let regular = create_user_session(&pool, 1668002, false).await;
        let before = domain_counts(&pool).await?;
        for path in [
            "/admin/emails",
            "/admin/emails/snake_matchmaking_paused",
            "/admin/emails/snake_matchmaking_paused/send-test",
        ] {
            let method_name = if path.ends_with("send-test") {
                "POST"
            } else {
                "GET"
            };
            assert_eq!(
                request(&state, None, method_name, path, "").await.status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                request(&state, Some(regular), method_name, path, "")
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let catalog = body(request(&state, Some(admin), "GET", "/admin/emails", "").await).await;
        let catalog_keys: BTreeSet<_> = catalog
            .split("href=\"/admin/emails/")
            .skip(1)
            .filter_map(|part| part.split('"').next())
            .filter(|path| !path.contains('/'))
            .collect();
        let expected_keys: BTreeSet<_> = NotificationKind::ALL
            .into_iter()
            .filter(|kind| kind.supports(NotificationChannel::Email))
            .map(NotificationKind::key)
            .collect();
        assert_eq!(catalog_keys, expected_keys);
        for kind in NotificationKind::ALL
            .into_iter()
            .filter(|kind| kind.supports(NotificationChannel::Email))
        {
            assert!(catalog.contains(&format!("/admin/emails/{}", kind.key())));
            let page = body(
                request(
                    &state,
                    Some(admin),
                    "GET",
                    &format!("/admin/emails/{}", kind.key()),
                    "",
                )
                .await,
            )
            .await;
            let expected = sample_message(kind, &state.config.base_url, "sample@example.com")?;
            assert!(page.contains(&expected.subject));
            assert!(page.contains("sandbox=\"\""));
            assert!(page.contains("srcdoc=\""));
            let encoded_html = html! { iframe srcdoc=(expected.html) {} }.into_string();
            let srcdoc = encoded_html
                .split("srcdoc=")
                .nth(1)
                .unwrap()
                .split('>')
                .next()
                .unwrap();
            assert!(page.contains(&format!("srcdoc={srcdoc}")));
            assert!(page.contains(&html! { (expected.text) }.into_string()));
            for (name, value) in expected
                .form_fields("")
                .into_iter()
                .filter(|(name, _)| name.starts_with("h:"))
            {
                assert!(page.contains(&html! { p { (name) ": " (value) } }.into_string()));
            }
            if kind.toggleable() {
                assert!(page.contains("h:List-Unsubscribe"));
                assert!(page.contains("h:List-Unsubscribe-Post"));
            } else {
                assert!(!page.contains("h:List-Unsubscribe"));
            }
            assert!(page.contains("&lt;table role=&quot;presentation&quot;"));
            assert!(!page.contains("<table role=\"presentation\""));
            assert!(!page.contains("class=\"email-cta\""));
            assert!(!page.contains("class=\"email-link\""));
            assert!(page.contains("No notification address is available"));
            assert!(page.contains("disabled"));
        }
        assert_eq!(
            request(&state, Some(admin), "GET", "/admin/emails/unknown", "")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request(
                &state,
                Some(admin),
                "POST",
                "/admin/emails/unknown/send-test",
                ""
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        let outcome = request(
            &state,
            Some(admin),
            "POST",
            "/admin/emails/play_account_claimed/send-test",
            "to=other@example.com",
        )
        .await;
        assert_eq!(
            outcome.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(body(outcome).await.contains("no test was sent"));
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM email_log")
                .fetch_one(&pool)
                .await?,
            0
        );
        assert_eq!(domain_counts(&pool).await?, before);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_send_uses_only_admin_address_and_test_lane(pool: PgPool) -> cja::Result<()> {
        let mut state = AppState::test_from_pool(pool.clone());
        let admin = create_user_session(&pool, 1668003, true).await;
        let user_id = session_user_id(&pool, admin).await;
        sqlx::query!(
            "UPDATE users SET notification_email = 'override@example.com' WHERE user_id = $1",
            user_id
        )
        .execute(&pool)
        .await?;
        crate::routes::test_support::set_github_email(&pool, user_id, Some("github@example.com"))
            .await;
        let before = domain_counts(&pool).await?;
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v3/example.test/messages"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;
        state.mailer = Mailer::new(
            Some(MailgunConfig {
                api_key: "test".into(),
                domain: "example.test".into(),
                from: "Arena <mail@example.test>".into(),
                base_url: mock.uri(),
            }),
            reqwest::Client::new(),
        );
        std::sync::Arc::make_mut(&mut state.config).email_per_recipient_hourly_limit = 1;
        let path = "/admin/emails/snake_matchmaking_paused/send-test?to=attacker@example.com";
        let first = request(
            &state,
            Some(admin),
            "POST",
            path,
            "to=attacker@example.com&email=other@example.com&recipient=bad@example.com",
        )
        .await;
        assert!(body(first).await.contains(">Sent<"));
        let second = request(&state, Some(admin), "POST", path, "").await;
        assert!(body(second).await.contains("RateLimited"));
        let sent = mock.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&sent[0].body)
            .into_owned()
            .collect();
        let expected = sample_message(
            NotificationKind::SnakeMatchmakingPaused,
            &state.config.base_url,
            "override@example.com",
        )?;
        let expected_form: std::collections::HashMap<_, _> = expected
            .form_fields("Arena <mail@example.test>")
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert_eq!(form, expected_form);
        let rows = sqlx::query!("SELECT recipient, purpose FROM email_log ORDER BY sent_at")
            .fetch_all(&pool)
            .await?;
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().all(|r| r.recipient == "override@example.com"
                && r.purpose == email_log::ADMIN_TEST_PURPOSE)
        );
        assert_eq!(domain_counts(&pool).await?, before);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_send_uses_github_then_claimed_play_when_override_is_pending(
        pool: PgPool,
    ) -> cja::Result<()> {
        let mut state = AppState::test_from_pool(pool.clone());
        let github_admin = create_user_session(&pool, 1668007, true).await;
        let github_user = session_user_id(&pool, github_admin).await;
        crate::routes::test_support::set_github_email(
            &pool,
            github_user,
            Some("admin@example.com"),
        )
        .await;
        let request_id = sqlx::query_scalar!("INSERT INTO notification_email_requests (user_id, email) VALUES ($1, $2) RETURNING request_id", github_user, "pending@example.com").fetch_one(&pool).await?;
        sqlx::query!(
            "UPDATE users SET pending_notification_email_request_id = $2 WHERE user_id = $1",
            github_user,
            request_id
        )
        .execute(&pool)
        .await?;

        let play_admin = create_user_session(&pool, 1668008, true).await;
        let play_user = session_user_id(&pool, play_admin).await;
        sqlx::query!("INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, claimed_by_user_id, is_email_verified) VALUES ('p1','a1',' ','one',$1,true), ('p2','a2','play@example.com','two',$1,false)", play_user).execute(&pool).await?;

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v3/example.test/messages"))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&mock)
            .await;
        state.mailer = Mailer::new(
            Some(MailgunConfig {
                api_key: "test".into(),
                domain: "example.test".into(),
                from: "Arena <mail@example.test>".into(),
                base_url: mock.uri(),
            }),
            reqwest::Client::new(),
        );
        for (index, (admin, expected)) in [
            (github_admin, "admin@example.com"),
            (play_admin, "play@example.com"),
        ]
        .into_iter()
        .enumerate()
        {
            let response = request(
                &state,
                Some(admin),
                "POST",
                "/admin/emails/play_account_claimed/send-test",
                "",
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(body(response).await.contains(">Sent<"));
            let requests = mock.received_requests().await.unwrap();
            assert_eq!(requests.len(), index + 1);
            let to = url::form_urlencoded::parse(&requests[index].body)
                .find(|(key, _)| key == "to")
                .unwrap()
                .1;
            assert_eq!(to, expected);
            let rows = sqlx::query!("SELECT recipient, purpose FROM email_log ORDER BY sent_at")
                .fetch_all(&pool)
                .await?;
            assert_eq!(rows.len(), index + 1);
            assert_eq!(rows[index].recipient, expected);
            assert_eq!(rows[index].purpose, email_log::ADMIN_TEST_PURPOSE);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn disabled_send_does_not_log(pool: PgPool) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let admin = create_user_session(&pool, 1668004, true).await;
        let user_id = session_user_id(&pool, admin).await;
        crate::routes::test_support::set_github_email(&pool, user_id, Some("admin@example.com"))
            .await;
        let response = request(
            &state,
            Some(admin),
            "POST",
            "/admin/emails/play_account_claimed/send-test",
            "",
        )
        .await;
        assert!(
            body(response)
                .await
                .contains("Disabled (no Mailgun config)")
        );
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM email_log")
                .fetch_one(&pool)
                .await?,
            0
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn mailgun_error_is_shown_and_attempt_is_committed(pool: PgPool) -> cja::Result<()> {
        let mut state = AppState::test_from_pool(pool.clone());
        let admin = create_user_session(&pool, 1668005, true).await;
        let user_id = session_user_id(&pool, admin).await;
        crate::routes::test_support::set_github_email(&pool, user_id, Some("admin@example.com"))
            .await;
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v3/example.test/messages"))
            .respond_with(ResponseTemplate::new(500).set_body_string("<failure>"))
            .expect(1)
            .mount(&mock)
            .await;
        state.mailer = Mailer::new(
            Some(MailgunConfig {
                api_key: "test".into(),
                domain: "example.test".into(),
                from: "Arena <mail@example.test>".into(),
                base_url: mock.uri(),
            }),
            reqwest::Client::new(),
        );
        let response = request(
            &state,
            Some(admin),
            "POST",
            "/admin/emails/play_account_claimed/send-test",
            "",
        )
        .await;
        let html = body(response).await;
        assert!(html.contains("Mailgun returned 500"));
        assert!(html.contains("&lt;failure&gt;"));
        assert!(!html.contains("<failure>"));
        let count = sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM email_log WHERE purpose = 'admin_test' AND recipient = 'admin@example.com'").fetch_one(&pool).await?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn commit_failure_cannot_claim_sent(pool: PgPool) -> cja::Result<()> {
        let mut state = AppState::test_from_pool(pool.clone());
        let admin = create_user_session(&pool, 1668006, true).await;
        let user_id = session_user_id(&pool, admin).await;
        crate::routes::test_support::set_github_email(&pool, user_id, Some("admin@example.com"))
            .await;
        sqlx::query(
            r#"CREATE FUNCTION reject_admin_test_commit() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'commit <blocked>'; END; $$"#,
        )
        .execute(&pool)
        .await?;
        sqlx::query!("CREATE CONSTRAINT TRIGGER reject_admin_test_commit AFTER INSERT ON email_log DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_admin_test_commit()")
            .execute(&pool).await?;
        let mock = MockServer::start().await;
        // Under the log-before-send flow, a failing log commit aborts the
        // send before any HTTP attempt: the mock must see zero requests.
        Mock::given(method("POST"))
            .and(path("/v3/example.test/messages"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&mock)
            .await;
        state.mailer = Mailer::new(
            Some(MailgunConfig {
                api_key: "test".into(),
                domain: "example.test".into(),
                from: "Arena <mail@example.test>".into(),
                base_url: mock.uri(),
            }),
            reqwest::Client::new(),
        );
        let response = request(
            &state,
            Some(admin),
            "POST",
            "/admin/emails/play_account_claimed/send-test",
            "",
        )
        .await;
        // The commit error surfaces as a transient send error, rendered on
        // the (200) result page — never as a claim that the email was sent.
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let html = body(response).await;
        assert!(html.contains("Failed to commit email log transaction"));
        assert!(html.contains("commit &lt;blocked&gt;"));
        assert!(!html.contains("commit <blocked>"));
        assert!(!html.contains(">Sent<"));
        assert_eq!(
            sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM email_log")
                .fetch_one(&pool)
                .await?,
            0
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::test_support::{
        create_user_session, session_user_id, signed_session_cookie,
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request},
    };
    use sha2::Digest as _;
    use tower::ServiceExt as _;

    async fn code_request(
        app: &axum::Router,
        method: Method,
        uri: &str,
        cookie: Option<&str>,
        body: &str,
    ) -> axum::response::Response {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header(
                header::COOKIE,
                format!("{}={cookie}", crate::models::session::SESSION_COOKIE_NAME),
            );
        }
        if !body.is_empty() {
            builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        app.clone()
            .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn body(response: axum::response::Response) -> String {
        String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn code_admin_guard_creation_and_disable(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let admin_session = create_user_session(&db, 164571, true).await;
        let admin = session_user_id(&db, admin_session).await;
        let admin_cookie = signed_session_cookie(&state, admin_session);
        let regular_session = create_user_session(&db, 164572, false).await;
        let regular_cookie = signed_session_cookie(&state, regular_session);
        let create_body = "item=head%3Ahydra&max_redemptions=1&note=Oct+stream";
        for (cookie, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(regular_cookie.as_str()), StatusCode::FORBIDDEN),
        ] {
            for (method, uri, body) in [
                (Method::GET, "/admin/codes", ""),
                (Method::POST, "/admin/codes", create_body),
                (
                    Method::POST,
                    "/admin/codes/00000000-0000-0000-0000-000000000001/disable",
                    "x=1",
                ),
            ] {
                assert_eq!(
                    code_request(&app, method, uri, cookie, body).await.status(),
                    expected
                );
            }
        }
        let list =
            body(code_request(&app, Method::GET, "/admin/codes", Some(&admin_cookie), "").await)
                .await;
        assert!(list.contains("head:hydra"));
        assert!(list.contains("head:turtle"));
        assert!(list.contains("Special Edition"));
        assert!(list.contains("Getting Started"));
        for invalid in [
            "item=head%3Adefault&max_redemptions=1",
            "item=foo%3Ahydra&max_redemptions=1",
            "item=head%3Ahydra&max_redemptions=0",
            "item=head%3Ahydra&max_redemptions=1&expires_at=bad",
        ] {
            assert_eq!(
                code_request(
                    &app,
                    Method::POST,
                    "/admin/codes",
                    Some(&admin_cookie),
                    invalid
                )
                .await
                .status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        let past_expiry = code_request(
            &app,
            Method::POST,
            "/admin/codes",
            Some(&admin_cookie),
            "item=head%3Ahydra&max_redemptions=1&expires_at=2000-01-01T00%3A00%3A00Z",
        )
        .await;
        assert_eq!(past_expiry.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            body(past_expiry)
                .await
                .contains("Expiry must be in the future")
        );
        let created = code_request(
            &app,
            Method::POST,
            "/admin/codes",
            Some(&admin_cookie),
            create_body,
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        assert_eq!(created.headers()[header::CACHE_CONTROL], "no-store");
        let created_html = body(created).await;
        let code = created_html
            .split("<code>")
            .nth(1)
            .unwrap()
            .split("</code>")
            .next()
            .unwrap();
        assert_eq!(code.len(), 12);
        assert_eq!(created_html.matches(code).count(), 1);
        let list =
            body(code_request(&app, Method::GET, "/admin/codes", Some(&admin_cookie), "").await)
                .await;
        assert!(!list.contains(code));
        assert!(!list.contains(&hex::encode(sha2::Sha256::digest(code.as_bytes()))));
        assert!(list.contains("Oct stream"));
        let code_id: Uuid = sqlx::query_scalar("SELECT code_id FROM customization_unlock_codes")
            .fetch_one(&db)
            .await
            .unwrap();
        let player = session_user_id(&db, regular_session).await;
        assert!(matches!(
            codes::redeem(&db, player, code, &[], chrono::Utc::now())
                .await
                .unwrap(),
            codes::RedeemOutcome::Granted { .. }
        ));
        let disable = code_request(
            &app,
            Method::POST,
            &format!("/admin/codes/{code_id}/disable"),
            Some(&admin_cookie),
            "x=1",
        )
        .await;
        assert_eq!(disable.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            code_request(
                &app,
                Method::POST,
                &format!("/admin/codes/{code_id}/disable"),
                Some(&admin_cookie),
                "x=1",
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        let third = create_user_session(&db, 164573, false).await;
        assert_eq!(
            codes::redeem(
                &db,
                session_user_id(&db, third).await,
                code,
                &[],
                chrono::Utc::now(),
            )
            .await
            .unwrap(),
            codes::RedeemOutcome::Disabled
        );
        let grants: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1 AND source = 'code'",
        )
        .bind(player)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(grants, 1);
        let _ = admin;
    }

    #[test]
    fn test_format_duration_seconds() {
        assert_eq!(format_duration(0.0), "0.0s");
        assert_eq!(format_duration(1.5), "1.5s");
        assert_eq!(format_duration(59.9), "59.9s");
    }

    #[test]
    fn test_format_duration_minutes() {
        assert_eq!(format_duration(60.0), "1.0m");
        assert_eq!(format_duration(90.0), "1.5m");
        assert_eq!(format_duration(3599.0), "60.0m");
    }

    #[test]
    fn test_format_duration_hours() {
        assert_eq!(format_duration(3600.0), "1.0h");
        assert_eq!(format_duration(7200.0), "2.0h");
    }

    #[test]
    fn test_admin_metrics_serialization() {
        let metrics = AdminMetrics {
            job_queue: JobQueueMetrics {
                ready: 5,
                running: 2,
                scheduled: 10,
                total: 17,
            },
            jobs_by_name: vec![
                JobNameCount {
                    name: "GameRunnerJob".to_string(),
                    count: 12,
                },
                JobNameCount {
                    name: "BackupJob".to_string(),
                    count: 5,
                },
            ],
            game_counts: GameCountMetrics {
                waiting: 3,
                running: 1,
                finished: 100,
                total: 104,
            },
            games_created: TimeWindowMetrics {
                last_hour: 10,
                last_24h: 50,
                last_7d: 200,
            },
            games_finished: TimeWindowMetrics {
                last_hour: 8,
                last_24h: 45,
                last_7d: 190,
            },
            avg_game_duration_secs: Some(12.5),
            recent_errors: vec![],
        };

        let json = serde_json::to_value(&metrics).unwrap();

        assert_eq!(json["job_queue"]["ready"], 5);
        assert_eq!(json["job_queue"]["running"], 2);
        assert_eq!(json["job_queue"]["scheduled"], 10);
        assert_eq!(json["job_queue"]["total"], 17);

        assert_eq!(json["jobs_by_name"][0]["name"], "GameRunnerJob");
        assert_eq!(json["jobs_by_name"][0]["count"], 12);
        assert_eq!(json["jobs_by_name"][1]["name"], "BackupJob");

        assert_eq!(json["game_counts"]["waiting"], 3);
        assert_eq!(json["game_counts"]["running"], 1);
        assert_eq!(json["game_counts"]["finished"], 100);
        assert_eq!(json["game_counts"]["total"], 104);

        assert_eq!(json["games_created"]["last_hour"], 10);
        assert_eq!(json["games_created"]["last_24h"], 50);
        assert_eq!(json["games_created"]["last_7d"], 200);

        assert_eq!(json["games_finished"]["last_hour"], 8);
        assert_eq!(json["games_finished"]["last_24h"], 45);
        assert_eq!(json["games_finished"]["last_7d"], 190);

        assert_eq!(json["avg_game_duration_secs"], 12.5);

        assert!(json["recent_errors"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_admin_metrics_serialization_null_duration() {
        let metrics = AdminMetrics {
            job_queue: JobQueueMetrics {
                ready: 0,
                running: 0,
                scheduled: 0,
                total: 0,
            },
            jobs_by_name: vec![],
            game_counts: GameCountMetrics {
                waiting: 0,
                running: 0,
                finished: 0,
                total: 0,
            },
            games_created: TimeWindowMetrics {
                last_hour: 0,
                last_24h: 0,
                last_7d: 0,
            },
            games_finished: TimeWindowMetrics {
                last_hour: 0,
                last_24h: 0,
                last_7d: 0,
            },
            avg_game_duration_secs: None,
            recent_errors: vec![],
        };

        let json = serde_json::to_value(&metrics).unwrap();
        assert!(json["avg_game_duration_secs"].is_null());
        assert!(json["jobs_by_name"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_job_error_serialization() {
        let error = JobError {
            name: "GameRunnerJob".to_string(),
            error_count: 3,
            last_error_message: Some("connection timeout".to_string()),
            last_failed_at: Some(
                chrono::DateTime::parse_from_rfc3339("2026-02-08T12:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
        };

        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["name"], "GameRunnerJob");
        assert_eq!(json["error_count"], 3);
        assert_eq!(json["last_error_message"], "connection timeout");
        assert!(json["last_failed_at"].is_string());
    }

    #[test]
    fn test_job_error_serialization_nulls() {
        let error = JobError {
            name: "SomeJob".to_string(),
            error_count: 1,
            last_error_message: None,
            last_failed_at: None,
        };

        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["name"], "SomeJob");
        assert_eq!(json["error_count"], 1);
        assert!(json["last_error_message"].is_null());
        assert!(json["last_failed_at"].is_null());
    }

    /// DEV-2119: the admin release preview is the one sanctioned view of
    /// unreleased names — admin-gated, and (DEV-2742) listing the real
    /// Season 1 defs at every wall clock: the registry is code, not
    /// clock-dependent.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn release_preview_is_admin_gated(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let regular_session = create_user_session(&db, 164581, false).await;
        let regular_cookie = signed_session_cookie(&state, regular_session);
        // Anonymous 401, non-admin 403.
        assert_eq!(
            code_request(&app, Method::GET, "/admin/releases", None, "")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            code_request(
                &app,
                Method::GET,
                "/admin/releases",
                Some(&regular_cookie),
                ""
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        // Admin sees the real Season 1 defs from all three families (the
        // sanctioned exception — present at every wall clock), and the
        // dashboard links the page.
        let admin_session = create_user_session(&db, 164582, true).await;
        let admin_cookie = signed_session_cookie(&state, admin_session);
        let page = body(
            code_request(
                &app,
                Method::GET,
                "/admin/releases",
                Some(&admin_cookie),
                "",
            )
            .await,
        )
        .await;
        assert!(page.contains("survive_box"), "challenge defs list: {page}");
        assert!(page.contains("giant_slayer"), "moment defs list");
        assert!(page.contains("season_1"), "set defs list");
        assert!(page.contains("← Back to Admin"));
        let dashboard =
            body(code_request(&app, Method::GET, "/admin", Some(&admin_cookie), "").await).await;
        assert!(dashboard.contains("href=\"/admin/releases\""));
        assert!(dashboard.contains("Release preview"));
    }
}

#[cfg(test)]
mod phone_test_tests {
    use super::*;
    use crate::{
        apple_push::{ApplePush, test_support::TestKey},
        models::oauth::OauthClient,
        models::phone::test_support::{
            SignIn, add_phone, configure_app, phone_exists, push_token, sign_in, wait_for_blocked,
        },
        routes::test_support::{create_user, session_user_id, signed_session_cookie},
    };
    use AppleEnvironment::{Production, Sandbox};
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt as _;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    const SEND: &str = "/admin/phone-notifications/send-test";

    struct Fixture {
        pool: PgPool,
        state: AppState,
        client: OauthClient,
        session: Uuid,
        user_id: Uuid,
        app: SignIn,
        apple: MockServer,
    }

    impl Fixture {
        /// An admin signed in on the site and in the app. Only production
        /// has a push key.
        async fn new(pool: &PgPool) -> Self {
            let mut state = AppState::test_from_pool(pool.clone());
            let client = configure_app(&mut state).await;
            let session =
                crate::routes::test_support::create_user_session(pool, 3_536_201, true).await;
            let user_id = session_user_id(pool, session).await;
            let app = sign_in(pool, &client, user_id).await;
            let apple = MockServer::start().await;
            let key = TestKey::generate("PRODKEY001");
            state.phone_push = ApplePush::for_tests(&apple.uri(), &apple.uri(), Some(&key), None);
            Self {
                pool: pool.clone(),
                state,
                client,
                session,
                user_id,
                app,
                apple,
            }
        }

        async fn phone(&self, n: u8, environment: AppleEnvironment) -> Uuid {
            add_phone(&self.pool, self.app.grant_id, &push_token(n), environment).await
        }

        async fn answer(&self, n: u8, status: u16, reason: &str) {
            Mock::given(path(format!("/3/device/{}", push_token(n))))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(serde_json::json!({ "reason": reason })),
                )
                .mount(&self.apple)
                .await;
        }

        async fn requests(&self) -> Vec<wiremock::Request> {
            self.apple.received_requests().await.unwrap()
        }

        async fn request(
            &self,
            session: Uuid,
            method: &str,
            uri: &str,
            form: String,
        ) -> axum::response::Response {
            let cookie = format!(
                "{}={}",
                crate::models::session::SESSION_COOKIE_NAME,
                signed_session_cookie(&self.state, session)
            );
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::COOKIE, cookie);
            if method == "POST" {
                request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            }
            crate::routes::routes(self.state.clone())
                .expect("asset router")
                .into_router()
                .oneshot(request.body(Body::from(form)).unwrap())
                .await
                .unwrap()
        }

        async fn page(&self, session: Uuid) -> String {
            body(
                self.request(session, "GET", "/admin/emails", String::new())
                    .await,
            )
            .await
        }

        /// The form field the page rendered for `session`.
        async fn csrf(&self, session: Uuid) -> String {
            let page = self.page(session).await;
            let token = page
                .split(r#"name="csrf" value=""#)
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .expect("csrf field");
            format!("csrf={token}")
        }

        async fn send_test(&self) -> axum::response::Response {
            let csrf = self.csrf(self.session).await;
            self.request(self.session, "POST", SEND, csrf).await
        }
    }

    async fn body(response: axum::response::Response) -> String {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn refreshed_phone_is_not_reported_removed(pool: PgPool) {
        let f = Fixture::new(&pool).await;
        let id = f.phone(1, Production).await;
        Mock::given(path(format!("/3/device/{}", push_token(1))))
            .respond_with(
                ResponseTemplate::new(410)
                    .set_body_json(serde_json::json!({"reason":"Unregistered"}))
                    .set_delay(std::time::Duration::from_secs(3)),
            )
            .mount(&f.apple)
            .await;
        let refresh = async {
            while f.requests().await.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(f.phone(1, Production).await, id);
        };
        let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(f.send_test(), refresh)
        })
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = body(response).await;
        assert!(phone_exists(&pool, id).await);
        assert!(page.contains("410 Unregistered"));
        assert!(!page.contains("phone removed"));
        assert!(page.contains("Your phones: 1"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_shows_apples_answers_and_removes_only_dead_phones(
        pool: PgPool,
    ) -> cja::Result<()> {
        let f = Fixture::new(&pool).await;
        sqlx::query(
            "INSERT INTO battlesnakes (user_id, name, url, created_at, deleted_at)
             VALUES ($1, 'Older', 'https://example.com', now() - interval '2 days', NULL),
                    ($1, 'Hobbs', 'https://example.com', now() - interval '1 day', NULL),
                    ($1, 'Deleted', 'https://example.com', now(), now())",
        )
        .bind(f.user_id)
        .execute(&pool)
        .await?;
        let snake = sqlx::query_scalar::<_, Uuid>(
            "SELECT battlesnake_id FROM battlesnakes WHERE name = 'Hobbs'",
        )
        .fetch_one(&pool)
        .await?;
        let accepted = f.phone(1, Production).await;
        let bad = f.phone(2, Production).await;
        let dead = f.phone(3, Production).await;
        let other_environment = f.phone(4, Sandbox).await;
        f.answer(1, 200, "").await;
        f.answer(2, 400, "BadDeviceToken").await;
        f.answer(3, 410, "Unregistered").await;

        let response = f.send_test().await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let page = body(response).await;
        for line in [
            "production: 200 accepted",
            "production: 400 BadDeviceToken",
            "production: 410 Unregistered, phone removed",
            "sandbox: not sent, no Apple push key for this environment",
            "Your phones: 3",
        ] {
            assert!(page.contains(line), "{line}");
        }
        for (phone_id, stays) in [
            (accepted, true),
            (bad, true),
            (dead, false),
            (other_environment, true),
        ] {
            assert_eq!(phone_exists(&pool, phone_id).await, stays);
        }

        let sent = f.requests().await;
        assert_eq!(sent.len(), 3);
        let payload: serde_json::Value = serde_json::from_slice(&sent[0].body)?;
        assert_eq!(
            payload["aps"]["alert"],
            serde_json::json!({
                "title": "Test: Hobbs is out",
                "body": "This is a test from the admin page.",
            })
        );
        assert_eq!(payload["kind"], "snake_matchmaking_paused");
        assert_eq!(payload["link"], format!("/battlesnakes/{snake}/profile"));
        for table_rows in [
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notifications"),
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_pushes"),
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs"),
        ] {
            assert_eq!(table_rows.fetch_one(&pool).await?, 0, "nothing is recorded");
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_needs_an_admin_and_the_forms_own_token(pool: PgPool) -> cja::Result<()> {
        let f = Fixture::new(&pool).await;
        let phone_id = f.phone(1, Production).await;
        // This answer would remove the phone.
        f.answer(1, 410, "Unregistered").await;
        let other_session: Uuid =
            sqlx::query_scalar("INSERT INTO sessions (user_id) VALUES ($1) RETURNING session_id")
                .bind(f.user_id)
                .fetch_one(&pool)
                .await?;
        let own = f.csrf(f.session).await;
        let foreign = f.csrf(other_session).await;
        assert_ne!(own, foreign);
        for form in [String::new(), "csrf=made-up".to_owned(), foreign] {
            let response = f.request(f.session, "POST", SEND, form.clone()).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{form}");
        }
        // Not an admin any more: even the right token doesn't help.
        sqlx::query("UPDATE users SET is_admin = false WHERE user_id = $1")
            .bind(f.user_id)
            .execute(&pool)
            .await?;
        let response = f.request(f.session, "POST", SEND, own.clone()).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(f.requests().await.is_empty());
        assert!(phone_exists(&pool, phone_id).await);

        // The same form works for the admin it was made for.
        sqlx::query("UPDATE users SET is_admin = true WHERE user_id = $1")
            .bind(f.user_id)
            .execute(&pool)
            .await?;
        let response = f.request(f.session, "POST", SEND, own).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(f.requests().await.len(), 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_button_needs_a_phone_with_a_key(pool: PgPool) -> cja::Result<()> {
        const DISABLED: &str = "disabled style=\"min-height:44px;font-size:16px;\">Send test";
        let f = Fixture::new(&pool).await;
        let page = f.page(f.session).await;
        assert!(page.contains("Apple push key, production: loaded"));
        assert!(page.contains("Apple push key, sandbox: missing"));
        assert!(page.contains("Your phones: 0"));
        assert!(page.contains(DISABLED));
        f.phone(1, Sandbox).await;
        assert!(f.page(f.session).await.contains(DISABLED));
        f.phone(2, Production).await;
        let page = f.page(f.session).await;
        assert!(page.contains("Your phones: 2"));
        assert!(page.contains("Send test") && !page.contains(DISABLED));
        Ok(())
    }

    /// Send the test and make `change` after the phones were chosen: the
    /// handler then loads the newest snake, and this holds that table.
    async fn send_with_change(
        f: &Fixture,
        change: impl Future<Output = cja::Result<()>>,
    ) -> cja::Result<String> {
        let csrf = f.csrf(f.session).await;
        let mut gate = f.pool.begin().await?;
        sqlx::query("LOCK TABLE battlesnakes IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *gate)
            .await?;
        let steer = async move {
            wait_for_blocked(&f.pool, "battlesnakes").await?;
            change.await?;
            gate.commit().await?;
            Ok::<_, cja::color_eyre::Report>(())
        };
        let (response, steered) = tokio::join!(f.request(f.session, "POST", SEND, csrf), steer);
        steered?;
        Ok(body(response).await)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_skips_phones_that_left_meanwhile(pool: PgPool) -> cja::Result<()> {
        const SKIPPED: &str = "production: not sent, this phone signed out or registered again";
        let f = Fixture::new(&pool).await;
        f.answer(1, 200, "").await;
        f.phone(1, Production).await;
        let page = send_with_change(&f, async { Ok(()) }).await?;
        assert!(
            page.contains("production: 200 accepted"),
            "the gate itself is harmless"
        );
        assert_eq!(f.requests().await.len(), 1);

        let other = create_user(&pool, 3_536_202, false).await;
        let other = sign_in(&pool, &f.client, other).await;
        let page = send_with_change(&f, async {
            add_phone(&pool, other.grant_id, &push_token(1), Production).await;
            Ok(())
        })
        .await?;
        assert!(page.contains(SKIPPED), "moved to another account");

        f.phone(1, Production).await;
        let page = send_with_change(&f, async {
            sqlx::query("UPDATE oauth_grants SET revoked_at = now() WHERE id = $1")
                .bind(f.app.grant_id)
                .execute(&pool)
                .await?;
            Ok(())
        })
        .await?;
        assert!(page.contains(SKIPPED), "signed out");
        assert_eq!(f.requests().await.len(), 1);
        Ok(())
    }
}
