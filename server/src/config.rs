//! Centralized configuration.
//!
//! [`AppConfig::from_env`] is the single place the running server reads
//! environment variables. Everything downstream — request handlers, jobs,
//! the boot sequence — takes values from the `AppConfig` held in
//! `AppState`, so nothing reaches for `std::env` deep in the process. This
//! keeps configuration discoverable in one struct and makes handlers
//! testable without touching global env.
//!
//! (The one exception is the `import-play` subcommand, which is a separate
//! one-shot entry point that exits before `AppState` is built.)

use std::time::Duration;

use cja::jobs::worker::{
    ConcurrencyTracker, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_MAX_RETRIES, IdlePollGate,
    JobWorkerConfig,
};

use crate::email::MailgunConfig;
use crate::github::auth::GitHubOAuthConfig;
use crate::moderation::Thresholds;
use crate::proxy_backend::ProxyBackend;

pub const LOCAL_BASE_URL: &str = "http://localhost:3000";
pub const ARENA_PUBLIC_BASE_URL: &str = "https://arena.battlesnake.com";

/// Default hosts routed to the legacy-engine read API
/// ([`AppConfig::engine_api_hosts`]).
pub const DEFAULT_ENGINE_API_HOSTS: &[&str] = &["engine.battlesnake.com"];
pub const DEFAULT_EXPORTER_HOSTS: &[&str] = &["exporter.battlesnake.com"];
pub const DEFAULT_MEDIA_HOSTS: &[&str] = &["media.battlesnake.com"];
const DEFAULT_MEDIA_BUCKET_ORIGIN: &str = "https://storage.googleapis.com/tf-media";
const DEFAULT_MEDIA_SEND_IDLE_SECS: u64 = 30;

/// Default hosts answered by the play.battlesnake.com redirect router
/// ([`AppConfig::play_redirect_hosts`]).
pub const DEFAULT_PLAY_REDIRECT_HOSTS: &[&str] = &["play.battlesnake.com"];

/// Default for [`JobConfig::shutdown_drain_secs`].
pub const DEFAULT_JOB_SHUTDOWN_DRAIN_SECS: u64 = 4;
/// Default for `ARENA_JOB_RECLAIM_WINDOW_SECS`: 240 seconds tolerates roughly 30-second
/// Neon/DB stalls across several heartbeat attempts while meeting the five-minute
/// dead-worker reclaim target; the window must be at least 3x the heartbeat.
pub const DEFAULT_JOB_RECLAIM_WINDOW_SECS: u64 = 240;

/// Background job worker tuning.
#[derive(Clone, Debug)]
pub struct JobConfig {
    pub poll_interval_ms: u64,
    /// `ARENA_JOB_HEARTBEAT_INTERVAL_SECS` defaults to cja's
    /// `DEFAULT_HEARTBEAT_INTERVAL` (30 seconds). Production sets neither lease
    /// env var, so the defaults apply there.
    pub heartbeat_interval_secs: u64,
    /// `ARENA_JOB_RECLAIM_WINDOW_SECS`: seconds since the last successful heartbeat
    /// before another worker may reclaim the job.
    pub reclaim_window_secs: u64,
    /// How long an in-flight job may keep running after a shutdown signal
    /// before it is dropped and its lock released. The bounded steps total
    /// 4 + 2 + 0.5 + 3 = 9.5 seconds at the default: job drain, exit grace
    /// ([`crate::SHUTDOWN_EXIT_GRACE`]), Eyes shutdown signal
    /// ([`crate::observability::EYES_HEARTBEAT_SHUTDOWN_TIMEOUT`]), and
    /// telemetry flush. Process exit also waits for cja's post-deadline
    /// `self.tasks.shutdown().await` join before Eyes shutdown, then for
    /// in-flight `spawn_blocking` work when the runtime drops after the flush.
    /// Neither wait is bounded; Cloud Run sends SIGKILL 10 seconds after SIGTERM.
    pub shutdown_drain_secs: u64,
    pub max_retries: i32,
    pub workers: usize,
    /// Maximum workers making periodic idle claims. Local enqueues wake parked workers.
    pub idle_pollers: usize,
}

impl JobConfig {
    pub fn worker_config(
        &self,
        job_drain: Duration,
        idle_poll_gate: IdlePollGate,
    ) -> JobWorkerConfig {
        JobWorkerConfig {
            heartbeat_interval: Duration::from_secs(self.heartbeat_interval_secs),
            reclaim_window: Duration::from_secs(self.reclaim_window_secs),
            shutdown_drain_timeout: job_drain,
            idle_poll_gate: Some(idle_poll_gate),
            // MUST be process-shared: a per-worker tracker would turn every
            // `Concurrency::PerProcess(n)` cap into n-per-worker (100
            // workers => 100 concurrent backups). `process_shared()` is a
            // `LazyLock` static, so constructing it here per call is safe.
            // `ConcurrencyTracker::isolated()` is for cja's tests only.
            type_concurrency: ConcurrencyTracker::process_shared(),
        }
    }
}

fn clamp_idle_pollers(requested: usize, workers: usize) -> usize {
    requested.clamp(1, workers.max(1))
}

fn validate_job_lease(job: &JobConfig) -> cja::Result<()> {
    let minimum_window = job.heartbeat_interval_secs.checked_mul(3);
    if job.heartbeat_interval_secs == 0
        || minimum_window.is_none_or(|minimum| job.reclaim_window_secs < minimum)
    {
        return Err(cja::color_eyre::eyre::eyre!(
            "Invalid ARENA_JOB_HEARTBEAT_INTERVAL_SECS={} and ARENA_JOB_RECLAIM_WINDOW_SECS={}: heartbeat must be nonzero and reclaim window at least three heartbeat intervals",
            job.heartbeat_interval_secs,
            job.reclaim_window_secs,
        ));
    }
    Ok(())
}

/// Eyes telemetry (<https://eyes.coreyja.com>) identifiers. Present only
/// when both `EYES_ORG_ID` and `EYES_APP_ID` are set to valid UUIDs.
#[derive(Clone)]
pub struct EyesConfig {
    pub org_id: uuid::Uuid,
    pub app_id: uuid::Uuid,
    /// `EYES_TOKEN`, the fallback when setec has no `arena/eyes/token`.
    /// Never printed — see the hand-written `Debug` below.
    pub token: Option<String>,
}

