use super::{
    AppState, AssetKind, Method, Request, Response, Status, Utc, exporter_miss, header, live_svg,
    no_store, pool::Delivery, public,
};
use crate::{
    engine_models::EngineGameFrame,
    models::game::{GameRow, GameStatus, get_game_row_by_any_id},
    routes::og,
};
use arena::observability_declarations::{LEGACY_EXPORTER, LEGACY_GIF};
use axum::{body::Bytes, extract::State, response::IntoResponse};
use chrono::DateTime;
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
enum ExportSpec {
    Animation {
        range: Option<(i32, i32)>,
        delay_cs: u16,
        final_cs: u16,
    },
    Still {
        turn: i32,
    },
    Ascii {
        turn: i32,
    },
}
#[derive(Clone)]
pub(super) enum Failure {
    Missing,
    Invalid(String),
    Busy,
    Unavailable,
}
impl Failure {
    fn response(self, path: &str, finished: bool) -> Response {
        match self {
            Self::Missing => {
                let r = (Status::NOT_FOUND, "resource not found").into_response();
                if finished {
                    public(r, path)
                } else {
                    no_store(r)
                }
            }
            Self::Invalid(msg) => no_store((Status::BAD_REQUEST, msg).into_response()),
            Self::Busy => no_store(Status::TOO_MANY_REQUESTS.into_response()),
            Self::Unavailable => no_store(Status::SERVICE_UNAVAILABLE.into_response()),
        }
    }
}
pub(super) type Output = Result<Bytes, Failure>;

