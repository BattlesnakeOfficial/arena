//! On-demand MP4 clips of any public finished game's turn window
//! (DEV-2886): requested through the admin API, rendered in the
//! background through [`crate::video`] on the shared video-render
//! budget, cached in the game-backups bucket under `videos/games/`.
//! The request is the driver — there is no sweep. Render failures are
//! terminal on their first attempt (`--retry` re-renders). A dropped
//! attempt (process death, MAX_RUNTIME expiry) keeps its driver: the
//! re-run is lease-refused and returns `Err`, so cja holds the job row
//! and retries with backoff until the claim lease elapses, then
//! re-renders; a pending row whose job row is gone entirely
//! (dead-lettered, or an enqueue that failed after the write) is
//! re-driven by the next request's liveness check, bounded by
//! [`GAME_CLIP_MAX_ATTEMPTS`]. Games resolve by arena id or legacy
//! Play id, but every row, gate, path, and event uses the canonical
//! arena id.

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context as _, eyre};
use uuid::Uuid;

use cja::jobs::Job as _;

use crate::engine_models::EngineGameFrame;
use crate::models::game::GameRow;
use crate::state::AppState;
use crate::video::{
    ClipDeath, ClipOpponent, FramePlan, GameCardContent, GameClipResult, RosterSnake, VideoContent,
    VideoSpec, VideoVariant,
};

/// Default window: the game's last 30 turns.
pub(crate) const GAME_CLIP_DEFAULT_TURNS: i32 = 30;
/// Window clamp: renders stay bounded (150 turns ≈ 1,297 frames ≈ 43.23 s).
pub(crate) const GAME_CLIP_MAX_TURNS: i32 = 150;
/// Bound on DROPPED attempts (MAX_RUNTIME expiry, process death) a
/// pending row may accumulate: a stale pending row with no live job at
/// this count is terminal-failed by the next request instead of
/// re-driven. Render failures are terminal on their FIRST attempt —
/// this cap never applies to them. cja keeps driving a job row through
/// its own retry budget (worker-level max_retries = 20), so this bound
/// governs the request-side re-drive loop, not cja's.
pub(crate) const GAME_CLIP_MAX_ATTEMPTS: i32 = 5;
/// Enqueue priority: clear videos' notch — below GIF clips (-5) and game
/// runners (0), above backup (-10) and prune (-20).
pub(crate) const GAME_CLIP_JOB_PRIORITY: i32 = -6;
/// Claim lease: refuses duplicate claims while a render is in flight
/// (up to the 2,400 s a 150-turn render legitimately needs). It does not
/// pace render retries (failures are terminal); the retry-reset NULLs
/// `last_attempt_at` to open it, and a lease-refused re-run returns
/// `Err` so cja's backoff paces its retries until the lease elapses
/// (DEV-2870 uses 600 s for ~300 frames).
pub(crate) const GAME_CLIP_ATTEMPT_LEASE_SECS: f64 = 2400.0;
/// CPU-time budget for one render (4× DEV-2870's 600 s: the 150-turn
/// clamp is ~1,297 frames vs a clear video's ~300). CPU time, not wall:
/// the render thread runs at nice 19 and starves under load by design.
pub(crate) const GAME_CLIP_MAX_RENDER_CPU_SECS: u64 = 2400;
/// Cache-invalidation version: bump to re-render (new rows, new object
/// paths; old rows/objects become inert). v2 = DEV-3052 (board filter
/// for pre-window eliminations, persistent replay roster with out
/// markers, end-card URL fit). v3 = DEV-3066 (near-duplicate colour
/// resolution + readable dark roster names). v4 adds timed eliminations and results.
/// v5 names collision opponents in full-width callouts (DEV-3105).
/// v6 adds cliffhanger end cards for unfinished windows (DEV-3106).
/// v7 highlights live heads on game replay boards (DEV-3054).
/// v8 adds live health meters to game replay rosters (DEV-3056).
/// v9 opens on the board and adds square replay context (DEV-3117).
pub(crate) const GAME_CLIP_RENDER_VERSION: i32 = 9;

/// The columns every game_clips lookup returns (the API status JSON
/// derives from this shape).
#[derive(Debug)]
pub(crate) struct GameClipRow {
    pub game_clip_id: Uuid,
    pub game_id: Uuid,
    pub from_turn: i32,
    pub to_turn: i32,
    pub variant: String,
    pub render_version: i32,
    pub status: String,
    pub attempts: i32,
    pub byte_size: Option<i32>,
    pub render_ms: Option<i32>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub rendered_at: Option<DateTime<Utc>>,
}

/// The requested window, pre-resolution (the POST body's window fields).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WindowRequest {
    pub from: Option<i32>,
    pub to: Option<i32>,
    pub turns: Option<i32>,
}

/// Resolve a window request against the game's last renderable turn.
/// Out-of-range values clamp; an inverted explicit window or a
/// `from`+`turns` combination is a 400.
///
/// Rules:
/// - `to` = given clamped to `[0, last]`, default `last`. With only
///   `from` given, `to = min(last, from + 149)` — the window extends
///   FORWARD from the requested turn (the CLI's `--from` help says
///   "first turn of the window", so the resolved window must contain
///   it) instead of anchoring at the game's end.
/// - `from` = given clamped to `[0, last]`, else `to - (width - 1)`
///   where `width = turns` (default 30) clamped to `[1, 150]`.
/// - A given `from`+`to` wider than [`GAME_CLIP_MAX_TURNS`] re-anchors
///   `from = to - (GAME_CLIP_MAX_TURNS - 1)` (the end is the interesting
///   end). Windows built from `from`-alone or `turns`-alone respect the
///   width by construction, so the re-anchor never moves them.
/// - `from` and `turns` together → `Err`.
/// - A given `from > to` (both explicit) → `Err`.
/// - A `from` past `last` clamps down to `last` (a degenerate 1-turn
///   window, not an error — out-of-range is clamped, per the task).
pub(crate) fn resolve_game_clip_window(
    req: &WindowRequest,
    last_turn: i32,
) -> Result<(i32, i32), &'static str> {
    if req.from.is_some() && req.turns.is_some() {
        return Err("from and turns are mutually exclusive; give from/to or to/turns");
    }
    let last = last_turn.max(0);
    let to = match (req.to, req.from) {
        (Some(to), _) => to.clamp(0, last),
        // from alone: the window starts at `from` and runs forward up
        // to the max width (or to the game's end, whichever comes
        // first).
        (None, Some(from)) => (from.clamp(0, last) + (GAME_CLIP_MAX_TURNS - 1)).min(last),
        (None, None) => last,
    };
    let from = match req.from {
        Some(from) => {
            // An inverted explicit window is a user error; out-of-range
            // values clamp (checked against the GIVEN values, so
            // from=900,to=999 on last=862 clamps to (862,862), not an
            // error).
            if let Some(to_given) = req.to
                && from > to_given
            {
                return Err("from must not be after to");
            }
            from.clamp(0, last)
        }
        None => {
            let width = req
                .turns
                .unwrap_or(GAME_CLIP_DEFAULT_TURNS)
                .clamp(1, GAME_CLIP_MAX_TURNS);
            to - (width - 1)
        }
    };
    // The width clamp: the end is the interesting end (only a given
    // from+to can be wider than the max).
    let from = if to - from + 1 > GAME_CLIP_MAX_TURNS {
        to - (GAME_CLIP_MAX_TURNS - 1)
    } else {
        from
    };
    let from = from.max(0).min(to);
    Ok((from, to))
}

/// The stored-object key: `videos/games/{game_id}/{from}-{to}-{variant}-v{version}.mp4`.
pub(crate) fn game_clip_object_path(
    game_id: Uuid,
    from_turn: i32,
    to_turn: i32,
    variant: VideoVariant,
    render_version: i32,
) -> String {
    format!(
        "videos/games/{game_id}/{from_turn}-{to_turn}-{}-v{render_version}.mp4",
        variant.key()
    )
}

/// The last turn with a renderable frame, from whichever source serves
/// this game: DB `MAX(turn_number)` (`frame_data IS NOT NULL`), or the
/// archived object's last frame's `Turn` (pruned native games, imported
/// Play stubs). `None` = nothing to clip.
pub(crate) async fn game_last_turn(state: &AppState, record: &GameRow) -> cja::Result<Option<i32>> {
    if crate::routes::game::api::serves_from_archive(record) {
        let archived = match crate::routes::game::api::load_archive_for_row(state, record).await {
            Ok(archived) => archived,
            Err(crate::archive::LoadArchiveError::ObjectMissing { path }) => {
                return Err(eyre!("Archive object missing at {path}"));
            }
            Err(crate::archive::LoadArchiveError::Failed(report)) => return Err(report),
        };
        // ONE frame parsed inline (µs-scale — the get_game_info precedent
        // parses last_frame() inline). Fail-closed like frames_for_clip:
        // a corrupt last frame is an error, not turn 0.
        let Some(raw) = archived.last_frame() else {
            return Ok(None);
        };
        let frame: serde_json::Value =
            serde_json::from_str(raw.get()).wrap_err("Failed to parse archived frame")?;
        let turn = frame
            .get("Turn")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| eyre!("Archived frame lacks a numeric Turn"))?;
        return Ok(i32::try_from(turn).ok());
    }
    let last = sqlx::query_scalar!(
        r#"SELECT MAX(turn_number) FROM turns WHERE game_id = $1 AND frame_data IS NOT NULL"#,
        record.game.game_id,
    )
    .fetch_one(&state.db)
    .await
    .wrap_err("Failed to read a game's last clip turn")?;
    Ok(last)
}

/// Truncate a roster at 4 entries, appending a muted "…" line when it
/// truncated. Arena games are 1–4 snakes, so the cap only bites on
/// hand-built fixtures — but the card's layout budget is 4 lines.
fn cap_roster(entries: impl Iterator<Item = RosterSnake>) -> Vec<RosterSnake> {
    let mut out: Vec<RosterSnake> = entries.collect();
    if out.len() > 4 {
        out.truncate(4);
        out.push(RosterSnake {
            name: "…".to_string(),
            color: crate::og::canvas::palette::muted(),
            id: None,
            death: None,
        });
    }
    out
}

/// One roster line plus the frame-snake id it belongs to (frame `ID`
/// == `game_battlesnake_id` as a UUID string) — pre-cap, so the
/// DEV-3066 colour resolution can key by id and the cap's "…" line
/// never participates.
#[derive(Debug, Clone)]
struct RosterEntry {
    id: String,
    name: String,
    color: tiny_skia::Color,
}

/// The game's roster entries, un-capped (the old `game_clip_roster`
/// logic with ids attached): `game_battlesnakes` rows in join order
/// when present (the normal path — EVERY snake in the game, alive or
/// not); else the first frame's snakes in frame order (the imported-
/// Play-stub path — those games are not guaranteed arena roster rows).
///
/// DEV-3066: each entry's colour is the colour the snake WORE in this
/// game — the first frame's declared colour by frame-snake id, falling
/// back to the DB row's colour when there is no frame entry (or the
/// frame snake declares none). That is `routes::og::roster`'s colour
/// rule, and it is the colour the board paints: `battlesnakes.color`
/// is the snake's CURRENT customisation (mutable after the game,
/// DEFAULT ''), while the frame string is game-time.
///
/// Frame snake `ID` equals `game_battlesnake_id` as a UUID string
/// (exactly how `routes::og::roster` matches frame snakes to roster
/// rows). Dead snakes stay in every later frame with their frozen
/// bodies, so the first frame carries every snake's `Death`. A
/// DB-roster snake with no frame entry (data inconsistency) renders as
/// not-out — accepted edge, never hit on the normal paths.
fn game_clip_roster_entries(
    db_snakes: &[crate::models::game_battlesnake::GameBattlesnakeWithDetails],
    first_frame: Option<&EngineGameFrame>,
) -> Vec<RosterEntry> {
    // Frame snakes by id (stable across the window's frames) — the
    // deaths and the worn colours both key on it, exactly how
    // `routes::og::roster` matches frame snakes to roster rows.
    let in_frame: std::collections::HashMap<&str, &crate::engine_models::EngineSnake> = first_frame
        .map(|f| f.snakes.iter().map(|s| (s.id.as_str(), s)).collect())
        .unwrap_or_default();
    if !db_snakes.is_empty() {
        let mut sorted: Vec<_> = db_snakes.iter().collect();
        sorted.sort_by_key(|s| crate::models::game_battlesnake::join_order_key(s));
        return sorted
            .into_iter()
            .map(|s| {
                let id = s.game_battlesnake_id.to_string();
                let color = crate::og::canvas::snake_color(
                    in_frame
                        .get(id.as_str())
                        .and_then(|fs| fs.color.as_deref())
                        .unwrap_or(&s.color),
                );
                RosterEntry {
                    id,
                    name: s.name.clone(),
                    color,
                }
            })
            .collect();
    }
    let Some(frame) = first_frame else {
        return Vec::new();
    };
    frame
        .snakes
        .iter()
        .map(|s| RosterEntry {
            id: s.id.clone(),
            name: s.name.clone(),
            color: crate::og::canvas::snake_color(s.color.as_deref().unwrap_or_default()),
        })
        .collect()
}

