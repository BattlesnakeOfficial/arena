//! A real HTTP fake snake for tests that must observe the wire: it records
//! every request in arrival order and how many were in flight at once, so
//! "calls never overlap" is provable (DEV-3304).

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri, header::LOCATION},
    response::{IntoResponse, Redirect, Response},
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// One request the fake saw.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub method: String,
    pub path: String,
    /// Which time this path was hit (1-based).
    pub occurrence: usize,
    pub turn: Option<i64>,
    pub game_id: Option<String>,
    /// `board.width`, recorded for `/start` only.
    pub board_width: Option<i64>,
    /// `board.snakes.len()`, recorded for `/start` only.
    pub snakes: Option<usize>,
    /// The whole JSON body, when there was one.
    pub body: Option<serde_json::Value>,
    pub arrived: Instant,
}

impl Entry {
    /// `"POST /move turn=1"`-style label for order assertions.
    pub fn label(&self) -> String {
        match self.turn {
            Some(turn) => format!("{} {} turn={turn}", self.method, self.path),
            None => format!("{} {}", self.method, self.path),
        }
    }
}

/// How long a gated `POST /start` waits for its release before the fake
/// records an expiry (a test failure) and carries on.
const GATE_WAIT: Duration = Duration::from_secs(3);

/// A scripted reply for one occurrence of one path.
struct Script {
    status: u16,
    /// `None` keeps the normal computed body (so the engine still advances
    /// predictably even on a scripted HTTP 500).
    body: Option<String>,
}

#[derive(Default)]
struct Config {
    /// Overrides the `GET /` body.
    info_body: Option<String>,
    /// Overrides every `/move` reply.
    move_response: Option<(u16, String)>,
    scripts: HashMap<(String, usize), Script>,
    stalls: HashMap<(String, usize), Duration>,
    /// Every reply is a redirect to this path.
    redirect: Option<&'static str>,
}

struct Gate {
    arrived: Option<oneshot::Sender<()>>,
    release: Option<oneshot::Receiver<()>>,
}

struct Inner {
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    delay: Duration,
    log: Mutex<Vec<Entry>>,
    counts: Mutex<HashMap<String, usize>>,
    config: Mutex<Config>,
    /// Armed on `POST /start` number two.
    gate: Mutex<Option<Gate>>,
    gate_expired: AtomicBool,
}

struct InFlight<'a>(&'a Inner);

impl<'a> InFlight<'a> {
    fn enter(inner: &'a Inner) -> Self {
        let now = inner.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        inner.peak.fetch_max(now, Ordering::SeqCst);
        Self(inner)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) struct FakeSnake {
    inner: Arc<Inner>,
    origin: String,
    server: JoinHandle<()>,
}

impl Drop for FakeSnake {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl FakeSnake {
    /// Start on an ephemeral port; every response waits `delay` first.
    pub async fn start(delay: Duration) -> Self {
        let inner = Arc::new(Inner {
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            delay,
            log: Mutex::new(Vec::new()),
            counts: Mutex::new(HashMap::new()),
            config: Mutex::new(Config::default()),
            gate: Mutex::new(None),
            gate_expired: AtomicBool::new(false),
        });
        let app = Router::new().fallback(handle).with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            inner,
            origin,
            server,
        }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.inner.log.lock().unwrap().clone()
    }

    pub fn max_in_flight(&self) -> usize {
        self.inner.peak.load(Ordering::SeqCst)
    }

    /// Requests being handled right now (a gated or stalled one still counts).
    pub fn in_flight(&self) -> usize {
        self.inner.in_flight.load(Ordering::SeqCst)
    }

    /// Whether a gated request ever gave up waiting for its release.
    pub fn gate_expired(&self) -> bool {
        self.inner.gate_expired.load(Ordering::SeqCst)
    }

    /// Hold `POST /start` number `n` (only 2 is supported) after logging it.
    /// The receiver fires when it arrives; the sender releases it (dropping
    /// the sender releases too).
    pub fn set_gate(&self, n: usize) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        assert_eq!(n, 2, "only POST /start number two can be gated");
        let (arrived_tx, arrived_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.inner.gate.lock().unwrap() = Some(Gate {
            arrived: Some(arrived_tx),
            release: Some(release_rx),
        });
        (arrived_rx, release_tx)
    }

