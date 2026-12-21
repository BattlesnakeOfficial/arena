//! Public share pages for challenge clears, moment clears, and set
//! completions (DEV-2868): `/challenges/{slug}/cleared/{tier}/{user_id}`,
//! `/moments/{slug}/cleared/{tier}/{user_id}`, and
//! `/sets/{slug}/completed/{user_id}`.
//!
//! One module for all three families: they share the view shape, the
//! release gates, the page body, the POST cores, and the event
//! emitters; the per-family code reduces to the `sqlx::query!`
//! instances (compile-checked macros can't be shared across tables —
//! the PR 2 precedent) and the def accessors.
//!
//! The no-leak rule (DEV-2119, hard rule since 2026-11-30): every page,
//! OG card, clip, and POST route 404s with the branded 404,
//! indistinguishable from a made-up slug, when the slug is unknown, the
//! def is not `release.live(now)` (for sets: the set's OWN release, the
//! award gate — not the DEV-2864 `reveal`), the tier doesn't exist for
//! the def, the user id is malformed, or there is no clear row. Each
//! route checks this locally, defense in depth.

use axum::{
    extract::{Form, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use axum_macros::debug_handler;
use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context as _, eyre};
use maud::{Markup, html};
use uuid::Uuid;

use crate::{
    arena_assets::asset_url,
    clear_videos::{VideoSubject, rendered_video_object_path},
    components::{
        avatar::user_avatar,
        page_factory::PageFactory,
        share::{ShareDownload, share_actions, social_post_links},
    },
    customizations::{
        challenges::{ChallengeDef, ChallengeTier},
        chip_color,
        moments::{MomentDef, MomentTier},
        sets::SetDef,
    },
    errors::{ServerError, ServerResult},
    models::{
        battlesnake::{self, Battlesnake},
        user::{User, get_user_by_id},
    },
    routes::{
        achievements::{
            PublicGame, ShareActionForm, ShareCtaForm, game_is_hidden, is_crawler, opponent_list,
            public_game, referrer_class,
        },
        auth::OptionalUser,
        customizations::{member_def, set_member_row},
    },
    state::AppState,
    video::VideoVariant,
};

// ---------------------------------------------------------------------------
// Release gates (registry + tier, exact-match and case-sensitive,
// mirroring routes::challenges::resolve_live)
// ---------------------------------------------------------------------------

/// A live def + a tier that exists for it, or None. Unreleased and
/// nonexistent slugs are indistinguishable; "hard" only when the def
/// defines one; anything else is not a tier.
fn resolve_live_tier<'a>(
    registry: &'a [ChallengeDef],
    slug: &str,
    tier: &str,
    now: DateTime<Utc>,
) -> Option<(&'a ChallengeDef, ChallengeTier)> {
    let def = registry
        .iter()
        .find(|def| def.slug == slug && def.release.live(now))?;
    let tier = match tier {
        "base" => ChallengeTier::Base,
        "hard" if def.hard.is_some() => ChallengeTier::Hard,
        _ => return None,
    };
    Some((def, tier))
}

fn resolve_live_moment_tier<'a>(
    registry: &'a [MomentDef],
    slug: &str,
    tier: &str,
    now: DateTime<Utc>,
) -> Option<(&'a MomentDef, MomentTier)> {
    let def = registry
        .iter()
        .find(|def| def.slug == slug && def.release.live(now))?;
    let tier = match tier {
        "base" => MomentTier::Base,
        "hard" if def.hard.is_some() => MomentTier::Hard,
        _ => return None,
    };
    Some((def, tier))
}

fn resolve_live_set<'a>(sets: &'a [SetDef], slug: &str, now: DateTime<Utc>) -> Option<&'a SetDef> {
    sets.iter()
        .find(|def| def.slug == slug && def.release.live(now))
}

/// The `ChallengeTierDef::name` the page and card print.
pub(crate) fn challenge_tier_name(def: &ChallengeDef, tier: ChallengeTier) -> &'static str {
    match tier {
        ChallengeTier::Base => def.base.name,
        ChallengeTier::Hard => def.hard.as_ref().map_or(def.base.name, |hard| hard.name),
    }
}

/// The `MomentTierDef::name` the page and card print.
pub(crate) fn moment_tier_name(def: &MomentDef, tier: MomentTier) -> &'static str {
    match tier {
        MomentTier::Base => def.base.name,
        MomentTier::Hard => def.hard.as_ref().map_or(def.base.name, |hard| hard.name),
    }
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

/// The card-visible core of one challenge clear: def, tier, owner,
/// date, snake. No opponent data — the card path can't reach any by
/// construction, exactly like EarnView.
pub(crate) struct ChallengeClearView<'a> {
    pub def: &'a ChallengeDef,
    pub tier: ChallengeTier,
    pub owner: User,
    pub cleared_at: DateTime<Utc>,
    pub snake: Option<Battlesnake>,
    /// Replay context, only for clears with a public game (None when the
    /// game is gone or hidden — over-hiding is the safe direction).
    pub game: Option<PublicGame>,
    /// A rendered clip exists AND the game is public — the page folds
    /// both and can't tell pending/failed/no-clip/hidden apart.
    pub clip_ready: bool,
    /// Rendered video variants AND a public game (folded like
    /// `clip_ready` — over-hiding is the safe direction; the routes 404
    /// on hidden games anyway, so a hidden game must not advertise
    /// buttons). DEV-2870.
    pub videos: RenderedVideos,
    /// Hard tier only: a base clear row exists (the proxy for "the hard
    /// clear granted the head" — the award path's real decision skips
    /// items already in the upfront ownership snapshot, which covers
    /// heads from any source; the proxy is exact only for clear-sourced
    /// heads, and the error direction is over-crediting the reward
    /// LINE, never a leak).
    pub base_clear: bool,
}

pub(crate) struct MomentClearView<'a> {
    pub def: &'a MomentDef,
    pub tier: MomentTier,
    pub owner: User,
    pub cleared_at: DateTime<Utc>,
    pub snake: Option<Battlesnake>,
    /// Replay context, only for clears with a public game.
    pub game: Option<PublicGame>,
    /// A rendered clip exists AND the game is public.
    pub clip_ready: bool,
    /// Rendered video variants AND a public game (DEV-2870; folded like
    /// `clip_ready`).
    pub videos: RenderedVideos,
    /// Hard tier only: a base clear row exists (the same proxy and
    /// error-direction argument as `ChallengeClearView::base_clear`).
    pub base_clear: bool,
}

pub(crate) struct SetClearView<'a> {
    pub def: &'a SetDef,
    pub owner: User,
    pub completed_at: DateTime<Utc>,
    /// Resolved member display names, registry order; a member that
    /// doesn't resolve (registry drift) renders nothing, never a slug.
    pub members: Vec<&'static str>,
}

/// Which branded-video variants are rendered for a clear (DEV-2870).
/// Folded with game publicness by the loaders, exactly like
/// `clip_ready` — a hidden game shows none.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RenderedVideos {
    pub(crate) square: bool,
    pub(crate) vertical: bool,
}

impl RenderedVideos {
    /// Fold rendered-variant rows (from `SELECT variant … WHERE status
    /// = 'rendered'`); unknown keys (impossible via the CHECK) are
    /// ignored.
    fn from_keys(keys: &[String]) -> Self {
        let mut out = Self::default();
        for key in keys {
            match key.as_str() {
                "square" => out.square = true,
                "vertical" => out.vertical = true,
                _ => {}
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Loaders (one gate path for the page, the OG card, and the POST
// targets — defense in depth)
// ---------------------------------------------------------------------------

/// One challenge clear for any share surface, or None when any gate
/// fails: unknown slug, def not live at `now`, tier that doesn't exist,
/// or no clear row.
pub(crate) async fn load_challenge_clear_view<'a>(
    pool: &sqlx::PgPool,
    registry: &'a [ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: Uuid,
) -> cja::Result<Option<ChallengeClearView<'a>>> {
    let Some((def, tier)) = resolve_live_tier(registry, slug, tier, now) else {
        return Ok(None);
    };
    let clear = sqlx::query!(
        "SELECT challenge_clear_id, battlesnake_id, game_id, turn_number, earned_at
         FROM challenge_clears
         WHERE user_id = $1 AND challenge = $2 AND tier = $3",
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to read challenge clear")?;
    let Some(clear) = clear else { return Ok(None) };
    // Owner and snake are independent once the clear row is read — run
    // them together instead of paying two sequential round trips.
    let (owner, snake) = tokio::try_join!(get_user_by_id(pool, user_id), async {
        match clear.battlesnake_id {
            Some(id) => battlesnake::get_battlesnake_by_id(pool, id).await,
            None => Ok(None),
        }
    })
    .wrap_err("Failed to load clear share page owner and snake")?;
    let Some(owner) = owner else { return Ok(None) };
    let game = match clear.game_id {
        Some(game_id) => public_game(pool, game_id, user_id, clear.battlesnake_id).await?,
        None => None,
    };
    // clip_ready folds rendered + public, exactly like the achievement
    // page — the page can't tell pending/failed/no-clip/hidden apart.
    let clip_ready = match &game {
        Some(_) => crate::clips::rendered_clip_object_path(
            pool,
            crate::clips::ClipSubject::ChallengeClear(clear.challenge_clear_id),
        )
        .await?
        .is_some(),
        None => false,
    };
    // Video availability folds the same way (DEV-2870): only a public
    // game's rendered variants show; over-hiding is the safe direction.
    let videos = match &game {
        Some(_) => {
            let keys = sqlx::query!(
                "SELECT variant FROM clear_videos
                 WHERE challenge_clear_id = $1 AND status = 'rendered'",
                clear.challenge_clear_id,
            )
            .fetch_all(pool)
            .await
            .wrap_err("Failed to read challenge clear videos")?;
            RenderedVideos::from_keys(&keys.into_iter().map(|row| row.variant).collect::<Vec<_>>())
        }
        None => RenderedVideos::default(),
    };
    // Hard pages name the head only when the hard clear granted it (the
    // base-clear proxy).
    let base_clear = if matches!(tier, ChallengeTier::Hard) {
        sqlx::query!(
            r#"SELECT EXISTS (
                SELECT 1 FROM challenge_clears
                WHERE user_id = $1 AND challenge = $2 AND tier = 'base'
            ) AS "base_clear!""#,
            user_id,
            def.slug,
        )
        .fetch_one(pool)
        .await
        .wrap_err("Failed to check base clear")?
        .base_clear
    } else {
        false
    };
    Ok(Some(ChallengeClearView {
        def,
        tier,
        owner,
        cleared_at: clear.earned_at,
        snake,
        game,
        clip_ready,
        videos,
        base_clear,
    }))
}

/// One moment clear for any share surface, or None when any gate fails.
pub(crate) async fn load_moment_clear_view<'a>(
    pool: &sqlx::PgPool,
    registry: &'a [MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: Uuid,
) -> cja::Result<Option<MomentClearView<'a>>> {
    let Some((def, tier)) = resolve_live_moment_tier(registry, slug, tier, now) else {
        return Ok(None);
    };
    let clear = sqlx::query!(
        "SELECT moment_clear_id, battlesnake_id, game_id, turn_number, earned_at
         FROM moment_clears
         WHERE user_id = $1 AND moment = $2 AND tier = $3",
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to read moment clear")?;
    let Some(clear) = clear else { return Ok(None) };
    let (owner, snake) = tokio::try_join!(get_user_by_id(pool, user_id), async {
        match clear.battlesnake_id {
            Some(id) => battlesnake::get_battlesnake_by_id(pool, id).await,
            None => Ok(None),
        }
    })
    .wrap_err("Failed to load moment clear owner and snake")?;
    let Some(owner) = owner else { return Ok(None) };
    let game = match clear.game_id {
        Some(game_id) => public_game(pool, game_id, user_id, clear.battlesnake_id).await?,
        None => None,
    };
    let clip_ready = match &game {
        Some(_) => crate::clips::rendered_clip_object_path(
            pool,
            crate::clips::ClipSubject::MomentClear(clear.moment_clear_id),
        )
        .await?
        .is_some(),
        None => false,
    };
    // Video availability folds the same way (DEV-2870).
    let videos = match &game {
        Some(_) => {
            let keys = sqlx::query!(
                "SELECT variant FROM clear_videos
                 WHERE moment_clear_id = $1 AND status = 'rendered'",
                clear.moment_clear_id,
            )
            .fetch_all(pool)
            .await
            .wrap_err("Failed to read moment clear videos")?;
            RenderedVideos::from_keys(&keys.into_iter().map(|row| row.variant).collect::<Vec<_>>())
        }
        None => RenderedVideos::default(),
    };
    // Hard pages name the head only when the hard clear granted it (the
    // base-clear proxy).
    let base_clear = if matches!(tier, MomentTier::Hard) {
        sqlx::query!(
            r#"SELECT EXISTS (
                SELECT 1 FROM moment_clears
                WHERE user_id = $1 AND moment = $2 AND tier = 'base'
            ) AS "base_clear!""#,
            user_id,
            def.slug,
        )
        .fetch_one(pool)
        .await
        .wrap_err("Failed to check base clear")?
        .base_clear
    } else {
        false
    };
    Ok(Some(MomentClearView {
        def,
        tier,
        owner,
        cleared_at: clear.earned_at,
        snake,
        game,
        clip_ready,
        videos,
        base_clear,
    }))
}

/// One set completion for any share surface, or None when any gate
/// fails. The gate is the set's OWN release (the award gate), not the
/// DEV-2864 `reveal` — a seeded `set_clears` row pre-release must still
/// 404. No `member_cleared` re-check: the page exists only because a
/// `set_clears` row exists, and a set only awards when every member's
/// base tier cleared — all members render Unlocked by definition (and
/// `sets::validate_registry` enforces set release_at == max member
/// release_at, so the member list can't name an unreleased def).
pub(crate) async fn load_set_clear_view<'a>(
    pool: &sqlx::PgPool,
    sets: &'a [SetDef],
    challenges: &[ChallengeDef],
    moments: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    user_id: Uuid,
) -> cja::Result<Option<SetClearView<'a>>> {
    let Some(def) = resolve_live_set(sets, slug, now) else {
        return Ok(None);
    };
    let completed = sqlx::query!(
        "SELECT completed_at FROM set_clears WHERE user_id = $1 AND set_slug = $2",
        user_id,
        def.slug,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to read set clear")?;
    let Some(completed) = completed else {
        return Ok(None);
    };
    let owner = get_user_by_id(pool, user_id)
        .await
        .wrap_err("Failed to load set completion owner")?;
    let Some(owner) = owner else { return Ok(None) };
    let members = def
        .members
        .iter()
        .filter_map(|member| member_def(member, challenges, moments).map(|(name, _)| name))
        .collect();
    Ok(Some(SetClearView {
        def,
        owner,
        completed_at: completed.completed_at,
        members,
    }))
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

pub(crate) fn challenge_clear_page_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/challenges/{slug}/cleared/{tier}/{user_id}")
}

pub(crate) fn challenge_clear_clip_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/challenges/{slug}/cleared/{tier}/{user_id}/clip.gif")
}

pub(crate) fn challenge_clear_video_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/challenges/{slug}/cleared/{tier}/{user_id}/video.mp4")
}

pub(crate) fn challenge_clear_video_vertical_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/challenges/{slug}/cleared/{tier}/{user_id}/video-9x16.mp4")
}

pub(crate) fn moment_clear_page_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/moments/{slug}/cleared/{tier}/{user_id}")
}

pub(crate) fn moment_clear_clip_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/moments/{slug}/cleared/{tier}/{user_id}/clip.gif")
}

