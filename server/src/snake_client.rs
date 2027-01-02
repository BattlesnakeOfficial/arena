//! HTTP client for communicating with Battlesnake servers
//!
//! This module handles all HTTP communication with snake servers following
//! the official Battlesnake API specification.

use reqwest::{Client, Method, StatusCode, header::HeaderMap};
use rules::Direction;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::config::EngineProxyConfig;
use crate::engine::EngineGame;
use crate::engine::frame::SnakeCustomizations;
use crate::models::battlesnake::EngineRegion;
use crate::proxy_backend::ProxyBackend;
use crate::wire;
use uuid::Uuid;

// Move-response reading lives in engine-core (shared with the battlesnake
// CLI); re-exported so every existing consumer path keeps compiling.
pub use engine_core::move_response::{
    BODY_READ_CAP_BYTES, MoveOutcome, MoveResponse, MoveResult, parse_direction,
};
// Shared HTTP-boundary helpers, also moved to engine-core for the CLI's
// `play`. `accumulate_body_chunk` is not re-exported: its tests moved with
// the code and nothing else in the server calls it.
pub use engine_core::http_util::{build_endpoint_url, read_body_capped};
// Snake `GET /` metadata types, moved to engine-core for the CLI's `play`.
pub use engine_core::wire::SnakeInfoResponse;
// Only the test module below asserts against these via `use super::*`.
#[cfg(test)]
use engine_core::move_response::{MAX_SHOUT_CHARS, sanitize_shout};
#[cfg(test)]
use engine_core::wire::InfoCustomizations;

const PROXY_TRANSIT_MARGIN: Duration = Duration::from_millis(300);
const LATENCY_HEADER: &str = "x-battlesnake-latency-ms";
const SERVER_ERROR_HEADER: &str = "x-battlesnake-server-error";

/// Sent on every request to a snake, like Play's `BattlesnakeEngine/<version>`.
pub const USER_AGENT: &str = concat!("BattlesnakeArena/", env!("VERGEN_GIT_SHA"));

/// Builder for every client that talks to snakes, so they all identify as Arena.
pub fn client_builder() -> reqwest::ClientBuilder {
    Client::builder().user_agent(USER_AGENT)
}

/// Client for calls through an engine proxy. It never follows a redirect:
/// the request is addressed to the proxy, so following the snake's redirect
/// would bypass it. See docs/engine-proxy.md.
pub fn proxy_client(timeout: Duration) -> reqwest::Result<Client> {
    client_builder()
        .timeout(timeout)
        .pool_max_idle_per_host(80)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

/// Logged in place of a snake URL that has no `scheme://host` form.
const UNLOGGABLE_URL: &str = "[unparsable url]";

/// A snake URL as `scheme://host[:port]/path` for logs. Snake URLs are
/// user-supplied and can carry credentials in the userinfo, query or
/// fragment, and logs reach PostHog. Input that does not parse, or has no
/// host, logs as a fixed placeholder, never the raw string. Log a reqwest
/// error from a snake call as `e.without_url()`: its Display prints the URL.
pub(crate) fn log_safe_url(raw: &str) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return UNLOGGABLE_URL.to_owned();
    };
    let Some(host) = url.host_str() else {
        return UNLOGGABLE_URL.to_owned();
    };
    match url.port() {
        Some(port) => format!("{}://{host}:{port}{}", url.scheme(), url.path()),
        None => format!("{}://{host}{}", url.scheme(), url.path()),
    }
}

#[derive(Clone)]
pub struct SnakeEndpoint {
    pub snake_id: String,
    pub url: String,
    /// The engine proxy that carries this snake's calls. `None` calls it
    /// directly.
    pub proxy_backend: Option<ProxyBackend>,
    /// The real `battlesnakes` row behind this endpoint (resolved through
    /// `leaderboard_entries` for ladder games).
    pub battlesnake_id: Uuid,
    /// The snake's owner.
    pub user_id: Uuid,
}

pub struct ProxyClients<'a> {
    pub direct: &'a Client,
    pub east: &'a Client,
    pub europe: &'a Client,
    pub config: &'a EngineProxyConfig,
}

impl ProxyClients<'_> {
    fn client_for(&self, region: EngineRegion) -> &Client {
        match region {
            EngineRegion::UsEast4 => self.east,
            EngineRegion::EuropeWest4 => self.europe,
            EngineRegion::UsWest1 => self.direct,
        }
    }
}

/// The clients for calls through the engine proxies, one per region and role.
/// Live and test state both build them here, and every game and health call
/// takes its [`ProxyClients`] from here.
#[derive(Clone)]
pub struct RegionalClients {
    east_game: Client,
    europe_game: Client,
    east_health: Client,
    europe_health: Client,
}

impl RegionalClients {
    pub fn new() -> reqwest::Result<Self> {
        let game_timeout = Duration::from_secs(2);
        let health_timeout = Duration::from_secs(6);
        Ok(Self {
            east_game: proxy_client(game_timeout)?,
            europe_game: proxy_client(game_timeout)?,
            east_health: proxy_client(health_timeout)?,
            europe_health: proxy_client(health_timeout)?,
        })
    }

    /// For the calls of a game.
    pub fn for_games<'a>(
        &'a self,
        direct: &'a Client,
        config: &'a EngineProxyConfig,
    ) -> ProxyClients<'a> {
        ProxyClients {
            direct,
            east: &self.east_game,
            europe: &self.europe_game,
            config,
        }
    }

    /// For Test Snake and health sweeps, which wait longer for an answer.
    pub fn for_health_checks<'a>(
        &'a self,
        direct: &'a Client,
        config: &'a EngineProxyConfig,
    ) -> ProxyClients<'a> {
        ProxyClients {
            direct,
            east: &self.east_health,
            europe: &self.europe_health,
            config,
        }
    }
}

pub(crate) enum SnakeRequestRoute {
    Direct(reqwest::RequestBuilder),
    Proxied {
        builder: reqwest::RequestBuilder,
        backend: ProxyBackend,
    },
}

pub(crate) fn build_routed_request(
    clients: &ProxyClients<'_>,
    backend: Option<ProxyBackend>,
    method: Method,
    target: &str,
    timeout: Duration,
) -> SnakeRequestRoute {
    let (Some(token), Some(backend)) = (clients.config.token.as_ref(), backend) else {
        return SnakeRequestRoute::Direct(clients.direct.request(method, target));
    };
    let Some(proxy_url) = clients.config.url_for(backend) else {
        return SnakeRequestRoute::Direct(clients.direct.request(method, target));
    };
    let builder = clients
        .client_for(backend.region())
        .request(method, proxy_url)
        .header("X-Request-URI", target)
        .header("X-Battlesnake-Timeout-Ms", timeout.as_millis().to_string())
        .header("X-Proxy-Authorization", format!("token {token}"));
    SnakeRequestRoute::Proxied { builder, backend }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProxyResponseClass {
    ProxyFault,
    SnakeTransportFailure {
        timed_out: bool,
        latency_ms: i64,
    },
    /// The snake answered with a redirect, which proxied calls don't follow.
    SnakeRedirect {
        latency_ms: i64,
    },
    SnakeResponse {
        latency_ms: i64,
    },
}

/// The redirects a following client would act on. Any other 3xx, or one
/// without a `Location`, is an ordinary answer.
fn is_redirect(status: StatusCode, headers: &HeaderMap) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) && headers.contains_key(reqwest::header::LOCATION)
}

pub(crate) fn classify_proxy_response(
    status: StatusCode,
    headers: &HeaderMap,
) -> ProxyResponseClass {
    let latency = headers
        .get(LATENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| (0..=1_000_000).contains(v));
    let Some(latency_ms) = latency else {
        return ProxyResponseClass::ProxyFault;
    };
    if headers.contains_key(SERVER_ERROR_HEADER) {
        ProxyResponseClass::SnakeTransportFailure {
            timed_out: status == StatusCode::GATEWAY_TIMEOUT,
            latency_ms,
        }
    } else if is_redirect(status, headers) {
        ProxyResponseClass::SnakeRedirect { latency_ms }
    } else {
        ProxyResponseClass::SnakeResponse { latency_ms }
    }
}

/// `snake_id` is the id the call was made for: the game_battlesnake_id in
/// games (like every other snake-call WARN), the battlesnake_id for health
/// probes (their test games use synthetic ids). `call` is the endpoint
/// (move/start/end/info/health); `kind` is how the proxy failed.
pub(crate) fn log_proxy_fault(
    snake_id: &str,
    backend: ProxyBackend,
    call: &str,
    kind: &str,
    status: Option<StatusCode>,
) {
    tracing::warn!(snake_id, region = backend.region().as_str(), backend = backend.as_str(), call, kind, status = ?status,
        "Engine proxy fault, using fallback");
}

/// WARN for a proxied call the snake answered with a redirect. `snake_id` and
/// `call` are as in [`log_proxy_fault`]. It doesn't log the redirect's URL.
pub(crate) fn log_snake_redirect(
    snake_id: &str,
    backend: ProxyBackend,
    call: &str,
    status: StatusCode,
) {
    tracing::warn!(
        snake_id,
        region = backend.region().as_str(),
        backend = backend.as_str(),
        call,
        status = status.as_u16(),
        "Snake redirected a proxied call, not followed"
    );
}

/// What to do with a call whose proxy rejects our token.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum OnProxyReject {
    /// Call the snake directly, so the game or test goes on.
    CallDirectly,
    /// Report a proxy fault: a direct call says nothing about that region.
    Fault,
}