fn animation(query: &str) -> Result<ExportSpec, Failure> {
    let first = |key: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    };
    let delay = |key: &str, default| {
        let Some(v) = first(key) else {
            return Ok(default);
        };
        if !v
            .strip_prefix(['+', '-'])
            .unwrap_or(&v)
            .bytes()
            .all(|b| b.is_ascii_digit())
            || matches!(v.as_ref(), "" | "+" | "-")
        {
            return Ok(default);
        }
        v.parse::<i64>()
            .ok()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| Failure::Invalid(format!("invalid {key} parameter: {v}")))
    };
    let mut range = None;
    if let Some(v) = first("frames")
        && let Some((a, b)) = v.split_once('-')
        && !b.contains('-')
    {
        let invalid = || Failure::Invalid(format!("invalid frames parameter: {v}"));
        let start = a.parse::<i32>().map_err(|_| invalid())?;
        let end = b.parse::<i32>().map_err(|_| invalid())?;
        if start > end {
            return Err(invalid());
        }
        range = Some((start, end));
    }
    Ok(ExportSpec::Animation {
        range,
        delay_cs: delay("frameDelay", 8)?,
        final_cs: delay("loopDelay", 200)?,
    })
}
fn size(stem: &str) -> Option<(u64, u64)> {
    let (w, h) = stem.split_once('x')?;
    if !w.bytes().chain(h.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((w.parse().ok()?, h.parse().ok()?))
}
fn dimensions((w, h): (i32, i32), requested: Option<(u64, u64)>) -> Result<(u16, u16), String> {
    let options = [10, 20, 30, 40].map(|scale| ((w * scale + 4) as u16, (h * scale + 4) as u16));
    let Some((x, y)) = requested else {
        return Ok(options[1]);
    };
    options
        .into_iter()
        .find(|&(a, b)| (u64::from(a), u64::from(b)) == (x, y))
        .ok_or_else(|| {
            format!(
                "Dimensions {x}x{y} invalid - valid options are: {}",
                options.map(|(a, b)| format!("{a}x{b}")).join(", ")
            )
        })
}
fn db_error(error: color_eyre::Report) -> Response {
    tracing::error!("export lookup failed: {error:#}");
    no_store(Status::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_turn(n: &str) -> Result<i32, String> {
    use std::num::IntErrorKind;

    n.parse::<i32>().map_err(|error| {
        let reason = match error.kind() {
            IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => "value out of range",
            _ => "invalid syntax",
        };
        format!("strconv.Atoi: parsing {n:?}: {reason}")
    })
}

/// Who is asking for an export, which decides whether a request may render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The legacy exporter host: GET renders on demand (Go exporter parity).
    Exporter,
    /// The site's `GET /games/{id}/gif`: serves a cached render, never renders.
    /// Shared and embedded links keep working once a GIF exists, and a link
    /// crawler can't turn page views into renders.
    SiteCached,
    /// The site's `POST /games/{id}/gif` (the game page's Download GIF form):
    /// renders through the pool and returns an attachment.
    SiteRender,
}
impl Mode {
    fn method(self) -> Method {
        match self {
            Self::Exporter | Self::SiteCached => Method::GET,
            Self::SiteRender => Method::POST,
        }
    }
}

/// Legacy exporter host routes.
pub(crate) async fn serve(State(state): State<AppState>, req: Request) -> Response {
    handle(state, req, Mode::Exporter).await
}
/// Site `GET /games/{id}/gif`: cache only.
pub(crate) async fn site_cached(State(state): State<AppState>, req: Request) -> Response {
    handle(state, req, Mode::SiteCached).await
}
/// Site `POST /games/{id}/gif`: render and download.
pub(crate) async fn site_render(State(state): State<AppState>, req: Request) -> Response {
    handle(state, req, Mode::SiteRender).await
}

/// The site's response to a GET for a GIF nobody has rendered yet. 404 rather
/// than a redirect to the game page: an `<img>` embed breaks either way, and
/// a redirect would turn every crawled GIF URL into a full game-page render.
fn not_rendered(game_id: Uuid) -> Response {
    no_store(
        (
            Status::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            format!(
                "This GIF hasn't been rendered yet. Open /games/{game_id} and use Download GIF.\n"
            ),
        )
            .into_response(),
    )
}

/// How one exporter-host GIF request that reached the pool ended.
#[derive(Default, Clone, Copy)]
enum PoolResult {
    Cached,
    Rendered,
    Shared,
    Busy,
    /// Any other error, or a request dropped while it waited.
    #[default]
    Failed,
}
impl PoolResult {
    fn of(output: &Result<(Bytes, Delivery), Failure>) -> Self {
        match output {
            Ok((_, Delivery::Cached)) => Self::Cached,
            Ok((_, Delivery::Rendered)) => Self::Rendered,
            Ok((_, Delivery::Shared)) => Self::Shared,
            Err(Failure::Busy) => Self::Busy,
            Err(Failure::Missing | Failure::Invalid(_) | Failure::Unavailable) => Self::Failed,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::Rendered => "rendered",
            Self::Shared => "shared",
            Self::Busy => "busy",
            Self::Failed => "failed",
        }
    }
}
/// Logs its result once, when dropped.
#[derive(Default)]
struct PoolAttempt(PoolResult);
impl Drop for PoolAttempt {
    fn drop(&mut self) {
        // The declarations match this message exactly.
        tracing::info!(
            legacy_host = LEGACY_EXPORTER,
            legacy_kind = LEGACY_GIF,
            legacy_result = self.0.label(),
            "legacy GIF pool result"
        );
    }
}

async fn handle(state: AppState, req: Request, mode: Mode) -> Response {
    let uri = req.uri();
    let Ok(path) = urlencoding::decode(uri.path()) else {
        return exporter_miss().await;
    };
    if req.method() != mode.method()
        || path.matches('/').count() != uri.path().matches('/').count()
        || path.contains('\\')
    {
        return exporter_miss().await;
    }
    let parts = path.split('/').collect::<Vec<_>>();
    let (id, file, turn) = match parts.as_slice() {
        ["", "games", id, file] => (*id, *file, None),
        ["", "games", id, "frames", file] if file.ends_with(".txt") => {
            (*id, "ascii", file.strip_suffix(".txt"))
        }
        ["", "games", id, "frames", n, file] => (*id, *file, Some(*n)),
        _ => return exporter_miss().await,
    };
    let bad = |msg: String| public((Status::BAD_REQUEST, msg).into_response(), &path);
    let requested = match file {
        "gif" => None,
        "ascii" if turn.is_some() => None,
        _ => {
            let Some(stem) = file.strip_suffix(".gif") else {
                return exporter_miss().await;
            };
            let Some(dims) = size(stem) else {
                return bad(format!(
                    "Invalid dimensions: {stem:?} not of the format <WIDTH>x<HEIGHT>."
                ));
            };
            Some(dims)
        }
    };
    let spec = if let Some(n) = turn {
        let turn = match parse_turn(n) {
            Ok(turn) => turn,
            Err(msg) => return bad(msg),
        };
        if file == "ascii" {
            ExportSpec::Ascii { turn }
        } else {
            ExportSpec::Still { turn }
        }
    } else {
        match animation(uri.query().unwrap_or_default()) {
            Ok(s) => s,
            Err(e) => return e.response(&path, false),
        }
    };
    let missing = || Failure::Missing.response(&path, true);
    let Ok(id) = Uuid::parse_str(id) else {
        return missing();
    };
    let record = match get_game_row_by_any_id(&state.db, id).await {
        Ok(Some(r)) => r,
        Ok(None) => return missing(),
        Err(e) => return db_error(e),
    };
    let resolved = record.game.game_id;
    match crate::routes::achievements::game_is_hidden(&state.db, resolved).await {
        Ok(true) => return Failure::Missing.response(&path, false),
        Err(e) => return db_error(e),
        Ok(false) => {}
    }
    let sides = og::board_sides(&record.game.board_size);
    let dims = match dimensions(sides, requested) {
        Ok(d) => d,
        Err(msg) => return bad(msg),
    };
    let finished = record.game.status == GameStatus::Finished;
    let gif = !matches!(spec, ExportSpec::Ascii { .. });
    let now = req
        .extensions()
        .get::<DateTime<Utc>>()
        .copied()
        .unwrap_or_else(Utc::now);
    let key = super::pool::key(&path, resolved, &format!("{dims:?}/{spec:?}"));
    if mode == Mode::SiteCached {
        return match super::pool::cached(state.object_store.as_ref(), &key, finished).await {
            Some(bytes) => public(
                ([(header::CONTENT_TYPE, "image/gif")], bytes).into_response(),
                &path,
            ),
            None => not_rendered(resolved),
        };
    }
    let job = Job {
        state,
        record,
        spec,
        dims,
        sides,
        now,
    };
    let pool = job.state.exports.clone();
    let output = {
        let mut attempt = (mode == Mode::Exporter && gif).then(PoolAttempt::default);
        let output = pool.run(key, job, finished, gif).await;
        if let Some(attempt) = &mut attempt {
            attempt.0 = PoolResult::of(&output);
        }
        output.map(|(bytes, _)| bytes)
    };
    match output {
        Err(Failure::Busy) if mode == Mode::SiteRender => no_store(
            (
                Status::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "10")],
                "The GIF exporter is busy. Try again in a few seconds.\n",
            )
                .into_response(),
        ),
        Err(e) => e.response(&path, finished),
        Ok(bytes) if mode == Mode::SiteRender => no_store(
            (
                [
                    (header::CONTENT_TYPE, "image/gif".to_owned()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"battlesnake-{resolved}.gif\""),
                    ),
                ],
                bytes,
            )
                .into_response(),
        ),
        Ok(bytes) => {
            let mime = if gif {
                "image/gif"
            } else {
                "text/plain; charset=utf-8"
            };
            let res = ([(header::CONTENT_TYPE, mime)], bytes).into_response();
            if finished {
                public(res, &path)
            } else {
                no_store(res)
            }
        }
    }
}