pub(crate) fn moment_clear_video_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/moments/{slug}/cleared/{tier}/{user_id}/video.mp4")
}

pub(crate) fn moment_clear_video_vertical_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/moments/{slug}/cleared/{tier}/{user_id}/video-9x16.mp4")
}

pub(crate) fn set_completion_page_path(slug: &str, user_id: Uuid) -> String {
    format!("/sets/{slug}/completed/{user_id}")
}

// ---------------------------------------------------------------------------
// POST targets and cores
// ---------------------------------------------------------------------------

/// A validated share target for the event: the def slug + the owner.
/// Err on EVERY gate — unknown slug, unreleased def, tier that doesn't
/// exist, malformed id, no clear row — exactly the
/// achievements::valid_share_target shape (one failure channel, 404).
pub(crate) struct ClearTarget {
    pub slug: &'static str,
    pub user_id: Uuid,
}

/// The slug names a live def and tier this user cleared (else a 404 — a
/// malformed id must not leak a plain 400).
pub(crate) async fn valid_challenge_clear_target(
    pool: &sqlx::PgPool,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
) -> ServerResult<ClearTarget, StatusCode> {
    let Some((def, tier)) = resolve_live_tier(registry, slug, tier, now) else {
        return Err(not_found_error());
    };
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Err(not_found_error());
    };
    let exists = sqlx::query!(
        r#"SELECT EXISTS (
            SELECT 1 FROM challenge_clears
            WHERE user_id = $1 AND challenge = $2 AND tier = $3
        ) AS "exists!""#,
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to check challenge clear")?
    .exists;
    if exists {
        Ok(ClearTarget {
            slug: def.slug,
            user_id,
        })
    } else {
        Err(not_found_error())
    }
}

pub(crate) async fn valid_moment_clear_target(
    pool: &sqlx::PgPool,
    registry: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
) -> ServerResult<ClearTarget, StatusCode> {
    let Some((def, tier)) = resolve_live_moment_tier(registry, slug, tier, now) else {
        return Err(not_found_error());
    };
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Err(not_found_error());
    };
    let exists = sqlx::query!(
        r#"SELECT EXISTS (
            SELECT 1 FROM moment_clears
            WHERE user_id = $1 AND moment = $2 AND tier = $3
        ) AS "exists!""#,
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to check moment clear")?
    .exists;
    if exists {
        Ok(ClearTarget {
            slug: def.slug,
            user_id,
        })
    } else {
        Err(not_found_error())
    }
}

pub(crate) async fn valid_set_target(
    pool: &sqlx::PgPool,
    sets: &[SetDef],
    now: DateTime<Utc>,
    slug: &str,
    user_id: &str,
) -> ServerResult<ClearTarget, StatusCode> {
    let Some(def) = resolve_live_set(sets, slug, now) else {
        return Err(not_found_error());
    };
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Err(not_found_error());
    };
    let exists = sqlx::query!(
        r#"SELECT EXISTS (
            SELECT 1 FROM set_clears WHERE user_id = $1 AND set_slug = $2
        ) AS "exists!""#,
        user_id,
        def.slug,
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to check set clear")?
    .exists;
    if exists {
        Ok(ClearTarget {
            slug: def.slug,
            user_id,
        })
    } else {
        Err(not_found_error())
    }
}

/// The CTA values each family's page can render. Moment pages render no
/// CTA row (moments have no public page): the list is empty and any
/// posted value is junk → 400.
const CHALLENGE_CTAS: &[&str] = &["challenge", "get_started"];
const MOMENT_CTAS: &[&str] = &[];
const SET_CTAS: &[&str] = &["achievements", "get_started"];

async fn share_action_core(
    viewer: Option<&User>,
    target: ClearTarget,
    channel: &str,
    source: &str,
) -> ServerResult<StatusCode, StatusCode> {
    // An unknown channel is client junk, not a server error: a bare 400
    // without the ERROR-level logging a ServerError would do.
    if !matches!(channel, "native" | "copy" | "download" | "bluesky" | "x") {
        return Ok(StatusCode::BAD_REQUEST);
    }
    // The clicker, not the clear: "owner" when the signed-in viewer is
    // the page's owner; "visitor" for signed-in others and guests.
    let sharer = if viewer.is_some_and(|v| v.user_id == target.user_id) {
        "owner"
    } else {
        "visitor"
    };
    emit_share_action(source, target.slug, target.user_id, channel, sharer);
    Ok(StatusCode::NO_CONTENT)
}

async fn cta_click_core(
    target: ClearTarget,
    cta: &str,
    valid_ctas: &[&str],
    source: &str,
) -> ServerResult<StatusCode, StatusCode> {
    if !valid_ctas.contains(&cta) {
        return Ok(StatusCode::BAD_REQUEST);
    }
    emit_cta_click(source, target.slug, target.user_id, cta);
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Event emitters (mirror the achievement shapes + `source`)
// ---------------------------------------------------------------------------

fn emit_share_page_view(source: &str, slug: &str, owner_id: Uuid, referrer: &str) {
    cja::product_event!(
        name: "share_page_view",
        user_id: None,
        message: "Clear share page viewed",
        properties: {
            slug = slug,
            owner_id = %owner_id,
            referrer = referrer,
            source = source,
        }
    );
}

fn emit_share_action(source: &str, slug: &str, owner_id: Uuid, channel: &str, sharer: &str) {
    cja::product_event!(
        name: "share_action",
        user_id: None,
        message: "Clear share action",
        properties: {
            slug = slug,
            owner_id = %owner_id,
            channel = channel,
            sharer = sharer,
            source = source,
        }
    );
}

fn emit_cta_click(source: &str, slug: &str, owner_id: Uuid, cta: &str) {
    cja::product_event!(
        name: "share_cta_click",
        user_id: None,
        message: "Clear share CTA click",
        properties: {
            slug = slug,
            owner_id = %owner_id,
            cta = cta,
            source = source,
        }
    );
}

// ---------------------------------------------------------------------------
// The shared page body (the achievement page's content block,
// parameterized; reuses every CSS class as-is)
// ---------------------------------------------------------------------------

/// One reward image for the header art: (url, alt).
struct RewardImg {
    url: String,
    alt: String,
}

struct ClipFigure {
    path: String,
    alt: String,
    /// The owner-only download link's filename.
    download_name: String,
}

/// The inline square video (rendered AND public, DEV-2870). Replaces
/// the GIF figure; the GIF is the not-yet-rendered branch. The owner's
/// download buttons live in the share actions row, not the figure.
///
/// `poster` carries the GIF clip's path when the GIF is rendered too:
/// the task's "GIF as fallback" applies *after* the video renders as
/// well — the poster paints while the MP4 streams, stays visible when
/// a browser blocks autoplay, and remains when a browser can't decode
/// H.264 (a failed load keeps the poster frame up), so those visitors
/// see the replay clip instead of an empty box.
struct VideoFigure {
    path: String,
    /// The GIF clip route, when `clip_ready` (omitted otherwise).
    poster: Option<String>,
}

/// The primary visitor CTA. Moment pages pass None (no CTA row).
struct ClearCta {
    href: String,
    label: &'static str,
    /// data-share-cta value.
    cta: &'static str,
}

/// Everything the family-neutral page body renders. Built by each
/// family's response function; the reward line/verb/CTA differences all
/// live in the constructor, not in markup.
struct ClearShareBody<'a> {
    base_path: String,
    page_url: String,
    name: &'static str,
    description: &'static str,
    /// "Cleared" | "Completed".
    badge: &'static str,
    /// e.g. "Cleared Mar 3, 2027 · Survive 500".
    owner_meta: String,
    reward_imgs: Vec<RewardImg>,
    /// None for reward-less defs.
    reward_line: Option<String>,
    owner: &'a User,
    snake: Option<&'a Battlesnake>,
    /// "Cleared by" | "Earned by".
    snake_verb: &'static str,
    game: Option<&'a PublicGame>,
    /// "Cleared" | "Earned".
    game_verb: &'static str,
    /// The inline square video, when rendered (replaces `clip`).
    video: Option<VideoFigure>,
    clip: Option<ClipFigure>,
    share_text: String,
    downloads: Vec<ShareDownload<'a>>,
    cta: Option<ClearCta>,
    /// Set pages only: prebuilt member rows.
    members: Option<Markup>,
    is_owner: bool,
    is_guest: bool,
}

fn clear_share_body(body: &ClearShareBody<'_>) -> Markup {
    html! {
        div class="ach-share" data-share-page data-share-url=(body.page_url)
             data-share-base=(body.base_path) {
            header class="ach-share-head" {
                div class="ach-share-art" {
                    @for img in &body.reward_imgs {
                        img src=(img.url) alt=(img.alt) width="88" height="88";
                    }
                }
                div {
                    span class="badge ok" { (body.badge) }
                    h1 { (body.name) }
                    p class="ach-share-description" { (body.description) }
                }
            }
            div class="ach-share-owner" {
                (user_avatar(body.owner.avatar_url.as_deref(), &body.owner.username, "avatar"))
                div {
                    a class="name" href=(format!("/users/{}/{}", body.owner.username, body.owner.user_id)) { (body.owner.public_name()) }
                    div class="meta" { (body.owner_meta) }
                }
            }
            @if let Some(line) = &body.reward_line {
                p class="ach-share-game" { (line) }
            }
            @if let Some(snake) = body.snake {
                p class="ach-share-snake" {
                    span class="chip" style={"background:" (chip_color(&snake.color))} {}
                    span class="ach-share-snake-name" { (body.snake_verb) " " (snake.name) }
                }
            }
            @if let Some(game) = body.game {
                p class="ach-share-game" {
                    @if game.opponents.is_empty() {
                        (body.game_verb) " in a public game. "
                    } @else {
                        (body.game_verb) " in a game against " (opponent_list(&game.opponents)) ". "
                    }
                    a href=(format!("/games/{}", game.game_id)) { "Watch the replay" }
                }
            }
            // The stored clip or branded video, streamed as bytes by
            // the clip/video routes. The video is shown when the square
            // variant is rendered AND the game is public (folded by the
            // loader); the GIF is the not-yet-rendered branch — and,
            // once the video renders, the GIF rides along as the video
            // poster (autoplay-blocked / no-H.264 / still-loading
            // visitors see the clip, not an empty box).
            @if let Some(video) = &body.video {
                figure class="ach-share-clip" {
                    // Maud's boolean attributes are bare names (no
                    // `;` — that terminates the element and turns the
                    // rest into bogus sibling elements; the exact-
                    // fragment page test pins this). `poster=[…]` is
                    // Maud's optional attribute: emitted only when the
                    // GIF is rendered.
                    video src=(video.path) poster=[video.poster.as_deref()] muted loop playsinline autoplay {}
                }
            } @else if let Some(clip) = &body.clip {
                figure class="ach-share-clip" {
                    img src=(clip.path) alt=(clip.alt) width="504" height="504" loading="lazy";
                    @if body.is_owner {
                        a class="btn" href=(clip.path) download=(clip.download_name)
                           data-share-download { "Download Clip" }
                    }
                }
            }
            @if let Some(members) = &body.members {
                div class="cz-set-members" { (members) }
            }
            @if body.is_owner {
                (share_actions(&body.page_url, &body.share_text, &body.downloads))
            } @else {
                // Visitors hype the page with the social links; the
                // copy/download tools stay owner-only.
                div class="share-links" {
                    (social_post_links(&body.page_url, &body.share_text))
                }
                @if let Some(cta) = &body.cta {
                    div class="share-cta" {
                        a class="btn solid" href=(cta.href) data-share-cta=(cta.cta) { (cta.label) }
                        @if body.is_guest {
                            a class="btn" href="/login" data-share-cta="get_started" { "Get started on Battlesnake" }
                        }
                    }
                }
            }
            // Served for owners and visitors alike: the CTA links are
            // wired by the same entry as the share buttons.
            script src=(asset_url("share-card.js")) {}
        }
    }
}

// ---------------------------------------------------------------------------
// Page response functions (registry/clock injectable — this is what
// the leak tests call with pinned `now`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)] // mirrors the web handler's
// extractor set — the plan binds this surface for the tests.
pub(crate) async fn challenge_clear_page_response(
    state: &AppState,
    viewer: Option<User>,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    headers: &HeaderMap,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    // Truncated or mangled share links land on the branded 404, not a
    // plain extractor rejection.
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Ok(crate::routes::render_not_found(page_factory));
    };
    let Some(view) = load_challenge_clear_view(&state.db, registry, now, slug, tier, user_id)
        .await
        .wrap_err("Failed to load challenge clear share view")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };
    let is_owner = viewer.as_ref().is_some_and(|v| v.user_id == user_id);
    // The view metric measures reach beyond the owner: owner fetches,
    // crawler fetchers, and prefetches all get the page but no event.
    if !is_owner && !is_crawler(headers) {
        emit_share_page_view(
            "challenge",
            view.def.slug,
            user_id,
            referrer_class(headers, &page_factory.base_url),
        );
    }

    let def = view.def;
    let owner_name = view.owner.public_name().to_string();
    let cleared = view.cleared_at.format("%b %-d, %Y").to_string();
    let tier_name = challenge_tier_name(def, view.tier);
    let base_path = challenge_clear_page_path(def.slug, view.tier.key(), user_id);
    let page_url = format!(
        "{}/{}",
        page_factory.base_url.trim_end_matches('/'),
        base_path.trim_start_matches('/')
    );
    let card_path =
        crate::routes::og::challenge_clear_card_path(def.slug, view.tier.key(), user_id);
    let clip_path = challenge_clear_clip_path(def.slug, view.tier.key(), user_id);
    // DEV-2866: first person for the owner, third person naming the
    // owner for anyone else. DEV-1751: "Battlesnake", never
    // "Battlesnake Arena".
    let share_text = if is_owner {
        format!("I cleared {} on Battlesnake!", def.name)
    } else {
        format!("{owner_name} cleared {} on Battlesnake!", def.name)
    };
    let card_download = format!("{}-{}.png", def.slug, view.owner.username);
    // DEV-2870: bind before `downloads` — a Vec<ShareDownload<'_>>
    // outlives the statement, so inline &format!(…) temporaries would
    // be E0716.
    let clip_download_filename = format!("{}-{}-clip.gif", def.slug, view.tier.key());
    let video_square_path = challenge_clear_video_path(def.slug, view.tier.key(), user_id);
    let video_square_filename = format!("{}-{}-square.mp4", def.slug, view.tier.key());
    let video_vertical_path =
        challenge_clear_video_vertical_path(def.slug, view.tier.key(), user_id);
    let video_vertical_filename = format!("{}-{}-vertical.mp4", def.slug, view.tier.key());
    let mut downloads = vec![ShareDownload {
        href: &card_path,
        filename: &card_download,
        label: "Download Card",
    }];
    // Review round 1: the <video> figure replaces the GIF figure (and
    // its in-figure download button) once the square video renders,
    // but the GIF still embeds where MP4s don't — the owner keeps the
    // clip download in the actions row, and the GIF also rides along
    // as the video poster (see VideoFigure).
    if view.videos.square && view.clip_ready {
        downloads.push(ShareDownload {
            href: &clip_path,
            filename: &clip_download_filename,
            label: "Download Clip",
        });
    }
    // Owner-only, rendered variants only; share-card.ts already counts
    // [data-share-download] clicks as share_action channel download.
    if view.videos.square {
        downloads.push(ShareDownload {
            href: &video_square_path,
            filename: &video_square_filename,
            label: "Download Video (Square)",
        });
    }
    if view.videos.vertical {
        downloads.push(ShareDownload {
            href: &video_vertical_path,
            filename: &video_vertical_filename,
            label: "Download Video (Vertical)",
        });
    }
    // Reward display per tier: base shows the head; hard shows the
    // tail, plus the head when the hard clear granted it.
    let reward_imgs: Vec<RewardImg> = match def.reward {
        Some(reward) => match view.tier {
            ChallengeTier::Base => vec![RewardImg {
                url: reward.head.image_url(),
                alt: format!("{} head", reward.head.def().display_name),
            }],
            ChallengeTier::Hard => {
                let mut imgs = Vec::new();
                if view.base_clear {
                    // nothing — the base clear already granted the head
                } else {
                    imgs.push(RewardImg {
                        url: reward.head.image_url(),
                        alt: format!("{} head", reward.head.def().display_name),
                    });
                }
                if let Some(tail) = reward.tail {
                    imgs.push(RewardImg {
                        url: tail.image_url(),
                        alt: format!("{} tail", tail.def().display_name),
                    });
                }
                imgs
            }
        },
        None => Vec::new(),
    };
    let reward_line = match def.reward {
        Some(reward) => match view.tier {
            ChallengeTier::Base => Some(format!(
                "Unlocked the {} head",
                reward.head.def().display_name
            )),
            ChallengeTier::Hard => match (reward.tail, view.base_clear) {
                (Some(tail), false) => Some(format!(
                    "Unlocked the {} head and {} tail",
                    reward.head.def().display_name,
                    tail.def().display_name
                )),
                (Some(tail), true) => {
                    Some(format!("Unlocked the {} tail", tail.def().display_name))
                }
                // Unreachable: validate_registry requires a hard tier to
                // carry a tail. Fallback mirrors the base arm.
                (None, _) => Some(format!(
                    "Unlocked the {} head",
                    reward.head.def().display_name
                )),
            },
        },
        // Reward-less set-ladder members: no reward line at all.
        None => None,
    };
    let description = match &view.snake {
        Some(snake) => {
            format!(
                "{owner_name} cleared {} with {} in Battlesnake.",
                def.name, snake.name
            )
        }
        None => format!("{owner_name} cleared {} in Battlesnake.", def.name),
    };
    let body = ClearShareBody {
        base_path,
        page_url,
        name: def.name,
        description: def.description,
        badge: "Cleared",
        owner_meta: format!("Cleared {cleared} · {tier_name}"),
        reward_imgs,
        reward_line,
        owner: &view.owner,
        snake: view.snake.as_ref(),
        snake_verb: "Cleared by",
        game: view.game.as_ref(),
        game_verb: "Cleared",
        video: view.videos.square.then(|| VideoFigure {
            path: video_square_path.clone(),
            poster: view.clip_ready.then(|| clip_path.clone()),
        }),
        clip: view.clip_ready.then(|| ClipFigure {
            path: clip_path.clone(),
            alt: format!("Replay clip of the game that cleared {}", def.name),
            download_name: clip_download_filename.clone(),
        }),
        share_text,
        downloads,
        cta: Some(ClearCta {
            href: format!("/challenges/{}", def.slug),
            label: "Try this challenge",
            cta: "challenge",
        }),
        members: None,
        is_owner,
        is_guest: viewer.is_none(),
    };
    Ok(page_factory
        .create_page(
            format!("{} · {}", def.name, owner_name),
            Box::new(clear_share_body(&body)),
        )
        .with_description(description)
        .with_social_image(card_path, format!("{} cleared by {}", def.name, owner_name))
        .into_response())
}

