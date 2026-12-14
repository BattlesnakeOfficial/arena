//! Branded share videos (DEV-2870): paints an optional intro card, a replay
//! window, a clearing-turn beat and an end card at 1080p, encodes H.264
//! in-process (OpenH264, Constrained Baseline), and muxes a faststart
//! MP4. Clear-agnostic: callers bring frames and card content (DEV-2886
//! reuses this for on-demand game clips).
//!
//! No DB, no jobs, no routes — everything here is pure paint + encode +
//! mux over a [`VideoSpec`]. The clear pipeline (crate::clear_videos)
//! resolves subjects and calls [`encode_video`]; on-demand callers build
//! their own spec the same way.
//!
//! OpenH264 encodes Constrained Baseline profile only (a strict
//! bitstream subset of Main that every H.264 decoder — including all
//! five target platforms — decodes; it's the WebRTC profile). The
//! muxer is the `mp4` crate; its writer emits `ftyp`, `mdat`, `moov`,
//! and [`faststart`] splices the `moov` in front of the `mdat` at the
//! byte level, patching every `stco`/`co64` chunk offset by the mdat's
//! position delta. Sizes never change, so nothing is re-serialized.

use std::cell::OnceCell;

use color_eyre::eyre::{Context as _, bail, eyre};

use crate::engine_models::EngineGameFrame;
use crate::og::canvas::{Canvas, palette, snake_color, with_alpha};
use crate::og::text::{Font, Line, TextStyle};

/// Video frame rate — every target platform's happy number.
pub(crate) const VIDEO_FPS: u32 = 30;
/// The MP4 movie timescale (3000 = 30 × 100, an exact multiple of the
/// frame rate so sample durations carry no rounding).
const MOVIE_TIMESCALE: u32 = 3000;
/// Target bitrate (flat-color board art compresses far below camera
/// video; the rate controller will undershoot it happily).
const VIDEO_BITRATE_BPS: u32 = 3_000_000;
/// The share URL printed on the end card.
const END_CARD_URL: &str = "arena.battlesnake.com";
/// The clear pipeline's encode CPU budget (passed as
/// [`VideoSpec::cpu_deadline_secs`]). Hard ceiling on the encode's own
/// CPU time, checked per frame group. CPU time, not wall time: the
/// render thread runs at nice 19 (see crate::clear_videos), so wall
/// time starves under load while CPU time only accumulates while
/// actually encoding — a wedged encoder trips this, a starved one
/// doesn't.
pub(crate) const MAX_RENDER_CPU_SECS: u64 = 600;

/// Which of the two branded layouts a video renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoVariant {
    /// 1080×1080 — feeds, X, Bluesky.
    Square,
    /// 1080×1920 (9:16) — TikTok, Reels, Shorts.
    Vertical,
}

impl VideoVariant {
    /// The DB column and object-path value.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Square => "square",
            Self::Vertical => "vertical",
        }
    }

    /// (width, height) in pixels.
    pub(crate) fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Square => (1080, 1080),
            Self::Vertical => (1080, 1920),
        }
    }

    /// Parse the DB column / object-path value. The clear_videos CHECK
    /// makes every other string unrepresentable; the Err arm exists for
    /// unparseable strings only.
    pub(crate) fn from_key(key: &str) -> cja::Result<Self> {
        match key {
            "square" => Ok(Self::Square),
            "vertical" => Ok(Self::Vertical),
            other => Err(eyre!("Unknown video variant {other:?}")),
        }
    }
}

const CALLOUT_SAMPLES: u32 = 45;
const FADE_SAMPLES: u32 = 45;
const FADE_STEP_SAMPLES: u32 = 8;

#[derive(Debug, Clone)]
pub(crate) enum GameClipResult {
    Cliffhanger { survivors: usize },
    Winner(String),
    Draw,
}

#[derive(Debug, Clone)]
pub(crate) struct ClipOpponent {
    pub(crate) name: String,
    pub(crate) color: tiny_skia::Color,
}

#[derive(Debug, Clone)]
pub(crate) struct ClipDeath {
    pub(crate) opponent: Option<ClipOpponent>,
    pub(crate) turn: i32,
    pub(crate) cause: String,
    /// First displayed position showing this death, or None for the opening snapshot.
    pub(crate) frame_index: Option<usize>,
}

impl ClipDeath {
    fn start(&self, repeat: u32) -> cja::Result<Option<u32>> {
        self.frame_index
            .map(|i| {
                u32::try_from(i)?
                    .checked_mul(repeat)
                    .ok_or_else(|| eyre!("death sample overflow"))
            })
            .transpose()
    }
    fn callout(&self, narrow: bool) -> (&'static str, Option<&ClipOpponent>) {
        match (narrow, self.cause.trim(), self.opponent.as_ref()) {
            (false, "snake-collision" | "snake-on-snake", Some(o)) => ("ran into", Some(o)),
            (false, "head-collision", Some(o)) => ("lost head-to-head to", Some(o)),
            (true, "head-collision", _) => ("lost a duel", None),
            _ => (self.phrase(), None),
        }
    }

    fn phrase(&self) -> &'static str {
        match self.cause.trim() {
            "out-of-health" => "starved",
            "wall-collision" => "hit a wall",
            "self-collision" | "snake-self-collision" => "hit itself",
            "snake-collision" | "snake-on-snake" => "hit a snake",
            "head-collision" => "lost head-to-head",
            "hazard" => "hit a hazard",
            "" => "OUT",
            _ => "was eliminated",
        }
    }
}

fn replay_cuts(game: &GameCardContent, repeat: u32, end: u32) -> cja::Result<Vec<u32>> {
    let mut cuts = Vec::new();
    for death in game.roster.iter().filter_map(|s| s.death.as_ref()) {
        let Some(start) = death.start(repeat)? else {
            continue;
        };
        let fade = CALLOUT_SAMPLES + FADE_SAMPLES;
        for offset in std::iter::once(0)
            .chain((CALLOUT_SAMPLES..fade).step_by(FADE_STEP_SAMPLES as usize))
            .chain([fade])
        {
            let cut = start
                .checked_add(offset)
                .ok_or_else(|| eyre!("fade sample overflow"))?;
            if cut < end {
                cuts.push(cut)
            }
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    Ok(cuts)
}

// Age is absent for both future and pre-window deaths. Only the latter
// have a permanent out marker.
type ReplayRow<'a> = (&'a RosterSnake, Option<u32>);

fn ghost_opacity(age: u32) -> f32 {
    ((CALLOUT_SAMPLES + FADE_SAMPLES).saturating_sub(age) as f32 / FADE_SAMPLES as f32).min(1.0)
}

fn paint_callouts(canvas: &mut Canvas, variant: VideoVariant, rows: &[ReplayRow<'_>]) -> bool {
    let active: Vec<_> = rows
        .iter()
        .filter_map(|(s, age)| {
            if age.is_some_and(|a| a < CALLOUT_SAMPLES) {
                Some((*s, s.death.as_ref()?))
            } else {
                None
            }
        })
        .take(4)
        .collect();
    let count = active.len();
    if count == 0 {
        return false;
    }
    let (top, height, single, lines) = match variant {
        VideoVariant::Square => (0., 100., 67., [38., 86.]),
        VideoVariant::Vertical => (1460., 140., 1545., [1520., 1580.]),
    };
    canvas.round_rect(20., top, 1040., height, 16., palette::card());
    for (i, (snake, death)) in active.into_iter().enumerate() {
        let narrow = count == 4 || (count == 3 && i < 2);
        let center = if narrow { [290., 790.][i % 2] } else { 540. };
        let y = if count == 1 {
            single
        } else {
            lines[if count > 2 { i / 2 } else { i }]
        };
        let size = if count == 1 { 54. } else { 40. };
        let (verb, opponent) = death.callout(narrow);
        let wording = if opponent.is_some_and(|o| {
            canvas
                .shape(&o.name, TextStyle::new(Font::Strong, size, o.color))
                .width
                <= 0.
        }) {
            (death.phrase(), None)
        } else {
            (verb, opponent)
        };
        paint_named_line(
            canvas,
            snake,
            wording,
            (center, y),
            if narrow { 460. } else { 960. },
            size,
            Font::Strong,
        );
    }
    true
}

fn fit_collision_line(
    canvas: &Canvas,
    victim: &RosterSnake,
    verb: &str,
    opponent: &ClipOpponent,
    budget: f32,
    mut size: f32,
) -> [crate::og::text::Line; 3] {
    let color = |c| readable_on(roster_name_color(c), palette::card());
    loop {
        let style = TextStyle::new(Font::Strong, size, color(victim.color));
        let other = style.color(color(opponent.color));
        let name = canvas.shape(&victim.name, style);
        let middle = canvas.shape(verb, style);
        let killer = canvas.shape(&opponent.name, other);
        let room = budget - 0.6 * size - middle.width;
        if name.width + killer.width <= room {
            return [name, middle, killer];
        }
        if size > 40. {
            size -= 2.;
            continue;
        }

        // Keep two visible characters before giving the rest to the opponent.
        // Shape the original prefix so internal spaces survive cleaning.
        let end = victim
            .name
            .char_indices()
            .filter(|(_, c)| canvas.shape(&c.to_string(), style).width > 0.)
            .nth(1)
            .map_or(victim.name.len(), |(i, c)| i + c.len_utf8());
        let prefix = canvas.shape(&format!("{}…", &victim.name[..end]), style);
        let ellipsis = canvas.shape("…", style).width;
        let reserve = name.width.min(prefix.width.max(ellipsis));
        let killer = canvas.ellipsize(&opponent.name, other, (room - reserve).max(ellipsis));
        let name = canvas.ellipsize(&victim.name, style, room - killer.width);
        return [name, middle, killer];
    }
}

/// Reserve the complete verb before truncating a name. Ink bounds omit spaces.
fn paint_named_line(
    canvas: &mut Canvas,
    snake: &RosterSnake,
    (verb, opponent): (&str, Option<&ClipOpponent>),
    (cx, y): (f32, f32),
    budget: f32,
    mut size: f32,
    font: Font,
) {
    if let Some(opponent) = opponent {
        debug_assert!(matches!(font, Font::Strong));
        let runs = fit_collision_line(canvas, snake, verb, opponent, budget, size);
        let gap = runs[0].style.size * 0.3;
        let mut x = cx - (runs.iter().map(|r| r.width).sum::<f32>() + 2. * gap) / 2.;
        for run in runs {
            canvas.draw(&run, x, y);
            x += run.width + gap;
        }
        return;
    }
    let floor = if matches!(font, Font::Display) {
        44.
    } else {
        40.
    };
    let mut color = roster_name_color(snake.color);
    if matches!(font, Font::Strong) {
        // The callout backing is lighter than the roster and end card.
        color = readable_on(color, palette::card());
    }
    loop {
        let style = TextStyle::new(font, size, color);
        let tail = canvas.shape(verb, style);
        let gap = size * 0.3;
        let room = budget - tail.width - gap;
        if size <= floor || canvas.shape(&snake.name, style).width <= room {
            let name = canvas.ellipsize(&snake.name, style, room);
            let x = cx - (name.width + gap + tail.width) / 2.;
            canvas.draw(&name, x, y);
            canvas.draw(&tail, x + name.width + gap, y);
            break;
        }
        size -= 2.;
    }
}
/// How many output frames each phase gets. Clear production: 1.5 s intro,
/// 200 ms per board frame (the GIF's pacing), 1.0 s cleared hold,
/// 2.5 s end card. Tests: [`FramePlan::short`] keeps pipeline tests
/// from paying for a full 300-frame 1080p encode — the machinery is
/// identical, only the counts differ.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FramePlan {
    pub(crate) intro_frames: u32,
    pub(crate) board_frame_repeat: u32,
    pub(crate) cleared_hold_frames: u32,
    pub(crate) end_frames: u32,
}

impl FramePlan {
    /// The production plan: 300 frames ≈ 10 s for a full 26-frame window.
    pub(crate) const fn full() -> Self {
        Self {
            intro_frames: 45,
            board_frame_repeat: 6,
            cleared_hold_frames: 30,
            end_frames: 75,
        }
    }

    /// Structurally complete but tiny: all four phases, a multi-frame
    /// hold, a repeat > 1.
    pub(crate) const fn short() -> Self {
        Self {
            intro_frames: 3,
            board_frame_repeat: 2,
            cleared_hold_frames: 3,
            end_frames: 5,
        }
    }

    #[cfg(test)]
    pub(crate) const fn short_game() -> Self {
        Self {
            intro_frames: 0,
            ..Self::short()
        }
    }

    /// The game-clip plan (DEV-2886): 8 frames per board
    /// turn (30 fps ÷ 8 ≈ 3.75 turns/sec ≈ the task's ~4), 1.0 s
    /// final-position hold, 2.5 s end card. A 30-turn window ≈ 11.23 s;
    /// the 150-turn clamp ≈ 43.23 s (inside Bluesky's 3 min / 100 MB).
    pub(crate) const fn game() -> Self {
        Self {
            intro_frames: 0,
            board_frame_repeat: 8,
            cleared_hold_frames: 30,
            end_frames: 75,
        }
    }

    /// Total output frames for `board_frames` distinct replay frames.
    pub(crate) fn total_frames(self, board_frames: usize) -> u32 {
        self.intro_frames
            + self.cleared_hold_frames
            + self.end_frames
            + u32::try_from(board_frames.saturating_sub(1)).unwrap_or(u32::MAX)
                * self.board_frame_repeat
    }
}

/// The card content of one video: DEV-2870's clear content or DEV-2886's
/// game-window content. The encoder, muxer, and frame loop are shared;
/// only the intro/end cards and the hold-pill differ. Owns its strings
/// so the render closure can move it into `spawn_blocking` (and the
/// dedicated render thread) without lifetime gymnastics.
#[derive(Debug, Clone)]
pub(crate) enum VideoContent {
    /// A challenge/moment clear video (DEV-2870). Unchanged fields.
    Clear(ClearCardContent),
    /// An on-demand game window clip (DEV-2886). Game facts only — never
    /// an achievement, challenge, or moment name (the DEV-2886 no-leaks
    /// contract; `GameCardContent` cannot express one).
    Game(GameCardContent),
}

/// DEV-2870's clear-video content: the snake's outfit and the lines
/// under it.
#[derive(Debug, Clone)]
pub(crate) struct ClearCardContent {
    /// Intro kicker, e.g. "CHALLENGE CLEARED" / "MOMENT CLEARED".
    pub(crate) kicker: String,
    /// Def name (intro title; "Cleared {name}" on a reward-less end card).
    pub(crate) title: String,
    /// Tier display name (intro line under the title).
    pub(crate) tier_name: String,
    /// The clearing snake's name ("Cleared by {name}" line); None drops
    /// the line.
    pub(crate) snake_name: Option<String>,
    /// End card line: Some("Unlocked: {reward}") or None for reward-less.
    pub(crate) reward_line: Option<String>,
    /// The end-card snake's colour (a strict `snake_color` result —
    /// never interpolate the raw declared string).
    pub(crate) snake_color: tiny_skia::Color,
    /// The end-card snake's outfit slugs ("default" when reward-less).
    pub(crate) head_slug: String,
    pub(crate) tail_slug: String,
}

/// One roster line on a game clip's cards (DEV-2886): the snake's
/// name in its own colour, so viewers match names to board snakes.
#[derive(Debug, Clone)]
pub(crate) struct RosterSnake {
    pub(crate) name: String,
    pub(crate) color: tiny_skia::Color,
    pub(crate) id: Option<String>,
    pub(crate) death: Option<ClipDeath>,
}

/// A game-window clip's cards (DEV-2886): game facts only, by
/// construction.
#[derive(Debug, Clone)]
pub(crate) struct GameCardContent {
    /// Replay kicker: `TURNS {from_turn}-{to_turn}`.
    pub(crate) kicker: String,
    /// Replay title: the game type's display name (`GameType::as_str()`,
    /// e.g. "Standard", "Royale", "Snail Mode").
    pub(crate) title: String,
    /// Optional end-card message at the last displayed turn.
    pub(crate) result: Option<(i32, GameClipResult)>,
    /// The replay roster tracks deaths by game snake ID.
    pub(crate) roster: Vec<RosterSnake>,
    /// End card URL: `arena.battlesnake.com/games/{game_id}` — the
    /// public game page (`/games/{id}`), so a viewer can watch the
    /// whole game.
    pub(crate) url: String,
}

/// Everything [`encode_video`] needs. Borrows only the frame slice — the
/// caller owns the frames and the content and constructs this inside the
/// (possibly `spawn_blocking`-moved) render closure.
pub(crate) struct VideoSpec<'a> {
    pub(crate) variant: VideoVariant,
    pub(crate) content: VideoContent,
    pub(crate) frame_plan: FramePlan,
    /// Board cell dimensions (from `routes::og::board_sides`).
    pub(crate) board_width: i32,
    pub(crate) board_height: i32,
    /// The replay window's frames, ascending turn (from
    /// `clips::load_clip_frames`).
    pub(crate) frames: &'a [EngineGameFrame],
    /// Index into `frames` of the clearing turn (the hold frame +
    /// overlay); clamped to the last frame if stale.
    pub(crate) clear_index: usize,
    /// The encode's CPU-time budget (checked per frame group against
    /// `CLOCK_THREAD_CPUTIME_ID`). `Some(MAX_RENDER_CPU_SECS)` from the
    /// clear pipeline; `None` (no deadline) or `Some(0)` (immediate
    /// bail) for tests.
    pub(crate) cpu_deadline_secs: Option<u64>,
    /// DEV-3052: the game clip window's first rendered turn. Snakes
    /// with `Death.Turn` at or before it are not painted on the board
    /// (see [`clip_board_frame`]). `None` for clear videos (paint every
    /// frame snake, byte-stable DEV-2870 output).
    pub(crate) game_clip_first_turn: Option<i32>,
}

/// This thread's accumulated CPU time in seconds
/// (`CLOCK_THREAD_CPUTIME_ID` on Linux). Non-Linux builds return 0,
/// making the CPU deadline inert there (prod, CI and the dev VM are all
/// Linux; macOS nice is process-wide so the render thread never runs
/// there anyway).
pub(crate) fn thread_cpu_secs() -> i64 {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `clock_gettime` with a supported clock id only writes
        // into the provided `timespec`; the return code is checked.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        if rc == 0 { ts.tv_sec } else { 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// One parsed MP4 box: its four-CC type and byte range in the buffer
/// (the 8-byte header included).
struct BoxSpan {
    kind: [u8; 4],
    start: usize,
    len: usize,
}

/// Walk the top-level boxes of `buf` (`[u32 BE size][u32 BE type]`,
/// then payload). Bails — never truncates — on a box with size 0
/// (extends-to-EOF) or 1 (64-bit largesize): the mp4 writer never
/// emits either at our sizes, and silently mishandling one would
/// corrupt the file.
fn walk_boxes(buf: &[u8]) -> cja::Result<Vec<BoxSpan>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        if buf.len() - pos < 8 {
            bail!("Truncated MP4 box header at byte {pos}");
        }
        let size =
            u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let kind: [u8; 4] = buf[pos + 4..pos + 8].try_into().expect("8 bytes checked");
        if size == 0 {
            bail!("MP4 box {:?} uses the extends-to-EOF size form", kind);
        }
        if size == 1 {
            bail!("MP4 box {:?} uses the 64-bit largesize form", kind);
        }
        if size < 8 || pos.checked_add(size).is_none_or(|end| end > buf.len()) {
            bail!("MP4 box {:?} overruns its buffer", kind);
        }
        out.push(BoxSpan {
            kind,
            start: pos,
            len: size,
        });
        pos += size;
    }
    Ok(out)
}

/// Splice a muxed MP4 into faststart order: `ftyp` first, then the
/// patched `moov`, then every other top-level box in its original order,
/// verbatim. The `stco`/`co64` chunk offsets inside `moov` shift by the
/// `mdat`'s new byte position minus its old one (the generic form is
/// correct even if other boxes precede or follow the `mdat`). No box
/// size changes, nothing is re-serialized.
fn faststart(file: Vec<u8>) -> cja::Result<Vec<u8>> {
    let boxes = walk_boxes(&file)?;
    let ftyp = boxes
        .first()
        .filter(|b| b.kind == *b"ftyp")
        .ok_or_else(|| eyre!("MP4 output does not start with an ftyp box"))?;
    let Some(moov) = boxes.iter().find(|b| b.kind == *b"moov") else {
        bail!("MP4 output has no moov box");
    };
    let mdat_count = boxes.iter().filter(|b| b.kind == *b"mdat").count();
    if mdat_count != 1 {
        bail!("MP4 output has {mdat_count} mdat boxes, expected exactly one");
    }
    let mdat = boxes
        .iter()
        .find(|b| b.kind == *b"mdat")
        .expect("count checked above");

    // Output layout: ftyp, patched moov, every other box in file order.
    let others: Vec<&BoxSpan> = boxes
        .iter()
        .filter(|b| b.start != ftyp.start && b.start != moov.start)
        .collect();
    let mut new_mdat_start = ftyp.len + moov.len;
    for b in &others {
        if b.start == mdat.start {
            break;
        }
        new_mdat_start += b.len;
    }
    let delta = i64::try_from(new_mdat_start).unwrap_or(i64::MAX)
        - i64::try_from(mdat.start).unwrap_or(i64::MAX);

    let mut moov_bytes = file[moov.start..moov.start + moov.len].to_vec();
    patch_box_offsets(&mut moov_bytes, delta)?;

    let mut out = Vec::with_capacity(file.len());
    out.extend_from_slice(&file[ftyp.start..ftyp.start + ftyp.len]);
    out.extend_from_slice(&moov_bytes);
    for b in others {
        out.extend_from_slice(&file[b.start..b.start + b.len]);
    }
    Ok(out)
}

/// Box types the offset patcher recurses into (the `moov` tree the mp4
/// writer emits; unknown boxes are copied through untouched).
const OFFSET_CONTAINER_KINDS: [&[u8; 4]; 7] = [
    b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts", b"mvex",
];

/// Add `delta` to every chunk offset in one whole box (header
/// included), recursing only through container types. In place; no box
/// size changes.
fn patch_box_offsets(box_bytes: &mut [u8], delta: i64) -> cja::Result<()> {
    let kind: [u8; 4] = box_bytes[4..8].try_into().expect("walk guarantees 8 bytes");
    if kind == *b"stco" {
        patch_fixed_entries(box_bytes, delta, 4)?;
    } else if kind == *b"co64" {
        patch_fixed_entries(box_bytes, delta, 8)?;
    } else if OFFSET_CONTAINER_KINDS.contains(&&kind) {
        for child in walk_boxes(&box_bytes[8..])? {
            let start = child.start + 8;
            patch_box_offsets(&mut box_bytes[start..start + child.len], delta)?;
        }
    }
    Ok(())
}

