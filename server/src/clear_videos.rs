//! Branded MP4s for challenge and moment clears (DEV-2870): swept from
//! live clears, rendered in the background through [`crate::video`],
//! stored in the game-backups bucket, and served as stored bytes by the
//! clear share pages. PR 2's clips pipeline shape with a variant axis:
//! one row per (clear, variant), a sweep with per-tick and backlog
//! bounds, cja-enqueued render jobs, and the same claim/lease/
//! terminal-fail state machine.
//!
//! A render is minutes of CPU on arena's one vCPU, so the paint/encode
//! runs on a dedicated OS thread at nice 19 (see
//! [`encode_on_low_priority_thread`]) — the game engine always wins the
//! CPU; cja's job priority only orders claims, and
//! `RenderClearVideoJob::CONCURRENCY = PerProcess(1)` caps concurrency
//! at one video render per process (the DEV-2817 OOM guard).

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context as _, bail, eyre};
use uuid::Uuid;

use cja::jobs::Job as _;

use crate::engine_models::EngineGameFrame;
use crate::models::game::GameRow;
use crate::state::AppState;
use crate::video::{FramePlan, MAX_RENDER_CPU_SECS, VideoContent, VideoSpec, VideoVariant};

/// Render attempts before a video is terminally failed.
const CLEAR_VIDEO_MAX_ATTEMPTS: i32 = 3;
/// Render jobs enqueue one notch below clip renders (−5): strictly
/// below game runners per the task, GIF clips keep their head start.
const CLEAR_VIDEO_JOB_PRIORITY: i32 = -6;
/// Attempt lease: a video render runs minutes (not the GIF's 2.2 s), so
/// the lease must outlive it; shorter than the sweep's stale window so
/// a reclaimed re-run can always re-claim.
const CLEAR_VIDEO_ATTEMPT_LEASE_SECS: f64 = 600.0;
/// A pending row whose render job went missing is re-driven after this
/// long (== the job's MAX_RUNTIME: past that cja has reclaimed it).
const CLEAR_VIDEO_STALE_AFTER_SECS: f64 = 900.0;
/// New subjects per sweep tick (a subject inserts up to two variant
/// rows).
const CLEAR_VIDEO_SWEEP_BATCH: i64 = 2;
/// The sweep inserts nothing new while this many rows are pending.
/// Bounds queue depth only — renders serialize per process through the
/// single RenderClearVideoJob's PerProcess(1), enforced at claim.
const CLEAR_VIDEO_MAX_PENDING: i64 = 4;
/// The render thread's nice value: minutes of paint/encode must not
/// compete with game runners at equal priority on the shared vCPU (the
/// studio worker's accepted posture — best effort, never unsafe).
const CLEAR_VIDEO_RENDER_NICE: i32 = 19;

/// One video's subject: the clear whose branded video this is. Object
/// paths and Eyes event id fields derive from the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoSubject {
    ChallengeClear(Uuid),
    MomentClear(Uuid),
}

impl VideoSubject {
    /// The stored-object key, namespaced by source and suffixed by the
    /// variant: ids from different sources never collide.
    pub(crate) fn object_path(self, variant: VideoVariant) -> String {
        match self {
            Self::ChallengeClear(id) => {
                format!("videos/challenges/{id}-{}.mp4", variant.key())
            }
            Self::MomentClear(id) => format!("videos/moments/{id}-{}.mp4", variant.key()),
        }
    }

    /// The subject row's id: the Eyes event value.
    pub(crate) fn subject_id(self) -> Uuid {
        match self {
            Self::ChallengeClear(id) | Self::MomentClear(id) => id,
        }
    }
}

/// Resolve a clear_videos row's (source, subject columns) into a
/// subject. The table CHECKs make every combination but one
/// unrepresentable; the Err arm exists for unparseable source strings
/// only.
fn row_subject(
    source: &str,
    challenge_clear_id: Option<Uuid>,
    moment_clear_id: Option<Uuid>,
) -> cja::Result<VideoSubject> {
    match (source, challenge_clear_id, moment_clear_id) {
        ("challenge", Some(id), None) => Ok(VideoSubject::ChallengeClear(id)),
        ("moment", None, Some(id)) => Ok(VideoSubject::MomentClear(id)),
        _ => Err(eyre!(
            "Invalid clear_videos row: source {source:?} disagrees with its subject columns"
        )),
    }
}

/// The stored-object path of a rendered variant for one subject, or
/// None (pending/failed/never). The clear share pages and video routes
/// call this.
pub(crate) async fn rendered_video_object_path(
    pool: &sqlx::PgPool,
    subject: VideoSubject,
    variant: VideoVariant,
) -> cja::Result<Option<String>> {
    let rendered = match subject {
        VideoSubject::ChallengeClear(id) => sqlx::query!(
            "SELECT 1 AS one FROM clear_videos
             WHERE challenge_clear_id = $1 AND variant = $2 AND status = 'rendered'",
            id,
            variant.key(),
        )
        .fetch_optional(pool)
        .await
        .wrap_err("Failed to read challenge clear video row")?
        .is_some(),
        VideoSubject::MomentClear(id) => sqlx::query!(
            "SELECT 1 AS one FROM clear_videos
             WHERE moment_clear_id = $1 AND variant = $2 AND status = 'rendered'",
            id,
            variant.key(),
        )
        .fetch_optional(pool)
        .await
        .wrap_err("Failed to read moment clear video row")?
        .is_some(),
    };
    Ok(rendered.then(|| subject.object_path(variant)))
}