#[allow(clippy::too_many_arguments)] // mirrors the web handler's
// extractor set — the plan binds this surface for the tests.
pub(crate) async fn moment_clear_page_response(
    state: &AppState,
    viewer: Option<User>,
    registry: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    headers: &HeaderMap,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Ok(crate::routes::render_not_found(page_factory));
    };
    let Some(view) = load_moment_clear_view(&state.db, registry, now, slug, tier, user_id)
        .await
        .wrap_err("Failed to load moment clear share view")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };
    let is_owner = viewer.as_ref().is_some_and(|v| v.user_id == user_id);
    if !is_owner && !is_crawler(headers) {
        emit_share_page_view(
            "moment",
            view.def.slug,
            user_id,
            referrer_class(headers, &page_factory.base_url),
        );
    }

    let def = view.def;
    let owner_name = view.owner.public_name().to_string();
    let cleared = view.cleared_at.format("%b %-d, %Y").to_string();
    let tier_name = moment_tier_name(def, view.tier);
    let base_path = moment_clear_page_path(def.slug, view.tier.key(), user_id);
    let page_url = format!(
        "{}/{}",
        page_factory.base_url.trim_end_matches('/'),
        base_path.trim_start_matches('/')
    );
    let card_path = crate::routes::og::moment_clear_card_path(def.slug, view.tier.key(), user_id);
    let clip_path = moment_clear_clip_path(def.slug, view.tier.key(), user_id);
    // Moments have no public page: no CTA row for anyone. Visitors
    // still get the PR 1 social links row (third-person text).
    let share_text = if is_owner {
        format!("I earned {} on Battlesnake!", def.name)
    } else {
        format!("{owner_name} earned {} on Battlesnake!", def.name)
    };
    let card_download = format!("{}-{}.png", def.slug, view.owner.username);
    // DEV-2870: bind before `downloads` — a Vec<ShareDownload<'_>>
    // outlives the statement, so inline &format!(…) temporaries would
    // be E0716.
    let clip_download_filename = format!("{}-{}-clip.gif", def.slug, view.tier.key());
    let video_square_path = moment_clear_video_path(def.slug, view.tier.key(), user_id);
    let video_square_filename = format!("{}-{}-square.mp4", def.slug, view.tier.key());
    let video_vertical_path = moment_clear_video_vertical_path(def.slug, view.tier.key(), user_id);
    let video_vertical_filename = format!("{}-{}-vertical.mp4", def.slug, view.tier.key());
    let mut downloads = vec![ShareDownload {
        href: &card_path,
        filename: &card_download,
        label: "Download Card",
    }];
    // Review round 1: the <video> figure replaces the GIF figure (and
    // its in-figure download button) once the square video renders,
    // but the GIF still embeds where MP4s don't — the owner keeps the
    // clip download in the actions row, and the GIF also rides along
    // as the video poster (see VideoFigure).
    if view.videos.square && view.clip_ready {
        downloads.push(ShareDownload {
            href: &clip_path,
            filename: &clip_download_filename,
            label: "Download Clip",
        });
    }
    if view.videos.square {
        downloads.push(ShareDownload {
            href: &video_square_path,
            filename: &video_square_filename,
            label: "Download Video (Square)",
        });
    }
    if view.videos.vertical {
        downloads.push(ShareDownload {
            href: &video_vertical_path,
            filename: &video_vertical_filename,
            label: "Download Video (Vertical)",
        });
    }
    let reward_imgs: Vec<RewardImg> = match def.reward {
        Some(reward) => match view.tier {
            MomentTier::Base => vec![RewardImg {
                url: reward.head.image_url(),
                alt: format!("{} head", reward.head.def().display_name),
            }],
            MomentTier::Hard => {
                let mut imgs = Vec::new();
                if view.base_clear {
                    // nothing — the base clear already granted the head
                } else {
                    imgs.push(RewardImg {
                        url: reward.head.image_url(),
                        alt: format!("{} head", reward.head.def().display_name),
                    });
                }
                if let Some(tail) = reward.tail {
                    imgs.push(RewardImg {
                        url: tail.image_url(),
                        alt: format!("{} tail", tail.def().display_name),
                    });
                }
                imgs
            }
        },
        None => Vec::new(),
    };
    let reward_line = match def.reward {
        Some(reward) => match view.tier {
            MomentTier::Base => Some(format!(
                "Unlocked the {} head",
                reward.head.def().display_name
            )),
            MomentTier::Hard => match (reward.tail, view.base_clear) {
                (Some(tail), false) => Some(format!(
                    "Unlocked the {} head and {} tail",
                    reward.head.def().display_name,
                    tail.def().display_name
                )),
                (Some(tail), true) => {
                    Some(format!("Unlocked the {} tail", tail.def().display_name))
                }
                // Unreachable: validate_registry requires a hard tier to
                // carry a tail. Fallback mirrors the base arm.
                (None, _) => Some(format!(
                    "Unlocked the {} head",
                    reward.head.def().display_name
                )),
            },
        },
        None => None,
    };
    let description = match &view.snake {
        Some(snake) => {
            format!(
                "{owner_name} earned {} with {} in Battlesnake.",
                def.name, snake.name
            )
        }
        None => format!("{owner_name} earned {} in Battlesnake.", def.name),
    };
    let body = ClearShareBody {
        base_path,
        page_url,
        name: def.name,
        description: def.description,
        badge: "Cleared",
        owner_meta: format!("Cleared {cleared} · {tier_name}"),
        reward_imgs,
        reward_line,
        owner: &view.owner,
        snake: view.snake.as_ref(),
        snake_verb: "Earned by",
        game: view.game.as_ref(),
        game_verb: "Earned",
        video: view.videos.square.then(|| VideoFigure {
            path: video_square_path.clone(),
            poster: view.clip_ready.then(|| clip_path.clone()),
        }),
        clip: view.clip_ready.then(|| ClipFigure {
            path: clip_path.clone(),
            alt: format!("Replay clip of the game that earned {}", def.name),
            download_name: clip_download_filename.clone(),
        }),
        share_text,
        downloads,
        cta: None,
        members: None,
        is_owner,
        is_guest: viewer.is_none(),
    };
    Ok(page_factory
        .create_page(
            format!("{} · {}", def.name, owner_name),
            Box::new(clear_share_body(&body)),
        )
        .with_description(description)
        .with_social_image(card_path, format!("{} earned by {}", def.name, owner_name))
        .into_response())
}

#[allow(clippy::too_many_arguments)] // mirrors the web handler's
// extractor set — the plan binds this surface for the tests.
pub(crate) async fn set_completion_page_response(
    state: &AppState,
    viewer: Option<User>,
    sets: &[SetDef],
    challenges: &[ChallengeDef],
    moments: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    user_id: &str,
    headers: &HeaderMap,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Ok(crate::routes::render_not_found(page_factory));
    };
    let Some(view) = load_set_clear_view(&state.db, sets, challenges, moments, now, slug, user_id)
        .await
        .wrap_err("Failed to load set completion share view")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };
    let is_owner = viewer.as_ref().is_some_and(|v| v.user_id == user_id);
    if !is_owner && !is_crawler(headers) {
        emit_share_page_view(
            "set",
            view.def.slug,
            user_id,
            referrer_class(headers, &page_factory.base_url),
        );
    }

    let def = view.def;
    let owner_name = view.owner.public_name().to_string();
    let completed = view.completed_at.format("%b %-d, %Y").to_string();
    let base_path = set_completion_page_path(def.slug, user_id);
    let page_url = format!(
        "{}/{}",
        page_factory.base_url.trim_end_matches('/'),
        base_path.trim_start_matches('/')
    );
    let card_path = crate::routes::og::set_completion_card_path(def.slug, user_id);
    let share_text = if is_owner {
        format!("I completed {} on Battlesnake!", def.name)
    } else {
        format!("{owner_name} completed {} on Battlesnake!", def.name)
    };
    let card_download = format!("{}-{}.png", def.slug, view.owner.username);
    let downloads = vec![ShareDownload {
        href: &card_path,
        filename: &card_download,
        label: "Download Card",
    }];
    // Set reward art: the head, plus the tail when defined.
    let reward_imgs = {
        let mut imgs = vec![RewardImg {
            url: def.reward.head.image_url(),
            alt: format!("{} head", def.reward.head.def().display_name),
        }];
        if let Some(tail) = def.reward.tail {
            imgs.push(RewardImg {
                url: tail.image_url(),
                alt: format!("{} tail", tail.def().display_name),
            });
        }
        imgs
    };
    let reward_line = Some(match def.reward.tail {
        Some(tail) => format!(
            "Unlocked the {} head and {} tail",
            def.reward.head.def().display_name,
            tail.def().display_name
        ),
        None => format!("Unlocked the {} head", def.reward.head.def().display_name),
    });
    let description = format!("{owner_name} completed {} in Battlesnake.", def.name);
    let body = ClearShareBody {
        base_path,
        page_url,
        name: def.name,
        description: def.description,
        badge: "Completed",
        owner_meta: format!("Completed {completed}"),
        reward_imgs,
        reward_line,
        owner: &view.owner,
        // A set clear has no snake and no single game: no snake line,
        // no clip, no video.
        snake: None,
        snake_verb: "Completed by",
        game: None,
        game_verb: "Completed",
        video: None,
        clip: None,
        share_text,
        downloads,
        cta: Some(ClearCta {
            href: "/customizations/achievements".to_string(),
            label: "See all achievements",
            cta: "achievements",
        }),
        // All members are live by definition once the set is released
        // (validate_registry pins set release == max member release).
        members: Some(html! {
            @for name in &view.members {
                (set_member_row(name, true))
            }
        }),
        is_owner,
        is_guest: viewer.is_none(),
    };
    Ok(page_factory
        .create_page(
            format!("{} · {}", def.name, owner_name),
            Box::new(clear_share_body(&body)),
        )
        .with_description(description)
        .with_social_image(
            card_path,
            format!("{} completed by {}", def.name, owner_name),
        )
        .into_response())
}

// ---------------------------------------------------------------------------
// Clip response functions (streams stored bytes only)
// ---------------------------------------------------------------------------

pub(crate) async fn challenge_clear_clip_response(
    state: &AppState,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
) -> ServerResult<Response, StatusCode> {
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Err(not_found_error());
    };
    let Some((def, tier)) = resolve_live_tier(registry, slug, tier, now) else {
        return Err(not_found_error());
    };
    let clear = sqlx::query!(
        "SELECT challenge_clear_id, game_id FROM challenge_clears
         WHERE user_id = $1 AND challenge = $2 AND tier = $3",
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to read challenge clear for clip")?
    .ok_or_else(not_found_error)?;
    let Some(game_id) = clear.game_id else {
        return Err(not_found_error());
    };
    // Serves only when a rendered clip row exists (the first check).
    let Some(path) = crate::clips::rendered_clip_object_path(
        &state.db,
        crate::clips::ClipSubject::ChallengeClear(clear.challenge_clear_id),
    )
    .await
    .wrap_err("Failed to read challenge clear clip row")?
    else {
        return Err(not_found_error());
    };
    // Serve-time privacy re-check (after the rendered check, before the
    // fetch). No existence check needed: the FK sets game_id NULL when
    // the game row is deleted.
    if game_is_hidden(&state.db, game_id).await? {
        return Err(not_found_error());
    }
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        state.object_store.get(&path),
    )
    .await
    .wrap_err("Clip object fetch timed out")?
    .wrap_err_with(|| format!("Failed to fetch clip object at {path}"))?
    .ok_or_else(|| {
        // ServerError with NOT_FOUND logs at debug only — say it loudly.
        tracing::error!(%path, "Rendered clip object missing from bucket");
        ServerError(
            eyre!("Rendered clip object missing at {path}"),
            StatusCode::NOT_FOUND,
        )
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/gif".to_string()),
            (header::CACHE_CONTROL, "private, max-age=300".to_string()),
        ],
        bytes,
    )
        .into_response())
}