/// Hand-written so the env token is never printed. `AppConfig` derives
/// `Debug`, so a derived impl here would land the live ingest token in any
/// `{config:?}` — and this app's logs flow into Eyes' own event store.
/// Mirrors `EngineProxyConfig`'s `Debug` exactly.
impl std::fmt::Debug for EyesConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EyesConfig")
            .field("org_id", &self.org_id)
            .field("app_id", &self.app_id)
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

/// Content moderation via the TypeSafe (Jev) judgment API. Unset
/// `TYPESAFE_API_KEY` disables all Jev calls; only the offline
/// hard-block list still applies.
#[derive(Clone, Debug)]
pub struct ModerationConfig {
    pub api_key: Option<String>,
    pub endpoint: String,
    pub model: String,
    pub deadline_ms: u64,
    pub block_threshold: f64,
    pub noul_flag_threshold: f64,
    /// Probability at/above which a shout is suppressed (DEV-1297).
    pub shout_suppress_threshold: f64,
    /// Max distinct shout strings judged per game; the rest are suppressed
    /// unjudged rather than shown.
    pub shout_max_judged: i32,
}

impl Default for ModerationConfig {
    /// Inert defaults: no key, stock endpoint/model, provisional
    /// thresholds (see `docs/moderation-eval-results.md` and
    /// `docs/shout-moderation-eval-results.md`).
    fn default() -> Self {
        Self {
            api_key: None,
            endpoint: crate::moderation::jev::ENDPOINT.to_string(),
            model: "jev-latest".to_string(),
            deadline_ms: 1500,
            block_threshold: Thresholds::default().block_threshold,
            noul_flag_threshold: Thresholds::default().noul_flag_threshold,
            shout_suppress_threshold: crate::moderation::shouts::ShoutScreeningParams::default()
                .suppress_threshold,
            shout_max_judged: crate::moderation::shouts::ShoutScreeningParams::default().max_judged
                as i32,
        }
    }
}

/// Which long-running components to start. Driven by `<FEATURE>_DISABLED`
/// env vars (a feature is on unless explicitly disabled).
#[derive(Clone, Copy, Debug)]
pub struct FeatureFlags {
    pub server: bool,
    pub jobs: bool,
    pub cron: bool,
}

pub const US_EAST_PROXY_URL: &str = "https://tf-engine-proxy-us-east4-7yjsrlddxa-uk.a.run.app";
pub const EUROPE_PROXY_URL: &str = "https://tf-engine-proxy-europe-west4-7yjsrlddxa-ez.a.run.app";

#[derive(Clone)]
pub struct EngineProxyConfig {
    pub token: Option<String>,
    pub us_east4_url: String,
    pub europe_west4_url: String,
    /// AWS backends (DEV-3550). Unset means the backend is never used.
    pub aws_us_east_1_url: Option<String>,
    pub aws_eu_central_1_url: Option<String>,
}

impl EngineProxyConfig {
    /// Where to send a backend's requests. Only the Cloud Run backends always
    /// have a URL.
    pub fn url_for(&self, backend: ProxyBackend) -> Option<&str> {
        match backend {
            ProxyBackend::CloudRunUsEast4 => Some(&self.us_east4_url),
            ProxyBackend::CloudRunEuropeWest4 => Some(&self.europe_west4_url),
            ProxyBackend::AwsUsEast1 => self.aws_us_east_1_url.as_deref(),
            ProxyBackend::AwsEuCentral1 => self.aws_eu_central_1_url.as_deref(),
        }
    }
}

impl std::fmt::Debug for EngineProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineProxyConfig")
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .field("us_east4_url", &self.us_east4_url)
            .field("europe_west4_url", &self.europe_west4_url)
            .field("aws_us_east_1_url", &self.aws_us_east_1_url)
            .field("aws_eu_central_1_url", &self.aws_eu_central_1_url)
            .finish()
    }
}

impl Default for EngineProxyConfig {
    fn default() -> Self {
        Self {
            token: None,
            us_east4_url: US_EAST_PROXY_URL.to_string(),
            europe_west4_url: EUROPE_PROXY_URL.to_string(),
            aws_us_east_1_url: None,
            aws_eu_central_1_url: None,
        }
    }
}

/// `env` looks up a variable by name: [`optional_env`], except in tests.
fn proxy_config(env: impl Fn(&str) -> Option<String>) -> cja::Result<EngineProxyConfig> {
    let url = |name: &str| {
        env(name)
            .map(|value| normalize_proxy_url(name, &value))
            .transpose()
    };
    Ok(EngineProxyConfig {
        token: env("ENGINE_PROXY_AUTH_TOKEN"),
        us_east4_url: url("ENGINE_PROXY_US_EAST4_URL")?
            .unwrap_or_else(|| US_EAST_PROXY_URL.to_string()),
        europe_west4_url: url("ENGINE_PROXY_EUROPE_WEST4_URL")?
            .unwrap_or_else(|| EUROPE_PROXY_URL.to_string()),
        aws_us_east_1_url: url("ENGINE_PROXY_AWS_US_EAST_1_URL")?,
        aws_eu_central_1_url: url("ENGINE_PROXY_AWS_EU_CENTRAL_1_URL")?,
    })
}