/// Patch one `stco` (4-byte) or `co64` (8-byte) box's entries in place:
/// `[header 8][version+flags 4][entry_count 4][entries BE...]`.
/// Checked adds; bails rather than wrap on overflow.
fn patch_fixed_entries(box_bytes: &mut [u8], delta: i64, width: usize) -> cja::Result<()> {
    if box_bytes.len() < 16 {
        bail!("MP4 chunk-offset box is too short");
    }
    let count = u32::from_be_bytes(box_bytes[12..16].try_into().expect("4 bytes")) as usize;
    let end = 16
        + count
            .checked_mul(width)
            .ok_or_else(|| eyre!("MP4 chunk-offset entry count overflows"))?;
    if end > box_bytes.len() {
        bail!("MP4 chunk-offset entries overrun their box");
    }
    for i in 0..count {
        let at = 16 + i * width;
        let old = if width == 4 {
            i64::from(u32::from_be_bytes(
                box_bytes[at..at + 4].try_into().expect("4 bytes"),
            ))
        } else {
            i64::try_from(u64::from_be_bytes(
                box_bytes[at..at + 8].try_into().expect("8 bytes"),
            ))
            .unwrap_or(i64::MAX)
        };
        let max = if width == 4 {
            i64::from(u32::MAX)
        } else {
            i64::MAX
        };
        let new = old
            .checked_add(delta)
            .filter(|n| (0..=max).contains(n))
            .ok_or_else(|| eyre!("MP4 chunk offset overflows after the faststart delta"))?;
        let bytes = if width == 4 {
            u32::try_from(new)
                .expect("bounded above")
                .to_be_bytes()
                .to_vec()
        } else {
            u64::try_from(new)
                .expect("bounded above")
                .to_be_bytes()
                .to_vec()
        };
        box_bytes[at..at + width].copy_from_slice(&bytes);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Composition
// ---------------------------------------------------------------------------

/// The vertical replay's stacked framing (DEV-2870 review round 1):
/// the 9:16 task contract is "title above, board centered, URL
/// below", and the replay is 60% of the video — a board alone would
/// float in ~44% blank canvas. Square uses no vertical stack.
#[derive(Debug, Clone, Copy)]
struct ReplayStack {
    kicker_y: f32,
    title_y: f32,
    tier_y: f32,
    url_y: f32,
    wordmark_h: f32,
    wordmark_cy: f32,
}

/// One variant's fixed composition geometry. The board is 1000 px in
/// both variants (square: centered at the top; vertical: stacked below
/// the title block); the numbers are starting points, eyeballed against
/// the sample renders.
struct Layout {
    intro_kicker_y: f32,
    intro_title_y: f32,
    intro_tier_y: f32,
    intro_snake_y: f32,
    intro_wordmark_h: f32,
    intro_wordmark_cy: f32,
    board_x: f32,
    board_y: f32,
    board_side: f32,
    /// DEV-3052 game-clip replay board (square shrinks to fit the
    /// roster footer; vertical matches the shared board).
    game_board_x: f32,
    game_board_y: f32,
    game_board_side: f32,
    /// DEV-3052: first baseline of the replay roster lines (square:
    /// footer band under the board; vertical: header band above the
    /// board).
    game_roster_y: f32,
    /// The replay's stacked pieces — None for the square variant
    /// and Some for the vertical variant’s title-above /
    /// URL-below framing.
    replay_stack: Option<ReplayStack>,
    end_board_x: f32,
    end_board_y: f32,
    end_board_side: f32,
    end_reward_y: f32,
    end_url_y: f32,
    end_wordmark_h: f32,
    end_wordmark_cy: f32,
}

impl VideoVariant {
    fn layout(self) -> Layout {
        match self {
            Self::Square => Layout {
                intro_kicker_y: 330.0,
                intro_title_y: 480.0,
                intro_tier_y: 560.0,
                intro_snake_y: 630.0,
                intro_wordmark_h: 84.0,
                intro_wordmark_cy: 890.0,
                board_x: 40.0,
                board_y: 40.0,
                board_side: 1000.0,
                // Without timed deaths the game board is 820 px. With
                // callouts it is 760 px at y=100. Both layouts end at
                // y=860. The default layout
                // centers it higher, leaving a footer band for the
                // persistent roster (DEV-3052): baselines 900/944/
                // 988/1032 at 44 px line height, cap tops ≈ 872 (clear
                // of the panel bottom 860), descenders ≈ 1042.
                game_board_x: 130.0,
                game_board_y: 40.0,
                game_board_side: 820.0,
                game_roster_y: 900.0,
                replay_stack: None,
                end_board_x: 340.0,
                end_board_y: 100.0,
                end_board_side: 400.0,
                end_reward_y: 660.0,
                end_url_y: 750.0,
                end_wordmark_h: 70.0,
                end_wordmark_cy: 920.0,
            },
            Self::Vertical => Layout {
                intro_kicker_y: 660.0,
                intro_title_y: 810.0,
                intro_tier_y: 900.0,
                intro_snake_y: 980.0,
                intro_wordmark_h: 96.0,
                intro_wordmark_cy: 1210.0,
                board_x: 40.0,
                board_y: 460.0,
                board_side: 1000.0,
                // The game replay matches the shared board; the roster
                // takes the header band above it (DEV-3052): baselines
                // 310/354/398/442, cap tops ≈ 282 (below the replay
                // stack title's ~239 descenders), board panel at 460.
                game_board_x: 40.0,
                game_board_y: 460.0,
                game_board_side: 1000.0,
                game_roster_y: 310.0,
                // The stacked replay pieces (title above, URL below) —
                // the bands sit outside the board panel's glow
                // (radius 620 around the board centre, y 340..1580).
                replay_stack: Some(ReplayStack {
                    kicker_y: 110.0,
                    title_y: 225.0,
                    tier_y: 315.0,
                    url_y: 1640.0,
                    wordmark_h: 72.0,
                    wordmark_cy: 1790.0,
                }),
                end_board_x: 140.0,
                end_board_y: 340.0,
                end_board_side: 800.0,
                end_reward_y: 1360.0,
                end_url_y: 1450.0,
                end_wordmark_h: 80.0,
                end_wordmark_cy: 1730.0,
            },
        }
    }
}

/// One distinct visual frame the encode loop paints.
enum Scene<'a> {
    Intro,
    Board {
        frame: &'a EngineGameFrame,
        sample: u32,
        board_frame_repeat: u32,
        /// The hold frame: the board frame carries the CLEARED pill
        /// (clear videos only — a game clip's hold frame is the bare
        /// final board position).
        cleared: bool,
    },
    EndCard,
}

/// Draw `line` horizontally centred on a `width`-wide canvas with its
/// baseline at `baseline`.
fn draw_centered(canvas: &mut Canvas, line: &crate::og::text::Line, width: f32, baseline: f32) {
    let x = ((width - line.width) / 2.0).max(0.0);
    canvas.draw(line, x, baseline);
}

/// DEV-3052: line height of the replay's roster lines.
const GAME_ROSTER_LINE_HEIGHT: f32 = 44.0;

/// The board frame as a game clip paints it (DEV-3052): snakes
/// eliminated at or before the window's first rendered turn are
/// dropped entirely — a late-window clip otherwise paints their frozen
/// bodies as clutter for its whole duration. Snakes eliminated during
/// the window keep the normal faded treatment. `None` returns the
/// frame verbatim (clear videos).
fn clip_board_frame<'a>(
    frame: &'a EngineGameFrame,
    first_turn: Option<i32>,
) -> std::borrow::Cow<'a, EngineGameFrame> {
    let Some(first) = first_turn else {
        return std::borrow::Cow::Borrowed(frame);
    };
    let pre_window =
        |s: &crate::engine_models::EngineSnake| s.death.as_ref().is_some_and(|d| d.turn <= first);
    let future = |s: &crate::engine_models::EngineSnake| {
        s.death.as_ref().is_some_and(|d| d.turn > frame.turn)
    };
    if !frame.snakes.iter().any(|s| pre_window(s) || future(s)) {
        return std::borrow::Cow::Borrowed(frame);
    }
    let mut filtered = frame.clone();
    filtered.snakes.retain(|s| !pre_window(s));
    for snake in &mut filtered.snakes {
        if future(snake) {
            snake.death = None;
        }
    }
    std::borrow::Cow::Owned(filtered)
}

// ---------------------------------------------------------------------------
// DEV-3066: distinguishable snake colours
// ---------------------------------------------------------------------------

/// Two snakes closer than this (CIE76 ΔE) read as the same colour on
/// the board and the cards. Calibration: the observed failure pair
/// (#1f6feb / #0066cc) is ΔE 13.1; the closest acceptable pair in the
/// reference game 2f764ee7 (#a1e5ff / #d0c4b1) is ΔE 35.2. 20 splits
/// them with ≥1.5× margin on both sides.
const NEAR_DUPLICATE_DELTA_E: f32 = 20.0;

/// Lab lightness floor for a dark snake's roster name (DEV-3066):
/// the lift maps `L → DARK_NAME_L_FLOOR + DARK_NAME_L_SCALE · L`.
/// Dark colours (`is_dark`) have L ≤ ~36, so the result lands in
/// [60, ~78] — readable on the near-black card (the floor alone, a
/// gray at L 60, is ~5.9:1; the measured worst case #000000 → #919191
/// is 5.90:1).
const DARK_NAME_L_FLOOR: f32 = 60.0;

/// The lightness scale of the dark-name lift (see
/// [`DARK_NAME_L_FLOOR`]): 0.5, so two dark snakes keep HALF their
/// lightness gap as names — the order survives, the gap compresses.
const DARK_NAME_L_SCALE: f32 = 0.5;

/// Chroma multiplier of the dark-name lift (DEV-3066): raising L this
/// far would wash a flat pass-through of (a, b) toward gray; 1.3
/// keeps the name recognisably the player's hue.
const DARK_NAME_CHROMA_BOOST: f32 = 1.3;

/// The minimum WCAG contrast a roster NAME must reach against the
/// card (`palette::paper()`): WCAG AA for NORMAL text — the names
/// are 40–44 px on a 1080p frame, about 14 pt on a phone, so the
/// 3:1 large-text allowance does not apply (DEV-3066 r3).
const NAME_MIN_CONTRAST: f32 = 4.5;

/// Replacements for near-duplicate snake colours (DEV-3066): fixed,
/// high-saturation, never dark, ≥4.5:1 against the card, pairwise
/// ≥ `FALLBACK_MIN_SPACING` (30) CIE76 ΔE apart — deliberately ABOVE
/// the 20 trigger, so two fallback picks can never be near-duplicates
/// of each other — and never near the board's food colour
/// `palette::food()` (measured min ΔE 48.8), so a replaced snake
/// never reads as a food cell. `FALLBACK_MIN_SPACING` (a test-local
/// const) pins both properties; do not "harmonize" the two numbers.
/// Order is the deterministic tie-break priority.
const FALLBACK_PALETTE_HEX: [&str; 8] = [
    "#FFD43B", "#FD7E14", "#63E6BE", "#E599F7", "#9775FA", "#4DABF7", "#15AABF", "#37B24D",
];

/// sRGB (tiny_skia's gamma-encoded f32 components) → CIE Lab, D65.
/// The standard conversion: linearise, the sRGB D65 matrix, then
/// f(t) = t^(1/3) above (6/29)³ else the linear tail.
fn srgb_to_lab(color: tiny_skia::Color) -> (f32, f32, f32) {
    let linear = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let r = linear(color.red());
    let g = linear(color.green());
    let b = linear(color.blue());
    let x = 0.4124564 * r + 0.3575761 * g + 0.1804375 * b;
    let y = 0.2126729 * r + 0.7151522 * g + 0.072175 * b;
    let z = 0.0193339 * r + 0.119192 * g + 0.9503041 * b;
    let xn = 0.95047;
    let yn = 1.0;
    let zn = 1.08883;
    // (6/29)³ and 3·(6/29)² — the CIE Lab knee. The f32 suffix pins
    // the powi receivers (a bare 6.0/29.0 is an ambiguous float).
    let eps = (6.0f32 / 29.0).powi(3);
    let kappa = 3.0 * (6.0f32 / 29.0).powi(2);
    let f = |t: f32| {
        if t > eps {
            t.powf(1.0 / 3.0)
        } else {
            t / kappa + 4.0 / 29.0
        }
    };
    let fx = f(x / xn);
    let fy = f(y / yn);
    let fz = f(z / zn);
    (116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz))
}

/// WCAG relative luminance (DEV-3066 r3): the same sRGB
/// linearisation [`srgb_to_lab`] uses, over the gamma-encoded f32
/// components.
fn wcag_luminance(color: tiny_skia::Color) -> f32 {
    let linear = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.red()) + 0.7152 * linear(color.green()) + 0.0722 * linear(color.blue())
}

/// WCAG contrast ratio: (max + 0.05) / (min + 0.05).
fn wcag_contrast(a: tiny_skia::Color, b: tiny_skia::Color) -> f32 {
    let (la, lb) = (wcag_luminance(a), wcag_luminance(b));
    let (max, min) = (la.max(lb), la.min(lb));
    (max + 0.05) / (min + 0.05)
}

/// CIE Lab (D65) → sRGB, the exact inverse of [`srgb_to_lab`]: the
/// inverse f, the inverse D65 matrix, then the sRGB encode. Returns
/// UNCLAMPED gamma-encoded channels — out-of-gamut Lab maps outside
/// [0, 1]; callers handle the gamut (see [`lab_to_color_fitted`]).
fn lab_to_srgb(l: f32, a: f32, b: f32) -> [f32; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    // The inverse CIE Lab knee — the exact algebraic inverse of
    // `srgb_to_lab`'s `f`: t³ above 6/29, else the linear tail.
    let finv = |t: f32| {
        if t > 6.0 / 29.0 {
            t.powi(3)
        } else {
            3.0 * (6.0f32 / 29.0).powi(2) * (t - 4.0 / 29.0)
        }
    };
    let x = 0.95047 * finv(fx);
    let y = finv(fy);
    let z = 1.08883 * finv(fz);
    let r = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
    let g = -0.969266 * x + 1.8760108 * y + 0.041556 * z;
    let b = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;
    let encode = |c: f32| {
        if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    };
    [encode(r), encode(g), encode(b)]
}

/// CIE76 colour difference: Euclidean distance in Lab.
fn delta_e(a: tiny_skia::Color, b: tiny_skia::Color) -> f32 {
    let (l1, a1, b1) = srgb_to_lab(a);
    let (l2, a2, b2) = srgb_to_lab(b);
    ((l2 - l1).powi(2) + (a2 - a1).powi(2) + (b2 - b1).powi(2)).sqrt()
}

/// Resolve one clip's snake colours (DEV-3066), in roster order: the
/// first snake always keeps its colour; a later snake within
/// [`NEAR_DUPLICATE_DELTA_E`] of any earlier RESOLVED colour is
/// replaced by the fallback entry with the largest minimum ΔE to all
/// OTHER snakes (earlier resolved + later original colours; ties break
/// to the earliest palette entry). Deterministic and pure — resolved
/// once per clip by `game_clips::resolve_full_roster` and applied
/// everywhere (board body/head/tail, death fade, replay
/// roster), keyed by frame snake id. Game clips only; clear videos
/// never call this.
pub(crate) fn video_snake_colors(colors: &[tiny_skia::Color]) -> Vec<tiny_skia::Color> {
    let mut resolved: Vec<tiny_skia::Color> = Vec::with_capacity(colors.len());
    for (i, &color) in colors.iter().enumerate() {
        // The first snake always keeps its colour.
        if i == 0 {
            resolved.push(color);
            continue;
        }
        // Near-duplicate: within the threshold of any earlier
        // RESOLVED colour (a fallback already handed out counts — an
        // exact repeat of it has ΔE 0).
        let near_duplicate = resolved[..i]
            .iter()
            .any(|&earlier| delta_e(earlier, color) < NEAR_DUPLICATE_DELTA_E);
        if !near_duplicate {
            resolved.push(color);
            continue;
        }
        // The replacement: the fallback entry with the largest minimum
        // ΔE to all OTHER snakes — earlier resolved + later ORIGINAL
        // colours. `>`-strict so ties break to the earliest entry, and
        // a fallback already handed out (min distance 0) never wins.
        let mut best = None;
        let mut best_min = f32::NEG_INFINITY;
        for hex in FALLBACK_PALETTE_HEX {
            let candidate = snake_color(hex);
            let mut min = f32::INFINITY;
            for &other in resolved[..i].iter().chain(colors[i + 1..].iter()) {
                min = min.min(delta_e(candidate, other));
            }
            if best.is_none() || min > best_min {
                best = Some(candidate);
                best_min = min;
            }
        }
        // The palette is non-empty, so this always pushes the chosen
        // fallback; the non-panicking form keeps an (unreachable)
        // empty palette from killing a render — the original colour
        // survives instead.
        resolved.push(best.unwrap_or(color));
    }
    resolved
}