pub(crate) async fn moment_clear_clip_response(
    state: &AppState,
    registry: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
) -> ServerResult<Response, StatusCode> {
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Err(not_found_error());
    };
    let Some((def, tier)) = resolve_live_moment_tier(registry, slug, tier, now) else {
        return Err(not_found_error());
    };
    let clear = sqlx::query!(
        "SELECT moment_clear_id, game_id FROM moment_clears
         WHERE user_id = $1 AND moment = $2 AND tier = $3",
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to read moment clear for clip")?
    .ok_or_else(not_found_error)?;
    let Some(game_id) = clear.game_id else {
        return Err(not_found_error());
    };
    let Some(path) = crate::clips::rendered_clip_object_path(
        &state.db,
        crate::clips::ClipSubject::MomentClear(clear.moment_clear_id),
    )
    .await
    .wrap_err("Failed to read moment clear clip row")?
    else {
        return Err(not_found_error());
    };
    if game_is_hidden(&state.db, game_id).await? {
        return Err(not_found_error());
    }
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        state.object_store.get(&path),
    )
    .await
    .wrap_err("Clip object fetch timed out")?
    .wrap_err_with(|| format!("Failed to fetch clip object at {path}"))?
    .ok_or_else(|| {
        tracing::error!(%path, "Rendered clip object missing from bucket");
        ServerError(
            eyre!("Rendered clip object missing at {path}"),
            StatusCode::NOT_FOUND,
        )
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/gif".to_string()),
            (header::CACHE_CONTROL, "private, max-age=300".to_string()),
        ],
        bytes,
    )
        .into_response())
}

fn not_found_error() -> ServerError<StatusCode> {
    ServerError(eyre!("Clear share page not found"), StatusCode::NOT_FOUND)
}

// ---------------------------------------------------------------------------
// Video response functions (stored bytes + single-range support)
// ---------------------------------------------------------------------------

/// A parsed single-range `Range: bytes=…` header against an object length.
#[derive(Debug, PartialEq)]
enum ParsedRange {
    /// `bytes=a-b` / `a-` / `-n`, clamped to `len - 1`.
    Satisfiable { start: usize, end: usize },
    /// A start past the end of the object: 416 territory.
    Unsatisfiable,
}

/// Parse one `Range: bytes=…` header against `len` (RFC 9110 §14.2,
/// single-range subset). `None` = serve the full 200 (no header,
/// malformed, or multi-range — servers MAY ignore a Range they don't
/// want to satisfy, and Safari only ever sends single ranges for
/// media).
fn parse_byte_range(header: &str, len: usize) -> Option<ParsedRange> {
    let rest = header.trim();
    if rest.len() < 6 || !rest[..6].eq_ignore_ascii_case("bytes=") {
        return None;
    }
    let spec = rest[6..].trim();
    if spec.contains(',') {
        return None;
    }
    // A rendered row always carries bytes; defensive, never reachable.
    if len == 0 {
        return Some(ParsedRange::Unsatisfiable);
    }
    match spec.split_once('-') {
        // `a-b`
        Some((a, b)) if !a.is_empty() && !b.is_empty() => {
            let start: usize = a.trim().parse().ok()?;
            let end: usize = b.trim().parse().ok()?;
            if start > end {
                return None;
            }
            if start >= len {
                return Some(ParsedRange::Unsatisfiable);
            }
            Some(ParsedRange::Satisfiable {
                start,
                end: end.min(len - 1),
            })
        }
        // `a-` (to the end)
        Some((a, "")) => {
            let start: usize = a.trim().parse().ok()?;
            if start >= len {
                return Some(ParsedRange::Unsatisfiable);
            }
            Some(ParsedRange::Satisfiable {
                start,
                end: len - 1,
            })
        }
        // `-n` (suffix)
        Some(("", b)) => {
            let n: usize = b.trim().parse().ok()?;
            if n == 0 {
                return Some(ParsedRange::Unsatisfiable);
            }
            if n >= len {
                return Some(ParsedRange::Satisfiable {
                    start: 0,
                    end: len - 1,
                });
            }
            Some(ParsedRange::Satisfiable {
                start: len - n,
                end: len - 1,
            })
        }
        // "", "-", or anything unparsable: malformed, serve 200.
        _ => None,
    }
}

/// One stored clear video, range-aware. Shared by both families:
/// `variant` selects the column and path; `subject` + `column` come
/// from the family's clear row read. Every 404 gate fires before any
/// Range interpretation.
#[allow(clippy::too_many_arguments)] // mirrors the handler's extractor set
async fn clear_video_response(
    state: &AppState,
    subject: VideoSubject,
    game_id: Option<Uuid>,
    variant: VideoVariant,
    range_header: Option<&str>,
) -> ServerResult<Response, StatusCode> {
    let Some(game_id) = game_id else {
        return Err(not_found_error());
    };
    // Serves only when a rendered video row exists for this variant.
    let Some(path) = rendered_video_object_path(&state.db, subject, variant)
        .await
        .wrap_err("Failed to read clear video row")?
    else {
        return Err(not_found_error());
    };
    // Serve-time privacy re-check (after the rendered check, before the
    // fetch). No existence check needed: the FK sets game_id NULL when
    // the game row is deleted.
    if game_is_hidden(&state.db, game_id).await? {
        return Err(not_found_error());
    }
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        state.object_store.get(&path),
    )
    .await
    .wrap_err("Video object fetch timed out")?
    .wrap_err_with(|| format!("Failed to fetch clear video object at {path}"))?
    .ok_or_else(|| {
        // ServerError with NOT_FOUND logs at debug only — say it loudly.
        tracing::error!(%path, "Rendered clear video object missing from bucket");
        ServerError(
            eyre!("Rendered clear video object missing at {path}"),
            StatusCode::NOT_FOUND,
        )
    })?;
    let len = bytes.len();
    match range_header.and_then(|h| parse_byte_range(h, len)) {
        None => Ok((
            [
                (header::CONTENT_TYPE, "video/mp4".to_string()),
                (header::CACHE_CONTROL, "private, max-age=300".to_string()),
                (header::ACCEPT_RANGES, "bytes".to_string()),
            ],
            bytes,
        )
            .into_response()),
        Some(ParsedRange::Satisfiable { start, end }) => Ok((
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, "video/mp4".to_string()),
                (header::CACHE_CONTROL, "private, max-age=300".to_string()),
                (header::ACCEPT_RANGES, "bytes".to_string()),
                (header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}")),
            ],
            bytes[start..=end].to_vec(),
        )
            .into_response()),
        Some(ParsedRange::Unsatisfiable) => Ok((
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            Vec::new(),
        )
            .into_response()),
    }
}

/// GET …/video.mp4 | …/video-9x16.mp4 — the stored branded video for
/// one challenge clear. Same gate order as
/// [`challenge_clear_clip_response`]: unknown slug, unreleased def,
/// tier that doesn't exist, malformed id, missing clear, NULL game,
/// unrendered variant, hidden game — all 404 alike, before any Range
/// interpretation. Single-range requests get 206/416 (Safari requires
/// range support for `<video>`); malformed or multi-range headers are
/// ignored (full 200).
#[allow(clippy::too_many_arguments)] // mirrors the handler's extractor set
pub(crate) async fn challenge_clear_video_response(
    state: &AppState,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    variant: VideoVariant,
    range_header: Option<&str>,
) -> ServerResult<Response, StatusCode> {
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Err(not_found_error());
    };
    let Some((def, tier)) = resolve_live_tier(registry, slug, tier, now) else {
        return Err(not_found_error());
    };
    let clear = sqlx::query!(
        "SELECT challenge_clear_id, game_id FROM challenge_clears
         WHERE user_id = $1 AND challenge = $2 AND tier = $3",
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to read challenge clear for video")?
    .ok_or_else(not_found_error)?;
    clear_video_response(
        state,
        VideoSubject::ChallengeClear(clear.challenge_clear_id),
        clear.game_id,
        variant,
        range_header,
    )
    .await
}