/// Reject anything but an http(s) URL, and drop trailing slashes.
fn normalize_proxy_url(name: &str, value: &str) -> cja::Result<String> {
    let url = url::Url::parse(value).map_err(|_| cja::color_eyre::eyre::eyre!("Invalid {name}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(cja::color_eyre::eyre::eyre!("Invalid {name}"));
    }
    Ok(value.trim_end_matches('/').to_string())
}

/// All resolved configuration, read once at boot.
#[derive(Clone, Debug)]
pub struct AppConfig {
    // Core
    pub database_url: String,
    pub pg_max_connections: u32,
    pub play_grant_reconcile_interval_secs: u64,
    /// Arms the play.battlesnake.com shutdown notice emails
    /// (`PLAY_SHUTDOWN_NOTICES_ENABLED=true`). Off by default: deploying the
    /// code sends nothing, and setting it back to false stops sending at
    /// the next batch.
    pub play_shutdown_notices_enabled: bool,
    /// Public base URL, used to build the board-viewer iframe `engine=` param.
    pub base_url: String,
    /// Host values routed to the legacy-engine read API (env `ENGINE_API_HOSTS`,
    /// comma-separated; unset/empty = default; set `disabled.invalid` to disable).
    pub engine_api_hosts: Vec<String>,
    /// EXPORTER_HOSTS unset or "" selects the default, " , " disables dispatch,
    /// and disabled.invalid replaces the public host.
    pub exporter_hosts: Vec<String>,
    /// Host values whose requests are redirected from old play.battlesnake.com
    /// paths to this site (env `PLAY_REDIRECT_HOSTS`, same format and kill
    /// switch as `ENGINE_API_HOSTS`). Never contains `base_url`'s host.
    pub play_redirect_hosts: Vec<String>,
    /// Unset or empty `MEDIA_HOSTS` uses `DEFAULT_MEDIA_HOSTS`. " , " disables it,
    /// and "disabled.invalid" replaces the default host.
    pub media_hosts: Vec<String>,
    pub media_bucket_origin: String,
    pub media_send_idle_secs: u64,

    // Optional services
    pub gcs_bucket: Option<String>,
    pub github: Option<GitHubOAuthConfig>,
    pub mailgun: Option<MailgunConfig>,
    /// Content moderation (Jev). Always present; inert without a key.
    pub moderation: ModerationConfig,
    pub engine_proxy: EngineProxyConfig,

    // Rate limiting
    /// Max games an account may create within the sliding window (shared
    /// across the web flow and the API).
    pub game_creation_rate_limit: i64,
    /// Length of the game-creation sliding window, in minutes.
    pub game_creation_rate_limit_window_minutes: i32,
    /// Request rate limits (DEV-2972, `rate_limit.rs`). On by default;
    /// `RATE_LIMITS_ENABLED=false` is the kill switch.
    pub rate_limits_enabled: bool,
    /// Trailing `X-Forwarded-For` entries added by our own proxies (the
    /// Google load balancer appends its IP after the client's), skipped to
    /// find the client IP. Bump it if a proxy is added in front of the LB.
    pub rate_limit_trusted_proxy_hops: usize,
    /// Consecutive failed health probes before the sweeper pulls an entry
    /// from that leaderboard's matchmaking (BS-3534, DEV-1515).
    pub snake_health_failure_threshold: i32,
    /// Consecutive healthy probes of a health-paused entry before the
    /// sweeper puts it back into matchmaking on its own.
    pub snake_health_recovery_threshold: i32,
    /// Max age (from `created_at`) a non-tournament game may sit in
    /// `waiting`/`running` before the stuck-game sweeper marks it `failed`.
    /// Env `STUCK_GAME_MAX_AGE_HOURS`, default 2h, clamped to >= 1.
    pub stuck_game_max_age_hours: i32,
    /// Days to retain `turns`/`snake_turns` rows for archived native games
    /// before pruning (DEV-1981). Env `ARENA_TURN_RETENTION_DAYS`, default
    /// 30, clamped to >= 1. Large values effectively disable pruning.
    pub turn_retention_days: i32,
    /// Maximum wait before a ladder game may overlap other game sources.
    pub ladder_start_deadline_secs: i64,

    /// Max transactional emails one recipient address may receive per hour,
    /// across all purposes (BS-7e38). Play's safety net against logic bugs
    /// and user-triggerable email abuse.
    pub email_per_recipient_hourly_limit: i64,
    /// Global hourly budget for each of signup and recovery starts. Postgres
    /// enforces this across instances even if XFF cannot be trusted.
    pub signup_global_max_per_hour: i64,

    /// Seconds after a notification was recorded in which its phone message
    /// may still be sent. Env `PHONE_PUSH_MAX_AGE_SECS`, default and maximum
    /// 6 hours: older news about a snake isn't useful (DEV-3536).
    pub phone_push_max_age_secs: i64,
    /// Which OAuth client (`oauth_clients.public_client_id`) is the
    /// Battlesnake app. Env `BATTLESNAKE_APP_CLIENT_ID`. Only its tokens may
    /// use the phone endpoints; unset refuses everyone.
    pub app_oauth_client_id: Option<String>,

    // Runtime / telemetry
    pub tokio_worker_multiplier: usize,

    /// TTL for the anonymous-homepage feed cache, in seconds. 0 disables
    /// caching (e2e sets this so seeded data shows up immediately).
    pub home_feed_cache_secs: u64,
    /// TTL for public aggregate stats, in seconds. Zero disables caching.
    pub stats_cache_secs: u64,
    /// Soft cap on cached archive bytes (raw JSON text) the archive cache
    /// retains for serving archived games. Env `ARCHIVE_CACHE_MAX_BYTES`;
    /// 0 disables caching.
    pub archive_cache_max_bytes: usize,
    pub exporter_render_concurrency: usize,
    pub exporter_render_queue: usize,
    pub exporter_cache_ttl_secs: u64,
    pub gcp_logging: bool,
    pub gcp_project_id: Option<String>,
    /// `ARENA_STDOUT_LOG`: extra `EnvFilter` directives for the JSON stdout
    /// layer only (`GCP_LOGGING` path), e.g. `warn` or `off`. `RUST_LOG`
    /// governs all sinks. Unset leaves stdout at `RUST_LOG`.
    pub stdout_log: Option<String>,
    /// Eyes telemetry, enabled when `EYES_ORG_ID` + `EYES_APP_ID` are set.
    pub eyes: Option<EyesConfig>,

    /// House snakes for the weekly highlights digest (DEV-1993): whose
    /// snakes are never headlined. Env `HIGHLIGHTS_HOUSE_OWNERS`,
    /// comma-separated `users.username`; default `byte-the-bot`.
    pub highlights_house_owners: Vec<String>,
    /// Env `HIGHLIGHTS_HOUSE_SNAKE_NAMES`, comma-separated
    /// `battlesnakes.name`; default `Bombastic Bob`.
    pub highlights_house_snake_names: Vec<String>,

    pub job: JobConfig,
    pub features: FeatureFlags,
}

impl AppConfig {
    /// House-snake config for the weekly highlights digest (DEV-1993).
    pub fn highlights_house(&self) -> crate::highlights::types::HouseSnakeConfig {
        crate::highlights::types::HouseSnakeConfig {
            owners: self.highlights_house_owners.clone(),
            snake_names: self.highlights_house_snake_names.clone(),
        }
    }
}

fn parse_env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// Comma-separated env list; empty entries ignored. Falls back to
/// `default` when unset or entirely empty.
fn csv_env(name: &str, default: Vec<String>) -> Vec<String> {
    let parsed: Vec<String> = std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect();
    if parsed.is_empty() { default } else { parsed }
}

fn ladder_start_deadline(value: Option<&str>) -> i64 {
    value
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(480)
        .max(1)
}

const PHONE_PUSH_MAX_AGE_SECS: i64 = 21_600;

/// The limit can be lowered but never raised.
fn clamp_phone_push_max_age(requested: i64) -> i64 {
    requested.clamp(60, PHONE_PUSH_MAX_AGE_SECS)
}

/// A feature is enabled unless `<FEATURE>_DISABLED` is exactly `"true"`.
fn feature_enabled(feature: &str) -> bool {
    std::env::var(format!("{feature}_DISABLED")).as_deref() != Ok("true")
}

/// An optional string setting: `None` when unset OR empty. Treating an
/// empty value as "not configured" is intentional — an empty engine URL,
/// bucket, or credential was never usable, so it disables the feature
/// rather than half-enabling it.
fn optional_env(name: &str) -> Option<String> {
    non_empty(std::env::var(name).ok())
}

/// The empty-string → `None` rule, pure so it's testable without touching
/// process env.
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

fn resolve_base_url(configured: Option<String>, gcp_logging: bool) -> String {
    non_empty(configured).unwrap_or_else(|| {
        if gcp_logging {
            ARENA_PUBLIC_BASE_URL
        } else {
            LOCAL_BASE_URL
        }
        .to_string()
    })
}

/// Pure parser for a host-list env var (`ENGINE_API_HOSTS`,
/// `PLAY_REDIRECT_HOSTS`): `None`/empty → `default`; split, trim, lowercase,
/// drop empty segments (`" , "` → routing disabled, an acceptable kill switch
/// alongside `disabled.invalid`).
fn parse_hosts(raw: Option<String>, default: &[&str]) -> Vec<String> {
    non_empty(raw)
        .unwrap_or_else(|| default.join(","))
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_engine_api_hosts(raw: Option<String>) -> Vec<String> {
    parse_hosts(raw, DEFAULT_ENGINE_API_HOSTS)
}

fn engine_api_hosts_from_env() -> Vec<String> {
    parse_engine_api_hosts(std::env::var("ENGINE_API_HOSTS").ok())
}

fn parse_play_redirect_hosts(raw: Option<String>) -> Vec<String> {
    parse_hosts(raw, DEFAULT_PLAY_REDIRECT_HOSTS)
}

/// Refuse to boot when this site's own host is a play-redirect host: every
/// request would redirect to `base_url`, which would redirect again, forever.
fn check_play_redirect_hosts(base_url: &str, play_hosts: &[String]) -> cja::Result<()> {
    let Some(host) = url::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
    else {
        return Ok(());
    };
    let host = host.trim_end_matches('.');
    if play_hosts
        .iter()
        .any(|play| play.trim_end_matches('.') == host)
    {
        return Err(cja::color_eyre::eyre::eyre!(
            "BASE_URL host {host} is listed in PLAY_REDIRECT_HOSTS; that would redirect to itself forever"
        ));
    }
    Ok(())
}

impl AppConfig {
    /// Read all configuration from the environment. `DATABASE_URL` is the
    /// only hard requirement; everything else has a default or is optional.
    pub fn from_env() -> cja::Result<Self> {
        let database_url = std::env::var("DATABASE_URL")
            .map_err(|_| cja::color_eyre::eyre::eyre!("DATABASE_URL must be set"))?;
        let gcp_logging = std::env::var("GCP_LOGGING").is_ok();

        let workers = parse_env::<usize>("ARENA_JOB_WORKERS", 1).max(1);
        let job = JobConfig {
            poll_interval_ms: parse_env("ARENA_JOB_POLL_INTERVAL_MS", 60_000),
            heartbeat_interval_secs: parse_env(
                "ARENA_JOB_HEARTBEAT_INTERVAL_SECS",
                DEFAULT_HEARTBEAT_INTERVAL.as_secs(),
            ),
            reclaim_window_secs: parse_env(
                "ARENA_JOB_RECLAIM_WINDOW_SECS",
                DEFAULT_JOB_RECLAIM_WINDOW_SECS,
            ),
            shutdown_drain_secs: parse_env(
                "ARENA_JOB_SHUTDOWN_DRAIN_SECS",
                DEFAULT_JOB_SHUTDOWN_DRAIN_SECS,
            ),
            max_retries: parse_env("ARENA_JOB_MAX_RETRIES", DEFAULT_MAX_RETRIES),
            workers,
            idle_pollers: clamp_idle_pollers(parse_env("ARENA_JOB_IDLE_POLLERS", 2), workers),
        };
        validate_job_lease(&job)?;

        let base_url = resolve_base_url(optional_env("BASE_URL"), gcp_logging);
        let play_redirect_hosts =
            parse_play_redirect_hosts(std::env::var("PLAY_REDIRECT_HOSTS").ok());
        check_play_redirect_hosts(&base_url, &play_redirect_hosts)?;

        let exporter_render_concurrency = parse_env("EXPORTER_RENDER_CONCURRENCY", 4usize);
        let exporter_render_queue = parse_env("EXPORTER_RENDER_QUEUE", 40usize);
        let exporter_cache_ttl_secs = parse_env("EXPORTER_CACHE_TTL_SECS", 604800u64);
        if exporter_render_concurrency == 0
            || exporter_cache_ttl_secs == 0
            || exporter_render_concurrency
                .checked_add(exporter_render_queue)
                .is_none_or(|n| n > tokio::sync::Semaphore::MAX_PERMITS)
        {
            return Err(cja::color_eyre::eyre::eyre!("Invalid exporter limits"));
        }
        Ok(Self {
            exporter_render_concurrency,
            exporter_render_queue,
            exporter_cache_ttl_secs,
            database_url,
            pg_max_connections: parse_env("ARENA_PG_MAX_CONNECTIONS", 5),
            play_grant_reconcile_interval_secs: parse_env(
                "PLAY_GRANT_RECONCILE_INTERVAL_SECS",
                3600,
            )
            .max(1),
            play_shutdown_notices_enabled: parse_env("PLAY_SHUTDOWN_NOTICES_ENABLED", false),
            base_url,
            engine_api_hosts: engine_api_hosts_from_env(),
            exporter_hosts: parse_hosts(
                std::env::var("EXPORTER_HOSTS").ok(),
                DEFAULT_EXPORTER_HOSTS,
            ),
            play_redirect_hosts,
            media_hosts: parse_hosts(std::env::var("MEDIA_HOSTS").ok(), DEFAULT_MEDIA_HOSTS),
            media_bucket_origin: std::env::var("MEDIA_BUCKET_ORIGIN")
                .unwrap_or_else(|_| DEFAULT_MEDIA_BUCKET_ORIGIN.to_owned()),
            media_send_idle_secs: parse_env("MEDIA_SEND_IDLE_SECS", DEFAULT_MEDIA_SEND_IDLE_SECS),

            gcs_bucket: optional_env("GCS_BUCKET"),
            github: github_config_from_env(),
            mailgun: mailgun_config_from_env(),
            moderation: moderation_config_from_env(),
            engine_proxy: proxy_config(optional_env)?,

            // Limit 0 is a deliberate "block all game creation" switch; a
            // zero or negative WINDOW, though, would silently disable the
            // limit (nothing is ever "within" an empty window), so clamp it.
            game_creation_rate_limit: parse_env("GAME_CREATION_RATE_LIMIT", 40),
            game_creation_rate_limit_window_minutes: parse_env(
                "GAME_CREATION_RATE_LIMIT_WINDOW_MINUTES",
                10,
            )
            .max(1),
            rate_limits_enabled: parse_env("RATE_LIMITS_ENABLED", true),
            rate_limit_trusted_proxy_hops: parse_env("RATE_LIMIT_TRUSTED_PROXY_HOPS", 1),
            snake_health_failure_threshold: parse_env("SNAKE_HEALTH_FAILURE_THRESHOLD", 3).max(1),
            snake_health_recovery_threshold: parse_env("SNAKE_HEALTH_RECOVERY_THRESHOLD", 2).max(1),
            stuck_game_max_age_hours: parse_env("STUCK_GAME_MAX_AGE_HOURS", 2).max(1),
            turn_retention_days: parse_env("ARENA_TURN_RETENTION_DAYS", 30).max(1),
            ladder_start_deadline_secs: ladder_start_deadline(
                std::env::var("LADDER_START_DEADLINE_SECS").ok().as_deref(),
            ),
            signup_global_max_per_hour: parse_env("SIGNUP_GLOBAL_MAX_PER_HOUR", 600).max(1),
            email_per_recipient_hourly_limit: parse_env("EMAIL_PER_RECIPIENT_HOURLY_LIMIT", 5)
                .max(1),
            phone_push_max_age_secs: clamp_phone_push_max_age(parse_env(
                "PHONE_PUSH_MAX_AGE_SECS",
                PHONE_PUSH_MAX_AGE_SECS,
            )),
            app_oauth_client_id: optional_env("BATTLESNAKE_APP_CLIENT_ID"),

            tokio_worker_multiplier: parse_env("ARENA_TOKIO_WORKER_MULTIPLIER", 2),
            home_feed_cache_secs: parse_env("HOME_FEED_CACHE_SECS", 30),
            stats_cache_secs: parse_env("STATS_CACHE_SECS", 900),
            archive_cache_max_bytes: parse_env(
                "ARCHIVE_CACHE_MAX_BYTES",
                crate::archive::DEFAULT_ARCHIVE_CACHE_MAX_BYTES,
            ),
            gcp_logging,
            gcp_project_id: optional_env("GCP_PROJECT_ID"),
            stdout_log: optional_env("ARENA_STDOUT_LOG"),
            eyes: eyes_config_from_env()?,
            highlights_house_owners: csv_env(
                "HIGHLIGHTS_HOUSE_OWNERS",
                vec!["byte-the-bot".to_string()],
            ),
            highlights_house_snake_names: csv_env(
                "HIGHLIGHTS_HOUSE_SNAKE_NAMES",
                vec!["Bombastic Bob".to_string()],
            ),

            job,
            features: FeatureFlags {
                server: feature_enabled("SERVER"),
                jobs: feature_enabled("JOBS"),
                cron: feature_enabled("CRON"),
            },
        })
    }
}

#[cfg(test)]
impl AppConfig {
    /// Inert config for tests: no external services, sensible defaults.
    pub fn test_default() -> Self {
        Self {
            database_url: String::new(),
            pg_max_connections: 5,
            play_grant_reconcile_interval_secs: 3600,
            play_shutdown_notices_enabled: false,
            base_url: LOCAL_BASE_URL.to_string(),
            exporter_hosts: parse_hosts(None, DEFAULT_EXPORTER_HOSTS),
            engine_api_hosts: DEFAULT_ENGINE_API_HOSTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            media_hosts: parse_hosts(None, DEFAULT_MEDIA_HOSTS),
            media_bucket_origin: DEFAULT_MEDIA_BUCKET_ORIGIN.to_owned(),
            media_send_idle_secs: DEFAULT_MEDIA_SEND_IDLE_SECS,
            play_redirect_hosts: DEFAULT_PLAY_REDIRECT_HOSTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            gcs_bucket: None,
            github: None,
            mailgun: None,
            moderation: ModerationConfig::default(),
            engine_proxy: EngineProxyConfig::default(),
            game_creation_rate_limit: 40,
            game_creation_rate_limit_window_minutes: 10,
            rate_limits_enabled: true,
            rate_limit_trusted_proxy_hops: 1,
            snake_health_failure_threshold: 3,
            snake_health_recovery_threshold: 2,
            stuck_game_max_age_hours: 2,
            turn_retention_days: 30,
            ladder_start_deadline_secs: 480,
            email_per_recipient_hourly_limit: 5,
            signup_global_max_per_hour: 600,
            phone_push_max_age_secs: 21_600,
            app_oauth_client_id: None,
            home_feed_cache_secs: 0,
            stats_cache_secs: 0,
            exporter_render_concurrency: 4,
            exporter_render_queue: 40,
            exporter_cache_ttl_secs: 604800,
            archive_cache_max_bytes: crate::archive::DEFAULT_ARCHIVE_CACHE_MAX_BYTES,
            tokio_worker_multiplier: 2,
            gcp_logging: false,
            gcp_project_id: None,
            stdout_log: None,
            eyes: None,
            highlights_house_owners: vec!["byte-the-bot".to_string()],
            highlights_house_snake_names: vec!["Bombastic Bob".to_string()],
            job: JobConfig {
                poll_interval_ms: 60_000,
                heartbeat_interval_secs: DEFAULT_HEARTBEAT_INTERVAL.as_secs(),
                reclaim_window_secs: DEFAULT_JOB_RECLAIM_WINDOW_SECS,
                shutdown_drain_secs: DEFAULT_JOB_SHUTDOWN_DRAIN_SECS,
                max_retries: DEFAULT_MAX_RETRIES,
                workers: 1,
                idle_pollers: 1,
            },
            features: FeatureFlags {
                server: true,
                jobs: true,
                cron: true,
            },
        }
    }
}

/// Build the GitHub OAuth config, or `None` if the required credentials
/// aren't set (auth is then disabled). The URL fields are overridable so
/// tests can point at a mock OAuth server.
fn github_config_from_env() -> Option<GitHubOAuthConfig> {
    let client_id = optional_env("GITHUB_CLIENT_ID")?;
    let client_secret = optional_env("GITHUB_CLIENT_SECRET")?;
    let redirect_uri = optional_env("GITHUB_REDIRECT_URI")?;

    Some(GitHubOAuthConfig {
        client_id,
        client_secret,
        redirect_uri,
        oauth_url: std::env::var("GITHUB_OAUTH_URL")
            .unwrap_or_else(|_| "https://github.com/login/oauth/authorize".to_string()),
        token_url: std::env::var("GITHUB_TOKEN_URL")
            .unwrap_or_else(|_| "https://github.com/login/oauth/access_token".to_string()),
        api_url: std::env::var("GITHUB_API_URL")
            .unwrap_or_else(|_| "https://api.github.com".to_string()),
    })
}

/// Build the Eyes telemetry config. `None` when neither ID is set (Eyes is
/// simply off); a lone half-configured ID logs a note and stays off; an
/// invalid UUID is a hard error so a typo doesn't silently drop telemetry.
fn eyes_config_from_env() -> cja::Result<Option<EyesConfig>> {
    match (optional_env("EYES_ORG_ID"), optional_env("EYES_APP_ID")) {
        (Some(org_id), Some(app_id)) => {
            let org_id = uuid::Uuid::parse_str(&org_id)
                .map_err(|e| cja::color_eyre::eyre::eyre!("Invalid EYES_ORG_ID {org_id:?}: {e}"))?;
            let app_id = uuid::Uuid::parse_str(&app_id)
                .map_err(|e| cja::color_eyre::eyre::eyre!("Invalid EYES_APP_ID {app_id:?}: {e}"))?;
            Ok(Some(EyesConfig {
                org_id,
                app_id,
                token: optional_env("EYES_TOKEN"),
            }))
        }
        (None, None) => Ok(None),
        (Some(_), None) => {
            eprintln!("Skipping Eyes: EYES_ORG_ID set but EYES_APP_ID missing");
            Ok(None)
        }
        (None, Some(_)) => {
            eprintln!("Skipping Eyes: EYES_APP_ID set but EYES_ORG_ID missing");
            Ok(None)
        }
    }
}

/// Build the moderation config. The key uses `optional_env` semantics
/// (unset or empty → `None` → judge disabled); everything else falls back
/// to the [`ModerationConfig::default`] values.
fn moderation_config_from_env() -> ModerationConfig {
    let defaults = ModerationConfig::default();
    ModerationConfig {
        api_key: optional_env("TYPESAFE_API_KEY"),
        endpoint: std::env::var("MODERATION_JEV_URL").unwrap_or(defaults.endpoint),
        model: std::env::var("TYPESAFE_MODEL").unwrap_or(defaults.model),
        deadline_ms: parse_env("MODERATION_DEADLINE_MS", defaults.deadline_ms),
        block_threshold: parse_env("MODERATION_BLOCK_THRESHOLD", defaults.block_threshold),
        noul_flag_threshold: parse_env(
            "MODERATION_NOUL_FLAG_THRESHOLD",
            defaults.noul_flag_threshold,
        ),
        shout_suppress_threshold: parse_env(
            "MODERATION_SHOUT_SUPPRESS_THRESHOLD",
            defaults.shout_suppress_threshold,
        ),
        shout_max_judged: parse_env("MODERATION_SHOUT_MAX_JUDGED", defaults.shout_max_judged)
            .max(1),
    }
}

/// Build the Mailgun config, or `None` when `MAILGUN_API_KEY` is unset
/// (email then no-ops). Other fields fall back to defaults.
fn mailgun_config_from_env() -> Option<MailgunConfig> {
    let api_key = optional_env("MAILGUN_API_KEY")?;
    Some(MailgunConfig {
        api_key,
        domain: std::env::var("MAILGUN_DOMAIN")
            .unwrap_or_else(|_| "mg.battlesnake.com".to_string()),
        from: std::env::var("MAILGUN_FROM")
            .unwrap_or_else(|_| "Battlesnake <reply@battlesnake.com>".to_string()),
        base_url: std::env::var("MAILGUN_BASE_URL")
            .unwrap_or_else(|_| "https://api.mailgun.net".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_lease_defaults_are_30_and_240_seconds() {
        let job = AppConfig::test_default().job;
        assert_eq!(job.heartbeat_interval_secs, 30);
        assert_eq!(job.reclaim_window_secs, 240);
        validate_job_lease(&job).unwrap();
    }

    #[test]
    fn turn_retention_defaults_to_30_days() {
        assert_eq!(AppConfig::test_default().turn_retention_days, 30);
    }

    #[test]
    fn job_lease_accepts_valid_nondefault_pair() {
        let mut job = AppConfig::test_default().job;
        job.heartbeat_interval_secs = 10;
        job.reclaim_window_secs = 45;
        validate_job_lease(&job).unwrap();
    }

    #[test]
    fn job_lease_rejects_zero_heartbeat() {
        let mut job = AppConfig::test_default().job;
        job.heartbeat_interval_secs = 0;
        assert!(validate_job_lease(&job).is_err());
    }

    #[test]
    fn job_lease_rejects_short_window() {
        let mut job = AppConfig::test_default().job;
        job.reclaim_window_secs = 89;
        let error = validate_job_lease(&job).unwrap_err().to_string();
        assert!(error.contains("ARENA_JOB_HEARTBEAT_INTERVAL_SECS=30"));
        assert!(error.contains("ARENA_JOB_RECLAIM_WINDOW_SECS=89"));
    }

    #[test]
    fn job_lease_rejects_heartbeat_overflow() {
        let mut job = AppConfig::test_default().job;
        job.heartbeat_interval_secs = u64::MAX;
        job.reclaim_window_secs = u64::MAX;
        assert!(validate_job_lease(&job).is_err());
    }

    #[test]
    fn parse_env_falls_back_on_unset_and_unparseable() {
        // These names are deliberately never set in the test environment.
        assert_eq!(parse_env::<u32>("ARENA_TEST_DEFINITELY_UNSET_U32", 5), 5);
        // Parsing is via FromStr; a non-numeric value can't be injected
        // without touching global env, so cover the unset (None) path here
        // and the parse path via the typed defaults below.
        assert_eq!(parse_env::<u64>("ARENA_TEST_ALSO_UNSET", 60_000), 60_000);
    }

    #[test]
    fn optional_env_maps_empty_and_unset_to_none() {
        assert_eq!(optional_env("ARENA_TEST_UNSET_OPTIONAL"), None);
        // The empty-string → None rule the reviewers scrutinized, locked in:
        assert_eq!(non_empty(None), None);
        assert_eq!(non_empty(Some(String::new())), None);
        assert_eq!(non_empty(Some("x".to_string())), Some("x".to_string()));
    }

    #[test]
    fn base_url_resolution_honors_explicit_values_and_environment_defaults() {
        for gcp_logging in [false, true] {
            assert_eq!(
                resolve_base_url(Some("https://example.com".to_string()), gcp_logging),
                "https://example.com"
            );
        }
        assert_eq!(resolve_base_url(None, false), LOCAL_BASE_URL);
        assert_eq!(resolve_base_url(None, true), ARENA_PUBLIC_BASE_URL);
        assert_eq!(resolve_base_url(Some(String::new()), false), LOCAL_BASE_URL);
        assert_eq!(
            resolve_base_url(Some(String::new()), true),
            ARENA_PUBLIC_BASE_URL
        );
    }

    #[test]
    fn feature_flag_semantics() {
        // Only the exact string "true" disables a feature; everything else
        // (including unset, "TRUE", "1", "") leaves it enabled. The unset
        // case is what runs here; the value cases are asserted via the
        // pure predicate below to avoid global env mutation.
        assert!(feature_enabled("ARENA_TEST_UNSET_FEATURE"));
    }

    /// Pure mirror of `feature_enabled`'s predicate, so the exact-"true"
    /// rule is covered for every value without touching process env.
    fn is_enabled_for(value: Option<&str>) -> bool {
        value != Some("true")
    }

    #[test]
    fn only_exact_true_disables() {
        assert!(!is_enabled_for(Some("true")));
        assert!(is_enabled_for(Some("TRUE")));
        assert!(is_enabled_for(Some("1")));
        assert!(is_enabled_for(Some("")));
        assert!(is_enabled_for(Some("false")));
        assert!(is_enabled_for(None));
    }

    #[test]
    fn test_default_disables_external_services() {
        let c = AppConfig::test_default();
        assert!(c.github.is_none());
        assert!(c.mailgun.is_none());
        assert!(c.gcs_bucket.is_none());
        assert!(c.gcp_project_id.is_none());
        assert_eq!(c.job.workers, 1);
        assert_eq!(c.job.idle_pollers, 1);
        assert_eq!(c.stuck_game_max_age_hours, 2);
        assert_eq!(c.ladder_start_deadline_secs, 480);
        assert_eq!(c.job.poll_interval_ms, 60_000);
        assert_eq!(c.pg_max_connections, 5);
        assert_eq!(
            c.archive_cache_max_bytes,
            crate::archive::DEFAULT_ARCHIVE_CACHE_MAX_BYTES
        );
        assert_eq!(c.engine_api_hosts, vec!["engine.battlesnake.com"]);
        assert!(c.features.server && c.features.jobs && c.features.cron);
    }

    #[test]
    fn exporter_defaults() {
        let config = AppConfig::test_default();
        assert_eq!(
            (
                config.exporter_render_concurrency,
                config.exporter_render_queue,
                config.exporter_cache_ttl_secs
            ),
            (4, 40, 604800)
        );
        assert_eq!(
            DEFAULT_EXPORTER_HOSTS,
            [["exporter", "battlesnake", "com"].join(".")]
        );
        for raw in [None, Some("")] {
            assert_eq!(
                parse_hosts(raw.map(String::from), DEFAULT_EXPORTER_HOSTS),
                DEFAULT_EXPORTER_HOSTS
            );
        }
        for raw in [",", " , ", " "] {
            assert!(parse_hosts(Some(raw.into()), DEFAULT_EXPORTER_HOSTS).is_empty());
        }
        for raw in ["disabled.invalid", " A , b "] {
            assert_eq!(
                parse_hosts(Some(raw.into()), DEFAULT_EXPORTER_HOSTS),
                raw.split(',')
                    .map(|v| v.trim().to_lowercase())
                    .collect::<Vec<_>>()
            );
        }
    }
    #[test]
    fn parse_engine_api_hosts_semantics() {
        let default = vec!["engine.battlesnake.com".to_string()];
        // Unset or empty → the default list.
        assert_eq!(parse_engine_api_hosts(None), default);
        assert_eq!(parse_engine_api_hosts(Some(String::new())), default);
        // All-separator garbage → empty list → host routing disabled.
        assert_eq!(
            parse_engine_api_hosts(Some(" , ".to_string())),
            Vec::<String>::new()
        );
        // Trim + lowercase, multiple hosts, empty segments dropped.
        assert_eq!(
            parse_engine_api_hosts(Some(
                " Engine.Battlesnake.COM , engine2.example ".to_string()
            )),
            vec![
                "engine.battlesnake.com".to_string(),
                "engine2.example".to_string()
            ]
        );
        // Kill switch: a reserved TLD that can never arrive as a real Host.
        assert_eq!(
            parse_engine_api_hosts(Some("disabled.invalid".to_string())),
            vec!["disabled.invalid".to_string()]
        );
    }

    #[test]
    fn media_hosts() {
        let parse = |raw: Option<&str>| parse_hosts(raw.map(str::to_owned), DEFAULT_MEDIA_HOSTS);
        assert_eq!(parse(None), [["media", "battlesnake", "com"].join(".")]);
        assert_eq!(parse(Some("")), parse(None));
        assert!(parse(Some(" , ")).is_empty());
        assert_eq!(parse(Some("disabled.invalid")), ["disabled.invalid"]);
        assert_eq!(parse(Some(" A.COM , B.com ")), ["a.com", "b.com"]);
        let config = AppConfig::test_default();
        assert_eq!(config.media_hosts, parse(None));
        assert_eq!(config.media_send_idle_secs, 30);
        assert_eq!(
            config.media_bucket_origin,
            "https://storage.googleapis.com/tf-media"
        );
    }
    #[test]
    fn parse_play_redirect_hosts_semantics() {
        let default = vec!["play.battlesnake.com".to_string()];
        assert_eq!(parse_play_redirect_hosts(None), default);
        assert_eq!(parse_play_redirect_hosts(Some(String::new())), default);
        assert_eq!(
            parse_play_redirect_hosts(Some(" , ".to_string())),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_play_redirect_hosts(Some(" Play.Battlesnake.COM , battlesnake.com ".to_string())),
            vec![
                "play.battlesnake.com".to_string(),
                "battlesnake.com".to_string()
            ]
        );
        assert_eq!(
            parse_play_redirect_hosts(Some("disabled.invalid".to_string())),
            vec!["disabled.invalid".to_string()]
        );
        assert_eq!(
            AppConfig::test_default().play_redirect_hosts,
            vec!["play.battlesnake.com"]
        );
    }

    #[test]
    fn boot_refuses_a_base_url_on_a_play_redirect_host() {
        let play = parse_play_redirect_hosts(None);
        for base_url in [
            "https://play.battlesnake.com",
            "https://PLAY.battlesnake.com/",
            "https://play.battlesnake.com.:443",
            "http://play.battlesnake.com:8080",
        ] {
            let err = check_play_redirect_hosts(base_url, &play).unwrap_err();
            assert!(
                err.to_string().contains("PLAY_REDIRECT_HOSTS"),
                "{base_url}"
            );
        }
        let trailing_dot = vec!["play.battlesnake.com.".to_string()];
        assert!(check_play_redirect_hosts("https://play.battlesnake.com", &trailing_dot).is_err());

        for base_url in [ARENA_PUBLIC_BASE_URL, LOCAL_BASE_URL, "not a url"] {
            check_play_redirect_hosts(base_url, &play).unwrap();
        }
        check_play_redirect_hosts("https://play.battlesnake.com", &[]).unwrap();
    }

    #[test]
    fn phone_push_max_age_can_only_be_lowered() {
        assert_eq!(super::clamp_phone_push_max_age(86_400), 21_600);
        assert_eq!(super::clamp_phone_push_max_age(21_600), 21_600);
        assert_eq!(super::clamp_phone_push_max_age(21_599), 21_599);
        assert_eq!(super::clamp_phone_push_max_age(60), 60);
        assert_eq!(super::clamp_phone_push_max_age(1), 60);
    }

    #[test]
    fn idle_pollers_are_clamped_to_worker_count() {
        assert_eq!(super::clamp_idle_pollers(2, 100), 2);
        assert_eq!(super::clamp_idle_pollers(2, 1), 1);
        assert_eq!(super::clamp_idle_pollers(0, 100), 1);
        assert_eq!(super::clamp_idle_pollers(200, 100), 100);
    }

    #[test]
    fn ladder_deadline_default_override_and_minimum() {
        assert_eq!(ladder_start_deadline(None), 480);
        assert_eq!(ladder_start_deadline(Some("600")), 600);
        assert_eq!(ladder_start_deadline(Some("0")), 1);
        assert_eq!(ladder_start_deadline(Some("-5")), 1);
    }

    #[test]
    fn proxy_url_for_each_backend() {
        let config = EngineProxyConfig {
            token: None,
            us_east4_url: "https://run-east.example".to_string(),
            europe_west4_url: "https://run-europe.example".to_string(),
            aws_us_east_1_url: Some("https://aws-east.example".to_string()),
            aws_eu_central_1_url: Some("https://aws-europe.example".to_string()),
        };
        for (backend, url) in [
            (ProxyBackend::CloudRunUsEast4, "https://run-east.example"),
            (
                ProxyBackend::CloudRunEuropeWest4,
                "https://run-europe.example",
            ),
            (ProxyBackend::AwsUsEast1, "https://aws-east.example"),
            (ProxyBackend::AwsEuCentral1, "https://aws-europe.example"),
        ] {
            assert_eq!(config.url_for(backend), Some(url));
        }

        let defaults = EngineProxyConfig::default();
        assert_eq!(
            defaults.url_for(ProxyBackend::CloudRunUsEast4),
            Some(US_EAST_PROXY_URL)
        );
        assert_eq!(
            defaults.url_for(ProxyBackend::CloudRunEuropeWest4),
            Some(EUROPE_PROXY_URL)
        );
        assert_eq!(defaults.url_for(ProxyBackend::AwsUsEast1), None);
        assert_eq!(defaults.url_for(ProxyBackend::AwsEuCentral1), None);
    }

    #[test]
    fn aws_proxy_urls_are_read_from_their_own_variables() {
        const EAST_VAR: &str = "ENGINE_PROXY_AWS_US_EAST_1_URL";
        const EUROPE_VAR: &str = "ENGINE_PROXY_AWS_EU_CENTRAL_1_URL";
        let east = "https://aws-east.example";
        let europe = "https://aws-europe.example";
        for (vars, east_url, europe_url) in [
            (
                vec![(EAST_VAR, east), (EUROPE_VAR, europe)],
                Some(east),
                Some(europe),
            ),
            (vec![(EAST_VAR, east)], Some(east), None),
            (vec![(EUROPE_VAR, europe)], None, Some(europe)),
        ] {
            let config = proxy_config(|name| {
                vars.iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, url)| (*url).to_string())
            })
            .unwrap();
            for (backend, url) in [
                (ProxyBackend::AwsUsEast1, east_url),
                (ProxyBackend::AwsEuCentral1, europe_url),
                (ProxyBackend::CloudRunUsEast4, Some(US_EAST_PROXY_URL)),
                (ProxyBackend::CloudRunEuropeWest4, Some(EUROPE_PROXY_URL)),
            ] {
                assert_eq!(config.url_for(backend), url, "{backend:?} with {vars:?}");
            }
        }
    }

    #[test]
    fn proxy_urls_are_validated_and_trimmed() {
        let name = "ENGINE_PROXY_AWS_US_EAST_1_URL";
        for (value, expected) in [
            ("https://proxy.example/", "https://proxy.example"),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ] {
            assert_eq!(normalize_proxy_url(name, value).unwrap(), expected);
        }
        for value in ["proxy.example", "ftp://proxy.example", "https://"] {
            let error = normalize_proxy_url(name, value).unwrap_err();
            assert_eq!(error.to_string(), format!("Invalid {name}"));
        }
    }

    #[test]
    fn engine_proxy_token_is_redacted_from_config_debug() {
        let mut config = AppConfig::test_default();
        config.engine_proxy.token = Some("sample-engine-proxy-secret".to_string());
        let debug = format!("{config:?}");
        assert!(!debug.contains("sample-engine-proxy-secret"));
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn eyes_token_is_redacted_from_config_debug() {
        let mut config = AppConfig::test_default();
        config.eyes = Some(EyesConfig {
            org_id: uuid::Uuid::new_v4(),
            app_id: uuid::Uuid::new_v4(),
            token: Some("sample-eyes-secret".to_string()),
        });
        let debug = format!("{config:?}");
        assert!(!debug.contains("sample-eyes-secret"));
        assert!(debug.contains("[redacted]"));
    }
}