    /// Replace the `GET /` body with `{"apiversion": .., "author": ..}`
    /// (values are interpolated raw, so they may carry JSON escapes).
    pub fn set_info_response(&self, apiversion: &str, author: &str) {
        self.inner.config.lock().unwrap().info_body = Some(format!(
            r#"{{"apiversion":"{apiversion}","author":"{author}","version":"1"}}"#
        ));
    }

    /// Every `/move` replies with this status and body.
    pub fn set_move_response(&self, status: u16, body: &str) {
        self.inner.config.lock().unwrap().move_response = Some((status, body.to_string()));
    }

    /// Reply to occurrence `n` (1-based) of `path` with `status`; `body`
    /// `None` keeps the normal computed body. Takes precedence over defaults.
    pub fn script(&self, path: &str, n: usize, status: u16, body: Option<&str>) {
        self.inner.config.lock().unwrap().scripts.insert(
            (path.to_string(), n),
            Script {
                status,
                body: body.map(str::to_string),
            },
        );
    }

    /// Answer everything with a 307 to `path`, which redirects as well.
    pub fn redirect_to(&self, path: &'static str) {
        self.inner.config.lock().unwrap().redirect = Some(path);
    }

    /// Occurrence `n` of `path` sleeps `stall` before its normal reply, so it
    /// can outlive the client's deadline while the game continues.
    pub fn script_stall(&self, path: &str, n: usize, stall: Duration) {
        self.inner
            .config
            .lock()
            .unwrap()
            .stalls
            .insert((path.to_string(), n), stall);
    }
}

async fn handle(
    State(inner): State<Arc<Inner>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let _guard = InFlight::enter(&inner);
    let path = uri.path().to_string();
    let json: Option<serde_json::Value> = serde_json::from_slice(&body).ok();
    let occurrence = {
        let mut counts = inner.counts.lock().unwrap();
        let count = counts.entry(path.clone()).or_insert(0);
        *count += 1;
        *count
    };
    let is_start = path == "/start";
    inner.log.lock().unwrap().push(Entry {
        method: method.to_string(),
        path: path.clone(),
        occurrence,
        turn: json.as_ref().and_then(|j| j["turn"].as_i64()),
        game_id: json
            .as_ref()
            .and_then(|j| j["game"]["id"].as_str().map(str::to_string)),
        board_width: json
            .as_ref()
            .filter(|_| is_start)
            .and_then(|j| j["board"]["width"].as_i64()),
        snakes: json
            .as_ref()
            .filter(|_| is_start)
            .and_then(|j| j["board"]["snakes"].as_array().map(Vec::len)),
        body: json.clone(),
        arrived: Instant::now(),
    });

    if is_start && occurrence == 2 {
        let gate = inner.gate.lock().unwrap().take();
        if let Some(Gate {
            mut arrived,
            mut release,
        }) = gate
        {
            if let Some(tx) = arrived.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release.take()
                && tokio::time::timeout(GATE_WAIT, rx).await.is_err()
            {
                inner.gate_expired.store(true, Ordering::SeqCst);
            }
        }
    }

    // Config is read under the lock and released before any await.
    let (stall, script, info_body, move_response, redirect) = {
        let config = inner.config.lock().unwrap();
        let key = (path.clone(), occurrence);
        (
            config.stalls.get(&key).copied(),
            config.scripts.get(&key).map(|s| (s.status, s.body.clone())),
            config.info_body.clone(),
            config.move_response.clone(),
            config.redirect,
        )
    };
    tokio::time::sleep(inner.delay).await;
    if let Some(stall) = stall {
        tokio::time::sleep(stall).await;
    }

    if let Some(path) = redirect {
        return Redirect::temporary(path).into_response();
    }

    let computed = if method == Method::GET {
        info_body.unwrap_or_else(|| r#"{"apiversion":"1"}"#.to_string())
    } else if path == "/move" {
        match &move_response {
            Some((_, body)) => body.clone(),
            None => center_move(json.as_ref()),
        }
    } else {
        "{}".to_string()
    };
    let (status, body) = match script {
        Some((status, body)) => (status, body.unwrap_or(computed)),
        None => match (&move_response, path == "/move") {
            (Some((status, _)), true) => (*status, computed),
            _ => (200, computed),
        },
    };
    (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), body).into_response()
}

/// A move toward the middle of the board (horizontal on ties), so the snake
/// never walks into a wall.
fn center_move(json: Option<&serde_json::Value>) -> String {
    let direction = (|| {
        let j = json?;
        let (x, y) = (
            j["you"]["head"]["x"].as_i64()?,
            j["you"]["head"]["y"].as_i64()?,
        );
        let (cx, cy) = (
            j["board"]["width"].as_i64()? / 2,
            j["board"]["height"].as_i64()? / 2,
        );
        Some(if (cx - x).abs() >= (cy - y).abs() {
            if cx > x { "right" } else { "left" }
        } else if cy > y {
            "up"
        } else {
            "down"
        })
    })()
    .unwrap_or("up");
    format!(r#"{{"move":"{direction}"}}"#)
}

/// What a [`FakeProxy`] does with a request.
#[derive(Debug, Clone)]
pub(crate) enum ProxyMode {
    /// Call the snake and report this latency, whatever it really took.
    Forward { latency_ms: u64 },
    /// Refuse the token: 407 without a latency.
    Reject,
    /// Break down: 502 without a latency.
    Fault,
    /// Answer in the snake's place, like a block page in front of it.
    Reply {
        status: u16,
        body: &'static str,
        latency_ms: u64,
    },
}

struct ProxyInner {
    client: reqwest::Client,
    /// The mode from each request number (1-based) on.
    modes: Mutex<std::collections::BTreeMap<usize, ProxyMode>>,
    /// The path each request was for, in order.
    targets: Mutex<Vec<String>>,
}

/// An engine proxy that forwards to `X-Request-URI`, for tests that compare
/// regions (DEV-3693).
pub(crate) struct FakeProxy {
    inner: Arc<ProxyInner>,
    origin: String,
    server: JoinHandle<()>,
}

impl Drop for FakeProxy {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl FakeProxy {
    /// Forward everything, reporting `latency_ms`.
    pub async fn start(latency_ms: u64) -> Self {
        let inner = Arc::new(ProxyInner {
            // Like the real proxy, pass a redirect on instead of following it.
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            modes: Mutex::new([(1, ProxyMode::Forward { latency_ms })].into()),
            targets: Mutex::new(Vec::new()),
        });
        let app = Router::new()
            .fallback(handle_proxied)
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            inner,
            origin,
            server,
        }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Switch to `mode` from request `n` (1-based) on. In a comparison, a
    /// region's requests are `/start`, the warm-up, then the counted moves, so
    /// its first counted move is request 3.
    pub fn set_mode_from(&self, n: usize, mode: ProxyMode) {
        self.inner.modes.lock().unwrap().insert(n, mode);
    }

    /// The path of every request so far.
    pub fn targets(&self) -> Vec<String> {
        self.inner.targets.lock().unwrap().clone()
    }
}

async fn handle_proxied(
    State(inner): State<Arc<ProxyInner>>,
    method: Method,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    const LATENCY: &str = "X-Battlesnake-Latency-Ms";
    let target = headers["X-Request-URI"].to_str().unwrap().to_string();
    let n = {
        let mut targets = inner.targets.lock().unwrap();
        targets.push(target.parse::<Uri>().unwrap().path().to_string());
        targets.len()
    };
    let mode = {
        let modes = inner.modes.lock().unwrap();
        modes.range(..=n).next_back().unwrap().1.clone()
    };
    match mode {
        ProxyMode::Forward { latency_ms } => {
            let reply = inner
                .client
                .request(method, target)
                .body(body)
                .send()
                .await
                .unwrap();
            let status = reply.status();
            let location = reply.headers().get(LOCATION).cloned();
            let body = reply.text().await.unwrap();
            let mut response = (status, [(LATENCY, latency_ms.to_string())], body).into_response();
            if let Some(location) = location {
                response.headers_mut().insert(LOCATION, location);
            }
            response
        }
        ProxyMode::Reject => StatusCode::PROXY_AUTHENTICATION_REQUIRED.into_response(),
        ProxyMode::Fault => StatusCode::BAD_GATEWAY.into_response(),
        ProxyMode::Reply {
            status,
            body,
            latency_ms,
        } => (
            StatusCode::from_u16(status).unwrap(),
            [(LATENCY, latency_ms.to_string())],
            body,
        )
            .into_response(),
    }
}
