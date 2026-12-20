//! A real HTTP fake snake for tests that must observe the wire: it records
//! every request in arrival order and how many were in flight at once, so
//! "calls never overlap" is provable (DEV-3304).

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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

struct Inner {
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    delay: Duration,
    log: Mutex<Vec<Entry>>,
    counts: Mutex<HashMap<String, usize>>,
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
        arrived: Instant::now(),
    });

    tokio::time::sleep(inner.delay).await;
    let reply = if method == Method::GET {
        r#"{"apiversion":"1"}"#.to_string()
    } else if path == "/move" {
        center_move(json.as_ref())
    } else {
        "{}".to_string()
    };
    (StatusCode::OK, reply).into_response()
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
