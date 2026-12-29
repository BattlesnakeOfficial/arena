//! Request rate limits (DEV-2972): the public policy at `/rate-limits`,
//! enforced in memory by one middleware on every host router.
//!
//! * Anonymous clients are keyed by client IP; signed-in (session cookie)
//!   and API-token clients are keyed by account and get
//!   [`RateLimitPolicy::signed_in_multiplier`] times the anonymous limits.
//! * Three token buckets per client: game replays (replay sockets and
//!   frame pages), leaderboard entry pages, and everything else. Replays
//!   of finished games are served from the GCS archive (DEV-3002), which a
//!   12-09 prod load test put at ≲25ms CPU each, so they get a looser limit
//!   than leaderboard entry pages (~1.4s each).
//!   Static assets (`/assets/`, `/brand/`, favicon, robots.txt),
//!   health checks, and `/.well-known/apple-app-site-association` are exempt.
//! * Replay sockets also hold a concurrency slot for the socket's whole
//!   lifetime ([`ReplaySlot`], moved into the upgrade task by the handler).
//! * Over a limit: `429 Too Many Requests` with `Retry-After`.
//! * Admin accounts (`users.is_admin`) are not limited at all, whether
//!   signed in or on a personal API token, so the operators can load-test
//!   and bulk-export. A token an admin granted to an OAuth client stays
//!   limited: the exemption is for admins themselves, not third-party apps
//!   acting for them.
//!
//! Counters are process-local. That is correct only because prod runs a
//! single instance (min = max = 1); more instances would multiply every
//! limit by the instance count.
//!
//! Client IP: Google's external HTTPS load balancer appends
//! `<client ip>, <load balancer ip>` to whatever `X-Forwarded-For` the
//! client sent, so the client is the entry just before the trailing
//! proxy hops (`AppConfig::rate_limit_trusted_proxy_hops`, default 1 — the
//! LB's own IP). Everything further left is client-supplied and
//! spoofable. Verified on prod spans 2026-12-08: a request sent with
//! `X-Forwarded-For: 9.9.9.9` arrived as `9.9.9.9, <real ip>, 136.110.251.85`.
//! Adding a proxy in front of the LB means bumping the hop count.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{FromRequestParts as _, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use cja::server::cookies::CookieJar;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::state::AppState;

/// Path of the public policy page.
pub const POLICY_PATH: &str = "/rate-limits";

/// The published limits. The `/rate-limits` page renders from this same
/// value, so the page and the enforcement can't drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitPolicy {
    /// Anonymous requests per minute per IP to game replay routes (the
    /// replay WebSocket and frame pages).
    pub replay_per_minute: u32,
    /// Anonymous requests per minute per IP to leaderboard entry pages.
    pub leaderboard_entry_per_minute: u32,
    /// Anonymous requests per minute per IP to every other limited route.
    pub general_per_minute: u32,
    /// Anonymous concurrent game replay sockets per IP.
    pub replay_sockets: u32,
    /// Signed-in and API-token clients get this many times each limit,
    /// keyed per account instead of per IP.
    pub signed_in_multiplier: u32,
}

pub const POLICY: RateLimitPolicy = RateLimitPolicy {
    // r[impl rate-limit.limit.replay]
    replay_per_minute: 60,
    // r[impl rate-limit.limit.leaderboard-entry]
    leaderboard_entry_per_minute: 20,
    // r[impl rate-limit.limit.general]
    general_per_minute: 120,
    // r[impl rate-limit.limit.replay-sockets]
    replay_sockets: 20,
    // r[impl rate-limit.identity.multiplier]
    signed_in_multiplier: 5,
};

/// `Retry-After` for a refused replay socket. Sockets free up whenever a
/// replay finishes, so there's no exact time to give; a few seconds is
/// enough for a well-behaved client.
const SOCKET_RETRY_AFTER: Duration = Duration::from_secs(10);
/// How long an account lookup (session or token -> user) is reused.
const IDENTITY_TTL: Duration = Duration::from_secs(60);
/// Identity cache bound; past it the cache is cleared (cheap to refill).
const IDENTITY_CACHE_MAX: usize = 50_000;
/// Idle buckets are swept at most this often.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tier {
    Replay,
    LeaderboardEntry,
    General,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteClass {
    /// Static assets, health checks, and `/.well-known/apple-app-site-association`
    /// are never counted. Apple's CDN fetches this file from shared IPs and
    /// caches failures. Match it exactly so unknown and future `.well-known`
    /// routes still count.
    Exempt,
    Limited {
        tier: Tier,
        /// A game replay WebSocket: also needs a concurrency slot.
        replay_socket: bool,
    },
}