/// CIE Lab (D65) → the nearest in-gamut sRGB colour: the chroma
/// (a, b) is scaled by the largest s in [0, 1] keeping (l, s·a,
/// s·b) inside sRGB — s = 1 exactly when the chroma already fits,
/// else a 20-iteration bisection (s = 0, a gray at l, always fits) —
/// then clamped to [0, 1] and rounded to u8. Both `roster_name_color`
/// lifts convert through this one helper; the dark branch's output
/// is unchanged by the r3 factoring that introduced it.
fn lab_to_color_fitted(l: f32, a: f32, b: f32) -> tiny_skia::Color {
    let in_gamut = |a: f32, b: f32| {
        lab_to_srgb(l, a, b)
            .iter()
            .all(|&c| (0.0..=1.0).contains(&c))
    };
    let (ga, gb) = if in_gamut(a, b) {
        (a, b)
    } else {
        // Binary-search the largest chroma scale in [0, 1] that keeps
        // (l, s·a, s·b) in gamut: s = 0 (a gray at l) is always in
        // gamut, s = 1 (the target) is not.
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        for _ in 0..20 {
            let mid = (lo + hi) / 2.0;
            if in_gamut(mid * a, mid * b) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (lo * a, lo * b)
    };
    let to_u8 = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    let [r, g, b] = lab_to_srgb(l, ga, gb);
    crate::og::canvas::rgb(to_u8(r), to_u8(g), to_u8(b))
}

/// The colour a roster line draws a snake's NAME in (DEV-3066):
///
/// (a) A DARK colour ([`crate::og::board::is_dark`], a luma of
///     gamma-encoded channels < 0.2) gets the Lab lift: `L →
///     DARK_NAME_L_FLOOR + DARK_NAME_L_SCALE · L` with the chroma
///     scaled by [`DARK_NAME_CHROMA_BOOST`], converted back
///     with [`lab_to_color_fitted`]. Hue-preserving: dark red lifts
///     to a light red (#4a0000 → #f28076), dark blue to a light blue
///     (#00004a → #a282fa), and the worst case #000000 → #919191 is
///     5.90:1 against paper. It replaces a 65% blend toward ink,
///     which converged every dark hue on the same beige-gray.
///
/// (b) A colour already at [`NAME_MIN_CONTRAST`] against the card
///     passes through untouched.
///
/// (c) A saturated mid/dark colour — NON-dark by the gamma-luma
///     `is_dark` test but still unreadable on the near-black card —
///     gets a MINIMAL lightness lift: the smallest L2 in [L, 100]
///     whose `lab_to_color_fitted` colour reaches AA (bisection, 20
///     iterations; L2 = 100 is white at ~18:1, and `hi` always
///     satisfies the bound, so the returned colour is at or above AA
///     even after the u8 rounding). (a, b) are kept, so the hue never
///     moves. It replaces the r2 pass-through, which left these
///     names unreadable.
///
/// Why (b)/(c) exist: `is_dark` is a darkness test, not a
/// card-contrast test — saturated mid/dark greens, blues, reds and
/// browns pass it while sitting far below AA on paper #171117
/// (#005000 is 1.90:1, #006400 2.50, #8b4513 2.62, #b22222 2.79,
/// #9932cc 3.26, #0066cc 3.34, #696969 3.39, #1f6feb 4.01); on a
/// 17-step RGB grid, 32.7% of non-dark colours fall below 4.5:1 and
/// 14.1% below 3.0:1.
///
/// Why a minimal lift rather than reusing the dark branch's Lab lift
/// for (c): it keeps the name NEXT TO the board colour (mean ΔE
/// shift 11 vs 52 over the sub-AA grid colours), and it keeps more
/// board-distinct pairs' names apart — names below ΔE 20 for 1.29%
/// of board-distinct random pairs vs 3.84% with the Lab lift (0.58%
/// with pure pass-through, but then 1190/4096 grid colours fail AA).
///
/// Accepted residual: sub-AA colours of the same hue converge toward
/// the 4.5:1 contour — a lightness-only compression, like the dark
/// branch's. Two board-distinct dark snakes that differ only in
/// lightness (#000000 vs #444444) keep only half that gap as names
/// (about ΔE 14); separating them further would mean replacing a
/// player's chosen colour, which is not worth it.
///
/// DEV-3053's callout and winner text should draw names through this
/// too.
pub(crate) fn roster_name_color(color: tiny_skia::Color) -> tiny_skia::Color {
    if crate::og::board::is_dark(color) {
        // (a) the dark Lab lift, unchanged since r2.
        let (l, a, b) = srgb_to_lab(color);
        let l2 = DARK_NAME_L_FLOOR + DARK_NAME_L_SCALE * l;
        return lab_to_color_fitted(l2, DARK_NAME_CHROMA_BOOST * a, DARK_NAME_CHROMA_BOOST * b);
    }
    readable_on(color, palette::paper())
}

fn readable_on(color: tiny_skia::Color, background: tiny_skia::Color) -> tiny_skia::Color {
    // (b) already readable on the background.
    if wcag_contrast(color, background) >= NAME_MIN_CONTRAST {
        return color;
    }
    // (c) minimal lift: raise lightness only, and only as far as
    // needed. Lab L* depends on Y alone, so the contrast rises
    // monotonically in L2 up to rounding; `hi` always satisfies the
    // bound (L2 = 100 is white) and `lo` — starting at the original
    // L, which measured below it — never does. Returning at `hi`
    // guarantees AA after the u8 rounding.
    let (l, a, b) = srgb_to_lab(color);
    let fits =
        |l2: f32| wcag_contrast(lab_to_color_fitted(l2, a, b), background) >= NAME_MIN_CONTRAST;
    let (mut lo, mut hi) = (l, 100.0f32);
    for _ in 0..20 {
        let mid = (lo + hi) / 2.0;
        if fits(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    lab_to_color_fitted(hi, a, b)
}

fn visible_death(snake: &RosterSnake, age: Option<u32>) -> Option<&ClipDeath> {
    snake
        .death
        .as_ref()
        .filter(|d| d.frame_index.is_none() || age.is_some())
}

/// Measured once on the first board scene. Keep the shaped names in roster
/// order, including future eliminations so the columns never move.
struct HealthColumns {
    names: Vec<Option<Line>>,
    name_right: f32,
    digits_right: f32,
}

const HEALTH_TRACK_WIDTH: f32 = 160.;

impl HealthColumns {
    fn measure(canvas: &Canvas, roster: &[RosterSnake], width: f32) -> Self {
        const EXTRA: f32 = 20. + HEALTH_TRACK_WIDTH + 12. + 84.;
        let names: Vec<_> = roster
            .iter()
            .map(|snake| {
                if snake.id.as_deref().is_none_or(str::is_empty)
                    || visible_death(snake, None).is_some()
                {
                    return None;
                }
                Some(canvas.ellipsize(
                    &snake.name,
                    TextStyle::new(Font::Strong, 40., roster_name_color(snake.color)),
                    width - 160. - EXTRA,
                ))
            })
            .collect();
        let widest = names
            .iter()
            .flatten()
            .map(|name| name.width)
            .fold(0., f32::max);
        let left = (width - EXTRA - widest) / 2.;
        Self {
            names,
            name_right: left + widest,
            digits_right: width - left,
        }
    }
}

fn draw_live_roster_line(
    canvas: &mut Canvas,
    columns: &HealthColumns,
    name: &Line,
    health: i32,
    baseline: f32,
) {
    canvas.draw(name, columns.name_right - name.width, baseline);

    let health = health.clamp(0, 100);
    let (font, fill) = if health <= 15 {
        (Font::Display, crate::og::canvas::rgb(255, 69, 69))
    } else {
        (Font::Mono, name.style.color)
    };
    let track_x = columns.name_right + 20.;
    canvas.rect(
        track_x,
        baseline - 20.,
        HEALTH_TRACK_WIDTH,
        12.,
        with_alpha(palette::ink(), 0.20),
    );
    if health > 0 {
        canvas.rect(
            track_x,
            baseline - 20.,
            HEALTH_TRACK_WIDTH * health as f32 / 100.,
            12.,
            fill,
        );
    }
    let digits = canvas.shape(
        &health.to_string(),
        TextStyle::new(font, 38., palette::ink()),
    );
    canvas.draw(&digits, columns.digits_right - digits.width, baseline);
}

/// Dim eliminated names but keep the cause and turn readable.
fn draw_game_roster_line(
    canvas: &mut Canvas,
    snake: &RosterSnake,
    width: f32,
    baseline: f32,
    margin: f32,
    size: f32,
    age: Option<u32>,
) {
    let visible = visible_death(snake, age);
    // DEV-3066: a name below card-readable contrast (dark, or a
    // saturated mid/dark colour) is lifted by `roster_name_color`;
    // the out-dim still applies on top of the lift.
    let name_color = roster_name_color(snake.color);
    let color = if visible.is_some() {
        with_alpha(name_color, 0.45)
    } else {
        name_color
    };
    let name_style = TextStyle::new(Font::Strong, size, color);
    let Some(death) = visible else {
        let name = canvas.ellipsize(&snake.name, name_style, margin);
        draw_centered(canvas, &name, width, baseline);
        return;
    };
    let suffix_style = TextStyle::new(Font::Strong, size, name_color);
    let gap = 0.3 * size;
    let mut suffix = canvas.shape(
        &format!("· {} · T{}", death.phrase(), death.turn),
        suffix_style,
    );
    if margin - gap - suffix.width < 160. {
        suffix = canvas.shape(&format!("· out turn {}", death.turn), suffix_style);
    }
    let budget = (margin - gap - suffix.width).max(0.);
    let name = canvas.ellipsize(&snake.name, name_style, budget);
    let total = name.width + gap + suffix.width;
    let x = ((width - total) / 2.0).max(0.0);
    canvas.draw(&name, x, baseline);
    canvas.draw(&suffix, x + name.width + gap, baseline);
}

/// DEV-3052: the persistent replay roster — every snake's name (with
/// out markers) beside the board throughout replay. Square uses a footer and vertical a header.
fn paint_game_replay_roster(
    canvas: &mut Canvas,
    variant: VideoVariant,
    rows: &[ReplayRow<'_>],
    frame: &EngineGameFrame,
    columns: &HealthColumns,
) {
    let layout = variant.layout();
    let width = variant.dimensions().0 as f32;
    let margin = width - 160.0;
    let mut baseline = layout.game_roster_y;
    for (&(snake, age), name) in rows.iter().zip(&columns.names) {
        let health = snake
            .id
            .as_deref()
            .filter(|id| !id.is_empty() && visible_death(snake, age).is_none())
            .and_then(|id| {
                frame
                    .snakes
                    .iter()
                    .find(|s| s.id == id && s.death.is_none())
            })
            .map(|s| s.health);
        if let (Some(name), Some(health)) = (name, health) {
            draw_live_roster_line(canvas, columns, name, health, baseline);
        } else {
            draw_game_roster_line(canvas, snake, width, baseline, margin, 40.0, age);
        }
        baseline += GAME_ROSTER_LINE_HEIGHT;
    }
}

/// The dark wordmark, horizontally centred (ink height `ink_height`).
fn draw_wordmark_centered(
    canvas: &mut Canvas,
    width: f32,
    center_y: f32,
    ink_height: f32,
) -> cja::Result<()> {
    let wordmark = crate::brand::Wordmark::get_dark()?;
    let w = wordmark.ink_width(ink_height);
    let x = ((width - w) / 2.0).max(0.0);
    wordmark.draw_on_canvas(
        canvas,
        x,
        center_y,
        ink_height,
        wordmark.official_ink,
        wordmark.official_pink,
    );
    Ok(())
}

/// DEV-2870's clear intro card, verbatim (moved into the Clear arm of
/// the enum wrap: same fonts, sizes, colours, and positions, so clear
/// output bytes do not move).
fn paint_clear_intro(
    canvas: &mut Canvas,
    variant: VideoVariant,
    content: &ClearCardContent,
) -> cja::Result<()> {
    let layout = variant.layout();
    let width = variant.dimensions().0 as f32;
    let margin = width - 160.0;

    let kicker = TextStyle::new(Font::Mono, 34.0, palette::pink()).tracking(0.06);
    let line = canvas.ellipsize(&content.kicker.to_uppercase(), kicker, margin);
    draw_centered(canvas, &line, width, layout.intro_kicker_y);

    let title = TextStyle::new(Font::Display, 88.0, palette::ink()).tracking(-0.02);
    let line = canvas.fit_line(&content.title, title, margin, 40.0);
    draw_centered(canvas, &line, width, layout.intro_title_y);

    let tier = TextStyle::new(Font::Mono, 38.0, palette::muted());
    let line = canvas.ellipsize(&content.tier_name, tier, margin);
    draw_centered(canvas, &line, width, layout.intro_tier_y);

    if let Some(name) = &content.snake_name {
        let style = TextStyle::new(Font::Body, 44.0, palette::muted());
        let line = canvas.ellipsize(&format!("Cleared by {name}"), style, margin);
        draw_centered(canvas, &line, width, layout.intro_snake_y);
    }

    draw_wordmark_centered(
        canvas,
        width,
        layout.intro_wordmark_cy,
        layout.intro_wordmark_h,
    )
}

/// The "CLEARED" beat: a pink pill centred on the board's top edge.
fn paint_cleared_pill(canvas: &mut Canvas, variant: VideoVariant) {
    let layout = variant.layout();
    let pill_w = 292.0;
    let pill_h = 80.0;
    let x = layout.board_x + (layout.board_side - pill_w) / 2.0;
    canvas.round_rect(
        x,
        layout.board_y,
        pill_w,
        pill_h,
        pill_h / 2.0,
        palette::pink(),
    );
    let cap = canvas.cap_height(Font::Display, 44.0);
    let style = TextStyle::new(Font::Display, 44.0, palette::ink());
    let line = canvas.shape("CLEARED", style);
    let text_x = x + (pill_w - line.width) / 2.0;
    canvas.draw(&line, text_x, layout.board_y + pill_h / 2.0 + cap / 2.0);
}

fn paint_end_card(
    canvas: &mut Canvas,
    variant: VideoVariant,
    content: &VideoContent,
) -> cja::Result<()> {
    match content {
        VideoContent::Clear(c) => paint_clear_end_card(canvas, variant, c),
        VideoContent::Game(c) => paint_game_end_card(canvas, variant, c),
    }
}

/// DEV-2870's clear end card, verbatim (moved into the Clear arm of the
/// enum wrap: identical output bytes).
fn paint_clear_end_card(
    canvas: &mut Canvas,
    variant: VideoVariant,
    content: &ClearCardContent,
) -> cja::Result<()> {
    let layout = variant.layout();
    let width = variant.dimensions().0 as f32;
    let margin = width - 160.0;

    // The player's snake wearing the unlocked outfit (the OG portrait
    // board shape renderer).
    let art = crate::og::cards::portrait_board(
        content.snake_color,
        &content.head_slug,
        &content.tail_slug,
    );
    canvas.board(
        &art,
        layout.end_board_x,
        layout.end_board_y,
        layout.end_board_side,
    );

    match &content.reward_line {
        Some(reward) => {
            let style = TextStyle::new(Font::Display, 56.0, palette::ink());
            let line = canvas.fit_line(reward, style, margin, 28.0);
            draw_centered(canvas, &line, width, layout.end_reward_y);
        }
        None => {
            let style = TextStyle::new(Font::Display, 48.0, palette::muted());
            let line = canvas.fit_line(&format!("Cleared {}", content.title), style, margin, 24.0);
            draw_centered(canvas, &line, width, layout.end_reward_y);
        }
    }

    let url = TextStyle::new(Font::Mono, 36.0, palette::muted());
    let line = canvas.ellipsize(END_CARD_URL, url, margin);
    draw_centered(canvas, &line, width, layout.end_url_y);

    draw_wordmark_centered(canvas, width, layout.end_wordmark_cy, layout.end_wordmark_h)
}

fn cliffhanger_teaser(survivors: usize, turn: i32) -> String {
    let noun = if survivors == 1 { "snake" } else { "snakes" };
    format!("{survivors} {noun} still in · Turn {turn}")
}

/// Game wordmark, optional cutoff or finish message and full game URL.
fn paint_game_end_card(
    canvas: &mut Canvas,
    variant: VideoVariant,
    content: &GameCardContent,
) -> cja::Result<()> {
    let layout = variant.layout();
    let width = variant.dimensions().0 as f32;
    // The URL line gets the replay stack's wider budget (DEV-3052):
    // the game URL is always exactly 64 mono chars (1382.4 px at Mono
    // 36), and fit_line's 24 px floor overflows the old 920 px margin
    // by 1.6 px — the ellipsis Corey saw on BOTH variants' end cards
    // (the shared code path). At 960 the rescale lands at exactly
    // 25.0 px, matching the already-shipped replay-stack URL.
    let margin = width - 120.0;

    let height = variant.dimensions().1 as f32;
    draw_wordmark_centered(canvas, width, height / 4.0, 120.0)?;

    if let Some((turn, result)) = &content.result {
        let y = height / 2.;
        let show_turn_subline = match result {
            GameClipResult::Cliffhanger { survivors } => {
                let teaser = canvas.shape(
                    &cliffhanger_teaser(*survivors, *turn),
                    TextStyle::new(Font::Mono, 36., palette::muted()),
                );
                draw_centered(canvas, &teaser, width, y);
                let cta = canvas.shape(
                    "Watch how it ends",
                    TextStyle::new(Font::Display, 48., palette::pink()),
                );
                draw_centered(canvas, &cta, width, layout.end_url_y - 64.);
                false
            }
            GameClipResult::Winner(id) => {
                if let Some(s) = content.roster.iter().find(|s| s.id.as_ref() == Some(id)) {
                    paint_named_line(
                        canvas,
                        s,
                        ("wins", None),
                        (width / 2., y),
                        margin,
                        88.,
                        Font::Display,
                    );
                    true
                } else {
                    false
                }
            }
            GameClipResult::Draw => {
                let line = canvas.shape("Draw", TextStyle::new(Font::Display, 88., palette::ink()));
                draw_centered(canvas, &line, width, y);
                true
            }
        };
        if show_turn_subline {
            let line = canvas.shape(
                &format!("Turn {turn}"),
                TextStyle::new(Font::Mono, 36., palette::muted()),
            );
            draw_centered(canvas, &line, width, y + 72.);
        }
    }
    let url = TextStyle::new(Font::Mono, 36.0, palette::muted());
    let line = canvas.fit_line(&content.url, url, margin, 24.0);
    draw_centered(canvas, &line, width, layout.end_url_y);

    Ok(())
}

/// The vertical replay's stacked pieces: kicker/title/tier above the
/// board, URL and wordmark below (the task's "title above, board
/// centered, URL below" for 9:16 — the replay is 60% of the video,
/// so the board alone would float in ~44% blank canvas). Square
/// replays omit this stack.
fn paint_replay_stack(
    canvas: &mut Canvas,
    stack: ReplayStack,
    content: &VideoContent,
) -> cja::Result<()> {
    match content {
        VideoContent::Clear(c) => paint_clear_replay_stack(canvas, stack, c),
        VideoContent::Game(c) => paint_game_replay_stack(canvas, stack, c),
    }
}

/// DEV-2870's clear replay stack, verbatim (moved into the Clear arm of
/// the enum wrap: identical output bytes).
fn paint_clear_replay_stack(
    canvas: &mut Canvas,
    stack: ReplayStack,
    content: &ClearCardContent,
) -> cja::Result<()> {
    let width = VideoVariant::Vertical.dimensions().0 as f32;
    let margin = width - 120.0;

    let kicker = TextStyle::new(Font::Mono, 32.0, palette::pink()).tracking(0.06);
    let line = canvas.ellipsize(&content.kicker.to_uppercase(), kicker, margin);
    draw_centered(canvas, &line, width, stack.kicker_y);

    let title = TextStyle::new(Font::Display, 68.0, palette::ink()).tracking(-0.02);
    let line = canvas.fit_line(&content.title, title, margin, 34.0);
    draw_centered(canvas, &line, width, stack.title_y);

    let tier = TextStyle::new(Font::Mono, 34.0, palette::muted());
    let line = canvas.ellipsize(&content.tier_name, tier, margin);
    draw_centered(canvas, &line, width, stack.tier_y);

    let url = TextStyle::new(Font::Mono, 36.0, palette::muted());
    let line = canvas.ellipsize(END_CARD_URL, url, margin);
    draw_centered(canvas, &line, width, stack.url_y);

    draw_wordmark_centered(canvas, width, stack.wordmark_cy, stack.wordmark_h)
}

/// DEV-2886's game replay stack: kicker and game type above the board,
/// the game's arena URL and the wordmark below (the same 9:16 contract
/// as the clear stack — the board alone would float in ~44% blank
/// canvas). Game facts only.
fn paint_game_replay_stack(
    canvas: &mut Canvas,
    stack: ReplayStack,
    content: &GameCardContent,
) -> cja::Result<()> {
    let width = VideoVariant::Vertical.dimensions().0 as f32;
    let margin = width - 120.0;

    let kicker = TextStyle::new(Font::Mono, 32.0, palette::pink()).tracking(0.06);
    let line = canvas.ellipsize(&content.kicker.to_uppercase(), kicker, margin);
    draw_centered(canvas, &line, width, stack.kicker_y);

    let title = TextStyle::new(Font::Display, 68.0, palette::ink()).tracking(-0.02);
    let line = canvas.fit_line(&content.title, title, margin, 34.0);
    draw_centered(canvas, &line, width, stack.title_y);

    let url = TextStyle::new(Font::Mono, 36.0, palette::muted());
    let line = canvas.fit_line(&content.url, url, margin, 24.0);
    draw_centered(canvas, &line, width, stack.url_y);

    draw_wordmark_centered(canvas, width, stack.wordmark_cy, stack.wordmark_h)
}

/// In scaled cell units, the 0.59 ring cap leaves 0.01 below half the 24-unit pitch (CELL = 20).
const HEAD_RING_RADIUS: f32 = 0.50;
const HEAD_RING_OUTER_WIDTH: f32 = 0.18;
const HEAD_RING_INNER_WIDTH: f32 = 0.09;
const HEAD_RING_MAX_EXTENT: f32 = 0.59;
const _: () =
    assert!(HEAD_RING_RADIUS + HEAD_RING_OUTER_WIDTH / 2.0 <= HEAD_RING_MAX_EXTENT + f32::EPSILON);

fn paint_live_head_rings(
    canvas: &mut Canvas,
    art: &crate::og::board::BoardArt,
    bx: f32,
    by: f32,
    side: f32,
) {
    use crate::components::snake_board::{Board, CELL};
    use crate::og::canvas::solid;
    use tiny_skia::{Color, PathBuilder, Stroke, Transform};

    // Keep this transform in sync with Canvas::paint_board in og/board.rs.
    let board = Board::new(art.width.max(1), art.height.max(1));
    let inset = side * 0.035;
    let room = side - 2. * inset;
    let scale = (room / board.px_width as f32).min(room / board.px_height as f32);
    let ox = bx + (side - board.px_width as f32 * scale) / 2.;
    let oy = by + (side - board.px_height as f32 * scale) / 2.;
    let d = CELL as f32 * scale;
    let dark = solid(Color::from_rgba8(12, 16, 24, 255));
    let light = solid(Color::WHITE);
    let outer = Stroke {
        width: d * HEAD_RING_OUTER_WIDTH,
        ..Stroke::default()
    };
    let inner = Stroke {
        width: d * HEAD_RING_INNER_WIDTH,
        ..Stroke::default()
    };
    // In-grid centres have at least 1d of board margin plus the 0.035 * side inset, so the 0.59d ring needs no clip.
    for snake in &art.snakes {
        let Some(&(x, y)) = snake.body.first() else {
            continue;
        };
        if snake.eliminated || !(0..art.width).contains(&x) || !(0..art.height).contains(&y) {
            continue;
        }
        let (cx, cy) = board.center((x, y));
        if let Some(path) = PathBuilder::from_circle(
            ox + cx as f32 * scale,
            oy + cy as f32 * scale,
            d * HEAD_RING_RADIUS,
        ) {
            canvas.stroke_path(&path, &dark, &outer, Transform::identity());
            canvas.stroke_path(&path, &light, &inner, Transform::identity());
        }
    }
}

/// Paint one scene to straight-alpha RGBA bytes.
fn paint_clip_scene(
    variant: VideoVariant,
    content: &VideoContent,
    board_width: i32,
    board_height: i32,
    scene: Scene<'_>,
    game_clip_first_turn: Option<i32>,
    health_columns: &OnceCell<HealthColumns>,
) -> cja::Result<Vec<u8>> {
    let (w, h) = variant.dimensions();
    let mut canvas = Canvas::with_dimensions(w, h)?;
    match scene {
        Scene::Intro => match content {
            VideoContent::Clear(c) => paint_clear_intro(&mut canvas, variant, c)?,
            VideoContent::Game(_) => {
                bail!("Unexpected intro in game clip");
            }
        },
        Scene::Board {
            frame,
            cleared,
            sample,
            board_frame_repeat,
        } => {
            let layout = variant.layout();
            // DEV-3052: game clips drop pre-window eliminations from
            // the board; clear videos paint every frame snake
            // (unchanged).
            let frame = clip_board_frame(frame, game_clip_first_turn);
            let art = crate::routes::og::board(board_width, board_height, Some(&frame), true);
            // Game replays use their own board geometry (square shrinks
            // for the roster footer); clear replays keep the DEV-2870
            // geometry, byte-stable.
            let (bx, by, side) = match content {
                VideoContent::Clear(_) => (layout.board_x, layout.board_y, layout.board_side),
                VideoContent::Game(game)
                    if matches!(variant, VideoVariant::Square)
                        && game
                            .roster
                            .iter()
                            .any(|s| s.death.as_ref().is_some_and(|d| d.frame_index.is_some())) =>
                {
                    (160., 100., 760.)
                }
                VideoContent::Game(_) => (
                    layout.game_board_x,
                    layout.game_board_y,
                    layout.game_board_side,
                ),
            };
            if let VideoContent::Game(game) = content {
                let rows = game
                    .roster
                    .iter()
                    .map(|s| {
                        let start = match &s.death {
                            Some(d) => d.start(board_frame_repeat)?,
                            None => None,
                        };
                        Ok((s, start.and_then(|t| sample.checked_sub(t))))
                    })
                    .collect::<cja::Result<Vec<_>>>()?;
                let opacity = frame
                    .snakes
                    .iter()
                    .map(|snake| {
                        rows.iter()
                            .find(|(s, _)| s.id.as_deref() == Some(snake.id.as_str()))
                            .and_then(|(_, age)| *age)
                            .map_or(1., ghost_opacity)
                    })
                    .collect::<Vec<_>>();
                canvas.paint_board(&art, bx, by, side, &opacity);
                paint_live_head_rings(&mut canvas, &art, bx, by, side);
                let columns = health_columns
                    .get_or_init(|| HealthColumns::measure(&canvas, &game.roster, w as f32));
                paint_game_replay_roster(&mut canvas, variant, &rows, &frame, columns);
                let showing_callout = paint_callouts(&mut canvas, variant, &rows);
                if variant == VideoVariant::Square && !showing_callout {
                    let context = format!("{} · {}", game.kicker, game.title).to_uppercase();
                    let style = TextStyle::new(Font::Mono, 32., palette::pink()).tracking(0.06);
                    let line = canvas.ellipsize(&context, style, w as f32 - 120.);
                    draw_centered(&mut canvas, &line, w as f32, by / 2. + 11.);
                }
            } else {
                canvas.board(&art, bx, by, side);
            }
            if cleared {
                paint_cleared_pill(&mut canvas, variant);
            }
            // The vertical variant stacks the title above and the URL
            // below the board.
            if let Some(stack) = layout.replay_stack {
                paint_replay_stack(&mut canvas, stack, content)?;
            }
        }
        Scene::EndCard => paint_end_card(&mut canvas, variant, content)?,
    }
    Ok(canvas.into_rgba())
}

// ---------------------------------------------------------------------------
// Encode + mux
// ---------------------------------------------------------------------------

/// Strip an Annex-B start code (`00 00 00 01` or `00 00 01`) from a
/// NAL unit the encoder emitted.
fn strip_start_code(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[..4] == [0, 0, 0, 1] {
        &nal[4..]
    } else if nal.len() >= 3 && nal[..3] == [0, 0, 1] {
        &nal[3..]
    } else {
        nal
    }
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct GameClipTimeline {
    pub(crate) render_version: i32,
    pub(crate) duration_s: f64,
    pub(crate) fps: u32,
    pub(crate) turns: Vec<TimelineTurn>,
    pub(crate) eliminations: Vec<TimelineElimination>,
    pub(crate) end_card_start_s: f64,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct TimelineTurn {
    pub(crate) turn: i32,
    pub(crate) start_s: f64,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct TimelineElimination {
    pub(crate) snake_name: String,
    pub(crate) turn: i32,
    /// First sample showing the death state, before any later ghost fade.
    pub(crate) t_s: f64,
    pub(crate) cause: String,
}

fn scheduled_scenes<'a>(
    frames: &'a [EngineGameFrame],
    plan: FramePlan,
    clear_index: usize,
    content: &VideoContent,
) -> cja::Result<Vec<(Scene<'a>, u32)>> {
    if frames.is_empty() {
        bail!("Cannot schedule a video with no frames");
    }
    let clear_index = clear_index.min(frames.len() - 1);
    // The distinct visual frames, in play order, each with its repeat
    // count: optional intro, board frames before the clear, the cleared hold
    // (with the pill), board frames after the clear, end card.
    let mut scenes: Vec<(Scene<'_>, u32)> = Vec::with_capacity(frames.len() + 2);
    if matches!(content, VideoContent::Clear(_)) {
        scenes.push((Scene::Intro, plan.intro_frames));
    }
    let board_frame_repeat = plan.board_frame_repeat;
    let cuts = if let VideoContent::Game(game) = content {
        let end = u32::try_from(frames.len() - 1)?
            .checked_mul(board_frame_repeat)
            .and_then(|n| n.checked_add(plan.cleared_hold_frames))
            .ok_or_else(|| eyre!("replay length overflow"))?;
        replay_cuts(game, board_frame_repeat, end)?
    } else {
        Vec::new()
    };
    let mut sample = 0u32;
    for (i, frame) in frames.iter().enumerate() {
        let hold = i == clear_index;
        let length = if hold {
            plan.cleared_hold_frames
        } else {
            board_frame_repeat
        };
        let start = sample;
        let end = start
            .checked_add(length)
            .ok_or_else(|| eyre!("board sample overflow"))?;
        for next in cuts
            .iter()
            .copied()
            .filter(|&c| start < c && c < end)
            .chain([end])
        {
            scenes.push((
                Scene::Board {
                    frame,
                    sample,
                    board_frame_repeat,
                    cleared: hold && matches!(content, VideoContent::Clear(_)),
                },
                next - sample,
            ));
            sample = next;
        }
    }
    scenes.push((Scene::EndCard, plan.end_frames));

    Ok(scenes)
}

pub(crate) fn game_hold_index(frames: &[EngineGameFrame]) -> usize {
    frames.len().saturating_sub(1)
}

pub(crate) fn game_clip_timeline(
    render_version: i32,
    frames: &[EngineGameFrame],
    plan: FramePlan,
    game: GameCardContent,
    roster: &[RosterSnake],
) -> cja::Result<GameClipTimeline> {
    fn seconds(index: u32) -> f64 {
        (f64::from(index) * 1000.0 / f64::from(VIDEO_FPS)).round() / 1000.0
    }
    let scenes = scheduled_scenes(
        frames,
        plan,
        game_hold_index(frames),
        &VideoContent::Game(game),
    )?;
    let mut cursor = 0u32;
    let mut previous: Option<&EngineGameFrame> = None;
    let mut turns = Vec::with_capacity(frames.len());
    let mut end_card_start_s = 0.0;
    for (scene, repeats) in scenes {
        let start = cursor;
        cursor = cursor
            .checked_add(repeats)
            .ok_or_else(|| eyre!("clip sample overflow"))?;
        match scene {
            Scene::Intro => {
                bail!("Unexpected intro in game timeline");
            }
            Scene::Board { frame, .. } => {
                // Animation cuts split a position without advancing the turn.
                if previous.is_none_or(|prev| !std::ptr::eq(prev, frame)) {
                    turns.push(TimelineTurn {
                        turn: frame.turn,
                        start_s: seconds(start),
                    });
                    previous = Some(frame);
                }
            }
            Scene::EndCard => end_card_start_s = seconds(start),
        }
    }
    if turns.len() != frames.len() {
        bail!("Inconsistent clip board count");
    }
    let mut cues = Vec::new();
    for snake in roster {
        let Some(death) = &snake.death else { continue };
        let Some(index) = death.frame_index else {
            continue;
        };
        let position = turns
            .get(index)
            .ok_or_else(|| eyre!("Death for {} at frame {index} outside clip", snake.name))?;
        cues.push((
            index,
            TimelineElimination {
                snake_name: snake.name.clone(),
                turn: death.turn,
                t_s: position.start_s,
                cause: death.cause.clone(),
            },
        ));
    }
    cues.sort_by_key(|(index, _)| *index);
    Ok(GameClipTimeline {
        render_version,
        duration_s: seconds(cursor),
        fps: VIDEO_FPS,
        turns,
        eliminations: cues.into_iter().map(|(_, cue)| cue).collect(),
        end_card_start_s,
    })
}

/// Paint, encode, and mux one video. Returns the faststart MP4 bytes.
/// Streams by construction: one canvas / RGBA / YUV buffer is live at a
/// time; only the compressed samples accumulate (~MBs).
pub(crate) fn encode_video(spec: &VideoSpec<'_>) -> cja::Result<Vec<u8>> {
    if spec.frames.is_empty() {
        bail!("Cannot encode a video with no frames");
    }
    let (w, h) = spec.variant.dimensions();

    let mut encoder = openh264::encoder::Encoder::with_api_config(
        openh264::OpenH264API::from_source(),
        openh264::encoder::EncoderConfig::new()
            .max_frame_rate(openh264::encoder::FrameRate::from_hz(f32::from(
                u16::try_from(VIDEO_FPS).expect("fits u16"),
            )))
            .bitrate(openh264::encoder::BitRate::from_bps(VIDEO_BITRATE_BPS))
            // Single-threaded on purpose (review round 1): auto mode
            // (the default, multiple_thread_idc = 0) spawns one worker
            // per detected core, which both scales encoder memory with
            // the host's core count — against the DEV-2817 predictability
            // aim — and runs slice encoding on worker threads whose CPU
            // time `thread_cpu_secs` (CLOCK_THREAD_CPUTIME_ID, calling
            // thread only) cannot see, under-counting the CPU deadline.
            .num_threads(1)
            // Never drop frames to hit the rate target: every output
            // frame must become a sample, or the duration lies.
            .skip_frames(false),
    )
    .wrap_err("Failed to create the H.264 encoder")?;

    // (AVCC sample bytes, is_sync) per output frame that encodes a
    // picture, plus the first SPS/PPS for the sample entry.
    let mut samples: Vec<(Vec<u8>, bool)> = Vec::new();
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    let scenes = scheduled_scenes(
        spec.frames,
        spec.frame_plan,
        spec.clear_index,
        &spec.content,
    )?;

    let cpu_start = thread_cpu_secs();
    let health_columns = OnceCell::new();
    for (scene, repeats) in scenes {
        if let Some(secs) = spec.cpu_deadline_secs {
            let elapsed = thread_cpu_secs() - cpu_start;
            if elapsed >= i64::try_from(secs).unwrap_or(i64::MAX) {
                bail!(
                    "Video encode exceeded its CPU deadline ({elapsed}s >= {secs}s) \
                     before the next frame group"
                );
            }
        }
        let rgba = paint_clip_scene(
            spec.variant,
            &spec.content,
            spec.board_width,
            spec.board_height,
            scene,
            spec.game_clip_first_turn,
            &health_columns,
        )?;
        let yuv = openh264::formats::YUVBuffer::from_rgba8_source(
            openh264::formats::RgbaSliceU8::new(&rgba, (w as usize, h as usize)),
        );
        for _ in 0..repeats {
            let stream = encoder
                .encode(&yuv)
                .wrap_err("Failed to encode a video frame")?;
            let mut sample: Vec<u8> = Vec::new();
            let is_sync = matches!(
                stream.frame_type(),
                openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I
            );
            for layer in 0..stream.num_layers() {
                let Some(layer) = stream.layer(layer) else {
                    continue;
                };
                for nal in 0..layer.nal_count() {
                    let Some(nal) = layer.nal_unit(nal) else {
                        continue;
                    };
                    let payload = strip_start_code(nal);
                    let Some(&kind) = payload.first() else {
                        continue;
                    };
                    match kind & 0x1F {
                        // Parameter sets: keep the first for the avcC
                        // sample entry, never in samples (re-emissions
                        // on later IDRs are dropped the same way).
                        7 => {
                            sps.get_or_insert_with(|| payload.to_vec());
                        }
                        8 => {
                            pps.get_or_insert_with(|| payload.to_vec());
                        }
                        // Access unit delimiters carry no picture.
                        9 => {}
                        _ => {
                            sample.extend_from_slice(
                                &(u32::try_from(payload.len()).unwrap_or(u32::MAX)).to_be_bytes(),
                            );
                            sample.extend_from_slice(payload);
                        }
                    }
                }
            }
            if sample.is_empty() {
                // Parameter sets only: this encode call emitted no
                // picture, so it is no sample.
                continue;
            }
            samples.push((sample, is_sync));
        }
    }

    // Mux. Timescales are the load-bearing part: movie 3000, track 30
    // with duration 1 per sample, so 30 fps is exact.
    let avc = mp4::AvcConfig {
        width: u16::try_from(w).wrap_err("Video width over u16")?,
        height: u16::try_from(h).wrap_err("Video height over u16")?,
        seq_param_set: sps.ok_or_else(|| eyre!("The encoder emitted no sequence parameter set"))?,
        pic_param_set: pps.ok_or_else(|| eyre!("The encoder emitted no picture parameter set"))?,
    };
    let config = mp4::Mp4Config {
        major_brand: "isom".parse().wrap_err("Bad major brand")?,
        minor_version: 512,
        compatible_brands: vec![
            "isom".parse().wrap_err("Bad brand")?,
            "iso2".parse().wrap_err("Bad brand")?,
            "avc1".parse().wrap_err("Bad brand")?,
            "mp41".parse().wrap_err("Bad brand")?,
        ],
        timescale: MOVIE_TIMESCALE,
    };
    let mut writer = mp4::Mp4Writer::write_start(std::io::Cursor::new(Vec::new()), &config)
        .wrap_err("Failed to start the MP4 mux")?;
    writer
        .add_track(&mp4::TrackConfig {
            track_type: mp4::TrackType::Video,
            timescale: VIDEO_FPS,
            language: "und".to_string(),
            media_conf: mp4::MediaConfig::AvcConfig(avc),
        })
        .wrap_err("Failed to add the video track")?;
    for (i, (bytes, is_sync)) in samples.iter().enumerate() {
        writer
            .write_sample(
                1,
                &mp4::Mp4Sample {
                    start_time: i as u64,
                    duration: 1,
                    rendering_offset: 0,
                    is_sync: *is_sync,
                    bytes: mp4::Bytes::from(bytes.clone()),
                },
            )
            .wrap_err("Failed to write an MP4 sample")?;
    }
    writer
        .write_end()
        .wrap_err("Failed to finish the MP4 file")?;
    let file = writer.into_writer().into_inner();
    faststart(file)
}

// ---------------------------------------------------------------------------
// The render thread: dedicated, nice 19, dies with its value
// (moved from clear_videos.rs — shared by DEV-2870's clear videos and
// DEV-2886's game clips; bodies unchanged)
// ---------------------------------------------------------------------------

/// The render thread's nice value: minutes of paint/encode must not
/// compete with game runners at equal priority on the shared vCPU (the
/// studio worker's accepted posture — best effort, never unsafe).
const VIDEO_RENDER_NICE: i32 = 19;

/// Read this thread's nice value. `getpriority` legitimately returns -1
/// (nice -1), so errno must be cleared and checked — glibc returns the
/// plain nice value directly (not the kernel's +20 form). Test-only
/// caller (the no-leak proof), hence the cfg.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn current_nice() -> std::io::Result<i32> {
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
    // SAFETY: errno is thread-local; clearing it before the call lets a
    // -1 return distinguish "nice -1" from a real error.
    unsafe {
        *libc::__errno_location() = 0;
    }
    let raw = unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) };
    if raw == -1 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error().is_some() {
            return Err(err);
        }
    }
    Ok(raw)
}

/// Run one render closure on a dedicated OS thread at nice 19 and join
/// it: minutes of CPU must not compete with game runners at equal
/// priority. A dedicated thread, never a blocking-pool thread — nice can
/// be raised unprivileged but not lowered back (no `CAP_SYS_NICE`), so
/// the thread must die with its value instead of being reused. The pool
/// thread parks on join (sleeping, not burning CPU at its own
/// priority). A panic in the closure surfaces as a render failure
/// through the join result.
#[cfg(target_os = "linux")]
pub(crate) fn encode_on_low_priority_thread<F, R>(render: F) -> cja::Result<R>
where
    F: FnOnce() -> cja::Result<R> + Send + 'static,
    R: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("clear-video-render".to_string())
        .spawn(move || {
            // Nice is per-thread on Linux: raise THIS thread by its
            // TID. Best effort, like the studio worker — a render at
            // normal priority is slower for the games, not unsafe.
            let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
            let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, VIDEO_RENDER_NICE) };
            if rc != 0 {
                tracing::debug!(
                    error = %std::io::Error::last_os_error(),
                    "setpriority failed; rendering at the inherited priority"
                );
            }
            render()
        })
        .wrap_err("Failed to spawn the clear video render thread")?;
    match handle.join() {
        Ok(result) => result,
        Err(panic) => Err(eyre!("Clear video render thread panicked: {panic:?}")),
    }
}