/// Logged once a minute per backend and reaction, so a region comparison can't
/// suppress the message about real games.
pub(crate) fn log_proxy_auth_failure(backend: ProxyBackend, on_reject: OnProxyReject) {
    use std::sync::{Mutex, OnceLock};
    type LastLogged = HashMap<(&'static str, OnProxyReject), (Instant, u64)>;
    static LAST: OnceLock<Mutex<LastLogged>> = OnceLock::new();
    let now = Instant::now();
    let mut entries = LAST
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    let entry = entries
        .entry((backend.as_str(), on_reject))
        .or_insert((now - Duration::from_secs(61), 0));
    if now.duration_since(entry.0) >= Duration::from_secs(60) {
        match on_reject {
            OnProxyReject::CallDirectly => tracing::error!(
                region = backend.region().as_str(),
                backend = backend.as_str(),
                suppressed = entry.1,
                "Engine proxy rejected authorization; retrying snake directly"
            ),
            OnProxyReject::Fault => tracing::error!(
                region = backend.region().as_str(),
                backend = backend.as_str(),
                suppressed = entry.1,
                "Engine proxy rejected authorization; region not measured"
            ),
        }
        *entry = (now, 0);
    } else {
        entry.1 += 1;
    }
}

pub(crate) enum ProxyCall {
    Response {
        class: ProxyResponseClass,
        status: StatusCode,
        body: String,
    },
    Fault {
        kind: &'static str,
    },
}

pub(crate) async fn execute_proxy(
    builder: reqwest::RequestBuilder,
    timeout: Duration,
) -> ProxyCall {
    let result = tokio::time::timeout(timeout + PROXY_TRANSIT_MARGIN, async {
        let response = builder.send().await?;
        let status = response.status();
        let class = classify_proxy_response(status, response.headers());
        // A proxy-auth rejection is a proxy response, not snake content, and
        // nothing uses a redirect's body. Return without waiting for either.
        let proxy_auth_rejected = status == StatusCode::PROXY_AUTHENTICATION_REQUIRED
            && class == ProxyResponseClass::ProxyFault;
        if proxy_auth_rejected || matches!(class, ProxyResponseClass::SnakeRedirect { .. }) {
            return Ok::<_, reqwest::Error>((class, status, String::new()));
        }
        let body = read_body_capped(response, BODY_READ_CAP_BYTES).await?;
        Ok::<_, reqwest::Error>((class, status, body))
    })
    .await;
    match result {
        Ok(Ok((class, status, body))) => ProxyCall::Response {
            class,
            status,
            body,
        },
        Ok(Err(_)) => ProxyCall::Fault { kind: "transport" },
        Err(_) => ProxyCall::Fault {
            kind: "local guard",
        },
    }
}

/// Build the request body for a specific snake
///
/// The Battlesnake API expects the `you` field to be set to the snake
/// that the request is being sent to.
fn build_request_for_snake(
    game: &EngineGame,
    snake_id: &str,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) -> wire::Game {
    wire::Game::from_engine_game(game, snake_id, snake_contexts, customizations)
}

/// Call a snake's /move endpoint
///
/// On timeout or error, falls back to the last direction (or Up if no last direction).
#[allow(clippy::too_many_arguments)]
pub async fn request_move(
    client: &Client,
    url: &str,
    game: &EngineGame,
    snake_id: &str,
    timeout: Duration,
    last_direction: Option<Direction>,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) -> MoveResult {
    let request_body = build_request_for_snake(game, snake_id, snake_contexts, customizations);
    let move_url = build_endpoint_url(url, "move");

    let start = Instant::now();

    // One budget for send AND body read, like the CLI's `round_trip`: a
    // body that stalls past the move timeout is a real timeout, not an
    // unusable 200. Latency is measured at body completion (or the
    // deadline firing).
    let result = tokio::time::timeout(timeout, async {
        let response = client.post(&move_url).json(&request_body).send().await?;
        let status = response.status().as_u16();
        let body = read_body_capped(response, BODY_READ_CAP_BYTES).await;
        Ok::<_, reqwest::Error>((status, body))
    })
    .await;

    let elapsed = start.elapsed().as_millis() as i64;

    // `tokio::time::timeout` checks the inner future before its deadline, so
    // a completed send+body that still exceeds the budget means this task
    // was polled late: an arena-side stall, not a slow snake.
    if result.is_ok() && elapsed > timeout.as_millis() as i64 {
        tracing::warn!(
            metric_type = "late_poll",
            snake_id = %snake_id,
            elapsed_ms = elapsed,
            timeout_ms = timeout.as_millis() as u64,
            "Move request polled after its deadline"
        );
    }

    match result {
        Ok(Ok((status, Ok(body)))) => {
            match engine_core::move_response::interpret_move_response(
                snake_id,
                &body,
                status,
                Some(elapsed),
                last_direction,
            ) {
                Ok(result) => result,
                Err(e) => invalid_move_response(snake_id, last_direction, elapsed, status, &e),
            }
        }
        // Headers arrived but the body read failed inside the budget (e.g.
        // a mid-body reset): an unusable answer, not a transport fault.
        Ok(Ok((status, Err(e)))) => {
            invalid_move_response(snake_id, last_direction, elapsed, status, &e.without_url())
        }
        Ok(Err(e)) => {
            // Network error - continue in same direction
            tracing::warn!(
                snake_id = %snake_id,
                url = %log_safe_url(&move_url),
                error = %e.without_url(),
                "Network error calling snake, using fallback"
            );
            engine_core::move_response::transport_fallback_result(
                snake_id,
                last_direction,
                None,
                MoveOutcome::Transport,
            )
        }
        Err(_) => {
            // Timeout - continue in same direction
            tracing::warn!(
                snake_id = %snake_id,
                timeout_ms = timeout.as_millis(),
                "Snake timed out, using fallback"
            );
            engine_core::move_response::transport_fallback_result(
                snake_id,
                last_direction,
                Some(elapsed),
                MoveOutcome::TimedOut,
            )
        }
    }
}

fn invalid_move_response(
    snake_id: &str,
    last_direction: Option<Direction>,
    elapsed: i64,
    status_code: u16,
    error: &dyn std::fmt::Display,
) -> MoveResult {
    tracing::warn!(
        snake_id = %snake_id,
        error = %error,
        "Failed to parse move response, using fallback"
    );
    engine_core::move_response::parse_failure_result(
        snake_id,
        last_direction,
        Some(elapsed),
        status_code,
    )
}

/// Call /start endpoint (fire and forget, no response expected)
pub async fn request_start(
    client: &Client,
    url: &str,
    game: &EngineGame,
    snake_id: &str,
    timeout: Duration,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) {
    let request_body = build_request_for_snake(game, snake_id, snake_contexts, customizations);
    let start_url = build_endpoint_url(url, "start");

    // Fire and forget - ignore result but log errors
    match tokio::time::timeout(timeout, client.post(&start_url).json(&request_body).send()).await {
        Ok(Ok(_)) => {
            tracing::debug!(snake_id = %snake_id, "Called /start successfully");
        }
        Ok(Err(e)) => {
            tracing::warn!(
                snake_id = %snake_id,
                url = %log_safe_url(&start_url),
                error = %e.without_url(),
                "Failed to call /start"
            );
        }
        Err(_) => {
            tracing::warn!(snake_id = %snake_id, "Timeout calling /start");
        }
    }
}

/// Call /end endpoint (fire and forget, no response expected)
pub async fn request_end(
    client: &Client,
    url: &str,
    game: &EngineGame,
    snake_id: &str,
    timeout: Duration,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) {
    let request_body = build_request_for_snake(game, snake_id, snake_contexts, customizations);
    let end_url = build_endpoint_url(url, "end");

    // Fire and forget - ignore result but log errors
    match tokio::time::timeout(timeout, client.post(&end_url).json(&request_body).send()).await {
        Ok(Ok(_)) => {
            tracing::debug!(snake_id = %snake_id, "Called /end successfully");
        }
        Ok(Err(e)) => {
            tracing::warn!(
                snake_id = %snake_id,
                url = %log_safe_url(&end_url),
                error = %e.without_url(),
                "Failed to call /end"
            );
        }
        Err(_) => {
            tracing::warn!(snake_id = %snake_id, "Timeout calling /end");
        }
    }
}

pub async fn request_info(
    client: &Client,
    endpoint: &SnakeEndpoint,
    timeout: Duration,
) -> Option<SnakeInfoResponse> {
    let snake_id = endpoint.snake_id.as_str();
    let battlesnake_id = endpoint.battlesnake_id;
    let url = log_safe_url(&endpoint.url);
    match tokio::time::timeout(timeout, client.get(&endpoint.url).send()).await {
        Ok(Ok(response)) => match read_body_capped(response, BODY_READ_CAP_BYTES).await {
            Ok(body) => match serde_json::from_str::<SnakeInfoResponse>(&body) {
                Ok(info) => Some(info),
                Err(e) => {
                    tracing::warn!(
                        snake_id,
                        %battlesnake_id,
                        %url,
                        error = %e,
                        "Failed to parse snake info response"
                    );
                    None
                }
            },
            Err(e) => {
                tracing::warn!(
                    snake_id,
                    %battlesnake_id,
                    %url,
                    error = %e.without_url(),
                    "Failed to parse snake info response"
                );
                None
            }
        },
        Ok(Err(e)) => {
            tracing::warn!(
                snake_id,
                %battlesnake_id,
                %url,
                error = %e.without_url(),
                "Network error fetching snake info"
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                snake_id,
                %battlesnake_id,
                %url,
                "Timeout fetching snake info"
            );
            None
        }
    }
}

/// One direct /move retry after an engine-proxy fault or a redirect, with the
/// snake's full timeout. Byte-for-byte the same call the bare-407 arm makes:
/// the unchanged `request_move` on `clients.direct`. If this also fails,
/// `request_move`'s own fallback semantics apply.
async fn retry_move_direct(
    clients: &ProxyClients<'_>,
    endpoint: &SnakeEndpoint,
    game: &EngineGame,
    timeout: Duration,
    last_direction: Option<Direction>,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) -> MoveResult {
    request_move(
        clients.direct,
        &endpoint.url,
        game,
        &endpoint.snake_id,
        timeout,
        last_direction,
        snake_contexts,
        customizations,
    )
    .await
}

/// How a direct /move retry ended, for the `proxy_fault_retry` and
/// `snake_redirect_retry` WARNs.
/// `snake_timeout` covers both a direct timeout and a direct network error
/// (no answer arrived in budget); `snake_error` is a non-2xx answer;
/// `invalid_response` is a 2xx answer whose body/direction was unusable.
fn retry_outcome(result: &MoveResult) -> &'static str {
    match result.outcome {
        MoveOutcome::TimedOut | MoveOutcome::Transport => "snake_timeout",
        MoveOutcome::HttpError { .. } => "snake_error",
        MoveOutcome::Invalid { .. } => "invalid_response",
        MoveOutcome::Ok { .. } => "moved",
    }
}

/// WARN for a /move proxy fault that was retried directly. Logged once per
/// retry, after the direct call returns, so the outcome is the real one.
/// `kind` is "transport" | "local guard" | "response"; `proxy_status` is
/// the proxy's HTTP status when it answered (None for Fault kinds).
fn log_proxy_fault_retry(
    snake_id: &str,
    backend: ProxyBackend,
    kind: &str,
    proxy_status: Option<StatusCode>,
    result: &MoveResult,
) {
    tracing::warn!(
        snake_id,
        region = backend.region().as_str(),
        backend = backend.as_str(),
        call = "move",
        kind,
        status = proxy_status.map(|s| s.as_u16()),
        metric_type = "proxy_fault_retry",
        outcome = retry_outcome(result),
        latency_ms = result.latency_ms,
        "Engine proxy fault, retried directly"
    );
}

/// WARN for a /move the snake redirected and Arena retried directly. Like
/// [`log_proxy_fault_retry`], but the proxy worked: `status` is the redirect's.
fn log_snake_redirect_retry(
    snake_id: &str,
    backend: ProxyBackend,
    status: StatusCode,
    result: &MoveResult,
) {
    tracing::warn!(
        snake_id,
        region = backend.region().as_str(),
        backend = backend.as_str(),
        call = "move",
        status = status.as_u16(),
        metric_type = "snake_redirect_retry",
        outcome = retry_outcome(result),
        latency_ms = result.latency_ms,
        "Snake redirected a proxied move, retried directly"
    );
}

pub async fn request_move_routed(
    clients: &ProxyClients<'_>,
    endpoint: &SnakeEndpoint,
    game: &EngineGame,
    timeout: Duration,
    last_direction: Option<Direction>,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) -> MoveResult {
    let target = build_endpoint_url(&endpoint.url, "move");
    let route = build_routed_request(
        clients,
        endpoint.proxy_backend,
        Method::POST,
        &target,
        timeout,
    );
    let SnakeRequestRoute::Proxied { builder, backend } = route else {
        return request_move(
            clients.direct,
            &endpoint.url,
            game,
            &endpoint.snake_id,
            timeout,
            last_direction,
            snake_contexts,
            customizations,
        )
        .await;
    };
    let body = build_request_for_snake(game, &endpoint.snake_id, snake_contexts, customizations);
    let fallback = |latency_ms, outcome| {
        engine_core::move_response::transport_fallback_result(
            &endpoint.snake_id,
            last_direction,
            latency_ms,
            outcome,
        )
    };
    match execute_proxy(builder.json(&body), timeout).await {
        ProxyCall::Response {
            class: ProxyResponseClass::SnakeResponse { latency_ms },
            body,
            status,
        } => match engine_core::move_response::interpret_move_response(
            &endpoint.snake_id,
            &body,
            status.as_u16(),
            Some(latency_ms),
            last_direction,
        ) {
            Ok(moved) => moved,
            Err(error) => invalid_move_response(
                &endpoint.snake_id,
                last_direction,
                latency_ms,
                status.as_u16(),
                &error,
            ),
        },
        ProxyCall::Response {
            class: ProxyResponseClass::SnakeTransportFailure { timed_out, .. },
            status,
            ..
        } => {
            if timed_out {
                tracing::warn!(
                    snake_id = %endpoint.snake_id,
                    timeout_ms = timeout.as_millis(),
                    region = backend.region().as_str(),
                    backend = backend.as_str(),
                    "Snake timed out, using fallback"
                );
            } else {
                tracing::warn!(
                    snake_id = %endpoint.snake_id,
                    region = backend.region().as_str(),
                    backend = backend.as_str(),
                    %status,
                    "Network error calling snake, using fallback"
                );
            }
            fallback(
                None,
                if timed_out {
                    MoveOutcome::TimedOut
                } else {
                    MoveOutcome::Transport
                },
            )
        }
        ProxyCall::Response {
            class: ProxyResponseClass::ProxyFault,
            status,
            ..
        } if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED => {
            log_proxy_auth_failure(backend, OnProxyReject::CallDirectly);
            retry_move_direct(
                clients,
                endpoint,
                game,
                timeout,
                last_direction,
                snake_contexts,
                customizations,
            )
            .await
        }
        ProxyCall::Response {
            class: ProxyResponseClass::ProxyFault,
            status,
            ..
        } => {
            let result = retry_move_direct(
                clients,
                endpoint,
                game,
                timeout,
                last_direction,
                snake_contexts,
                customizations,
            )
            .await;
            log_proxy_fault_retry(
                &endpoint.snake_id,
                backend,
                "response",
                Some(status),
                &result,
            );
            result
        }
        ProxyCall::Response {
            class: ProxyResponseClass::SnakeRedirect { .. },
            status,
            ..
        } => {
            let result = retry_move_direct(
                clients,
                endpoint,
                game,
                timeout,
                last_direction,
                snake_contexts,
                customizations,
            )
            .await;
            log_snake_redirect_retry(&endpoint.snake_id, backend, status, &result);
            result
        }
        ProxyCall::Fault { kind } => {
            let result = retry_move_direct(
                clients,
                endpoint,
                game,
                timeout,
                last_direction,
                snake_contexts,
                customizations,
            )
            .await;
            log_proxy_fault_retry(&endpoint.snake_id, backend, kind, None, &result);
            result
        }
    }
}