/// Classify a request path. Path-based (not `MatchedPath`) so it reads the
/// same on every host router and through the `/api` nest. Unknown paths
/// (404s) count against the general tier.
// r[impl rate-limit.limit.exempt]
// r[impl rate-limit.limit.replay]
// r[impl rate-limit.limit.leaderboard-entry]
// r[impl rate-limit.limit.general]
pub fn classify(path: &str) -> RouteClass {
    if path == "/health"
        || path.starts_with("/healthz/")
        || path == "/assets"
        || path.starts_with("/assets/")
        || path.starts_with("/brand/")
        || path == "/favicon.ico"
        || path == "/robots.txt"
        || path == "/.well-known/apple-app-site-association"
    {
        return RouteClass::Exempt;
    }

    let (api, rest) = match path.strip_prefix("/api/") {
        Some(rest) => (true, rest),
        None => (false, path.strip_prefix('/').unwrap_or(path)),
    };
    let segments: Vec<&str> = rest.split('/').collect();
    let replay = |replay_socket| RouteClass::Limited {
        tier: Tier::Replay,
        replay_socket,
    };
    match segments.as_slice() {
        ["games", id, "events"] if !id.is_empty() => replay(true),
        ["games", id, "frames"] if !id.is_empty() => replay(false),
        // Site page only; the `/api` route of this shape is the owner's
        // DELETE (leave a leaderboard), which is cheap.
        ["leaderboards", id, "entries", entry] if !api && !id.is_empty() && !entry.is_empty() => {
            RouteClass::Limited {
                tier: Tier::LeaderboardEntry,
                replay_socket: false,
            }
        }
        _ => RouteClass::Limited {
            tier: Tier::General,
            replay_socket: false,
        },
    }
}

/// The client IP: the `X-Forwarded-For` entry just before the
/// `trusted_hops` trailing proxy entries (see the module docs). Multiple
/// header lines are one list, in order. With fewer entries than expected
/// the leftmost is used. `None` when there is no header or the chosen
/// entry isn't an IP.
// r[impl rate-limit.identity.forwarded-for]
pub fn client_ip(headers: &HeaderMap, trusted_hops: usize) -> Option<IpAddr> {
    let mut entries = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        let Ok(value) = value.to_str() else {
            return None;
        };
        entries.extend(value.split(',').map(str::trim).filter(|e| !e.is_empty()));
    }
    let index = entries.len().checked_sub(1)?.saturating_sub(trusted_hops);
    entries[index].parse().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientKey {
    Ip(IpAddr),
    Account(Uuid),
}

impl ClientKey {
    // r[impl rate-limit.identity.multiplier]
    fn multiplier(self) -> u32 {
        match self {
            ClientKey::Ip(_) => 1,
            ClientKey::Account(_) => POLICY.signed_in_multiplier,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl Bucket {
    /// Refill at `per_minute / 60` tokens per second up to a burst of
    /// `per_minute`, then take one token or report how long until one is
    /// available. A refused request takes nothing.
    // r[impl rate-limit.limit.burst]
    // r[impl rate-limit.refused.free]
    fn take(&mut self, per_minute: u32, now: Instant) -> Result<(), Duration> {
        let capacity = f64::from(per_minute);
        let rate = capacity / 60.0;
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(capacity);
        self.updated = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - self.tokens) / rate))
        }
    }
}

#[derive(Debug, Default)]
struct Counters {
    // r[impl rate-limit.limit.independent]
    buckets: HashMap<(ClientKey, Tier), Bucket>,
    sockets: HashMap<ClientKey, u32>,
    last_prune: Option<Instant>,
}