/// The `/moments/` twin of [`challenge_clear_video_response`].
#[allow(clippy::too_many_arguments)] // mirrors the handler's extractor set
pub(crate) async fn moment_clear_video_response(
    state: &AppState,
    registry: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    variant: VideoVariant,
    range_header: Option<&str>,
) -> ServerResult<Response, StatusCode> {
    let Ok(user_id) = Uuid::parse_str(user_id) else {
        return Err(not_found_error());
    };
    let Some((def, tier)) = resolve_live_moment_tier(registry, slug, tier, now) else {
        return Err(not_found_error());
    };
    let clear = sqlx::query!(
        "SELECT moment_clear_id, game_id FROM moment_clears
         WHERE user_id = $1 AND moment = $2 AND tier = $3",
        user_id,
        def.slug,
        tier.key(),
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to read moment clear for video")?
    .ok_or_else(not_found_error)?;
    clear_video_response(
        state,
        VideoSubject::MomentClear(clear.moment_clear_id),
        clear.game_id,
        variant,
        range_header,
    )
    .await
}

// ---------------------------------------------------------------------------
// POST response functions (family wrappers over the cores; the leak
// tests call these with pinned `now`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)] // mirrors the web handler's
// extractor set — the plan binds this surface for the tests.
pub(crate) async fn challenge_clear_share_action_response(
    state: &AppState,
    viewer: Option<&User>,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    channel: &str,
) -> ServerResult<StatusCode, StatusCode> {
    let target =
        valid_challenge_clear_target(&state.db, registry, now, slug, tier, user_id).await?;
    share_action_core(viewer, target, channel, "challenge").await
}

pub(crate) async fn challenge_clear_cta_click_response(
    state: &AppState,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    cta: &str,
) -> ServerResult<StatusCode, StatusCode> {
    let target =
        valid_challenge_clear_target(&state.db, registry, now, slug, tier, user_id).await?;
    cta_click_core(target, cta, CHALLENGE_CTAS, "challenge").await
}

#[allow(clippy::too_many_arguments)] // mirrors the web handler's
// extractor set — the plan binds this surface for the tests.
pub(crate) async fn moment_clear_share_action_response(
    state: &AppState,
    viewer: Option<&User>,
    registry: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    channel: &str,
) -> ServerResult<StatusCode, StatusCode> {
    let target = valid_moment_clear_target(&state.db, registry, now, slug, tier, user_id).await?;
    share_action_core(viewer, target, channel, "moment").await
}

pub(crate) async fn moment_clear_cta_click_response(
    state: &AppState,
    registry: &[MomentDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: &str,
    user_id: &str,
    cta: &str,
) -> ServerResult<StatusCode, StatusCode> {
    let target = valid_moment_clear_target(&state.db, registry, now, slug, tier, user_id).await?;
    cta_click_core(target, cta, MOMENT_CTAS, "moment").await
}

pub(crate) async fn set_share_action_response(
    state: &AppState,
    viewer: Option<&User>,
    sets: &[SetDef],
    now: DateTime<Utc>,
    slug: &str,
    user_id: &str,
    channel: &str,
) -> ServerResult<StatusCode, StatusCode> {
    let target = valid_set_target(&state.db, sets, now, slug, user_id).await?;
    share_action_core(viewer, target, channel, "set").await
}

pub(crate) async fn set_cta_click_response(
    state: &AppState,
    sets: &[SetDef],
    now: DateTime<Utc>,
    slug: &str,
    user_id: &str,
    cta: &str,
) -> ServerResult<StatusCode, StatusCode> {
    let target = valid_set_target(&state.db, sets, now, slug, user_id).await?;
    cta_click_core(target, cta, SET_CTAS, "set").await
}

// ---------------------------------------------------------------------------
// Axum handlers — thin adapters (extractors, production registries,
// Utc::now(), delegate)
// ---------------------------------------------------------------------------

/// GET /challenges/{slug}/cleared/{tier}/{user_id} — public share page
/// for one challenge clear. Unknown slugs, unreleased defs, tiers that
/// don't exist, malformed ids, and missing clears 404 like any other
/// missing page.
#[debug_handler]
pub async fn challenge_clear_page(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    page_factory: PageFactory,
    headers: HeaderMap,
) -> ServerResult<Response, StatusCode> {
    challenge_clear_page_response(
        &state,
        viewer,
        crate::customizations::challenges::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        &headers,
        page_factory,
    )
    .await
}

/// GET /challenges/{slug}/cleared/{tier}/{user_id}/clip.gif — the stored
/// clip (PR 2) for one challenge clear. Streams stored bytes only.
pub async fn challenge_clear_clip(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
) -> ServerResult<Response, StatusCode> {
    challenge_clear_clip_response(
        &state,
        crate::customizations::challenges::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
    )
    .await
}

/// GET /challenges/{slug}/cleared/{tier}/{user_id}/video.mp4 — the
/// square branded video (DEV-2870) for one challenge clear.
pub async fn challenge_clear_video(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ServerResult<Response, StatusCode> {
    challenge_clear_video_response(
        &state,
        crate::customizations::challenges::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        VideoVariant::Square,
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
    )
    .await
}

/// GET /challenges/{slug}/cleared/{tier}/{user_id}/video-9x16.mp4 —
/// the vertical (9:16) branded video (DEV-2870).
pub async fn challenge_clear_video_vertical(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ServerResult<Response, StatusCode> {
    challenge_clear_video_response(
        &state,
        crate::customizations::challenges::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        VideoVariant::Vertical,
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
    )
    .await
}

/// POST /challenges/{slug}/cleared/{tier}/{user_id}/share-action —
/// record a share action from the page's share buttons. Returns 204.
pub async fn challenge_clear_share_action(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    Form(form): Form<ShareActionForm>,
) -> ServerResult<StatusCode, StatusCode> {
    challenge_clear_share_action_response(
        &state,
        viewer.as_ref(),
        crate::customizations::challenges::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        &form.channel,
    )
    .await
}

/// POST /challenges/{slug}/cleared/{tier}/{user_id}/cta-click — record
/// a visitor CTA click. Returns 204.
pub async fn challenge_clear_cta_click(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    Form(form): Form<ShareCtaForm>,
) -> ServerResult<StatusCode, StatusCode> {
    challenge_clear_cta_click_response(
        &state,
        crate::customizations::challenges::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        &form.cta,
    )
    .await
}

/// GET /moments/{slug}/cleared/{tier}/{user_id} — public share page for
/// one moment clear. No CTA row (moments have no public page).
#[debug_handler]
pub async fn moment_clear_page(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    page_factory: PageFactory,
    headers: HeaderMap,
) -> ServerResult<Response, StatusCode> {
    moment_clear_page_response(
        &state,
        viewer,
        crate::customizations::moments::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        &headers,
        page_factory,
    )
    .await
}

/// GET /moments/{slug}/cleared/{tier}/{user_id}/clip.gif — the stored
/// clip (PR 2) for one moment clear. Streams stored bytes only.
pub async fn moment_clear_clip(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
) -> ServerResult<Response, StatusCode> {
    moment_clear_clip_response(
        &state,
        crate::customizations::moments::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
    )
    .await
}

/// GET /moments/{slug}/cleared/{tier}/{user_id}/video.mp4 — the square
/// branded video (DEV-2870) for one moment clear.
pub async fn moment_clear_video(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ServerResult<Response, StatusCode> {
    moment_clear_video_response(
        &state,
        crate::customizations::moments::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        VideoVariant::Square,
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
    )
    .await
}

/// GET /moments/{slug}/cleared/{tier}/{user_id}/video-9x16.mp4 — the
/// vertical (9:16) branded video (DEV-2870).
pub async fn moment_clear_video_vertical(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ServerResult<Response, StatusCode> {
    moment_clear_video_response(
        &state,
        crate::customizations::moments::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        VideoVariant::Vertical,
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
    )
    .await
}

/// POST /moments/{slug}/cleared/{tier}/{user_id}/share-action — record
/// a share action from the page's share buttons. Returns 204.
pub async fn moment_clear_share_action(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    Form(form): Form<ShareActionForm>,
) -> ServerResult<StatusCode, StatusCode> {
    moment_clear_share_action_response(
        &state,
        viewer.as_ref(),
        crate::customizations::moments::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        &form.channel,
    )
    .await
}

/// POST /moments/{slug}/cleared/{tier}/{user_id}/cta-click — record a
/// CTA click. The moment page renders no CTA row, so any posted value
/// is junk → 400. The route exists so the URL rule (one per page)
/// holds and the 404 gates are uniform.
pub async fn moment_clear_cta_click(
    State(state): State<AppState>,
    Path((slug, tier, user_id)): Path<(String, String, String)>,
    Form(form): Form<ShareCtaForm>,
) -> ServerResult<StatusCode, StatusCode> {
    moment_clear_cta_click_response(
        &state,
        crate::customizations::moments::production_registry(),
        Utc::now(),
        &slug,
        &tier,
        &user_id,
        &form.cta,
    )
    .await
}

/// GET /sets/{slug}/completed/{user_id} — public share page for one set
/// completion. A set has no single game, so no clip route.
#[debug_handler]
pub async fn set_completion_page(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path((slug, user_id)): Path<(String, String)>,
    page_factory: PageFactory,
    headers: HeaderMap,
) -> ServerResult<Response, StatusCode> {
    set_completion_page_response(
        &state,
        viewer,
        crate::customizations::sets::production_registry(),
        crate::customizations::challenges::production_registry(),
        crate::customizations::moments::production_registry(),
        Utc::now(),
        &slug,
        &user_id,
        &headers,
        page_factory,
    )
    .await
}

/// POST /sets/{slug}/completed/{user_id}/share-action — record a share
/// action from the page's share buttons. Returns 204.
pub async fn set_share_action(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path((slug, user_id)): Path<(String, String)>,
    Form(form): Form<ShareActionForm>,
) -> ServerResult<StatusCode, StatusCode> {
    set_share_action_response(
        &state,
        viewer.as_ref(),
        crate::customizations::sets::production_registry(),
        Utc::now(),
        &slug,
        &user_id,
        &form.channel,
    )
    .await
}

/// POST /sets/{slug}/completed/{user_id}/cta-click — record a visitor
/// CTA click. Returns 204.
pub async fn set_cta_click(
    State(state): State<AppState>,
    Path((slug, user_id)): Path<(String, String)>,
    Form(form): Form<ShareCtaForm>,
) -> ServerResult<StatusCode, StatusCode> {
    set_cta_click_response(
        &state,
        crate::customizations::sets::production_registry(),
        Utc::now(),
        &slug,
        &user_id,
        &form.cta,
    )
    .await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::HeaderMap;
    use sqlx::PgPool;

    /// A real-browser UA: every GET that should record a view sends it.
    const BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";

    /// 2027-03-01T00:00:00Z — after every Season 1 release (Jan 1 …
    /// Feb 5), pinned via `release::utc` so a typo can't flip a boundary
    /// (see `pinned_instant_boundaries`).
    const ALL_LIVE_NOW: DateTime<Utc> = crate::customizations::release::utc(1_803_859_200);

    /// The fixed clear date `seed_challenge_clear` writes, as the page
    /// renders it.
    const CLEARED_ON: &str = "Jan 2, 2027";

    async fn user(pool: &PgPool, github_id: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("clear-{github_id}"))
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

    async fn participant(
        pool: &PgPool,
        game_id: Uuid,
        snake_id: Uuid,
        placement: i32,
        entry: Option<Uuid>,
    ) {
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement, leaderboard_entry_id) VALUES ($1, $2, $3, $4)",
        )
        .bind(game_id)
        .bind(snake_id)
        .bind(placement)
        .bind(entry)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A clear row at a fixed date, so date assertions are stable.
    async fn seed_challenge_clear(
        pool: &PgPool,
        user_id: Uuid,
        challenge: &str,
        tier: &str,
        snake: Option<Uuid>,
        game: Option<Uuid>,
    ) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO challenge_clears (user_id, challenge, tier, battlesnake_id, game_id, turn_number, earned_at)
             VALUES ($1, $2, $3, $4, $5, 30, TIMESTAMPTZ '2027-01-02 12:00:00+00')
             RETURNING challenge_clear_id",
        )
        .bind(user_id)
        .bind(challenge)
        .bind(tier)
        .bind(snake)
        .bind(game)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_moment_clear(
        pool: &PgPool,
        user_id: Uuid,
        moment: &str,
        tier: &str,
        snake: Option<Uuid>,
        game: Option<Uuid>,
    ) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO moment_clears (user_id, moment, tier, battlesnake_id, game_id, turn_number, earned_at)
             VALUES ($1, $2, $3, $4, $5, 30, TIMESTAMPTZ '2027-01-02 12:00:00+00')
             RETURNING moment_clear_id",
        )
        .bind(user_id)
        .bind(moment)
        .bind(tier)
        .bind(snake)
        .bind(game)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_set_clear(pool: &PgPool, user_id: Uuid, set_slug: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO set_clears (user_id, set_slug, completed_at)
             VALUES ($1, $2, TIMESTAMPTZ '2027-02-06 12:00:00+00')
             RETURNING set_clear_id",
        )
        .bind(user_id)
        .bind(set_slug)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// A rendered clips row + its stored bytes (PR 2's table shape:
    /// source + exactly one clear-id column satisfies the
    /// num_nonnulls/CHECK shape).
    async fn seed_rendered_clip(state: &AppState, source: &str, column: &str, clear_id: Uuid) {
        // sqlx only accepts literal SQL (SqlSafeStr), so select the
        // literal per column — the column values are this module's own
        // call sites, not user input.
        let sql = match column {
            "challenge_clear_id" => {
                "INSERT INTO clips (source, challenge_clear_id, status, byte_size, render_ms, rendered_at)
                 VALUES ($1, $2, 'rendered', 1000, 10, NOW())"
            }
            "moment_clear_id" => {
                "INSERT INTO clips (source, moment_clear_id, status, byte_size, render_ms, rendered_at)
                 VALUES ($1, $2, 'rendered', 1000, 10, NOW())"
            }
            _ => unreachable!("unknown clips column {column}"),
        };
        sqlx::query(sql)
            .bind(source)
            .bind(clear_id)
            .execute(&state.db)
            .await
            .unwrap();
        let path = format!("clips/{source}s/{clear_id}.gif");
        state
            .object_store
            .put(&path, b"GIF89a-clear-share".to_vec())
            .await
            .unwrap();
    }

    /// A clips row in a non-serving status (pending or failed) — no
    /// stored bytes, and `rendered_clip_object_path` returns None.
    async fn seed_unrendered_clip(
        state: &AppState,
        source: &str,
        column: &str,
        clear_id: Uuid,
        status: &str,
    ) {
        let status_sql = match column {
            "challenge_clear_id" => {
                "INSERT INTO clips (source, challenge_clear_id, status) VALUES ($1, $2, $3)"
            }
            "moment_clear_id" => {
                "INSERT INTO clips (source, moment_clear_id, status) VALUES ($1, $2, $3)"
            }
            _ => unreachable!("unknown clips column {column}"),
        };
        sqlx::query(status_sql)
            .bind(source)
            .bind(clear_id)
            .bind(status)
            .execute(&state.db)
            .await
            .unwrap();
    }

    fn test_page_factory() -> PageFactory {
        PageFactory {
            flash: crate::components::flash::Flash {
                message: None,
                flash_type: None,
            },
            user: None,
            path: "/challenges".to_string(),
            base_url: "http://localhost:3000".to_string(),
            unread_count: None,
        }
    }

    fn browser_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            axum::http::HeaderValue::from_static(BROWSER_UA),
        );
        headers
    }

    /// A crawler UA (the "curl" fragment is in CRAWLER_UA_FRAGMENTS).
    fn crawler_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            axum::http::HeaderValue::from_static("curl/8.5.0"),
        );
        headers
    }

    async fn body_string(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        String::from_utf8(bytes).unwrap()
    }

    async fn viewer(pool: &PgPool, user_id: Uuid) -> Option<User> {
        get_user_by_id(pool, user_id).await.unwrap()
    }

    /// Share events recorded for this owner (the capture buffer is
    /// process-global; ids are unique per test).
    fn events(event_type: &str, owner_id: Uuid) -> Vec<std::collections::BTreeMap<String, String>> {
        crate::test_capture::Capture::shared().events_with_field(
            event_type,
            "owner_id",
            &owner_id.to_string(),
        )
    }

    #[test]
    fn pinned_instant_boundaries() {
        use crate::customizations::season1;
        assert!(season1::RELEASE_JAN_01 < ALL_LIVE_NOW);
        assert!(season1::RELEASE_FEB_05 < ALL_LIVE_NOW);
        // Every release in both registries and both sets is live at
        // ALL_LIVE_NOW, so a mistyped epoch can't silently flip a
        // boundary.
        for def in crate::customizations::challenges::production_registry() {
            assert!(def.release.live(ALL_LIVE_NOW), "{}", def.slug);
        }
        for def in crate::customizations::moments::production_registry() {
            assert!(def.release.live(ALL_LIVE_NOW), "{}", def.slug);
        }
        for def in crate::customizations::sets::production_registry() {
            assert!(def.release.live(ALL_LIVE_NOW), "{}", def.slug);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn challenge_clear_page_renders_for_owner_visitor_and_guest(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = user(&pool, 2132001).await;
        let visitor = user(&pool, 2132002).await;
        let rival = user(&pool, 2132003).await;
        let owner_snake = snake(&pool, owner, "clearing snake").await;
        let rival_snake = snake(&pool, rival, "Rival Snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1, None).await;
        participant(&pool, game_id, rival_snake, 2, None).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
        )
        .await;
        seed_rendered_clip(&state, "challenge", "challenge_clear_id", clear).await;
        let factory = test_page_factory;
        let page_url = format!(
            "http%3A%2F%2Flocalhost%3A3000%2Fchallenges%2Fsurvive_box%2Fcleared%2Fbase%2F{owner}"
        );

        // Owner (signed-in, browser UA): share actions, no CTA row, no
        // view of their own page.
        let owner_view = viewer(&pool, owner).await;
        let response = challenge_clear_page_response(
            &state,
            owner_view.clone(),
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("share-actions"));
        assert!(body.contains("id=\"share-url\""));
        assert!(body.contains(&format!(
            "http://localhost:3000/challenges/survive_box/cleared/base/{owner}"
        )));
        assert!(body.contains("/og/challenges/survive_box/base/"));
        assert!(body.contains("id=\"share-download\""));
        assert!(body.contains("Download Card"));
        // The owner's social intents carry the first-person post text;
        // the visitor social-links row is absent.
        let first = "I%20cleared%20Survive%20the%20Box%20on%20Battlesnake%21";
        assert!(body.contains(&format!(
            "https://bsky.app/intent/compose?text={first}%20{page_url}"
        )));
        assert!(body.contains(&format!(
            "https://x.com/intent/post?text={first}&amp;url={page_url}"
        )));
        assert!(
            !body.contains("share-links"),
            "owner sees share-actions, not the visitor social-links row"
        );
        // Clip figure with the owner-only download link.
        assert!(body.contains("ach-share-clip"));
        assert!(body.contains(&format!(
            "/challenges/survive_box/cleared/base/{owner}/clip.gif"
        )));
        assert!(body.contains("Download Clip"));
        // The clear's own content.
        assert!(body.contains("Cleared by clearing snake"));
        assert!(body.contains(&format!("Cleared {CLEARED_ON} · Survive 500")));
        assert!(body.contains("Unlocked the Survive the Box head"));
        assert!(body.contains("/media/customizations/heads/survive-box.svg"));
        // The public game context with the opponent.
        assert!(body.contains("Cleared in a game against Rival Snake"));
        assert!(body.contains(&format!("href=\"/games/{game_id}\"")));
        // Owner sees no CTA row.
        assert!(!body.contains("share-cta"));
        assert!(!body.contains("Get started"));
        assert_eq!(
            events("share_page_view", owner).len(),
            0,
            "owner self-view is not a view"
        );

        // Visitor (signed-in other): social links + CTA, no share actions.
        let visitor_view = viewer(&pool, visitor).await;
        let response = challenge_clear_page_response(
            &state,
            visitor_view.clone(),
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("share-links"));
        let third = "clear-2132001%20cleared%20Survive%20the%20Box%20on%20Battlesnake%21";
        assert!(body.contains(&format!(
            "https://bsky.app/intent/compose?text={third}%20{page_url}"
        )));
        // Maud escapes & in attribute values: the body carries &amp;url=.
        assert!(body.contains(&format!(
            "https://x.com/intent/post?text={third}&amp;url={page_url}"
        )));
        // Signed-in visitors get the challenge CTA but not Get started.
        assert!(body.contains("share-cta"));
        assert!(body.contains("Try this challenge"));
        assert!(body.contains("href=\"/challenges/survive_box\""));
        assert!(body.contains("data-share-cta=\"challenge\""));
        assert!(!body.contains("Get started"));
        // No share-actions for a visitor.
        assert!(!body.contains("share-actions"));
        // No clip download link for a visitor (owner-only), but the
        // figure still renders.
        assert!(body.contains("ach-share-clip"));
        assert!(!body.contains("Download Clip"));
        assert_eq!(events("share_page_view", owner).len(), 1);
        let view = &events("share_page_view", owner)[0];
        assert_eq!(view.get("slug").map(String::as_str), Some("survive_box"));
        assert_eq!(view.get("source").map(String::as_str), Some("challenge"));
        assert_eq!(view.get("referrer").map(String::as_str), Some("direct"));

        // Guest (no session): Get started CTA to /login.
        let response = challenge_clear_page_response(
            &state,
            None,
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("share-cta"));
        assert!(body.contains("Try this challenge"));
        assert!(body.contains("Get started on Battlesnake"));
        assert!(body.contains("href=\"/login\""));
        assert!(body.contains("data-share-cta=\"get_started\""));
        assert_eq!(events("share_page_view", owner).len(), 2);

        // A crawler-UA fetch gets the page but no view event.
        let response = challenge_clear_page_response(
            &state,
            None,
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            &crawler_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(events("share_page_view", owner).len(), 2);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn moment_clear_page_renders_without_cta(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = user(&pool, 2132011).await;
        let visitor = user(&pool, 2132012).await;
        let owner_snake = snake(&pool, owner, "moment snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1, None).await;
        let clear = seed_moment_clear(
            &pool,
            owner,
            "giant_slayer",
            "base",
            Some(owner_snake),
            Some(game_id),
        )
        .await;
        // A rendered moment clip (PR 2): the figure is on the page for
        // every viewer; the download link is owner-only.
        seed_rendered_clip(&state, "moment", "moment_clear_id", clear).await;
        let factory = test_page_factory;
        let page_url = format!(
            "http%3A%2F%2Flocalhost%3A3000%2Fmoments%2Fgiant_slayer%2Fcleared%2Fbase%2F{owner}"
        );

        for viewer_user in [Some(owner), Some(visitor), None] {
            let response = moment_clear_page_response(
                &state,
                match viewer_user {
                    Some(id) => viewer(&pool, id).await,
                    None => None,
                },
                crate::customizations::moments::production_registry(),
                ALL_LIVE_NOW,
                "giant_slayer",
                "base",
                &owner.to_string(),
                &browser_headers(),
                factory(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_string(response).await;
            // Moment pages render no CTA row anywhere — the no-CTA rule.
            assert!(!body.contains("share-cta"), "no CTA row on moment pages");
            assert!(!body.contains("Get started"));
            assert!(!body.contains("Try this challenge"));
            // The rendered clip figure: on the page for every viewer,
            // the download link owner-only.
            assert!(body.contains("ach-share-clip"));
            assert!(body.contains(&format!(
                "/moments/giant_slayer/cleared/base/{owner}/clip.gif"
            )));
            // Owners get the share actions with first-person post text;
            // visitors get the social links row with third-person text.
            if viewer_user == Some(owner) {
                assert!(body.contains("share-actions"));
                let first = "I%20earned%20Giant%20Slayer%20on%20Battlesnake%21";
                assert!(body.contains(&format!(
                    "https://bsky.app/intent/compose?text={first}%20{page_url}"
                )));
                assert!(body.contains(&format!(
                    "https://x.com/intent/post?text={first}&amp;url={page_url}"
                )));
                assert!(
                    !body.contains("share-links"),
                    "owner sees share-actions, not the visitor social-links row"
                );
                assert!(body.contains("Download Clip"));
            } else {
                assert!(body.contains("share-links"));
                let third = "clear-2132011%20earned%20Giant%20Slayer%20on%20Battlesnake%21";
                assert!(body.contains(&format!(
                    "https://bsky.app/intent/compose?text={third}%20{page_url}"
                )));
                assert!(
                    !body.contains("Download Clip"),
                    "the clip download link is owner-only"
                );
            }
            // The clear's own content: the moment name, tier, reward.
            assert!(body.contains("Giant Slayer"));
            assert!(body.contains(&format!("Cleared {CLEARED_ON} · Slay a snake 15+ longer")));
            assert!(body.contains("Earned by moment snake"));
            assert!(body.contains("Unlocked the Giant Slayer head"));
        }
        let views = events("share_page_view", owner);
        // Visitor + guest views, but not the owner's own.
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].get("source").map(String::as_str), Some("moment"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn set_completion_page_renders_for_owner_visitor_and_guest(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = user(&pool, 2132021).await;
        let visitor = user(&pool, 2132022).await;
        seed_set_clear(&pool, owner, "season_1").await;
        let factory = test_page_factory;
        // Bind the borrowed args outside the closure: the future it
        // returns borrows them, and temporaries created inside the
        // closure body are dropped before the caller's .await (E0515).
        let owner_id = owner.to_string();
        let headers = browser_headers();
        let set_page = |viewer_user| {
            set_completion_page_response(
                &state,
                viewer_user,
                crate::customizations::sets::production_registry(),
                crate::customizations::challenges::production_registry(),
                crate::customizations::moments::production_registry(),
                ALL_LIVE_NOW,
                "season_1",
                &owner_id,
                &headers,
                factory(),
            )
        };

        let owner_view = viewer(&pool, owner).await;
        let response = set_page(owner_view.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("Completed"));
        assert!(body.contains("Season One"));
        assert!(body.contains("Completed Feb 6, 2027"));
        // The reward line and art.
        assert!(body.contains("Unlocked the Season One head"));
        assert!(body.contains("/media/customizations/heads/season-one.svg"));
        // The member list: all six members, each Unlocked.
        for name in [
            "Survive the Box",
            "Maximum Snake",
            "Occupy 4 Corners",
            "Giant Slayer",
            "Clean Sweep",
            "Double Kill",
        ] {
            assert!(body.contains(&format!("cz-set-member-name\">{name}<")));
        }
        assert_eq!(body.matches("Unlocked</span>").count(), 6);
        // No snake line, no clip figure (a set has no single game).
        assert!(!body.contains("ach-share-snake"));
        assert!(!body.contains("ach-share-clip"));
        assert!(body.contains("share-actions"));
        // The owner's social intents carry the first-person post text;
        // the visitor social-links row is absent.
        let page_url =
            format!("http%3A%2F%2Flocalhost%3A3000%2Fsets%2Fseason_1%2Fcompleted%2F{owner}");
        let first = "I%20completed%20Season%20One%20on%20Battlesnake%21";
        assert!(body.contains(&format!(
            "https://bsky.app/intent/compose?text={first}%20{page_url}"
        )));
        assert!(body.contains(&format!(
            "https://x.com/intent/post?text={first}&amp;url={page_url}"
        )));
        assert!(
            !body.contains("share-links"),
            "owner sees share-actions, not the visitor social-links row"
        );
        assert_eq!(events("share_page_view", owner).len(), 0);

        // Visitor: the achievements CTA, no Get started.
        let visitor_view = viewer(&pool, visitor).await;
        let response = set_page(visitor_view.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("share-cta"));
        assert!(body.contains("See all achievements"));
        assert!(body.contains("href=\"/customizations/achievements\""));
        assert!(body.contains("data-share-cta=\"achievements\""));
        assert!(!body.contains("Get started"));
        assert!(!body.contains("share-actions"));
        // The visitor social links carry the third-person post text and
        // the absolute completion URL on both networks.
        assert!(body.contains("share-links"));
        let third = "clear-2132021%20completed%20Season%20One%20on%20Battlesnake%21";
        assert!(body.contains(&format!(
            "https://bsky.app/intent/compose?text={third}%20{page_url}"
        )));
        assert!(body.contains(&format!(
            "https://x.com/intent/post?text={third}&amp;url={page_url}"
        )));
        assert_eq!(events("share_page_view", owner).len(), 1);
        assert_eq!(
            events("share_page_view", owner)[0]
                .get("source")
                .map(String::as_str),
            Some("set")
        );

        // Guest: Get started CTA.
        let response = set_page(None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("Get started on Battlesnake"));
        assert!(body.contains("href=\"/login\""));
        assert_eq!(events("share_page_view", owner).len(), 2);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rewardless_and_hard_reward_lines(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let factory = test_page_factory;

        // A reward-less set-ladder member: no reward line, no reward art.
        let rewardless = user(&pool, 2132031).await;
        seed_challenge_clear(&pool, rewardless, "avoid_walls", "base", None, None).await;
        let response = challenge_clear_page_response(
            &state,
            None,
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "avoid_walls",
            "base",
            &rewardless.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("Avoid Walls"));
        assert!(
            !body.contains("Unlocked the"),
            "reward-less def: no reward line"
        );
        assert!(
            !body.contains("/media/customizations/") && !body.contains("media.battlesnake.com"),
            "reward-less def: no reward art images"
        );

        // A hard clear without a base clear: head and tail both newly
        // unlocked.
        let hard_only = user(&pool, 2132032).await;
        let hard_snake = snake(&pool, hard_only, "hard snake").await;
        seed_challenge_clear(
            &pool,
            hard_only,
            "survive_box",
            "hard",
            Some(hard_snake),
            None,
        )
        .await;
        let response = challenge_clear_page_response(
            &state,
            None,
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "hard",
            &hard_only.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(!body.contains("media.battlesnake.com"));
        assert!(body.contains("Unlocked the Survive the Box head and Survive the Box tail"));
        assert!(body.contains("/media/customizations/heads/survive-box.svg"));
        assert!(body.contains("/media/customizations/tails/survive-box.svg"));
        assert!(body.contains("· Survive 2,000"));

        // A hard clear WITH a base clear: the tail only — the base clear
        // already granted the head.
        let both = user(&pool, 2132033).await;
        let both_snake = snake(&pool, both, "both snake").await;
        seed_challenge_clear(&pool, both, "survive_box", "base", Some(both_snake), None).await;
        seed_challenge_clear(&pool, both, "survive_box", "hard", Some(both_snake), None).await;
        let response = challenge_clear_page_response(
            &state,
            None,
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "hard",
            &both.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("Unlocked the Survive the Box tail"));
        assert!(!body.contains("Unlocked the Survive the Box head and"));
        // Art = the tail only.
        assert!(!body.contains("/media/customizations/heads/survive-box.svg"));
        assert!(body.contains("/media/customizations/tails/survive-box.svg"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn challenge_clear_clip_serves_rendered_and_404s_otherwise(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let registry = crate::customizations::challenges::production_registry();

        // Rendered + public game: served with the stored bytes.
        let owner = user(&pool, 2132041).await;
        let owner_snake = snake(&pool, owner, "clip snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1, None).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
        )
        .await;
        seed_rendered_clip(&state, "challenge", "challenge_clear_id", clear).await;
        let response = challenge_clear_clip_response(
            &state,
            registry,
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/gif");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, max-age=300"
        );
        let body = body_string(response).await;
        assert_eq!(body, "GIF89a-clear-share");

        // Pending: 404.
        let pending_owner = user(&pool, 2132042).await;
        let pending_clear = seed_challenge_clear(
            &pool,
            pending_owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
        )
        .await;
        seed_unrendered_clip(
            &state,
            "challenge",
            "challenge_clear_id",
            pending_clear,
            "pending",
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_clip_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &pending_owner.to_string(),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Failed: 404.
        let failed_owner = user(&pool, 2132043).await;
        let failed_clear = seed_challenge_clear(
            &pool,
            failed_owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
        )
        .await;
        seed_unrendered_clip(
            &state,
            "challenge",
            "challenge_clear_id",
            failed_clear,
            "failed",
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_clip_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &failed_owner.to_string(),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // No clips row: 404.
        let no_clip_owner = user(&pool, 2132044).await;
        seed_challenge_clear(
            &pool,
            no_clip_owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_clip_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &no_clip_owner.to_string(),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // NULL game: 404 before the clip row is even read.
        let null_game_owner = user(&pool, 2132045).await;
        let null_clear =
            seed_challenge_clear(&pool, null_game_owner, "survive_box", "base", None, None).await;
        seed_rendered_clip(&state, "challenge", "challenge_clear_id", null_clear).await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_clip_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &null_game_owner.to_string(),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A private-leaderboard game: 404 at the serve-time re-check,
        // the row still rendered.
        let private_owner = user(&pool, 2132046).await;
        let private_rival = user(&pool, 2132047).await;
        let private_snake = snake(&pool, private_owner, "private clip snake").await;
        let private_rival_snake = snake(&pool, private_rival, "Private Clip Rival").await;
        let private_game = game(&pool, "finished").await;
        let private_lb = crate::models::private_leaderboard::create(
            &state.db,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Hidden Clips".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        let entry = crate::models::leaderboard::get_or_create_entry(
            &state.db,
            private_lb,
            private_rival_snake,
        )
        .await
        .unwrap()
        .expect("live snake joins")
        .leaderboard_entry_id;
        participant(&state.db, private_game, private_snake, 1, None).await;
        participant(&state.db, private_game, private_rival_snake, 2, Some(entry)).await;
        crate::models::leaderboard::create_leaderboard_game(&state.db, private_lb, private_game)
            .await
            .unwrap();
        let private_clear = seed_challenge_clear(
            &pool,
            private_owner,
            "survive_box",
            "base",
            Some(private_snake),
            Some(private_game),
        )
        .await;
        seed_rendered_clip(&state, "challenge", "challenge_clear_id", private_clear).await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_clip_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &private_owner.to_string(),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
        let still_rendered: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM clips WHERE challenge_clear_id = $1 AND status = 'rendered')",
        )
        .bind(private_clear)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert!(still_rendered, "the clips row is still rendered");

        // One moment twin case: rendered + public → 200.
        let moment_owner = user(&pool, 2132048).await;
        let moment_snake = snake(&pool, moment_owner, "moment clip snake").await;
        let moment_clear = seed_moment_clear(
            &pool,
            moment_owner,
            "giant_slayer",
            "base",
            Some(moment_snake),
            Some(game_id),
        )
        .await;
        participant(&state.db, game_id, moment_snake, 3, None).await;
        seed_rendered_clip(&state, "moment", "moment_clear_id", moment_clear).await;
        let response = moment_clear_clip_response(
            &state,
            crate::customizations::moments::production_registry(),
            ALL_LIVE_NOW,
            "giant_slayer",
            "base",
            &moment_owner.to_string(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/gif");
        let body = body_string(response).await;
        assert_eq!(body, "GIF89a-clear-share");

        // Moment twin refusal cases: a pending and a failed clips row
        // 404, the same arms the challenge clip pins above.
        let moment_pending_owner = user(&pool, 2132071).await;
        let moment_pending_clear = seed_moment_clear(
            &pool,
            moment_pending_owner,
            "giant_slayer",
            "base",
            None,
            Some(game_id),
        )
        .await;
        seed_unrendered_clip(
            &state,
            "moment",
            "moment_clear_id",
            moment_pending_clear,
            "pending",
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            moment_clear_clip_response(
                &state,
                crate::customizations::moments::production_registry(),
                ALL_LIVE_NOW,
                "giant_slayer",
                "base",
                &moment_pending_owner.to_string(),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        let moment_failed_owner = user(&pool, 2132072).await;
        let moment_failed_clear = seed_moment_clear(
            &pool,
            moment_failed_owner,
            "giant_slayer",
            "base",
            None,
            Some(game_id),
        )
        .await;
        seed_unrendered_clip(
            &state,
            "moment",
            "moment_clear_id",
            moment_failed_clear,
            "failed",
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            moment_clear_clip_response(
                &state,
                crate::customizations::moments::production_registry(),
                ALL_LIVE_NOW,
                "giant_slayer",
                "base",
                &moment_failed_owner.to_string(),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn share_action_channels_junk_and_targets(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = user(&pool, 2132051).await;
        let other = user(&pool, 2132052).await;
        seed_challenge_clear(&pool, owner, "survive_box", "base", None, None).await;
        let owner_view = viewer(&pool, owner).await;
        let other_view = viewer(&pool, other).await;

        // Every PR 1 channel records a share_action; junk is a 400 with
        // no event.
        for channel in ["native", "copy", "download", "bluesky", "x"] {
            let status = challenge_clear_share_action_response(
                &state,
                owner_view.as_ref(),
                crate::customizations::challenges::production_registry(),
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &owner.to_string(),
                channel,
            )
            .await
            .unwrap();
            assert_eq!(status, StatusCode::NO_CONTENT, "{channel}");
            let actions = events("share_action", owner);
            assert!(
                actions
                    .iter()
                    .any(|fields| fields.get("channel").map(String::as_str) == Some(channel)),
                "{channel} recorded"
            );
        }
        let action_count = events("share_action", owner).len();
        let status = challenge_clear_share_action_response(
            &state,
            owner_view.as_ref(),
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            "bogus",
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            events("share_action", owner).len(),
            action_count,
            "junk channel emits nothing"
        );

        // sharer=owner for the owner, visitor for anyone else.
        let status = challenge_clear_share_action_response(
            &state,
            other_view.as_ref(),
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            "copy",
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        let actions = events("share_action", owner);
        assert!(
            actions
                .iter()
                .filter(|fields| fields.get("channel").map(String::as_str) == Some("copy"))
                .any(|fields| fields.get("sharer").map(String::as_str) == Some("visitor"))
        );
        assert!(
            actions
                .iter()
                .filter(|fields| fields.get("channel").map(String::as_str) == Some("copy"))
                .any(|fields| fields.get("sharer").map(String::as_str) == Some("owner"))
        );
        assert_eq!(
            actions[0].get("source").map(String::as_str),
            Some("challenge")
        );

        // Every gate failure is a 404: unknown slug, a tier the def
        // doesn't have, a malformed id, no clear row.
        for (slug, tier, user_id) in [
            ("not-a-slug", "base", owner.to_string()),
            ("survive_box", "spicy", owner.to_string()),
            ("survive_box", "base", Uuid::new_v4().to_string()),
            ("survive_box", "base", "not-a-uuid".to_string()),
            ("avoid_walls", "hard", owner.to_string()),
        ] {
            let status = crate::routes::test_support::resolved_post_status(
                challenge_clear_share_action_response(
                    &state,
                    owner_view.as_ref(),
                    crate::customizations::challenges::production_registry(),
                    ALL_LIVE_NOW,
                    slug,
                    tier,
                    &user_id,
                    "copy",
                )
                .await,
            );
            assert_eq!(status, StatusCode::NOT_FOUND, "{slug}/{tier}/{user_id}");
        }

        // CTA clicks: the allow-list is the page's own values.
        for cta in ["challenge", "get_started"] {
            let status = challenge_clear_cta_click_response(
                &state,
                crate::customizations::challenges::production_registry(),
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &owner.to_string(),
                cta,
            )
            .await
            .unwrap();
            assert_eq!(status, StatusCode::NO_CONTENT, "{cta}");
            assert!(
                events("share_cta_click", owner)
                    .iter()
                    .any(|fields| fields.get("cta").map(String::as_str) == Some(cta)),
                "{cta} recorded"
            );
        }
        let status = challenge_clear_cta_click_response(
            &state,
            crate::customizations::challenges::production_registry(),
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            "achievements",
        )
        .await
        .unwrap();
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a set-only cta value is junk here"
        );

        // Set targets: achievements and get_started are valid.
        seed_set_clear(&state.db, owner, "starter_ladder").await;
        for cta in ["achievements", "get_started"] {
            let status = set_cta_click_response(
                &state,
                crate::customizations::sets::production_registry(),
                ALL_LIVE_NOW,
                "starter_ladder",
                &owner.to_string(),
                cta,
            )
            .await
            .unwrap();
            assert_eq!(status, StatusCode::NO_CONTENT, "{cta}");
            assert!(
                events("share_cta_click", owner).iter().any(|fields| fields
                    .get("cta")
                    .map(String::as_str)
                    == Some(cta)
                    && fields.get("source").map(String::as_str) == Some("set")),
                "{cta} recorded with source=set"
            );
        }
        let status = set_share_action_response(
            &state,
            owner_view.as_ref(),
            crate::customizations::sets::production_registry(),
            ALL_LIVE_NOW,
            "starter_ladder",
            &owner.to_string(),
            "copy",
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            events("share_action", owner)
                .iter()
                .any(|fields| fields.get("source").map(String::as_str) == Some("set")),
            "set share action recorded"
        );

        // Moment targets: the allow-list is empty, so ANY posted cta is
        // junk → 400 — while an unknown slug is still a 404.
        seed_moment_clear(&state.db, owner, "giant_slayer", "base", None, None).await;
        let status = moment_clear_cta_click_response(
            &state,
            crate::customizations::moments::production_registry(),
            ALL_LIVE_NOW,
            "giant_slayer",
            "base",
            &owner.to_string(),
            "challenge",
        )
        .await
        .unwrap();
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "any cta value 400s on a moment target"
        );
        let status = crate::routes::test_support::resolved_post_status(
            moment_clear_cta_click_response(
                &state,
                crate::customizations::moments::production_registry(),
                ALL_LIVE_NOW,
                "not-a-slug",
                "base",
                &owner.to_string(),
                "challenge",
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
        let moment_clicks_before = events("share_cta_click", owner)
            .iter()
            .filter(|fields| fields.get("source").map(String::as_str) == Some("moment"))
            .count();
        assert_eq!(moment_clicks_before, 0, "no moment cta clicks recorded");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn moment_clear_page_game_context_only_when_public(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let factory = test_page_factory;

        // A moment clear on a hidden (private-leaderboard) game: the
        // page renders, but no game line, no clip figure, no replay
        // link — clip_ready folds hidden in.
        let hidden_owner = user(&pool, 2132061).await;
        let hidden_rival = user(&pool, 2132062).await;
        let hidden_snake = snake(&pool, hidden_owner, "hidden moment snake").await;
        let hidden_rival_snake = snake(&pool, hidden_rival, "Hidden Moment Rival").await;
        let hidden_game = game(&pool, "finished").await;
        let private_lb = crate::models::private_leaderboard::create(
            &state.db,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Hidden Moments".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        let entry = crate::models::leaderboard::get_or_create_entry(
            &state.db,
            private_lb,
            hidden_rival_snake,
        )
        .await
        .unwrap()
        .expect("live snake joins")
        .leaderboard_entry_id;
        participant(&state.db, hidden_game, hidden_snake, 1, None).await;
        participant(&state.db, hidden_game, hidden_rival_snake, 2, Some(entry)).await;
        crate::models::leaderboard::create_leaderboard_game(&state.db, private_lb, hidden_game)
            .await
            .unwrap();
        let hidden_clear = seed_moment_clear(
            &pool,
            hidden_owner,
            "giant_slayer",
            "base",
            Some(hidden_snake),
            Some(hidden_game),
        )
        .await;
        seed_rendered_clip(&state, "moment", "moment_clear_id", hidden_clear).await;
        let response = moment_clear_page_response(
            &state,
            None,
            crate::customizations::moments::production_registry(),
            ALL_LIVE_NOW,
            "giant_slayer",
            "base",
            &hidden_owner.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        // The reward line shares the ach-share-game class (the plan's
        // body markup), so assert on the game-line text instead.
        assert!(
            !body.contains("Earned in a game"),
            "no game line for a hidden game"
        );
        assert!(
            !body.contains("ach-share-clip"),
            "no clip figure for a hidden game"
        );
        assert!(
            !body.contains("/games/"),
            "no replay link for a hidden game"
        );
        assert!(!body.contains(&hidden_game.to_string()), "game id leaked");
        assert!(
            !body.contains("Hidden Moment Rival"),
            "opponent name leaked"
        );
        // The clip endpoint refuses the same hidden game (the
        // serve-time privacy re-check), the rendered row
        // notwithstanding.
        let clip_status = crate::routes::test_support::resolved_response_status(
            moment_clear_clip_response(
                &state,
                crate::customizations::moments::production_registry(),
                ALL_LIVE_NOW,
                "giant_slayer",
                "base",
                &hidden_owner.to_string(),
            )
            .await,
        );
        assert_eq!(clip_status, StatusCode::NOT_FOUND);

        // The same clear on a public game: the game line with the
        // opponent and the replay link.
        let public_owner = user(&pool, 2132063).await;
        let public_rival = user(&pool, 2132064).await;
        let public_snake = snake(&pool, public_owner, "public moment snake").await;
        let public_rival_snake = snake(&pool, public_rival, "Public Moment Rival").await;
        let public_game = game(&pool, "finished").await;
        participant(&state.db, public_game, public_snake, 1, None).await;
        participant(&state.db, public_game, public_rival_snake, 2, None).await;
        seed_moment_clear(
            &pool,
            public_owner,
            "giant_slayer",
            "base",
            Some(public_snake),
            Some(public_game),
        )
        .await;
        let response = moment_clear_page_response(
            &state,
            None,
            crate::customizations::moments::production_registry(),
            ALL_LIVE_NOW,
            "giant_slayer",
            "base",
            &public_owner.to_string(),
            &browser_headers(),
            factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("Earned in a game against Public Moment Rival"));
        assert!(body.contains(&format!("href=\"/games/{public_game}\"")));
    }

    // ---- DEV-2870: branded video serving + page integration ----

    /// A rendered clear_videos row + its stored bytes.
    async fn seed_rendered_video(
        state: &AppState,
        source: &str,
        column: &str,
        clear_id: Uuid,
        variant: &str,
        bytes: &[u8],
    ) {
        let sql = match column {
            "challenge_clear_id" => {
                "INSERT INTO clear_videos (source, challenge_clear_id, variant, status, byte_size, render_ms, rendered_at)
                 VALUES ($1, $2, $3, 'rendered', $4, 10, NOW())"
            }
            "moment_clear_id" => {
                "INSERT INTO clear_videos (source, moment_clear_id, variant, status, byte_size, render_ms, rendered_at)
                 VALUES ($1, $2, $3, 'rendered', $4, 10, NOW())"
            }
            _ => unreachable!("unknown clear_videos column {column}"),
        };
        sqlx::query(sql)
            .bind(source)
            .bind(clear_id)
            .bind(variant)
            .bind(i32::try_from(bytes.len()).unwrap_or(i32::MAX))
            .execute(&state.db)
            .await
            .unwrap();
        let path = format!("videos/{source}s/{clear_id}-{variant}.mp4");
        state.object_store.put(&path, bytes.to_vec()).await.unwrap();
    }

    /// A clear_videos row in a non-serving status (pending or failed) —
    /// no stored bytes.
    async fn seed_unrendered_video(
        state: &AppState,
        source: &str,
        column: &str,
        clear_id: Uuid,
        variant: &str,
        status: &str,
    ) {
        let status_sql = match column {
            "challenge_clear_id" => {
                "INSERT INTO clear_videos (source, challenge_clear_id, variant, status) VALUES ($1, $2, $3, $4)"
            }
            "moment_clear_id" => {
                "INSERT INTO clear_videos (source, moment_clear_id, variant, status) VALUES ($1, $2, $3, $4)"
            }
            _ => unreachable!("unknown clear_videos column {column}"),
        };
        sqlx::query(status_sql)
            .bind(source)
            .bind(clear_id)
            .bind(variant)
            .bind(status)
            .execute(&state.db)
            .await
            .unwrap();
    }

    #[test]
    fn parse_byte_range_matrix() {
        use super::ParsedRange::*;

        // Satisfiable forms.
        assert!(matches!(
            parse_byte_range("bytes=0-1", 100),
            Some(Satisfiable { start: 0, end: 1 })
        ));
        // End clamped to len - 1.
        assert!(matches!(
            parse_byte_range("bytes=99-999", 100),
            Some(Satisfiable { start: 99, end: 99 })
        ));
        // Open-ended.
        assert!(matches!(
            parse_byte_range("bytes=2-", 100),
            Some(Satisfiable { start: 2, end: 99 })
        ));
        assert!(matches!(
            parse_byte_range("bytes=99-", 100),
            Some(Satisfiable { start: 99, end: 99 })
        ));
        // Suffix.
        assert!(matches!(
            parse_byte_range("bytes=-5", 100),
            Some(Satisfiable { start: 95, end: 99 })
        ));
        // A suffix at least the whole file serves the whole file.
        assert!(matches!(
            parse_byte_range("bytes=-150", 100),
            Some(Satisfiable { start: 0, end: 99 })
        ));
        // Case-insensitive unit; surrounding whitespace tolerated.
        assert!(matches!(
            parse_byte_range("BYTES= 0-1 ", 100),
            Some(Satisfiable { start: 0, end: 1 })
        ));

        // Unsatisfiable forms.
        assert!(matches!(
            parse_byte_range("bytes=100-", 100),
            Some(Unsatisfiable)
        ));
        assert!(matches!(
            parse_byte_range("bytes=200-250", 100),
            Some(Unsatisfiable)
        ));
        assert!(matches!(
            parse_byte_range("bytes=-0", 100),
            Some(Unsatisfiable)
        ));
        // Defensive: a zero-length object cannot occur (rendered rows
        // carry byte_size > 0).
        assert!(matches!(
            parse_byte_range("bytes=0-1", 0),
            Some(Unsatisfiable)
        ));

        // Ignored (serve 200) forms: malformed, reversed, multi-range,
        // no unit, empty spec.
        for bad in [
            "bytes=5-2",
            "bytes=abc",
            "bytes=0-1,5-9",
            "",
            "items=0-1",
            "bytes=",
            "bytes=--",
            "bytes=0-1-2",
        ] {
            assert_eq!(parse_byte_range(bad, 100), None, "{bad:?}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn video_serves_rendered_and_404s_otherwise(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let registry = crate::customizations::challenges::production_registry();
        let video_bytes: Vec<u8> = (0u8..=99).collect();

        // Rendered + public game: served with the stored bytes, both
        // variants, correct headers, and a sized body.
        let owner = user(&pool, 2133101).await;
        let owner_snake = snake(&pool, owner, "video serve snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1, None).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
        )
        .await;
        for variant in ["square", "vertical"] {
            seed_rendered_video(
                &state,
                "challenge",
                "challenge_clear_id",
                clear,
                variant,
                &video_bytes,
            )
            .await;
        }
        for variant in [VideoVariant::Square, VideoVariant::Vertical] {
            let response = challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &owner.to_string(),
                variant,
                None,
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, max-age=300"
            );
            assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
            // Content-Length rides the sized body (axum materializes
            // it at the wire, not on the in-memory Response); the full
            // body equality pins the length.
            let body = body_string(response).await;
            assert_eq!(body.as_bytes(), &video_bytes[..]);
            assert_eq!(body.len(), 100);
        }

        // One moment-family pass: the vertical twin serves.
        let moment_owner = user(&pool, 2133102).await;
        let moment_snake = snake(&pool, moment_owner, "moment video serve snake").await;
        let moment_clear = seed_moment_clear(
            &pool,
            moment_owner,
            "giant_slayer",
            "base",
            Some(moment_snake),
            Some(game_id),
        )
        .await;
        participant(&pool, game_id, moment_snake, 3, None).await;
        seed_rendered_video(
            &state,
            "moment",
            "moment_clear_id",
            moment_clear,
            "vertical",
            &video_bytes,
        )
        .await;
        let response = moment_clear_video_response(
            &state,
            crate::customizations::moments::production_registry(),
            ALL_LIVE_NOW,
            "giant_slayer",
            "base",
            &moment_owner.to_string(),
            VideoVariant::Vertical,
            None,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
        let body = body_string(response).await;
        assert_eq!(body.as_bytes(), &video_bytes[..]);

        // Pending: 404.
        let pending_owner = user(&pool, 2133103).await;
        let pending_clear = seed_challenge_clear(
            &pool,
            pending_owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
        )
        .await;
        seed_unrendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            pending_clear,
            "square",
            "pending",
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &pending_owner.to_string(),
                VideoVariant::Square,
                None,
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Failed: 404.
        let failed_owner = user(&pool, 2133104).await;
        let failed_clear = seed_challenge_clear(
            &pool,
            failed_owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
        )
        .await;
        seed_unrendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            failed_clear,
            "square",
            "failed",
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &failed_owner.to_string(),
                VideoVariant::Square,
                None,
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // No clear_videos row: 404.
        let no_row_owner = user(&pool, 2133105).await;
        seed_challenge_clear(
            &pool,
            no_row_owner,
            "survive_box",
            "base",
            None,
            Some(game_id),
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &no_row_owner.to_string(),
                VideoVariant::Square,
                None,
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // NULL game: 404 before the video row is even read.
        let null_game_owner = user(&pool, 2133106).await;
        let null_clear =
            seed_challenge_clear(&pool, null_game_owner, "survive_box", "base", None, None).await;
        seed_rendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            null_clear,
            "square",
            &video_bytes,
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &null_game_owner.to_string(),
                VideoVariant::Square,
                None,
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A private-leaderboard game: 404 at the serve-time re-check,
        // the row still rendered.
        let private_owner = user(&pool, 2133107).await;
        let private_rival = user(&pool, 2133108).await;
        let private_snake = snake(&pool, private_owner, "private video snake").await;
        let private_rival_snake = snake(&pool, private_rival, "Private Video Rival").await;
        let private_game = game(&pool, "finished").await;
        let private_lb = crate::models::private_leaderboard::create(
            &state.db,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Hidden Videos".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        let entry = crate::models::leaderboard::get_or_create_entry(
            &state.db,
            private_lb,
            private_rival_snake,
        )
        .await
        .unwrap()
        .expect("live snake joins")
        .leaderboard_entry_id;
        participant(&state.db, private_game, private_snake, 1, None).await;
        participant(&state.db, private_game, private_rival_snake, 2, Some(entry)).await;
        crate::models::leaderboard::create_leaderboard_game(&state.db, private_lb, private_game)
            .await
            .unwrap();
        let private_clear = seed_challenge_clear(
            &pool,
            private_owner,
            "survive_box",
            "base",
            Some(private_snake),
            Some(private_game),
        )
        .await;
        seed_rendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            private_clear,
            "square",
            &video_bytes,
        )
        .await;
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &private_owner.to_string(),
                VideoVariant::Square,
                None,
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
        let still_rendered: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM clear_videos WHERE challenge_clear_id = $1 AND status = 'rendered')",
        )
        .bind(private_clear)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert!(still_rendered, "the clear_videos row is still rendered");

        // Before the def's release: 404 even with a seeded clear AND a
        // rendered row (defense in depth, pinned now — no wall clock).
        let pre_release_now =
            crate::customizations::season1::RELEASE_JAN_01 - chrono::Duration::hours(1);
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                pre_release_now,
                "survive_box",
                "base",
                &owner.to_string(),
                VideoVariant::Square,
                None,
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Malformed uuid, unknown slug, and a tier the def doesn't
        // define: 404, indistinguishable from a made-up slug.
        for (slug, tier, user_arg) in [
            ("survive_box", "base", "not-a-uuid"),
            ("not-a-slug", "base", &owner.to_string()),
            ("avoid_walls", "hard", &owner.to_string()),
        ] {
            let status = crate::routes::test_support::resolved_response_status(
                challenge_clear_video_response(
                    &state,
                    registry,
                    ALL_LIVE_NOW,
                    slug,
                    tier,
                    user_arg,
                    VideoVariant::Square,
                    None,
                )
                .await,
            );
            assert_eq!(status, StatusCode::NOT_FOUND, "{slug}/{tier}");
        }
        // Indistinguishable from a made-up slug's 404: same status.
        let made_up = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "not-a-slug",
                "base",
                &owner.to_string(),
                VideoVariant::Square,
                None,
            )
            .await,
        );
        assert_eq!(made_up, StatusCode::NOT_FOUND);

        // Serving emits no events: a GET on the video route never
        // touches the capture buffer (video_rendered comes only from
        // the pipeline).
        assert!(
            crate::test_capture::Capture::shared()
                .events_with_field("video_rendered", "challenge_clear_id", &clear.to_string())
                .is_empty()
        );
        assert!(
            crate::test_capture::Capture::shared()
                .events_with_field(
                    "video_rendered",
                    "moment_clear_id",
                    &moment_clear.to_string()
                )
                .is_empty()
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn video_route_answers_range_requests(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let registry = crate::customizations::challenges::production_registry();
        let video_bytes: Vec<u8> = (0u8..=99).collect();

        let owner = user(&pool, 2133121).await;
        let owner_snake = snake(&pool, owner, "range video snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1, None).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
        )
        .await;
        seed_rendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            clear,
            "square",
            &video_bytes,
        )
        .await;

        let owner_str = owner.to_string();
        let request = |range: Option<&'static str>| {
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "survive_box",
                "base",
                &owner_str,
                VideoVariant::Square,
                range,
            )
        };

        // No header: the full 200 (C17 pins the header details; this
        // pins the body).
        let response = request(None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(body_string(response).await.as_bytes(), &video_bytes[..]);

        // bytes=0-1: a two-byte 206.
        let response = request(Some("bytes=0-1")).await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 0-1/100");
        assert_eq!(body_string(response).await.as_bytes(), &video_bytes[0..=1]);

        // bytes=2-: the rest.
        let response = request(Some("bytes=2-")).await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-99/100");
        assert_eq!(body_string(response).await.as_bytes(), &video_bytes[2..]);

        // bytes=-5: the last five bytes.
        let response = request(Some("bytes=-5")).await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 95-99/100");
        assert_eq!(body_string(response).await.as_bytes(), &video_bytes[95..]);

        // bytes={L}-: start == len: 416 with the unsatisfiable form.
        let response = request(Some("bytes=100-")).await.unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */100");
        assert_eq!(body_string(response).await, "");

        // Malformed, reversed, and multi-range headers are ignored:
        // full 200 bodies.
        for ignored in ["bytes=5-2", "bytes=0-1,5-9", "bytes=abc"] {
            let response = request(Some(ignored)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{ignored}");
            assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
            assert_eq!(
                body_string(response).await.as_bytes(),
                &video_bytes[..],
                "{ignored}"
            );
        }

        // Every 404 gate fires before any range logic: a Range header
        // on an unknown slug still gets the branded 404.
        let status = crate::routes::test_support::resolved_response_status(
            challenge_clear_video_response(
                &state,
                registry,
                ALL_LIVE_NOW,
                "not-a-slug",
                "base",
                &owner.to_string(),
                VideoVariant::Square,
                Some("bytes=0-1"),
            )
            .await,
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn page_shows_video_and_download_buttons(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let registry = crate::customizations::challenges::production_registry();
        let video_bytes: Vec<u8> = (0u8..=9).collect();

        // Square + vertical rendered: the video replaces the GIF, the
        // owner gets both download buttons, the visitor none.
        let owner = user(&pool, 2133141).await;
        let owner_snake = snake(&pool, owner, "page video snake").await;
        let game_id = game(&pool, "finished").await;
        participant(&pool, game_id, owner_snake, 1, None).await;
        let clear = seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            Some(owner_snake),
            Some(game_id),
        )
        .await;
        seed_rendered_clip(&state, "challenge", "challenge_clear_id", clear).await;
        for variant in ["square", "vertical"] {
            seed_rendered_video(
                &state,
                "challenge",
                "challenge_clear_id",
                clear,
                variant,
                &video_bytes,
            )
            .await;
        }
        let owner_view = viewer(&pool, owner).await;
        let response = challenge_clear_page_response(
            &state,
            owner_view,
            registry,
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            &browser_headers(),
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        // The exact video element (review round 1: attributes asserted
        // on the <video> tag itself, not merely present somewhere on
        // the page; review round 3: the rendered GIF rides along as the
        // poster — the GIF fallback for autoplay-blocked / no-H.264 /
        // still-loading visitors).
        assert!(body.contains(&format!(
            "<video src=\"/challenges/survive_box/cleared/base/{owner}/video.mp4\" \
             poster=\"/challenges/survive_box/cleared/base/{owner}/clip.gif\" \
             muted loop playsinline autoplay></video>"
        )));
        // The GIF figure is replaced — but its download survives in the
        // owner's actions row (review round 1: GIFs still embed where
        // MP4s don't).
        assert!(
            !body.contains("Replay clip of the game that cleared"),
            "the GIF figure is replaced"
        );
        assert!(body.contains("Download Clip"));
        assert!(body.contains("download=\"survive_box-base-clip.gif\""));
        assert!(body.contains("Download Video (Square)"));
        assert!(body.contains("Download Video (Vertical)"));
        assert!(body.contains("download=\"survive_box-base-square.mp4\""));
        assert!(body.contains("download=\"survive_box-base-vertical.mp4\""));
        assert!(body.contains("data-share-download"));

        // The visitor: no share_actions row, no video download buttons.
        let visitor = user(&pool, 2133142).await;
        let visitor_view = viewer(&pool, visitor).await;
        let response = challenge_clear_page_response(
            &state,
            visitor_view,
            registry,
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &owner.to_string(),
            &browser_headers(),
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("<video"), "the visitor still sees the video");
        assert!(
            !body.contains("Download Video"),
            "no owner-only buttons for visitors"
        );

        // Square only: the video shows, only the square button appears.
        let square_owner = user(&pool, 2133143).await;
        let square_snake = snake(&pool, square_owner, "square only snake").await;
        let square_game = game(&pool, "finished").await;
        participant(&pool, square_game, square_snake, 1, None).await;
        let square_clear = seed_challenge_clear(
            &pool,
            square_owner,
            "survive_box",
            "base",
            Some(square_snake),
            Some(square_game),
        )
        .await;
        seed_rendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            square_clear,
            "square",
            &video_bytes,
        )
        .await;
        let response = challenge_clear_page_response(
            &state,
            viewer(&pool, square_owner).await,
            registry,
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &square_owner.to_string(),
            &browser_headers(),
            test_page_factory(),
        )
        .await
        .unwrap();
        let body = body_string(response).await;
        // No GIF row for this clear: the video element carries no
        // poster (round 3 — the omitted-attribute branch).
        assert!(body.contains(&format!(
            "<video src=\"/challenges/survive_box/cleared/base/{square_owner}/video.mp4\" \
             muted loop playsinline autoplay></video>"
        )));
        assert!(
            !body.contains(&format!(
                "poster=\"/challenges/survive_box/cleared/base/{square_owner}/clip.gif\""
            )),
            "no rendered GIF: no poster attribute"
        );
        assert!(body.contains("Download Video (Square)"));
        assert!(!body.contains("Download Video (Vertical)"));

        // Vertical only (review round 1: the other side of the
        // videos.square guard): no inline video — the GIF figure stays —
        // and only the vertical download button appears. The in-figure
        // Download Clip button shows exactly once (no duplicate row
        // entry, which only exists when the video replaces the figure).
        let vertical_only_owner = user(&pool, 2133148).await;
        let vertical_only_snake = snake(&pool, vertical_only_owner, "vertical only snake").await;
        let vertical_only_game = game(&pool, "finished").await;
        participant(&pool, vertical_only_game, vertical_only_snake, 1, None).await;
        let vertical_only_clear = seed_challenge_clear(
            &pool,
            vertical_only_owner,
            "survive_box",
            "base",
            Some(vertical_only_snake),
            Some(vertical_only_game),
        )
        .await;
        seed_rendered_clip(
            &state,
            "challenge",
            "challenge_clear_id",
            vertical_only_clear,
        )
        .await;
        seed_rendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            vertical_only_clear,
            "vertical",
            &video_bytes,
        )
        .await;
        let response = challenge_clear_page_response(
            &state,
            viewer(&pool, vertical_only_owner).await,
            registry,
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &vertical_only_owner.to_string(),
            &browser_headers(),
            test_page_factory(),
        )
        .await
        .unwrap();
        let body = body_string(response).await;
        assert!(!body.contains("<video"), "no square video, no inline video");
        assert!(
            body.contains("Replay clip of the game that cleared"),
            "the GIF figure stays"
        );
        assert!(body.contains("Download Video (Vertical)"));
        assert!(body.contains("download=\"survive_box-base-vertical.mp4\""));
        assert!(!body.contains("Download Video (Square)"));
        assert_eq!(
            body.matches("Download Clip").count(),
            1,
            "the in-figure clip button only, no duplicate row entry"
        );

        // Neither video rendered but the GIF is: DEV-2868's GIF figure
        // unchanged, no video element, no video buttons.
        let gif_owner = user(&pool, 2133144).await;
        let gif_snake = snake(&pool, gif_owner, "gif only snake").await;
        let gif_game = game(&pool, "finished").await;
        participant(&pool, gif_game, gif_snake, 1, None).await;
        let gif_clear = seed_challenge_clear(
            &pool,
            gif_owner,
            "survive_box",
            "base",
            Some(gif_snake),
            Some(gif_game),
        )
        .await;
        seed_rendered_clip(&state, "challenge", "challenge_clear_id", gif_clear).await;
        let response = challenge_clear_page_response(
            &state,
            viewer(&pool, gif_owner).await,
            registry,
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &gif_owner.to_string(),
            &browser_headers(),
            test_page_factory(),
        )
        .await
        .unwrap();
        let body = body_string(response).await;
        assert!(!body.contains("<video"));
        assert!(!body.contains("Download Video"));
        assert!(body.contains(&format!(
            "/challenges/survive_box/cleared/base/{gif_owner}/clip.gif"
        )));
        assert!(body.contains("Download Clip"));

        // A hidden game: no video element, no buttons, GIF gone — the
        // loader folds availability with publicness.
        let hidden_owner = user(&pool, 2133145).await;
        let hidden_rival = user(&pool, 2133146).await;
        let hidden_snake = snake(&pool, hidden_owner, "hidden video snake").await;
        let hidden_rival_snake = snake(&pool, hidden_rival, "Hidden Video Rival").await;
        let hidden_game = game(&pool, "finished").await;
        let private_lb = crate::models::private_leaderboard::create(
            &state.db,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Hidden Video Page".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        let entry = crate::models::leaderboard::get_or_create_entry(
            &state.db,
            private_lb,
            hidden_rival_snake,
        )
        .await
        .unwrap()
        .expect("live snake joins")
        .leaderboard_entry_id;
        participant(&state.db, hidden_game, hidden_snake, 1, None).await;
        participant(&state.db, hidden_game, hidden_rival_snake, 2, Some(entry)).await;
        crate::models::leaderboard::create_leaderboard_game(&state.db, private_lb, hidden_game)
            .await
            .unwrap();
        let hidden_clear = seed_challenge_clear(
            &pool,
            hidden_owner,
            "survive_box",
            "base",
            Some(hidden_snake),
            Some(hidden_game),
        )
        .await;
        seed_rendered_clip(&state, "challenge", "challenge_clear_id", hidden_clear).await;
        seed_rendered_video(
            &state,
            "challenge",
            "challenge_clear_id",
            hidden_clear,
            "square",
            &video_bytes,
        )
        .await;
        let response = challenge_clear_page_response(
            &state,
            viewer(&pool, hidden_owner).await,
            registry,
            ALL_LIVE_NOW,
            "survive_box",
            "base",
            &hidden_owner.to_string(),
            &browser_headers(),
            test_page_factory(),
        )
        .await
        .unwrap();
        let body = body_string(response).await;
        assert!(!body.contains("<video"));
        assert!(!body.contains("Download Video"));
        assert!(!body.contains("clip.gif"));

        // One moment-family pass: the video shows and the owner's
        // downloads appear on the moment page.
        let moment_owner = user(&pool, 2133147).await;
        let moment_snake = snake(&pool, moment_owner, "moment page video snake").await;
        let moment_clear = seed_moment_clear(
            &pool,
            moment_owner,
            "giant_slayer",
            "base",
            Some(moment_snake),
            Some(game_id),
        )
        .await;
        participant(&pool, game_id, moment_snake, 4, None).await;
        seed_rendered_clip(&state, "moment", "moment_clear_id", moment_clear).await;
        for variant in ["square", "vertical"] {
            seed_rendered_video(
                &state,
                "moment",
                "moment_clear_id",
                moment_clear,
                variant,
                &video_bytes,
            )
            .await;
        }
        let response = moment_clear_page_response(
            &state,
            viewer(&pool, moment_owner).await,
            crate::customizations::moments::production_registry(),
            ALL_LIVE_NOW,
            "giant_slayer",
            "base",
            &moment_owner.to_string(),
            &browser_headers(),
            test_page_factory(),
        )
        .await
        .unwrap();
        let body = body_string(response).await;
        // The exact fragment, poster included (the moment construction
        // site shares the challenge one's shape).
        assert!(body.contains(&format!(
            "<video src=\"/moments/giant_slayer/cleared/base/{moment_owner}/video.mp4\" \
             poster=\"/moments/giant_slayer/cleared/base/{moment_owner}/clip.gif\" \
             muted loop playsinline autoplay></video>"
        )));
        assert!(body.contains("Download Video (Square)"));
        assert!(body.contains("Download Video (Vertical)"));
        assert!(body.contains("data-share-download"));
    }
}