/// The sweep: terminally fail stranded rows, re-drive stale pending
/// rows, insert rows for live public clears missing either variant
/// (bounded) and enqueue their renders. Idempotent. Called every
/// CLEAR_VIDEOS_SWEEP_INTERVAL_SECS.
///
/// `now` gates candidates on `def.release.live(now)` (registry lookup
/// in Rust, slug filter in SQL); the cron passes `Utc::now()` and tests
/// pin instants so no wall clock decides liveness.
pub(crate) async fn run_clear_video_sweep(state: &AppState, now: DateTime<Utc>) -> cja::Result<()> {
    // Stranded rows: a process death during the final attempt leaves
    // `pending, attempts >= cap`, which neither the claim nor the stale
    // re-drive will touch. Terminal-fail them and say so in Eyes.
    let stranded = sqlx::query!(
        r#"UPDATE clear_videos
           SET status = 'failed', updated_at = NOW()
           WHERE status = 'pending' AND attempts >= $1
             AND updated_at < NOW() - make_interval(secs => $2)
           RETURNING source, challenge_clear_id, moment_clear_id, variant"#,
        CLEAR_VIDEO_MAX_ATTEMPTS,
        CLEAR_VIDEO_STALE_AFTER_SECS,
    )
    .fetch_all(&state.db)
    .await
    .wrap_err("Failed to terminally fail stranded clear videos")?;
    for row in &stranded {
        let subject = row_subject(&row.source, row.challenge_clear_id, row.moment_clear_id)?;
        let variant = VideoVariant::from_key(&row.variant)?;
        emit_video_event(
            subject,
            variant,
            "failed",
            0,
            0,
            "Clear video failed: attempts exhausted",
        );
    }

    // Stale pending rows: the render job went missing (lost enqueue,
    // dead worker past reclaim). The updated_at bump means exactly one
    // re-enqueue per stale window.
    let stale = sqlx::query_scalar!(
        r#"UPDATE clear_videos
           SET updated_at = NOW()
           WHERE status = 'pending' AND attempts < $1
             AND updated_at < NOW() - make_interval(secs => $2)
           RETURNING clear_video_id"#,
        CLEAR_VIDEO_MAX_ATTEMPTS,
        CLEAR_VIDEO_STALE_AFTER_SECS,
    )
    .fetch_all(&state.db)
    .await
    .wrap_err("Failed to re-drive stale clear videos")?;
    for clear_video_id in stale {
        enqueue_clear_video_render(state, clear_video_id).await?;
    }

    // New subjects: live-by-release clears (by registry), each with a
    // game and turn, missing either variant, on no hiding route. One
    // shared pending count: renders serialize per process through the
    // single RenderClearVideoJob's PerProcess(1).
    let pending: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!" FROM clear_videos WHERE status = 'pending'"#
    )
    .fetch_one(&state.db)
    .await
    .wrap_err("Failed to count pending clear videos")?;
    let mut budget = CLEAR_VIDEO_MAX_PENDING - pending;
    if budget <= 0 {
        tracing::debug!(
            pending,
            "Clear video sweep: pending cap reached, no new videos"
        );
        return Ok(());
    }
    let mut subjects_left = CLEAR_VIDEO_SWEEP_BATCH;

    // Defense in depth: only production-registry slugs that are
    // `release.live(now)` can earn a video row.
    let live_challenges: Vec<String> = crate::customizations::challenges::production_registry()
        .iter()
        .filter(|def| def.release.live(now))
        .map(|def| def.slug.to_string())
        .collect();
    let challenges: Vec<VideoSubject> = sqlx::query_scalar!(
        r#"SELECT cc.challenge_clear_id
           FROM challenge_clears cc
           WHERE cc.game_id IS NOT NULL AND cc.turn_number IS NOT NULL
             AND cc.challenge = ANY($1)
             AND (NOT EXISTS (SELECT 1 FROM clear_videos cv
                              WHERE cv.challenge_clear_id = cc.challenge_clear_id
                                AND cv.variant = 'square')
                  OR NOT EXISTS (SELECT 1 FROM clear_videos cv
                                 WHERE cv.challenge_clear_id = cc.challenge_clear_id
                                   AND cv.variant = 'vertical'))
             AND NOT EXISTS (SELECT 1 FROM leaderboard_games lg
                             JOIN leaderboards l ON l.leaderboard_id = lg.leaderboard_id
                             WHERE lg.game_id = cc.game_id AND l.visibility = 'private')
             AND NOT EXISTS (SELECT 1 FROM game_battlesnakes gb
                             JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
                             JOIN leaderboards l ON l.leaderboard_id = le.leaderboard_id
                             WHERE gb.game_id = cc.game_id AND l.visibility = 'private')
             AND NOT EXISTS (SELECT 1 FROM match_games mg
                             JOIN tournament_matches tm ON tm.match_id = mg.match_id
                             JOIN tournaments t ON t.tournament_id = tm.tournament_id
                             WHERE mg.game_id = cc.game_id AND t.visibility <> 'public')
           ORDER BY cc.earned_at DESC
           LIMIT $2"#,
        &live_challenges,
        CLEAR_VIDEO_SWEEP_BATCH,
    )
    .fetch_all(&state.db)
    .await
    .wrap_err("Failed to find challenge clears needing videos")?
    .into_iter()
    .map(VideoSubject::ChallengeClear)
    .collect();

    let live_moments: Vec<String> = crate::customizations::moments::production_registry()
        .iter()
        .filter(|def| def.release.live(now))
        .map(|def| def.slug.to_string())
        .collect();
    let moments: Vec<VideoSubject> = sqlx::query_scalar!(
        r#"SELECT mm.moment_clear_id
           FROM moment_clears mm
           WHERE mm.game_id IS NOT NULL AND mm.turn_number IS NOT NULL
             AND mm.moment = ANY($1)
             AND (NOT EXISTS (SELECT 1 FROM clear_videos cv
                              WHERE cv.moment_clear_id = mm.moment_clear_id
                                AND cv.variant = 'square')
                  OR NOT EXISTS (SELECT 1 FROM clear_videos cv
                                 WHERE cv.moment_clear_id = mm.moment_clear_id
                                   AND cv.variant = 'vertical'))
             AND NOT EXISTS (SELECT 1 FROM leaderboard_games lg
                             JOIN leaderboards l ON l.leaderboard_id = lg.leaderboard_id
                             WHERE lg.game_id = mm.game_id AND l.visibility = 'private')
             AND NOT EXISTS (SELECT 1 FROM game_battlesnakes gb
                             JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
                             JOIN leaderboards l ON l.leaderboard_id = le.leaderboard_id
                             WHERE gb.game_id = mm.game_id AND l.visibility = 'private')
             AND NOT EXISTS (SELECT 1 FROM match_games mg
                             JOIN tournament_matches tm ON tm.match_id = mg.match_id
                             JOIN tournaments t ON t.tournament_id = tm.tournament_id
                             WHERE mg.game_id = mm.game_id AND t.visibility <> 'public')
           ORDER BY mm.earned_at DESC
           LIMIT $2"#,
        &live_moments,
        CLEAR_VIDEO_SWEEP_BATCH,
    )
    .fetch_all(&state.db)
    .await
    .wrap_err("Failed to find moment clears needing videos")?
    .into_iter()
    .map(VideoSubject::MomentClear)
    .collect();

    // Admission, two passes: pass 1 reserves one admission slot for each
    // source that has candidates (challenge, then moment); pass 2 spends
    // the leftovers challenge-first. A reserved insert that loses a race
    // (ON CONFLICT DO NOTHING skipped) consumes no budget: no retry,
    // refetch, or refill. Per subject, insert each missing variant
    // (square first); per insert, one row of budget and one job.
    let mut admission: Vec<VideoSubject> = Vec::new();
    for list in [&challenges, &moments] {
        if let Some(first) = list.first() {
            admission.push(*first);
        }
    }
    admission.extend(challenges.iter().skip(1).copied());
    admission.extend(moments.iter().skip(1).copied());

    for subject in admission {
        if subjects_left <= 0 || budget <= 0 {
            break;
        }
        let mut inserted_any = false;
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            if budget <= 0 {
                break;
            }
            let inserted = match subject {
                VideoSubject::ChallengeClear(id) => sqlx::query_scalar!(
                    r#"INSERT INTO clear_videos (source, challenge_clear_id, variant, status)
                       VALUES ('challenge', $1, $2, 'pending')
                       ON CONFLICT (challenge_clear_id, variant) DO NOTHING
                       RETURNING clear_video_id"#,
                    id,
                    variant.key(),
                )
                .fetch_optional(&state.db)
                .await
                .wrap_err("Failed to insert challenge clear video row")?,
                VideoSubject::MomentClear(id) => sqlx::query_scalar!(
                    r#"INSERT INTO clear_videos (source, moment_clear_id, variant, status)
                       VALUES ('moment', $1, $2, 'pending')
                       ON CONFLICT (moment_clear_id, variant) DO NOTHING
                       RETURNING clear_video_id"#,
                    id,
                    variant.key(),
                )
                .fetch_optional(&state.db)
                .await
                .wrap_err("Failed to insert moment clear video row")?,
            };
            if let Some(clear_video_id) = inserted {
                enqueue_clear_video_render(state, clear_video_id).await?;
                budget -= 1;
                inserted_any = true;
            }
        }
        if inserted_any {
            subjects_left -= 1;
        }
    }
    Ok(())
}

/// Enqueue one render job for one clear_videos row at
/// CLEAR_VIDEO_JOB_PRIORITY.
async fn enqueue_clear_video_render(state: &AppState, clear_video_id: Uuid) -> cja::Result<()> {
    crate::jobs::RenderClearVideoJob { clear_video_id }
        .enqueue(
            state.clone(),
            format!("render clear video {clear_video_id}"),
            Some(CLEAR_VIDEO_JOB_PRIORITY),
        )
        .await
        .wrap_err_with(|| format!("Failed to enqueue render for clear video {clear_video_id}"))
}