impl Counters {
    /// Drop buckets idle long enough to be full again (a full bucket is
    /// the same as no bucket).
    fn prune(&mut self, now: Instant) {
        if self
            .last_prune
            .is_some_and(|last| now.saturating_duration_since(last) < PRUNE_INTERVAL)
        {
            return;
        }
        self.last_prune = Some(now);
        self.buckets
            .retain(|_, bucket| now.saturating_duration_since(bucket.updated) < PRUNE_INTERVAL);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Credential {
    Session(Uuid),
    Token([u8; 32]),
}

/// The account a credential resolved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Account {
    user_id: Uuid,
    /// Admin acting directly (session or personal token): skips limits.
    exempt: bool,
}

/// Credential -> (account it resolved to, when it was looked up).
type IdentityCache = HashMap<Credential, (Option<Account>, Instant)>;

/// The in-memory limiter. Cheap to clone; clones share counters.
#[derive(Clone, Default)]
pub struct RateLimiter {
    counters: Arc<Mutex<Counters>>,
    identities: Arc<Mutex<IdentityCache>>,
}

/// A held replay-socket slot; released on drop. The replay handler moves
/// it into the WebSocket task so it lives exactly as long as the socket.
#[derive(Clone, Debug)]
pub struct ReplaySlot(#[allow(dead_code)] Arc<SlotGuard>);

#[derive(Debug)]
struct SlotGuard {
    counters: Arc<Mutex<Counters>>,
    key: ClientKey,
}

// r[impl rate-limit.limit.replay-sockets]
impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut counters = lock(&self.counters);
        if let Some(count) = counters.sockets.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counters.sockets.remove(&self.key);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A panic while holding the lock leaves plain counters behind; keep
    // serving rather than poisoning every later request.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl RateLimiter {
    /// Admit one request for `key` on `tier`, or return how long to wait.
    /// For a replay socket the concurrency slot is checked before any
    /// token is spent, and the returned slot must be held for the
    /// socket's lifetime.
    // r[impl rate-limit.limit.replay-sockets]
    // r[impl rate-limit.refused.free]
    pub fn admit(
        &self,
        key: ClientKey,
        tier: Tier,
        replay_socket: bool,
        now: Instant,
    ) -> Result<Option<ReplaySlot>, Duration> {
        let multiplier = key.multiplier();
        let mut counters = lock(&self.counters);
        counters.prune(now);

        let socket_cap = POLICY.replay_sockets * multiplier;
        if replay_socket && counters.sockets.get(&key).copied().unwrap_or(0) >= socket_cap {
            return Err(SOCKET_RETRY_AFTER);
        }

        let per_minute = match tier {
            Tier::Replay => POLICY.replay_per_minute,
            Tier::LeaderboardEntry => POLICY.leaderboard_entry_per_minute,
            Tier::General => POLICY.general_per_minute,
        } * multiplier;
        counters
            .buckets
            .entry((key, tier))
            .or_insert(Bucket {
                tokens: f64::from(per_minute),
                updated: now,
            })
            .take(per_minute, now)?;

        if !replay_socket {
            return Ok(None);
        }
        *counters.sockets.entry(key).or_insert(0) += 1;
        Ok(Some(ReplaySlot(Arc::new(SlotGuard {
            counters: self.counters.clone(),
            key,
        }))))
    }

    fn cached_identity(&self, credential: Credential, now: Instant) -> Option<Option<Account>> {
        let identities = lock(&self.identities);
        identities
            .get(&credential)
            .filter(|(_, at)| now.saturating_duration_since(*at) < IDENTITY_TTL)
            .map(|(user, _)| *user)
    }

    fn cache_identity(&self, credential: Credential, user: Option<Account>, now: Instant) {
        let mut identities = lock(&self.identities);
        if identities.len() >= IDENTITY_CACHE_MAX {
            identities.clear();
        }
        identities.insert(credential, (user, now));
    }

    /// Open replay slots for `key` (tests and diagnostics).
    #[cfg(test)]
    pub fn open_sockets(&self, key: ClientKey) -> u32 {
        lock(&self.counters).sockets.get(&key).copied().unwrap_or(0)
    }
}

/// The account behind the request's API token or session cookie, if any.
/// Lookups are cached for [`IDENTITY_TTL`]. Invalid credentials and lookup
/// errors fall back to anonymous (IP-keyed) limits.
// r[impl rate-limit.identity.account]
// r[impl rate-limit.identity.invalid]
// r[impl rate-limit.identity.admin]
async fn account_for(state: &AppState, parts: &mut axum::http::request::Parts) -> Option<Account> {
    let now = Instant::now();
    let limiter = &state.rate_limiter;

    if let Some(value) = parts.headers.get(header::AUTHORIZATION) {
        let token = value.to_str().ok()?.strip_prefix("Bearer ")?;
        let credential = Credential::Token(Sha256::digest(token.as_bytes()).into());
        if let Some(user) = limiter.cached_identity(credential, now) {
            return user;
        }
        let user = match token_account(state, token).await {
            Ok(user) => user,
            Err(error) => {
                tracing::warn!("Rate limit token lookup failed: {error:#}");
                return None;
            }
        };
        limiter.cache_identity(credential, user, now);
        return user;
    }

    let jar = CookieJar::from_request_parts(parts, state).await.ok()?;
    let session_id = jar
        .get(crate::models::session::SESSION_COOKIE_NAME)?
        .value()
        .parse::<Uuid>()
        .ok()?;
    let credential = Credential::Session(session_id);
    if let Some(user) = limiter.cached_identity(credential, now) {
        return user;
    }
    let user = match crate::models::session::get_session_with_user(&state.db, session_id).await {
        Ok(found) => found.and_then(|(_, user)| user).map(|user| Account {
            user_id: user.user_id,
            exempt: user.is_admin,
        }),
        Err(error) => {
            tracing::warn!("Rate limit session lookup failed: {error:#}");
            return None;
        }
    };
    limiter.cache_identity(credential, user, now);
    user
}

/// The account behind an API token. Only a personal token (no OAuth
/// client) of an admin is exempt, which costs one user lookup per
/// identity-cache miss.
// r[impl rate-limit.identity.admin]
async fn token_account(state: &AppState, token: &str) -> cja::Result<Option<Account>> {
    let Some(auth) = crate::models::api_token::authenticate_token(&state.db, token).await? else {
        return Ok(None);
    };
    let exempt = auth.oauth_client_id.is_none()
        && crate::models::user::get_user_by_id(&state.db, auth.user_id)
            .await?
            .is_some_and(|user| user.is_admin);
    Ok(Some(Account {
        user_id: auth.user_id,
        exempt,
    }))
}

/// The middleware. Layered onto every host router in `routes::routes`.
// r[impl rate-limit.identity.anonymous]
// r[impl rate-limit.limit.shared-hosts]
pub async fn enforce(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !state.config.rate_limits_enabled {
        return next.run(request).await;
    }
    let RouteClass::Limited {
        tier,
        replay_socket,
    } = classify(request.uri().path())
    else {
        return next.run(request).await;
    };

    let (mut parts, body) = request.into_parts();
    let key = match account_for(&state, &mut parts).await {
        Some(Account { exempt: true, .. }) => {
            return next.run(Request::from_parts(parts, body)).await;
        }
        Some(Account { user_id, .. }) => Some(ClientKey::Account(user_id)),
        None => {
            client_ip(&parts.headers, state.config.rate_limit_trusted_proxy_hops).map(ClientKey::Ip)
        }
    };
    // No account and no forwarded client IP: not a request through the
    // load balancer (local dev, tests, internal callers). Nothing to key on.
    let Some(key) = key else {
        return next.run(Request::from_parts(parts, body)).await;
    };

    match state
        .rate_limiter
        .admit(key, tier, replay_socket, Instant::now())
    {
        Ok(slot) => {
            if let Some(slot) = slot {
                parts.extensions.insert(slot);
            }
            next.run(Request::from_parts(parts, body)).await
        }
        Err(retry_after) => {
            let api = parts.uri.path().starts_with("/api/");
            too_many_requests(&state.config.base_url, retry_after, api)
        }
    }
}

/// `api`: the request is under the site's `/api` nest, whose CORS layer
/// sits inside this middleware, so the refusal carries its own CORS header
/// for the board viewer to read. The engine host's CORS layer wraps this
/// middleware and adds the header itself (adding it here too would send a
/// duplicate, which browsers reject).
// r[impl rate-limit.refused.response]
fn too_many_requests(base_url: &str, retry_after: Duration, api: bool) -> Response {
    let seconds = retry_after.as_secs_f64().ceil().max(1.0) as u64;
    let body = format!(
        "Too many requests. Retry after {seconds}s. Limits: {}{POLICY_PATH}\n",
        base_url.trim_end_matches('/')
    );
    let mut response = (StatusCode::TOO_MANY_REQUESTS, body).into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    if api {
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
    }
    response
}

#[cfg(test)]
mod tests;