pub(super) struct Job {
    pub state: AppState,
    record: GameRow,
    spec: ExportSpec,
    dims: (u16, u16),
    sides: (i32, i32),
    now: DateTime<Utc>,
}
fn unavailable(error: color_eyre::Report) -> Failure {
    tracing::warn!("export failed: {error:#}");
    Failure::Unavailable
}
impl Job {
    pub(super) async fn frames(&self) -> Result<Vec<EngineGameFrame>, Failure> {
        let bounds = match self.spec {
            ExportSpec::Animation { range, .. } => range,
            ExportSpec::Still { turn } | ExportSpec::Ascii { turn } => Some((turn, turn)),
        };
        let (from, to) = if let Some((a, b)) = bounds {
            let last = crate::game_clips::game_last_turn(&self.state, &self.record)
                .await
                .map_err(unavailable)?
                .ok_or(Failure::Unavailable)?;
            if a < 0 || a > last {
                return Err(if matches!(self.spec, ExportSpec::Animation { .. }) {
                    Failure::Invalid(format!("invalid frames parameter: {a}-{b}"))
                } else {
                    Failure::Missing
                });
            }
            (a, b.min(last))
        } else {
            (0, i32::MAX)
        };
        let frames = crate::clips::load_frames_for_window(&self.state, &self.record, from, to)
            .await
            .map_err(unavailable)?;
        let last = frames.last().ok_or(Failure::Unavailable)?.turn;
        if (bounds.is_some() && last != to)
            || frames.len() as i64 != i64::from(last) - i64::from(from) + 1
            || frames.iter().zip(from..=last).any(|(f, t)| f.turn != t)
        {
            return Err(Failure::Unavailable);
        }
        Ok(frames)
    }
    pub(super) fn render(self, mut frames: Vec<EngineGameFrame>) -> Output {
        let (w, h) = self.sides;
        let timing = match self.spec {
            ExportSpec::Ascii { .. } => return Ok(ascii(&frames[0], w, h).into()),
            ExportSpec::Still { .. } => None,
            ExportSpec::Animation {
                delay_cs, final_cs, ..
            } => Some((delay_cs, final_cs)),
        };
        let arts = frames
            .iter_mut()
            .map(|frame| {
                for snake in &mut frame.snakes {
                    for (kind, slug) in [
                        (AssetKind::Head, &mut snake.head_type),
                        (AssetKind::Tail, &mut snake.tail_type),
                    ] {
                        if slug
                            .as_deref()
                            .and_then(|s| live_svg(kind, s, self.now))
                            .is_none()
                        {
                            *slug = Some("default".into());
                        }
                    }
                }
                og::board(w, h, Some(frame), true)
            })
            .collect::<Vec<_>>();
        crate::clips::encode_gif(&arts, self.dims.0, self.dims.1, timing)
            .map(Bytes::from)
            .map_err(unavailable)
    }
}

