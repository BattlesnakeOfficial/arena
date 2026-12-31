use std::{
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Extension, Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::get,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::routes::test_support::{
    api_app, create_user, create_user_session, send_with_host, signed_session_cookie,
};
use crate::state::AppState;

const LB: &str = "136.110.251.85";

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn xff(values: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for value in values {
        headers.append("x-forwarded-for", HeaderValue::from_str(value).unwrap());
    }
    headers
}

// ---------- X-Forwarded-For parsing ----------

#[test]
// r[verify rate-limit.identity.forwarded-for]
fn client_ip_is_the_entry_the_load_balancer_appended() {
    // The shape every prod span has: `<client>, <LB>`.
    let headers = xff(&[&format!("160.79.106.150, {LB}")]);
    assert_eq!(client_ip(&headers, 1), Some(ip("160.79.106.150")));
}

#[test]
// r[verify rate-limit.identity.forwarded-for]
fn client_supplied_entries_are_ignored() {
    // Verified on prod 2026-12-08: a client sending `X-Forwarded-For:
    // 9.9.9.9` arrives as `9.9.9.9, <real>, <LB>`.
    let headers = xff(&[&format!("9.9.9.9, 72.88.204.196, {LB}")]);
    assert_eq!(client_ip(&headers, 1), Some(ip("72.88.204.196")));

    let headers = xff(&[&format!("1.1.1.1, 2.2.2.2, 3.3.3.3, 72.88.204.196, {LB}")]);
    assert_eq!(client_ip(&headers, 1), Some(ip("72.88.204.196")));
}

#[test]
fn multiple_header_lines_are_one_list_in_order() {
    let headers = xff(&["9.9.9.9", &format!("72.88.204.196, {LB}")]);
    assert_eq!(client_ip(&headers, 1), Some(ip("72.88.204.196")));
}

#[test]
fn whitespace_and_empty_entries_are_tolerated() {
    let headers = xff(&[&format!(" 9.9.9.9 ,, 72.88.204.196 ,{LB} ")]);
    assert_eq!(client_ip(&headers, 1), Some(ip("72.88.204.196")));
}

#[test]
fn ipv6_clients_parse() {
    let headers = xff(&[&format!("2001:db8::1, {LB}")]);
    assert_eq!(client_ip(&headers, 1), Some(ip("2001:db8::1")));
}

#[test]
fn trusted_hops_are_configurable() {
    let headers = xff(&["9.9.9.9, 72.88.204.196, 10.0.0.1, 136.110.251.85"]);
    assert_eq!(client_ip(&headers, 2), Some(ip("72.88.204.196")));
    assert_eq!(client_ip(&headers, 0), Some(ip(LB)));
}

#[test]
fn too_few_entries_fall_back_to_the_leftmost() {
    assert_eq!(
        client_ip(&xff(&["72.88.204.196"]), 1),
        Some(ip("72.88.204.196"))
    );
    assert_eq!(
        client_ip(&xff(&["72.88.204.196"]), 3),
        Some(ip("72.88.204.196"))
    );
}

#[test]
fn missing_or_garbage_header_yields_none() {
    assert_eq!(client_ip(&HeaderMap::new(), 1), None);
    assert_eq!(client_ip(&xff(&[""]), 1), None);
    assert_eq!(client_ip(&xff(&[" , "]), 1), None);
    assert_eq!(client_ip(&xff(&[&format!("unknown, {LB}")]), 1), None);
    assert_eq!(client_ip(&xff(&[&format!("1.2.3.4:5678, {LB}")]), 1), None);
}

// ---------- route classification ----------

#[test]
// r[verify rate-limit.limit.exempt]
// r[verify rate-limit.limit.replay]
// r[verify rate-limit.limit.leaderboard-entry]
// r[verify rate-limit.limit.general]
fn classify_routes() {
    let replay = RouteClass::Limited {
        tier: Tier::Replay,
        replay_socket: false,
    };
    let socket = RouteClass::Limited {
        tier: Tier::Replay,
        replay_socket: true,
    };
    let entry = RouteClass::Limited {
        tier: Tier::LeaderboardEntry,
        replay_socket: false,
    };
    let general = RouteClass::Limited {
        tier: Tier::General,
        replay_socket: false,
    };
    for (path, want) in [
        ("/api/games/abc/events", socket),
        ("/games/abc/events", socket),
        ("/api/games/abc/frames", replay),
        ("/games/abc/frames", replay),
        ("/leaderboards/1/entries/2", entry),
        // The API's leave-leaderboard DELETE is cheap.
        ("/api/leaderboards/1/entries/2", general),
        ("/games/abc", general),
        ("/api/games/abc", general),
        ("/api/highlights", general),
        ("/games//events", general),
        ("/games/abc/events/extra", general),
        ("/notifications/count", general),
        ("/", general),
        ("/no/such/page", general),
        ("/health", RouteClass::Exempt),
        ("/healthz/ready", RouteClass::Exempt),
        ("/assets/arena-abc123.css", RouteClass::Exempt),
        ("/brand/wordmark.png", RouteClass::Exempt),
        ("/favicon.ico", RouteClass::Exempt),
        ("/robots.txt", RouteClass::Exempt),
        (
            "/.well-known/apple-app-site-association",
            RouteClass::Exempt,
        ),
        ("/.well-known/unknown", general),
        ("/.well-known/apple-app-site-association/", general),
        ("/api/.well-known/apple-app-site-association", general),
        ("/healthcheck", general),
    ] {
        assert_eq!(classify(path), want, "{path}");
    }
}

// ---------- token buckets and socket slots ----------

#[test]
// r[verify rate-limit.limit.leaderboard-entry]
// r[verify rate-limit.limit.burst]
// r[verify rate-limit.refused.free]
fn anonymous_leaderboard_entry_burst_then_refill() {
    let limiter = RateLimiter::default();
    let key = ClientKey::Ip(ip("1.2.3.4"));
    let t0 = Instant::now();
    for _ in 0..20 {
        limiter
            .admit(key, Tier::LeaderboardEntry, false, t0)
            .unwrap();
    }
    let wait = limiter
        .admit(key, Tier::LeaderboardEntry, false, t0)
        .unwrap_err();
    // 20/min refills one token every 3s.
    assert!(
        wait > Duration::from_millis(2900) && wait <= Duration::from_secs(3),
        "{wait:?}"
    );
    // Refused requests don't spend tokens: one token is back after 3s.
    let t1 = t0 + Duration::from_secs(3);
    limiter
        .admit(key, Tier::LeaderboardEntry, false, t1)
        .unwrap();
    limiter
        .admit(key, Tier::LeaderboardEntry, false, t1)
        .unwrap_err();
    // A full minute refills the whole burst, never more.
    let t2 = t1 + Duration::from_secs(600);
    for _ in 0..20 {
        limiter
            .admit(key, Tier::LeaderboardEntry, false, t2)
            .unwrap();
    }
    limiter
        .admit(key, Tier::LeaderboardEntry, false, t2)
        .unwrap_err();
}

#[test]
// r[verify rate-limit.limit.replay]
// r[verify rate-limit.limit.burst]
fn anonymous_replay_burst_then_refill() {
    let limiter = RateLimiter::default();
    let key = ClientKey::Ip(ip("1.2.3.4"));
    let t0 = Instant::now();
    for _ in 0..60 {
        limiter.admit(key, Tier::Replay, false, t0).unwrap();
    }
    let wait = limiter.admit(key, Tier::Replay, false, t0).unwrap_err();
    // 60/min refills one token every second.
    assert!(
        wait > Duration::from_millis(900) && wait <= Duration::from_secs(1),
        "{wait:?}"
    );
    limiter
        .admit(key, Tier::Replay, false, t0 + Duration::from_secs(1))
        .unwrap();
}

#[test]
// r[verify rate-limit.limit.independent]
// r[verify rate-limit.limit.general]
fn tiers_and_clients_are_independent() {
    let limiter = RateLimiter::default();
    let a = ClientKey::Ip(ip("1.2.3.4"));
    let b = ClientKey::Ip(ip("5.6.7.8"));
    let now = Instant::now();
    for _ in 0..60 {
        limiter.admit(a, Tier::Replay, false, now).unwrap();
    }
    limiter.admit(a, Tier::Replay, false, now).unwrap_err();
    limiter.admit(b, Tier::Replay, false, now).unwrap();
    // A spent replay bucket leaves leaderboard entry pages untouched.
    for _ in 0..20 {
        limiter
            .admit(a, Tier::LeaderboardEntry, false, now)
            .unwrap();
    }
    limiter
        .admit(a, Tier::LeaderboardEntry, false, now)
        .unwrap_err();
    for _ in 0..120 {
        limiter.admit(a, Tier::General, false, now).unwrap();
    }
    limiter.admit(a, Tier::General, false, now).unwrap_err();
}

#[test]
// r[verify rate-limit.identity.multiplier]
fn accounts_get_five_times_the_limits() {
    let limiter = RateLimiter::default();
    let key = ClientKey::Account(Uuid::new_v4());
    let now = Instant::now();
    for _ in 0..300 {
        limiter.admit(key, Tier::Replay, false, now).unwrap();
    }
    limiter.admit(key, Tier::Replay, false, now).unwrap_err();
    for _ in 0..100 {
        limiter
            .admit(key, Tier::LeaderboardEntry, false, now)
            .unwrap();
    }
    limiter
        .admit(key, Tier::LeaderboardEntry, false, now)
        .unwrap_err();
    for _ in 0..600 {
        limiter.admit(key, Tier::General, false, now).unwrap();
    }
    limiter.admit(key, Tier::General, false, now).unwrap_err();
}

#[test]
// r[verify rate-limit.limit.replay-sockets]
// r[verify rate-limit.refused.free]
fn replay_sockets_are_capped_while_open_and_freed_on_drop() {
    let limiter = RateLimiter::default();
    let key = ClientKey::Ip(ip("1.2.3.4"));
    let mut now = Instant::now();
    let mut slots = Vec::new();
    for _ in 0..20 {
        // Space them out so tokens aren't what binds.
        now += Duration::from_secs(10);
        slots.push(
            limiter
                .admit(key, Tier::Replay, true, now)
                .unwrap()
                .unwrap(),
        );
    }
    assert_eq!(limiter.open_sockets(key), 20);
    now += Duration::from_secs(60);
    assert_eq!(
        limiter.admit(key, Tier::Replay, true, now).unwrap_err(),
        SOCKET_RETRY_AFTER
    );
    // A refused socket spent no token: frames still get the full burst.
    for _ in 0..60 {
        limiter.admit(key, Tier::Replay, false, now).unwrap();
    }

    // Clones share one slot; it frees when the last clone drops.
    let first = slots.remove(0);
    let clone = first.clone();
    drop(first);
    assert_eq!(limiter.open_sockets(key), 20);
    drop(clone);
    assert_eq!(limiter.open_sockets(key), 19);
    drop(slots);
    assert_eq!(limiter.open_sockets(key), 0);
}

#[test]
// r[verify rate-limit.identity.multiplier]
fn account_socket_cap_is_one_hundred() {
    let limiter = RateLimiter::default();
    let key = ClientKey::Account(Uuid::new_v4());
    let now = Instant::now() + Duration::from_secs(3600);
    let mut slots = Vec::new();
    for i in 0..100 {
        let at = now + Duration::from_secs(i);
        slots.push(limiter.admit(key, Tier::Replay, true, at).unwrap());
    }
    assert_eq!(
        limiter
            .admit(key, Tier::Replay, true, now + Duration::from_secs(200))
            .unwrap_err(),
        SOCKET_RETRY_AFTER
    );
}

#[test]
fn idle_buckets_are_pruned() {
    let limiter = RateLimiter::default();
    let now = Instant::now();
    for i in 0..100u8 {
        let key = ClientKey::Ip(IpAddr::from([10, 0, 0, i]));
        limiter.admit(key, Tier::General, false, now).unwrap();
    }
    assert_eq!(lock(&limiter.counters).buckets.len(), 100);
    let later = now + PRUNE_INTERVAL + Duration::from_secs(1);
    limiter
        .admit(ClientKey::Ip(ip("1.1.1.1")), Tier::General, false, later)
        .unwrap();
    assert_eq!(lock(&limiter.counters).buckets.len(), 1);
}

#[test]
// r[verify rate-limit.refused.response]
fn too_many_requests_response_carries_retry_after_and_policy_link() {
    let response = too_many_requests("https://arena.example/", Duration::from_millis(2100), true);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[header::RETRY_AFTER], "3");
    assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    // Never `Retry-After: 0`; site pages get no CORS header.
    let response = too_many_requests("https://arena.example", Duration::ZERO, false);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
}