/// The /start or /end call made directly, without the proxy.
async fn request_lifecycle_direct(
    clients: &ProxyClients<'_>,
    endpoint: &SnakeEndpoint,
    game: &EngineGame,
    path: &str,
    timeout: Duration,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) {
    if path == "start" {
        request_start(
            clients.direct,
            &endpoint.url,
            game,
            &endpoint.snake_id,
            timeout,
            snake_contexts,
            customizations,
        )
        .await;
    } else {
        request_end(
            clients.direct,
            &endpoint.url,
            game,
            &endpoint.snake_id,
            timeout,
            snake_contexts,
            customizations,
        )
        .await;
    }
}

#[tracing::instrument(
    name = "snake.lifecycle",
    skip_all,
    fields(
        endpoint = path,
        game_id = %game.meta.game_id,
        battlesnake_id = %endpoint.battlesnake_id,
        user_id = %endpoint.user_id,
        source = game.meta.source.analytics_label(),
    )
)]
async fn request_lifecycle_routed(
    clients: &ProxyClients<'_>,
    endpoint: &SnakeEndpoint,
    game: &EngineGame,
    path: &str,
    timeout: Duration,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) {
    let target = build_endpoint_url(&endpoint.url, path);
    let route = build_routed_request(
        clients,
        endpoint.proxy_backend,
        Method::POST,
        &target,
        timeout,
    );
    let SnakeRequestRoute::Proxied { builder, backend } = route else {
        request_lifecycle_direct(
            clients,
            endpoint,
            game,
            path,
            timeout,
            snake_contexts,
            customizations,
        )
        .await;
        return;
    };
    let body = build_request_for_snake(game, &endpoint.snake_id, snake_contexts, customizations);
    match execute_proxy(builder.json(&body), timeout).await {
        ProxyCall::Response {
            class: ProxyResponseClass::ProxyFault,
            status,
            ..
        } if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED => {
            log_proxy_auth_failure(backend, OnProxyReject::CallDirectly);
            request_lifecycle_direct(
                clients,
                endpoint,
                game,
                path,
                timeout,
                snake_contexts,
                customizations,
            )
            .await;
        }
        ProxyCall::Response {
            class: ProxyResponseClass::ProxyFault,
            status,
            ..
        } => {
            log_proxy_fault(&endpoint.snake_id, backend, path, "response", Some(status));
        }
        ProxyCall::Response {
            class: ProxyResponseClass::SnakeRedirect { .. },
            status,
            ..
        } => {
            log_snake_redirect(&endpoint.snake_id, backend, path, status);
            // The direct client follows the redirect, so the call still
            // reaches a snake that moved.
            request_lifecycle_direct(
                clients,
                endpoint,
                game,
                path,
                timeout,
                snake_contexts,
                customizations,
            )
            .await;
        }
        ProxyCall::Fault { kind } => log_proxy_fault(&endpoint.snake_id, backend, path, kind, None),
        ProxyCall::Response { .. } => {}
    }
}

pub async fn request_info_routed(
    clients: &ProxyClients<'_>,
    endpoint: &SnakeEndpoint,
    timeout: Duration,
) -> Option<SnakeInfoResponse> {
    let route = build_routed_request(
        clients,
        endpoint.proxy_backend,
        Method::GET,
        &endpoint.url,
        timeout,
    );
    let SnakeRequestRoute::Proxied { builder, backend } = route else {
        return request_info(clients.direct, endpoint, timeout).await;
    };
    match execute_proxy(builder, timeout).await {
        ProxyCall::Response {
            class: ProxyResponseClass::SnakeResponse { .. },
            body,
            ..
        } => match serde_json::from_str(&body) {
            Ok(info) => Some(info),
            Err(error) => {
                tracing::warn!(
                    snake_id = %endpoint.snake_id,
                    battlesnake_id = %endpoint.battlesnake_id,
                    url = %log_safe_url(&endpoint.url),
                    region = backend.region().as_str(),
                    backend = backend.as_str(),
                    %error,
                    "Failed to parse snake info response"
                );
                None
            }
        },
        ProxyCall::Response {
            class: ProxyResponseClass::ProxyFault,
            status,
            ..
        } if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED => {
            log_proxy_auth_failure(backend, OnProxyReject::CallDirectly);
            request_info(clients.direct, endpoint, timeout).await
        }
        ProxyCall::Response {
            class: ProxyResponseClass::ProxyFault,
            status,
            ..
        } => {
            log_proxy_fault(
                &endpoint.snake_id,
                backend,
                "info",
                "response",
                Some(status),
            );
            None
        }
        ProxyCall::Response {
            class: ProxyResponseClass::SnakeRedirect { .. },
            status,
            ..
        } => {
            log_snake_redirect(&endpoint.snake_id, backend, "info", status);
            None
        }
        ProxyCall::Fault { kind } => {
            log_proxy_fault(&endpoint.snake_id, backend, "info", kind, None);
            None
        }
        ProxyCall::Response {
            class: ProxyResponseClass::SnakeTransportFailure { timed_out, .. },
            status,
            ..
        } => {
            if timed_out {
                tracing::warn!(
                    snake_id = %endpoint.snake_id,
                    battlesnake_id = %endpoint.battlesnake_id,
                    url = %log_safe_url(&endpoint.url),
                    region = backend.region().as_str(),
                    backend = backend.as_str(),
                    "Timeout fetching snake info"
                );
            } else {
                tracing::warn!(
                    snake_id = %endpoint.snake_id,
                    battlesnake_id = %endpoint.battlesnake_id,
                    url = %log_safe_url(&endpoint.url),
                    region = backend.region().as_str(),
                    backend = backend.as_str(),
                    %status,
                    "Network error fetching snake info"
                );
            }
            None
        }
    }
}

pub async fn request_info_routed_parallel(
    clients: &ProxyClients<'_>,
    endpoints: &[SnakeEndpoint],
    timeout: Duration,
) -> HashMap<String, SnakeInfoResponse> {
    let results = futures::future::join_all(endpoints.iter().map(|endpoint| async move {
        (
            endpoint.snake_id.clone(),
            request_info_routed(clients, endpoint, timeout).await,
        )
    }))
    .await;
    results
        .into_iter()
        .filter_map(|(id, result)| result.map(|r| (id, r)))
        .collect()
}

pub async fn request_start_routed_parallel(
    clients: &ProxyClients<'_>,
    game: &EngineGame,
    endpoints: &[SnakeEndpoint],
    timeout: Duration,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) {
    futures::future::join_all(endpoints.iter().map(|endpoint| {
        request_lifecycle_routed(
            clients,
            endpoint,
            game,
            "start",
            timeout,
            snake_contexts,
            customizations,
        )
    }))
    .await;
}

pub async fn request_end_routed_parallel(
    clients: &ProxyClients<'_>,
    game: &EngineGame,
    endpoints: &[SnakeEndpoint],
    timeout: Duration,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) {
    futures::future::join_all(endpoints.iter().map(|endpoint| {
        request_lifecycle_routed(
            clients,
            endpoint,
            game,
            "end",
            timeout,
            snake_contexts,
            customizations,
        )
    }))
    .await;
}