/// The non-Linux twin runs the closure inline: prod, CI and the dev VM
/// are all Linux, and macOS nice is process-wide, so it must not be
/// raised there.
#[cfg(not(target_os = "linux"))]
pub(crate) fn encode_on_low_priority_thread<F, R>(render: F) -> cja::Result<R>
where
    F: FnOnce() -> cja::Result<R>,
{
    render()
}

// ---------------------------------------------------------------------------
// Test-side MP4 parser (walks the same box structure the faststart pass
// patches; no ffprobe in CI)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) struct ParsedTrack {
    /// The hdlr handler type ("vide" / "soun").
    pub(crate) hdlr: String,
    pub(crate) width: u16,
    pub(crate) height: u16,
    /// avcC lengthSizeMinusOne (3 = 4-byte AVCC lengths).
    pub(crate) length_size_minus_one: u8,
    pub(crate) sps: Vec<u8>,
    pub(crate) pps: Vec<u8>,
    /// (run length, delta) pairs from stts.
    pub(crate) stts: Vec<(u32, u32)>,
    pub(crate) sample_count: u32,
    /// Per-sample sizes from stsz (empty when stsz carries a constant
    /// sample_size).
    pub(crate) stsz_sizes: Vec<u32>,
    /// Chunk offsets from stco (or co64).
    pub(crate) stco: Vec<u64>,
    /// (first_chunk, samples_per_chunk, sample_description_index).
    pub(crate) stsc: Vec<(u32, u32, u32)>,
}

#[cfg(test)]
pub(crate) struct ParsedMp4 {
    /// The ftyp major brand.
    pub(crate) ftyp_brand: String,
    /// Top-level box types, in file order.
    pub(crate) top_level: Vec<String>,
    pub(crate) mvhd_timescale: u32,
    pub(crate) mvhd_duration: u64,
    pub(crate) tracks: Vec<ParsedTrack>,
}

/// Parse an MP4 by walking its boxes. Test-only; panics on malformed
/// input (it is an assertion tool, not a robustness boundary).
#[cfg(test)]
pub(crate) fn parse_mp4(bytes: &[u8]) -> ParsedMp4 {
    parse(bytes).expect("well-formed MP4")
}

#[cfg(test)]
fn parse(bytes: &[u8]) -> cja::Result<ParsedMp4> {
    let top = walk_boxes(bytes)?;
    let ftyp = top
        .iter()
        .find(|b| b.kind == *b"ftyp")
        .ok_or_else(|| eyre!("no ftyp"))?;
    let ftyp_brand = String::from_utf8_lossy(&bytes[ftyp.start + 8..ftyp.start + 12]).to_string();

    let mut mvhd_timescale = 0;
    let mut mvhd_duration = 0;
    let mut tracks = Vec::new();
    let Some(moov) = top.iter().find(|b| b.kind == *b"moov") else {
        bail!("no moov");
    };
    let moov_bytes = &bytes[moov.start + 8..moov.start + moov.len];
    for child in walk_boxes(moov_bytes)? {
        match &child.kind {
            b"mvhd" => {
                let p = &moov_bytes[child.start + 8..child.start + child.len];
                let version = p[0];
                if version == 1 {
                    mvhd_timescale = be_u32(&p[20..24]);
                    mvhd_duration = be_u64(&p[24..32]);
                } else {
                    mvhd_timescale = be_u32(&p[12..16]);
                    mvhd_duration = u64::from(be_u32(&p[16..20]));
                }
            }
            b"trak" => {
                let trak = &moov_bytes[child.start + 8..child.start + child.len];
                tracks.push(parse_trak(trak)?);
            }
            _ => {}
        }
    }
    Ok(ParsedMp4 {
        ftyp_brand,
        top_level: top
            .iter()
            .map(|b| String::from_utf8_lossy(&b.kind).to_string())
            .collect(),
        mvhd_timescale,
        mvhd_duration,
        tracks,
    })
}