// ---------- through the real router ----------

fn from(client: &str) -> String {
    format!("{client}, {LB}")
}

async fn status(
    app: &Router,
    path: &str,
    host: &str,
    headers: &[(&'static str, &str)],
) -> StatusCode {
    send_with_host(app, "GET", path, host, headers)
        .await
        .status()
}

/// Sends to `path` until the first 429 and returns the 429. Asserts the
/// client got at least `per_minute` requests (the full burst) and at most
/// that plus whatever the bucket refilled while the loop ran. Exact
/// budgets are pinned by the injected-clock unit tests; router tests
/// prove keying and must not assume the runner is fast enough that
/// request `per_minute + 1` lands before any refill.
async fn drain_bucket(
    app: &Router,
    path: &str,
    per_minute: usize,
    headers: impl Fn(usize) -> Vec<(&'static str, String)>,
) -> axum::response::Response {
    let started = Instant::now();
    for admitted in 0..per_minute * 3 {
        let owned = headers(admitted);
        let borrowed: Vec<(&'static str, &str)> =
            owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let response = send_with_host(app, "GET", path, "localhost", &borrowed).await;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let elapsed_ms = started.elapsed().as_millis();
            let refill = usize::try_from(elapsed_ms * per_minute as u128 / 60_000).unwrap() + 1;
            assert!(
                (per_minute..=per_minute + refill).contains(&admitted),
                "{admitted} admitted before the first 429; budget {per_minute}, refill allowance {refill}"
            );
            return response;
        }
    }
    panic!("no 429 after {} requests to {path}", per_minute * 3);
}

/// Sends until the first 429 (capped at 1000) and returns how many were
/// admitted before it, plus the 429 response.
async fn send_until_429(
    app: &Router,
    path: &str,
    host: &str,
    headers: &[(&'static str, &str)],
) -> (usize, axum::response::Response) {
    for admitted in 0..1000 {
        let response = send_with_host(app, "GET", path, host, headers).await;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            return (admitted, response);
        }
    }
    panic!("no 429 after 1000 requests to {path}");
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.identity.anonymous]
// r[verify rate-limit.identity.forwarded-for]
// r[verify rate-limit.refused.response]
async fn anonymous_clients_are_limited_per_client_ip_not_spoofed_entry(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let app = api_app(&state);
    // A frames 404 is the cheapest limited request: fast requests keep the
    // drain well ahead of the bucket's refill.
    let path = format!("/api/games/{}/frames", Uuid::new_v4());
    // Rotating the client-supplied part of the header changes nothing: one
    // bucket, keyed on the entry the load balancer appended.
    let response = drain_bucket(&app, &path, 60, |i| {
        vec![(
            "x-forwarded-for",
            format!("10.0.{}.{}, {}", i / 250, i % 250, from("203.0.113.7")),
        )]
    })
    .await;
    let retry: u64 = response.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=3).contains(&retry), "{retry}");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("/rate-limits"));

    // Another client is unaffected, and so are cheap routes for the same one.
    let other = from("203.0.113.8");
    assert_ne!(
        status(&app, &path, "localhost", &[("x-forwarded-for", &other)]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    let same = from("203.0.113.7");
    assert_eq!(
        status(
            &app,
            "/rate-limits",
            "localhost",
            &[("x-forwarded-for", &same)]
        )
        .await,
        StatusCode::OK
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.limit.shared-hosts]
async fn engine_host_routes_share_the_same_limits(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let host = state.config.engine_api_hosts[0].clone();
    let app = api_app(&state);
    let client = from("203.0.113.9");
    let path = format!("/games/{}/frames", Uuid::new_v4());
    // Replay tier, 60/min: drain it on the engine host. The bucket refills
    // one token per second while the loop runs, so count instead of
    // assuming request 61 is the first refusal.
    let started = Instant::now();
    let (admitted, _) = send_until_429(&app, &path, &host, &[("x-forwarded-for", &client)]).await;
    let refill = usize::try_from(started.elapsed().as_secs()).unwrap() + 1;
    assert!(
        (60..=60 + refill).contains(&admitted),
        "{admitted} admitted, refill allowance {refill}"
    );
    // The same client's /api budget is the same bucket: at most a token
    // refilled since, where a separate bucket would admit another 60.
    let api_path = format!("/api/games/{}/frames", Uuid::new_v4());
    let (admitted, response) = send_until_429(
        &app,
        &api_path,
        "localhost",
        &[("x-forwarded-for", &client)],
    )
    .await;
    assert!(admitted <= 1, "{admitted} admitted on /api");
    assert_eq!(
        response
            .headers()
            .get_all(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .iter()
            .count(),
        1,
        "the /api 429 carries exactly one CORS header"
    );
    let (_, engine) = send_until_429(
        &app,
        &path,
        &host,
        &[
            ("x-forwarded-for", &client),
            ("origin", "https://board.battlesnake.com"),
        ],
    )
    .await;
    assert_eq!(
        engine
            .headers()
            .get_all(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .iter()
            .count(),
        1,
        "the engine host's CORS layer covers its 429 once"
    );
    // The engine host's own exempt health checks still answer.
    assert_eq!(
        status(
            &app,
            "/healthz/ready",
            &host,
            &[("x-forwarded-for", &client)]
        )
        .await,
        StatusCode::OK
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.limit.exempt]
async fn health_and_static_assets_are_never_limited(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let app = api_app(&state);
    let client = from("203.0.113.10");
    for _ in 0..300 {
        assert_ne!(
            status(
                &app,
                "/robots.txt",
                "localhost",
                &[("x-forwarded-for", &client)]
            )
            .await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert_eq!(
        status(
            &app,
            "/.well-known/apple-app-site-association",
            "localhost",
            &[("x-forwarded-for", &client)]
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        lock(&state.rate_limiter.counters).buckets.len(),
        0,
        "exempt routes never create a bucket"
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn requests_without_forwarded_for_are_not_limited(db: PgPool) {
    // Local dev, tests, internal callers: nothing to key on.
    let state = AppState::test_from_pool(db);
    let app = api_app(&state);
    let path = format!("/api/games/{}/frames", Uuid::new_v4());
    for _ in 0..100 {
        assert_ne!(
            status(&app, &path, "localhost", &[]).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn kill_switch_disables_limits(db: PgPool) {
    let mut state = AppState::test_from_pool(db);
    let mut config = (*state.config).clone();
    config.rate_limits_enabled = false;
    state.config = Arc::new(config);
    let app = api_app(&state);
    let client = from("203.0.113.11");
    let path = format!("/api/games/{}/frames", Uuid::new_v4());
    for _ in 0..100 {
        assert_ne!(
            status(&app, &path, "localhost", &[("x-forwarded-for", &client)]).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.identity.account]
// r[verify rate-limit.identity.multiplier]
async fn signed_in_clients_are_keyed_per_account_at_five_times(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let session_id = create_user_session(&db, 972_001, false).await;
    let cookie = format!(
        "{}={}",
        crate::models::session::SESSION_COOKIE_NAME,
        signed_session_cookie(&state, session_id)
    );
    // A frames 404 is the cheapest limited request (replay tier). Exact
    // per-tier budgets are covered by the unit tests above.
    let path = format!("/api/games/{}/frames", Uuid::new_v4());
    // A different IP each time: the account is the key. Per-IP keying would
    // give each of the 200 IPs its own 60 and never reach a 429 this soon.
    drain_bucket(&app, &path, 300, |i| {
        vec![
            ("x-forwarded-for", from(&format!("198.51.100.{}", i % 200))),
            ("cookie", cookie.clone()),
        ]
    })
    .await;
    let client = from("198.51.100.250");
    // The same IP without the cookie has its own anonymous budget.
    assert_ne!(
        status(&app, &path, "localhost", &[("x-forwarded-for", &client)]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.identity.account]
async fn api_token_clients_are_keyed_per_account(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let user_id = create_user(&db, 972_002, false).await;
    let token = crate::models::api_token::create_api_token(
        &db,
        user_id,
        "rate-limit",
        crate::models::api_token::Permission::ALL.as_slice(),
        crate::models::api_token::SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();
    let bearer = format!("Bearer {}", token.secret);
    let client = from("198.51.100.77");
    // A frames 404 is the cheapest limited request (replay tier). Exact
    // per-tier budgets are covered by the unit tests above.
    let path = format!("/api/games/{}/frames", Uuid::new_v4());
    // 300, not the anonymous 60: the token's account is the key.
    drain_bucket(&app, &path, 300, |_| {
        vec![
            ("x-forwarded-for", client.clone()),
            ("authorization", bearer.clone()),
        ]
    })
    .await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.identity.invalid]
async fn invalid_tokens_and_anonymous_sessions_count_as_the_ip(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let anonymous_session: Uuid =
        sqlx::query_scalar("INSERT INTO sessions DEFAULT VALUES RETURNING session_id")
            .fetch_one(&db)
            .await
            .unwrap();
    let cookie = format!(
        "{}={}",
        crate::models::session::SESSION_COOKIE_NAME,
        signed_session_cookie(&state, anonymous_session)
    );
    let client = from("198.51.100.88");
    // A frames 404 is the cheapest limited request: fast requests keep the
    // drain well ahead of the bucket's refill.
    let path = format!("/api/games/{}/frames", Uuid::new_v4());
    // Fresh fake tokens and a session with no user don't buy new buckets:
    // all of them share the IP's anonymous 60.
    drain_bucket(&app, &path, 60, |i| {
        if i % 2 == 0 {
            vec![
                ("x-forwarded-for", client.clone()),
                ("authorization", format!("Bearer fake-{i}")),
            ]
        } else {
            vec![
                ("x-forwarded-for", client.clone()),
                ("cookie", cookie.clone()),
            ]
        }
    })
    .await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.limit.replay-sockets]
async fn replay_slot_reaches_the_handler_and_caps_concurrency(db: PgPool) {
    // A stand-in replay route behind the real middleware that keeps every
    // slot it is handed, the way the upgrade task holds one per socket.
    let state = AppState::test_from_pool(db);
    let held: Arc<Mutex<Vec<ReplaySlot>>> = Arc::default();
    let held_in_handler = held.clone();
    let app: Router = Router::new()
        .route(
            "/api/games/{id}/events",
            get(move |slot: Option<Extension<ReplaySlot>>| {
                let held = held_in_handler.clone();
                async move {
                    let Extension(slot) = slot.expect("middleware hands the handler a slot");
                    held.lock().unwrap().push(slot);
                    StatusCode::SWITCHING_PROTOCOLS
                }
            }),
        )
        .layer(axum::middleware::from_fn_with_state(state.clone(), enforce))
        .with_state(state.clone());
    let client = from("198.51.100.99");
    let path = format!("/api/games/{}/events", Uuid::new_v4());
    for _ in 0..20 {
        assert_eq!(
            status(&app, &path, "localhost", &[("x-forwarded-for", &client)]).await,
            StatusCode::SWITCHING_PROTOCOLS
        );
    }
    let refused = send_with_host(
        &app,
        "GET",
        &path,
        "localhost",
        &[("x-forwarded-for", &client)],
    )
    .await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()[header::RETRY_AFTER], "10");

    let key = ClientKey::Ip(ip("198.51.100.99"));
    assert_eq!(state.rate_limiter.open_sockets(key), 20);
    held.lock().unwrap().pop();
    assert_eq!(state.rate_limiter.open_sockets(key), 19);
    assert_eq!(
        status(&app, &path, "localhost", &[("x-forwarded-for", &client)]).await,
        StatusCode::SWITCHING_PROTOCOLS
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.policy.page]
async fn policy_page_is_public_and_linked_from_the_footer(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let app = api_app(&state);
    let response = send_with_host(&app, "GET", "/rate-limits", "localhost", &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("API &amp; Rate Limits"));
    assert!(html.contains(r#"href="/rate-limits""#), "footer link");
}

/// Sends `n` requests to `path` and returns how many were 429.
async fn count_limited(app: &Router, path: &str, n: usize, auth: (&'static str, &str)) -> usize {
    let client = from("198.51.100.99");
    let mut limited = 0;
    for _ in 0..n {
        if status(
            app,
            path,
            "localhost",
            &[("x-forwarded-for", &client), auth],
        )
        .await
            == StatusCode::TOO_MANY_REQUESTS
        {
            limited += 1;
        }
    }
    limited
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.identity.admin]
async fn admin_sessions_are_not_limited(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let session_id = create_user_session(&db, 972_010, true).await;
    let cookie = format!(
        "{}={}",
        crate::models::session::SESSION_COOKIE_NAME,
        signed_session_cookie(&state, session_id)
    );
    // Well past the 300/min account replay budget.
    let frames = format!("/api/games/{}/frames", Uuid::new_v4());
    assert_eq!(
        count_limited(&app, &frames, 350, ("cookie", &cookie)).await,
        0
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.identity.admin]
async fn admin_personal_tokens_are_not_limited(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let user_id = create_user(&db, 972_011, true).await;
    let token = crate::models::api_token::create_api_token(
        &db,
        user_id,
        "load-test",
        crate::models::api_token::Permission::ALL.as_slice(),
        crate::models::api_token::SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();
    let bearer = format!("Bearer {}", token.secret);
    let frames = format!("/api/games/{}/frames", Uuid::new_v4());
    assert_eq!(
        count_limited(&app, &frames, 350, ("authorization", &bearer)).await,
        0
    );
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
// r[verify rate-limit.identity.admin]
async fn admin_tokens_held_by_oauth_clients_stay_limited(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let user_id = create_user(&db, 972_012, true).await;
    let client = crate::models::oauth::create_client(
        &db,
        crate::models::oauth::CreateOauthClientInput {
            name: "ratelimit-client".to_string(),
            logo_url: None,
            homepage_url: Some("https://ratelimit-client.example".to_string()),
            onboarding_url: None,
            description: None,
            kind: crate::models::oauth::OauthClientKind::Standard,
            redirect_uris: vec!["https://ratelimit-client.example/cb".to_string()],
            hosting_domains: vec![],
        },
    )
    .await
    .unwrap();
    let mut tx = db.begin().await.unwrap();
    let grant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO oauth_grants (user_id, oauth_client_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(user_id)
    .bind(client.client.id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let token = crate::models::api_token::create_api_token_on(
        &mut tx,
        user_id,
        "client-token",
        crate::models::api_token::Permission::ALL.as_slice(),
        crate::models::api_token::SnakeAccess::All,
        &[],
        Some(grant_id),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let bearer = format!("Bearer {}", token.secret);
    // The normal account budget (replay tier, 300 per account).
    let entry = format!("/api/games/{}/frames", Uuid::new_v4());
    drain_bucket(&app, &entry, 300, |_| {
        vec![
            ("x-forwarded-for", from("198.51.100.99")),
            ("authorization", bearer.clone()),
        ]
    })
    .await;
}