pub async fn request_moves_routed_parallel(
    clients: &ProxyClients<'_>,
    game: &EngineGame,
    endpoints: &[SnakeEndpoint],
    timeout: Duration,
    last_moves: &HashMap<String, Direction>,
    snake_contexts: &HashMap<String, wire::SnakeContext>,
    customizations: &HashMap<String, SnakeCustomizations>,
) -> Vec<MoveResult> {
    futures::future::join_all(
        game.board
            .snakes
            .iter()
            .filter(|snake| !snake.eliminated_cause.is_eliminated())
            .filter_map(|snake| {
                endpoints
                    .iter()
                    .find(|e| e.snake_id == snake.id)
                    .map(|endpoint| {
                        request_move_routed(
                            clients,
                            endpoint,
                            game,
                            timeout,
                            last_moves.get(&snake.id).copied(),
                            snake_contexts,
                            customizations,
                        )
                    })
            }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire;
    use proptest::prelude::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use wiremock::matchers::{any, header, method, path};

    #[test]
    fn proxy_response_classification_requires_measured_latency() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            classify_proxy_response(StatusCode::PROXY_AUTHENTICATION_REQUIRED, &headers),
            ProxyResponseClass::ProxyFault
        );
        headers.insert(LATENCY_HEADER, "28".parse().unwrap());
        assert_eq!(
            classify_proxy_response(StatusCode::PROXY_AUTHENTICATION_REQUIRED, &headers),
            ProxyResponseClass::SnakeResponse { latency_ms: 28 }
        );
        headers.insert(SERVER_ERROR_HEADER, "true".parse().unwrap());
        assert_eq!(
            classify_proxy_response(StatusCode::GATEWAY_TIMEOUT, &headers),
            ProxyResponseClass::SnakeTransportFailure {
                timed_out: true,
                latency_ms: 28
            }
        );
        assert_eq!(
            classify_proxy_response(StatusCode::BAD_GATEWAY, &headers),
            ProxyResponseClass::SnakeTransportFailure {
                timed_out: false,
                latency_ms: 28
            }
        );
    }

    #[test]
    fn proxy_response_classification_recognizes_redirects() {
        let headers = |latency: bool, location: bool, server_error: bool| {
            let mut headers = HeaderMap::new();
            if latency {
                headers.insert(LATENCY_HEADER, "28".parse().unwrap());
            }
            if location {
                headers.insert(reqwest::header::LOCATION, "/elsewhere".parse().unwrap());
            }
            if server_error {
                headers.insert(SERVER_ERROR_HEADER, "true".parse().unwrap());
            }
            headers
        };
        let classify = |status: u16, headers: &HeaderMap| {
            classify_proxy_response(StatusCode::from_u16(status).unwrap(), headers)
        };
        for status in [301, 302, 303, 307, 308] {
            assert_eq!(
                classify(status, &headers(true, true, false)),
                ProxyResponseClass::SnakeRedirect { latency_ms: 28 },
                "{status}"
            );
            assert_eq!(
                classify(status, &headers(true, false, false)),
                ProxyResponseClass::SnakeResponse { latency_ms: 28 },
                "{status} without Location"
            );
            assert_eq!(
                classify(status, &headers(false, true, false)),
                ProxyResponseClass::ProxyFault,
                "{status} without latency"
            );
            assert_eq!(
                classify(status, &headers(true, true, true)),
                ProxyResponseClass::SnakeTransportFailure {
                    timed_out: false,
                    latency_ms: 28
                },
                "{status} with a server error"
            );
        }
        for status in [200, 300, 304] {
            assert_eq!(
                classify(status, &headers(true, true, false)),
                ProxyResponseClass::SnakeResponse { latency_ms: 28 },
                "{status} is not followed"
            );
        }
    }

    /// Both proxied regions with every redirect status, each with an absolute
    /// and a relative `Location`.
    fn redirect_cases() -> impl Iterator<Item = (EngineRegion, u16, bool)> {
        [EngineRegion::UsEast4, EngineRegion::EuropeWest4]
            .into_iter()
            .flat_map(|region| [301, 302, 307, 308].map(|status| (region, status)))
            .flat_map(|(region, status)| [(region, status, true), (region, status, false)])
    }

    /// A snake that redirects, behind a mock proxy that passes the redirect
    /// on. The regional clients are the ones live games use.
    struct RedirectSetup {
        region: EngineRegion,
        absolute: bool,
        proxy: MockServer,
        snake: MockServer,
        second_host: MockServer,
        direct: Client,
        regional: RegionalClients,
        config: EngineProxyConfig,
    }

    impl RedirectSetup {
        async fn start(region: EngineRegion, status: u16, absolute: bool) -> Self {
            let (proxy, snake, second_host) = (
                MockServer::start().await,
                MockServer::start().await,
                MockServer::start().await,
            );
            let location = if absolute {
                format!("{}/elsewhere", second_host.uri())
            } else {
                "/elsewhere".to_string()
            };
            let moved = || ResponseTemplate::new(200).set_body_string(r#"{"move":"right"}"#);
            let redirect =
                || ResponseTemplate::new(status).insert_header("Location", location.as_str());
            Mock::given(any())
                .respond_with(redirect().insert_header(LATENCY_HEADER, "12"))
                .mount(&proxy)
                .await;
            // Mounted before the catch-all: wiremock uses the first match.
            // Any method: the direct client turns a 301 or 302 into a GET.
            if !absolute {
                Mock::given(path("/elsewhere"))
                    .respond_with(moved())
                    .mount(&snake)
                    .await;
            }
            Mock::given(any())
                .respond_with(redirect())
                .mount(&snake)
                .await;
            Mock::given(any())
                .respond_with(moved())
                .mount(&second_host)
                .await;
            let config = EngineProxyConfig {
                token: Some("sample-secret".to_string()),
                us_east4_url: proxy.uri(),
                europe_west4_url: proxy.uri(),
                ..Default::default()
            };
            Self {
                region,
                absolute,
                proxy,
                snake,
                second_host,
                direct: client_builder().build().unwrap(),
                regional: RegionalClients::new().unwrap(),
                config,
            }
        }

        fn clients(&self) -> ProxyClients<'_> {
            self.regional.for_games(&self.direct, &self.config)
        }

        fn endpoint(&self) -> SnakeEndpoint {
            test_endpoint("snake-1", self.snake.uri(), self.region)
        }

        /// The proxy got one request, and neither host behind it saw a proxy
        /// control header. Returns the requests at the snake and at the
        /// second host.
        async fn checked_requests(&self, case: &str) -> [Vec<wiremock::Request>; 2] {
            let proxied = self.proxy.received_requests().await.unwrap();
            assert_eq!(proxied.len(), 1, "{case}: one proxied request");
            assert!(
                proxied[0].headers.contains_key("x-request-uri"),
                "{case}: the proxy does get control headers"
            );
            let snake = self.snake.received_requests().await.unwrap();
            let second_host = self.second_host.received_requests().await.unwrap();
            for request in snake.iter().chain(&second_host) {
                for control in [
                    "x-proxy-authorization",
                    "x-request-uri",
                    "x-battlesnake-timeout-ms",
                ] {
                    assert!(
                        !request.headers.contains_key(control),
                        "{case}: {} got the control header {control}",
                        request.url.path()
                    );
                }
            }
            [snake, second_host]
        }

        /// The proxied call was followed by one direct call to `endpoint`,
        /// which followed the redirect. Returns the request at its target.
        async fn assert_one_direct_call(&self, endpoint: &str, case: &str) -> wiremock::Request {
            let [snake, second_host] = self.checked_requests(case).await;
            let count = |requests: &[wiremock::Request], path: &str| {
                requests.iter().filter(|r| r.url.path() == path).count()
            };
            let (at_snake, at_second_host) = if self.absolute { (0, 1) } else { (1, 0) };
            assert_eq!(count(&snake, endpoint), 1, "{case}: direct call");
            assert_eq!(count(&snake, "/elsewhere"), at_snake, "{case}: snake");
            assert_eq!(snake.len(), 1 + at_snake, "{case}: no other snake path");
            assert_eq!(
                count(&second_host, "/elsewhere"),
                at_second_host,
                "{case}: second host"
            );
            assert_eq!(
                second_host.len(),
                at_second_host,
                "{case}: no other path at the second host"
            );
            snake
                .into_iter()
                .chain(second_host)
                .find(|r| r.url.path() == "/elsewhere")
                .expect("counted above")
        }
    }

    #[tokio::test]
    async fn redirected_proxied_move_is_retried_directly() {
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        for (region, status, absolute) in redirect_cases() {
            let case = format!("move, {region:?}, {status}, absolute: {absolute}");
            let setup = RedirectSetup::start(region, status, absolute).await;
            let result = request_move_routed(
                &setup.clients(),
                &setup.endpoint(),
                &game,
                Duration::from_secs(1),
                Some(Direction::Left),
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            setup.assert_one_direct_call("/move", &case).await;
            assert_eq!(result.direction, Direction::Right, "{case}");
            assert_eq!(
                result.outcome,
                MoveOutcome::Ok { status_code: 200 },
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn redirected_proxied_info_gives_no_customizations() {
        for (region, status, absolute) in redirect_cases() {
            let case = format!("info, {region:?}, {status}, absolute: {absolute}");
            let setup = RedirectSetup::start(region, status, absolute).await;
            let info =
                request_info_routed(&setup.clients(), &setup.endpoint(), Duration::from_secs(1))
                    .await;
            let [snake, second_host] = setup.checked_requests(&case).await;
            assert!(info.is_none(), "{case}");
            assert_eq!(snake.len(), 0, "{case}: no direct call");
            assert_eq!(second_host.len(), 0, "{case}: not followed");
        }
    }

    #[tokio::test]
    async fn redirected_proxied_start_and_end_are_called_directly() {
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let (contexts, customizations) = (HashMap::new(), HashMap::new());
        let timeout = Duration::from_secs(1);
        for endpoint in ["/start", "/end"] {
            for (region, status, absolute) in redirect_cases() {
                let case = format!("{endpoint}, {region:?}, {status}, absolute: {absolute}");
                let setup = RedirectSetup::start(region, status, absolute).await;
                let (clients, endpoints) = (setup.clients(), [setup.endpoint()]);
                if endpoint == "/start" {
                    request_start_routed_parallel(
                        &clients,
                        &game,
                        &endpoints,
                        timeout,
                        &contexts,
                        &customizations,
                    )
                    .await;
                } else {
                    request_end_routed_parallel(
                        &clients,
                        &game,
                        &endpoints,
                        timeout,
                        &contexts,
                        &customizations,
                    )
                    .await;
                }
                let delivered = setup.assert_one_direct_call(endpoint, &case).await;
                // As for any direct call: 307 and 308 keep the POST, 301 and
                // 302 turn it into a GET.
                let keeps_post = matches!(status, 307 | 308);
                assert_eq!(
                    delivered.method.as_str(),
                    if keeps_post { "POST" } else { "GET" },
                    "{case}"
                );
                assert_eq!(!delivered.body.is_empty(), keeps_post, "{case}: body");
            }
        }
    }

    #[tokio::test]
    async fn redirect_logs_name_the_snake_and_omit_urls() {
        let capture = crate::test_capture::Capture::shared();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let snake_id = format!("snake-{id}");
        let (proxy, snake) = (MockServer::start().await, MockServer::start().await);
        // The redirect ends at a freed port, so the direct calls log an error.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused = listener.local_addr().unwrap();
        drop(listener);
        let location =
            format!("http://to-user-{id}:to-pass-{id}@{refused}/elsewhere?q=to-query-{id}");
        let redirect = || ResponseTemplate::new(307).insert_header("Location", location.as_str());
        Mock::given(any())
            .respond_with(redirect().insert_header(LATENCY_HEADER, "12"))
            .mount(&proxy)
            .await;
        Mock::given(any())
            .respond_with(redirect())
            .mount(&snake)
            .await;
        let config = EngineProxyConfig {
            token: Some("sample-secret".to_string()),
            us_east4_url: proxy.uri(),
            europe_west4_url: proxy.uri(),
            ..Default::default()
        };
        let direct = client_builder().build().unwrap();
        let proxied = proxy_client(Duration::from_secs(2)).unwrap();
        let clients = ProxyClients {
            direct: &direct,
            east: &proxied,
            europe: &proxied,
            config: &config,
        };
        let endpoint = test_endpoint(
            &snake_id,
            format!(
                "http://from-user-{id}:from-pass-{id}@{}?q=from-query-{id}",
                snake.address()
            ),
            EngineRegion::UsEast4,
        );
        let game = create_test_engine_game_with_snakes(vec![&snake_id]);
        let (contexts, customizations) = (HashMap::new(), HashMap::new());
        let timeout = Duration::from_secs(1);

        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            timeout,
            Some(Direction::Left),
            &contexts,
            &customizations,
        )
        .await;
        assert_eq!(result.outcome, MoveOutcome::Transport);
        assert!(
            request_info_routed(&clients, &endpoint, timeout)
                .await
                .is_none()
        );
        request_start_routed_parallel(
            &clients,
            &game,
            std::slice::from_ref(&endpoint),
            timeout,
            &contexts,
            &customizations,
        )
        .await;

        // The markers were in play: the proxy got the snake's full URL.
        let proxied = proxy.received_requests().await.unwrap();
        assert_eq!(proxied.len(), 3);
        for request in &proxied {
            let target = request.headers["x-request-uri"].to_str().unwrap();
            assert!(target.contains(&format!("from-query-{id}")));
        }

        let lines: Vec<_> = capture
            .log_lines()
            .into_iter()
            .filter(|fields| fields.get("snake_id") == Some(&snake_id))
            .collect();
        let with_message = |message: &str| -> Vec<_> {
            lines
                .iter()
                .filter(|fields| fields.get("message").map(String::as_str) == Some(message))
                .collect()
        };
        let retried = with_message("Snake redirected a proxied move, retried directly");
        assert_eq!(retried.len(), 1, "{lines:?}");
        assert_eq!(retried[0]["metric_type"], "snake_redirect_retry");
        assert_eq!(retried[0]["outcome"], "snake_timeout");
        let stopped = with_message("Snake redirected a proxied call, not followed");
        assert_eq!(
            stopped
                .iter()
                .map(|fields| fields["call"].as_str())
                .collect::<Vec<_>>(),
            ["info", "start"]
        );
        for fields in retried.into_iter().chain(stopped) {
            assert_eq!(fields["region"], "us-east4");
            assert_eq!(fields["backend"], "cloud-run-us-east4");
            assert_eq!(fields["status"], "307");
            assert!(!fields.contains_key("url"), "{fields:?}");
        }
        // The direct calls failed and said so, without the redirect's URL.
        for message in [
            "Network error calling snake, using fallback",
            "Failed to call /start",
        ] {
            assert_eq!(with_message(message).len(), 1, "{message}: {lines:?}");
        }
        assert!(
            !lines.iter().any(|fields| {
                fields
                    .get("message")
                    .is_some_and(|message| message.starts_with("Engine proxy fault"))
            }),
            "{lines:?}"
        );
        // The query markers are the real check. reqwest takes the userinfo
        // out of a URL before it sends, so its errors never print that part.
        for part in ["query", "user", "pass"] {
            for side in ["from", "to"] {
                let marker = format!("{side}-{part}-{id}");
                let found = capture.log_lines_containing(&marker);
                assert!(found.is_empty(), "{marker} is in a log line: {found:?}");
            }
        }
    }

    /// A redirect's body is never used, so a stalled one costs nothing.
    #[tokio::test]
    async fn proxied_redirect_body_is_not_awaited() {
        let capture = crate::test_capture::Capture::shared();
        let snake_id = format!("snake-{}", uuid::Uuid::new_v4().simple());
        let snake = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"right"}"#))
            .expect(1)
            .mount(&snake)
            .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (move_done, wait_for_move) = tokio::sync::oneshot::channel::<()>();
        let proxy = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_full_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /elsewhere\r\nContent-Length: 100\r\nX-Battlesnake-Latency-Ms: 12\r\n\r\n",
                )
                .await
                .unwrap();
            // A closed socket would end the body instead of stalling it.
            let _ = wait_for_move.await;
        });
        let config = EngineProxyConfig {
            token: Some("sample-secret".to_string()),
            us_east4_url: format!("http://{address}"),
            europe_west4_url: format!("http://{address}"),
            ..Default::default()
        };
        let direct = client_builder().build().unwrap();
        let proxied = proxy_client(Duration::from_secs(2)).unwrap();
        let clients = ProxyClients {
            direct: &direct,
            east: &proxied,
            europe: &proxied,
            config: &config,
        };
        let result = request_move_routed(
            &clients,
            &test_endpoint(&snake_id, snake.uri(), EngineRegion::UsEast4),
            &create_test_engine_game_with_snakes(vec![&snake_id]),
            Duration::from_millis(500),
            Some(Direction::Left),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        move_done.send(()).expect("the proxy held its socket open");
        proxy.await.unwrap();

        assert_eq!(result.direction, Direction::Right);
        let retries: Vec<_> = capture
            .log_lines()
            .into_iter()
            .filter(|fields| fields.get("snake_id") == Some(&snake_id))
            .filter_map(|fields| fields.get("metric_type").cloned())
            .collect();
        assert_eq!(retries, ["snake_redirect_retry"], "not a proxy fault");
    }

    #[test]
    fn retry_outcome_covers_all_four_outcomes_and_precedence() {
        let result = |outcome: MoveOutcome| MoveResult {
            snake_id: "snake-1".to_string(),
            direction: Direction::Right,
            latency_ms: Some(120),
            shout: None,
            outcome,
        };
        let cases = [
            (MoveOutcome::TimedOut, "snake_timeout"),
            (MoveOutcome::Transport, "snake_timeout"),
            (MoveOutcome::HttpError { status_code: 500 }, "snake_error"),
            (
                MoveOutcome::Invalid { status_code: 200 },
                "invalid_response",
            ),
            (MoveOutcome::Ok { status_code: 200 }, "moved"),
        ];
        for (outcome, expected) in cases {
            assert_eq!(retry_outcome(&result(outcome)), expected);
        }
    }

    #[tokio::test]
    async fn routed_move_uses_proxy_headers_and_measured_latency() {
        let snake = MockServer::start().await;
        let proxy = MockServer::start().await;
        let target = format!("{}/move", snake.uri());
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("X-Request-URI", target.as_str()))
            .and(header("X-Battlesnake-Timeout-Ms", "500"))
            .and(header("X-Proxy-Authorization", "token sample-secret"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header(LATENCY_HEADER, "28")
                    .set_body_string(r#"{"move":"right"}"#),
            )
            .expect(1)
            .mount(&proxy)
            .await;
        let config = EngineProxyConfig {
            token: Some("sample-secret".to_string()),
            us_east4_url: proxy.uri(),
            europe_west4_url: proxy.uri(),
            ..Default::default()
        };
        let client = Client::new();
        let clients = ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config: &config,
        };
        let endpoint = SnakeEndpoint {
            snake_id: "snake-1".to_string(),
            url: snake.uri(),
            proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        };
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            Duration::from_millis(500),
            Some(Direction::Left),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert_eq!(result.direction, Direction::Right);
        assert_eq!(result.latency_ms, Some(28));
        assert!(!result.outcome.timed_out());
        assert!(!result.outcome.errored());
    }

    /// Each backend's calls go to its own URL, and its logs carry its own
    /// name next to the region. An AWS backend without a URL is called
    /// directly, never through another proxy.
    #[tokio::test]
    async fn aws_backend_uses_its_own_proxy_and_name() {
        let capture = crate::test_capture::Capture::shared();
        let answer = |direction: &str| {
            ResponseTemplate::new(200)
                .insert_header(LATENCY_HEADER, "28")
                .set_body_string(format!(r#"{{"move":"{direction}"}}"#))
        };
        let (cloud_run, aws, snake) = (
            MockServer::start().await,
            MockServer::start().await,
            MockServer::start().await,
        );
        for (server, direction) in [(&cloud_run, "left"), (&aws, "right"), (&snake, "down")] {
            Mock::given(method("POST"))
                .respond_with(answer(direction))
                .expect(1)
                .mount(server)
                .await;
        }
        let configured = EngineProxyConfig {
            token: Some("sample-secret".to_string()),
            us_east4_url: cloud_run.uri(),
            aws_us_east_1_url: Some(aws.uri()),
            ..Default::default()
        };
        let unconfigured = EngineProxyConfig {
            aws_us_east_1_url: None,
            ..configured.clone()
        };
        let client = Client::new();
        let clients = |config| ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config,
        };
        let snake_id = format!("snake-{}", uuid::Uuid::new_v4().simple());
        let mut endpoint = test_endpoint(&snake_id, snake.uri(), EngineRegion::UsEast4);
        let game = create_test_engine_game_with_snakes(vec![&snake_id]);
        for (config, backend, direction) in [
            (&configured, ProxyBackend::CloudRunUsEast4, Direction::Left),
            (&configured, ProxyBackend::AwsUsEast1, Direction::Right),
            (&unconfigured, ProxyBackend::AwsUsEast1, Direction::Down),
        ] {
            endpoint.proxy_backend = Some(backend);
            let result = request_move_routed(
                &clients(config),
                &endpoint,
                &game,
                Duration::from_millis(500),
                None,
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            assert_eq!(result.direction, direction, "{backend:?}");
        }

        // A lifecycle fault names the AWS backend too.
        let broken = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(502))
            .expect(1)
            .mount(&broken)
            .await;
        let config = EngineProxyConfig {
            aws_us_east_1_url: Some(broken.uri()),
            ..configured.clone()
        };
        request_start_routed_parallel(
            &clients(&config),
            &game,
            std::slice::from_ref(&endpoint),
            Duration::from_millis(500),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        let lines = capture.log_lines();
        let fault = lines
            .iter()
            .find(|fields| {
                fields.get("snake_id") == Some(&snake_id)
                    && fields.get("message").map(String::as_str)
                        == Some("Engine proxy fault, using fallback")
            })
            .expect("fault log");
        assert_eq!(fault.get("region").map(String::as_str), Some("us-east4"));
        assert_eq!(
            fault.get("backend").map(String::as_str),
            Some("aws-us-east-1")
        );
    }

    #[tokio::test]
    async fn proxy_failure_classes_and_auth_retry() {
        let snake = MockServer::start().await;
        // Only the 407 iteration retries direct (504/502 are snake-side and
        // keep the fallback): .expect(1) pins exactly one direct call across
        // the whole loop.
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"up"}"#))
            .expect(1)
            .mount(&snake)
            .await;
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        for (status, measured, error, direction, timed_out, latency) in [
            (504, true, true, Direction::Left, true, None),
            (502, true, true, Direction::Left, true, None),
            (407, false, false, Direction::Up, false, Some(0)),
        ] {
            let proxy = MockServer::start().await;
            let mut response = ResponseTemplate::new(status);
            if measured {
                response = response.insert_header(LATENCY_HEADER, "35");
            }
            if error {
                response = response.insert_header(SERVER_ERROR_HEADER, "true");
            }
            Mock::given(method("POST"))
                .respond_with(response)
                .expect(1)
                .mount(&proxy)
                .await;
            let config = EngineProxyConfig {
                token: Some("sample-secret".to_string()),
                us_east4_url: proxy.uri(),
                europe_west4_url: proxy.uri(),
                ..Default::default()
            };
            let client = Client::new();
            let clients = ProxyClients {
                direct: &client,
                east: &client,
                europe: &client,
                config: &config,
            };
            let endpoint = SnakeEndpoint {
                snake_id: "snake-1".to_string(),
                url: snake.uri(),
                proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
                battlesnake_id: uuid::Uuid::new_v4(),
                user_id: uuid::Uuid::new_v4(),
            };
            let result = request_move_routed(
                &clients,
                &endpoint,
                &game,
                Duration::from_millis(500),
                Some(Direction::Left),
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            assert_eq!(result.direction, direction);
            assert_eq!(result.outcome.timed_out(), timed_out);
            // Transport failures are timeouts, and the 407 retry reached a
            // healthy snake: neither is an unusable answer.
            assert!(!result.outcome.errored());
            if status != 407 {
                assert_eq!(result.latency_ms, latency);
            }
        }
    }

    #[tokio::test]
    async fn forwarded_snake_statuses_are_not_proxy_faults() {
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        for status in [407, 500, 504] {
            let proxy = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header(LATENCY_HEADER, "41")
                        .set_body_string(r#"{"move":"down"}"#),
                )
                .expect(1)
                .mount(&proxy)
                .await;
            let config = EngineProxyConfig {
                token: Some("secret".to_string()),
                us_east4_url: proxy.uri(),
                europe_west4_url: proxy.uri(),
                ..Default::default()
            };
            let client = Client::new();
            let clients = ProxyClients {
                direct: &client,
                east: &client,
                europe: &client,
                config: &config,
            };
            let endpoint = SnakeEndpoint {
                snake_id: "snake-1".to_string(),
                url: "https://unreachable.example".to_string(),
                proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
                battlesnake_id: uuid::Uuid::new_v4(),
                user_id: uuid::Uuid::new_v4(),
            };
            let result = request_move_routed(
                &clients,
                &endpoint,
                &game,
                Duration::from_millis(500),
                None,
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            assert_eq!(result.direction, Direction::Down);
            assert_eq!(result.latency_ms, Some(41));
            assert!(!result.outcome.timed_out());
            // The move is still used, but a non-2xx answer is the snake erroring.
            assert_eq!(
                result.outcome,
                MoveOutcome::HttpError {
                    status_code: status
                }
            );
        }
    }

    #[tokio::test]
    async fn west_and_unset_token_bypass_proxy() {
        let snake = MockServer::start().await;
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"up"}"#))
            .expect(2)
            .mount(&snake)
            .await;
        let client = Client::new();
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        for (region, token) in [
            (EngineRegion::UsWest1, Some("secret".to_string())),
            (EngineRegion::UsEast4, None),
        ] {
            let config = EngineProxyConfig {
                token,
                us_east4_url: proxy.uri(),
                europe_west4_url: proxy.uri(),
                ..Default::default()
            };
            let clients = ProxyClients {
                direct: &client,
                east: &client,
                europe: &client,
                config: &config,
            };
            let endpoint = SnakeEndpoint {
                snake_id: "snake-1".to_string(),
                url: snake.uri(),
                proxy_backend: ProxyBackend::cloud_run(region),
                battlesnake_id: uuid::Uuid::new_v4(),
                user_id: uuid::Uuid::new_v4(),
            };
            let result = request_move_routed(
                &clients,
                &endpoint,
                &game,
                Duration::from_millis(500),
                None,
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            assert_eq!(result.direction, Direction::Up);
        }
        assert!(proxy.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn hanging_proxy_retries_direct_with_fresh_full_timeout() {
        // A proxy that never answers trips the local guard at timeout+300ms
        // (500ms here). The /move retry must get the snake's full timeout
        // again, not the budget left after the guard: the snake's 120ms reply
        // cannot fit in a zero-or-negative leftover, so a leftover-budget bug
        // times the direct call out and falls back to Left.
        let snake = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"move":"right"}"#)
                    .set_delay(Duration::from_millis(120)),
            )
            .expect(1)
            .mount(&snake)
            .await;
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&proxy)
            .await;
        let config = EngineProxyConfig {
            token: Some("secret".to_string()),
            us_east4_url: proxy.uri(),
            europe_west4_url: proxy.uri(),
            ..Default::default()
        };
        let client = Client::new();
        let clients = ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config: &config,
        };
        let endpoint = SnakeEndpoint {
            snake_id: "snake-1".to_string(),
            url: snake.uri(),
            proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        };
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let start = Instant::now();
        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            Duration::from_millis(200),
            Some(Direction::Left),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        // Worst case is the 500ms guard plus the 200ms fresh timeout; the
        // assert is ~3x that budget for slow hosts.
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(result.direction, Direction::Right);
        assert!(!result.outcome.timed_out());
        assert!(
            !result.outcome.errored(),
            "a proxy fault is never the snake's error"
        );
        // The latency is measured on the direct call (wiremock's delay is a
        // floor, so the reply cannot arrive before 120ms); the proxy never
        // sent one. A lower bound also proves the fresh-timeout retry: a
        // leftover-budget retry would time out and report None.
        let latency = result
            .latency_ms
            .expect("direct retry reports measured latency");
        assert!(
            latency >= 100,
            "direct latency {latency}ms should cover the 120ms snake delay"
        );
    }

    #[tokio::test]
    async fn measured_450ms_move_survives_proxy_transit() {
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header(LATENCY_HEADER, "450")
                    .set_body_string(r#"{"move":"up"}"#)
                    .set_delay(Duration::from_millis(640)),
            )
            .mount(&proxy)
            .await;
        let config = EngineProxyConfig {
            token: Some("secret".to_string()),
            us_east4_url: proxy.uri(),
            europe_west4_url: proxy.uri(),
            ..Default::default()
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let clients = ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config: &config,
        };
        let endpoint = SnakeEndpoint {
            snake_id: "snake-1".to_string(),
            url: "https://snake.example".to_string(),
            proxy_backend: Some(ProxyBackend::CloudRunEuropeWest4),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        };
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            Duration::from_millis(500),
            None,
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert_eq!(result.direction, Direction::Up);
        assert_eq!(result.latency_ms, Some(450));
        assert!(!result.outcome.timed_out());
    }

    #[tokio::test]
    async fn snake_requests_identify_as_arena() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .and(header("user-agent", USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"left"}"#))
            .mount(&server)
            .await;
        let client = client_builder().build().unwrap();
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let result = request_move(
            &client,
            &server.uri(),
            &game,
            "snake-1",
            Duration::from_secs(2),
            None,
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert_eq!(result.direction, Direction::Left);
        assert!(USER_AGENT.starts_with("BattlesnakeArena/"));
    }

    #[tokio::test]
    async fn stalled_proxy_body_is_caught_by_local_guard() {
        // Headers arrive (with a stale proxy-measured 20ms) but the body
        // never does; the guard fires at timeout+300ms and the /move
        // retries directly. The turn's recorded latency must be the direct
        // call's (~50ms), not the stale proxy header value.
        let snake = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"move":"right"}"#)
                    .set_delay(Duration::from_millis(50)),
            )
            .expect(1)
            .mount(&snake)
            .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nX-Battlesnake-Latency-Ms: 20\r\n\r\n")
                .await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let config = EngineProxyConfig {
            token: Some("secret".to_string()),
            us_east4_url: format!("http://{address}"),
            europe_west4_url: format!("http://{address}"),
            ..Default::default()
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let clients = ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config: &config,
        };
        let endpoint = SnakeEndpoint {
            snake_id: "snake-1".to_string(),
            url: snake.uri(),
            proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        };
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let started = Instant::now();
        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            Duration::from_millis(100),
            Some(Direction::Left),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        // Worst case is the 400ms guard plus the 100ms fresh timeout; the
        // assert is ~3x that budget for slow hosts.
        assert!(started.elapsed() < Duration::from_millis(1500));
        assert_eq!(result.direction, Direction::Right);
        assert!(!result.outcome.timed_out());
        assert!(
            !result.outcome.errored(),
            "a proxy fault is never the snake's error"
        );
        let latency = result
            .latency_ms
            .expect("direct retry reports measured latency");
        assert!(
            latency >= 40,
            "direct latency {latency}ms should cover the 50ms snake delay, not the stale 20ms proxy header"
        );
    }

    #[tokio::test]
    async fn bare_407_retries_direct_without_waiting_for_body() {
        let snake = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"right"}"#))
            .expect(1)
            .mount(&snake)
            .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 100\r\n\r\n",
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let config = EngineProxyConfig {
            token: Some("bad-token".to_string()),
            us_east4_url: format!("http://{address}"),
            europe_west4_url: format!("http://{address}"),
            ..Default::default()
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let clients = ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config: &config,
        };
        let endpoint = SnakeEndpoint {
            snake_id: "snake-1".to_string(),
            url: snake.uri(),
            proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        };
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let started = Instant::now();
        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            Duration::from_millis(500),
            None,
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(result.direction, Direction::Right);
    }

    #[tokio::test]
    async fn proxy_reset_retries_direct_once() {
        // A proxy that accepts the connection then drops it without writing
        // anything is a transport fault: exactly one direct retry, and the
        // snake's real move (Right, not the Left fallback) is used.
        let snake = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"right"}"#))
            .expect(1)
            .mount(&snake)
            .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);
        });
        let config = EngineProxyConfig {
            token: Some("secret".to_string()),
            us_east4_url: format!("http://{address}"),
            europe_west4_url: format!("http://{address}"),
            ..Default::default()
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let clients = ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config: &config,
        };
        let endpoint = SnakeEndpoint {
            snake_id: "snake-1".to_string(),
            url: snake.uri(),
            proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        };
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            Duration::from_millis(500),
            Some(Direction::Left),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert_eq!(result.direction, Direction::Right);
        assert!(!result.outcome.timed_out());
        assert!(!result.outcome.errored());
        assert!(result.latency_ms.is_some());
    }

    #[tokio::test]
    async fn bare_proxy_500_retries_direct_once() {
        // A bare non-407 status with no latency header is a proxy fault
        // (kind=response): exactly one direct retry, and the snake's real
        // move is used.
        let snake = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"right"}"#))
            .expect(1)
            .mount(&snake)
            .await;
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&proxy)
            .await;
        let config = EngineProxyConfig {
            token: Some("secret".to_string()),
            us_east4_url: proxy.uri(),
            europe_west4_url: proxy.uri(),
            ..Default::default()
        };
        let client = Client::new();
        let clients = ProxyClients {
            direct: &client,
            east: &client,
            europe: &client,
            config: &config,
        };
        let endpoint = SnakeEndpoint {
            snake_id: "snake-1".to_string(),
            url: snake.uri(),
            proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        };
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let result = request_move_routed(
            &clients,
            &endpoint,
            &game,
            Duration::from_millis(500),
            Some(Direction::Left),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert_eq!(result.direction, Direction::Right);
        assert!(!result.outcome.timed_out());
        assert!(!result.outcome.errored());
        assert!(result.latency_ms.is_some());
    }

    #[tokio::test]
    async fn snake_transport_failures_do_not_retry_direct() {
        // 504/502 with latency + X-Battlesnake-Server-Error are real snake
        // timeouts/errors carried by the proxy: never retried, today's
        // fallback. (The arm hardcodes timed_out=true for both statuses —
        // 502 classifies as timed_out:false but is treated the same.)
        for status in [504, 502] {
            let snake = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/move"))
                .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"right"}"#))
                .expect(0)
                .mount(&snake)
                .await;
            let proxy = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header(LATENCY_HEADER, "35")
                        .insert_header(SERVER_ERROR_HEADER, "true"),
                )
                .expect(1)
                .mount(&proxy)
                .await;
            let config = EngineProxyConfig {
                token: Some("secret".to_string()),
                us_east4_url: proxy.uri(),
                europe_west4_url: proxy.uri(),
                ..Default::default()
            };
            let client = Client::new();
            let clients = ProxyClients {
                direct: &client,
                east: &client,
                europe: &client,
                config: &config,
            };
            let endpoint = SnakeEndpoint {
                snake_id: "snake-1".to_string(),
                url: snake.uri(),
                proxy_backend: Some(ProxyBackend::CloudRunUsEast4),
                battlesnake_id: uuid::Uuid::new_v4(),
                user_id: uuid::Uuid::new_v4(),
            };
            let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
            let result = request_move_routed(
                &clients,
                &endpoint,
                &game,
                Duration::from_millis(500),
                Some(Direction::Left),
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            assert_eq!(result.direction, Direction::Left, "status {status}");
            assert!(result.outcome.timed_out(), "status {status}");
            assert_eq!(
                result.outcome,
                if status == 504 {
                    MoveOutcome::TimedOut
                } else {
                    MoveOutcome::Transport
                },
                "status {status}"
            );
            assert_eq!(result.latency_ms, None, "status {status}");
            assert!(!result.outcome.errored(), "status {status}");
        }
    }
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn oversized_info_response_is_rejected() {
        let server = MockServer::start().await;
        let body = format!(
            "{}{{\"color\":\"#ff00ff\"}}",
            " ".repeat(BODY_READ_CAP_BYTES)
        );
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;

        let snake = test_endpoint("snake-1", server.uri(), EngineRegion::UsWest1);
        let result = request_info(&Client::new(), &snake, Duration::from_secs(2)).await;

        assert!(result.is_none());
    }

    fn test_endpoint(snake_id: &str, url: String, engine_region: EngineRegion) -> SnakeEndpoint {
        SnakeEndpoint {
            snake_id: snake_id.to_string(),
            url,
            proxy_backend: ProxyBackend::cloud_run(engine_region),
            battlesnake_id: uuid::Uuid::new_v4(),
            user_id: uuid::Uuid::new_v4(),
        }
    }

    #[test]
    fn log_safe_url_keeps_scheme_host_port_and_path_only() {
        for (raw, expected) in [
            (
                "https://user:pass@snake.example.com:8443/api/v1?token=secret#frag",
                "https://snake.example.com:8443/api/v1",
            ),
            (
                "http://user@snake.example.com/",
                "http://snake.example.com/",
            ),
            (
                "https://snake.example.com?key=secret",
                "https://snake.example.com/",
            ),
            (
                "https://snake.example.com/x#frag",
                "https://snake.example.com/x",
            ),
            (
                "https://snake.example.com:443/x",
                "https://snake.example.com/x",
            ),
            ("http://[::1]:8000/snake", "http://[::1]:8000/snake"),
            ("http://127.0.0.1:8000", "http://127.0.0.1:8000/"),
            ("not a url?token=secret", UNLOGGABLE_URL),
            ("localhost:8000?token=secret", UNLOGGABLE_URL),
            ("mailto:someone@example.com", UNLOGGABLE_URL),
            ("http://exa mple.com/?token=secret", UNLOGGABLE_URL),
            ("", UNLOGGABLE_URL),
        ] {
            assert_eq!(log_safe_url(raw), expected, "{raw}");
        }
    }

    /// Drives every snake-URL warn with a URL that carries credentials in
    /// its userinfo, query and fragment: none of them may reach a log line,
    /// and each warn logs the `scheme://host:port/path` form instead.
    #[tokio::test]
    async fn snake_url_warns_log_scheme_host_port_and_path_only() {
        let capture = crate::test_capture::Capture::shared();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let snake_id = format!("snake-{id}");
        let urls = |origin: &str, case: &str| {
            (
                format!(
                    "http://user-{id}:pass-{id}@{origin}/{case}-{id}?token=secret-{id}#frag-{id}"
                ),
                format!("http://{origin}/{case}-{id}"),
            )
        };
        let client = Client::new();
        let timeout = Duration::from_millis(300);
        // (message, logged url, whether the line names the battlesnake)
        let mut expected = Vec::new();

        let garbage = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&garbage)
            .await;
        let slow = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
            .mount(&slow)
            .await;
        // A freed port refuses the connection.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused = listener.local_addr().unwrap().to_string();
        drop(listener);

        for (origin, case, message) in [
            (
                garbage.address().to_string(),
                "garbage",
                "Failed to parse snake info response",
            ),
            (
                slow.address().to_string(),
                "slow",
                "Timeout fetching snake info",
            ),
            (
                refused.clone(),
                "refused",
                "Network error fetching snake info",
            ),
        ] {
            let (url, safe) = urls(&origin, case);
            let snake = test_endpoint(&snake_id, url, EngineRegion::UsWest1);
            assert!(request_info(&client, &snake, timeout).await.is_none());
            expected.push((message, safe, true));
        }

        let (url, safe) = urls(&refused, "lifecycle");
        let game = create_test_engine_game_with_snakes(vec![snake_id.as_str()]);
        let (contexts, customizations) = (HashMap::new(), HashMap::new());
        request_move(
            &client,
            &url,
            &game,
            &snake_id,
            timeout,
            None,
            &contexts,
            &customizations,
        )
        .await;
        request_start(
            &client,
            &url,
            &game,
            &snake_id,
            timeout,
            &contexts,
            &customizations,
        )
        .await;
        request_end(
            &client,
            &url,
            &game,
            &snake_id,
            timeout,
            &contexts,
            &customizations,
        )
        .await;
        for (path, message) in [
            ("move", "Network error calling snake, using fallback"),
            ("start", "Failed to call /start"),
            ("end", "Failed to call /end"),
        ] {
            expected.push((message, format!("{safe}/{path}"), false));
        }

        // Proxied /info: the proxy relays an unparsable body, a snake
        // timeout, and a snake transport error.
        for (case, status, snake_failed, message) in [
            (
                "proxied-garbage",
                200,
                false,
                "Failed to parse snake info response",
            ),
            ("proxied-timeout", 504, true, "Timeout fetching snake info"),
            (
                "proxied-error",
                502,
                true,
                "Network error fetching snake info",
            ),
        ] {
            let proxy = MockServer::start().await;
            let mut response = ResponseTemplate::new(status)
                .insert_header(LATENCY_HEADER, "5")
                .set_body_string("not json");
            if snake_failed {
                response = response.insert_header(SERVER_ERROR_HEADER, "true");
            }
            Mock::given(method("GET"))
                .respond_with(response)
                .expect(1)
                .mount(&proxy)
                .await;
            let config = EngineProxyConfig {
                token: Some("secret".to_string()),
                us_east4_url: proxy.uri(),
                europe_west4_url: proxy.uri(),
                ..Default::default()
            };
            let clients = ProxyClients {
                direct: &client,
                east: &client,
                europe: &client,
                config: &config,
            };
            let (url, safe) = urls(&refused, case);
            let snake = test_endpoint(&snake_id, url, EngineRegion::UsEast4);
            assert!(
                request_info_routed(&clients, &snake, timeout)
                    .await
                    .is_none()
            );
            expected.push((message, safe, true));
        }

        for secret in ["user", "pass", "secret", "frag"].map(|part| format!("{part}-{id}")) {
            let leaked = capture.log_lines_containing(&secret);
            assert!(leaked.is_empty(), "{secret} reached a log line: {leaked:?}");
        }
        let lines: Vec<_> = capture
            .log_lines()
            .into_iter()
            .filter(|fields| fields.get("snake_id") == Some(&snake_id))
            .collect();
        for (message, safe, names_battlesnake) in expected {
            assert!(
                lines.iter().any(|fields| {
                    fields.get("message").map(String::as_str) == Some(message)
                        && fields.get("url") == Some(&safe)
                        && fields.contains_key("battlesnake_id") == names_battlesnake
                }),
                "no {message:?} line with url={safe}: {lines:?}"
            );
        }
    }

    /// The refused direct retry cannot receive a request. Check the full
    /// proxy target on the wire and the built retry URL in the warning.
    #[tokio::test]
    async fn proxied_move_failures_never_log_url_credentials() {
        let capture = crate::test_capture::Capture::shared();
        let client = Client::new();
        for (response, outcome) in [
            (
                ResponseTemplate::new(504)
                    .insert_header(LATENCY_HEADER, "500")
                    .insert_header(SERVER_ERROR_HEADER, "true"),
                MoveOutcome::TimedOut,
            ),
            (ResponseTemplate::new(502), MoveOutcome::Transport),
        ] {
            let proxy = MockServer::start().await;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = listener.local_addr().unwrap();
            drop(listener);
            let id = uuid::Uuid::new_v4().simple().to_string();
            let snake_id = format!("snake-{id}");
            let base = format!("http://user-{id}:pass-{id}@{origin}/proxied-{id}");
            let full_target = format!("{base}/move?token=secret-{id}");
            let safe_move = format!("http://{origin}/proxied-{id}/move");
            let endpoint = test_endpoint(
                &snake_id,
                format!("{base}?token=secret-{id}"),
                EngineRegion::UsEast4,
            );
            Mock::given(method("POST"))
                .and(path("/"))
                .and(header("X-Request-URI", full_target.as_str()))
                .respond_with(response)
                .expect(1)
                .mount(&proxy)
                .await;
            let config = EngineProxyConfig {
                token: Some("pin-token-2139".to_string()),
                us_east4_url: proxy.uri(),
                europe_west4_url: proxy.uri(),
                ..Default::default()
            };
            let clients = ProxyClients {
                direct: &client,
                east: &client,
                europe: &client,
                config: &config,
            };
            let game = create_test_engine_game_with_snakes(vec![&snake_id]);
            let pre_len = capture.log_lines().len();
            let result = request_move_routed(
                &clients,
                &endpoint,
                &game,
                Duration::from_millis(500),
                Some(Direction::Left),
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            assert_eq!(result.outcome, outcome);
            for part in ["user", "pass", "secret"] {
                assert!(
                    capture
                        .log_lines_containing(&format!("{part}-{id}"))
                        .is_empty(),
                    "{part} leaked"
                );
            }
            let lines = capture.log_lines();
            let event = |message: &str| {
                lines[pre_len..]
                    .iter()
                    .find(|fields| {
                        fields.get("snake_id") == Some(&snake_id)
                            && fields.get("message").map(String::as_str) == Some(message)
                    })
                    .unwrap_or_else(|| panic!("missing {message}"))
            };
            if outcome == MoveOutcome::TimedOut {
                let timeout = event("Snake timed out, using fallback");
                assert!(!timeout.contains_key("url"));
                assert_eq!(timeout.get("region").map(String::as_str), Some("us-east4"));
                assert_eq!(
                    timeout.get("backend").map(String::as_str),
                    Some("cloud-run-us-east4")
                );
            } else {
                let network = event("Network error calling snake, using fallback");
                assert_eq!(network.get("url"), Some(&safe_move));
                let retried = event("Engine proxy fault, retried directly");
                assert!(!retried.contains_key("url"));
                assert_eq!(retried.get("region").map(String::as_str), Some("us-east4"));
                assert_eq!(
                    retried.get("backend").map(String::as_str),
                    Some("cloud-run-us-east4")
                );
            }
        }
    }

    #[tokio::test]
    async fn oversized_move_response_uses_fallback() {
        let server = MockServer::start().await;
        let body = format!(
            "{}{{\"move\":\"up\",\"shout\":\"oops\"}}",
            " ".repeat(BODY_READ_CAP_BYTES)
        );
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);

        let result = request_move(
            &Client::new(),
            &server.uri(),
            &game,
            "snake-1",
            Duration::from_secs(2),
            Some(Direction::Left),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;

        assert_eq!(result.direction, Direction::Left);
        assert!(result.shout.is_none());
        assert!(!result.outcome.timed_out());
        assert_eq!(result.outcome, MoveOutcome::Invalid { status_code: 200 });
        assert!(result.latency_ms.is_some());
    }

    #[tokio::test]
    async fn unusable_move_answers_are_errored_but_not_timed_out() {
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        for (status, body, expected) in [
            (
                200,
                r#"{"move":"up"}"#,
                MoveOutcome::Ok { status_code: 200 },
            ),
            (
                200,
                r#"{"move":"DOWN","shout":"hi"}"#,
                MoveOutcome::Ok { status_code: 200 },
            ),
            (
                201,
                r#"{"move":"left"}"#,
                MoveOutcome::Ok { status_code: 201 },
            ),
            (
                200,
                r#"{"move":"north"}"#,
                MoveOutcome::Invalid { status_code: 200 },
            ),
            (
                200,
                r#"{"shout":"no move"}"#,
                MoveOutcome::Invalid { status_code: 200 },
            ),
            (200, "not json", MoveOutcome::Invalid { status_code: 200 }),
            (
                500,
                r#"{"move":"up"}"#,
                MoveOutcome::HttpError { status_code: 500 },
            ),
            (
                500,
                "Internal Server Error",
                MoveOutcome::HttpError { status_code: 500 },
            ),
            (404, "", MoveOutcome::HttpError { status_code: 404 }),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/move"))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .mount(&server)
                .await;
            let result = request_move(
                &Client::new(),
                &server.uri(),
                &game,
                "snake-1",
                Duration::from_secs(2),
                Some(Direction::Left),
                &HashMap::new(),
                &HashMap::new(),
            )
            .await;
            assert_eq!(result.outcome, expected, "{status} {body}");
            assert!(!result.outcome.timed_out(), "{status} {body}");
            assert!(result.latency_ms.is_some(), "{status} {body}");
        }
    }

    #[tokio::test]
    async fn timed_out_move_is_not_errored() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"move":"up"}"#)
                    .set_delay(Duration::from_millis(500)),
            )
            .mount(&server)
            .await;
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let result = request_move(
            &Client::new(),
            &server.uri(),
            &game,
            "snake-1",
            Duration::from_millis(50),
            None,
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert!(result.outcome.timed_out());
        assert!(!result.outcome.errored());
    }

    /// Read one full HTTP request (headers + Content-Length body) off the
    /// stream. hyper rejects a response that arrives while the request is
    /// still being written (`UnexpectedMessage` → transport error), so a
    /// raw-TCP mock must consume the whole request before answering — a
    /// single `read` can return just the first TCP segment of a
    /// multi-segment request body (the ~2 KB wire Game body spans two).
    async fn read_full_request(stream: &mut tokio::net::TcpStream) {
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
                continue;
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let content_length = headers
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                .and_then(|l| l.split(':').nth(1))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= header_end + 4 + content_length {
                return;
            }
            let n = stream.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// DEV-2184 success criterion: headers arrive immediately, the body
    /// stalls past the move timeout. The move timeout must cover the body
    /// phase — `MoveOutcome::TimedOut` with the real elapsed time, not the
    /// pre-fix errored-200 with header-time latency.
    #[tokio::test]
    async fn stalled_move_body_times_out_with_real_elapsed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let body = br#"{"move":"left"}"#;
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_full_request(&mut stream).await;
            stream
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            // The client is long gone by now; the write may fail.
            let _ = stream.write_all(body).await;
        });
        // The 2s outer client timeout is load-bearing: a deadline-path
        // test must fail fast, never hang.
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let started = Instant::now();
        let result = request_move(
            &client,
            &format!("http://{address}"),
            &game,
            "snake-1",
            Duration::from_millis(500),
            Some(Direction::Right),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(result.direction, Direction::Right, "fallback move");
        assert_eq!(result.outcome, MoveOutcome::TimedOut);
        assert!(
            result.latency_ms.is_some_and(|ms| ms >= 500),
            "timeout records the real elapsed time: {:?}",
            result.latency_ms
        );
        assert!(!result.outcome.errored());
    }

    /// DEV-2184: latency is measured at body completion, not at header
    /// arrival — headers at ~0ms and a body at ~250ms must report a
    /// >= 240ms latency (a header-time measurement would read ≪ 240).
    #[tokio::test]
    async fn move_latency_measured_at_body_completion() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let body = br#"{"move":"left"}"#;
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_full_request(&mut stream).await;
            stream
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
            stream.write_all(body).await.unwrap();
        });
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let result = request_move(
            &client,
            &format!("http://{address}"),
            &game,
            "snake-1",
            Duration::from_millis(500),
            Some(Direction::Right),
            &HashMap::new(),
            &HashMap::new(),
        )
        .await;
        assert_eq!(
            result.direction,
            Direction::Left,
            "the move comes from the body"
        );
        assert_eq!(result.outcome, MoveOutcome::Ok { status_code: 200 });
        assert!(
            result.latency_ms.is_some_and(|ms| ms >= 240),
            "latency measured at body completion: {:?}",
            result.latency_ms
        );
    }

    fn create_test_engine_game_with_snakes(snake_ids: Vec<&str>) -> EngineGame {
        use rules::{BoardState, EliminationCause, Point, Snake, StandardSettings};

        let snakes: Vec<Snake> = snake_ids
            .iter()
            .map(|id| Snake {
                id: id.to_string(),
                body: vec![Point::new(5, 5), Point::new(5, 4), Point::new(5, 3)],
                health: 100,
                eliminated_cause: EliminationCause::NotEliminated,
                eliminated_by: String::new(),
                eliminated_on_turn: 0,
            })
            .collect();

        let mut snake_names = std::collections::HashMap::new();
        for id in &snake_ids {
            snake_names.insert(id.to_string(), format!("Snake {}", id));
        }

        EngineGame {
            board: BoardState {
                turn: 5,
                width: 11,
                height: 11,
                food: vec![Point::new(3, 3)],
                snakes,
                hazards: vec![],
            },
            meta: crate::engine::GameMeta {
                game_id: "test-game".to_string(),
                mode: engine_core::GameMode::Standard,
                game_over_rule: engine_core::GameMode::Standard.default_game_over_rule(),
                timeout: 500,
                settings: StandardSettings::default(),
                royale: None,
                source: crate::engine::GameSource::Custom,
            },
            snake_names,
        }
    }

    #[test]
    fn test_parse_direction() {
        assert_eq!(parse_direction("up"), Some(Direction::Up));
        assert_eq!(parse_direction("UP"), Some(Direction::Up));
        assert_eq!(parse_direction("Down"), Some(Direction::Down));
        assert_eq!(parse_direction("left"), Some(Direction::Left));
        assert_eq!(parse_direction("RIGHT"), Some(Direction::Right));
        assert_eq!(parse_direction("invalid"), None);
        assert_eq!(parse_direction(""), None);
    }

    #[test]
    fn test_move_result_clone() {
        let result = MoveResult {
            snake_id: "test".to_string(),
            direction: Direction::Up,
            latency_ms: Some(100),
            shout: Some("hello".to_string()),
            outcome: MoveOutcome::Ok { status_code: 200 },
        };
        let cloned = result.clone();
        assert_eq!(cloned.snake_id, "test");
        assert_eq!(cloned.direction, Direction::Up);
        assert_eq!(cloned.latency_ms, Some(100));
        assert!(!cloned.outcome.timed_out());
        assert_eq!(cloned.outcome, MoveOutcome::Ok { status_code: 200 });
        assert_eq!(cloned.shout, Some("hello".to_string()));
    }

    #[test]
    fn test_build_request_for_snake_sets_you_field() {
        let game = create_test_engine_game_with_snakes(vec!["snake-1", "snake-2"]);
        let contexts = HashMap::<String, wire::SnakeContext>::new();

        // Build request for snake2 - the `you` field should be snake2
        let customizations = HashMap::new();
        let request = build_request_for_snake(&game, "snake-2", &contexts, &customizations);

        assert_eq!(request.you.id, "snake-2");
        assert_eq!(request.you.name, "Snake snake-2");
        // Board should be preserved
        assert_eq!(request.board.snakes.len(), 2);
        assert_eq!(request.turn, 5);
        assert_eq!(request.game.id, "test-game");
    }

    #[test]
    fn test_build_request_for_snake_preserves_board() {
        let game = create_test_engine_game_with_snakes(vec!["snake-1"]);
        let contexts = HashMap::<String, wire::SnakeContext>::new();

        let customizations = HashMap::new();
        let request = build_request_for_snake(&game, "snake-1", &contexts, &customizations);

        // All board properties should be preserved
        assert_eq!(request.board.height, 11);
        assert_eq!(request.board.width, 11);
        assert_eq!(request.board.food.len(), 1);
        assert_eq!(request.board.food[0].x, 3);
        assert_eq!(request.board.food[0].y, 3);
    }

    #[test]
    fn test_move_response_deserialization() {
        let json = r#"{"move": "up"}"#;
        let response: MoveResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.direction, "up");
        assert!(response.shout.is_none());
    }

    #[test]
    fn test_move_response_deserialization_with_shout() {
        let json = r#"{"move": "down", "shout": "I'm coming for you!"}"#;
        let response: MoveResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.direction, "down");
        assert_eq!(response.shout, Some("I'm coming for you!".to_string()));
    }

    // === Shout sanitization (DEV-1297) ===

    #[test]
    fn sanitize_shout_none_and_empty_stay_none() {
        assert_eq!(sanitize_shout(None), None);
        assert_eq!(sanitize_shout(Some(String::new())), None);
        assert_eq!(sanitize_shout(Some("   \t ".to_string())), None);
        // Zero-width-only input has nothing printable left.
        assert_eq!(
            sanitize_shout(Some("\u{200B}\u{FEFF}\u{2060}".to_string())),
            None
        );
    }

    #[test]
    fn sanitize_shout_strips_control_and_zero_width() {
        let out = sanitize_shout(Some("a\u{0000}b\u{001F}c\u{007F}d\u{009C}".to_string()));
        assert_eq!(out.as_deref(), Some("abcd"));
        let out = sanitize_shout(Some("a\u{200B}b\u{FEFF}c\u{2060}d".to_string()));
        assert_eq!(out.as_deref(), Some("abcd"));
        // A 4-byte emoji survives untouched.
        let out = sanitize_shout(Some("\u{1F40D} rules".to_string()));
        assert_eq!(out.as_deref(), Some("\u{1F40D} rules"));
    }

    #[test]
    fn sanitize_shout_strips_bidi_override_and_tag_characters() {
        // RLO + "kcuf": what a human sees (and what Jev must judge) is "kcuf".
        let out = sanitize_shout(Some("\u{202E}kcuf".to_string()));
        assert_eq!(out.as_deref(), Some("kcuf"));
        // A run of Unicode tag characters (ASCII smuggling) disappears.
        let out = sanitize_shout(Some("ok\u{E0041}\u{E0042}!".to_string()));
        assert_eq!(out.as_deref(), Some("ok!"));
    }

    #[test]
    fn sanitize_shout_maps_line_separators_to_spaces() {
        // U+2028/U+2029 are separators, not deletions.
        let out = sanitize_shout(Some("gg\u{2028}wp\u{2029}gg".to_string()));
        assert_eq!(out.as_deref(), Some("gg wp gg"));
    }

    #[test]
    fn sanitize_shout_preserves_multi_codepoint_emoji() {
        // Family emoji joined with ZWJ must survive byte-identical.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let out = sanitize_shout(Some(family.to_string()));
        assert_eq!(out.as_deref(), Some(family));
        // VS16 (heart + variation selector) survives too.
        let heart = "\u{2764}\u{FE0F}";
        let out = sanitize_shout(Some(heart.to_string()));
        assert_eq!(out.as_deref(), Some(heart));
    }

    #[test]
    fn sanitize_shout_collapses_whitespace_runs() {
        assert_eq!(
            sanitize_shout(Some("gg\nwp".to_string())).as_deref(),
            Some("gg wp")
        );
        assert_eq!(
            sanitize_shout(Some("a\t\tb".to_string())).as_deref(),
            Some("a b")
        );
    }

    #[test]
    fn sanitize_shout_truncates_on_char_boundary() {
        let long = "x".repeat(300);
        let out = sanitize_shout(Some(long)).unwrap();
        assert_eq!(out.chars().count(), MAX_SHOUT_CHARS);

        // 300 chars where position 256 falls inside a 4-byte emoji: take()
        // operates on chars, so no panic and the result is exactly 256
        // chars (the truncation cuts cleanly before the emoji that starts
        // at 256; nothing straddles).
        let mut mixed = String::new();
        for _ in 0..255 {
            mixed.push('x');
        }
        for _ in 0..45 {
            mixed.push('\u{1F40D}');
        }
        assert_eq!(mixed.chars().count(), 300);
        let out = sanitize_shout(Some(mixed)).unwrap();
        assert_eq!(out.chars().count(), MAX_SHOUT_CHARS);
        assert!(out.chars().take(255).all(|c| c == 'x'));
        assert_eq!(out.chars().nth(255), Some('\u{1F40D}'));
    }

    #[test]
    fn sanitize_shout_trims_before_counting_budget() {
        // Leading/trailing whitespace does not eat into the 256 budget.
        let mut padded = " ".repeat(50);
        padded.push_str(&"x".repeat(MAX_SHOUT_CHARS));
        padded.push_str(&" ".repeat(50));
        let out = sanitize_shout(Some(padded)).unwrap();
        assert_eq!(out.chars().count(), MAX_SHOUT_CHARS);
    }

    #[test]
    fn sanitize_shout_keeps_playful_trash_talk_verbatim() {
        // Regression guard for the trash-talk requirement (DEV-1297): the
        // canonical playful shouts must pass through sanitization intact.
        for shout in ["get rekt", "I'm coming for you", "gg ez"] {
            assert_eq!(
                sanitize_shout(Some(shout.to_string())).as_deref(),
                Some(shout)
            );
        }
    }

    #[test]
    fn test_move_response_deserialization_case_sensitivity() {
        let json = r#"{"move": "LEFT"}"#;
        let response: MoveResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.direction, "LEFT");
        assert_eq!(parse_direction(&response.direction), Some(Direction::Left));
    }

    // === Property-based tests ===

    /// Strategy that generates a valid Direction variant
    fn arb_direction() -> impl Strategy<Value = Direction> {
        prop_oneof![
            Just(Direction::Up),
            Just(Direction::Down),
            Just(Direction::Left),
            Just(Direction::Right),
        ]
    }

    proptest! {
        // -- parse_direction properties --

        #[test]
        fn prop_parse_direction_round_trip(m in arb_direction()) {
            let s = m.to_string();
            prop_assert_eq!(parse_direction(&s), Some(m));
        }

        #[test]
        fn prop_parse_direction_case_insensitive(m in arb_direction()) {
            let s = m.to_string();
            // Lowercase
            prop_assert_eq!(parse_direction(&s.to_lowercase()), Some(m));
            // Uppercase
            prop_assert_eq!(parse_direction(&s.to_uppercase()), Some(m));
            // Title case
            let title: String = s.chars().enumerate()
                .map(|(i, c)| if i == 0 { c.to_uppercase().next().unwrap() } else { c })
                .collect();
            prop_assert_eq!(parse_direction(&title), Some(m));
        }

        #[test]
        fn prop_parse_direction_rejects_non_directions(s in "[a-z]{1,10}") {
            let lower = s.to_lowercase();
            if lower != "up" && lower != "down" && lower != "left" && lower != "right" {
                prop_assert_eq!(parse_direction(&s), None);
            }
        }

        #[test]
        fn prop_parse_direction_rejects_empty_and_whitespace(
            padding in "\\s{0,5}"
        ) {
            if !padding.is_empty() {
                prop_assert_eq!(parse_direction(&format!("{}up", padding)), None);
                prop_assert_eq!(parse_direction(&format!("up{}", padding)), None);
            }
        }
    }

    // === Test scaffold for BS-d6da131bea2c4868: Snake customization support ===

    #[test]
    fn test_snake_info_response_full_customizations() {
        let json =
            r##"{"customizations": {"color": "#ff0000", "head": "bendr", "tail": "fat-rattle"}}"##;
        let info: SnakeInfoResponse = serde_json::from_str(json).unwrap();
        let c = info.customizations.unwrap();
        assert_eq!(
            c.color, "#ff0000",
            "color should be parsed from customizations object"
        );
        assert_eq!(
            c.head, "bendr",
            "head style should be parsed from customizations object"
        );
        assert_eq!(
            c.tail, "fat-rattle",
            "tail style should be parsed from customizations object"
        );
    }

    #[test]
    fn test_snake_info_response_empty() {
        let json = r#"{}"#;
        let info: SnakeInfoResponse = serde_json::from_str(json).unwrap();
        assert!(
            info.customizations.is_none(),
            "missing customizations should deserialize as None"
        );
        assert!(
            info.color.is_none(),
            "missing top-level color should deserialize as None"
        );
    }

    #[test]
    fn test_snake_info_response_top_level_color() {
        let json = r##"{"color": "#00ff00"}"##;
        let info: SnakeInfoResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            info.color,
            Some("#00ff00".to_string()),
            "top-level color should be captured"
        );
        assert!(
            info.customizations.is_none(),
            "customizations should be None when not present"
        );
    }

    #[test]
    fn test_snake_info_response_partial_customizations() {
        let json = r##"{"customizations": {"color": "#abcdef"}}"##;
        let info: SnakeInfoResponse = serde_json::from_str(json).unwrap();
        let c = info.customizations.unwrap();
        assert_eq!(c.color, "#abcdef", "color should be parsed");
        assert_eq!(c.head, "", "missing head should default to empty string");
        assert_eq!(c.tail, "", "missing tail should default to empty string");
    }

    #[test]
    fn test_snake_info_response_both_top_level_and_customizations_color() {
        let json = r##"{"color": "#111111", "customizations": {"color": "#222222", "head": "default", "tail": "default"}}"##;
        let info: SnakeInfoResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            info.color,
            Some("#111111".to_string()),
            "top-level color should be captured"
        );
        let c = info.customizations.unwrap();
        assert_eq!(
            c.color, "#222222",
            "customizations color should be captured separately"
        );
    }

    #[test]
    fn test_info_customizations_defaults() {
        let c = InfoCustomizations::default();
        assert_eq!(c.color, "", "default color should be empty");
        assert_eq!(c.head, "", "default head should be empty");
        assert_eq!(c.tail, "", "default tail should be empty");
    }

    #[test]
    fn test_snake_info_response_top_level_head_and_tail() {
        let json = r##"{"apiversion":"1","author":"coreyja","color":"#AA66CC","head":"trans-rights-scarf","tail":"bolt","version":null}"##;
        let info: SnakeInfoResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            info.color,
            Some("#AA66CC".to_string()),
            "top-level color should be captured"
        );
        assert_eq!(
            info.head,
            Some("trans-rights-scarf".to_string()),
            "top-level head should be captured"
        );
        assert_eq!(
            info.tail,
            Some("bolt".to_string()),
            "top-level tail should be captured"
        );
        assert!(
            info.customizations.is_none(),
            "customizations should be None when not present"
        );
    }

    #[test]
    fn test_snake_info_response_top_level_head_null_tail() {
        let json =
            r##"{"apiversion":"1","color":"#AA66CC","head":"trans-rights-scarf","tail":null}"##;
        let info: SnakeInfoResponse = serde_json::from_str(json).unwrap();
        assert_eq!(info.head, Some("trans-rights-scarf".to_string()));
        assert_eq!(info.tail, None, "null tail should deserialize as None");
    }
}