fn ascii(frame: &EngineGameFrame, w: i32, h: i32) -> Vec<u8> {
    let mut cells = vec![b' '; (w * h) as usize];
    let index = |p: &crate::engine_models::Point| {
        ((0..w).contains(&p.x) && (0..h).contains(&p.y)).then(|| (p.y * w + p.x) as usize)
    };
    let snakes = |cells: &mut [u8], dead: bool| {
        for s in &frame.snakes {
            if s.death.is_some() != dead
                || s.death
                    .as_ref()
                    .is_some_and(|d| frame.turn.saturating_sub(d.turn) > 10)
            {
                continue;
            }
            for (i, p) in s.body.iter().enumerate() {
                let Some(j) = index(p) else { continue };
                if i > 0 && index(&s.body[0]) == Some(j) {
                    continue;
                }
                cells[j] = if i == 0 {
                    b'H'
                } else if i + 1 == s.body.len() {
                    b'T'
                } else {
                    b'O'
                };
            }
        }
    };
    snakes(&mut cells, true);
    for i in frame.food.iter().filter_map(index) {
        cells[i] = b'*';
    }
    snakes(&mut cells, false);
    for i in frame.hazards.iter().filter_map(index) {
        if cells[i] == b' ' {
            cells[i] = b'.';
        }
    }
    let edge = format!("{}\n", "-".repeat(w as usize + 2));
    let mut out = edge.as_bytes().to_vec();
    for row in cells.chunks_exact(w as usize).rev() {
        out.push(b'|');
        out.extend(row);
        out.extend(b"|\n");
    }
    out.extend(edge.as_bytes());
    out
}

#[test]
fn ascii_layers_and_age() {
    let mut frame:EngineGameFrame=serde_json::from_value(serde_json::json!({
 "Turn":12,"Snakes":[{"ID":"a","Name":"a","Body":[{"X":0,"Y":0},{"X":1,"Y":0},{"X":1,"Y":0}],"Death":{"Turn":2}}],
 "Food":[{"X":2,"Y":0}],"Hazards":[{"X":1,"Y":0},{"X":2,"Y":0},{"X":3,"Y":0}]
 })).unwrap();
    assert_eq!(ascii(&frame, 4, 1), b"------\n|HT*.|\n------\n");
    frame.turn += 1;
    assert_eq!(ascii(&frame, 4, 1), b"------\n| .*.|\n------\n");
}