#[cfg(test)]
fn parse_trak(trak: &[u8]) -> cja::Result<ParsedTrack> {
    let mut track = ParsedTrack {
        hdlr: String::new(),
        width: 0,
        height: 0,
        length_size_minus_one: 0,
        sps: Vec::new(),
        pps: Vec::new(),
        stts: Vec::new(),
        sample_count: 0,
        stsz_sizes: Vec::new(),
        stco: Vec::new(),
        stsc: Vec::new(),
    };
    for child in walk_boxes(trak)? {
        if child.kind != *b"mdia" {
            continue;
        }
        let mdia = &trak[child.start + 8..child.start + child.len];
        for mdia_child in walk_boxes(mdia)? {
            match &mdia_child.kind {
                b"hdlr" => {
                    let p = &mdia[mdia_child.start + 8..mdia_child.start + mdia_child.len];
                    track.hdlr = String::from_utf8_lossy(&p[8..12]).to_string();
                }
                b"minf" => {
                    let minf = &mdia[mdia_child.start + 8..mdia_child.start + mdia_child.len];
                    for minf_child in walk_boxes(minf)? {
                        if minf_child.kind == *b"stbl" {
                            let stbl =
                                &minf[minf_child.start + 8..minf_child.start + minf_child.len];
                            parse_stbl(stbl, &mut track)?;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(track)
}

/// Parse one track's sample table: the avc1 sample entry (with avcC)
/// from stsd, and stts/stsz/stco|co64/stsc.
#[cfg(test)]
fn parse_stbl(stbl: &[u8], track: &mut ParsedTrack) -> cja::Result<()> {
    for child in walk_boxes(stbl)? {
        let p = &stbl[child.start + 8..child.start + child.len];
        match &child.kind {
            b"stsd" => {
                let entry_count = be_u32(&p[4..8]);
                if entry_count == 0 {
                    bail!("stsd has no sample entries");
                }
                let entry_size = be_u32(&p[8..12]) as usize;
                if entry_size < 86 || 8 + entry_size > p.len() {
                    bail!("stsd entry overruns the box");
                }
                let entry = &p[8..8 + entry_size];
                if entry[4..8] != *b"avc1" {
                    bail!("unexpected sample entry kind");
                }
                // avc1 fixed fields: width/height at entry offsets
                // 32/36 (payload 24/28), avcC sub-box at 86.
                track.width = be_u16(&entry[32..34]);
                track.height = be_u16(&entry[34..36]);
                let avcc = &entry[86..];
                // [avcC box hdr 8][version 1][profile 1][compat 1][level 1]
                // [lengthSizeMinusOne 1][spsCount 1][spsLen 2][sps..][ppsCount 1][ppsLen 2][pps..]
                track.length_size_minus_one = avcc[12] & 0x03;
                let sps_count = usize::from(avcc[13] & 0x1F);
                let mut at = 14usize;
                for _ in 0..sps_count {
                    let len = usize::from(be_u16(&avcc[at..at + 2]));
                    at += 2;
                    track.sps = avcc[at..at + len].to_vec();
                    at += len;
                }
                let pps_count = usize::from(avcc[at]);
                at += 1;
                for _ in 0..pps_count {
                    let len = usize::from(be_u16(&avcc[at..at + 2]));
                    at += 2;
                    track.pps = avcc[at..at + len].to_vec();
                    at += len;
                }
            }
            b"stts" => {
                let count = be_u32(&p[4..8]) as usize;
                for i in 0..count {
                    let at = 8 + i * 8;
                    track
                        .stts
                        .push((be_u32(&p[at..at + 4]), be_u32(&p[at + 4..at + 8])));
                }
            }
            b"stsz" => {
                let sample_size = be_u32(&p[4..8]);
                track.sample_count = be_u32(&p[8..12]);
                if sample_size == 0 {
                    for i in 0..track.sample_count as usize {
                        track
                            .stsz_sizes
                            .push(be_u32(&p[12 + i * 4..12 + i * 4 + 4]));
                    }
                }
            }
            b"stco" => {
                let count = be_u32(&p[4..8]) as usize;
                for i in 0..count {
                    track
                        .stco
                        .push(u64::from(be_u32(&p[8 + i * 4..8 + i * 4 + 4])));
                }
            }
            b"co64" => {
                let count = be_u32(&p[4..8]) as usize;
                for i in 0..count {
                    track.stco.push(be_u64(&p[8 + i * 8..8 + i * 8 + 8]));
                }
            }
            b"stsc" => {
                let count = be_u32(&p[4..8]) as usize;
                for i in 0..count {
                    let at = 8 + i * 12;
                    track.stsc.push((
                        be_u32(&p[at..at + 4]),
                        be_u32(&p[at + 4..at + 8]),
                        be_u32(&p[at + 8..at + 12]),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

#[cfg(test)]
fn be_u16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

#[cfg(test)]
fn be_u64(b: &[u8]) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(b);
    u64::from_be_bytes(v)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;

    use crate::engine_models::{EngineGameFrame, EngineSnake, Point};

    fn paint_scene(
        variant: VideoVariant,
        content: &VideoContent,
        board_width: i32,
        board_height: i32,
        scene: Scene<'_>,
        game_clip_first_turn: Option<i32>,
    ) -> cja::Result<Vec<u8>> {
        paint_clip_scene(
            variant,
            content,
            board_width,
            board_height,
            scene,
            game_clip_first_turn,
            &OnceCell::new(),
        )
    }

    fn assert_head_rings(
        before: &[u8],
        after: &[u8],
        panel: (usize, usize, usize),
        grid: (i32, i32),
        heads: &[(i32, i32)],
    ) {
        fn rows(bytes: &[u8]) -> &[[[u8; 4]; 1080]] {
            let (pixels, tail) = bytes.as_chunks::<4>();
            assert!(tail.is_empty());
            let (rows, tail) = pixels.as_chunks::<1080>();
            assert!(tail.is_empty());
            rows
        }
        let (left, top, side) = panel;
        let (w, h) = grid;
        // Independent of paint_board: 24-unit pitch, 10-unit borders, no trailing gap.
        let scale = side as f32 * 0.93 / (24 * w.max(h) + 16) as f32;
        let d = 20. * scale;
        let centers: Vec<_> = heads
            .iter()
            .map(|&(x, y)| {
                (
                    left as f32 + side as f32 / 2. + 12. * (2 * x + 1 - w) as f32 * scale,
                    top as f32 + side as f32 / 2. + 12. * (h - 1 - 2 * y) as f32 * scale,
                )
            })
            .collect();
        let mut coverage = vec![(0u8, 0u8); heads.len()];
        let before = rows(before);
        let after = rows(after);
        assert_eq!(before.len(), after.len());
        for y in top..top + side {
            for x in left..left + side {
                let a = before[y][x];
                let b = after[y][x];
                if a == b {
                    continue;
                }
                let mut inside = false;
                for (&(cx, cy), (dark, light)) in centers.iter().zip(&mut coverage) {
                    let dx = x as f32 + 0.5 - cx;
                    let dy = y as f32 + 0.5 - cy;
                    let r = dx.hypot(dy);
                    if r > (HEAD_RING_MAX_EXTENT + f32::EPSILON) * d + 1. {
                        continue;
                    }
                    inside = true;
                    let offset = r / d - HEAD_RING_RADIUS;
                    // A filled disc would overwrite the head glyph.
                    assert!(offset * d >= -HEAD_RING_OUTER_WIDTH * d / 2. - 1.);
                    let bit = 1 << (2 * u8::from(dx > 0.) + u8::from(dy > 0.));
                    if offset > HEAD_RING_INNER_WIDTH / 2.
                        && offset < HEAD_RING_OUTER_WIDTH / 2.
                        && a[0].saturating_sub(b[0]) >= 4
                        && b[0] < 24
                    {
                        *dark |= bit;
                    }
                    if offset.abs() < HEAD_RING_INNER_WIDTH / 2.
                        && b[0] > 200
                        && b[0].saturating_sub(a[0]) > 30
                    {
                        *light |= bit;
                    }
                }
                // Exact current-frame equality elsewhere catches marked ghosts and trails at the old head.
                assert!(inside, "unexpected change at {x},{y}");
            }
        }
        // Omitting the scene overlay loses both signals.
        for (dark, light) in coverage {
            assert!(dark.count_ones() >= 2, "missing exposed outer stroke");
            assert!(light.count_ones() >= 2, "missing white inner stroke");
        }
    }

    #[test]
    fn rectangular_head_rings_skip_dead_empty_and_invalid_heads() {
        let mut art = crate::routes::og::board(9, 6, Some(&late_window_frame(8)), true);
        for (snake, cell) in art.snakes.iter_mut().zip([(0, 1), (8, 5), (4, 3), (6, 0)]) {
            snake.body = vec![cell];
        }
        art.snakes[0].color = snake_color("#25272b");
        art.snakes[1].color = snake_color("#ffeebb");
        art.snakes[1].eliminated = false;
        let paint = |marked| {
            let mut c = Canvas::with_dimensions(1080, 1080).unwrap();
            c.board(&art, 40., 40., 1000.);
            if marked {
                paint_live_head_rings(&mut c, &art, 40., 40., 1000.);
            }
            c.into_rgba()
        };
        assert_head_rings(
            &paint(false),
            &paint(true),
            (40, 40, 1000),
            (9, 6),
            &[(0, 1), (8, 5)],
        );
        for cell in [
            None,
            Some((-1, 2)),
            Some((9, 2)),
            Some((3, -1)),
            Some((3, 6)),
        ] {
            art.snakes.truncate(1);
            art.snakes[0].body = cell.into_iter().collect();
            let mut c = Canvas::with_dimensions(1080, 1080).unwrap();
            paint_live_head_rings(&mut c, &art, 140., 140., 800.);
            assert_eq!(
                c.into_rgba(),
                Canvas::with_dimensions(1080, 1080).unwrap().into_rgba()
            );
        }
    }

    #[test]
    fn game_scene_rings_follow_live_heads_through_death() {
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            for timed in [false, true] {
                let (game, mut frames, first, index) = if timed {
                    let mut game = late_window_content();
                    game.roster[1].death = Some(ClipDeath {
                        opponent: None,
                        cause: String::new(),
                        turn: 8,
                        frame_index: Some(3),
                    });
                    let mut frames = late_window_frames();
                    frames[2].snakes[1].death = frames[3].snakes[1].death.clone();
                    (game, frames, Some(5), 2)
                } else {
                    (game_content(2), game_frames(2), None, 0)
                };
                let panel = match variant {
                    VideoVariant::Vertical => (40, 460, 1000),
                    VideoVariant::Square if timed => (160, 100, 760),
                    VideoVariant::Square => (130, 40, 820),
                };
                let (x, y, side) = panel;
                let content = VideoContent::Game(game);
                for (step, frame) in frames[index..=index + 1].iter_mut().enumerate() {
                    let head = (4 + step as i32, 4);
                    frame.snakes[0].body = vec![
                        Point { x: head.0, y: 4 },
                        Point {
                            x: head.0 - 1,
                            y: 4,
                        },
                    ];
                    frame.snakes[1].body = vec![Point { x: 8, y: 7 }, Point { x: 8, y: 6 }];
                    let marked = paint_scene(
                        variant,
                        &content,
                        11,
                        11,
                        Scene::Board {
                            frame,
                            cleared: false,
                            sample: ((index + step) * 8) as u32,
                            board_frame_repeat: 8,
                        },
                        first,
                    )
                    .unwrap();
                    let current = clip_board_frame(frame, first);
                    let art = crate::routes::og::board(11, 11, Some(&current), true);
                    let (w, h) = variant.dimensions();
                    let mut plain = Canvas::with_dimensions(w, h).unwrap();
                    plain.board(&art, x as f32, y as f32, side as f32);
                    let mut heads = vec![head];
                    if !timed || step == 0 {
                        heads.push((8, 7));
                    }
                    assert_head_rings(&plain.into_rgba(), &marked, panel, (11, 11), &heads);
                }
            }
        }
    }

    /// 26 fixture frames with a growing one-snake body (the clips
    /// `turn_frame` shape, as structs).
    fn fixture_frames() -> Vec<EngineGameFrame> {
        (0..26).map(fixture_frame).collect()
    }

    fn fixture_frame(turn: i32) -> EngineGameFrame {
        EngineGameFrame {
            turn,
            snakes: vec![EngineSnake {
                id: "video-snake".into(),
                name: "Video Snake".into(),
                url: None,
                body: (0..=(turn.rem_euclid(9)))
                    .map(|i| Point { x: 5, y: 5 - i })
                    .collect(),
                health: 100,
                death: None,
                color: Some("#ff3d8a".into()),
                head_type: Some("dragon".into()),
                tail_type: Some("bolt".into()),
                latency: None,
                shout: None,
                squad: None,
                team: None,
                api_version: None,
                author: None,
                status_code: None,
                error: None,
                timing_micros: HashMap::new(),
                is_bot: None,
                is_environment: None,
                proxy_url: None,
            }],
            food: vec![Point {
                x: (turn * 3).rem_euclid(11),
                y: (turn * 7).rem_euclid(11),
            }],
            hazards: vec![],
            game_state: HashMap::new(),
            point_state: vec![],
        }
    }

    fn fixture_content() -> VideoContent {
        VideoContent::Clear(ClearCardContent {
            kicker: "CHALLENGE CLEARED".into(),
            title: "Survive the Box".into(),
            tier_name: "Survive 500".into(),
            snake_name: Some("Video Snake".into()),
            reward_line: Some("Unlocked: Survive the Box head".into()),
            snake_color: crate::og::canvas::snake_color("#ff3d8a"),
            head_slug: "survive-box".into(),
            tail_slug: "default".into(),
        })
    }

    fn fixture_content_rewardless() -> VideoContent {
        VideoContent::Clear(ClearCardContent {
            kicker: "CHALLENGE CLEARED".into(),
            title: "Avoid Walls".into(),
            tier_name: "Avoid every wall".into(),
            snake_name: None,
            reward_line: None,
            snake_color: crate::og::canvas::snake_color("#ff3d8a"),
            head_slug: "default".into(),
            tail_slug: "default".into(),
        })
    }

    // ---- DEV-2886: game-clip fixtures ----

    /// `count` game frames with two snakes ("Rufus" #ff3d8a, "Bluebird"
    /// #38bdf8) with growing bodies — the clips `turn_frame` shape, as
    /// structs.
    fn game_frames(count: usize) -> Vec<EngineGameFrame> {
        (0..count as i32).map(game_frame).collect()
    }

    fn game_frame(turn: i32) -> EngineGameFrame {
        EngineGameFrame {
            turn,
            snakes: vec![
                EngineSnake {
                    id: "rufus".into(),
                    name: "Rufus".into(),
                    url: None,
                    body: (0..=(turn.rem_euclid(9)))
                        .map(|i| Point { x: 5, y: 5 - i })
                        .collect(),
                    health: 100,
                    death: None,
                    color: Some("#ff3d8a".into()),
                    head_type: Some("dragon".into()),
                    tail_type: Some("bolt".into()),
                    latency: None,
                    shout: None,
                    squad: None,
                    team: None,
                    api_version: None,
                    author: None,
                    status_code: None,
                    error: None,
                    timing_micros: HashMap::new(),
                    is_bot: None,
                    is_environment: None,
                    proxy_url: None,
                },
                EngineSnake {
                    id: "bluebird".into(),
                    name: "Bluebird".into(),
                    url: None,
                    body: (0..=(turn.rem_euclid(7)))
                        .map(|i| Point { x: 15, y: 5 + i })
                        .collect(),
                    health: 100,
                    death: None,
                    color: Some("#38bdf8".into()),
                    head_type: Some("default".into()),
                    tail_type: Some("default".into()),
                    latency: None,
                    shout: None,
                    squad: None,
                    team: None,
                    api_version: None,
                    author: None,
                    status_code: None,
                    error: None,
                    timing_micros: HashMap::new(),
                    is_bot: None,
                    is_environment: None,
                    proxy_url: None,
                },
            ],
            food: vec![Point {
                x: (turn * 3).rem_euclid(11),
                y: (turn * 7).rem_euclid(11),
            }],
            hazards: vec![],
            game_state: HashMap::new(),
            point_state: vec![],
        }
    }

    // ---- DEV-3052: the late-window fixtures ----

    /// The prod game's late-window shape as a fixture — turns 5..=10,
    /// four snakes: one alive throughout, one that dies at turn 8
    /// (in-window), two already dead before the window (frozen bodies
    /// + `Death.Turn` 1 and 2 in every frame).
    fn late_window_frames() -> Vec<EngineGameFrame> {
        (5..=10).map(late_window_frame).collect()
    }

    fn late_window_snake(
        id: &str,
        name: &str,
        color: &str,
        body: Vec<Point>,
        death: Option<i32>,
    ) -> EngineSnake {
        EngineSnake {
            id: id.into(),
            name: name.into(),
            url: None,
            body,
            health: 100,
            death: death.map(|turn| crate::engine_models::Death {
                cause: "snake-on-snake".into(),
                turn,
                eliminated_by: None,
            }),
            color: Some(color.into()),
            head_type: Some("default".into()),
            tail_type: Some("default".into()),
            latency: None,
            shout: None,
            squad: None,
            team: None,
            api_version: None,
            author: None,
            status_code: None,
            error: None,
            timing_micros: HashMap::new(),
            is_bot: None,
            is_environment: None,
            proxy_url: None,
        }
    }

    fn late_window_frame(turn: i32) -> EngineGameFrame {
        // ZeroEntropy grows through the window; LostNeurons grows
        // until its turn-8 death, then its body freezes (the engine
        // keeps dead snakes in every later frame); the two pre-window
        // eliminations carry frozen bodies and their old deaths in
        // every frame. Bodies stay in 0..=10 and off the food
        // formula's cells.
        let lost_len = (turn - 5 + 1).min(4);
        EngineGameFrame {
            turn,
            snakes: vec![
                late_window_snake(
                    "zero-entropy",
                    "ZeroEntropy",
                    "#10b981",
                    (0..=(turn - 5)).map(|i| Point { x: 5, y: 5 - i }).collect(),
                    None,
                ),
                late_window_snake(
                    "lost-neurons",
                    "LostNeurons",
                    "#1c7ed6",
                    (0..lost_len).map(|i| Point { x: 8, y: 10 - i }).collect(),
                    (turn >= 8).then_some(8),
                ),
                late_window_snake(
                    "tired-snake",
                    "tired-snake",
                    "#a1e5ff",
                    vec![
                        Point { x: 10, y: 0 },
                        Point { x: 10, y: 1 },
                        Point { x: 10, y: 2 },
                    ],
                    Some(2),
                ),
                late_window_snake(
                    "shai-hulud",
                    "Shai-Hulud",
                    "#d0c4b1",
                    vec![
                        Point { x: 0, y: 9 },
                        Point { x: 1, y: 9 },
                        Point { x: 2, y: 9 },
                    ],
                    Some(1),
                ),
            ],
            food: vec![Point {
                x: (turn * 3).rem_euclid(11),
                y: (turn * 7).rem_euclid(11),
            }],
            hazards: vec![],
            game_state: HashMap::new(),
            point_state: vec![],
        }
    }

    fn late_window_content() -> GameCardContent {
        GameCardContent {
            result: None,
            kicker: "TURNS 5-10".into(),
            title: "Standard".into(),
            roster: vec![
                RosterSnake {
                    name: "ZeroEntropy".into(),
                    color: crate::og::canvas::snake_color("#10b981"),
                    id: Some("zero-entropy".into()),
                    death: None,
                },
                RosterSnake {
                    name: "LostNeurons".into(),
                    color: crate::og::canvas::snake_color("#1c7ed6"),
                    id: Some("lost-neurons".into()),
                    death: None,
                },
                RosterSnake {
                    name: "tired-snake".into(),
                    color: crate::og::canvas::snake_color("#a1e5ff"),
                    id: Some("tired-snake".into()),
                    death: Some(ClipDeath {
                        opponent: None,
                        cause: String::new(),
                        turn: 2,
                        frame_index: None,
                    }),
                },
                RosterSnake {
                    name: "Shai-Hulud".into(),
                    color: crate::og::canvas::snake_color("#d0c4b1"),
                    id: Some("shai-hulud".into()),
                    death: Some(ClipDeath {
                        opponent: None,
                        cause: String::new(),
                        turn: 1,
                        frame_index: None,
                    }),
                },
            ],
            url: "arena.battlesnake.com/games/2f764ee7-1247-4d41-b1b5-c121daa20ba0".into(),
        }
    }

    fn game_content(turns: usize) -> GameCardContent {
        GameCardContent {
            result: None,
            kicker: format!("TURNS 0-{}", turns - 1),
            title: "Standard".into(),
            roster: vec![
                RosterSnake {
                    name: "Rufus".into(),
                    color: crate::og::canvas::snake_color("#ff3d8a"),
                    id: Some("rufus".into()),
                    death: None,
                },
                RosterSnake {
                    name: "Bluebird".into(),
                    color: crate::og::canvas::snake_color("#38bdf8"),
                    id: Some("bluebird".into()),
                    death: None,
                },
            ],
            url: "arena.battlesnake.com/games/c984f594-1c4f-4483-a277-55c7bcf498ee".into(),
        }
    }

    fn fixture_game_spec<'a>(
        variant: VideoVariant,
        content: GameCardContent,
        frames: &'a [EngineGameFrame],
        plan: FramePlan,
    ) -> VideoSpec<'a> {
        VideoSpec {
            variant,
            content: VideoContent::Game(content),
            frame_plan: plan,
            board_width: 11,
            board_height: 11,
            frames,
            clear_index: frames.len().saturating_sub(1),
            cpu_deadline_secs: None,
            game_clip_first_turn: Some(frames.first().map_or(0, |f| f.turn)),
        }
    }

    fn fixture_spec<'a>(
        variant: VideoVariant,
        content: VideoContent,
        frames: &'a [EngineGameFrame],
        plan: FramePlan,
    ) -> VideoSpec<'a> {
        VideoSpec {
            variant,
            content,
            frame_plan: plan,
            board_width: 11,
            board_height: 11,
            frames,
            clear_index: 20,
            cpu_deadline_secs: None,
            game_clip_first_turn: None,
        }
    }

    #[test]
    fn encoded_video_is_a_faststart_mp4() {
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let frames = fixture_frames();
            let spec = fixture_spec(variant, fixture_content(), &frames, FramePlan::full());
            let bytes = encode_video(&spec).unwrap();
            let parsed = parse_mp4(&bytes);

            assert_eq!(parsed.ftyp_brand, "isom", "{variant:?}");
            assert_eq!(parsed.top_level.first().map(String::as_str), Some("ftyp"));
            let moov_at = parsed
                .top_level
                .iter()
                .position(|b| b == "moov")
                .expect("a moov box");
            let mdat_at = parsed
                .top_level
                .iter()
                .position(|b| b == "mdat")
                .expect("an mdat box");
            assert!(moov_at < mdat_at, "moov must precede mdat in {variant:?}");
            assert!(
                parsed.top_level.iter().filter(|b| *b == "mdat").count() == 1,
                "exactly one mdat"
            );

            assert_eq!(parsed.tracks.len(), 1, "one track only (no audio)");
            let track = &parsed.tracks[0];
            assert_eq!(track.hdlr, "vide");
            assert_eq!(
                (u32::from(track.width), u32::from(track.height)),
                variant.dimensions()
            );
            assert_eq!(track.length_size_minus_one, 3);

            let expected = FramePlan::full().total_frames(26);
            assert_eq!(track.sample_count, expected, "{variant:?}");
            // Exactly 10.0 s at 30 fps: mvhd duration/timescale must be
            // a whole 30000/3000, not a truncated 33.33 ms rounding.
            assert_eq!(parsed.mvhd_timescale, 3000);
            assert_eq!(parsed.mvhd_duration, u64::from(expected) * 100);
            assert!(!track.stts.is_empty());
            assert!(!track.stco.is_empty());
            assert!(!track.stsc.is_empty());

            // An external well-formedness check on the spliced layout.
            let reader = std::io::Cursor::new(bytes.clone());
            let size = u64::try_from(bytes.len()).unwrap();
            let mp4 = mp4::Mp4Reader::read_header(reader, size).unwrap();
            assert_eq!(mp4.tracks().len(), 1);
            let t = mp4.tracks().get(&1).unwrap();
            assert_eq!(
                (u32::from(t.width()), u32::from(t.height())),
                variant.dimensions()
            );
            assert_eq!(t.sample_count(), expected);
            assert_eq!(t.track_type().unwrap(), mp4::TrackType::Video);
        }
    }

    #[test]
    fn encoded_video_decodes_frame_by_frame() {
        use openh264::formats::YUVSource as _;
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let (vw, vh) = variant.dimensions();
            let frames = fixture_frames();
            let spec = fixture_spec(variant, fixture_content(), &frames, FramePlan::full());
            let bytes = encode_video(&spec).unwrap();
            let parsed = parse_mp4(&bytes);
            let track = &parsed.tracks[0];
            assert_eq!(track.hdlr, "vide");
            assert!(!track.stsz_sizes.is_empty());
            assert!(!track.sps.is_empty());
            assert!(!track.pps.is_empty());

            // Rebuild the sample table the way a demuxer does: stsc maps
            // chunks to sample counts (stsc entries are 1-based), stco
            // gives absolute chunk offsets, stsz gives per-sample sizes.
            let mut samples: Vec<Vec<u8>> = Vec::new();
            for (i, entry) in track.stsc.iter().enumerate() {
                let first = usize::try_from(entry.0).unwrap().max(1);
                let per_chunk = usize::try_from(entry.1).unwrap();
                let last = track
                    .stsc
                    .get(i + 1)
                    .map_or(track.stco.len(), |next| (next.0 as usize).saturating_sub(1));
                for chunk in first..=last {
                    let mut at = track.stco[chunk - 1] as usize;
                    for _ in 0..per_chunk {
                        let size = track.stsz_sizes[samples.len()] as usize;
                        samples.push(bytes[at..at + size].to_vec());
                        at += size;
                    }
                }
            }
            assert_eq!(samples.len(), track.sample_count as usize);

            // Annex-B rebuild: SPS/PPS before the first sample's NALs,
            // 4-byte start codes per NAL.
            let start_code = [0u8, 0, 0, 1];
            let mut params: Vec<u8> = Vec::new();
            params.extend_from_slice(&start_code);
            params.extend_from_slice(&track.sps);
            params.extend_from_slice(&start_code);
            params.extend_from_slice(&track.pps);
            let mut decoded = 0usize;
            let mut decoder = openh264::decoder::Decoder::new().unwrap();
            for (i, sample) in samples.iter().enumerate() {
                let mut packet = Vec::new();
                if i == 0 {
                    packet.extend_from_slice(&params);
                }
                let mut at = 0usize;
                while at + 4 <= sample.len() {
                    let len = be_u32(&sample[at..at + 4]) as usize;
                    at += 4;
                    packet.extend_from_slice(&start_code);
                    packet.extend_from_slice(&sample[at..at + len]);
                    at += len;
                }
                if let Some(yuv) = decoder.decode(&packet).unwrap() {
                    assert_eq!(yuv.dimensions(), (vw as usize, vh as usize));
                    decoded += 1;
                }
            }
            assert_eq!(decoded, track.sample_count as usize, "every sample decodes");
        }
    }

    #[test]
    fn empty_frames_fail_to_encode() {
        let spec = fixture_spec(
            VideoVariant::Square,
            fixture_content(),
            &[],
            FramePlan::short(),
        );
        assert!(encode_video(&spec).is_err());
    }

    #[test]
    fn clear_index_clamps_to_last_frame() {
        let frames = fixture_frames();
        let mut spec = fixture_spec(
            VideoVariant::Square,
            fixture_content(),
            &frames,
            FramePlan::short(),
        );
        spec.clear_index = 999; // stale: clamps to the last frame
        let bytes = encode_video(&spec).unwrap();
        let parsed = parse_mp4(&bytes);
        assert_eq!(
            parsed.tracks[0].sample_count,
            FramePlan::short().total_frames(26)
        );
        // Duration stays correct: sample count × 1/30 s.
        assert_eq!(
            parsed.mvhd_duration,
            u64::from(parsed.tracks[0].sample_count) * 100
        );
    }

    #[test]
    fn short_frame_plan_reduces_frame_count() {
        let frames = fixture_frames();
        let spec = fixture_spec(
            VideoVariant::Square,
            fixture_content(),
            &frames,
            FramePlan::short(),
        );
        let bytes = encode_video(&spec).unwrap();
        let parsed = parse_mp4(&bytes);
        assert_eq!(
            parsed.tracks[0].sample_count,
            FramePlan::short().total_frames(26)
        );
        assert_eq!(parsed.tracks[0].sample_count, 3 + 3 + 5 + 25 * 2);
    }

    #[test]
    fn vertical_replay_stacks_title_above_and_url_below_the_board() {
        // Review round 1: the 9:16 replay must stack the title above and
        // the URL below the board — the board alone floated in ~44% blank
        // canvas. The bands are outside the board panel's pink glow
        // (radius 620 around the board centre, y 340..1580), so a diff
        // against a blank canvas is text, not glow bleed.
        let frames = fixture_frames();
        let content = fixture_content();
        let scene = Scene::Board {
            sample: 0,
            board_frame_repeat: 8,
            frame: &frames[5],
            cleared: true,
        };
        let stacked = paint_scene(VideoVariant::Vertical, &content, 11, 11, scene, None).unwrap();
        let (w, h) = VideoVariant::Vertical.dimensions();
        let blank = Canvas::with_dimensions(w, h).unwrap().into_rgba();
        assert_eq!(stacked.len(), blank.len(), "same 1080×1920 RGBA");

        let band_differs = |y0: usize, y1: usize| {
            (y0..y1).any(|y| {
                let row = y * w as usize * 4;
                (0..w as usize).any(|x| {
                    let at = row + x * 4;
                    stacked[at..at + 3] != blank[at..at + 3]
                })
            })
        };
        assert!(
            band_differs(0, 300),
            "the kicker/title block must paint above the vertical replay board"
        );
        assert!(
            band_differs(1600, h as usize),
            "the URL and wordmark must paint below the vertical replay board"
        );
        // And the board itself still paints.
        assert!(band_differs(500, 1400), "the board must still paint");
    }

    #[test]
    fn cpu_deadline_trips() {
        let frames = fixture_frames();
        let mut spec = fixture_spec(
            VideoVariant::Square,
            fixture_content(),
            &frames,
            FramePlan::short(),
        );
        spec.cpu_deadline_secs = Some(0);
        let result = encode_video(&spec);
        assert!(
            result.is_err(),
            "Some(0) must bail at the first frame group"
        );
        // None never trips (the other tests in this module run with it).
        spec.cpu_deadline_secs = None;
        assert!(encode_video(&spec).is_ok());
    }

    // ---- DEV-2886: game-clip tests ----

    #[test]
    fn square_context_yields_to_active_callouts() {
        let frames = game_frames(3);
        for (x, top, side, baseline) in [(130., 40usize, 820., 31.), (160., 100, 760., 61.)] {
            let mut game = game_content(3);
            game.kicker = "TURNS 160-230".into();
            let samples: &[u32] = if top == 100 {
                game.roster[0].death = Some(ClipDeath {
                    opponent: None,
                    turn: 2,
                    cause: "out-of-health".into(),
                    frame_index: Some(2),
                });
                &[15, 16, 60, 61]
            } else {
                &[0]
            };
            let mut changed = game.clone();
            changed.kicker = "Turns 1-2".into();
            changed.title = "long title ".repeat(20);
            let reference = |text: Option<&str>| {
                let mut expected = Canvas::with_dimensions(1080, 1080).unwrap();
                expected.panel(x, top as f32, side).unwrap();
                if let Some(text) = text {
                    let style = TextStyle::new(Font::Mono, 32., palette::pink()).tracking(0.06);
                    let line = expected.ellipsize(text, style, 960.);
                    draw_centered(&mut expected, &line, 1080., baseline);
                }
                expected.into_rgba()
            };
            let blank = reference(None);
            let normal = reference(Some("TURNS 160-230 · STANDARD"));
            let long = reference(Some(&format!("TURNS 1-2 · {}", "LONG TITLE ".repeat(20))));
            let end = top * 1080 * 4;
            for &sample in samples {
                let paint = |content: &GameCardContent| {
                    paint_scene(
                        VideoVariant::Square,
                        &VideoContent::Game(content.clone()),
                        11,
                        11,
                        Scene::Board {
                            sample,
                            board_frame_repeat: 8,
                            frame: &frames[2],
                            cleared: false,
                        },
                        Some(0),
                    )
                    .unwrap()
                };
                let original = paint(&game);
                let alternate = paint(&changed);
                let compare = |a: &[u8], b: &[u8], offset: usize| {
                    if let Some(i) = a.iter().zip(b).position(|(l, r)| l != r) {
                        let pixel = (offset + i) / 4;
                        panic!(
                            "sample {sample} differs at ({}, {})",
                            pixel % 1080,
                            pixel / 1080
                        );
                    }
                };
                assert!(original[..end] != blank[..end], "blank at sample {sample}");
                compare(&original[end..], &alternate[end..], end);
                if (16..=60).contains(&sample) {
                    compare(&original[..end], &alternate[..end], 0);
                } else {
                    compare(&original[..end], &normal[..end], 0);
                    compare(&alternate[..end], &long[..end], 0);
                    assert!(original[..end] != alternate[..end]);
                }
            }
        }
    }

    #[test]
    fn only_clear_videos_open_with_an_intro() {
        let frames = fixture_frames();
        for (plan, count) in [(FramePlan::full(), 45), (FramePlan::short(), 3)] {
            let scenes = scheduled_scenes(&frames, plan, 20, &fixture_content()).unwrap();
            assert!(matches!(scenes.first(), Some((Scene::Intro, n)) if *n == count));
            assert!(
                scenes
                    .iter()
                    .skip(1)
                    .all(|(scene, _)| !matches!(scene, Scene::Intro))
            );
            assert_eq!(
                scenes.iter().map(|(_, n)| *n).sum::<u32>(),
                plan.total_frames(26)
            );
        }
        let game = VideoContent::Game(game_content(26));
        let scenes = scheduled_scenes(&frames, FramePlan::short(), 25, &game).unwrap();
        assert!(
            scenes
                .iter()
                .all(|(scene, _)| !matches!(scene, Scene::Intro))
        );
    }

    #[test]
    fn timeline_matches_expanded_game_samples() {
        fn check(time: f64, index: usize) {
            let raw = index as f64 / f64::from(VIDEO_FPS);
            assert!((time - raw).abs() <= 0.0005);
            assert_eq!(time, (raw * 1000.0).round() / 1000.0);
        }
        let mut frames = game_frames(30);
        for (frame, turn) in frames.iter_mut().zip(867..=896) {
            frame.turn = turn;
        }
        let mut game = game_content(30);
        for (snake, index) in game.roster.iter_mut().zip([29, 2]) {
            snake.death = Some(ClipDeath {
                opponent: None,
                turn: frames[index].turn,
                cause: "out-of-health".into(),
                frame_index: Some(index),
            });
        }
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let spec = fixture_game_spec(variant, game.clone(), &frames, FramePlan::game());
            let scenes = scheduled_scenes(
                spec.frames,
                spec.frame_plan,
                spec.clear_index,
                &spec.content,
            )
            .unwrap();
            assert!(
                scenes
                    .iter()
                    .filter(|(scene, _)| matches!(scene, Scene::Board { .. }))
                    .count()
                    > 30
            );
            assert!(
                matches!(scenes.first(), Some((Scene::Board { sample: 0, cleared: false, frame, .. }, _)) if frame.turn == 867)
            );
            let mut samples = Vec::new();
            for (scene, count) in scenes {
                let turn = match scene {
                    Scene::Intro => panic!("unexpected game intro"),
                    Scene::Board { frame, sample, .. } => {
                        assert_eq!(sample as usize, samples.len());
                        frame.turn
                    }
                    Scene::EndCard => -2,
                };
                samples.extend(std::iter::repeat_n(turn, count as usize));
            }
            let timeline = game_clip_timeline(
                crate::game_clips::GAME_CLIP_RENDER_VERSION,
                &frames,
                spec.frame_plan,
                game.clone(),
                &game.roster,
            )
            .unwrap();
            assert_eq!(timeline.fps, 30);
            assert_eq!(timeline.turns.len(), 30);
            for (entry, turn) in timeline.turns.iter().zip(867..=896) {
                assert_eq!(entry.turn, turn);
                let first = samples.iter().position(|&t| t == turn).unwrap();
                assert_eq!(first, 8 * (turn - 867) as usize);
                check(entry.start_s, first);
            }
            assert_eq!(timeline.turns[0].start_s, 0.0);
            assert!(
                serde_json::to_value(&timeline)
                    .unwrap()
                    .get("intro_end_s")
                    .is_none()
            );
            assert_eq!(
                samples.len(),
                spec.frame_plan.total_frames(frames.len()) as usize
            );
            let card = samples.iter().position(|&t| t == -2).unwrap();
            assert_eq!((card, samples.len()), (262, 337));
            check(timeline.end_card_start_s, card);
            check(timeline.duration_s, samples.len());
            assert_eq!(
                serde_json::to_value(timeline.eliminations).unwrap(),
                serde_json::json!([
                    {"snake_name":"Bluebird","turn":869,"t_s":0.533,"cause":"out-of-health"},
                    {"snake_name":"Rufus","turn":896,"t_s":7.733,"cause":"out-of-health"}
                ])
            );
        }
    }

    #[test]
    fn timeline_hold_and_simultaneous_deaths_after_gap() {
        let mut frames = game_frames(2);
        frames[0].turn = 1;
        frames[1].turn = 7;
        let mut game = game_content(2);
        let project = |frames: &[EngineGameFrame], game: &GameCardContent| {
            game_clip_timeline(
                crate::game_clips::GAME_CLIP_RENDER_VERSION,
                frames,
                FramePlan::game(),
                game.clone(),
                &game.roster,
            )
        };
        assert!(project(&[], &game).is_err());
        let one = project(&frames[..1], &game).unwrap();
        assert_eq!(one.turns.len(), 1);
        assert!(one.eliminations.is_empty());
        assert_eq!(
            (one.turns[0].start_s, one.end_card_start_s, one.duration_s),
            (0.0, 1.0, 3.5)
        );
        for snake in &mut game.roster {
            snake.death = Some(ClipDeath {
                opponent: None,
                turn: 5,
                cause: "hazard".into(),
                frame_index: Some(1),
            });
        }
        assert!(project(&frames[..1], &game).is_err());
        let timeline = project(&frames, &game).unwrap();
        assert_eq!(timeline.turns[1].turn, 7);
        assert_eq!(
            timeline
                .eliminations
                .iter()
                .map(|e| (e.snake_name.as_str(), e.turn, e.t_s))
                .collect::<Vec<_>>(),
            [("Rufus", 5, 0.267), ("Bluebird", 5, 0.267)]
        );
    }

    /// A1: a game clip is a faststart MP4 with the game plan's frame
    /// count (337 for 30 turns: 29×8 board + 30 hold + 75 end).
    #[test]
    fn game_clip_encodes_faststart_mp4() {
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let frames = game_frames(30);
            let spec = fixture_game_spec(variant, game_content(30), &frames, FramePlan::game());
            let bytes = encode_video(&spec).unwrap();
            let parsed = parse_mp4(&bytes);

            assert_eq!(parsed.ftyp_brand, "isom", "{variant:?}");
            assert_eq!(parsed.top_level.first().map(String::as_str), Some("ftyp"));
            let moov_at = parsed
                .top_level
                .iter()
                .position(|b| b == "moov")
                .expect("a moov box");
            let mdat_at = parsed
                .top_level
                .iter()
                .position(|b| b == "mdat")
                .expect("an mdat box");
            assert!(moov_at < mdat_at, "moov must precede mdat in {variant:?}");
            assert!(
                parsed.top_level.iter().filter(|b| *b == "mdat").count() == 1,
                "exactly one mdat"
            );

            assert_eq!(parsed.tracks.len(), 1, "one track only (no audio)");
            let track = &parsed.tracks[0];
            assert_eq!(track.hdlr, "vide");
            assert_eq!(
                (u32::from(track.width), u32::from(track.height)),
                variant.dimensions()
            );
            assert_eq!(track.length_size_minus_one, 3);

            let expected = FramePlan::game().total_frames(30);
            assert_eq!(expected, 337, "the plan arithmetic the PR cites");
            assert_eq!(track.sample_count, expected, "{variant:?}");
            // Each sample spans 100 movie ticks.
            assert_eq!(parsed.mvhd_timescale, 3000);
            assert_eq!(parsed.mvhd_duration, u64::from(expected) * 100);
            assert_eq!(track.stts.iter().map(|&(count, _)| count).sum::<u32>(), 337);
            assert!(track.stts.iter().all(|&(_, delta)| delta == 1));
            assert!(!track.stco.is_empty());
            assert!(!track.stsc.is_empty());

            // External well-formedness check on the spliced layout.
            let reader = std::io::Cursor::new(bytes.clone());
            let size = u64::try_from(bytes.len()).unwrap();
            let mp4 = mp4::Mp4Reader::read_header(reader, size).unwrap();
            assert_eq!(mp4.tracks().len(), 1);
            let t = mp4.tracks().get(&1).unwrap();
            assert_eq!(t.timescale(), 30);
            assert_eq!(
                (u32::from(t.width()), u32::from(t.height())),
                variant.dimensions()
            );
            assert_eq!(t.sample_count(), expected);
        }
    }

    /// A2: every sample decodes (the Annex-B round trip).
    #[test]
    fn game_clip_decodes_frame_by_frame() {
        use openh264::formats::YUVSource as _;

        let (vw, vh) = VideoVariant::Square.dimensions();
        let frames = game_frames(10);
        let spec = fixture_game_spec(
            VideoVariant::Square,
            game_content(10),
            &frames,
            FramePlan::short_game(),
        );
        let bytes = encode_video(&spec).unwrap();
        let parsed = parse_mp4(&bytes);
        let track = &parsed.tracks[0];
        assert_eq!(track.hdlr, "vide");
        assert!(!track.stsz_sizes.is_empty());

        // Rebuild the sample table the way a demuxer does.
        let samples = demux_samples(&bytes);

        let start_code = [0u8, 0, 0, 1];
        let mut params: Vec<u8> = Vec::new();
        params.extend_from_slice(&start_code);
        params.extend_from_slice(&track.sps);
        params.extend_from_slice(&start_code);
        params.extend_from_slice(&track.pps);
        let mut decoded = 0usize;
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        for (i, sample) in samples.iter().enumerate() {
            let mut packet = Vec::new();
            if i == 0 {
                packet.extend_from_slice(&params);
            }
            let mut at = 0usize;
            while at + 4 <= sample.len() {
                let len = be_u32(&sample[at..at + 4]) as usize;
                at += 4;
                packet.extend_from_slice(&start_code);
                packet.extend_from_slice(&sample[at..at + len]);
                at += len;
            }
            if let Some(yuv) = decoder.decode(&packet).unwrap() {
                assert_eq!(yuv.dimensions(), (vw as usize, vh as usize));
                decoded += 1;
            }
        }
        assert_eq!(decoded, track.sample_count as usize, "every sample decodes");
    }

    /// A3: the regression tripwire — the Clear arm still encodes the same
    /// faststart CONTAINER shape after the game extension (DEV-2870's own
    /// tests are the other half of the byte-stability guard). The payload
    /// oracle — decoded intro/hold/end content — is
    /// [`clear_scene_content_decodes_as_dev2870_paints_it`] below.
    #[test]
    fn clear_content_unchanged_by_game_extension() {
        let frames = fixture_frames();
        let spec = fixture_spec(
            VideoVariant::Square,
            fixture_content(),
            &frames,
            FramePlan::full(),
        );
        let bytes = encode_video(&spec).unwrap();
        let parsed = parse_mp4(&bytes);
        assert_eq!(parsed.ftyp_brand, "isom");
        let moov_at = parsed.top_level.iter().position(|b| b == "moov").unwrap();
        let mdat_at = parsed.top_level.iter().position(|b| b == "mdat").unwrap();
        assert!(moov_at < mdat_at);
        assert_eq!(parsed.tracks.len(), 1);
        let track = &parsed.tracks[0];
        assert_eq!(track.hdlr, "vide");
        assert_eq!(
            (u32::from(track.width), u32::from(track.height)),
            (1080, 1080)
        );
        assert_eq!(track.length_size_minus_one, 3);
        let expected = FramePlan::full().total_frames(26);
        assert_eq!(track.sample_count, expected);
        assert_eq!(parsed.mvhd_duration, u64::from(expected) * 100);
    }

    // ---- A3 payload: decoded-scene content oracles (PR review round 2) ----

    /// Expected Y/U/V of a colour, through the SAME RGBA→YUV conversion
    /// the encoder input uses (`YUVBuffer::from_rgba8_source`) on a solid
    /// 2x2 image — no hand-rolled colour math to drift.
    fn expected_yuv(color: [u8; 4]) -> (u8, u8, u8) {
        use openh264::formats::YUVSource as _;
        let data: Vec<u8> = std::iter::repeat_n(color, 4).flatten().collect();
        let buf = openh264::formats::YUVBuffer::from_rgba8_source(
            openh264::formats::RgbaSliceU8::new(&data, (2, 2)),
        );
        (buf.y()[0], buf.u()[0], buf.v()[0])
    }

    /// One decoded frame's owned planes: the decoder lends its buffers,
    /// so the frames a test keeps are copied out plane by plane (with
    /// the decoder's strides — they may be padded past the width).
    struct OwnedYuv {
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        y_stride: usize,
        u_stride: usize,
        v_stride: usize,
    }

    impl OwnedYuv {
        fn y_at(&self, x: usize, row: usize) -> u8 {
            self.y[row * self.y_stride + x]
        }
        fn u_at(&self, x: usize, row: usize) -> u8 {
            self.u[(row / 2) * self.u_stride + x / 2]
        }
        fn v_at(&self, x: usize, row: usize) -> u8 {
            self.v[(row / 2) * self.v_stride + x / 2]
        }
    }

    /// Demux the sample table the way a demuxer does (extracted from
    /// `game_clip_decodes_frame_by_frame`, which keeps using it).
    fn demux_samples(bytes: &[u8]) -> Vec<Vec<u8>> {
        let parsed = parse_mp4(bytes);
        let track = &parsed.tracks[0];
        let mut samples: Vec<Vec<u8>> = Vec::new();
        for (i, entry) in track.stsc.iter().enumerate() {
            let first = usize::try_from(entry.0).unwrap().max(1);
            let per_chunk = usize::try_from(entry.1).unwrap();
            let last = track
                .stsc
                .get(i + 1)
                .map_or(track.stco.len(), |next| (next.0 as usize).saturating_sub(1));
            for chunk in first..=last {
                let mut at = track.stco[chunk - 1] as usize;
                for _ in 0..per_chunk {
                    let size = track.stsz_sizes[samples.len()] as usize;
                    samples.push(bytes[at..at + size].to_vec());
                    at += size;
                }
            }
        }
        assert_eq!(samples.len(), track.sample_count as usize);
        samples
    }

    /// Decode every sample in order (H.264 P-frames reference their
    /// predecessors — every packet is fed through the decoder), keeping
    /// owned copies of only the sample indices in `keep` (ascending).
    /// Every sample decodes to a picture: the same 1:1 contract
    /// `game_clip_decodes_frame_by_frame` asserts.
    fn decode_samples(bytes: &[u8], keep: &[usize]) -> Vec<OwnedYuv> {
        use openh264::formats::YUVSource as _;

        let parsed = parse_mp4(bytes);
        let track = &parsed.tracks[0];
        let samples = demux_samples(bytes);

        let start_code = [0u8, 0, 0, 1];
        let mut params: Vec<u8> = Vec::new();
        params.extend_from_slice(&start_code);
        params.extend_from_slice(&track.sps);
        params.extend_from_slice(&start_code);
        params.extend_from_slice(&track.pps);

        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let mut kept: Vec<OwnedYuv> = Vec::new();
        let mut decoded = 0usize;
        for (i, sample) in samples.iter().enumerate() {
            let mut packet = Vec::new();
            if i == 0 {
                packet.extend_from_slice(&params);
            }
            let mut at = 0usize;
            while at + 4 <= sample.len() {
                let len = be_u32(&sample[at..at + 4]) as usize;
                at += 4;
                packet.extend_from_slice(&start_code);
                packet.extend_from_slice(&sample[at..at + len]);
                at += len;
            }
            if let Some(yuv) = decoder.decode(&packet).unwrap() {
                if keep.contains(&decoded) {
                    let strides = yuv.strides();
                    kept.push(OwnedYuv {
                        y: yuv.y().to_vec(),
                        u: yuv.u().to_vec(),
                        v: yuv.v().to_vec(),
                        y_stride: strides.0,
                        u_stride: strides.1,
                        v_stride: strides.2,
                    });
                }
                decoded += 1;
            }
        }
        assert_eq!(decoded, samples.len(), "every sample decodes to a picture");
        assert_eq!(kept.len(), keep.len(), "every kept index produced a frame");
        kept
    }

    /// A pixel rectangle, half-open: x in [x0, x1), y in [y0, y1).
    struct Rect {
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
    }

    fn rect(x0: usize, y0: usize, x1: usize, y1: usize) -> Rect {
        Rect { x0, y0, x1, y1 }
    }

    fn region_pixels(region: &Rect) -> usize {
        (region.x1 - region.x0) * (region.y1 - region.y0)
    }

    /// Pixels within `tol_y` (luma) and `tol_uv` (each chroma plane) of
    /// an expected colour. The separate chroma bound is deliberate for
    /// the pill predicate: food's chroma (U 110) sits inside pink's
    /// (U 132) luma tolerance, so a pill-presence check must bound U
    /// more tightly than Y.
    fn pixels_within(
        frame: &OwnedYuv,
        region: &Rect,
        expected: (u8, u8, u8),
        tol_y: i32,
        tol_uv: i32,
    ) -> usize {
        let mut n = 0usize;
        for row in region.y0..region.y1 {
            for x in region.x0..region.x1 {
                let dy = (i32::from(frame.y_at(x, row)) - i32::from(expected.0)).abs();
                let du = (i32::from(frame.u_at(x, row)) - i32::from(expected.1)).abs();
                let dv = (i32::from(frame.v_at(x, row)) - i32::from(expected.2)).abs();
                if dy <= tol_y && du <= tol_uv && dv <= tol_uv {
                    n += 1;
                }
            }
        }
        n
    }

    /// Pixels whose luma is at least 100: every text colour the cards
    /// use (pink 125, ink 222, muted 143) against the paper card (32).
    /// Antialiased blends below ~60% stroke coverage fall out — only
    /// stroke cores count — so thresholds are set far below any
    /// plausible text render.
    fn bright_pixels(frame: &OwnedYuv, region: &Rect) -> usize {
        let mut n = 0usize;
        for row in region.y0..region.y1 {
            for x in region.x0..region.x1 {
                if frame.y_at(x, row) >= 100 {
                    n += 1;
                }
            }
        }
        n
    }

    /// A3's payload half (PR review round 2): decode the Clear intro,
    /// hold, and end scenes and pin their painted content against the
    /// DEV-2870 card — the background colour, every text line's band,
    /// and the CLEARED pill. The container-shape half is
    /// `clear_content_unchanged_by_game_extension`; DEV-2870's own tests
    /// are the third guard. The palette bytes and band geometry below
    /// ARE DEV-2870's (verified against the merge-base when the enum
    /// wrap landed); changing the Clear card's text, styling, or pill
    /// must update them deliberately.
    ///
    /// Tolerances are measured, not guessed: a standalone encode/decode
    /// probe at this crate's exact openh264 config (30 fps, 3 Mbps, one
    /// thread, no frame skip; the probe lives in the PR's review
    /// thread) shows flat fills decode with |dY| <= 1 and the pill's
    /// text-free fill with dY = dU = dV = 0, so 16/30 sit at 2x+ margin.
    /// Text strokes are asserted by COUNT (~10x under any plausible
    /// render), never by pixel equality.
    #[test]
    fn clear_scene_content_decodes_as_dev2870_paints_it() {
        // palette::paper() / palette::pink() in og/canvas.rs.
        let paper = expected_yuv([0x17, 0x11, 0x17, 0xFF]);
        let pink = expected_yuv([0xFF, 0x3D, 0x8A, 0xFF]);

        let frames = fixture_frames();
        let plan = FramePlan::short();
        let spec = fixture_spec(VideoVariant::Square, fixture_content(), &frames, plan);
        let bytes = encode_video(&spec).unwrap();

        // Scene sample indices, from encode_video's scene layout: the
        // intro first, the hold after `clear_index` board frames
        // (fixture_spec pins clear_index 20), the end card last.
        let clear_index = 20usize;
        let hold = plan.intro_frames as usize + clear_index * plan.board_frame_repeat as usize;
        let last = plan.total_frames(frames.len()) as usize - 1;
        let scenes = decode_samples(&bytes, &[0, hold, last]);
        let (intro, hold_frame, end_card) = (&scenes[0], &scenes[1], &scenes[2]);

        // -- intro: a paper card with kicker/title/tier/snake/wordmark --
        let corner = rect(10, 10, 190, 190);
        let within = pixels_within(intro, &corner, paper, 16, 16) as f64;
        assert!(
            within / region_pixels(&corner) as f64 >= 0.99,
            "the intro card's background is paper ({within})"
        );
        for (band, min) in [
            (rect(200, 300, 880, 360), 300),  // kicker (pink Mono 34)
            (rect(200, 410, 880, 540), 2000), // title (Display 88)
            (rect(200, 530, 880, 590), 200),  // tier (Mono 38)
            (rect(200, 600, 880, 660), 400),  // "Cleared by Video Snake"
            (rect(200, 840, 880, 940), 500),  // wordmark (cy 890, h 84)
        ] {
            let bright = bright_pixels(intro, &band);
            assert!(
                bright >= min,
                "intro band y {}..{} lost its text ({bright} bright pixels)",
                band.y0,
                band.y1
            );
        }

        // -- hold: the CLEARED pill, centred on the board's top edge
        // (292x80 at x 394 = 40 + (1000 - 292)/2, y 40) --
        // The text-free bottom strip: below the 44px text's baseline,
        // inside the 40px corner radii.
        let strip = rect(440, 102, 640, 114);
        let within = pixels_within(hold_frame, &strip, pink, 16, 16) as f64;
        assert!(
            within / region_pixels(&strip) as f64 >= 0.95,
            "the pill's text-free fill is pink ({within})"
        );
        // The whole pill minus its text: the fill dominates.
        let pill = rect(402, 48, 678, 112);
        let within = pixels_within(hold_frame, &pill, pink, 30, 16) as f64;
        assert!(
            within / region_pixels(&pill) as f64 >= 0.60,
            "the pill dominates its rect ({within})"
        );

        // -- end card: paper with reward/url/wordmark --
        let corner = rect(10, 10, 190, 90);
        let within = pixels_within(end_card, &corner, paper, 16, 16) as f64;
        assert!(
            within / region_pixels(&corner) as f64 >= 0.99,
            "the end card's background is paper ({within})"
        );
        for (band, min) in [
            (rect(200, 600, 880, 680), 400), // reward (Display 56)
            (rect(200, 690, 880, 770), 200), // url (Mono 36)
            (rect(200, 880, 880, 960), 500), // wordmark (cy 920, h 70)
        ] {
            let bright = bright_pixels(end_card, &band);
            assert!(
                bright >= min,
                "end card band y {}..{} lost its text ({bright} bright pixels)",
                band.y0,
                band.y1
            );
        }
    }

    /// The other half of the pill/content gate (PR review round 2): a
    /// game clip's hold frame is the BARE final board position — no
    /// CLEARED pill — and its end card carries only the wordmark and the
    /// game's URL, no reward line. These contrast assertions are what
    /// make the Clear test's pill and reward-line oracles meaningful: a
    /// dispatch regression painting the pill (or the reward band) for
    /// BOTH arms fails here.
    #[test]
    fn game_clip_hold_and_end_card_carry_no_clear_content() {
        let frames = game_frames(10);
        let plan = FramePlan::short_game();
        let spec = fixture_game_spec(VideoVariant::Square, game_content(10), &frames, plan);
        let bytes = encode_video(&spec).unwrap();

        // fixture_game_spec pins clear_index = frames.len() - 1 = 9; the
        // fixture's hold frame (turn 9) puts Rufus at a single cell
        // (board row 5), Bluebird off-board (col 15 > 10), and the food
        // at row 8 — so nothing but dark board fills the pill rect.
        let hold = plan.intro_frames as usize + 9 * plan.board_frame_repeat as usize;
        let last = plan.total_frames(frames.len()) as usize - 1;
        let scenes = decode_samples(&bytes, &[hold, last]);
        let (hold_frame, end_card) = (&scenes[0], &scenes[1]);

        let pink = expected_yuv([0xFF, 0x3D, 0x8A, 0xFF]);
        let pill = rect(402, 48, 678, 112);
        let within = pixels_within(hold_frame, &pill, pink, 30, 16) as f64;
        assert!(
            within / region_pixels(&pill) as f64 <= 0.01,
            "no pill on a game clip's hold frame ({within})"
        );

        // The game end card paints the wordmark (upper third) and the
        // URL only — the Clear end card's reward band is paper here.
        let reward_band = rect(200, 600, 880, 680);
        let bright = bright_pixels(end_card, &reward_band);
        assert!(
            bright <= 50,
            "no reward line on a game clip's end card ({bright} bright pixels)"
        );
    }

    /// A4: the plan-count arithmetic (105 / 337 / 1297 — the clamp
    /// sizing the PR cites).
    #[test]
    fn game_frame_plan_counts() {
        assert_eq!(FramePlan::game().total_frames(1), 105);
        assert_eq!(FramePlan::game().total_frames(30), 337);
        assert_eq!(FramePlan::game().total_frames(150), 1297);
    }

    /// A5: variant parsing round-trips.
    #[test]
    fn variant_from_key_round_trips() {
        assert_eq!(
            VideoVariant::from_key("square").unwrap(),
            VideoVariant::Square
        );
        assert_eq!(
            VideoVariant::from_key("vertical").unwrap(),
            VideoVariant::Vertical
        );
        assert!(VideoVariant::from_key("nope").is_err());
    }

    // ---- DEV-3052: board filter, replay roster, end-card URL fit ----

    /// The board filter, byte-exact on raw `paint_scene` output (no
    /// cell-to-pixel mapping, no codec): snakes eliminated at or
    /// before the window's first rendered turn (5) have no pixels;
    /// in-window eliminations keep the faded treatment.
    ///
    /// A (both variants, every frame): `Some(5)` paints byte-identically
    /// to the hand-filtered frame set painted with `None` — the filter
    /// drops exactly the pre-window snakes and nothing else (roster,
    /// geometry, and stack painting are unaffected by the parameter).
    /// The hand filter keeps the turn-8 death, so over-filtering fails
    /// A; a missed pre-window snake fails A too.
    /// B (turn 7): `Some(5)` differs from `None` — the pre-window bodies
    /// paint faded today, so filtering nothing fails B.
    /// E (turn 8): at `Some(5)`, the frame with the dying snake differs
    /// from the same frame without it — the in-window death still
    /// contributes (faded) pixels.
    #[test]
    fn game_clip_hides_pre_window_eliminated_snakes() {
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let frames = late_window_frames();
            let content = VideoContent::Game(late_window_content());
            let hand_filtered: Vec<EngineGameFrame> = frames
                .iter()
                .map(|f| {
                    let mut f = f.clone();
                    f.snakes
                        .retain(|s| !s.death.as_ref().is_some_and(|d| d.turn <= 5));
                    f
                })
                .collect();
            for (raw, filtered) in frames.iter().zip(&hand_filtered) {
                let painted = paint_scene(
                    variant,
                    &content,
                    11,
                    11,
                    Scene::Board {
                        sample: 0,
                        board_frame_repeat: 8,
                        frame: raw,
                        cleared: false,
                    },
                    Some(5),
                )
                .unwrap();
                let filtered_out = paint_scene(
                    variant,
                    &content,
                    11,
                    11,
                    Scene::Board {
                        sample: 0,
                        board_frame_repeat: 8,
                        frame: filtered,
                        cleared: false,
                    },
                    None,
                )
                .unwrap();
                assert_eq!(
                    painted, filtered_out,
                    "{variant:?} turn {}: the filter must drop exactly the pre-window snakes",
                    raw.turn
                );
            }

            // B (negative contrast): turn 7 with the filter differs from
            // turn 7 without it — the pre-window faded bodies vanish.
            let unfiltered = paint_scene(
                variant,
                &content,
                11,
                11,
                Scene::Board {
                    sample: 0,
                    board_frame_repeat: 8,
                    frame: &frames[2],
                    cleared: false,
                },
                None,
            )
            .unwrap();
            let filtered = paint_scene(
                variant,
                &content,
                11,
                11,
                Scene::Board {
                    sample: 0,
                    board_frame_repeat: 8,
                    frame: &frames[2],
                    cleared: false,
                },
                Some(5),
            )
            .unwrap();
            assert_ne!(
                filtered, unfiltered,
                "{variant:?}: the pre-window bodies must vanish from the board"
            );

            // E (in-window elimination survives): turn 8's frame at
            // Some(5) differs from the same frame with lost-neurons
            // removed. (The direct Some/None contrast on this frame
            // would differ via the pre-window snakes anyway — hence the
            // snake-removed contrast.)
            let mut no_lost = frames[3].clone();
            no_lost.snakes.retain(|s| s.id != "lost-neurons");
            let with_dying = paint_scene(
                variant,
                &content,
                11,
                11,
                Scene::Board {
                    sample: 0,
                    board_frame_repeat: 8,
                    frame: &frames[3],
                    cleared: false,
                },
                Some(5),
            )
            .unwrap();
            let without_dying = paint_scene(
                variant,
                &content,
                11,
                11,
                Scene::Board {
                    sample: 0,
                    board_frame_repeat: 8,
                    frame: &no_lost,
                    cleared: false,
                },
                Some(5),
            )
            .unwrap();
            assert_ne!(
                with_dying, without_dying,
                "{variant:?}: an in-window elimination keeps its faded pixels"
            );
        }
    }

    /// The end card's game URL fits without an ellipsis on BOTH
    /// variants (the vertical end card had the identical truncation:
    /// the shared `paint_game_end_card` used the 920 px margin). Line
    /// oracle through `Line`'s public fields, plus a decoded
    /// bright-pixel smoke over the URL band.
    #[test]
    fn game_clip_end_card_url_fits_without_ellipsis() {
        let url = "arena.battlesnake.com/games/c984f594-1c4f-4483-a277-55c7bcf498ee";
        assert_eq!(url.len(), 64, "the game URL is always 64 mono chars");

        // Line oracle: at the end card's new 960 px margin the full URL
        // fits — the fit_line result equals the full text shaped at the
        // same style, the 24 px floor is respected, and the rescale
        // lands at exactly 25.0 px (the replay stack's shipped size).
        let canvas = Canvas::with_dimensions(1080, 1080).unwrap();
        let style = TextStyle::new(Font::Mono, 36.0, palette::muted());
        let line = canvas.fit_line(url, style, 960.0, 24.0);
        let full = canvas.shape(url, line.style);
        assert!(
            (full.width - line.width).abs() < 0.5,
            "no ellipsis: the line is the full URL ({} vs {})",
            line.width,
            full.width
        );
        assert!(line.width <= 960.0 + 0.5);
        assert!(line.style.size >= 24.0, "the floor is respected");

        // The old bug, documented: at the old 920 px margin the 24 px
        // floor overflows by 1.6 px and fit_line ellipsizes (strictly
        // narrower than the full text at the same style).
        let tight = canvas.fit_line(url, style, 920.0, 24.0);
        let tight_full = canvas.shape(url, tight.style);
        assert!(
            (tight_full.width - tight.width).abs() > 0.5,
            "the old margin ellipsized ({} vs {})",
            tight.width,
            tight_full.width
        );

        // Pixel smoke (decoded, both variants): the URL band paints.
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let frames = game_frames(6);
            let content = game_content(6);
            assert_eq!(content.url, url);
            let plan = FramePlan::short_game();
            let spec = fixture_game_spec(variant, content, &frames, plan);
            let bytes = encode_video(&spec).unwrap();
            let last = plan.total_frames(frames.len()) as usize - 1;
            let scenes = decode_samples(&bytes, &[last]);
            let end_card = &scenes[0];
            // end_url_y: 750 (square) / 1450 (vertical).
            let band = match variant {
                VideoVariant::Square => rect(40, 700, 1040, 780),
                VideoVariant::Vertical => rect(40, 1400, 1040, 1480),
            };
            let bright = bright_pixels(end_card, &band);
            assert!(
                bright >= 150,
                "{variant:?}: the end-card URL band must paint ({bright} bright pixels)"
            );
        }
    }

    fn health_scene(
        variant: VideoVariant,
        game: &GameCardContent,
        frame: &EngineGameFrame,
        sample: u32,
        first: i32,
    ) -> Vec<u8> {
        paint_scene(
            variant,
            &VideoContent::Game(game.clone()),
            11,
            11,
            Scene::Board {
                frame,
                cleared: false,
                sample,
                board_frame_repeat: 8,
            },
            Some(first),
        )
        .unwrap()
    }

    fn draw_expected_health_row(
        expected: &mut Canvas,
        snake: &RosterSnake,
        reading: Option<i32>,
        right: f32,
        y: f32,
    ) {
        if let Some(value) = reading {
            let color = roster_name_color(snake.color);
            let name =
                expected.ellipsize(&snake.name, TextStyle::new(Font::Strong, 40., color), 644.);
            assert!(right <= 1000.);
            expected.draw(&name, right - 276. - name.width, y);
            let (font, fill) = match value {
                0..=15 => (Font::Display, crate::og::canvas::rgb(255, 69, 69)),
                _ => (Font::Mono, color),
            };
            expected.rect(
                right - 256.,
                y - 20.,
                160.,
                12.,
                with_alpha(palette::ink(), 0.2),
            );
            if value > 0 {
                expected.rect(
                    right - 256.,
                    y - 20.,
                    (value * 160) as f32 / 100.,
                    12.,
                    fill,
                );
            }
            let digits = expected.shape(
                &value.to_string(),
                TextStyle::new(font, 38., palette::ink()),
            );
            expected.draw(&digits, right - digits.width, y);
        } else {
            draw_game_roster_line(expected, snake, 1080., y, 920., 40., Some(0));
        }
    }

    fn check_health_rows(
        actual: &[u8],
        variant: VideoVariant,
        game: &GameCardContent,
        readings: &[Option<i32>],
    ) {
        assert_eq!(game.roster.len(), readings.len());
        let (width, height) = variant.dimensions();
        let mut expected = Canvas::with_dimensions(width, height).unwrap();
        let layout = variant.layout();
        // The panel glow extends into the roster, including behind translucent
        // tracks and glyph edges. Timed deaths use a smaller square panel.
        let timed = game
            .roster
            .iter()
            .any(|s| s.death.as_ref().is_some_and(|d| d.frame_index.is_some()));
        let (x, y, side) = if variant == VideoVariant::Square && timed {
            (160., 100., 760.)
        } else {
            (
                layout.game_board_x,
                layout.game_board_y,
                layout.game_board_side,
            )
        };
        expected.panel(x, y, side).unwrap();

        let style = TextStyle::new(Font::Strong, 40., palette::ink());
        let widest = game
            .roster
            .iter()
            .filter(|s| s.id.as_deref().is_some_and(|id| !id.is_empty()))
            .filter(|s| s.death.as_ref().is_none_or(|d| d.frame_index.is_some()))
            .map(|s| expected.ellipsize(&s.name, style, 644.).width)
            .fold(0., f32::max);
        let right = (1080. + widest + 276.) / 2.;
        let top = layout.game_roster_y as usize - 34;
        for (index, (snake, &reading)) in game.roster.iter().zip(readings).enumerate() {
            let baseline = layout.game_roster_y + 44. * index as f32;
            draw_expected_health_row(&mut expected, snake, reading, right, baseline);
        }
        // The fifth (ellipsis) row ends just beyond the square canvas.
        let bottom = (top + 44 * readings.len()).min(height as usize);
        let stride = width as usize * 4;
        let band = top * stride..bottom * stride;
        let reference = expected.into_rgba();
        if let Some(byte) = actual[band.clone()]
            .iter()
            .zip(&reference[band])
            .position(|(a, b)| a != b)
        {
            let row = byte / stride / 44;
            panic!(
                "{variant:?} row {row} expected {:?}, mismatch at x={} y={}",
                readings[row],
                byte % stride / 4,
                top + byte / stride
            );
        }
    }

    #[test]
    fn replay_health_tracks_ids_warning_digits_and_refills() {
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let game = game_content(2);
            let mut frames = game_frames(2);
            for frame in &mut frames {
                frame.snakes.reverse();
                frame.snakes[0].health = 50;
            }
            let original = health_scene(variant, &game, &frames[0], 0, 0);
            let y = variant.layout().game_roster_y as usize;
            let row = (y - 34) * 4320..(y + 10) * 4320;
            for health in [16, 15, 1, 0, -1, 101, 100] {
                frames[0].snakes[1].health = health;
                let image = health_scene(variant, &game, &frames[0], 0, 0);
                check_health_rows(
                    &image,
                    variant,
                    &game,
                    &[Some(health.clamp(0, 100)), Some(50)],
                );
                assert!(original[..row.start] == image[..row.start]);
                assert!(original[row.end..] == image[row.end..]);
                assert_eq!(original[row.clone()] == image[row.clone()], health >= 100);
            }
            frames[0].snakes[1].health = 15;
            let low = health_scene(variant, &game, &frames[0], 0, 0);
            assert!(
                low[row.clone()] == health_scene(variant, &game, &frames[0], 7, 0)[row.clone()]
            );
            let refill = health_scene(variant, &game, &frames[1], 8, 0);
            assert!(refill[row.clone()] == original[row]);
        }
    }

    #[test]
    fn replay_health_columns_align_and_survive_the_widest_snakes_death() {
        let mut game = late_window_content();
        game.roster[0].name = "Z".into();
        game.roster[1].death = Some(ClipDeath {
            opponent: None,
            cause: String::new(),
            turn: 8,
            frame_index: Some(3),
        });
        game.roster[2].name = "Already out before the window".into();
        let mut frames = late_window_frames();
        frames[2].snakes[0].health = 15;
        frames[2].snakes[1].health = 15;
        frames[3].snakes[0].health = 15;

        // Identical warning values let us compare the first red fill pixel
        // and the last bright digit pixel without relying on font metrics.
        let edges = |image: &[u8], baseline: usize| {
            let (pixels, tail) = image.as_chunks::<4>();
            assert!(tail.is_empty());
            let (rows, tail) = pixels.as_chunks::<1080>();
            assert!(tail.is_empty());
            let track = rows[baseline - 14]
                .iter()
                .position(|p| p[..3] == [255, 69, 69])
                .unwrap();
            let digit = rows[baseline - 30..baseline]
                .iter()
                .filter_map(|row| row.iter().rposition(|p| p[..3].iter().all(|&c| c > 200)))
                .max()
                .unwrap();
            (track, digit)
        };
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let y = variant.layout().game_roster_y as usize;
            let before = health_scene(variant, &game, &frames[2], 23, 5);
            let after = health_scene(variant, &game, &frames[3], 24, 5);
            assert_eq!(edges(&before, y), edges(&before, y + 44), "{variant:?}");
            assert_eq!(edges(&before, y), edges(&after, y), "{variant:?}");
            check_health_rows(&before, variant, &game, &[Some(15), Some(15), None, None]);
            check_health_rows(&after, variant, &game, &[Some(15), None, None, None]);
        }
    }

    #[test]
    fn replay_health_stops_at_death_even_on_retained_bodies() {
        let mut game = late_window_content();
        game.roster[1].death = Some(ClipDeath {
            opponent: None,
            cause: String::new(),
            turn: 8,
            frame_index: Some(3),
        });
        let mut frames = late_window_frames();
        // Turn 7 already carries turn 8's death. clip_board_frame must clear
        // that future death so the meter stays visible through sample 23.
        frames[2].snakes[1].death = frames[3].snakes[1].death.clone();
        frames[2].snakes[1].health = 1;
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            for sample in [23, 24, 31, 40] {
                let image = health_scene(variant, &game, &frames[sample as usize / 8], sample, 5);
                check_health_rows(
                    &image,
                    variant,
                    &game,
                    &[Some(100), (sample < 24).then_some(1), None, None],
                );
            }
            // With no roster death for LostNeurons, only the retained body's
            // death in the frame can suppress its meter. The name stays.
            let untimed = late_window_content();
            let image = health_scene(variant, &untimed, &frames[3], 24, 5);
            check_health_rows(&image, variant, &untimed, &[Some(100), None, None, None]);
        }
    }

    #[test]
    fn replay_health_bounds_long_names_and_skips_unknown_ids() {
        let mut game = game_content(2);
        let frame = game_frame(0);
        game.roster[0].name = "Rufus".repeat(40);
        for id in [None, Some(String::new()), Some("unknown".into())] {
            game.roster[1].id = id;
            for variant in [VideoVariant::Square, VideoVariant::Vertical] {
                let image = health_scene(variant, &game, &frame, 0, 0);
                check_health_rows(&image, variant, &game, &[Some(100), None]);
            }
        }
        game.roster.resize(4, game.roster[1].clone());
        game.roster.push(RosterSnake {
            name: "…".into(),
            color: palette::muted(),
            id: None,
            death: None,
        });
        let image = health_scene(VideoVariant::Square, &game, &frame, 0, 0);
        check_health_rows(
            &image,
            VideoVariant::Square,
            &game,
            &[Some(100), None, None, None, None],
        );
    }

    /// The roster renders on the replay frames of BOTH variants
    /// (square: footer band under the shrunk board; vertical: header
    /// band above the board) from the opening sample, and the out marker
    /// paints (differential). Container sanity: the short plan over 6
    /// frames is 18 samples.
    #[test]
    fn game_clip_roster_renders_on_opening_and_mid_replay() {
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let frames = late_window_frames();
            let content = late_window_content();
            let plan = FramePlan::short_game();
            let spec = fixture_game_spec(variant, content, &frames, plan);
            let bytes = encode_video(&spec).unwrap();
            let parsed = parse_mp4(&bytes);
            assert_eq!(parsed.tracks[0].sample_count, 18, "{variant:?}");
            let mid = 2 * plan.board_frame_repeat as usize;
            let scenes = decode_samples(&bytes, &[0, mid]);

            // Replay bands: square footer (baselines 900–1032), vertical
            // header (baselines 310–442; the game replay stack paints no
            // tier line, so nothing else lands in the band).
            let (band, min) = match variant {
                VideoVariant::Square => (rect(40, 865, 1040, 1050), 300),
                VideoVariant::Vertical => (rect(40, 280, 1040, 455), 300),
            };
            for (frame, sample) in scenes.iter().zip([0, mid]) {
                let bright = bright_pixels(frame, &band);
                assert!(
                    bright >= min,
                    "{variant:?} roster at sample {sample}: {bright} bright pixels"
                );
            }
        }

        // Out-marker differential: the dimming and cause suffix
        // change tired-snake’s line. Band presence plus this differential is the
        // CI-level proof; legibility is the post-deploy eyeball.
        let frames = late_window_frames();
        let content = VideoContent::Game(late_window_content());
        let marked = paint_scene(
            VideoVariant::Square,
            &content,
            11,
            11,
            Scene::Board {
                sample: 0,
                board_frame_repeat: 8,
                frame: &frames[2],
                cleared: false,
            },
            Some(5),
        )
        .unwrap();
        let mut unmarked_content = late_window_content();
        for snake in &mut unmarked_content.roster {
            if snake.name == "tired-snake" {
                snake.death = None;
            }
        }
        let plain = paint_scene(
            VideoVariant::Square,
            &VideoContent::Game(unmarked_content),
            11,
            11,
            Scene::Board {
                sample: 0,
                board_frame_repeat: 8,
                frame: &frames[2],
                cleared: false,
            },
            Some(5),
        )
        .unwrap();
        assert_ne!(marked, plain, "the out marker must render");
    }

    /// The square game board shrinks to make room for the roster
    /// footer — a raw `paint_scene` geometry pin (exact bytes, no
    /// codec, no cell mapping). The board panel's glow (side × 0.62
    /// centred on the panel) sets the painted extent: the game
    /// geometry (130, 40, 820) reaches ≈ 1048; the clear/old geometry
    /// (40, 40, 1000) reaches 1160, clamped to the canvas edge 1079.
    /// Every row in 100..800 is scanned (single-row sampling is the
    /// classic false-green); the roster footer (y ≥ 872) stays outside
    /// the scan. If the panel glow math ever changes, this test and
    /// the Layout both need a look.
    #[test]
    fn game_clip_square_board_shrinks_for_the_roster_footer() {
        let frames = late_window_frames();
        let content = VideoContent::Game(late_window_content());
        let painted = paint_scene(
            VideoVariant::Square,
            &content,
            11,
            11,
            Scene::Board {
                sample: 0,
                board_frame_repeat: 8,
                frame: &frames[2],
                cleared: false,
            },
            Some(5),
        )
        .unwrap();
        let blank = Canvas::with_dimensions(1080, 1080).unwrap().into_rgba();
        assert_eq!(painted.len(), blank.len(), "same 1080×1080 RGBA");

        let w = 1080usize;
        let mut rightmost = 0usize;
        for row in 100..800 {
            let base = row * w * 4;
            for x in (0..w).rev() {
                let at = base + x * 4;
                if painted[at..at + 4] != blank[at..at + 4] {
                    rightmost = rightmost.max(x);
                    break;
                }
            }
        }
        assert!(
            rightmost < 1060,
            "the shrunk board's painted extent must end before 1060 ({rightmost})"
        );
        assert!(
            rightmost > 940,
            "the board panel itself must still paint past 940 ({rightmost})"
        );
    }

    // ---- DEV-3066: distinguishable snake colours ----

    #[test]
    fn cie76_matches_the_calibration_pairs() {
        // Pins the Lab conversion against the measured calibration:
        // a wrong matrix or threshold semantics fails HERE, not in
        // the resolver tests.
        let cases = [
            ("#1f6feb", "#0066cc", 13.1),
            ("#a1e5ff", "#d0c4b1", 35.2),
            ("#10b981", "#1c7ed6", 92.0),
            ("#1c7ed6", "#a1e5ff", 52.7),
        ];
        for (a, b, expected) in cases {
            let got = delta_e(
                crate::og::canvas::snake_color(a),
                crate::og::canvas::snake_color(b),
            );
            assert!(
                (got - expected).abs() <= 0.5,
                "delta_e({a}, {b}) = {got}, expected ≈ {expected}"
            );
        }
    }

    #[test]
    fn video_snake_colors_splits_the_prod_duel_blues() {
        let input = [
            crate::og::canvas::snake_color("#1f6feb"),
            crate::og::canvas::snake_color("#0066cc"),
        ];
        let out = video_snake_colors(&input);
        assert_eq!(out[0], input[0]);
        assert_ne!(out[1], input[1]);
        assert!(
            delta_e(out[0], out[1]) >= NEAR_DUPLICATE_DELTA_E,
            "the split pair must be at or above the threshold ({})",
            delta_e(out[0], out[1])
        );
    }

    #[test]
    fn video_snake_colors_keeps_the_reference_quartet() {
        // The 2f764ee7 reference game's four colours — the closest
        // pair (#a1e5ff/#d0c4b1) is ΔE 35.2, comfortably above the
        // threshold; none of them should change.
        let input: Vec<_> = ["#10b981", "#1c7ed6", "#a1e5ff", "#d0c4b1"]
            .iter()
            .map(|h| crate::og::canvas::snake_color(h))
            .collect();
        assert_eq!(video_snake_colors(&input), input);
    }

    #[test]
    fn video_snake_colors_is_deterministic_and_keeps_the_first_snake() {
        let duel: Vec<_> = ["#1f6feb", "#0066cc"]
            .iter()
            .map(|h| crate::og::canvas::snake_color(h))
            .collect();
        let four_blues: Vec<_> = ["#1f6feb", "#0066cc", "#274ecc", "#0b5fce"]
            .iter()
            .map(|h| crate::og::canvas::snake_color(h))
            .collect();
        for input in [duel.clone(), four_blues.clone()] {
            assert_eq!(video_snake_colors(&input), video_snake_colors(&input));
            assert_eq!(video_snake_colors(&input)[0], input[0]);
        }
        // Four near-duplicate blues resolve to four distinct colours:
        // every pairwise distance at or above the threshold.
        let out = video_snake_colors(&four_blues);
        for (i, &a) in out.iter().enumerate() {
            for (j, &b) in out.iter().enumerate().skip(i + 1) {
                assert!(
                    delta_e(a, b) >= NEAR_DUPLICATE_DELTA_E,
                    "pair {i}/{j} below the threshold"
                );
            }
        }
    }

    #[test]
    fn video_snake_colors_replaces_exact_duplicates() {
        let input = [
            crate::og::canvas::snake_color("#ff0000"),
            crate::og::canvas::snake_color("#ff0000"),
        ];
        let out = video_snake_colors(&input);
        assert_eq!(out[0], input[0]);
        assert_ne!(out[1], input[1]);
        assert!(delta_e(out[0], out[1]) >= NEAR_DUPLICATE_DELTA_E);
    }

    #[test]
    fn video_snake_colors_handles_empty_and_single_snakes() {
        assert!(video_snake_colors(&[]).is_empty());
        let single = [crate::og::canvas::snake_color("#25272b")];
        assert_eq!(video_snake_colors(&single), single.to_vec());
    }

    #[test]
    fn fallback_palette_is_vivid_spread_and_readable() {
        // Deliberately ABOVE the 20 trigger threshold (see
        // FALLBACK_PALETTE_HEX's doc): two fallback-replaced snakes can
        // never be near-duplicates of each other, and no fallback ever
        // lands near the board's food colour.
        const FALLBACK_MIN_SPACING: f32 = 30.0;
        for hex in FALLBACK_PALETTE_HEX {
            let entry = crate::og::canvas::snake_color(hex);
            assert!(!crate::og::board::is_dark(entry), "{hex} is dark");
            assert!(
                wcag_contrast(entry, palette::paper()) >= 4.5,
                "{hex} is unreadable on the card"
            );
            assert!(
                delta_e(entry, palette::food()) >= FALLBACK_MIN_SPACING,
                "{hex} reads as a food cell on the board"
            );
        }
        let entries: Vec<_> = FALLBACK_PALETTE_HEX
            .iter()
            .map(|h| crate::og::canvas::snake_color(h))
            .collect();
        for (i, &a) in entries.iter().enumerate() {
            for (j, &b) in entries.iter().enumerate().skip(i + 1) {
                assert!(
                    delta_e(a, b) >= FALLBACK_MIN_SPACING,
                    "{} and {} are too close",
                    FALLBACK_PALETTE_HEX[i],
                    FALLBACK_PALETTE_HEX[j]
                );
            }
        }
    }

    #[test]
    fn dark_roster_names_reach_wcag_aa_on_the_card() {
        // 5.5, not the 4.5 AA floor: the fallback palette's codec
        // floor — the lifted names clear the same bar. Measured worst
        // case: #000000 → #919191 at 5.90:1.
        for hex in [
            "#25272b", "#000000", "#4a0000", "#00004a", "#3a1d5c", "#0000ff",
        ] {
            let lifted = roster_name_color(crate::og::canvas::snake_color(hex));
            assert!(
                wcag_contrast(lifted, palette::paper()) >= 5.5,
                "{hex} lifts below 5.5:1 on the card"
            );
        }
    }

    /// Non-dark but sub-AA names get the MINIMAL lift (DEV-3066 r3):
    /// `is_dark`'s gamma-luma threshold misses saturated mid/darks —
    /// #005000 is "non-dark" at 1.90:1 on paper. Each must reach AA
    /// while staying recognisably itself: the ΔE bound pins
    /// "minimal" — reusing the dark branch's Lab lift for these
    /// would move them ΔE 37–61.
    #[test]
    fn non_dark_roster_names_reach_wcag_aa_on_the_card() {
        for hex in [
            "#1f6feb", "#0066cc", "#005000", "#006400", "#b22222", "#8b4513", "#9932cc", "#696969",
        ] {
            let color = crate::og::canvas::snake_color(hex);
            assert!(
                !crate::og::board::is_dark(color),
                "{hex} is dark — the case no longer exercises branch (c)"
            );
            let lifted = roster_name_color(color);
            assert!(
                wcag_contrast(lifted, palette::paper()) >= NAME_MIN_CONTRAST,
                "{hex} lifts below AA on the card"
            );
            let shift = delta_e(lifted, color);
            assert!(
                shift <= 25.0,
                "{hex} moved ΔE {shift} — the lift is not minimal"
            );
        }
    }

    /// Names already at AA pass through untouched (DEV-3066 r3):
    /// branch (b) must not perturb readable colours — these three sit
    /// just above the bar (5.57 / 4.71 / 4.65:1), and every
    /// FALLBACK_PALETTE_HEX entry is a name the resolver can hand a
    /// snake, so it must stay byte-identical too.
    #[test]
    fn roster_names_already_at_aa_pass_through() {
        for hex in ["#ff3d8a", "#808080", "#ff0000"] {
            let color = crate::og::canvas::snake_color(hex);
            assert!(
                wcag_contrast(color, palette::paper()) >= NAME_MIN_CONTRAST,
                "{hex} is below AA — wrong fixture for this test"
            );
            assert_eq!(
                roster_name_color(color),
                color,
                "{hex} must pass through untouched"
            );
        }
        for hex in FALLBACK_PALETTE_HEX {
            let color = crate::og::canvas::snake_color(hex);
            assert_eq!(
                roster_name_color(color),
                color,
                "{hex} (a fallback replacement) must pass through untouched"
            );
        }
    }

    /// The lift must keep two board-distinct dark snakes' NAMES
    /// distinct too (DEV-3066 r2): the old 65% blend toward ink
    /// converged every dark hue on the same beige-gray — these three
    /// pairs landed at name ΔE 10.8 / 14.6 / 11.6, all below the
    /// near-duplicate threshold. The Lab lift keeps the hue apart
    /// (measured: 51.5 / 64.6 / 53.5).
    #[test]
    fn dark_roster_names_keep_their_hue_apart() {
        for (a, b) in [
            ("#25272b", "#4a0000"),
            ("#25272b", "#00004a"),
            ("#25272b", "#3a1d5c"),
        ] {
            let name_a = roster_name_color(crate::og::canvas::snake_color(a));
            let name_b = roster_name_color(crate::og::canvas::snake_color(b));
            let apart = delta_e(name_a, name_b);
            assert!(
                apart >= NEAR_DUPLICATE_DELTA_E,
                "names for {a} and {b} converge (ΔE {apart})"
            );
        }
    }

    /// `lab_to_srgb` inverts `srgb_to_lab` exactly — every channel
    /// round-trips to within one 8-bit step.
    #[test]
    fn lab_to_srgb_round_trips() {
        for hex in [
            "#000000", "#ffffff", "#25272b", "#4a0000", "#FFD43B", "#15AABF",
        ] {
            let color = crate::og::canvas::snake_color(hex);
            let (l, a, b) = srgb_to_lab(color);
            let back = lab_to_srgb(l, a, b);
            let orig = [color.red(), color.green(), color.blue()];
            for (&got, &want) in back.iter().zip(orig.iter()) {
                assert!(
                    (got - want).abs() <= 1.0 / 255.0,
                    "{hex}: {back:?} vs {orig:?}"
                );
            }
        }
    }

    /// DEV-3066, pixel-level: a dark snake's roster name paints bright
    /// pixels on the opening square replay footer (raw RGBA, no
    /// codec). Pre-fix the name renders ~#25272b over #171117 (max
    /// channel 43, avg ~40), so the >= 100 predicate counts ZERO
    /// pixels by construction; post-fix the tinted name renders
    /// ~#a2a5ac (avg ~166). A 44 px-strong name paints thousands of
    /// pixels, so the 150 floor tolerates anti-aliasing without
    /// approaching a false pass. The one-line roster isolates the
    /// band (no bright second line to pollute it); the bands sit
    /// below the title's ~502 descenders / the board panel's 860 and
    /// above the wordmark — the board glow reaching ~958 paints
    /// board-palette darks (avg <= 41), which the predicate ignores.
    #[test]
    fn dark_roster_name_paints_bright_pixels_on_opening_board() {
        let content = VideoContent::Game(GameCardContent {
            result: None,
            kicker: "TURNS 0-25".into(),
            title: "Standard".into(),
            roster: vec![RosterSnake {
                name: "Bwukinator".into(),
                color: crate::og::canvas::snake_color("#25272b"),
                id: Some("bwukinator".into()),
                death: None,
            }],
            url: "arena.battlesnake.com/games/50b4aa61".into(),
        });
        let bright = |painted: &[u8], y0: usize, y1: usize| {
            let w = 1080usize;
            let mut count = 0usize;
            for row in y0..y1 {
                let base = row * w * 4;
                for x in 40..1040 {
                    let at = base + x * 4;
                    let (r, g, b) = (painted[at], painted[at + 1], painted[at + 2]);
                    if (u32::from(r) + u32::from(g) + u32::from(b)) / 3 >= 100 {
                        count += 1;
                    }
                }
            }
            count
        };

        let frames = game_frames(3);
        let replay = paint_scene(
            VideoVariant::Square,
            &content,
            11,
            11,
            Scene::Board {
                sample: 0,
                board_frame_repeat: 8,
                frame: &frames[0],
                cleared: false,
            },
            Some(0),
        )
        .unwrap();
        let replay_bright = bright(&replay, 865, 950);
        assert!(
            replay_bright >= 150,
            "the tinted name must paint bright pixels on the replay footer ({replay_bright})"
        );
    }

    /// The Clear-side dispatch guard, byte-exact: a Clear Board scene
    /// paints through the OLD geometry with the frame verbatim (the
    /// `None` path of `clip_board_frame` borrows, never filters) —
    /// equal to a hand-painted reconstruction of the pre-DEV-3052
    /// Board arm. If the content match arms ever route Clear through
    /// the game geometry, the bytes differ. (The DEV-2870 decode tests
    /// are the other half of the guard.)
    #[test]
    fn clear_board_scene_bytes_unchanged_by_game_geometry() {
        let frames = fixture_frames();
        let content = fixture_content();
        let painted = paint_scene(
            VideoVariant::Square,
            &content,
            11,
            11,
            Scene::Board {
                sample: 0,
                board_frame_repeat: 8,
                frame: &frames[5],
                cleared: false,
            },
            None,
        )
        .unwrap();
        let mut canvas = Canvas::with_dimensions(1080, 1080).unwrap();
        let art = crate::routes::og::board(11, 11, Some(&frames[5]), true);
        let layout = VideoVariant::Square.layout();
        canvas.board(&art, layout.board_x, layout.board_y, layout.board_side);
        let reconstructed = canvas.into_rgba();
        assert_eq!(painted, reconstructed);
    }

    /// The render-thread priority proof (moved from clear_videos with
    /// the thread helpers): the dedicated thread runs at nice 19, and the
    /// CALLING thread's nice is unchanged before-vs-after.
    #[test]
    #[cfg(target_os = "linux")]
    fn render_thread_runs_at_nice_19_and_the_calling_thread_keeps_its_own() {
        let before = current_nice().unwrap();
        let nice = encode_on_low_priority_thread(|| Ok(current_nice()?)).unwrap();
        assert_eq!(nice, VIDEO_RENDER_NICE);
        let after = current_nice().unwrap();
        assert_eq!(before, after, "the calling thread's nice must be unchanged");
    }

    // ---- sample renders for review (manual, --ignored) ----

    fn write_sample(variant: VideoVariant, content: VideoContent, filename: &str) {
        let dir = std::env::var("ARENA_VIDEO_SAMPLES_DIR")
            .expect("set ARENA_VIDEO_SAMPLES_DIR to the output directory");
        let frames = fixture_frames();
        let spec = fixture_spec(variant, content, &frames, FramePlan::full());
        let started = std::time::Instant::now();
        let bytes = encode_video(&spec).unwrap();
        // It parses as a faststart MP4 before it lands anywhere.
        let parsed = parse_mp4(&bytes);
        assert_eq!(parsed.top_level.first().map(String::as_str), Some("ftyp"));
        let moov_at = parsed.top_level.iter().position(|b| b == "moov").unwrap();
        let mdat_at = parsed.top_level.iter().position(|b| b == "mdat").unwrap();
        assert!(moov_at < mdat_at);
        let path = std::path::Path::new(&dir).join(filename);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        println!(
            "{filename}: {} bytes, {} frames, {:?}",
            bytes.len(),
            parsed.tracks[0].sample_count,
            started.elapsed()
        );
    }

    #[test]
    #[ignore = "manual: writes a sample MP4 for review; set ARENA_VIDEO_SAMPLES_DIR and run with --ignored"]
    fn render_sample_video_square() {
        write_sample(VideoVariant::Square, fixture_content(), "sample-square.mp4");
    }

    #[test]
    #[ignore = "manual: writes a sample MP4 for review; set ARENA_VIDEO_SAMPLES_DIR and run with --ignored"]
    fn render_sample_video_vertical() {
        write_sample(
            VideoVariant::Vertical,
            fixture_content(),
            "sample-vertical.mp4",
        );
    }

    #[test]
    #[ignore = "manual: writes a sample MP4 for review; set ARENA_VIDEO_SAMPLES_DIR and run with --ignored"]
    fn render_sample_video_rewardless() {
        write_sample(
            VideoVariant::Square,
            fixture_content_rewardless(),
            "sample-square-rewardless.mp4",
        );
    }

    /// DEV-2886's sample game clips — the 30/150 pair is the RSS+CPU
    /// measurement vehicle (one process per sample for honest numbers).
    fn write_game_sample(variant: VideoVariant, turns: usize, filename: &str) {
        let dir = std::env::var("ARENA_VIDEO_SAMPLES_DIR")
            .expect("set ARENA_VIDEO_SAMPLES_DIR to the output directory");
        let frames = game_frames(turns);
        let spec = fixture_game_spec(variant, game_content(turns), &frames, FramePlan::game());
        let started = std::time::Instant::now();
        let bytes = encode_video(&spec).unwrap();
        // It parses as a faststart MP4 before it lands anywhere.
        let parsed = parse_mp4(&bytes);
        assert_eq!(parsed.top_level.first().map(String::as_str), Some("ftyp"));
        let moov_at = parsed.top_level.iter().position(|b| b == "moov").unwrap();
        let mdat_at = parsed.top_level.iter().position(|b| b == "mdat").unwrap();
        assert!(moov_at < mdat_at);
        let path = std::path::Path::new(&dir).join(filename);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        println!(
            "{filename}: {} bytes, {} frames, {:?}",
            bytes.len(),
            parsed.tracks[0].sample_count,
            started.elapsed()
        );
    }

    #[test]
    #[ignore = "manual: writes a sample MP4 for review; set ARENA_VIDEO_SAMPLES_DIR and run with --ignored"]
    fn render_sample_game_clip_30_square() {
        write_game_sample(VideoVariant::Square, 30, "sample-game-30-square.mp4");
    }

    #[test]
    #[ignore = "manual: writes a sample MP4 for review; set ARENA_VIDEO_SAMPLES_DIR and run with --ignored"]
    fn render_sample_game_clip_30_vertical() {
        write_game_sample(VideoVariant::Vertical, 30, "sample-game-30-vertical.mp4");
    }

    #[test]
    #[ignore = "manual: writes a sample MP4 for review; set ARENA_VIDEO_SAMPLES_DIR and run with --ignored"]
    fn render_sample_game_clip_150_square() {
        write_game_sample(VideoVariant::Square, 150, "sample-game-150-square.mp4");
    }

    /// DEV-3052's late-window sample: the prod game's shape (four
    /// snakes, two pre-window eliminations marked out) as a fixture
    /// render.
    fn write_late_window_sample(variant: VideoVariant, filename: &str) {
        let dir = std::env::var("ARENA_VIDEO_SAMPLES_DIR")
            .expect("set ARENA_VIDEO_SAMPLES_DIR to the output directory");
        let frames = late_window_frames();
        let spec = fixture_game_spec(variant, late_window_content(), &frames, FramePlan::game());
        let started = std::time::Instant::now();
        let bytes = encode_video(&spec).unwrap();
        // It parses as a faststart MP4 before it lands anywhere.
        let parsed = parse_mp4(&bytes);
        assert_eq!(parsed.top_level.first().map(String::as_str), Some("ftyp"));
        let moov_at = parsed.top_level.iter().position(|b| b == "moov").unwrap();
        let mdat_at = parsed.top_level.iter().position(|b| b == "mdat").unwrap();
        assert!(moov_at < mdat_at);
        let path = std::path::Path::new(&dir).join(filename);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        println!(
            "{filename}: {} bytes, {} frames, {:?}",
            bytes.len(),
            parsed.tracks[0].sample_count,
            started.elapsed()
        );
    }

    #[test]
    #[ignore = "manual: writes a sample MP4 for review; set ARENA_VIDEO_SAMPLES_DIR and run with --ignored"]
    fn render_sample_game_clip_late_window_square() {
        write_late_window_sample(VideoVariant::Square, "sample-game-late-window-square.mp4");
    }

    /// Keep both fills warning red so the weight change has to stand on its own.
    #[test]
    #[ignore = "clip evidence: writes both MP4s to ARENA_VIDEO_SAMPLES_DIR"]
    fn render_red_health_samples() {
        const RED: &str = "#FF4545";
        let dir = std::env::var("ARENA_VIDEO_SAMPLES_DIR").expect("set ARENA_VIDEO_SAMPLES_DIR");
        let mut game = game_content(2);
        game.roster[0].color = crate::og::canvas::snake_color(RED);
        assert_eq!(
            roster_name_color(game.roster[0].color),
            crate::og::canvas::rgb(255, 69, 69)
        );
        let mut frames = game_frames(2);
        for (frame, health) in frames.iter_mut().zip([16, 15]) {
            frame.snakes[0].color = Some(RED.into());
            frame.snakes[0].health = health;
        }
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let spec = fixture_game_spec(variant, game.clone(), &frames, FramePlan::game());
            let path = std::path::Path::new(&dir).join(format!("rufus-{}.mp4", variant.key()));
            std::fs::write(path, encode_video(&spec).unwrap()).unwrap();
        }
    }

    /// Render a public board API slice for the clip evidence workflow.
    #[test]
    #[ignore = "manual: renders the prod window; needs ARENA_PROD_WINDOW_FRAMES + ARENA_VIDEO_SAMPLES_DIR"]
    fn render_prod_window_samples() {
        let dir = std::env::var("ARENA_VIDEO_SAMPLES_DIR").expect("set ARENA_VIDEO_SAMPLES_DIR");
        let frames_path =
            std::env::var("ARENA_PROD_WINDOW_FRAMES").expect("set ARENA_PROD_WINDOW_FRAMES");
        let raw = std::fs::read_to_string(&frames_path).unwrap();
        let mut frames: Vec<EngineGameFrame> = serde_json::from_str(&raw).unwrap();
        let env = |key: &str| std::env::var(key).unwrap();
        let kind = env("ARENA_GAME_TYPE")
            .parse::<crate::models::game::GameType>()
            .unwrap();
        assert_eq!(env("ARENA_GAME_TITLE"), kind.as_str());
        let first = frames[0].turn;
        let roster = crate::game_clips::resolve_clip_colors(&[], &mut frames, first);
        let last = frames.last().unwrap();
        let content = GameCardContent {
            result: crate::game_clips::clip_result(
                &kind,
                Some(env("ARENA_LAST_TURN").parse().unwrap()),
                last,
                &roster,
            ),
            kicker: format!("TURNS {first}-{}", last.turn),
            title: env("ARENA_GAME_TITLE"),
            roster,
            url: format!("arena.battlesnake.com/games/{}", env("ARENA_GAME_ID")),
        };
        for (variant, name) in [
            (VideoVariant::Square, "prod-window-square.mp4"),
            (VideoVariant::Vertical, "prod-window-vertical.mp4"),
        ] {
            let mut spec = fixture_game_spec(variant, content.clone(), &frames, FramePlan::game());
            spec.board_width = env("ARENA_BOARD_WIDTH").parse().unwrap();
            spec.board_height = env("ARENA_BOARD_HEIGHT").parse().unwrap();
            let bytes = encode_video(&spec).unwrap();
            let parsed = parse_mp4(&bytes);
            assert!(parsed.top_level.first().map(String::as_str) == Some("ftyp"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(std::path::Path::new(&dir).join(name), &bytes).unwrap();
        }
    }

    #[test]
    fn invisible_opponent_paints_the_original_callout() {
        let render = |name: Option<&str>| {
            let mut canvas = Canvas::with_dimensions(1080, 1080).unwrap();
            let mut game = game_content(2);
            let color = game.roster[1].color;
            game.roster[0].death = Some(ClipDeath {
                turn: 1,
                frame_index: Some(1),
                cause: "head-collision".into(),
                opponent: name.map(|name| ClipOpponent {
                    name: name.into(),
                    color,
                }),
            });
            assert!(paint_callouts(
                &mut canvas,
                VideoVariant::Square,
                &[(&game.roster[0], Some(0))],
            ));
            canvas.into_rgba()
        };
        let fallback = render(None);
        assert!(fallback == render(Some("\x01\x02")));
        assert!(fallback != render(Some("Bluebird")));
    }

    #[test]
    fn collision_lines_fit_and_preserve_the_verb_and_opponent() {
        let canvas = Canvas::with_dimensions(1080, 1080).unwrap();
        let mut game = game_content(2);
        let mut opponent = ClipOpponent {
            name: String::new(),
            color: game.roster[1].color,
        };
        let victim = &mut game.roster[0];
        let head = "lost head-to-head to";
        for size in [54., 40.] {
            for (first, verb, last) in [
                ("NMC²", "ran into", "UwuTek"),
                ("NMC²", head, "Tensor Terror"),
                ("tired-snake", head, "LostNeurons"),
            ] {
                victim.name = first.into();
                opponent.name = last.into();
                let [a, b, c] = fit_collision_line(&canvas, victim, verb, &opponent, 960., size);
                assert!((40. ..=size).contains(&a.style.size));
                assert_eq!(
                    a.style.color,
                    readable_on(roster_name_color(victim.color), palette::card())
                );
                assert_eq!(
                    c.style.color,
                    readable_on(roster_name_color(opponent.color), palette::card())
                );
                assert_ne!(a.style.color, c.style.color);
                assert_eq!(a.width, canvas.shape(first, a.style).width);
                assert_eq!(b.width, canvas.shape(verb, b.style).width);
                assert_eq!(c.width, canvas.shape(last, c.style).width);
                assert!(a.width + b.width + c.width + 0.6 * a.style.size <= 960.);
            }
            victim.name = format!("\x01\x02{}", "W".repeat(80));
            for long in [false, true] {
                opponent.name = if long {
                    "W".repeat(80)
                } else {
                    "UwuTek".into()
                };
                let [a, b, c] = fit_collision_line(&canvas, victim, head, &opponent, 960., size);
                let style = TextStyle::new(Font::Strong, 40., a.style.color);
                assert_eq!(a.style.size, 40.);
                assert!(a.width >= canvas.shape("WW…", style).width);
                assert!(a.width < canvas.shape(&victim.name, style).width);
                assert_eq!(b.width, canvas.shape(head, style).width);
                assert!(c.width > 0.);
                let full = canvas.shape(&opponent.name, style).width;
                if long {
                    assert!(c.width < full);
                } else {
                    assert_eq!(c.width, full);
                }
                assert!(a.width + b.width + c.width + 0.6 * a.style.size <= 960.);
            }
        }
    }

    #[test]
    fn death_phrases_and_clock() {
        let mut game = game_content(10);
        for (slug, phrase) in [
            (" out-of-health ", "starved"),
            ("wall-collision", "hit a wall"),
            ("self-collision", "hit itself"),
            ("snake-self-collision", "hit itself"),
            ("snake-collision", "hit a snake"),
            ("snake-on-snake", "hit a snake"),
            ("head-collision", "lost head-to-head"),
            ("hazard", "hit a hazard"),
            (" ", "OUT"),
            ("future", "was eliminated"),
        ] {
            let d = ClipDeath {
                opponent: None,
                cause: slug.into(),
                turn: 2,
                frame_index: Some(2),
            };
            assert_eq!(d.phrase(), phrase);
            assert_eq!(d.callout(false).0, phrase);
            assert!(d.callout(false).1.is_none());
            let named = ClipDeath {
                cause: format!(" {slug} "),
                opponent: Some(ClipOpponent {
                    name: "Other".into(),
                    color: game.roster[0].color,
                }),
                ..d.clone()
            };
            let (full, narrow, other) = match slug.trim() {
                "snake-collision" | "snake-on-snake" => ("ran into", phrase, Some("Other")),
                "head-collision" => ("lost head-to-head to", "lost a duel", Some("Other")),
                _ => (phrase, phrase, None),
            };
            assert_eq!(named.phrase(), phrase);
            let (verb, opponent) = named.callout(false);
            assert_eq!((verb, opponent.map(|o| o.name.as_str())), (full, other));
            assert_eq!(named.callout(true).0, narrow);
            assert!(named.callout(true).1.is_none());
            game.roster[1].death = Some(d);
        }
        let cuts = replay_cuts(&game, 8, 102).unwrap();
        assert_eq!(cuts, [16, 61, 69, 77, 85, 93, 101]);
        assert_eq!(
            replay_cuts(&game, 2, 102).unwrap(),
            [4, 49, 57, 65, 73, 81, 89, 94]
        );
        let mut prev = 72;
        let lengths: Vec<_> = cuts
            .into_iter()
            .filter(|&c| c > 72)
            .chain([102])
            .map(|end| {
                let n = end - prev;
                prev = end;
                n
            })
            .collect();
        assert_eq!(lengths, [5, 8, 8, 8, 1]);
        let mut frames = game_frames(10);
        for frame in &mut frames[2..] {
            frame.snakes[1].death = Some(crate::engine_models::Death {
                turn: 2,
                cause: "future".into(),
                eliminated_by: None,
            });
        }
        game.result = Some((9, GameClipResult::Winner("rufus".into())));
        let spec = fixture_game_spec(VideoVariant::Square, game, &frames, FramePlan::game());
        let bytes = encode_video(&spec).unwrap();
        assert_eq!(demux_samples(&bytes).len(), 177);
        let kept = decode_samples(&bytes, &[15, 16, 60, 61, 101, 102, 176]);
        let top = rect(20, 0, 1060, 95);
        // Bluebird's callout replaces the pink context for samples 16 through 60.
        let pink = expected_yuv([0xFF, 0x3D, 0x8A, 0xFF]);
        for (i, s) in kept.iter().take(5).enumerate() {
            assert!(bright_pixels(s, &top) > 100);
            let kicker_pixels = pixels_within(s, &top, pink, 30, 32);
            if matches!(i, 1 | 2) {
                assert!(kicker_pixels < 50);
            } else {
                assert!(kicker_pixels > 100);
            }
        }
        for s in &kept[5..] {
            assert!(bright_pixels(s, &rect(60, 440, 1020, 630)) > 200);
        }
    }

    #[test]
    fn roster_gap_is_visible_in_pixels() {
        let mut row = late_window_content().roster.remove(2);
        row.name = "MAX".into();
        let blank = Canvas::with_dimensions(1080, 100).unwrap();
        let style = TextStyle::new(Font::Strong, 40., roster_name_color(row.color));
        let name = blank.shape(&row.name, style);
        let suffix = blank.shape("· OUT · T2", style);
        for gap in [0., 12.] {
            let mut c = Canvas::with_dimensions(1080, 100).unwrap();
            let x = (1080. - name.width - gap - suffix.width) / 2.;
            if gap > 0. {
                draw_game_roster_line(&mut c, &row, 1080., 65., 920., 40., None);
            } else {
                c.draw(&name, x, 65.);
                c.draw(&suffix, x + name.width, 65.);
            }
            let split = (x + name.width) as u32;
            let ink = |&col: &u32| (0..100).any(|y| c.pixel(col, y) != blank.pixel(col, y));
            let left = (x as u32..split).rev().find(ink).unwrap();
            let right = (split..split + 35).find(ink).unwrap();
            assert_eq!(right - left > 8, gap > 0.);
        }
    }

    #[test]
    fn roster_callout_and_ghost_share_the_display_clock() {
        let mut game = late_window_content();
        let mut frame = late_window_frame(8);
        let removed = frame.snakes.remove(1);
        let without = frame.clone();
        frame.snakes.push(removed);
        game.roster[1].death = Some(ClipDeath {
            opponent: None,
            turn: 8,
            cause: "snake-on-snake".into(),
            frame_index: Some(2),
        });
        for (plan, start) in [(FramePlan::game(), 16u32), (FramePlan::short_game(), 4)] {
            let paint = |frame: &EngineGameFrame, sample| {
                paint_scene(
                    VideoVariant::Square,
                    &VideoContent::Game(game.clone()),
                    11,
                    11,
                    Scene::Board {
                        sample,
                        board_frame_repeat: plan.board_frame_repeat,
                        cleared: false,
                        frame,
                    },
                    Some(5),
                )
                .unwrap()
            };
            let before = paint(&frame, start - 1);
            let on = paint(&frame, start);
            let expiry = paint(&frame, start + 45);
            let partial = paint(&frame, start + 69);
            let gone = paint(&frame, start + 90);
            let control = paint(&without, start + 90);
            let top = ..100 * 4320;
            let board = 100 * 4320..860 * 4320;
            let footer = 860 * 4320;
            assert!(before[top] != on[top] && on[top] == paint(&frame, start + 44)[top]);
            assert!(before[top] == expiry[top]);
            assert!(before[footer..] != on[footer..] && on[footer..] == gone[footer..]);
            assert!(on[board.clone()] == expiry[board.clone()]);
            assert!(
                partial[board.clone()] != expiry[board.clone()]
                    && partial[board.clone()] != gone[board]
            );
            assert!(gone == control);
        }
    }

    #[test]
    fn cliffhanger_copy_preserves_separator() {
        let plural = cliffhanger_teaser(3, 230);
        assert_eq!(plural, "3 snakes still in · Turn 230");
        assert_eq!(cliffhanger_teaser(1, 7), "1 snake still in · Turn 7");
        let canvas = Canvas::with_dimensions(1080, 1080).unwrap();
        let style = TextStyle::new(Font::Mono, 36., palette::muted());
        assert!(canvas.shape("·", style).width > 0.);
        assert!(
            canvas.shape(&plural, style).width
                > canvas.shape(&plural.replace('·', ""), style).width
        );
    }

    #[test]
    fn non_final_end_card_contains_no_winner_name() {
        use crate::models::game::GameType::Standard;
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let render = |game: &GameCardContent| {
                paint_scene(
                    variant,
                    &VideoContent::Game(game.clone()),
                    11,
                    11,
                    Scene::EndCard,
                    Some(5),
                )
                .unwrap()
            };
            let mut game = late_window_content();
            let plain = render(&game);
            game.result = crate::game_clips::clip_result(
                &Standard,
                Some(10),
                &late_window_frame(7),
                &game.roster,
            );
            let Some((turn, GameClipResult::Cliffhanger { survivors })) = &game.result else {
                panic!("expected a cliffhanger");
            };
            assert_eq!((*turn, *survivors), (7, 2));
            let teaser = cliffhanger_teaser(*survivors, *turn);
            assert!(!teaser.contains("ZeroEntropy"));
            assert!(!teaser.contains("Turn 10"));

            let card = render(&game);
            for (i, snake) in game.roster.iter_mut().enumerate() {
                snake.name = format!("Sentinel {i}");
            }
            assert!(card == render(&game));
            game.roster.clear();
            assert!(card == render(&game));

            let middle = f64::from(variant.dimensions().1) / 2.;
            let cta = f64::from(variant.layout().end_url_y) - 64.;
            let mut teaser_changed = false;
            let mut cta_changed = false;
            assert_eq!(card.len(), plain.len());
            let (plain_rows, _) = plain.as_chunks::<4320>();
            let (card_rows, _) = card.as_chunks::<4320>();
            for (row, (before, after)) in (0..).zip(plain_rows.iter().zip(card_rows)) {
                if before == after {
                    continue;
                }
                let y = f64::from(row);
                if (middle - 40.0..=middle + 16.0).contains(&y) {
                    teaser_changed = true;
                } else if (cta - 56.0..=cta + 16.0).contains(&y) {
                    cta_changed = true;
                } else {
                    panic!("unexpected end-card change at row {row}");
                }
            }
            assert!(teaser_changed);
            assert!(cta_changed);
        }
    }

    #[test]
    fn simultaneous_deaths_and_end_card_only_change_their_bands() {
        let dark = crate::og::canvas::snake_color("#25272b");
        let blue = crate::og::canvas::snake_color("#1f6feb");
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let mut game = late_window_content();
            for (row, color) in game
                .roster
                .iter_mut()
                .zip(video_snake_colors(&[dark, blue, blue, dark]))
            {
                row.color = color;
                assert!(
                    wcag_contrast(
                        readable_on(roster_name_color(color), palette::card()),
                        palette::card()
                    ) >= 4.5
                );
                row.death = None;
                row.name = "A very long snake name ".repeat(5);
            }
            let frame = late_window_frame(7);
            let render = |g: &GameCardContent, scene| {
                paint_scene(
                    variant,
                    &VideoContent::Game(g.clone()),
                    11,
                    11,
                    scene,
                    Some(5),
                )
                .unwrap()
            };
            let plain = render(&game, Scene::EndCard);
            let height = variant.dimensions().1 as usize;
            let (y, board): (usize, std::ops::Range<usize>) = match variant {
                VideoVariant::Square => (0, 100..860),
                VideoVariant::Vertical => (1460, 460..1460),
            };
            for n in 1..=4 {
                game.roster[n - 1].death = Some(ClipDeath {
                    opponent: None,
                    turn: 7,
                    cause: "head-collision".into(),
                    frame_index: Some(2),
                });
                let paint = |sample| {
                    render(
                        &game,
                        Scene::Board {
                            frame: &frame,
                            cleared: false,
                            sample,
                            board_frame_repeat: 8,
                        },
                    )
                };
                let before = paint(15);
                let active = paint(16);
                let expired = paint(61);
                let grid = board.start * 4320..board.end * 4320;
                assert!(
                    before[grid.clone()] == active[grid.clone()]
                        && active[grid.clone()] == expired[grid]
                );
                let band = y * 4320..(y + 100) * 4320;
                assert!(
                    before[band.clone()] != active[band.clone()]
                        && before[band.clone()] == expired[band]
                );
                if n >= 3 {
                    for i in 0..n {
                        let center = if n == 3 && i == 2 {
                            540
                        } else {
                            290 + 500 * (i % 2)
                        };
                        let baseline = y + if y == 0 {
                            38 + 48 * (i / 2)
                        } else {
                            60 + 60 * (i / 2)
                        };
                        for range in [center - 230..center - 100, center + 100..center + 230] {
                            assert!((baseline - 32..baseline).step_by(2).any(|row| {
                                range.clone().step_by(2).any(|x| {
                                    active[(1080 * row + x) * 4..][..3].iter().any(|&c| c > 110)
                                })
                            }));
                        }
                    }
                }
            }
            game.result = Some((7, GameClipResult::Winner("missing".into())));
            assert!(plain == render(&game, Scene::EndCard));
            game.result = Some((7, GameClipResult::Winner("zero-entropy".into())));
            let winner = render(&game, Scene::EndCard);
            game.result = Some((7, GameClipResult::Draw));
            let draw = render(&game, Scene::EndCard);
            let mid = height / 2 * 4320;
            assert!(
                winner[..mid] != plain[..mid]
                    && draw[..mid] != winner[..mid]
                    && draw[..mid] != plain[..mid]
            );
            let turn = mid + 35 * 4320..mid + 90 * 4320;
            assert!(
                winner[turn.clone()] != plain[turn.clone()] && winner[turn.clone()] == draw[turn]
            );
            assert!(winner[mid + 100 * 4320..] == plain[mid + 100 * 4320..]);
        }
    }
}