/// One render attempt for one row. The claim is the only concurrency
/// control. Render failures are recorded and swallowed (the sweep is
/// the retry driver); only bookkeeping failures propagate to cja.
pub(crate) async fn render_clear_video(state: &AppState, clear_video_id: Uuid) -> cja::Result<()> {
    let row = sqlx::query!(
        "SELECT source, challenge_clear_id, moment_clear_id, variant
         FROM clear_videos WHERE clear_video_id = $1",
        clear_video_id,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to read clear video row")?;
    let Some(row) = row else {
        // The row is gone: the clear cascaded, or a sibling render on a
        // hidden game deleted the subject's rows. Nothing to render.
        return Ok(());
    };
    let variant = VideoVariant::from_key(&row.variant)?;
    let subject = row_subject(&row.source, row.challenge_clear_id, row.moment_clear_id)?;

    // The clear row: game/turn for the window, def/tier/snake for the
    // cards. A missing clear row means the video rows cascaded away
    // mid-flight — no-op.
    let (game_id, turn_number, content) = match subject {
        VideoSubject::ChallengeClear(id) => {
            let clear = sqlx::query!(
                "SELECT user_id, challenge, tier, battlesnake_id, game_id, turn_number
                 FROM challenge_clears WHERE challenge_clear_id = $1",
                id,
            )
            .fetch_optional(&state.db)
            .await
            .wrap_err("Failed to read challenge clear for video")?;
            let Some(clear) = clear else {
                return Ok(());
            };
            let Some(def) = crate::customizations::challenges::production_registry()
                .iter()
                .find(|def| def.slug == clear.challenge)
            else {
                // Registry drift: never render a video branding an
                // unknown def.
                return fail_clear_video_for_unknown_def(state, clear_video_id, subject, variant)
                    .await;
            };
            let tier = match clear.tier.as_str() {
                "base" => crate::customizations::challenges::ChallengeTier::Base,
                "hard" => crate::customizations::challenges::ChallengeTier::Hard,
                other => {
                    bail!("Invalid challenge tier {other:?}");
                }
            };
            let snake = match clear.battlesnake_id {
                Some(snake_id) => {
                    crate::models::battlesnake::get_battlesnake_by_id(&state.db, snake_id)
                        .await
                        .wrap_err("Failed to load the challenge clear's snake")?
                }
                None => None,
            };
            (
                clear.game_id,
                clear.turn_number,
                challenge_content(def, tier, snake.as_ref()),
            )
        }
        VideoSubject::MomentClear(id) => {
            let clear = sqlx::query!(
                "SELECT user_id, moment, tier, battlesnake_id, game_id, turn_number
                 FROM moment_clears WHERE moment_clear_id = $1",
                id,
            )
            .fetch_optional(&state.db)
            .await
            .wrap_err("Failed to read moment clear for video")?;
            let Some(clear) = clear else {
                return Ok(());
            };
            let Some(def) = crate::customizations::moments::production_registry()
                .iter()
                .find(|def| def.slug == clear.moment)
            else {
                return fail_clear_video_for_unknown_def(state, clear_video_id, subject, variant)
                    .await;
            };
            let tier = match clear.tier.as_str() {
                "base" => crate::customizations::moments::MomentTier::Base,
                "hard" => crate::customizations::moments::MomentTier::Hard,
                other => {
                    bail!("Invalid moment tier {other:?}");
                }
            };
            let snake = match clear.battlesnake_id {
                Some(snake_id) => {
                    crate::models::battlesnake::get_battlesnake_by_id(&state.db, snake_id)
                        .await
                        .wrap_err("Failed to load the moment clear's snake")?
                }
                None => None,
            };
            (
                clear.game_id,
                clear.turn_number,
                moment_content(def, tier, snake.as_ref()),
            )
        }
    };

    // A game deleted after the sweep: nothing to render, terminally
    // fail the row if there is one.
    let Some(game_id) = game_id else {
        return fail_clear_video_for_missing_game(state, clear_video_id, subject, variant).await;
    };
    let Some(record) = crate::models::game::get_game_row_by_any_id(&state.db, game_id)
        .await
        .wrap_err("Failed to read clear video game row")?
    else {
        return fail_clear_video_for_missing_game(state, clear_video_id, subject, variant).await;
    };
    // Privacy re-check at render time: a game that flipped private
    // since the sweep gets no render, no object, and no rows — BOTH
    // variants go together, so the sibling job no-ops on its missing
    // row. Flipping back public re-creates both through the next sweep.
    if crate::routes::achievements::game_is_hidden(&state.db, game_id).await? {
        let statement = match subject {
            VideoSubject::ChallengeClear(_) => {
                "DELETE FROM clear_videos WHERE challenge_clear_id = $1 RETURNING clear_video_id"
            }
            VideoSubject::MomentClear(_) => {
                "DELETE FROM clear_videos WHERE moment_clear_id = $1 RETURNING clear_video_id"
            }
        };
        let deleted = sqlx::query_scalar::<_, Uuid>(statement)
            .bind(subject.subject_id())
            .fetch_optional(&state.db)
            .await
            .wrap_err("Failed to delete clear video rows for a hidden game")?;
        if deleted.is_some() {
            log_subject_info(subject, "Deleted clear video rows: game is not public");
        }
        return Ok(());
    }

    // Claim the attempt: one atomic UPDATE is the only concurrency
    // control, so duplicate jobs (cja's enqueue has no dedup) and
    // concurrent runs mostly no-op.
    let claimed_attempts = sqlx::query_scalar!(
        r#"UPDATE clear_videos
           SET attempts = attempts + 1, last_attempt_at = NOW(), updated_at = NOW()
           WHERE clear_video_id = $1
             AND status = 'pending'
             AND attempts < $2
             AND (last_attempt_at IS NULL
                  OR last_attempt_at < NOW() - make_interval(secs => $3))
           RETURNING attempts AS "attempts!""#,
        clear_video_id,
        CLEAR_VIDEO_MAX_ATTEMPTS,
        CLEAR_VIDEO_ATTEMPT_LEASE_SECS,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to claim clear video attempt")?;
    let Some(attempts) = claimed_attempts else {
        return Ok(());
    };

    match render_and_store(
        state,
        clear_video_id,
        subject,
        variant,
        content,
        &record,
        turn_number,
    )
    .await
    {
        Ok((bytes, ms)) => {
            let updated = sqlx::query!(
                "UPDATE clear_videos
                 SET status = 'rendered', byte_size = $2, render_ms = $3,
                     rendered_at = NOW(), updated_at = NOW()
                 WHERE clear_video_id = $1 AND status = 'pending'",
                clear_video_id,
                i32::try_from(bytes).unwrap_or(i32::MAX),
                ms,
            )
            .execute(&state.db)
            .await
            .wrap_err("Failed to record rendered clear video")?;
            if updated.rows_affected() == 0 {
                // The row is gone or no longer pending (the clear
                // cascaded mid-render, or a stale sweep marked it
                // failed): no row says rendered, so no Eyes event claims
                // one.
                log_subject_info(
                    subject,
                    "Rendered clear video has no pending row left to record",
                );
                return Ok(());
            }
            emit_video_event(
                subject,
                variant,
                "rendered",
                ms,
                bytes,
                "Clear video rendered",
            );
        }
        Err(failure) => {
            // The attempt is counted and the failure recorded; the job
            // returns Ok either way — a video failure never dead-letters
            // or blocks anything. The sweep is the retry driver.
            log_subject_render_failure(subject, variant, &failure.report);
            if attempts >= CLEAR_VIDEO_MAX_ATTEMPTS {
                sqlx::query!(
                    "UPDATE clear_videos
                     SET status = 'failed', updated_at = NOW()
                     WHERE clear_video_id = $1 AND status = 'pending'",
                    clear_video_id,
                )
                .execute(&state.db)
                .await
                .wrap_err("Failed to terminally fail clear video")?;
            }
            emit_video_event(
                subject,
                variant,
                "failed",
                failure.ms,
                0,
                "Clear video render failed",
            );
        }
    }
    Ok(())
}

/// Terminal cleanup when the subject's game is gone: fail a pending row
/// (if any) and emit the Eyes event for the transition.
async fn fail_clear_video_for_missing_game(
    state: &AppState,
    clear_video_id: Uuid,
    subject: VideoSubject,
    variant: VideoVariant,
) -> cja::Result<()> {
    let failed = sqlx::query_scalar!(
        r#"UPDATE clear_videos
           SET status = 'failed', updated_at = NOW()
           WHERE clear_video_id = $1 AND status = 'pending'
           RETURNING clear_video_id"#,
        clear_video_id,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to fail clear video for a deleted game")?;
    if failed.is_some() {
        emit_video_event(
            subject,
            variant,
            "failed",
            0,
            0,
            "Clear video failed: game is gone",
        );
    }
    Ok(())
}

/// Terminal cleanup when the clear's def has left the registry: there
/// is nothing to brand, so the row fails rather than rendering a video
/// naming an unknown def.
async fn fail_clear_video_for_unknown_def(
    state: &AppState,
    clear_video_id: Uuid,
    subject: VideoSubject,
    variant: VideoVariant,
) -> cja::Result<()> {
    let failed = sqlx::query_scalar!(
        r#"UPDATE clear_videos
           SET status = 'failed', updated_at = NOW()
           WHERE clear_video_id = $1 AND status = 'pending'
           RETURNING clear_video_id"#,
        clear_video_id,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to fail clear video for an unknown def")?;
    if failed.is_some() {
        emit_video_event(
            subject,
            variant,
            "failed",
            0,
            0,
            "Clear video failed: unknown def",
        );
    }
    Ok(())
}

/// The frame plan the clear pipeline renders with: full in production,
/// short under cfg(test) (identical machinery, tiny counts — pipeline
/// tests must not pay for a 300-frame 1080p encode; video.rs's own unit
/// tests exercise the full plan).
fn clear_frame_plan() -> FramePlan {
    if cfg!(test) {
        FramePlan::short()
    } else {
        FramePlan::full()
    }
}

/// The intro/end-card content for one challenge clear: def name, tier,
/// reward line, and the outfit the end-card snake wears.
fn challenge_content(
    def: &crate::customizations::challenges::ChallengeDef,
    tier: crate::customizations::challenges::ChallengeTier,
    snake: Option<&crate::models::battlesnake::Battlesnake>,
) -> VideoContent {
    use crate::customizations::challenges::ChallengeTier;
    let (reward_line, head_slug, tail_slug) = match def.reward {
        Some(reward) => match tier {
            ChallengeTier::Base => (
                Some(format!("Unlocked: {} head", reward.head.def().display_name)),
                reward.head.slug().to_string(),
                "default".to_string(),
            ),
            ChallengeTier::Hard => match reward.tail {
                Some(tail) => (
                    Some(format!(
                        "Unlocked: {} head and {} tail",
                        reward.head.def().display_name,
                        tail.def().display_name
                    )),
                    reward.head.slug().to_string(),
                    tail.slug().to_string(),
                ),
                None => (
                    Some(format!("Unlocked: {} head", reward.head.def().display_name)),
                    reward.head.slug().to_string(),
                    "default".to_string(),
                ),
            },
        },
        None => (None, "default".to_string(), "default".to_string()),
    };
    VideoContent {
        kicker: "CHALLENGE CLEARED".to_string(),
        title: def.name.to_string(),
        tier_name: crate::routes::clear_share::challenge_tier_name(def, tier).to_string(),
        snake_name: snake.map(|s| s.name.clone()),
        reward_line,
        snake_color: snake
            .map(|s| crate::og::canvas::snake_color(&s.color))
            .unwrap_or_else(crate::og::canvas::palette::pink),
        head_slug,
        tail_slug,
    }
}

/// The intro/end-card content for one moment clear.
fn moment_content(
    def: &crate::customizations::moments::MomentDef,
    tier: crate::customizations::moments::MomentTier,
    snake: Option<&crate::models::battlesnake::Battlesnake>,
) -> VideoContent {
    use crate::customizations::moments::MomentTier;
    let (reward_line, head_slug, tail_slug) = match def.reward {
        Some(reward) => match tier {
            MomentTier::Base => (
                Some(format!("Unlocked: {} head", reward.head.def().display_name)),
                reward.head.slug().to_string(),
                "default".to_string(),
            ),
            MomentTier::Hard => match reward.tail {
                Some(tail) => (
                    Some(format!(
                        "Unlocked: {} head and {} tail",
                        reward.head.def().display_name,
                        tail.def().display_name
                    )),
                    reward.head.slug().to_string(),
                    tail.slug().to_string(),
                ),
                None => (
                    Some(format!("Unlocked: {} head", reward.head.def().display_name)),
                    reward.head.slug().to_string(),
                    "default".to_string(),
                ),
            },
        },
        None => (None, "default".to_string(), "default".to_string()),
    };
    VideoContent {
        kicker: "MOMENT CLEARED".to_string(),
        title: def.name.to_string(),
        tier_name: crate::routes::clear_share::moment_tier_name(def, tier).to_string(),
        snake_name: snake.map(|s| s.name.clone()),
        reward_line,
        snake_color: snake
            .map(|s| crate::og::canvas::snake_color(&s.color))
            .unwrap_or_else(crate::og::canvas::palette::pink),
        head_slug,
        tail_slug,
    }
}

/// Paint + encode + store. Returns (bytes, render_ms), where render_ms
/// measures encode + object put only (the clock starts just before the
/// blocking render, not at job start). On failure the error carries the
/// same measure. `clear_video_id` is the test seam's key, so it is only
/// referenced under cfg(test).
#[cfg_attr(not(test), allow(unused_variables))]
async fn render_and_store(
    state: &AppState,
    clear_video_id: Uuid,
    subject: VideoSubject,
    variant: VideoVariant,
    content: VideoContent,
    record: &GameRow,
    turn_number: Option<i32>,
) -> Result<(usize, i32), ClearVideoRenderFailure> {
    if !state.object_store.is_configured() {
        return Err(ClearVideoRenderFailure::before_render(eyre!(
            "Object store not configured: cannot store clear video"
        )));
    }
    // The one frame loader (PR 2's): DB turns for recent games, the
    // archive for pruned games, the same clip window.
    let frames: Vec<EngineGameFrame> = crate::clips::load_clip_frames(state, record, turn_number)
        .await
        .map_err(ClearVideoRenderFailure::before_render)?;
    if frames.is_empty() {
        return Err(ClearVideoRenderFailure::before_render(eyre!(
            "No frames in the clip window"
        )));
    }
    let clear_index = turn_number
        .and_then(|turn| frames.iter().position(|f| f.turn == turn))
        .unwrap_or(frames.len() - 1);
    let (board_width, board_height) = crate::routes::og::board_sides(&record.game.board_size);
    // The clock starts at the render: on success and failure alike, ms
    // reports the paint/encode/put work that actually ran.
    let started = std::time::Instant::now();
    let rendered = tokio::task::spawn_blocking(move || {
        // Test seam first: count the attempt, optionally bail it — a
        // failed injection never starts the render thread.
        #[cfg(test)]
        clear_video_seam_in_render(clear_video_id)?;
        // The pool thread parks on this join; the CPU work happens on
        // the dedicated nice-19 thread.
        encode_on_low_priority_thread(move || {
            let spec = VideoSpec {
                variant,
                content,
                frame_plan: clear_frame_plan(),
                cpu_deadline_secs: Some(MAX_RENDER_CPU_SECS),
                board_width,
                board_height,
                frames: &frames,
                clear_index,
            };
            crate::video::encode_video(&spec)
        })
    })
    .await;
    let bytes = match rendered {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(report)) => {
            return Err(ClearVideoRenderFailure::during_render(report, started));
        }
        Err(join_error) => {
            // A painter panic is contained by spawn_blocking: it is a
            // normal render failure, not a process failure.
            return Err(ClearVideoRenderFailure::during_render(
                eyre!("Clear video render task panicked: {join_error}"),
                started,
            ));
        }
    };
    let byte_count = bytes.len();
    state
        .object_store
        .put(&subject.object_path(variant), bytes)
        .await
        .map_err(|report| ClearVideoRenderFailure::during_render(report, started))?;
    Ok((byte_count, started.elapsed().as_millis() as i32))
}

/// Why a clear video render attempt failed, with the milliseconds the
/// attempt spent in the render itself (paint, encode, object put).
/// `ms = 0` means no render work ran.
struct ClearVideoRenderFailure {
    report: cja::color_eyre::Report,
    ms: i32,
}

impl ClearVideoRenderFailure {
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

/// One `video_rendered` Eyes event, with the variant and the subject's
/// id field so per-source queries keep the clips event's shape.
fn emit_video_event(
    subject: VideoSubject,
    variant: VideoVariant,
    result: &'static str,
    ms: i32,
    bytes: usize,
    message: &str,
) {
    match subject {
        VideoSubject::ChallengeClear(id) => tracing::info!(
            event_type = "video_rendered", result, ms, bytes, variant = variant.key(),
            challenge_clear_id = %id, "{message}"
        ),
        VideoSubject::MomentClear(id) => tracing::info!(
            event_type = "video_rendered", result, ms, bytes, variant = variant.key(),
            moment_clear_id = %id, "{message}"
        ),
    }
}

/// A subject-scoped `info!` log: the subject's id rides along with the
/// same per-source field name [`emit_video_event`] uses.
fn log_subject_info(subject: VideoSubject, message: &str) {
    match subject {
        VideoSubject::ChallengeClear(id) => {
            tracing::info!(challenge_clear_id = %id, "{message}")
        }
        VideoSubject::MomentClear(id) => {
            tracing::info!(moment_clear_id = %id, "{message}")
        }
    }
}

/// The render-failure warn: the error report plus the subject's id field.
fn log_subject_render_failure(
    subject: VideoSubject,
    variant: VideoVariant,
    report: &cja::color_eyre::Report,
) {
    match subject {
        VideoSubject::ChallengeClear(id) => tracing::warn!(
            error = %format!("{report:#}"), variant = variant.key(), challenge_clear_id = %id,
            "Clear video render failed"
        ),
        VideoSubject::MomentClear(id) => tracing::warn!(
            error = %format!("{report:#}"), variant = variant.key(), moment_clear_id = %id,
            "Clear video render failed"
        ),
    }
}

// ---------------------------------------------------------------------------
// The render thread: dedicated, nice 19, dies with its value
// ---------------------------------------------------------------------------

/// Read this thread's nice value. `getpriority` legitimately returns -1
/// (nice -1), so errno must be cleared and checked — glibc returns the
/// plain nice value directly (not the kernel's +20 form). Test-only
/// caller (the no-leak proof), hence the cfg.
#[cfg(all(test, target_os = "linux"))]
fn current_nice() -> std::io::Result<i32> {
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
fn encode_on_low_priority_thread<F, R>(render: F) -> cja::Result<R>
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
            let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, CLEAR_VIDEO_RENDER_NICE) };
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
fn encode_on_low_priority_thread<F, R>(render: F) -> cja::Result<R>
where
    F: FnOnce() -> cja::Result<R>,
{
    render()
}

// ---------------------------------------------------------------------------
// Test seams (#[cfg(test)] only, keyed by the clear_video row id:
// #[sqlx::test]s run in parallel inside one process, so process-global
// booleans would bleed between tests)
// ---------------------------------------------------------------------------

#[cfg(test)]
#[derive(Default)]
pub(crate) struct ClearVideoSeam {
    /// Rows whose next render attempt fails without panicking
    /// (attempt-cap test).
    pub(crate) fail_render: std::collections::HashSet<Uuid>,
    /// Render handoffs per row (the control counter).
    pub(crate) calls: std::collections::HashMap<Uuid, usize>,
}

#[cfg(test)]
pub(crate) static CLEAR_VIDEO_SEAM: std::sync::LazyLock<std::sync::Mutex<ClearVideoSeam>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(ClearVideoSeam::default()));

/// Runs inside `render_and_store`'s blocking closure, before the render
/// thread is spawned: counts the handoff, then optionally fails.
#[cfg(test)]
fn clear_video_seam_in_render(clear_video_id: Uuid) -> cja::Result<()> {
    let mut seam = CLEAR_VIDEO_SEAM.lock().unwrap_or_else(|e| e.into_inner());
    *seam.calls.entry(clear_video_id).or_insert(0) += 1;
    if seam.fail_render.contains(&clear_video_id) {
        bail!("Clear video render failed via the test seam");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use sqlx::PgPool;

    use crate::object_store::ObjectStore as _;

    /// 2026-11-01: before every Season 1 release.
    const PAST_NOW: DateTime<Utc> = crate::customizations::release::utc(1_793_880_000);
    /// 2027-01-10: after Jan 1/Jan 8, before Jan 22/29/Feb 5.
    const MID_JAN_NOW: DateTime<Utc> = crate::customizations::release::utc(1_800_446_400);
    /// 2027-03-01: after every Season 1 release.
    const ALL_LIVE_NOW: DateTime<Utc> = crate::customizations::release::utc(1_803_859_200);

    #[test]
    fn pinned_instants_pin_the_release_boundaries() {
        use crate::customizations::season1;
        assert!(season1::RELEASE_JAN_01 > PAST_NOW);
        assert!(season1::RELEASE_JAN_08 < MID_JAN_NOW);
        assert!(season1::RELEASE_JAN_22 > MID_JAN_NOW);
        assert!(season1::RELEASE_FEB_05 < ALL_LIVE_NOW);
    }

    async fn video_state(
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

    async fn user(pool: &PgPool, github_id: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("clear-video-{github_id}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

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

    async fn seed_challenge_clear(
        pool: &PgPool,
        user_id: Uuid,
        challenge: &str,
        tier: &str,
        snake_id: Option<Uuid>,
        game_id: Option<Uuid>,
        turn_number: Option<i32>,
    ) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO challenge_clears (user_id, challenge, tier, battlesnake_id, game_id, turn_number)
             VALUES ($1, $2, $3, $4, $5, $6)
             RETURNING challenge_clear_id",
        )
        .bind(user_id)
        .bind(challenge)
        .bind(tier)
        .bind(snake_id)
        .bind(game_id)
        .bind(turn_number)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_moment_clear(
        pool: &PgPool,
        user_id: Uuid,
        moment: &str,
        tier: &str,
        snake_id: Option<Uuid>,
        game_id: Option<Uuid>,
        turn_number: Option<i32>,
    ) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO moment_clears (user_id, moment, tier, battlesnake_id, game_id, turn_number)
             VALUES ($1, $2, $3, $4, $5, $6)
             RETURNING moment_clear_id",
        )
        .bind(user_id)
        .bind(moment)
        .bind(tier)
        .bind(snake_id)
        .bind(game_id)
        .bind(turn_number)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn turn_frame(turn: i32) -> serde_json::Value {
        let body: Vec<serde_json::Value> = (0..=(turn.rem_euclid(20)))
            .map(|i| serde_json::json!({"X": 5, "Y": 5 - i}))
            .collect();
        serde_json::json!({
            "Turn": turn,
            "Snakes": [{
                "ID": "clear-video-snake",
                "Name": "Clear Video Snake",
                "URL": "",
                "Body": body,
                "Health": 100,
                "Death": null,
                "Color": "#ff3d8a",
                "HeadType": "dragon",
                "TailType": "bolt",
            }],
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

    struct VideoRow {
        status: String,
        attempts: i32,
        byte_size: Option<i32>,
        render_ms: Option<i32>,
    }

    async fn video_row(
        pool: &PgPool,
        subject: VideoSubject,
        variant: VideoVariant,
    ) -> Option<VideoRow> {
        let statement = match (subject, variant) {
            (VideoSubject::ChallengeClear(_), _) => {
                "SELECT status, attempts, byte_size, render_ms FROM clear_videos WHERE challenge_clear_id = $1 AND variant = $2"
            }
            (VideoSubject::MomentClear(_), _) => {
                "SELECT status, attempts, byte_size, render_ms FROM clear_videos WHERE moment_clear_id = $1 AND variant = $2"
            }
        };
        sqlx::query_as::<_, (String, i32, Option<i32>, Option<i32>)>(statement)
            .bind(subject.subject_id())
            .bind(variant.key())
            .fetch_optional(pool)
            .await
            .unwrap()
            .map(|(status, attempts, byte_size, render_ms)| VideoRow {
                status,
                attempts,
                byte_size,
                render_ms,
            })
    }

    /// The clear_videos row id for one (subject, variant).
    async fn video_id_for(pool: &PgPool, subject: VideoSubject, variant: VideoVariant) -> Uuid {
        let statement = match (subject, variant) {
            (VideoSubject::ChallengeClear(_), _) => {
                "SELECT clear_video_id FROM clear_videos WHERE challenge_clear_id = $1 AND variant = $2"
            }
            (VideoSubject::MomentClear(_), _) => {
                "SELECT clear_video_id FROM clear_videos WHERE moment_clear_id = $1 AND variant = $2"
            }
        };
        sqlx::query_scalar::<_, Uuid>(statement)
            .bind(subject.subject_id())
            .bind(variant.key())
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// (name, priority) of every enqueued job for this video row.
    async fn video_jobs(pool: &PgPool, clear_video_id: Uuid) -> Vec<(String, i32)> {
        sqlx::query_as("SELECT name, priority FROM jobs WHERE payload->>'clear_video_id' = $1")
            .bind(clear_video_id.to_string())
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// `render_clear_video` by subject + variant: resolve the row, then
    /// run the render (test-facing; production enqueues by row id).
    async fn render_subject_video(
        state: &AppState,
        pool: &PgPool,
        subject: VideoSubject,
        variant: VideoVariant,
    ) -> cja::Result<()> {
        let clear_video_id = video_id_for(pool, subject, variant).await;
        render_clear_video(state, clear_video_id).await
    }

    /// `video_rendered` events for one subject (the buffer is
    /// process-global; ids are unique per test).
    fn video_events(subject: VideoSubject) -> Vec<std::collections::BTreeMap<String, String>> {
        let (field, value): (&str, String) = match subject {
            VideoSubject::ChallengeClear(id) => ("challenge_clear_id", id.to_string()),
            VideoSubject::MomentClear(id) => ("moment_clear_id", id.to_string()),
        };
        crate::test_capture::Capture::shared().events_with_field("video_rendered", field, &value)
    }

    fn seam<T>(f: impl FnOnce(&mut ClearVideoSeam) -> T) -> T {
        let mut guard = CLEAR_VIDEO_SEAM.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    /// Backdate `updated_at` on one video row, working around the
    /// trigger that would overwrite it: disable, set, assert the
    /// backdate took, re-enable.
    async fn backdate_updated_at(pool: &PgPool, clear_video_id: Uuid) {
        sqlx::query("ALTER TABLE clear_videos DISABLE TRIGGER update_clear_videos_updated_at")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE clear_videos SET updated_at = NOW() - INTERVAL '20 minutes' WHERE clear_video_id = $1",
        )
        .bind(clear_video_id)
        .execute(pool)
        .await
        .unwrap();
        let updated: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT updated_at FROM clear_videos WHERE clear_video_id = $1")
                .bind(clear_video_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(
            updated < chrono::Utc::now() - chrono::Duration::minutes(5),
            "backdate must take (trigger disabled)"
        );
        sqlx::query("ALTER TABLE clear_videos ENABLE TRIGGER update_clear_videos_updated_at")
            .execute(pool)
            .await
            .unwrap();
    }

    /// The render-thread priority proof: the dedicated thread runs at
    /// nice 19, and the CALLING thread's nice is unchanged before-vs-
    /// after (nice is per-thread on Linux; a pool thread that leaked
    /// the raised value would fail this).
    #[test]
    #[cfg(target_os = "linux")]
    fn render_thread_runs_at_nice_19_and_the_calling_thread_keeps_its_own() {
        let before = current_nice().unwrap();
        let nice = encode_on_low_priority_thread(|| Ok(current_nice()?)).unwrap();
        assert_eq!(nice, CLEAR_VIDEO_RENDER_NICE);
        let after = current_nice().unwrap();
        assert_eq!(before, after, "the calling thread's nice must be unchanged");
    }

    #[test]
    fn challenge_content_matches_tier_and_reward() {
        use crate::customizations::challenges::ChallengeTier;
        let registry = crate::customizations::challenges::production_registry();
        let survive = registry.iter().find(|d| d.slug == "survive_box").unwrap();
        let avoid = registry.iter().find(|d| d.slug == "avoid_walls").unwrap();
        assert!(survive.reward.is_some());
        assert!(avoid.reward.is_none());

        // Base: head only.
        let base = challenge_content(survive, ChallengeTier::Base, None);
        assert_eq!(base.kicker, "CHALLENGE CLEARED");
        assert_eq!(base.title, survive.name);
        assert_eq!(
            base.reward_line.as_deref(),
            Some("Unlocked: Survive the Box head")
        );
        assert_eq!(base.head_slug, "survive-box");
        assert_eq!(base.tail_slug, "default");
        assert_eq!(base.snake_name, None);
        assert_eq!(base.snake_color, crate::og::canvas::palette::pink());

        // Hard: head and tail.
        let hard = challenge_content(survive, ChallengeTier::Hard, None);
        assert!(
            hard.reward_line
                .as_deref()
                .is_some_and(|l| l.contains(" head and ") && l.ends_with(" tail")),
            "the hard reward line names the head and the tail"
        );
        assert_ne!(hard.tail_slug, "default");

        // Reward-less: no reward line, default outfit.
        let rewardless = challenge_content(avoid, ChallengeTier::Base, None);
        assert_eq!(rewardless.reward_line, None);
        assert_eq!(
            (rewardless.head_slug.as_str(), rewardless.tail_slug.as_str()),
            ("default", "default")
        );
    }

    // ---- sweep ----

    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_creates_rows_for_live_clears_both_variants(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133001).await;
        let owner_snake = snake(&pool, owner, "clear video owner").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        for turn in 0..=30 {
            seed_turn(&pool, game_id, turn).await;
        }
        // Seeded BEFORE any sweep run: existing clears are picked up by
        // the ordinary sweep — the backfill proof, no special job.
        let challenge_clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(30),
        )
        .await;
        let moment_clear = seed_moment_clear(
            &pool,
            owner,
            "giant_slayer",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(30),
        )
        .await;

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let row = video_row(
                &pool,
                VideoSubject::ChallengeClear(challenge_clear),
                variant,
            )
            .await
            .unwrap();
            assert_eq!((row.status.as_str(), row.attempts), ("pending", 0));
            let row = video_row(&pool, VideoSubject::MomentClear(moment_clear), variant)
                .await
                .unwrap();
            assert_eq!((row.status.as_str(), row.attempts), ("pending", 0));
        }
        // The render jobs land below the default priority: a default-0
        // control enqueue in the same table makes the -6 comparable.
        crate::jobs::GameRunnerJob {
            game_id: Uuid::new_v4(),
        }
        .enqueue(state.clone(), "priority control".to_string(), None)
        .await
        .unwrap();
        for subject in [
            VideoSubject::ChallengeClear(challenge_clear),
            VideoSubject::MomentClear(moment_clear),
        ] {
            for variant in [VideoVariant::Square, VideoVariant::Vertical] {
                let clear_video_id = video_id_for(&pool, subject, variant).await;
                assert_eq!(
                    video_jobs(&pool, clear_video_id).await,
                    vec![("RenderClearVideoJob".to_string(), CLEAR_VIDEO_JOB_PRIORITY)]
                );
            }
        }
        let all: Vec<(String, i32)> = sqlx::query_as("SELECT name, priority FROM jobs")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(all.contains(&("GameRunnerJob".to_string(), 0)));
        assert_eq!(store.put_count(), 0);
    }

    /// A fully eligible challenge clear on a public finished game
    /// (live slug, game, turn, participant), ready to be swept.
    /// `hours_old` backdates `earned_at` for deterministic candidate
    /// ordering; `None` leaves the seed-time NOW(), making the clear
    /// the newest candidate.
    async fn eligible_challenge_clear(
        pool: &PgPool,
        game_id: Uuid,
        github_id: i64,
        hours_old: Option<i32>,
    ) -> Uuid {
        let owner = user(pool, github_id).await;
        participant(
            pool,
            game_id,
            snake(pool, owner, &format!("eligible snake {github_id}")).await,
            1,
        )
        .await;
        let clear = seed_challenge_clear(
            pool,
            owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
            Some(30),
        )
        .await;
        if let Some(hours) = hours_old {
            sqlx::query(
                "UPDATE challenge_clears
                 SET earned_at = NOW() - make_interval(hours => $1)
                 WHERE challenge_clear_id = $2",
            )
            .bind(hours)
            .bind(clear)
            .execute(pool)
            .await
            .unwrap();
        }
        clear
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn video_sweep_admits_at_most_two_subjects_per_tick(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;

        // Three eligible subjects on one public game, distinct
        // earned_at (newest first). The per-tick bound is
        // CLEAR_VIDEO_SWEEP_BATCH (2): the oldest waits for a later
        // tick instead of piling render work into this one.
        let game_id = game(&pool, "finished").await;
        seed_turn(&pool, game_id, 30).await;
        let newest = eligible_challenge_clear(&pool, game_id, 2133121, Some(1)).await;
        let middle = eligible_challenge_clear(&pool, game_id, 2133122, Some(2)).await;
        let oldest = eligible_challenge_clear(&pool, game_id, 2133123, Some(3)).await;

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();

        // The two newest subjects: both variants each, one job each.
        for clear in [newest, middle] {
            for variant in [VideoVariant::Square, VideoVariant::Vertical] {
                let subject = VideoSubject::ChallengeClear(clear);
                let row = video_row(&pool, subject, variant).await.unwrap();
                assert_eq!((row.status.as_str(), row.attempts), ("pending", 0));
                let clear_video_id = video_id_for(&pool, subject, variant).await;
                assert_eq!(
                    video_jobs(&pool, clear_video_id).await,
                    vec![("RenderClearVideoJob".to_string(), CLEAR_VIDEO_JOB_PRIORITY)]
                );
            }
        }
        // The third subject is left for a later tick.
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            assert!(
                video_row(&pool, VideoSubject::ChallengeClear(oldest), variant)
                    .await
                    .is_none(),
                "the third subject must wait for a later tick ({variant:?})"
            );
        }
        let subjects: i64 =
            sqlx::query_scalar("SELECT COUNT(DISTINCT challenge_clear_id) FROM clear_videos")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(subjects, CLEAR_VIDEO_SWEEP_BATCH);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 4, "two subjects x two variants");
        let jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'RenderClearVideoJob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(jobs, 4, "one render job per admitted row");
        assert_eq!(store.put_count(), 0);

        // The bound is per tick, not an exclusion: drain the pending
        // rows (terminal-failed by hand — the sweep never re-admits a
        // subject that holds both variant rows) and the next sweep
        // admits the third subject.
        sqlx::query("UPDATE clear_videos SET status = 'failed'")
            .execute(&pool)
            .await
            .unwrap();
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let subject = VideoSubject::ChallengeClear(oldest);
            let row = video_row(&pool, subject, variant).await.unwrap();
            assert_eq!(row.status.as_str(), "pending");
            let clear_video_id = video_id_for(&pool, subject, variant).await;
            assert_eq!(
                video_jobs(&pool, clear_video_id).await,
                vec![("RenderClearVideoJob".to_string(), CLEAR_VIDEO_JOB_PRIORITY)]
            );
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 6, "the failed subjects keep their rows");
        let jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'RenderClearVideoJob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(jobs, 6);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn video_sweep_respects_pending_cap(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;

        // Three hand-seeded pending rows of backlog (the shape earlier
        // ticks leave behind): both variants on one subject, square
        // only on another. That leaves one slot under
        // CLEAR_VIDEO_MAX_PENDING (4).
        let game_id = game(&pool, "finished").await;
        seed_turn(&pool, game_id, 30).await;
        let both = eligible_challenge_clear(&pool, game_id, 2133124, Some(3)).await;
        let square_only = eligible_challenge_clear(&pool, game_id, 2133125, Some(2)).await;
        for (clear, variant) in [
            (both, VideoVariant::Square),
            (both, VideoVariant::Vertical),
            (square_only, VideoVariant::Square),
        ] {
            sqlx::query(
                "INSERT INTO clear_videos (source, challenge_clear_id, variant, status)
                 VALUES ('challenge', $1, $2, 'pending')",
            )
            .bind(clear)
            .bind(variant.key())
            .execute(&pool)
            .await
            .unwrap();
        }

        // A fresh candidate, newest earned_at, missing both variants.
        let candidate = eligible_challenge_clear(&pool, game_id, 2133126, None).await;

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();

        // One slot: exactly the candidate's square row. The vertical
        // variant and the partially backlogged subject both wait —
        // the cap, not the subject list, is what stops the work.
        let subject = VideoSubject::ChallengeClear(candidate);
        let row = video_row(&pool, subject, VideoVariant::Square)
            .await
            .unwrap();
        assert_eq!((row.status.as_str(), row.attempts), ("pending", 0));
        assert!(
            video_row(&pool, subject, VideoVariant::Vertical)
                .await
                .is_none(),
            "only one variant fits under the pending cap"
        );
        let clear_video_id = video_id_for(&pool, subject, VideoVariant::Square).await;
        assert_eq!(
            video_jobs(&pool, clear_video_id).await,
            vec![("RenderClearVideoJob".to_string(), CLEAR_VIDEO_JOB_PRIORITY)]
        );
        assert!(
            video_row(
                &pool,
                VideoSubject::ChallengeClear(square_only),
                VideoVariant::Vertical
            )
            .await
            .is_none(),
            "the backlogged subject gains nothing"
        );
        let square_only_id = video_id_for(
            &pool,
            VideoSubject::ChallengeClear(square_only),
            VideoVariant::Square,
        )
        .await;
        assert_eq!(
            video_jobs(&pool, square_only_id).await,
            vec![],
            "hand-seeded backlog carries no job"
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, CLEAR_VIDEO_MAX_PENDING);
        let pending: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos WHERE status = 'pending'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending, CLEAR_VIDEO_MAX_PENDING);
        assert_eq!(store.put_count(), 0);

        // At the cap, a fourth fresh candidate admits nothing: no rows,
        // no jobs, no render work entering the queue.
        let at_cap = eligible_challenge_clear(&pool, game_id, 2133127, None).await;
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            assert!(
                video_row(&pool, VideoSubject::ChallengeClear(at_cap), variant)
                    .await
                    .is_none(),
                "nothing is admitted at the pending cap ({variant:?})"
            );
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, CLEAR_VIDEO_MAX_PENDING, "no new rows at the cap");
        let jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'RenderClearVideoJob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(jobs, 1, "no new jobs at the cap");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn video_sweep_skips_unlive_unknown_null_and_missing(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133011).await;
        let game_id = game(&pool, "finished").await;
        participant(
            &pool,
            game_id,
            snake(&pool, owner, "skip matrix snake").await,
            1,
        )
        .await;
        seed_turn(&pool, game_id, 0).await;

        // Every skipped row is identical to its control except exactly
        // one field, so each skip is attributable to one predicate.
        let live_challenge_control = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
            Some(30),
        )
        .await;
        // Not yet live at MID_JAN_NOW (corners_frame releases Jan 29).
        let not_live_challenge = seed_challenge_clear(
            &pool,
            user(&pool, 2133012).await,
            "corners_frame",
            "base",
            None,
            Some(game_id),
            Some(30),
        )
        .await;
        // Unknown slug: not in the production registry at all.
        let unknown_slug = seed_challenge_clear(
            &pool,
            user(&pool, 2133013).await,
            "nope",
            "base",
            None,
            Some(game_id),
            Some(30),
        )
        .await;
        // NULL game_id (live slug, turn set).
        let null_game = seed_challenge_clear(
            &pool,
            user(&pool, 2133014).await,
            "survive_box",
            "base",
            None,
            None,
            Some(30),
        )
        .await;
        // NULL turn_number (live slug, real public game).
        let null_turn = seed_challenge_clear(
            &pool,
            user(&pool, 2133015).await,
            "survive_box",
            "base",
            None,
            Some(game_id),
            None,
        )
        .await;

        let live_moment_control = seed_moment_clear(
            &pool,
            owner,
            "giant_slayer",
            "base",
            None,
            Some(game_id),
            Some(30),
        )
        .await;
        // Not yet live at MID_JAN_NOW (clean_sweep releases Jan 22).
        let not_live_moment = seed_moment_clear(
            &pool,
            user(&pool, 2133016).await,
            "clean_sweep",
            "base",
            None,
            Some(game_id),
            Some(30),
        )
        .await;
        // Unknown slug.
        let unknown_moment = seed_moment_clear(
            &pool,
            user(&pool, 2133017).await,
            "nope",
            "base",
            None,
            Some(game_id),
            Some(30),
        )
        .await;
        // NULL game_id.
        let null_game_moment = seed_moment_clear(
            &pool,
            user(&pool, 2133018).await,
            "giant_slayer",
            "base",
            None,
            None,
            Some(30),
        )
        .await;
        // NULL turn_number.
        let null_turn_moment = seed_moment_clear(
            &pool,
            user(&pool, 2133019).await,
            "giant_slayer",
            "base",
            None,
            Some(game_id),
            None,
        )
        .await;

        // Before any Season 1 release: nothing is a candidate.
        run_clear_video_sweep(&state, PAST_NOW).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "PAST_NOW admits nothing");

        run_clear_video_sweep(&state, MID_JAN_NOW).await.unwrap();
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            assert!(
                video_row(
                    &pool,
                    VideoSubject::ChallengeClear(live_challenge_control),
                    variant
                )
                .await
                .is_some(),
                "control: a live challenge clear gets a {variant:?} row"
            );
            assert!(
                video_row(
                    &pool,
                    VideoSubject::MomentClear(live_moment_control),
                    variant
                )
                .await
                .is_some(),
                "control: a live moment clear gets a {variant:?} row"
            );
        }
        for skipped in [not_live_challenge, unknown_slug, null_game, null_turn] {
            for variant in [VideoVariant::Square, VideoVariant::Vertical] {
                assert!(
                    video_row(&pool, VideoSubject::ChallengeClear(skipped), variant)
                        .await
                        .is_none(),
                    "challenge clear {skipped} must be skipped ({variant:?})"
                );
            }
        }
        for skipped in [
            unknown_moment,
            null_game_moment,
            null_turn_moment,
            not_live_moment,
        ] {
            for variant in [VideoVariant::Square, VideoVariant::Vertical] {
                assert!(
                    video_row(&pool, VideoSubject::MomentClear(skipped), variant)
                        .await
                        .is_none(),
                    "moment clear {skipped} must be skipped ({variant:?})"
                );
            }
        }

        // Exactly the two controls were admitted — both variants each,
        // no more, no objects.
        for (source, expected) in [("challenge", 2_i64), ("moment", 2_i64)] {
            let rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos WHERE source = $1")
                    .bind(source)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(rows, expected, "admitted {source} video rows");
        }
        let jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'RenderClearVideoJob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(jobs, 4);
        assert_eq!(store.put_count(), 0);

        // A subject that already has both variant rows is not
        // re-admitted: a second sweep adds nothing.
        run_clear_video_sweep(&state, MID_JAN_NOW).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 4);
        let jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'RenderClearVideoJob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(jobs, 4, "no new jobs for already-tracked subjects");
    }

    /// The four-game hiding matrix: public; private leaderboard link;
    /// private participant entry; non-public tournament match.
    async fn hiding_matrix_games(pool: &PgPool, github_base: i64) -> Vec<Uuid> {
        let mut games = Vec::new();
        for number in 0..4 {
            let owner = user(pool, github_base + number).await;
            let owner_snake = snake(pool, owner, "video matrix snake").await;
            let game_id = game(pool, "finished").await;
            participant(pool, game_id, owner_snake, 1).await;
            match number {
                1 => {
                    let private_lb = crate::models::private_leaderboard::create(
                        pool,
                        &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                            name: format!("Video hidden {number}"),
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
                2 => {
                    let rival = user(pool, github_base + 4 + number).await;
                    let rival_snake = snake(pool, rival, "video entry rival").await;
                    let private_lb = crate::models::private_leaderboard::create(
                        pool,
                        &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                            name: format!("Video entry {number}"),
                            game_type: "Standard".to_string(),
                            board_size: "11x11".to_string(),
                            match_size: 2,
                        },
                    )
                    .await
                    .unwrap();
                    let entry = crate::models::leaderboard::get_or_create_entry(
                        pool,
                        private_lb,
                        rival_snake,
                    )
                    .await
                    .unwrap()
                    .expect("live snake joins")
                    .leaderboard_entry_id;
                    sqlx::query(
                        "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement, leaderboard_entry_id) VALUES ($1, $2, 2, $3)",
                    )
                    .bind(game_id)
                    .bind(rival_snake)
                    .bind(entry)
                    .execute(pool)
                    .await
                    .unwrap();
                }
                3 => {
                    let tournament_id: Uuid = sqlx::query_scalar(
                        "INSERT INTO tournaments (user_id, name, visibility) VALUES ($1, 'Video predicate tournament', 'participants_only') RETURNING tournament_id",
                    )
                    .bind(owner)
                    .fetch_one(pool)
                    .await
                    .unwrap();
                    let match_id: Uuid = sqlx::query_scalar(
                        "INSERT INTO tournament_matches (tournament_id, round, position, visual_column, visual_row) VALUES ($1, 1, 1, 0, 0) RETURNING match_id",
                    )
                    .bind(tournament_id)
                    .fetch_one(pool)
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO match_games (match_id, game_id, game_number) VALUES ($1, $2, 1)",
                    )
                    .bind(match_id)
                    .bind(game_id)
                    .execute(pool)
                    .await
                    .unwrap();
                }
                _ => {}
            }
            seed_turn(pool, game_id, 0).await;
            games.push(game_id);
        }
        games
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn video_sweep_predicate_matches_game_is_hidden(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = video_state(&pool).await;
        let games = hiding_matrix_games(&pool, 2133021).await;

        // One challenge clear and one moment clear per game, distinct
        // users per game (UNIQUE (user_id, challenge/moment, tier)).
        let mut challenge_clears = Vec::new();
        let mut moment_clears = Vec::new();
        for (number, game_id) in games.iter().enumerate() {
            let clear_owner = user(&pool, 2133061 + number as i64).await;
            challenge_clears.push(
                seed_challenge_clear(
                    &pool,
                    clear_owner,
                    "survive_box",
                    "base",
                    None,
                    Some(*game_id),
                    Some(0),
                )
                .await,
            );
            moment_clears.push(
                seed_moment_clear(
                    &pool,
                    clear_owner,
                    "giant_slayer",
                    "base",
                    None,
                    Some(*game_id),
                    Some(0),
                )
                .await,
            );
        }

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        for (game_id, clear) in games.iter().zip(&challenge_clears) {
            let hidden = crate::routes::achievements::game_is_hidden(&pool, *game_id)
                .await
                .unwrap();
            let row = video_row(
                &pool,
                VideoSubject::ChallengeClear(*clear),
                VideoVariant::Square,
            )
            .await;
            assert_eq!(
                row.is_some(),
                !hidden,
                "challenge sweep predicate must agree with game_is_hidden for {game_id}"
            );
        }
        for (game_id, clear) in games.iter().zip(&moment_clears) {
            let hidden = crate::routes::achievements::game_is_hidden(&pool, *game_id)
                .await
                .unwrap();
            let row = video_row(
                &pool,
                VideoSubject::MomentClear(*clear),
                VideoVariant::Vertical,
            )
            .await;
            assert_eq!(
                row.is_some(),
                !hidden,
                "moment sweep predicate must agree with game_is_hidden for {game_id}"
            );
        }
    }

    // ---- render ----

    #[sqlx::test(migrations = "../migrations")]
    async fn renders_challenge_clear_video_both_variants(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133101).await;
        let owner_snake = snake(&pool, owner, "challenge video snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        for turn in 0..=30 {
            seed_turn(&pool, game_id, turn).await;
        }
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(30),
        )
        .await;

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        let subject = VideoSubject::ChallengeClear(clear);
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            render_subject_video(&state, &pool, subject, variant)
                .await
                .unwrap();
            let row = video_row(&pool, subject, variant).await.unwrap();
            assert_eq!(row.status, "rendered");
            let byte_size = row.byte_size.expect("rendered carries byte_size");
            assert!(byte_size > 0);
            assert!(row.render_ms.is_some());
            let bytes = store
                .get(&subject.object_path(variant))
                .await
                .unwrap()
                .expect("stored object");
            assert_eq!(bytes.len(), byte_size as usize);
            // A real faststart MP4 at the variant's dimensions (the
            // pipeline renders with the short plan under cfg(test)).
            let parsed = crate::video::parse_mp4(&bytes);
            assert_eq!(parsed.top_level.first().map(String::as_str), Some("ftyp"));
            let moov_at = parsed.top_level.iter().position(|b| b == "moov").unwrap();
            let mdat_at = parsed.top_level.iter().position(|b| b == "mdat").unwrap();
            assert!(moov_at < mdat_at);
            assert_eq!(parsed.tracks.len(), 1);
            let track = &parsed.tracks[0];
            assert_eq!(track.hdlr, "vide");
            assert_eq!(
                (u32::from(track.width), u32::from(track.height)),
                variant.dimensions()
            );
            // Window 10..=30 (21 board frames) under the short plan.
            assert_eq!(
                track.sample_count,
                FramePlan::short().total_frames(21),
                "{variant:?}"
            );

            let events: Vec<_> = video_events(subject)
                .into_iter()
                .filter(|e| e.get("variant").map(String::as_str) == Some(variant.key()))
                .collect();
            assert_eq!(events.len(), 1, "one event per rendered row ({variant:?})");
            assert_eq!(
                events[0].get("result").map(String::as_str),
                Some("rendered")
            );
            assert_eq!(
                events[0].get("variant").map(String::as_str),
                Some(variant.key())
            );
            assert!(events[0].contains_key("challenge_clear_id"));
            assert!(
                events[0]
                    .get("bytes")
                    .and_then(|b| b.parse::<i64>().ok())
                    .unwrap_or(0)
                    > 0
            );
            assert!(events[0].contains_key("ms"));
        }
        // The accessor: a rendered variant resolves, the subject's other
        // row (also rendered now) resolves too.
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            assert_eq!(
                rendered_video_object_path(&pool, subject, variant)
                    .await
                    .unwrap(),
                Some(subject.object_path(variant))
            );
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn renders_moment_clear_video_both_variants(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133102).await;
        let owner_snake = snake(&pool, owner, "moment video snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        for turn in 0..=30 {
            seed_turn(&pool, game_id, turn).await;
        }
        let clear = seed_moment_clear(
            &pool,
            owner,
            "giant_slayer",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(30),
        )
        .await;

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        let subject = VideoSubject::MomentClear(clear);
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            // The accessor's moment arm: None while pending ...
            assert_eq!(
                rendered_video_object_path(&pool, subject, variant)
                    .await
                    .unwrap(),
                None,
                "a pending moment clear has no rendered video ({variant:?})"
            );
            render_subject_video(&state, &pool, subject, variant)
                .await
                .unwrap();
            let row = video_row(&pool, subject, variant).await.unwrap();
            assert_eq!(row.status, "rendered");
            assert_eq!(
                subject.object_path(variant),
                format!("videos/moments/{clear}-{}.mp4", variant.key())
            );
            assert!(
                store
                    .get(&subject.object_path(variant))
                    .await
                    .unwrap()
                    .is_some()
            );
            let events = video_events(subject);
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.get("variant").map(String::as_str) == Some(variant.key()))
                    .count(),
                1,
                "one rendered event for the {variant:?} moment row"
            );
            assert!(events.iter().all(|e| e.contains_key("moment_clear_id")));
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn rewardless_and_snakeless_clear_renders(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133103).await;
        let owner_snake = snake(&pool, owner, "rewardless snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        for turn in 0..=12 {
            seed_turn(&pool, game_id, turn).await;
        }
        // Reward-less Starter-Ladder member (avoid_walls: no reward).
        let rewardless = seed_challenge_clear(
            &pool,
            owner,
            "avoid_walls",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(9),
        )
        .await;
        // A battlesnake_id NULL clear: no snake line, pink default
        // outfit on the end card.
        let snakeless = seed_challenge_clear(
            &pool,
            user(&pool, 2133104).await,
            "survive_box",
            "base",
            None,
            Some(game_id),
            Some(9),
        )
        .await;

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        for clear in [rewardless, snakeless] {
            let subject = VideoSubject::ChallengeClear(clear);
            for variant in [VideoVariant::Square, VideoVariant::Vertical] {
                render_subject_video(&state, &pool, subject, variant)
                    .await
                    .unwrap();
                let row = video_row(&pool, subject, variant).await.unwrap();
                assert_eq!(row.status, "rendered", "{clear} {variant:?}");
                let bytes = store
                    .get(&subject.object_path(variant))
                    .await
                    .unwrap()
                    .expect("stored object");
                let parsed = crate::video::parse_mp4(&bytes);
                assert_eq!(parsed.tracks.len(), 1);
                assert_eq!(parsed.tracks[0].hdlr, "vide");
                assert_eq!(
                    (
                        u32::from(parsed.tracks[0].width),
                        u32::from(parsed.tracks[0].height)
                    ),
                    variant.dimensions()
                );
                assert!(
                    parsed.tracks[0].sample_count > 0,
                    "the short-plan render produced frames"
                );
                let events = video_events(subject);
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e.get("variant").map(String::as_str) == Some(variant.key()))
                        .count(),
                    1
                );
            }
        }
        // The end card content the reward-less path renders: no reward
        // line (the "Cleared {title}" arm), default outfit.
        let avoid = crate::customizations::challenges::production_registry()
            .iter()
            .find(|d| d.slug == "avoid_walls")
            .unwrap();
        let content = challenge_content(
            avoid,
            crate::customizations::challenges::ChallengeTier::Base,
            None,
        );
        assert_eq!(content.reward_line, None);
        assert_eq!(content.head_slug, "default");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn video_attempt_cap_fails_terminally_with_failing_renderer(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133105).await;
        let owner_snake = snake(&pool, owner, "attempt cap snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        for turn in 0..=12 {
            seed_turn(&pool, game_id, turn).await;
        }
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(9),
        )
        .await;
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        let subject = VideoSubject::ChallengeClear(clear);
        let variant = VideoVariant::Square;
        let clear_video_id = video_id_for(&pool, subject, variant).await;
        // The seam is keyed by the row id.
        seam(|s| {
            s.fail_render.insert(clear_video_id);
        });

        for expected_attempts in 1..=CLEAR_VIDEO_MAX_ATTEMPTS {
            render_clear_video(&state, clear_video_id).await.unwrap();
            let row = video_row(&pool, subject, variant).await.unwrap();
            let expected_status = if expected_attempts < CLEAR_VIDEO_MAX_ATTEMPTS {
                "pending"
            } else {
                "failed"
            };
            assert_eq!(
                (row.status.as_str(), row.attempts),
                (expected_status, expected_attempts)
            );
            if expected_attempts < CLEAR_VIDEO_MAX_ATTEMPTS {
                // The lease outlives any render, so the test must expire
                // it between attempts.
                sqlx::query(
                    "UPDATE clear_videos SET last_attempt_at = NOW() - INTERVAL '20 minutes' WHERE clear_video_id = $1",
                )
                .bind(clear_video_id)
                .execute(&pool)
                .await
                .unwrap();
            }
        }
        assert!(
            store
                .get(&subject.object_path(variant))
                .await
                .unwrap()
                .is_none(),
            "no object for a failed render"
        );
        let events: Vec<_> = video_events(subject)
            .into_iter()
            .filter(|e| e.get("variant").map(String::as_str) == Some(variant.key()))
            .collect();
        assert_eq!(events.len(), CLEAR_VIDEO_MAX_ATTEMPTS as usize);
        assert!(
            events
                .iter()
                .all(|e| e.get("result").map(String::as_str) == Some("failed"))
        );

        // Terminal: the sweep leaves it alone (no new job or event) —
        // but the subject still misses its vertical row, so the sweep
        // admits THAT one (the sibling variant is independent).
        let jobs_before = video_jobs(&pool, clear_video_id).await.len();
        backdate_updated_at(&pool, clear_video_id).await;
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        assert_eq!(
            video_jobs(&pool, clear_video_id).await.len(),
            jobs_before,
            "no re-drive for the terminally failed row"
        );
        assert_eq!(
            video_row(&pool, subject, variant).await.unwrap().status,
            "failed"
        );
        let after: Vec<_> = video_events(subject)
            .into_iter()
            .filter(|e| e.get("variant").map(String::as_str) == Some(variant.key()))
            .collect();
        assert_eq!(after.len(), CLEAR_VIDEO_MAX_ATTEMPTS as usize);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn stale_pending_is_re_enqueued_once(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = video_state(&pool).await;
        let owner = user(&pool, 2133106).await;
        let owner_snake = snake(&pool, owner, "stale video snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        seed_turn(&pool, game_id, 0).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(0),
        )
        .await;
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        let subject = VideoSubject::ChallengeClear(clear);
        let variant = VideoVariant::Square;
        let clear_video_id = video_id_for(&pool, subject, variant).await;

        backdate_updated_at(&pool, clear_video_id).await;
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        assert_eq!(
            video_jobs(&pool, clear_video_id).await.len(),
            2,
            "one re-drive job"
        );
        // The updated_at bump means the very next tick re-drives nothing.
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        assert_eq!(video_jobs(&pool, clear_video_id).await.len(), 2);

        render_subject_video(&state, &pool, subject, variant)
            .await
            .unwrap();
        assert_eq!(
            video_row(&pool, subject, variant).await.unwrap().status,
            "rendered"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn stranded_pending_at_cap_marked_failed_by_sweep(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, _store) = video_state(&pool).await;
        let owner = user(&pool, 2133107).await;
        let owner_snake = snake(&pool, owner, "stranded video owner").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        seed_turn(&pool, game_id, 0).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(0),
        )
        .await;
        // A process death during attempt 3 leaves this exact pair of
        // rows (both variants, so the subject is not a candidate either).
        for variant in ["square", "vertical"] {
            sqlx::query(
                "INSERT INTO clear_videos (source, challenge_clear_id, variant, status, attempts) VALUES ('challenge', $1, $2, 'pending', $3)",
            )
            .bind(clear)
            .bind(variant)
            .bind(CLEAR_VIDEO_MAX_ATTEMPTS)
            .execute(&pool)
            .await
            .unwrap();
        }
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let clear_video_id =
                video_id_for(&pool, VideoSubject::ChallengeClear(clear), variant).await;
            backdate_updated_at(&pool, clear_video_id).await;
        }

        run_clear_video_sweep(&state, PAST_NOW).await.unwrap();
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            assert_eq!(
                video_row(&pool, VideoSubject::ChallengeClear(clear), variant)
                    .await
                    .unwrap()
                    .status,
                "failed"
            );
        }
        let events = video_events(VideoSubject::ChallengeClear(clear));
        assert_eq!(events.len(), 2, "one failed event per variant");
        assert!(
            events
                .iter()
                .all(|e| e.get("result").map(String::as_str) == Some("failed"))
        );
        assert!(
            events
                .iter()
                .all(|e| e.get("ms").map(String::as_str) == Some("0"))
        );
        assert!(
            events
                .iter()
                .all(|e| e.get("bytes").map(String::as_str) == Some("0"))
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn deleted_game_between_sweep_and_render_fails_terminally(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133108).await;
        let owner_snake = snake(&pool, owner, "deleted game snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        seed_turn(&pool, game_id, 0).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(0),
        )
        .await;
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        let subject = VideoSubject::ChallengeClear(clear);
        let variant = VideoVariant::Square;
        let clear_video_id = video_id_for(&pool, subject, variant).await;

        sqlx::query("DELETE FROM games WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();

        render_clear_video(&state, clear_video_id).await.unwrap();
        let row = video_row(&pool, subject, variant).await.unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(store.put_count(), 0);
        let events: Vec<_> = video_events(subject)
            .into_iter()
            .filter(|e| e.get("variant").map(String::as_str) == Some(variant.key()))
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].get("result").map(String::as_str), Some("failed"));

        // No loop: a gameless clear is not a candidate (NULL game_id
        // after the FK nulls it), so the sweep neither re-drives the
        // failed row nor inserts a new one.
        backdate_updated_at(&pool, clear_video_id).await;
        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        assert_eq!(
            video_jobs(&pool, clear_video_id).await.len(),
            1,
            "only the first job"
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM clear_videos WHERE challenge_clear_id = $1 AND variant = 'square'",
        )
        .bind(clear)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 1, "no new square row for a gameless clear");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn hidden_game_render_deletes_both_variant_rows(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133109).await;
        let owner_snake = snake(&pool, owner, "hidden video snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        seed_turn(&pool, game_id, 0).await;
        let private_lb = crate::models::private_leaderboard::create(
            &pool,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Video hidden".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        crate::models::leaderboard::create_leaderboard_game(&pool, private_lb, game_id)
            .await
            .unwrap();
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(0),
        )
        .await;

        run_clear_video_sweep(&state, ALL_LIVE_NOW).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clear_videos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        assert_eq!(store.put_count(), 0);
        let jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'RenderClearVideoJob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(jobs, 0);

        // Rows that slipped in before the game flipped private are
        // deleted by the render job — BOTH variants together, and the
        // sibling job on the deleted row no-ops.
        let subject = VideoSubject::ChallengeClear(clear);
        let square_id: Uuid = sqlx::query_scalar(
            "INSERT INTO clear_videos (source, challenge_clear_id, variant, status) VALUES ('challenge', $1, 'square', 'pending') RETURNING clear_video_id",
        )
        .bind(clear)
        .fetch_one(&pool)
        .await
        .unwrap();
        let vertical_id: Uuid = sqlx::query_scalar(
            "INSERT INTO clear_videos (source, challenge_clear_id, variant, status) VALUES ('challenge', $1, 'vertical', 'pending') RETURNING clear_video_id",
        )
        .bind(clear)
        .fetch_one(&pool)
        .await
        .unwrap();

        render_clear_video(&state, square_id).await.unwrap();
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            assert!(
                video_row(&pool, subject, variant).await.is_none(),
                "row deleted ({variant:?})"
            );
        }
        assert_eq!(store.put_count(), 0);
        assert!(video_events(subject).is_empty());
        // The sibling job no-ops on its missing row.
        render_clear_video(&state, vertical_id).await.unwrap();
        assert_eq!(store.put_count(), 0);
        assert!(video_events(subject).is_empty());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unknown_def_fails_the_row_terminally(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (state, store) = video_state(&pool).await;
        let owner = user(&pool, 2133110).await;
        let owner_snake = snake(&pool, owner, "drift snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1).await;
        seed_turn(&pool, game_id, 0).await;
        // Registry drift: a clear whose slug is not in the registry.
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "gone_def",
            "base",
            Some(owner_snake),
            Some(game_id),
            Some(0),
        )
        .await;
        let clear_video_id: Uuid = sqlx::query_scalar(
            "INSERT INTO clear_videos (source, challenge_clear_id, variant, status) VALUES ('challenge', $1, 'square', 'pending') RETURNING clear_video_id",
        )
        .bind(clear)
        .fetch_one(&pool)
        .await
        .unwrap();

        render_clear_video(&state, clear_video_id).await.unwrap();
        let row = video_row(
            &pool,
            VideoSubject::ChallengeClear(clear),
            VideoVariant::Square,
        )
        .await
        .unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(store.put_count(), 0);
        let events = video_events(VideoSubject::ChallengeClear(clear));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].get("result").map(String::as_str), Some("failed"));
    }
}