/// DEV-3066: resolve the clip's snake colours ONCE and apply them
/// everywhere, in one pure place. Input colours are what each snake
/// WORE (the first frame's, by frame-snake id — the colour the board
/// paints); `video_snake_colors` resolves near-duplicates in roster
/// order; the resolved colours land on the capped roster the cards
/// paint AND on the frames' declared colour strings (so the board
/// body/head/tail, the in-window death fade, and the dark halo all
/// match). Snakes whose colour is unchanged keep their original
/// declared frame string (byte-stability for e.g. uppercase hex).
fn resolve_full_roster(
    db_snakes: &[crate::models::game_battlesnake::GameBattlesnakeWithDetails],
    frames: &mut [EngineGameFrame],
    first_turn: i32,
) -> Vec<RosterSnake> {
    let entries = game_clip_roster_entries(db_snakes, frames.first());
    let resolved =
        crate::video::video_snake_colors(&entries.iter().map(|e| e.color).collect::<Vec<_>>());
    // Only CHANGED snakes get their frame string rewritten.
    let overrides: std::collections::HashMap<String, tiny_skia::Color> = entries
        .iter()
        .zip(&resolved)
        .filter(|(e, c)| e.color != **c)
        .map(|(e, c)| (e.id.clone(), *c))
        .collect();
    apply_color_overrides(frames, &overrides);
    let mut deaths = std::collections::HashMap::new();
    for (index, frame) in frames.iter().enumerate() {
        for snake in &frame.snakes {
            if let Some(d) = snake.death.as_ref().filter(|d| d.turn <= frame.turn) {
                deaths
                    .entry(snake.id.as_str())
                    .or_insert_with(|| ClipDeath {
                        opponent: d
                            .eliminated_by
                            .as_deref()
                            .filter(|id| {
                                matches!(
                                    d.cause.trim(),
                                    "snake-collision" | "snake-on-snake" | "head-collision"
                                ) && !id.trim().is_empty()
                                    && *id != snake.id.as_str()
                            })
                            .and_then(|id| {
                                entries
                                    .iter()
                                    .zip(&resolved)
                                    .find(|(e, _)| e.id == id && !e.name.trim().is_empty())
                            })
                            .map(|(entry, color)| ClipOpponent {
                                name: entry.name.clone(),
                                color: *color,
                            }),
                        turn: d.turn,
                        cause: d.cause.clone(),
                        frame_index: (d.turn > first_turn).then_some(index),
                    });
            }
        }
    }
    entries
        .into_iter()
        .zip(resolved)
        .map(|(e, color)| RosterSnake {
            name: e.name,
            color,
            death: deaths.remove(e.id.as_str()),
            id: Some(e.id),
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn resolve_clip_colors(
    db_snakes: &[crate::models::game_battlesnake::GameBattlesnakeWithDetails],
    frames: &mut [EngineGameFrame],
    first_turn: i32,
) -> Vec<RosterSnake> {
    cap_roster(resolve_full_roster(db_snakes, frames, first_turn).into_iter())
}

/// DEV-3066: rewrite the frames' snake colour strings to the resolved
/// colours — the board painter re-parses them with `snake_color`, so
/// the body/head/tail, the in-window death fade, and the dark halo
/// all paint the resolved colour. Snakes not in `overrides`
/// (unchanged, or frame snakes with no roster entry — a
/// data-inconsistency edge matching DEV-3052's stance) are untouched.
fn apply_color_overrides(
    frames: &mut [EngineGameFrame],
    overrides: &std::collections::HashMap<String, tiny_skia::Color>,
) {
    for frame in frames {
        for snake in &mut frame.snakes {
            if let Some(color) = overrides.get(&snake.id) {
                snake.color = Some(crate::og::canvas::color_hex(*color));
            }
        }
    }
}

/// One request's full gate + resolve + cache-hit/insert/enqueue flow.
/// The admin route calls this; render refusals are re-checked at render
/// time (a game can turn private between request and render). `input_id`
/// is EITHER id kind; everything after resolution uses the canonical
/// arena `record.game.game_id`. `retry` resets a failed row (`attempts`
/// 0, `last_attempt_at` NULL — the NULL releases the claim lease);
/// without it a failed row is returned as-is (no reset, no enqueue). A
/// pending row with no live job is re-enqueued — unless it has
/// accumulated [`GAME_CLIP_MAX_ATTEMPTS`] dropped claims, in which case
/// it is terminal-failed here (the cronless pipeline's re-drive bound).
pub(crate) async fn request_game_clip(
    state: &AppState,
    input_id: Uuid,
    window: &WindowRequest,
    variant: VideoVariant,
    retry: bool,
) -> cja::Result<GameClipRequestOutcome> {
    let Some(record) = crate::models::game::get_game_row_by_any_id(&state.db, input_id)
        .await
        .wrap_err("Failed to read game row for clip request")?
    else {
        return Ok(GameClipRequestOutcome::UnknownGame);
    };
    // The canonical arena id: the hidden check, the FK, the cache key,
    // the object path, and the end-card URL all use it, so a Play-id
    // request cannot bypass the privacy gate or split the cache.
    let game_id = record.game.game_id;
    if record.game.status != crate::models::game::GameStatus::Finished {
        return Ok(GameClipRequestOutcome::Unfinished);
    }
    if crate::routes::achievements::game_is_hidden(&state.db, game_id).await? {
        return Ok(GameClipRequestOutcome::Hidden);
    }
    let Some(last_turn) = game_last_turn(state, &record).await? else {
        return Ok(GameClipRequestOutcome::Frameless);
    };
    let (from_turn, to_turn) = match resolve_game_clip_window(window, last_turn) {
        Ok(window) => window,
        Err(reason) => return Ok(GameClipRequestOutcome::BadWindow(reason)),
    };

    // Cache-key row handling, insert first (conflict-aware): the
    // resolved window is the key axis — not the raw request — so
    // `from=9999` and the default both hit the same row after clamping.
    let inserted = sqlx::query_as!(
        GameClipRow,
        r#"INSERT INTO game_clips (game_id, from_turn, to_turn, variant, render_version, status)
           VALUES ($1, $2, $3, $4, $5, 'pending')
           ON CONFLICT (game_id, from_turn, to_turn, variant, render_version) DO NOTHING
           RETURNING game_clip_id, game_id, from_turn, to_turn, variant, render_version,
                     status, attempts, byte_size, render_ms, last_attempt_at, rendered_at"#,
        game_id,
        from_turn,
        to_turn,
        variant.key(),
        GAME_CLIP_RENDER_VERSION,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to insert game clip row")?;
    if let Some(row) = inserted {
        // This request created the row: enqueue and answer.
        enqueue_game_clip_render(state, row.game_clip_id).await?;
        return Ok(GameClipRequestOutcome::Row {
            row,
            enqueued: true,
        });
    }

    // A concurrent or earlier request owns the row.
    let row = sqlx::query_as!(
        GameClipRow,
        r#"SELECT game_clip_id, game_id, from_turn, to_turn, variant, render_version,
                  status, attempts, byte_size, render_ms, last_attempt_at, rendered_at
           FROM game_clips
           WHERE game_id = $1 AND from_turn = $2 AND to_turn = $3
             AND variant = $4 AND render_version = $5"#,
        game_id,
        from_turn,
        to_turn,
        variant.key(),
        GAME_CLIP_RENDER_VERSION,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to read game clip row")?
    .ok_or_else(|| eyre!("Game clip row vanished between insert conflict and select"))?;

    let status = row.status.clone();
    match status.as_str() {
        "rendered" => Ok(GameClipRequestOutcome::Row {
            row,
            enqueued: false,
        }),
        "pending" => {
            // Job liveness is the whole gate: a row in `jobs` IS a live
            // driver — cja deletes a job row only on completion or
            // dead-letter (a MAX_RUNTIME expiry is a retryable error
            // that keeps its row, and a lease-refused re-run returns
            // `Err`, which keeps it too). A pending row with NO job row
            // is stranded whatever its age: an enqueue that failed
            // after the insert/reset, a dead-lettered driver, or a lost
            // row. The one benign case is the sub-second
            // insert→enqueue gap of a concurrent request, and a double
            // enqueue there is tolerated by the attempt claim.
            let live_jobs: i64 = sqlx::query_scalar!(
                r#"SELECT COUNT(*) AS "count!" FROM jobs
                   WHERE name = 'RenderGameClipJob' AND payload->>'game_clip_id' = $1"#,
                row.game_clip_id.to_string(),
            )
            .fetch_one(&state.db)
            .await
            .wrap_err("Failed to count game clip render jobs")?;
            if live_jobs > 0 {
                return Ok(GameClipRequestOutcome::Row {
                    row,
                    enqueued: false,
                });
            }
            // No live driver. One more gate before re-enqueueing: the
            // dropped-attempt cap. A live job outranks the cap —
            // a cja retry sitting in backoff is driving, not stranding.
            if row.attempts >= GAME_CLIP_MAX_ATTEMPTS {
                let failed = sqlx::query_as!(
                    GameClipRow,
                    r#"UPDATE game_clips
                       SET status = 'failed', updated_at = NOW()
                       WHERE game_clip_id = $1 AND status = 'pending' AND attempts >= $2
                       RETURNING game_clip_id, game_id, from_turn, to_turn, variant,
                                 render_version, status, attempts, byte_size, render_ms,
                                 last_attempt_at, rendered_at"#,
                    row.game_clip_id,
                    GAME_CLIP_MAX_ATTEMPTS,
                )
                .fetch_optional(&state.db)
                .await
                .wrap_err("Failed to terminally fail an exhausted game clip")?;
                let row = match failed {
                    Some(row) => {
                        // Emit only for the transition THIS request
                        // performed — a `None` means the row resolved
                        // under the request (a concurrent render or
                        // reset), and Eyes must not record a failure
                        // that never happened.
                        emit_game_clip_event(GameClipEvent::from_row(
                            &row,
                            "failed",
                            0,
                            0,
                            "Game clip failed: attempts exhausted",
                        ));
                        row
                    }
                    None => reselect_game_clip_row(state, row.game_clip_id).await?,
                };
                return Ok(GameClipRequestOutcome::Row {
                    row,
                    enqueued: false,
                });
            }
            // Under the cap: re-drive once. The updated_at bump marks
            // the re-drive; the new job row is what bounds further
            // re-drives (its liveness answers the next request).
            let bumped = sqlx::query_as!(
                GameClipRow,
                r#"UPDATE game_clips
                   SET updated_at = NOW()
                   WHERE game_clip_id = $1 AND status = 'pending'
                   RETURNING game_clip_id, game_id, from_turn, to_turn, variant,
                             render_version, status, attempts, byte_size, render_ms,
                             last_attempt_at, rendered_at"#,
                row.game_clip_id,
            )
            .fetch_optional(&state.db)
            .await
            .wrap_err("Failed to re-drive a stale game clip")?;
            enqueue_game_clip_render(state, row.game_clip_id).await?;
            let row = bumped.unwrap_or(row);
            Ok(GameClipRequestOutcome::Row {
                row,
                enqueued: true,
            })
        }
        "failed" => {
            if !retry {
                // The failed status is the answer: no reset, no enqueue
                // (a repeat POST must not burn another render attempt).
                return Ok(GameClipRequestOutcome::Row {
                    row,
                    enqueued: false,
                });
            }
            // Reset and re-render. `last_attempt_at = NULL` is
            // load-bearing: it releases the claim lease so the retry's
            // job claims immediately instead of 40 minutes later.
            let reset = sqlx::query_as!(
                GameClipRow,
                r#"UPDATE game_clips
                   SET status = 'pending', attempts = 0, last_attempt_at = NULL, updated_at = NOW()
                   WHERE game_clip_id = $1 AND status = 'failed'
                   RETURNING game_clip_id, game_id, from_turn, to_turn, variant,
                             render_version, status, attempts, byte_size, render_ms,
                             last_attempt_at, rendered_at"#,
                row.game_clip_id,
            )
            .fetch_optional(&state.db)
            .await
            .wrap_err("Failed to reset a failed game clip for retry")?;
            enqueue_game_clip_render(state, row.game_clip_id).await?;
            let row = reset.unwrap_or(row);
            Ok(GameClipRequestOutcome::Row {
                row,
                enqueued: true,
            })
        }
        other => Err(eyre!("Unknown game clip status {other:?}")),
    }
}

/// The outcome of one clip request: the row plus whether this request
/// enqueued a job.
#[derive(Debug)]
pub(crate) enum GameClipRequestOutcome {
    /// The row (new or existing) and whether this request enqueued a job.
    Row {
        row: GameClipRow,
        enqueued: bool,
    },
    UnknownGame,
    Unfinished,
    Hidden,
    Frameless,
    BadWindow(&'static str),
}

/// One row by id (the `show`/`file` route lookups share this).
pub(crate) async fn get_game_clip_row(
    state: &AppState,
    game_clip_id: Uuid,
) -> cja::Result<Option<GameClipRow>> {
    let row = sqlx::query_as!(
        GameClipRow,
        r#"SELECT game_clip_id, game_id, from_turn, to_turn, variant, render_version,
                  status, attempts, byte_size, render_ms, last_attempt_at, rendered_at
           FROM game_clips WHERE game_clip_id = $1"#,
        game_clip_id,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to read game clip row")?;
    Ok(row)
}

async fn reselect_game_clip_row(state: &AppState, game_clip_id: Uuid) -> cja::Result<GameClipRow> {
    get_game_clip_row(state, game_clip_id)
        .await?
        .ok_or_else(|| eyre!("Game clip row {game_clip_id} vanished mid-request"))
}

/// Enqueue one render job for one game_clips row at
/// GAME_CLIP_JOB_PRIORITY.
async fn enqueue_game_clip_render(state: &AppState, game_clip_id: Uuid) -> cja::Result<()> {
    crate::jobs::RenderGameClipJob { game_clip_id }
        .enqueue(
            state.clone(),
            format!("render game clip {game_clip_id}"),
            Some(GAME_CLIP_JOB_PRIORITY),
        )
        .await
        .wrap_err_with(|| format!("Failed to enqueue render for game clip {game_clip_id}"))
}

/// One render attempt for one row: re-check the gates (game gone →
/// terminal fail; hidden → delete the game's pending rows), claim the
/// attempt (atomic UPDATE, lease-guarded — no attempt cap: render
/// failures are terminal on their first attempt), load the window's
/// frames, build the spec, encode on the nice-19 thread, store, record.
/// Idempotent: a rendered row no-ops; a failed row no-ops (terminal; a
/// retry-POST resets). A render failure TERMINAL-FAILS the row and
/// returns Ok — the job row is then deleted by cja and `--retry` is the
/// only re-render driver. A LEASE-REFUSED re-run (a duplicate, or a
/// re-run after process death) returns Err instead, so cja keeps the
/// job row as the driver and retries with backoff until the claim
/// lease elapses; only bookkeeping errors propagate as Err otherwise.
pub(crate) async fn render_game_clip(state: &AppState, game_clip_id: Uuid) -> cja::Result<()> {
    let Some(row) = get_game_clip_row(state, game_clip_id).await? else {
        return Ok(());
    };
    if row.status != "pending" {
        // rendered: idempotent no-op. failed: terminal — only a
        // retry-POST resets.
        return Ok(());
    }
    // The row's game_id is the canonical arena id by construction.
    let Some(record) = crate::models::game::get_game_row_by_any_id(&state.db, row.game_id)
        .await
        .wrap_err("Failed to read game clip game row")?
    else {
        return fail_game_clip(state, &row, 0, "Game clip failed: game is gone").await;
    };
    // Privacy re-check at render time: a game that turned private
    // between request and render gets no render, no object, and no
    // pending rows (rendered rows stay — the serve gate re-checks
    // privacy per request).
    if crate::routes::achievements::game_is_hidden(&state.db, row.game_id).await? {
        let deleted = sqlx::query!(
            r#"DELETE FROM game_clips WHERE game_id = $1 AND status = 'pending'
               RETURNING game_clip_id"#,
            row.game_id,
        )
        .fetch_all(&state.db)
        .await
        .wrap_err("Failed to delete game clip rows for a hidden game")?;
        if !deleted.is_empty() {
            tracing::info!(game_id = %row.game_id, "Deleted game clip rows: game is not public");
        }
        return Ok(());
    }
    // Defense in depth (a finished game cannot unfinish; hand-seeded
    // rows only).
    if record.game.status != crate::models::game::GameStatus::Finished {
        return fail_game_clip(state, &row, 0, "Game clip failed: game is not finished").await;
    }
    // A row with an unparseable variant is a terminal fail (the CHECKs
    // make it unreachable).
    let variant = match VideoVariant::from_key(&row.variant) {
        Ok(variant) => variant,
        Err(report) => {
            let message = format!("Game clip failed: {report:#}");
            return fail_game_clip(state, &row, 0, &message).await;
        }
    };

    // Claim the attempt: one atomic UPDATE is the only concurrency
    // control (the lease refuses duplicate/leased claims while a render
    // is in flight). No attempt cap: render failures are terminal on
    // their first attempt; `attempts` is diagnostic and feeds the
    // request-time dropped-attempt cap.
    let claimed = sqlx::query!(
        r#"UPDATE game_clips
           SET attempts = attempts + 1, last_attempt_at = NOW(), updated_at = NOW()
           WHERE game_clip_id = $1 AND status = 'pending'
             AND (last_attempt_at IS NULL
                  OR last_attempt_at < NOW() - make_interval(secs => $2))
           RETURNING attempts"#,
        game_clip_id,
        GAME_CLIP_ATTEMPT_LEASE_SECS,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to claim game clip attempt")?;
    if claimed.is_none() {
        // Lease-held: either another render is in flight right now (a
        // double-enqueued duplicate), or the process that claimed died
        // mid-render and cja's reclaim re-runs this job. Returning Ok
        // here would DELETE the only driver (cja drops the job row on
        // Ok) and strand the row pending with no re-render path — so
        // return Err: cja keeps the job row and backs off
        // (`2^(error_count+1)` seconds; the cumulative backoff passes the
        // 2,400 s lease in ~11 retries, well inside the 20-retry
        // budget), the retry claims once the lease elapses, and a true
        // duplicate exits with Ok as soon as the winner resolves the
        // row to rendered/failed.
        return Err(eyre!(
            "Game clip {game_clip_id} attempt lease is held; a prior render attempt \
             may still be in flight — keeping the job for retry"
        ));
    }

    match render_and_store(state, game_clip_id, &row, &record, variant).await {
        Ok((bytes, ms)) => {
            let updated = sqlx::query!(
                "UPDATE game_clips
                 SET status = 'rendered', byte_size = $2, render_ms = $3,
                     rendered_at = NOW(), updated_at = NOW()
                 WHERE game_clip_id = $1 AND status = 'pending'",
                game_clip_id,
                i32::try_from(bytes).unwrap_or(i32::MAX),
                ms,
            )
            .execute(&state.db)
            .await
            .wrap_err("Failed to record rendered game clip")?;
            if updated.rows_affected() == 0 {
                // The row is gone or no longer pending (the game
                // cascaded mid-render): no row says rendered, so no
                // event claims one.
                tracing::info!(
                    game_clip_id = %game_clip_id,
                    "Rendered game clip has no pending row left to record"
                );
                return Ok(());
            }
            emit_game_clip_event(GameClipEvent::from_row(
                &row,
                "rendered",
                ms,
                bytes,
                "Game clip rendered",
            ));
        }
        Err(failure) => {
            // Terminal on the first attempt: the failure UPDATE and the
            // event land together, the job returns Ok (cja deletes the
            // job row — no driver is left, and none is needed; a
            // repeat POST returns the failed row, `--retry` resets).
            tracing::warn!(
                error = %format!("{:#}", failure.report),
                game_clip_id = %game_clip_id,
                game_id = %row.game_id,
                "Game clip render failed"
            );
            sqlx::query!(
                "UPDATE game_clips
                 SET status = 'failed', updated_at = NOW()
                 WHERE game_clip_id = $1 AND status = 'pending'",
                game_clip_id,
            )
            .execute(&state.db)
            .await
            .wrap_err("Failed to terminally fail game clip")?;
            emit_game_clip_event(GameClipEvent::from_row(
                &row,
                "failed",
                failure.ms,
                0,
                "Game clip render failed",
            ));
        }
    }
    Ok(())
}

/// Terminal cleanup: fail a pending row (if any) and emit the Eyes
/// event for the transition.
async fn fail_game_clip(
    state: &AppState,
    row: &GameClipRow,
    ms: i32,
    message: &str,
) -> cja::Result<()> {
    let failed = sqlx::query_scalar!(
        r#"UPDATE game_clips
           SET status = 'failed', updated_at = NOW()
           WHERE game_clip_id = $1 AND status = 'pending'
           RETURNING game_clip_id"#,
        row.game_clip_id,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to terminally fail game clip")?;
    if failed.is_some() {
        emit_game_clip_event(GameClipEvent::from_row(row, "failed", ms, 0, message));
    }
    Ok(())
}

async fn prepare_game_clip(
    state: &AppState,
    row: &GameClipRow,
    record: &GameRow,
) -> cja::Result<(Vec<EngineGameFrame>, Vec<RosterSnake>)> {
    // The render re-decides DB vs archive at render time: a window
    // resolved against DB turns still renders from the archive after a
    // prune.
    let mut frames: Vec<EngineGameFrame> =
        crate::clips::load_frames_for_window(state, record, row.from_turn, row.to_turn).await?;
    if frames.is_empty() {
        return Err(eyre!("No frames in the clip window"));
    }
    // DEV-3052: the window's first RENDERED turn — the out predicate
    // and the board filter both key on what the viewer actually sees,
    // not row.from_turn (a pruned window can overstate it).
    let first_turn = frames[0].turn;
    // The roster: arena roster rows when present, else the window's
    // first frame. Carries every snake in the game, with pre-window
    // eliminations marked out (DEV-3052). Game facts only.
    let db_snakes =
        crate::models::game_battlesnake::get_battlesnakes_by_game_id(&state.db, row.game_id)
            .await?;
    // DEV-3066: resolve once per clip — the roster the cards paint and
    // the frames the board paints both come out of this call wearing
    // the resolved colours (keyed by frame snake id).
    let full = resolve_full_roster(&db_snakes, &mut frames, first_turn);
    Ok((frames, full))
}

pub(crate) async fn timeline_for_clip(
    state: &AppState,
    row: &GameClipRow,
) -> cja::Result<Option<crate::video::GameClipTimeline>> {
    if row.status != "rendered" || row.render_version != GAME_CLIP_RENDER_VERSION {
        return Ok(None);
    }
    if crate::routes::achievements::game_is_hidden(&state.db, row.game_id).await? {
        return Ok(None);
    }
    let record = crate::models::game::get_game_row_by_any_id(&state.db, row.game_id)
        .await?
        .ok_or_else(|| eyre!("Missing game {}", row.game_id))?;
    let (frames, full) = prepare_game_clip(state, row, &record).await?;
    // Only the displayed roster affects animation cuts. Avoid reloading the archive for card text.
    let game = GameCardContent {
        roster: cap_roster(full.iter().cloned()),
        result: None,
        kicker: String::new(),
        title: String::new(),
        url: String::new(),
    };
    crate::video::game_clip_timeline(
        row.render_version,
        &frames,
        game_clip_frame_plan(),
        game,
        &full,
    )
    .map(Some)
}

/// Paint + encode + store. Returns (bytes, render_ms), where render_ms
/// measures encode + object put only (the clock starts just before the
/// blocking render, not at job start). On failure the error carries the
/// same measure. `game_clip_id` is the test seam's key, so it is only
/// referenced under cfg(test).
#[cfg_attr(not(test), allow(unused_variables))]
async fn render_and_store(
    state: &AppState,
    game_clip_id: Uuid,
    row: &GameClipRow,
    record: &GameRow,
    variant: VideoVariant,
) -> Result<(usize, i32), GameClipRenderFailure> {
    if !state.object_store.is_configured() {
        return Err(GameClipRenderFailure::before_render(eyre!(
            "Object store not configured: cannot store game clip"
        )));
    }
    let (frames, full) = prepare_game_clip(state, row, record)
        .await
        .map_err(GameClipRenderFailure::before_render)?;
    let first_turn = frames[0].turn;
    let roster = cap_roster(full.into_iter());
    let last_turn = game_last_turn(state, record)
        .await
        .map_err(GameClipRenderFailure::before_render)?;
    let content = GameCardContent {
        result: clip_result(
            &record.game.game_type,
            last_turn,
            &frames[frames.len() - 1],
            &roster,
        ),
        kicker: format!("TURNS {}-{}", row.from_turn, row.to_turn),
        title: record.game.game_type.as_str().to_string(),
        roster,
        url: format!("arena.battlesnake.com/games/{}", record.game.game_id),
    };
    let (board_width, board_height) = crate::routes::og::board_sides(&record.game.board_size);
    // The final position lingers 1 s before the end card — the "photo
    // finish" beat; no pill (the hold frame is the bare board).
    let clear_index = crate::video::game_hold_index(&frames);
    // The clock starts at the render: on success and failure alike, ms
    // reports the paint/encode/put work that actually ran.
    let started = std::time::Instant::now();
    let content = VideoContent::Game(content);
    let rendered = tokio::task::spawn_blocking(move || {
        // Test seam first: count the attempt, optionally bail it — a
        // failed injection never starts the render thread.
        #[cfg(test)]
        game_clip_seam_in_render(game_clip_id)?;
        // The pool thread parks on this join; the CPU work happens on
        // the dedicated nice-19 thread.
        crate::video::encode_on_low_priority_thread(move || {
            let spec = VideoSpec {
                variant,
                content,
                frame_plan: game_clip_frame_plan(),
                cpu_deadline_secs: Some(GAME_CLIP_MAX_RENDER_CPU_SECS),
                board_width,
                board_height,
                frames: &frames,
                clear_index,
                // The painter filters pre-window eliminations off the
                // board (the frames stay unfiltered — the roster needs
                // the dead snakes' names/deaths).
                game_clip_first_turn: Some(first_turn),
            };
            crate::video::encode_video(&spec)
        })
    })
    .await;
    let bytes = match rendered {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(report)) => {
            return Err(GameClipRenderFailure::during_render(report, started));
        }
        Err(join_error) => {
            // A painter panic is contained by spawn_blocking: it is a
            // normal render failure, not a process failure.
            return Err(GameClipRenderFailure::during_render(
                eyre!("Game clip render task panicked: {join_error}"),
                started,
            ));
        }
    };
    let byte_count = bytes.len();
    let path = game_clip_object_path(
        row.game_id,
        row.from_turn,
        row.to_turn,
        variant,
        row.render_version,
    );
    state
        .object_store
        .put(&path, bytes)
        .await
        .map_err(|report| GameClipRenderFailure::during_render(report, started))?;
    Ok((byte_count, started.elapsed().as_millis() as i32))
}

/// The frame plan the game pipeline renders with: `game()` in
/// production, `short_game()` under cfg(test) (the DEV-2870 test-cost
/// pattern — pipeline tests must not pay for a 1,297-frame 1080p
/// encode; video.rs's own unit tests exercise the game plan).
fn game_clip_frame_plan() -> FramePlan {
    #[cfg(test)]
    {
        FramePlan::short_game()
    }
    #[cfg(not(test))]
    {
        FramePlan::game()
    }
}

/// Why a game clip render attempt failed, with the milliseconds the
/// attempt spent in the render itself (paint, encode, object put).
/// `ms = 0` means no render work ran.
struct GameClipRenderFailure {
    report: cja::color_eyre::Report,
    ms: i32,
}

impl GameClipRenderFailure {
    fn before_render(report: cja::color_eyre::Report) -> Self {
        Self { report, ms: 0 }
    }

    fn during_render(report: cja::color_eyre::Report, started: std::time::Instant) -> Self {
        Self {
            report,
            ms: started.elapsed().as_millis() as i32,
        }
    }
}

/// The fields one `game_clip_rendered` event carries.
struct GameClipEvent<'a> {
    game_clip_id: Uuid,
    game_id: Uuid,
    from_turn: i32,
    to_turn: i32,
    variant: &'a str,
    result: &'static str,
    ms: i32,
    bytes: usize,
    message: &'a str,
}

impl<'a> GameClipEvent<'a> {
    fn from_row(
        row: &'a GameClipRow,
        result: &'static str,
        ms: i32,
        bytes: usize,
        message: &'a str,
    ) -> Self {
        Self {
            game_clip_id: row.game_clip_id,
            game_id: row.game_id,
            from_turn: row.from_turn,
            to_turn: row.to_turn,
            variant: row.variant.as_str(),
            result,
            ms,
            bytes,
            message,
        }
    }
}

/// One `game_clip_rendered` Eyes event. `tracing::info!` — never a
/// lower level: prod's RUST_LOG filter is `info,arena=debug`, so a
/// debug!/trace! event would never reach Eyes.
fn emit_game_clip_event(event: GameClipEvent<'_>) {
    tracing::info!(
        event_type = "game_clip_rendered", result = event.result, ms = event.ms,
        bytes = event.bytes, variant = event.variant,
        game_clip_id = %event.game_clip_id, game_id = %event.game_id,
        from_turn = event.from_turn, to_turn = event.to_turn,
        "{}", event.message
    );
}

// ---------------------------------------------------------------------------
// Test seams (#[cfg(test)] only, keyed by the game_clip row id:
// #[sqlx::test]s run in parallel inside one process, so process-global
// booleans would bleed between tests)
// ---------------------------------------------------------------------------

#[cfg(test)]
#[derive(Default)]
pub(crate) struct GameClipSeam {
    /// Rows whose next render attempt fails without panicking.
    pub(crate) fail_render: std::collections::HashSet<Uuid>,
    /// Render handoffs per row (the control counter).
    pub(crate) calls: std::collections::HashMap<Uuid, usize>,
}

#[cfg(test)]
pub(crate) static GAME_CLIP_SEAM: std::sync::LazyLock<std::sync::Mutex<GameClipSeam>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(GameClipSeam::default()));

/// Runs inside `render_and_store`'s blocking closure, before the render
/// thread is spawned: counts the handoff, then optionally fails.
#[cfg(test)]
fn game_clip_seam_in_render(game_clip_id: Uuid) -> cja::Result<()> {
    use color_eyre::eyre::bail;

    let mut seam = GAME_CLIP_SEAM.lock().unwrap_or_else(|e| e.into_inner());
    *seam.calls.entry(game_clip_id).or_insert(0) += 1;
    if seam.fail_render.contains(&game_clip_id) {
        bail!("Game clip render failed via the test seam");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

pub(crate) fn clip_result(
    kind: &crate::models::game::GameType,
    last: Option<i32>,
    frame: &EngineGameFrame,
    roster: &[RosterSnake],
) -> Option<(i32, GameClipResult)> {
    use std::collections::HashSet;
    let mut alive = frame
        .snakes
        .iter()
        .filter(|s| s.death.as_ref().is_none_or(|d| d.turn > frame.turn));
    if last.is_some_and(|turn| turn > frame.turn) {
        let survivors = alive.count();
        return (survivors > 0).then_some((frame.turn, GameClipResult::Cliffhanger { survivors }));
    }
    if matches!(kind, crate::models::game::GameType::Solo)
        || last != Some(frame.turn)
        || frame.snakes.len() < 2
    {
        return None;
    }
    let mut ids = HashSet::new();
    for id in roster.iter().filter_map(|s| s.id.as_deref()) {
        if id.is_empty() || !ids.insert(id) {
            return None;
        }
    }
    if ids.len() != frame.snakes.len() || frame.snakes.iter().any(|s| !ids.remove(s.id.as_str())) {
        return None;
    }
    let result = match (alive.next(), alive.next()) {
        (None, None) => GameClipResult::Draw,
        (Some(s), None) => GameClipResult::Winner(s.id.clone()),
        _ => return None,
    };
    Some((frame.turn, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    use sqlx::PgPool;

    use crate::object_store::ObjectStore as _;

    /// The clips `clip_state` shape: state whose object store and archive
    /// reader are the SAME in-memory store.
    async fn clip_state(
        pool: &PgPool,
    ) -> (
        AppState,
        std::sync::Arc<crate::object_store::InMemoryObjectStore>,
    ) {
        let store = std::sync::Arc::new(crate::object_store::InMemoryObjectStore::default());
        let mut state = AppState::test_from_pool(pool.clone());
        state.object_store = store.clone();
        state.archive = crate::archive::ArchiveReader::new(store.clone(), 0);
        (state, store)
    }

    /// Server test users: github_id 2134001+ (clips uses 2122403-and-below,
    /// DEV-2868's plan pinned 2132001+, DEV-2870's 2133001+ — 2134001
    /// clears all three). The username carries the id so tests stay
    /// unique; game_clips never reads the identity itself.
    fn next_user_id() -> i64 {
        use std::sync::atomic::{AtomicI64, Ordering};
        static NEXT: AtomicI64 = AtomicI64::new(2_134_001);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    async fn user(pool: &PgPool) -> Uuid {
        let github_id = next_user_id();
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("game-clip-{github_id}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Fixture snake names must be unique per user.
    async fn snake(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn game(pool: &PgPool, status: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', $1, CASE WHEN $1 = 'finished' THEN NOW() ELSE NULL END) RETURNING game_id",
        )
        .bind(status)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// A finished game with a legacy Play id: requestable by EITHER id
    /// kind (the canonical-id tests).
    async fn game_with_engine_id(pool: &PgPool, engine_id: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO games (board_size, game_type, status, finished_at, engine_game_id) VALUES ('11x11', 'Standard', 'finished', NOW(), $1) RETURNING game_id",
        )
        .bind(engine_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn participant(pool: &PgPool, game_id: Uuid, snake_id: Uuid, placement: i32) {
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) VALUES ($1, $2, $3)",
        )
        .bind(game_id)
        .bind(snake_id)
        .bind(placement)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A two-snake PascalCase engine frame whose bodies differ every
    /// turn, so decoded frames are distinguishable per turn (the window
    /// tests prove which turns rendered).
    fn turn_frame(turn: i32) -> serde_json::Value {
        let rufus: Vec<serde_json::Value> = (0..=(turn.rem_euclid(9)))
            .map(|i| serde_json::json!({"X": 5, "Y": 5 - i}))
            .collect();
        let bluebird: Vec<serde_json::Value> = (0..=(turn.rem_euclid(7)))
            .map(|i| serde_json::json!({"X": 15, "Y": 5 + i}))
            .collect();
        serde_json::json!({
            "Turn": turn,
            "Snakes": [
                {
                    "ID": "rufus",
                    "Name": "Rufus",
                    "URL": "",
                    "Body": rufus,
                    "Health": 100,
                    "Death": null,
                    "Color": "#ff3d8a",
                    "HeadType": "dragon",
                    "TailType": "bolt",
                },
                {
                    "ID": "bluebird",
                    "Name": "Bluebird",
                    "URL": "",
                    "Body": bluebird,
                    "Health": 100,
                    "Death": null,
                    "Color": "#38bdf8",
                    "HeadType": "default",
                    "TailType": "default",
                },
            ],
            "Food": [{"X": (turn * 3).rem_euclid(11), "Y": (turn * 7).rem_euclid(11)}],
            "Hazards": [],
        })
    }

    async fn seed_turn(pool: &PgPool, game_id: Uuid, turn: i32) {
        sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
            .bind(game_id)
            .bind(turn)
            .bind(turn_frame(turn))
            .execute(pool)
            .await
            .unwrap();
    }

    /// A finished public game with `turns` 0..count and two participants.
    async fn seeded_game(pool: &PgPool, turns: i32) -> Uuid {
        let game_id = game(pool, "finished").await;
        let owner = user(pool).await;
        let rufus = snake(pool, owner, "Rufus").await;
        let bluebird = snake(pool, owner, "Bluebird").await;
        participant(pool, game_id, rufus, 1).await;
        participant(pool, game_id, bluebird, 2).await;
        for turn in 0..turns {
            seed_turn(pool, game_id, turn).await;
        }
        game_id
    }

    /// Hide a game through a private leaderboard link (the same predicate
    /// the clip routes use).
    async fn hide_game(pool: &PgPool, game_id: Uuid) {
        let private_lb = crate::models::private_leaderboard::create(
            pool,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: format!("Hidden {game_id}"),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        crate::models::leaderboard::create_leaderboard_game(pool, private_lb, game_id)
            .await
            .unwrap();
    }

    struct RowState {
        status: String,
        attempts: i32,
        byte_size: Option<i32>,
        render_ms: Option<i32>,
        last_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
    }

    async fn row_state(pool: &PgPool, game_clip_id: Uuid) -> Option<RowState> {
        sqlx::query_as::<_, (String, i32, Option<i32>, Option<i32>, Option<chrono::DateTime<chrono::Utc>>)>(
            "SELECT status, attempts, byte_size, render_ms, last_attempt_at FROM game_clips WHERE game_clip_id = $1",
        )
        .bind(game_clip_id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .map(|(status, attempts, byte_size, render_ms, last_attempt_at)| RowState {
            status,
            attempts,
            byte_size,
            render_ms,
            last_attempt_at,
        })
    }

    /// (name, priority) of every enqueued job for this clip row.
    async fn clip_jobs(pool: &PgPool, game_clip_id: Uuid) -> Vec<(String, i32)> {
        sqlx::query_as("SELECT name, priority FROM jobs WHERE payload->>'game_clip_id' = $1")
            .bind(game_clip_id.to_string())
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// `game_clip_rendered` events for one row (the buffer is
    /// process-global; ids are unique per test).
    fn clip_events(game_clip_id: Uuid) -> Vec<std::collections::BTreeMap<String, String>> {
        crate::test_capture::Capture::shared().events_with_field(
            "game_clip_rendered",
            "game_clip_id",
            &game_clip_id.to_string(),
        )
    }

    fn seam<T>(f: impl FnOnce(&mut GameClipSeam) -> T) -> T {
        let mut guard = GAME_CLIP_SEAM.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    fn default_window() -> WindowRequest {
        WindowRequest::default()
    }

    // ---- B1: window resolution (pure, no DB) ----

    #[test]
    fn resolve_window_default_is_last_30() {
        assert_eq!(
            resolve_game_clip_window(&default_window(), 862).unwrap(),
            (833, 862)
        );
    }

    #[test]
    fn resolve_window_turns_respected() {
        let req = WindowRequest {
            turns: Some(10),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (853, 862));
    }

    #[test]
    fn resolve_window_turns_limit_is_exactly_150() {
        // PR review round 2: the `turns` width limit at its boundary.
        // 150 resolves to a 150-wide window (not 149), and 151 clamps
        // to the SAME 150-wide window — including the from/to re-anchor
        // equivalence (the turns path and the explicit from+to path
        // agree on the widest possible window).
        for turns in [150, 151] {
            let req = WindowRequest {
                turns: Some(turns),
                ..Default::default()
            };
            assert_eq!(resolve_game_clip_window(&req, 199).unwrap(), (50, 199));
            assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (713, 862));
            let (from, to) = resolve_game_clip_window(&req, 862).unwrap();
            assert_eq!(to - from + 1, 150, "turns={turns} resolves to exactly 150");
        }
    }

    #[test]
    fn resolve_window_explicit_from_to() {
        let req = WindowRequest {
            from: Some(800),
            to: Some(862),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (800, 862));
    }

    #[test]
    fn resolve_window_out_of_range_clamps() {
        // to past the last turn clamps down.
        let req = WindowRequest {
            to: Some(9999),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (833, 862));
        // from below zero clamps to 0; the window then extends forward
        // from it (0..149).
        let req = WindowRequest {
            from: Some(-5),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (0, 149));
        // from past the last turn clamps down to a degenerate 1-turn
        // window — out-of-range is clamped, not an error.
        let req = WindowRequest {
            from: Some(900),
            to: Some(999),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (862, 862));
        // from alone past the last turn: same degenerate clamp.
        let req = WindowRequest {
            from: Some(9999),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (862, 862));
    }

    #[test]
    fn resolve_window_from_alone_extends_forward() {
        // PR review round 1: `--from` means "a window starting at this
        // turn" — the resolved window must CONTAIN the requested turn,
        // not re-anchor at the game's end (the old behavior resolved
        // from=100 alone to (713, 862), a window that drops turn 100).
        let req = WindowRequest {
            from: Some(100),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (100, 249));
        // Near the end: the window runs to the game's last turn.
        let req = WindowRequest {
            from: Some(800),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (800, 862));
        // A small game: the whole game from `from`.
        let req = WindowRequest {
            from: Some(2),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 5).unwrap(), (2, 5));
    }

    #[test]
    fn resolve_window_width_clamp_anchors_at_the_end() {
        let req = WindowRequest {
            from: Some(0),
            to: Some(862),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (713, 862));
    }

    #[test]
    fn resolve_window_turns_zero_or_negative_clamps_to_one() {
        let req = WindowRequest {
            turns: Some(0),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (862, 862));
        let req = WindowRequest {
            turns: Some(-5),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 862).unwrap(), (862, 862));
        // A game with fewer turns than the width: the whole game.
        let req = WindowRequest {
            turns: Some(0),
            ..Default::default()
        };
        assert_eq!(resolve_game_clip_window(&req, 5).unwrap(), (5, 5));
    }

    #[test]
    fn resolve_window_from_and_turns_is_an_error() {
        let req = WindowRequest {
            from: Some(800),
            turns: Some(10),
            ..Default::default()
        };
        assert!(resolve_game_clip_window(&req, 862).is_err());
    }

    #[test]
    fn resolve_window_inverted_explicit_window_is_an_error() {
        let req = WindowRequest {
            from: Some(800),
            to: Some(700),
            ..Default::default()
        };
        assert!(resolve_game_clip_window(&req, 862).is_err());
    }

    #[test]
    fn resolve_window_small_game_default_is_the_whole_game() {
        assert_eq!(
            resolve_game_clip_window(&default_window(), 5).unwrap(),
            (0, 5)
        );
    }

    // ---- B13: the object path (pure) ----

    #[test]
    fn game_clips_object_path() {
        let game_id = Uuid::nil();
        assert_eq!(
            game_clip_object_path(game_id, 833, 862, VideoVariant::Square, 1),
            format!("videos/games/{game_id}/833-862-square-v1.mp4")
        );
        assert_eq!(
            game_clip_object_path(game_id, 0, 1, VideoVariant::Vertical, 2),
            format!("videos/games/{game_id}/0-1-vertical-v2.mp4")
        );
    }

    // ---- B16: the roster builder (pure) ----

    fn db_snake(
        created_minutes_ago: i64,
        name: &str,
        color: &str,
    ) -> crate::models::game_battlesnake::GameBattlesnakeWithDetails {
        crate::models::game_battlesnake::GameBattlesnakeWithDetails {
            game_battlesnake_id: Uuid::new_v4(),
            game_id: Uuid::nil(),
            battlesnake_id: Uuid::new_v4(),
            placement: None,
            created_at: chrono::Utc::now() - chrono::Duration::minutes(created_minutes_ago),
            updated_at: chrono::Utc::now(),
            name: name.to_string(),
            url: "https://example.com".to_string(),
            engine_region: crate::models::battlesnake::EngineRegion::default(),
            user_id: Uuid::new_v4(),
            leaderboard_entry_id: None,
            color: color.to_string(),
            head: "default".to_string(),
            tail: "default".to_string(),
            owner_login: "owner".to_string(),
            owner_name: "Owner".to_string(),
            engine_proxy_backend: None,
        }
    }

    /// A db roster row whose `game_battlesnake_id` matches a frame
    /// snake id (frame snake `ID` == the UUID string) — for the
    /// out-marker predicate tests (DEV-3052).
    fn db_snake_with_id(
        id: Uuid,
        created_minutes_ago: i64,
        name: &str,
        color: &str,
    ) -> crate::models::game_battlesnake::GameBattlesnakeWithDetails {
        let mut snake = db_snake(created_minutes_ago, name, color);
        snake.game_battlesnake_id = id;
        snake
    }

    fn frame_snakes(count: usize) -> Option<EngineGameFrame> {
        if count == 0 {
            return None;
        }
        let mut frame = serde_json::from_value::<EngineGameFrame>(serde_json::json!({
            "Turn": 0,
            "Snakes": [],
            "Food": [],
            "Hazards": [],
        }))
        .unwrap();
        for i in 0..count {
            frame.snakes.push(crate::engine_models::EngineSnake {
                id: format!("s{i}"),
                name: format!("Frame Snake {i}"),
                url: None,
                body: vec![crate::engine_models::Point { x: 1, y: 1 }],
                health: 100,
                death: None,
                color: if i == 2 {
                    None
                } else {
                    Some("#38bdf8".to_string())
                },
                head_type: None,
                tail_type: None,
                latency: None,
                shout: None,
                squad: None,
                team: None,
                api_version: None,
                author: None,
                status_code: None,
                error: None,
                timing_micros: std::collections::HashMap::new(),
                is_bot: None,
                is_environment: None,
                proxy_url: None,
            });
        }
        Some(frame)
    }

    #[test]
    fn game_clip_roster_prefers_db_snakes_in_join_order() {
        // Join order is created_at ASC: later-joined snakes sort after.
        let db = vec![
            db_snake(1, "Second", "#ff3d8a"),
            db_snake(5, "First", "#38bdf8"),
        ];
        let entries = game_clip_roster_entries(&db, frame_snakes(2).as_ref());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "First");
        assert_eq!(entries[1].name, "Second");
        // The fixture frame's ids (s0/s1) match no db row, so the
        // colours come from the db rows themselves.
        assert_eq!(entries[0].color, crate::og::canvas::snake_color("#38bdf8"));
        // No deaths in the fixture frame: nothing is marked out.
        // Roster MEMBERSHIP comes from the db rows; the frame only
        // contributes deaths and colours by id (neither matches here:
        // fixture ids differ) — a 3-snake frame still yields the 2
        // rows, and the composed roster keeps the join order.
        let mut frames = vec![frame_snakes(3).unwrap()];
        let roster = resolve_clip_colors(&db, &mut frames, 0);
        assert_eq!(roster.len(), 2);
        assert_eq!(roster[0].name, "First");
        assert_eq!(roster[1].name, "Second");
    }

    #[test]
    fn game_clip_roster_caps_at_four_with_ellipsis() {
        let db: Vec<_> = (0..5)
            .map(|i| db_snake(i, &format!("Snake {i}"), "#ff3d8a"))
            .collect();
        let roster = resolve_clip_colors(&db, &mut [], 0);
        assert_eq!(roster.len(), 5);
        assert_eq!(roster[4].name, "…");
        assert_eq!(roster[4].color, crate::og::canvas::palette::muted());
        // The "…" line is never marked out (DEV-3052).
        assert!(roster[4].death.as_ref().map(|d| d.turn).is_none());
        // DEV-3066: resolution runs BEFORE the cap — five identical
        // declared colours split (the first keeps its colour, the
        // second gets a fallback).
        assert_eq!(roster[0].color, crate::og::canvas::snake_color("#ff3d8a"));
        assert_ne!(roster[1].color, roster[0].color);
        // Exactly 4: no ellipsis.
        let db: Vec<_> = (0..4)
            .map(|i| db_snake(i, &format!("Snake {i}"), "#ff3d8a"))
            .collect();
        let roster = resolve_clip_colors(&db, &mut [], 0);
        assert_eq!(roster.len(), 4);
        assert!(roster.iter().all(|s| s.name != "…"));

        // A death-bearing 6-snake frame through the fallback path: the
        // first 4 lines carry their out turns, the "…" line never does.
        let mut frame = frame_snakes(6).unwrap();
        for (i, snake) in frame.snakes.iter_mut().enumerate() {
            snake.death = Some(crate::engine_models::Death {
                cause: "snake-on-snake".to_string(),
                turn: i as i32 + 1,
                eliminated_by: None,
            });
        }
        frame.turn = 10;
        let roster = resolve_clip_colors(&[], &mut [frame], 10);
        assert_eq!(roster.len(), 5);
        assert_eq!(roster[4].name, "…");
        assert!(roster[4].death.as_ref().map(|d| d.turn).is_none());
        assert_eq!(roster[0].death.as_ref().map(|d| d.turn), Some(1));
        assert_eq!(roster[3].death.as_ref().map(|d| d.turn), Some(4));
    }

    #[test]
    fn game_clip_roster_falls_back_to_the_first_frame() {
        let mut frames = vec![frame_snakes(3).unwrap()];
        let entries = game_clip_roster_entries(&[], frames.first());
        // The fixture frame's snakes ARE the roster — the documented
        // fallback semantics (the frame string is the colour source on
        // this path; no db row exists to consult). The fixture
        // declares an exact-duplicate pair (s0/s1 both #38bdf8, s2
        // None) — the worn pair, pre-resolution.
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "Frame Snake 0");
        assert_eq!(entries[0].color, crate::og::canvas::snake_color("#38bdf8"));
        assert_eq!(entries[1].color, crate::og::canvas::snake_color("#38bdf8"));
        // A frame snake without a color gets the strict-parse gray
        // fallback (snake index 2 carries None).
        assert_ne!(entries[2].color, crate::og::canvas::snake_color("#38bdf8"));
        assert_eq!(entries[2].color, crate::og::canvas::snake_color(""));
        // No deaths in the fixture frame: nothing is marked out.

        // Post-resolution: the duplicate pair splits; the gray keeps
        // (farther than the threshold from every fallback entry and
        // from the kept blue). The cap is not hit.
        let roster = resolve_clip_colors(&[], &mut frames, 0);
        assert_eq!(roster.len(), 3);
        assert_eq!(roster[0].color, crate::og::canvas::snake_color("#38bdf8"));
        assert_ne!(roster[1].color, roster[0].color);
        assert_eq!(roster[2].color, crate::og::canvas::snake_color(""));

        // The frame rewrite: the unchanged snake keeps its ORIGINAL
        // declared string, the split snake's string is rewritten to
        // exactly the roster colour (the round-trip the board painter
        // re-parses), and the unchanged gray's None is untouched.
        assert_eq!(frames[0].snakes[0].color.as_deref(), Some("#38bdf8"));
        assert_eq!(
            frames[0].snakes[1].color.as_deref(),
            Some(crate::og::canvas::color_hex(roster[1].color).as_str())
        );
        assert!(frames[0].snakes[2].color.is_none());
    }

    /// DEV-3066: the roster entry's colour is the colour the snake
    /// WORE in the game — the first frame's declared colour by
    /// frame-snake id, falling back to the DB row's colour only when
    /// there is no frame entry (or the frame snake declares none).
    /// The frame string is the colour the board paints;
    /// `battlesnakes.color` is the snake's CURRENT customisation
    /// (DEFAULT ''), so the two diverge in prod (recoloured after the
    /// game, or never declared: the engine writes a generated hue
    /// into the frame).
    #[test]
    fn game_clip_roster_entries_use_the_frame_color_by_id() {
        let worn_id = Uuid::new_v4();
        let none_id = Uuid::new_v4();
        let db = vec![
            // The no-declared-colour prod case: the db colour is empty
            // (would render gray), but the frame declares #1f6feb.
            // (Join order is created_at ASC — oldest row first.)
            db_snake_with_id(worn_id, 2, "Worn", ""),
            // A frame snake with Color: null falls back to the db
            // row's colour.
            db_snake_with_id(none_id, 1, "None Declared", "#10b981"),
            // A db row with no matching frame snake keeps the db
            // colour (the board never paints it — no frame snake).
            db_snake(0, "No Frame Entry", "#d0c4b1"),
        ];
        let frame = serde_json::from_value::<EngineGameFrame>(serde_json::json!({
            "Turn": 0,
            "Snakes": [
                {
                    "ID": worn_id.to_string(),
                    "Name": "Frame Snake",
                    "URL": "",
                    "Body": [{"X": 1, "Y": 1}],
                    "Health": 100,
                    "Death": null,
                    "Color": "#1f6feb",
                    "HeadType": "default",
                    "TailType": "default",
                },
                {
                    "ID": none_id.to_string(),
                    "Name": "Frame Snake",
                    "URL": "",
                    "Body": [{"X": 2, "Y": 1}],
                    "Health": 100,
                    "Death": null,
                    "Color": null,
                    "HeadType": "default",
                    "TailType": "default",
                },
            ],
            "Food": [],
            "Hazards": [],
        }))
        .unwrap();
        let entries = game_clip_roster_entries(&db, Some(&frame));
        assert_eq!(entries.len(), 3);
        // Worn: the frame colour by id, not the gray the empty db
        // colour would give.
        assert_eq!(entries[0].color, crate::og::canvas::snake_color("#1f6feb"));
        // None-declared frame snake: falls back to the db row's colour.
        assert_eq!(entries[1].color, crate::og::canvas::snake_color("#10b981"));
        // No frame entry: keeps the db colour.
        assert_eq!(entries[2].color, crate::og::canvas::snake_color("#d0c4b1"));
    }

    /// DEV-3066: the composition test — deleting the entries step,
    /// the resolution step, or the apply_color_overrides call inside
    /// `resolve_clip_colors` fails it. The prod-duel shape with
    /// MATCHING ids and empty db colours: if the code wrongly used the
    /// db colours both entries would be gray and the first assertion
    /// fails.
    #[test]
    fn resolve_clip_colors_pins_the_wiring() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let db = vec![
            db_snake_with_id(a, 5, "UwuTek", ""),
            db_snake_with_id(b, 1, "NMC", ""),
        ];
        let duel_frame = |turn: i32| {
            serde_json::from_value::<EngineGameFrame>(serde_json::json!({
                "Turn": turn,
                "Snakes": [
                    {
                        "ID": a.to_string(),
                        "Name": "UwuTek",
                        "URL": "",
                        "Body": [{"X": 5, "Y": 5}],
                        "Health": 100,
                        "Death": null,
                        "Color": "#1f6feb",
                        "HeadType": "default",
                        "TailType": "default",
                    },
                    {
                        "ID": b.to_string(),
                        "Name": "NMC",
                        "URL": "",
                        "Body": [{"X": 15, "Y": 5}],
                        "Health": 100,
                        "Death": null,
                        "Color": "#0066cc",
                        "HeadType": "default",
                        "TailType": "default",
                    },
                ],
                "Food": [],
                "Hazards": [],
            }))
            .unwrap()
        };
        let mut frames = vec![duel_frame(0), duel_frame(1)];
        let roster = resolve_clip_colors(&db, &mut frames, 0);

        // The first snake keeps the WORN colour (join order: UwuTek's
        // row is older); the near-duplicate blue splits.
        assert_eq!(roster[0].name, "UwuTek");
        assert_eq!(roster[0].color, crate::og::canvas::snake_color("#1f6feb"));
        assert_ne!(roster[1].color, crate::og::canvas::snake_color("#0066cc"));
        assert_ne!(roster[1].color, roster[0].color);

        // Both frames: the unchanged snake keeps its ORIGINAL declared
        // string (the only-changed rule); the changed snake's string
        // is exactly the roster colour, re-declared — the round-trip
        // the board painter relies on.
        for frame in &frames {
            assert_eq!(frame.snakes[0].color.as_deref(), Some("#1f6feb"));
            assert_eq!(
                frame.snakes[1].color.as_deref(),
                Some(crate::og::canvas::color_hex(roster[1].color).as_str())
            );
        }
    }

    #[test]
    fn apply_color_overrides_rewrites_frame_colors() {
        let frame = |ids_colors: &[(&str, Option<&str>)]| {
            let snakes: Vec<serde_json::Value> = ids_colors
                .iter()
                .map(|(id, color)| {
                    serde_json::json!({
                        "ID": id,
                        "Name": id,
                        "URL": "",
                        "Body": [{"X": 1, "Y": 1}],
                        "Health": 100,
                        "Death": null,
                        "Color": color,
                        "HeadType": "default",
                        "TailType": "default",
                    })
                })
                .collect();
            serde_json::from_value::<EngineGameFrame>(serde_json::json!({
                "Turn": 0,
                "Snakes": snakes,
                "Food": [],
                "Hazards": [],
            }))
            .unwrap()
        };
        let build = || {
            frame(&[
                ("a", Some("#1f6feb")),
                ("b", Some("#0066cc")),
                ("c", Some("#FF3D8A")),
                ("d", None),
            ])
        };
        let mut frames = vec![build(), build()];
        let mut overrides = std::collections::HashMap::new();
        overrides.insert("b".to_string(), crate::og::canvas::snake_color("#ffd43b"));
        apply_color_overrides(&mut frames, &overrides);
        for frame in &frames {
            // Unchanged snake: keeps its original declared string.
            assert_eq!(frame.snakes[0].color.as_deref(), Some("#1f6feb"));
            // The overridden snake: rewritten to the strict lowercase
            // form of the override colour, and the string re-parses
            // to exactly that colour.
            assert_eq!(frame.snakes[1].color.as_deref(), Some("#ffd43b"));
            assert_eq!(
                crate::og::canvas::snake_color(
                    frame.snakes[1].color.as_deref().unwrap_or_default()
                ),
                crate::og::canvas::snake_color("#ffd43b")
            );
            // An unchanged snake's uppercase declared string is
            // untouched (the only-changed rule — board bytes don't
            // move for no visual reason).
            assert_eq!(frame.snakes[2].color.as_deref(), Some("#FF3D8A"));
            // An unchanged snake's None stays None.
            assert!(frame.snakes[3].color.is_none());
        }
    }

    #[test]
    fn game_clip_roster_empty_when_no_source() {
        assert!(game_clip_roster_entries(&[], None).is_empty());
        // And an empty frame's snake list.
        let empty_frame = serde_json::from_value::<EngineGameFrame>(serde_json::json!({
            "Turn": 0, "Snakes": [], "Food": [], "Hazards": [],
        }))
        .unwrap();
        assert!(game_clip_roster_entries(&[], Some(&empty_frame)).is_empty());
        // And the composed wiring over no frames.
        assert!(resolve_clip_colors(&[], &mut [], 0).is_empty());
    }

    /// DEV-3052: the out predicate — `out` is Some(turn) only for
    /// `Death.Turn <= first_turn` (the window's first RENDERED turn).
    /// `before` (4 < 5) and `exact` (5 == 5) are pre-window; `after`
    /// (6 > 5) is a live participant of the clip; `alive` never died.
    /// Both the DB path (deaths matched by frame snake id) and the
    /// fallback path (deaths straight off the frame snakes) apply the
    /// same predicate. A DB-roster snake with no frame entry (data
    /// inconsistency) renders as not-out.
    #[test]
    fn game_clip_roster_marks_pre_window_deaths_as_out() {
        let death = |turn: i32| {
            Some(crate::engine_models::Death {
                cause: "snake-on-snake".to_string(),
                turn,
                eliminated_by: None,
            })
        };
        let alive_id = Uuid::new_v4();
        let after_id = Uuid::new_v4();
        let before_id = Uuid::new_v4();
        let exact_id = Uuid::new_v4();
        let no_frame_id = Uuid::new_v4();
        let mut frame = frame_snakes(4).unwrap();
        frame.turn = 5;
        let cases = [
            (alive_id, None),
            (after_id, death(6)),
            (before_id, death(4)),
            (exact_id, death(5)),
        ];
        for (snake, (id, death)) in frame.snakes.iter_mut().zip(cases) {
            snake.id = id.to_string();
            snake.death = death;
        }

        // DB path: join order (created_at ASC) puts Alive first, then
        // After, Before, Exact. Four rows keep the roster under the
        // 4 + "…" cap, so every line is a real snake.
        let db = vec![
            db_snake_with_id(alive_id, 4, "Alive", "#10b981"),
            db_snake_with_id(after_id, 3, "After", "#1c7ed6"),
            db_snake_with_id(before_id, 2, "Before", "#a1e5ff"),
            db_snake_with_id(exact_id, 1, "Exact", "#d0c4b1"),
        ];
        // The composed roster keeps them through DEV-3066 resolution
        // — the frame colours here are near-duplicates that resolve,
        // but names and out markers never move.
        let mut resolve_frames = vec![frame.clone()];
        let composed = resolve_clip_colors(&db, &mut resolve_frames, 5);
        assert_eq!(composed.len(), 4);
        assert_eq!(composed[0].name, "Alive");
        assert_eq!(composed[0].death.as_ref().map(|d| d.turn), None);
        assert_eq!(composed[1].name, "After");
        assert_eq!(composed[1].death.as_ref().map(|d| d.turn), None);
        assert_eq!(composed[2].name, "Before");
        assert_eq!(composed[2].death.as_ref().map(|d| d.turn), Some(4));
        assert_eq!(composed[3].name, "Exact");
        assert_eq!(composed[3].death.as_ref().map(|d| d.turn), Some(5));

        // A DB row with no matching frame snake (data inconsistency),
        // kept to two rows so the cap's "…" line can't displace it.
        let no_frame_db = vec![
            db_snake_with_id(before_id, 1, "Before", "#a1e5ff"),
            db_snake_with_id(no_frame_id, 0, "No Frame Entry", "#88ff88"),
        ];
        let no_frame_roster = resolve_clip_colors(&no_frame_db, &mut [frame.clone()], 5);
        assert_eq!(no_frame_roster.len(), 2);
        assert_eq!(no_frame_roster[0].death.as_ref().map(|d| d.turn), Some(4));
        assert_eq!(no_frame_roster[1].name, "No Frame Entry");
        assert_eq!(
            no_frame_roster[1].death.as_ref().map(|d| d.turn),
            None,
            "a db row with no frame snake is not-out"
        );

        // Fallback path: the same predicate from the frame snakes
        // directly.
        let fallback = resolve_clip_colors(&[], &mut [frame], 5);
        assert_eq!(fallback.len(), 4);
        assert_eq!(fallback[0].death.as_ref().map(|d| d.turn), None);
        assert_eq!(fallback[1].death.as_ref().map(|d| d.turn), None);
        assert_eq!(fallback[2].death.as_ref().map(|d| d.turn), Some(4));
        assert_eq!(fallback[3].death.as_ref().map(|d| d.turn), Some(5));
    }

    /// The cache-invalidation pin: v9 = DEV-3117. Any later
    /// render-affecting change (including a geometry fast-follow)
    /// bumps the const AND this pin together — the cache key is
    /// (game, window, variant, render_version), so old rows keep
    /// serving old bytes.
    #[test]
    fn game_clip_render_version_is_9() {
        assert_eq!(GAME_CLIP_RENDER_VERSION, 9);
    }

    // ---- B2: request creates a row and enqueues a job ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn request_creates_row_and_enqueues_job(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;

        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row, got {outcome:?}");
        };
        assert!(enqueued);
        assert_eq!(row.status, "pending");
        assert_eq!(row.attempts, 0);
        // The canonical arena id: row.game_id == the arena game id.
        assert_eq!(row.game_id, game_id);
        // The default window over 30 turns: (0, 29).
        assert_eq!((row.from_turn, row.to_turn), (0, 29));

        // Exactly one RenderGameClipJob at -6, below a default-priority
        // control enqueue (game runners' 0) — the priority ordering is
        // visible in the same table.
        let jobs = clip_jobs(&pool, row.game_clip_id).await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0],
            ("RenderGameClipJob".to_string(), GAME_CLIP_JOB_PRIORITY)
        );
        crate::jobs::GameRunnerJob {
            game_id: Uuid::new_v4(),
        }
        .enqueue(state.clone(), "control".to_string(), None)
        .await
        .unwrap();
        let control: i32 =
            sqlx::query_scalar("SELECT priority FROM jobs WHERE name = 'GameRunnerJob' ORDER BY created_at DESC LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(control, 0, "the default priority is 0");
        assert!(GAME_CLIP_JOB_PRIORITY < control, "below game runners");
    }

    /// B2b (PR review round 2): the `turns` limit at its boundary,
    /// through the request path — the user's `--turns` knob and the
    /// render-cost bound. 150 resolves to exactly 150 turns (not 149)
    /// and 151 clamps to exactly 150, on the RETURNED row AND the stored
    /// row; both requests land on the same cache-key row (no second
    /// job, no second render). The overwide explicit from/to clamp is
    /// `resolve_window_width_clamp_anchors_at_the_end`; the plan
    /// arithmetic is `game_frame_plan_counts`.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn request_window_turns_limit_is_150_at_the_boundary(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        // 200 turns (0..199): the width, not the game's length, is the
        // binding constraint.
        let game_id = seeded_game(&pool, 200).await;

        // turns=150: the limit itself, unchanged.
        let req = WindowRequest {
            turns: Some(150),
            ..Default::default()
        };
        let outcome = request_game_clip(&state, game_id, &req, VideoVariant::Square, false)
            .await
            .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row, got {outcome:?}");
        };
        assert!(enqueued);
        assert_eq!((row.from_turn, row.to_turn), (50, 199));
        assert_eq!(row.to_turn - row.from_turn + 1, 150);
        // The stored row carries the resolved window too — the request
        // path's insert, not just the returned struct.
        let stored = sqlx::query_as::<_, (i32, i32)>(
            "SELECT from_turn, to_turn FROM game_clips WHERE game_clip_id = $1",
        )
        .bind(row.game_clip_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored, (50, 199));

        // turns=151: clamps to exactly 150 — the SAME resolved window,
        // so the same cache-key row: a cache hit, no second job.
        let req = WindowRequest {
            turns: Some(151),
            ..Default::default()
        };
        let outcome = request_game_clip(&state, game_id, &req, VideoVariant::Square, false)
            .await
            .unwrap();
        let GameClipRequestOutcome::Row {
            row: row_151,
            enqueued: enqueued_151,
        } = outcome
        else {
            panic!("expected a row, got {outcome:?}");
        };
        assert!(!enqueued_151, "151 clamps onto the 150 row: a cache hit");
        assert_eq!(row_151.game_clip_id, row.game_clip_id);
        assert_eq!((row_151.from_turn, row_151.to_turn), (50, 199));
        assert_eq!(row_151.to_turn - row_151.from_turn + 1, 150);

        // Exactly one row and one job for the game.
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM game_clips WHERE game_id = $1")
            .bind(game_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        let jobs = clip_jobs(&pool, row.game_clip_id).await;
        assert_eq!(jobs.len(), 1);
    }

    // ---- B3: a repeat request is a cache hit ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn repeat_request_is_a_cache_hit_no_second_job_no_second_render(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;

        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        let first_id = row.game_clip_id;
        render_game_clip(&state, first_id).await.unwrap();
        assert_eq!(row_state(&pool, first_id).await.unwrap().status, "rendered");

        // A second render no-ops: idempotent.
        let calls_before = seam(|s| *s.calls.get(&first_id).unwrap_or(&0));
        render_game_clip(&state, first_id).await.unwrap();
        let calls_after = seam(|s| *s.calls.get(&first_id).unwrap_or(&0));
        assert_eq!(calls_before, calls_after, "no second render");

        // The repeat request is the cache hit: same row, no new job.
        let jobs_before = clip_jobs(&pool, first_id).await.len();
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row");
        };
        assert!(!enqueued, "the cache hit enqueues nothing");
        assert_eq!(row.game_clip_id, first_id);
        assert_eq!(row.status, "rendered");
        assert_eq!(clip_jobs(&pool, first_id).await.len(), jobs_before);
        let calls_final = seam(|s| *s.calls.get(&first_id).unwrap_or(&0));
        assert_eq!(calls_before, calls_final, "no third render either");
    }

    // ---- B4: a repeat while pending does not enqueue ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn repeat_request_while_pending_does_not_enqueue(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;

        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        assert_eq!(clip_jobs(&pool, row.game_clip_id).await.len(), 1);

        // Second request without rendering: one row, one job, no second.
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row {
            row: second,
            enqueued,
        } = outcome
        else {
            panic!("expected a row");
        };
        assert!(!enqueued);
        assert_eq!(second.game_clip_id, row.game_clip_id);
        assert_eq!(clip_jobs(&pool, row.game_clip_id).await.len(), 1);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM game_clips WHERE game_id = $1")
            .bind(game_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "one row for one key");
    }

    // ---- B5: a pending row re-enqueues only when no live job ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pending_row_re_enqueues_only_when_no_live_job(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;

        // (a) The job row still sits unclaimed: a long queue wait is NOT
        // a lost job (liveness is the whole gate — staleness never
        // enters it, so the row's age is irrelevant).
        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { enqueued, .. } = outcome else {
            panic!("expected a row");
        };
        assert!(!enqueued, "a live job is a driver, whatever the row's age");
        assert_eq!(clip_jobs(&pool, row.game_clip_id).await.len(), 1);

        // (b) The job went missing (dead-lettered, lost, or an enqueue
        // that failed after the insert): re-enqueue exactly once.
        sqlx::query(
            "DELETE FROM jobs WHERE name = 'RenderGameClipJob' AND payload->>'game_clip_id' = $1",
        )
        .bind(row.game_clip_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { enqueued, .. } = outcome else {
            panic!("expected a row");
        };
        assert!(enqueued, "a missing job re-drives");
        assert_eq!(clip_jobs(&pool, row.game_clip_id).await.len(), 1);
        // A third immediate request does not enqueue again (the
        // re-enqueued job row answers the liveness check).
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { enqueued, .. } = outcome else {
            panic!("expected a row");
        };
        assert!(!enqueued);
        assert_eq!(clip_jobs(&pool, row.game_clip_id).await.len(), 1);
    }

    // ---- B6: render failures are terminal; --retry re-renders ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn render_failure_is_terminal_and_retry_renders_immediately(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;

        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        let id = row.game_clip_id;

        // Fail the first render attempt through the seam.
        seam(|s| s.fail_render.insert(id));
        render_game_clip(&state, id).await.unwrap();
        let state_after = row_state(&pool, id).await.unwrap();
        assert_eq!(state_after.status, "failed");
        assert_eq!(state_after.attempts, 1, "terminal on the FIRST attempt");
        let events = clip_events(id);
        assert_eq!(events.len(), 1, "exactly one failure event");
        assert_eq!(events[0].get("result").map(String::as_str), Some("failed"));
        // No object stored. (The row came from request_game_clip, so it
        // lives at the const's version.)
        let object = state
            .object_store
            .get(&game_clip_object_path(
                game_id,
                0,
                29,
                VideoVariant::Square,
                GAME_CLIP_RENDER_VERSION,
            ))
            .await
            .unwrap();
        assert!(object.is_none());

        // A repeat POST without retry: the failed status is the answer.
        // (The job row from the original request is still in `jobs` — a
        // direct render call bypasses cja's worker, which is what deletes
        // it on Ok — so the honest assertion is "no NEW job".)
        let jobs_before = clip_jobs(&pool, id).await.len();
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row");
        };
        assert!(!enqueued);
        assert_eq!(row.status, "failed");
        assert_eq!(row.attempts, 1, "attempts unchanged");
        assert_eq!(
            clip_jobs(&pool, id).await.len(),
            jobs_before,
            "no silent re-burn"
        );

        // Retry: reset and enqueue; the reset NULLs last_attempt_at (the
        // load-bearing lease release).
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            true,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row");
        };
        assert!(enqueued);
        assert_eq!(row.status, "pending");
        assert_eq!(row.attempts, 0);
        let last_attempt_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT last_attempt_at FROM game_clips WHERE game_clip_id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            last_attempt_at.is_none(),
            "the retry reset must NULL last_attempt_at (the lease release)"
        );

        // The retry renders immediately — the assertion that proves the
        // reset's NULL actually opened the claim lease.
        seam(|s| s.fail_render.remove(&id));
        render_game_clip(&state, id).await.unwrap();
        assert_eq!(row_state(&pool, id).await.unwrap().status, "rendered");
        let events = clip_events(id);
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1].get("result").map(String::as_str),
            Some("rendered")
        );
    }

    // ---- B7: refusals and canonical-id resolution ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn request_refusals_and_canonical_id_resolution(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;

        // Unknown game.
        let outcome = request_game_clip(
            &state,
            Uuid::new_v4(),
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, GameClipRequestOutcome::UnknownGame));

        // Unfinished: running and failed both refuse.
        let running = game(&pool, "running").await;
        let outcome = request_game_clip(
            &state,
            running,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, GameClipRequestOutcome::Unfinished));
        let failed = game(&pool, "failed").await;
        let outcome = request_game_clip(
            &state,
            failed,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, GameClipRequestOutcome::Unfinished));

        // Hidden: a private leaderboard link hides the game.
        let hidden = seeded_game(&pool, 30).await;
        hide_game(&pool, hidden).await;
        let outcome = request_game_clip(
            &state,
            hidden,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, GameClipRequestOutcome::Hidden));

        // Frameless: a finished game with no turn rows.
        let owner = user(&pool).await;
        let rufus = snake(&pool, owner, "Rufus").await;
        let frameless = game(&pool, "finished").await;
        participant(&pool, frameless, rufus, 1).await;
        let outcome = request_game_clip(
            &state,
            frameless,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, GameClipRequestOutcome::Frameless));

        // A hidden game with an engine_game_id, requested BY ITS PLAY ID:
        // the canonical-id guard (game_is_hidden must see the arena id,
        // or a Play-id request sails through the privacy gate).
        let hidden_play = game_with_engine_id(&pool, "play-hidden-0001").await;
        hide_game(&pool, hidden_play).await;
        let play_id = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
        sqlx::query("UPDATE games SET engine_game_id = $1 WHERE game_id = $2")
            .bind(play_id.to_string())
            .bind(hidden_play)
            .execute(&pool)
            .await
            .unwrap();
        let outcome = request_game_clip(
            &state,
            play_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, GameClipRequestOutcome::Hidden),
            "a Play-id request must not bypass the privacy gate"
        );

        // A public game requested by its Play id: the row's game_id is
        // the ARENA id, and the cache key never splits by id kind.
        let arena_id = game_with_engine_id(&pool, "play-public-0002").await;
        let owner = user(&pool).await;
        let rufus = snake(&pool, owner, "Rufus").await;
        participant(&pool, arena_id, rufus, 1).await;
        for turn in 0..30 {
            seed_turn(&pool, arena_id, turn).await;
        }
        let play_id = Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap();
        sqlx::query("UPDATE games SET engine_game_id = $1 WHERE game_id = $2")
            .bind(play_id.to_string())
            .bind(arena_id)
            .execute(&pool)
            .await
            .unwrap();
        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            play_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        assert_eq!(row.game_id, arena_id, "the canonical arena id");
        // By the arena id: the SAME row (the cache key never splits).
        let outcome = request_game_clip(
            &state,
            arena_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row {
            row: arena_row,
            enqueued,
        } = outcome
        else {
            panic!("expected a row");
        };
        assert_eq!(arena_row.game_clip_id, row.game_clip_id);
        assert!(!enqueued, "the second request is a no-op fetch");
    }

    // ---- B8: end-to-end render, both variants ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn renders_game_clip_end_to_end(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;

        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        render_game_clip(&state, row.game_clip_id).await.unwrap();
        let state_after = row_state(&pool, row.game_clip_id).await.unwrap();
        assert_eq!(state_after.status, "rendered");
        assert!(state_after.byte_size.unwrap() > 0);
        assert!(state_after.render_ms.unwrap() >= 0);

        // The object exists at the row's path and parses as a faststart
        // 1080x1080 MP4.
        let path = game_clip_object_path(
            game_id,
            0,
            29,
            VideoVariant::Square,
            GAME_CLIP_RENDER_VERSION,
        );
        let bytes = store.get(&path).await.unwrap().expect("stored object");
        let parsed = crate::video::parse_mp4(&bytes);
        assert_eq!(parsed.tracks.len(), 1);
        assert_eq!(
            (
                u32::from(parsed.tracks[0].width),
                u32::from(parsed.tracks[0].height)
            ),
            (1080, 1080)
        );
        let moov_at = parsed.top_level.iter().position(|b| b == "moov").unwrap();
        let mdat_at = parsed.top_level.iter().position(|b| b == "mdat").unwrap();
        assert!(moov_at < mdat_at);

        // One rendered event with the full field set.
        let events = clip_events(row.game_clip_id);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.get("result").map(String::as_str), Some("rendered"));
        assert_eq!(
            event.get("game_id").map(String::as_str),
            Some(game_id.to_string().as_str())
        );
        assert_eq!(event.get("from_turn").map(String::as_str), Some("0"));
        assert_eq!(event.get("to_turn").map(String::as_str), Some("29"));
        assert_eq!(event.get("variant").map(String::as_str), Some("square"));

        // The vertical twin renders 1080x1920 at its own path.
        let GameClipRequestOutcome::Row { row: vrow, .. } = request_game_clip(
            &state,
            game_id,
            &WindowRequest {
                turns: Some(30),
                ..Default::default()
            },
            VideoVariant::Vertical,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        assert_eq!((vrow.from_turn, vrow.to_turn), (0, 29));
        render_game_clip(&state, vrow.game_clip_id).await.unwrap();
        let vpath = game_clip_object_path(
            game_id,
            0,
            29,
            VideoVariant::Vertical,
            GAME_CLIP_RENDER_VERSION,
        );
        let vbytes = store.get(&vpath).await.unwrap().expect("vertical object");
        let vparsed = crate::video::parse_mp4(&vbytes);
        assert_eq!(
            (
                u32::from(vparsed.tracks[0].width),
                u32::from(vparsed.tracks[0].height)
            ),
            (1080, 1920)
        );
    }

    // ---- B9: hidden at render deletes pending rows ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn hidden_at_render_deletes_pending_rows(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;

        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        // Hide between request and render.
        hide_game(&pool, game_id).await;
        render_game_clip(&state, row.game_clip_id).await.unwrap();

        // The game's pending rows are gone; no object; no event.
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM game_clips WHERE game_id = $1 AND status = 'pending'",
        )
        .bind(game_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0);
        let object = store
            .get(&game_clip_object_path(
                game_id,
                0,
                29,
                VideoVariant::Square,
                GAME_CLIP_RENDER_VERSION,
            ))
            .await
            .unwrap();
        assert!(object.is_none());
        assert!(clip_events(row.game_clip_id).is_empty());

        // Flipping back public and a new request re-creates the row.
        sqlx::query("DELETE FROM leaderboard_games WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { .. } = outcome else {
            panic!("expected a row after flipping public");
        };
    }

    // ---- B10: a game deleted between request and render ----

    /// Two facts: (a) the FK cascade deletes the pending clip row with
    /// the game (nothing strands — the row-lookup no-ops); (b) a row
    /// whose game vanished WITHOUT the cascade (the delete ran with the
    /// games-side FK trigger disabled — hand-mangled state) is
    /// terminal-failed at render with one `game_clip_rendered`
    /// result=failed event (the plan's "game row gone → terminal fail"
    /// arm, defense-in-depth).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_game_cascades_the_row_or_fails_it_at_render(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;
        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        let id = row.game_clip_id;

        // (a) The normal path: deleting the game cascades the clip row.
        sqlx::query("DELETE FROM games WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            row_state(&pool, id).await.is_none(),
            "the FK cascade took the clip row with the game"
        );
        // The re-run no-ops: no row to fail, no event.
        render_game_clip(&state, id).await.unwrap();
        assert!(clip_events(id).is_empty());

        // (b) Defense-in-depth: the game vanished without the cascade
        // (the delete ran with the games-side FK trigger disabled, so
        // the clip row survived) — the render terminal-fails it.
        let game_id = seeded_game(&pool, 30).await;
        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        let id = row.game_clip_id;
        sqlx::query("ALTER TABLE games DISABLE TRIGGER ALL")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM games WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE games ENABLE TRIGGER ALL")
            .execute(&pool)
            .await
            .unwrap();
        render_game_clip(&state, id).await.unwrap();
        assert_eq!(row_state(&pool, id).await.unwrap().status, "failed");
        let events = clip_events(id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].get("result").map(String::as_str), Some("failed"));
    }

    // ---- B11: hand-seeded unfinished rows terminal-fail at render ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn render_refuses_unfinished_row(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = clip_state(&pool).await;
        let game_id = game(&pool, "running").await;
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO game_clips (game_id, from_turn, to_turn, variant, render_version, status) VALUES ($1, 0, 0, 'square', 1, 'pending') RETURNING game_clip_id",
        )
        .bind(game_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        render_game_clip(&state, id).await.unwrap();
        assert_eq!(row_state(&pool, id).await.unwrap().status, "failed");
        // The path's literal 1 is the row's own hand-seeded version — a
        // stale-version row is exactly what prod accumulates after a
        // bump, and the renderer writes at row.render_version, so a v2
        // path here could never receive an object (vacuous pass).
        let object = store
            .get(&game_clip_object_path(
                game_id,
                0,
                0,
                VideoVariant::Square,
                1,
            ))
            .await
            .unwrap();
        assert!(object.is_none());
    }

    // ---- B12: a window whose DB frames are partially pruned ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn window_shorter_than_requested_renders_what_exists(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;
        // The DB lost the middle frames (a partial prune).
        sqlx::query("DELETE FROM turns WHERE game_id = $1 AND turn_number BETWEEN 10 AND 20")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();

        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        assert_eq!((row.from_turn, row.to_turn), (0, 29));
        render_game_clip(&state, row.game_clip_id).await.unwrap();
        let state_after = row_state(&pool, row.game_clip_id).await.unwrap();
        assert_eq!(state_after.status, "rendered");
        // The render is shorter than requested (19 frames, not 30) — a
        // document-the-shorter-render assertion.
        let path = game_clip_object_path(
            game_id,
            0,
            29,
            VideoVariant::Square,
            GAME_CLIP_RENDER_VERSION,
        );
        let bytes = store.get(&path).await.unwrap().expect("stored object");
        let parsed = crate::video::parse_mp4(&bytes);
        // The short plan under cfg(test): 3 + 5 + 18*2 = 44.
        assert_eq!(
            parsed.tracks[0].sample_count,
            game_clip_frame_plan().total_frames(19)
        );
    }

    // ---- B14: the dropped-attempt cap at request time ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pending_row_beyond_dropped_attempt_cap_fails_at_request(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;
        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        let id = row.game_clip_id;

        // The dropped-attempt shape: five claimed attempts that never
        // resolved, no live driver.
        sqlx::query("UPDATE game_clips SET attempts = 5 WHERE game_clip_id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "DELETE FROM jobs WHERE name = 'RenderGameClipJob' AND payload->>'game_clip_id' = $1",
        )
        .bind(id.to_string())
        .execute(&pool)
        .await
        .unwrap();

        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row");
        };
        assert_eq!(row.status, "failed");
        assert!(!enqueued);
        assert_eq!(clip_jobs(&pool, id).await.len(), 0, "no new job");
        let events = clip_events(id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].get("result").map(String::as_str), Some("failed"));

        // The retry is the way out of the capped failure, and it claims
        // immediately (the reset NULLs the claim lease).
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            true,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row");
        };
        assert!(enqueued);
        assert_eq!(row.status, "pending");
        assert_eq!(row.attempts, 0);
        let last_attempt_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT last_attempt_at FROM game_clips WHERE game_clip_id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(last_attempt_at.is_none());
        render_game_clip(&state, id).await.unwrap();
        assert_eq!(row_state(&pool, id).await.unwrap().status, "rendered");

        // The cap boundary is >=: the same shape with attempts = 4 (under
        // the cap) re-enqueues instead of failing. A second row with a
        // different window, so the rendered row above stays the
        // cache-hit key.
        let under_id = Uuid::new_v4();
        // The row's render_version is the const: the request below
        // looks it up by the (game, window, variant, render_version)
        // cache key, so a hand-seeded stale version would MISS and
        // create a fresh row instead of finding this one.
        sqlx::query(
            "INSERT INTO game_clips (game_clip_id, game_id, from_turn, to_turn, variant, render_version, status, attempts)
             VALUES ($1, $2, 1, 29, 'square', $3, 'pending', 4)",
        )
        .bind(under_id)
        .bind(game_id)
        .bind(GAME_CLIP_RENDER_VERSION)
        .execute(&pool)
        .await
        .unwrap();
        let window = WindowRequest {
            from: Some(1),
            to: Some(29),
            turns: None,
        };
        let outcome = request_game_clip(&state, game_id, &window, VideoVariant::Square, false)
            .await
            .unwrap();
        let GameClipRequestOutcome::Row { row, enqueued } = outcome else {
            panic!("expected a row");
        };
        assert!(enqueued, "attempts = 4 (under the cap of 5) re-enqueues");
        assert_eq!(row.game_clip_id, under_id);
    }

    // ---- B17 (PR review round 1): a lease-held pending row keeps its
    // driver — the process-death recovery path ----

    /// The MAJOR round-1 finding: a render claimed by a process that
    /// died mid-render (deploy, OOM, recycle) is re-run by cja's
    /// reclaim within minutes. The old code returned Ok from the
    /// lease-refused claim, so cja DELETED the job row — the only
    /// driver — leaving the row pending for ~45 min with no re-render
    /// path (the CLI's `--wait` polls pending into its timeout and the
    /// retry flag only acts on failed rows). The re-run must return Err
    /// so the job row survives cja's backoff and retries until the
    /// claim lease elapses.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn lease_held_pending_row_keeps_its_driver_and_reclaims_after_the_lease(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = clip_state(&pool).await;
        let game_id = seeded_game(&pool, 30).await;
        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        let id = row.game_clip_id;

        // The process-death shape: an attempt claimed the row (the lease
        // is held from NOW) and its process died mid-render. cja's
        // reclaim re-runs the job — the re-run hits the lease.
        sqlx::query(
            "UPDATE game_clips SET attempts = 1, last_attempt_at = NOW() WHERE game_clip_id = $1",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        let result = render_game_clip(&state, id).await;
        assert!(
            result.is_err(),
            "a lease-refused re-run must return Err (cja keeps the job row and \
             retries after backoff) — returning Ok deletes the only driver"
        );
        // The row is untouched: pending, still one claimed attempt, no
        // failure event for a deferred attempt.
        let state_after = row_state(&pool, id).await.unwrap();
        assert_eq!(state_after.status, "pending");
        assert_eq!(state_after.attempts, 1);
        assert!(clip_events(id).is_empty());

        // While the re-run's job row is alive (in cja's backoff), a
        // request sees a live driver and does not enqueue a second one.
        let outcome = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap();
        let GameClipRequestOutcome::Row { enqueued, .. } = outcome else {
            panic!("expected a row");
        };
        assert!(!enqueued);
        assert_eq!(clip_jobs(&pool, id).await.len(), 1);

        // After the lease elapses, the re-run claims and renders.
        sqlx::query(
            "UPDATE game_clips SET last_attempt_at = NOW() - make_interval(secs => $1) WHERE game_clip_id = $2",
        )
        .bind(GAME_CLIP_ATTEMPT_LEASE_SECS + 1.0)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        render_game_clip(&state, id).await.unwrap();
        assert_eq!(row_state(&pool, id).await.unwrap().status, "rendered");
    }

    // ---- B15: archive-served native games render from the archive ----

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn archive_served_native_game_renders_from_the_archive(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let store = std::sync::Arc::new(crate::object_store::InMemoryObjectStore::default());
        let state = crate::routes::game::api::fixtures::archived_state(pool.clone(), store.clone());

        // The pruned-native shape: no `turns` rows, the object in the
        // (shared) store.
        let (game_id, _game_battlesnake_id) =
            crate::routes::game::api::fixtures::fixture_native_game(&pool)
                .await
                .unwrap();
        let native_path = format!("native/2026/10/31/{game_id}.json.zst");
        let snake_id = _game_battlesnake_id;
        store
            .put(
                &native_path,
                crate::routes::game::api::fixtures::native_archive(
                    &game_id.to_string(),
                    &snake_id.to_string(),
                ),
            )
            .await
            .unwrap();
        // The backup mark (what NativeGameBackupJob records ~1h after
        // finish — the game-api fixture tests do the same UPDATE):
        // serves_from_archive needs the row's gcs_path, and the fixture
        // inserts the game WITHOUT archive pointers.
        sqlx::query(
            "UPDATE games SET archived_at = NOW(), gcs_path = $1, archive_version = 2 WHERE game_id = $2",
        )
        .bind(&native_path)
        .bind(game_id)
        .execute(&pool)
        .await
        .unwrap();
        let turns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM turns WHERE game_id = $1")
            .bind(game_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(turns, 0, "the native fixture has no turns rows");

        // game_last_turn resolves from the archived object's last frame
        // (Turn 1), so the default window is (0, 1).
        let GameClipRequestOutcome::Row { row, .. } = request_game_clip(
            &state,
            game_id,
            &default_window(),
            VideoVariant::Square,
            false,
        )
        .await
        .unwrap() else {
            panic!("expected a row");
        };
        assert_eq!((row.from_turn, row.to_turn), (0, 1));

        // The render loads through frames_for_window — the DB never
        // touched.
        render_game_clip(&state, row.game_clip_id).await.unwrap();
        assert_eq!(
            row_state(&pool, row.game_clip_id).await.unwrap().status,
            "rendered"
        );
        let path = game_clip_object_path(
            game_id,
            0,
            1,
            VideoVariant::Square,
            GAME_CLIP_RENDER_VERSION,
        );
        let bytes = store.get(&path).await.unwrap().expect("stored object");
        let parsed = crate::video::parse_mp4(&bytes);
        assert_eq!(parsed.top_level.first().map(String::as_str), Some("ftyp"));
        let moov_at = parsed.top_level.iter().position(|b| b == "moov").unwrap();
        let mdat_at = parsed.top_level.iter().position(|b| b == "mdat").unwrap();
        assert!(moov_at < mdat_at);
    }

    #[test]
    fn cliffhanger_counts_survivors_at_cutoff_without_roster() {
        use crate::models::game::GameType::{Solo, Standard};
        let mut frame = frame_snakes(4).unwrap();
        frame.turn = 9;
        for (snake, turn) in frame.snakes.iter_mut().zip([8, 9, 10]) {
            snake.death = Some(crate::engine_models::Death {
                turn,
                cause: "hazard".into(),
                eliminated_by: None,
            });
        }
        assert!(matches!(
            clip_result(&Standard, Some(10), &frame, &[]),
            Some((9, GameClipResult::Cliffhanger { survivors: 2 }))
        ));

        let solo = frame_snakes(1).unwrap();
        assert!(matches!(
            clip_result(&Solo, Some(1), &solo, &[]),
            Some((0, GameClipResult::Cliffhanger { survivors: 1 }))
        ));
        assert!(clip_result(&Solo, Some(0), &solo, &[]).is_none());
    }

    fn project_roster(
        frames: &[EngineGameFrame],
        full: &[RosterSnake],
    ) -> crate::video::GameClipTimeline {
        let game = GameCardContent {
            roster: cap_roster(full.iter().cloned()),
            result: None,
            kicker: String::new(),
            title: String::new(),
            url: String::new(),
        };
        crate::video::game_clip_timeline(
            GAME_CLIP_RENDER_VERSION,
            frames,
            game_clip_frame_plan(),
            game,
            full,
        )
        .unwrap()
    }

    #[test]
    fn timeline_keeps_victim_beyond_cap_and_excludes_snapshot() {
        let mut first = frame_snakes(5).unwrap();
        first.turn = 3;
        first.snakes[0].death = Some(crate::engine_models::Death {
            turn: 3,
            cause: "hazard".into(),
            eliminated_by: None,
        });
        let mut last = first.clone();
        last.turn = 9;
        last.snakes[4].death = Some(crate::engine_models::Death {
            turn: 7,
            cause: "snake-on-snake".into(),
            eliminated_by: Some("s1".into()),
        });
        let mut frames = [first, last];
        let full = resolve_full_roster(&[], &mut frames, 3);
        assert_eq!(full[4].id.as_deref(), Some("s4"));
        let capped = cap_roster(full.iter().cloned());
        assert_eq!(capped[4].name, "…");
        assert!(capped[4].id.is_none());
        let timeline = project_roster(&frames, &full);
        assert_eq!(
            serde_json::to_value(timeline.eliminations).unwrap(),
            serde_json::json!([
                {"snake_name":"Frame Snake 4","turn":7,"cause":"snake-on-snake","t_s":0.067}
            ])
        );
    }

    #[test]
    fn timeline_and_result_follow_frame_ids() {
        use crate::models::game::GameType::{Solo, Standard};
        let mut first = frame_snakes(2).unwrap();
        for s in &mut first.snakes {
            s.name = "same".into();
        }
        let death = crate::engine_models::Death {
            turn: 4,
            cause: "hazard".into(),
            eliminated_by: None,
        };
        first.snakes[0].death = Some(death.clone());
        let mut last = first.clone();
        last.turn = 9;
        last.snakes.reverse();
        let mut frames = [first.clone(), last.clone(), last.clone()];
        let roster = resolve_clip_colors(&[], &mut frames, 0);
        assert_eq!(roster[0].id.as_deref(), Some("s0"));
        let d = roster[0].death.as_ref().unwrap();
        assert_eq!(
            (d.turn, d.frame_index, d.cause.as_str()),
            (4, Some(1), "hazard")
        );
        let timeline = project_roster(&frames, &roster);
        assert_eq!(timeline.eliminations.len(), 1);
        let cue = &timeline.eliminations[0];
        assert_eq!(
            (cue.turn, cue.cause.as_str(), cue.t_s),
            (4, "hazard", timeline.turns[1].start_s)
        );
        assert!(roster[1].death.is_none());
        assert!(clip_result(&Standard, Some(0), &first, &roster).is_none());
        assert!(
            matches!(clip_result(&Standard,Some(9),&last,&roster),Some((9,GameClipResult::Winner(id))) if id=="s1")
        );
        for turn in [None, Some(8)] {
            assert!(clip_result(&Standard, turn, &last, &roster).is_none());
        }
        assert!(matches!(
            clip_result(&Standard, Some(10), &last, &roster),
            Some((9, GameClipResult::Cliffhanger { survivors: 1 }))
        ));
        assert!(clip_result(&Solo, Some(9), &last, &roster).is_none());
        last.snakes[0].death = Some(death);
        assert!(clip_result(&Standard, Some(10), &last, &roster).is_none());
        assert!(matches!(
            clip_result(&Standard, Some(9), &last, &roster),
            Some((9, GameClipResult::Draw))
        ));
        for id in ["", "s0", "missing"] {
            last.snakes[0].id = id.into();
            assert!(clip_result(&Standard, Some(9), &last, &roster).is_none());
        }
        last.snakes.remove(0);
        for kind in [Standard, Solo] {
            assert!(clip_result(&kind, Some(9), &last, &roster[..1]).is_none());
        }
    }

    #[test]
    fn collision_opponent_uses_resolved_uncapped_roster() {
        let roster = |count, cause: &str, id: Option<&str>| {
            let mut first = frame_snakes(count).unwrap();
            for snake in &mut first.snakes {
                snake.color = Some("#1f6feb".into());
            }
            let mut last = first.clone();
            last.turn = 4;
            last.snakes[0].death = Some(crate::engine_models::Death {
                turn: 4,
                cause: cause.into(),
                eliminated_by: id.map(str::to_owned),
            });
            resolve_clip_colors(&[], &mut [first, last], 0)
        };
        for id in [
            None,
            Some(""),
            Some(" "),
            Some("missing"),
            Some("s0"),
            Some(" s1 "),
        ] {
            let rows = roster(2, "snake-collision", id);
            assert!(rows[0].death.as_ref().unwrap().opponent.is_none());
        }
        let rows = roster(2, "hazard", Some("s1"));
        assert!(rows[0].death.as_ref().unwrap().opponent.is_none());
        for cause in [" snake-on-snake ", "snake-collision", "head-collision"] {
            let rows = roster(2, cause, Some("s1"));
            let o = rows[0].death.as_ref().unwrap().opponent.as_ref().unwrap();
            assert_eq!(o.name, rows[1].name);
            assert_eq!(o.color, rows[1].color);
            assert_ne!(o.color, crate::og::canvas::snake_color("#1f6feb"));
        }
        let rows = roster(5, "head-collision", Some("s4"));
        assert!(rows.iter().all(|s| s.id.as_deref() != Some("s4")));
        let death = rows[0].death.as_ref().unwrap();
        assert_eq!(
            death.opponent.as_ref().map(|o| o.name.as_str()),
            Some("Frame Snake 4")
        );
    }
}
