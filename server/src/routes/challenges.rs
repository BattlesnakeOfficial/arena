//! Solo Challenges listing, run page, and one-click start (DEV-2118).
//!
//! A two-second start path for a solo Challenge run: a public `/challenges`
//! listing and per-Challenge run page where a signed-in player picks one of
//! their own snakes (ownership enforced server-side — a foreign public snake
//! would farm clears, unlike the multi-step builder) and clicks Start run
//! once, landing on the live game built from the Challenge's own tier setup.
//! A scoped token can do the same via `POST /api/challenges/{slug}/start`
//! (see `routes/api/challenges.rs`).
//!
//! The whole surface is release-gated via DEV-2119's `release.live(now)`:
//! an unreleased slug is indistinguishable from a nonexistent one on every
//! route (`resolve_live` returns `None` for both), and with `PRODUCTION`
//! empty nothing renders at all — the listing 404s and no nav link shows.
//! Runs charge the shared per-account game-creation rate limit (the same
//! budget as `/games/new` and `POST /api/games`); recording happens BEFORE
//! slug resolution, so probing for unreleased slugs burns the prober's own
//! budget without changing any response.

use std::collections::{HashMap, HashSet};
use std::str::FromStr as _;

use axum::{
    Form,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use axum_macros::debug_handler;
use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context as _, eyre};
use maud::{Markup, html};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    components::{page_factory::PageFactory, secret_url::secret_url_inline},
    customizations::challenges::{
        ChallengeCheck, ChallengeDef, ChallengeTier, ChallengeTierDef, production_registry,
    },
    customizations::sets::SetDef,
    customizations::{Head, Tail, chip_color},
    errors::ServerResult,
    jobs::GameRunnerJob,
    models::{
        battlesnake::{self, Battlesnake},
        game::{self, CreateGameWithSnakes, Game, GameBoardSize, GameType},
        rate_limit, session,
    },
    routes::auth::{CurrentSession, CurrentUserWithSession, OptionalUser},
    state::AppState,
};

// ---------------------------------------------------------------------------
// Pure helpers (registry + `now` injectable — no DB, no clock)
// ---------------------------------------------------------------------------

/// Resolve a challenge by slug for a player-facing surface at `now`.
/// Unreleased and nonexistent are indistinguishable: both return `None`.
/// Exact, case-sensitive slug match.
pub(crate) fn resolve_live<'a>(
    registry: &'a [ChallengeDef],
    slug: &str,
    now: DateTime<Utc>,
) -> Option<&'a ChallengeDef> {
    registry
        .iter()
        .find(|def| def.slug == slug && def.release.live(now))
}

/// The challenges visible in the listing at `now`, registry order.
pub(crate) fn live_challenges(registry: &[ChallengeDef], now: DateTime<Utc>) -> Vec<&ChallengeDef> {
    registry
        .iter()
        .filter(|def| def.release.live(now))
        .collect()
}

/// The set a tagged challenge belongs to, when the set's reward is live
/// at `now` — the DEV-2841 reward-line gate. `None` for untagged
/// challenges, for a tag with no set in `sets` (`sets::validate_registry`
/// makes that unreachable in production), and for a set whose release
/// hasn't passed: a set whose reward releases later than its member
/// challenge (e.g. a season-completion reward) shows nothing until that
/// reward's release. The set's own release gates the line, not the
/// member challenge's.
pub(crate) fn live_set_for<'a>(
    def: &ChallengeDef,
    sets: &'a [SetDef],
    now: DateTime<Utc>,
) -> Option<&'a SetDef> {
    let slug = def.set?;
    sets.iter()
        .find(|set| set.slug == slug && set.release.live(now))
}

/// Whether this challenge's tiers differ in setup: the player picks the
/// tier to start. Same setup (or single tier): one start covers both.
pub(crate) fn tiers_differ(def: &ChallengeDef) -> bool {
    def.hard
        .is_some_and(|hard| hard.setup.board != def.base.setup.board)
}

/// Parse a tier request against the def. `None` => Base. "hard" only when
/// the def defines one; anything else is an error.
pub(crate) fn parse_tier(def: &ChallengeDef, raw: Option<&str>) -> cja::Result<ChallengeTier> {
    match raw {
        None | Some("base") => Ok(ChallengeTier::Base),
        Some("hard") => def
            .hard
            .is_some()
            .then_some(ChallengeTier::Hard)
            .ok_or_else(|| eyre!("tier \"hard\" is not defined for challenge {}", def.slug)),
        Some(other) => Err(eyre!("invalid tier {other:?} for challenge {}", def.slug)),
    }
}

/// One sentence of what a tier demands — the page's rule copy.
pub(crate) fn tier_rule(check: &ChallengeCheck) -> String {
    match check {
        ChallengeCheck::SurviveTurns { turns } => format!("Survive {turns} turns"),
        ChallengeCheck::BodyLength { length } => format!("Reach a body length of {length}"),
        ChallengeCheck::OccupyCorners => {
            "Cover all four corners of the board with your body".to_string()
        }
        ChallengeCheck::PerfectFrame => {
            "Fill every edge cell of the board with your body".to_string()
        }
    }
}

/// The flash shown when a challenge start hits the shared game-creation
/// rate limit (mirrors the builder's message, plus a precise retry hint).
/// `retry_minutes` is `ceil(retry_seconds / 60)` clamped to at least 1,
/// falling back to the window when the hint is unavailable.
pub(crate) fn rate_limit_flash(
    limit: i64,
    window_minutes: i32,
    retry_seconds: Option<i64>,
) -> String {
    let seconds = retry_seconds
        .unwrap_or_else(|| i64::from(window_minutes) * 60)
        .saturating_add(59);
    let retry_minutes = (seconds / 60).max(1);
    let minute_word = if retry_minutes == 1 {
        "minute"
    } else {
        "minutes"
    };
    format!(
        "You're creating games too fast — max {limit} games per {window_minutes} minutes. \
         Try again in about {retry_minutes} {minute_word}."
    )
}

// ---------------------------------------------------------------------------
// The shared start engine
// ---------------------------------------------------------------------------

/// Everything a start surface needs to respond, resolved in order.
/// `NotFound` covers unknown and unreleased slugs alike.
#[derive(Debug)]
pub(crate) enum StartOutcome {
    NotFound,
    InvalidTier,
    /// Over the shared game-creation budget; the attempt was recorded.
    /// `retry_seconds` is the precise DB-side hint (None: fall back to
    /// the window).
    RateLimited {
        limit: i64,
        window_minutes: i32,
        retry_seconds: Option<i64>,
    },
    /// The snake isn't usable for a challenge run: not owned by this
    /// account, or missing/deleted/retired (via the eligibility lock).
    SnakeUnavailable,
    EmailVerificationRequired,
    /// Created and queued — land on the live game.
    Created {
        game: Game,
        tier: ChallengeTier,
    },
}

/// Start one challenge run. Resolution order: rate limit (shared budget,
/// recorded before the check, before slug resolution), then slug+release
/// (NotFound), then tier (InvalidTier), then snake ownership
/// (SnakeUnavailable), then creation (SnakeUnavailable via
/// `InaccessibleBattlesnake` on the lock race, EmailVerificationRequired for
/// unverified native accounts, or Created). Creation is
/// `game::create_game_with_snakes_for_user` with the TIER'S setup and
/// `GameType::Solo`. `source` is the rate-limit label: "web" (form) or
/// "api".
///
/// Snake ownership is enforced here because the shared builder
/// deliberately does not: `lock_eligible_battlesnake_ids` accepts another
/// player's PUBLIC snake (legal for opponent play in the builder and
/// `POST /api/games`), but challenge scoring credits the snake's owner, so
/// a foreign snake would farm clears. `belongs_to_user` deliberately does
/// not check `retired_at`: an owned-but-retired snake passes this gate and
/// is then rejected by the eligibility lock with `InaccessibleBattlesnake`
/// — the race-safe composition (between gate and lock a snake can only
/// become LESS eligible: retire, delete, privatize — never owned).
#[allow(clippy::too_many_arguments)] // every parameter is a distinct
// resolution input; bundling would only hide the resolution order.
pub(crate) async fn start_challenge_run(
    state: &AppState,
    user_id: Uuid,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    tier: Option<&str>,
    snake_id: Uuid,
    source: &'static str,
) -> cja::Result<StartOutcome> {
    // Rate limit first: the attempt is recorded before anything else, so
    // slug-probing burns the prober's own budget and the responses for a
    // nonexistent and an unreleased slug stay indistinguishable (under
    // budget both 404; over budget both rate-limited).
    let limit = state.config.game_creation_rate_limit;
    let window_minutes = state.config.game_creation_rate_limit_window_minutes;
    let attempts = rate_limit::record_and_count_game_creation_attempts(
        &state.db,
        user_id,
        source,
        window_minutes,
    )
    .await
    .wrap_err("Failed to record game creation attempt")?;
    if attempts > limit {
        tracing::warn!(
            event_type = "game_creation_rate_limited",
            user_id = %user_id,
            attempts = attempts,
            limit = limit,
            source = source,
            "challenge start rate limited (shared game-creation budget)"
        );
        // The retry hint is cosmetic: its failure is logged and swallowed,
        // never a 500 — the window fallback still tells the player when.
        let retry_seconds = rate_limit::game_creation_retry_seconds(
            &state.db,
            user_id,
            window_minutes,
            attempts.saturating_sub(limit),
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(?error, "game-creation retry hint failed");
            None
        });
        return Ok(StartOutcome::RateLimited {
            limit,
            window_minutes,
            retry_seconds,
        });
    }

    // The release gate: after it, the insert happens at >= the check
    // instant, so the run is earnable (`earnable_by(created_at)`).
    let Some(def) = resolve_live(registry, slug, now) else {
        return Ok(StartOutcome::NotFound);
    };
    let tier = match parse_tier(def, tier) {
        Ok(tier) => tier,
        Err(_) => return Ok(StartOutcome::InvalidTier),
    };
    let tier_def = match tier {
        ChallengeTier::Base => &def.base,
        ChallengeTier::Hard => def
            .hard
            .as_ref()
            .ok_or_else(|| eyre!("hard tier not defined for challenge {}", def.slug))?,
    };
    // The board comes from the tier's setup — the request cannot alter it.
    // `GameBoardSize::from_str` returns `Ok(Custom(s))` for unknown
    // strings (never Err); `validate_registry` keeps that unreachable in
    // production, and this guard keeps a bad fixture loud instead of
    // creating a game no tier scores.
    let board_size = match GameBoardSize::from_str(tier_def.setup.board) {
        Ok(size @ (GameBoardSize::Small | GameBoardSize::Medium | GameBoardSize::Large)) => size,
        _ => {
            return Err(eyre!(
                "challenge tier board is not a standard size: {}",
                tier_def.setup.board
            ));
        }
    };

    // Ownership gate — see the function doc for why it exists and why it
    // skips `retired_at`.
    if !battlesnake::belongs_to_user(&state.db, snake_id, user_id)
        .await
        .wrap_err("Failed to check battlesnake ownership")?
    {
        return Ok(StartOutcome::SnakeUnavailable);
    }

    // Create the game from the tier's setup. `validate_battlesnake_count`
    // (solo = exactly 1) and eligibility under row locks are enforced
    // inside; an owned-but-since-retired/deleted snake fails the lock here
    // (fail-closed, no TOCTOU).
    let game = match game::create_game_with_snakes_for_user(
        &state.db,
        CreateGameWithSnakes {
            board_size,
            game_type: GameType::Solo,
            battlesnake_ids: vec![snake_id],
        },
        user_id,
    )
    .await
    {
        Ok(game) => game,
        Err(error) => {
            if error
                .downcast_ref::<game::EmailVerificationRequired>()
                .is_some()
            {
                return Ok(StartOutcome::EmailVerificationRequired);
            }
            if error
                .downcast_ref::<game::InaccessibleBattlesnake>()
                .is_some()
            {
                return Ok(StartOutcome::SnakeUnavailable);
            }
            return Err(error.wrap_err("Failed to create challenge game"));
        }
    };

    // Identical to both existing creation paths. `enqueued_at` uses the
    // wall clock as they do; it is bookkeeping, not release logic.
    game::set_game_enqueued_at(&state.db, game.game_id, chrono::Utc::now())
        .await
        .wrap_err("Failed to set enqueued_at")?;
    cja::jobs::Job::enqueue(
        GameRunnerJob {
            game_id: game.game_id,
        },
        state.clone(),
        format!("Challenge run for game {}", game.game_id),
        None,
    )
    .await
    .wrap_err("Failed to enqueue game runner job")?;

    Ok(StartOutcome::Created { game, tier })
}

// ---------------------------------------------------------------------------
// Web handlers (registry/clock reads live here)
// ---------------------------------------------------------------------------

/// GET /challenges — the live solo Challenges (DEV-2118). Nothing renders
/// until a challenge is released: an empty or all-unreleased registry gets
/// the branded 404, byte-identical to any unknown path.
#[debug_handler]
pub async fn list_challenges(
    State(state): State<AppState>,
    OptionalUser(user): OptionalUser,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    listing_response(
        &state,
        user,
        production_registry(),
        crate::customizations::sets::production_registry(),
        Utc::now(),
        page_factory,
    )
    .await
}

/// GET /challenges/{slug} — the run page: rules, tiers, reward, per-tier
/// status, and the one-click start. Unknown and unreleased slugs get the
/// same branded 404. Guests see the challenge with a sign-in CTA that
/// returns here after login (post-login redirect).
#[debug_handler]
pub async fn show_challenge(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    Path(slug): Path<String>,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    challenge_page_response(
        &state,
        &session,
        user,
        production_registry(),
        crate::customizations::sets::production_registry(),
        Utc::now(),
        &slug,
        page_factory,
    )
    .await
}

/// POST /challenges/{slug}/start — one-click start. Only `snake` and (for
/// split-setup challenges) `tier` are accepted; board and game type come
/// from the challenge's tier setup.
#[debug_handler]
pub async fn start_challenge(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(slug): Path<String>,
    page_factory: PageFactory,
    Form(form): Form<StartChallengeForm>,
) -> ServerResult<Response, StatusCode> {
    // `now` from the DB clock, not Utc::now(): games.created_at is the
    // DB's NOW(), and the create runs in a later transaction on the same
    // clock, so created_at >= now >= release_at holds by construction —
    // a start in the first instant after release is earnable.
    let now = sqlx::query_scalar::<_, DateTime<Utc>>("SELECT NOW()")
        .fetch_one(&state.db)
        .await
        .wrap_err("Failed to read database clock")?;
    start_response(
        &state,
        &user,
        &session,
        production_registry(),
        now,
        &slug,
        form,
        page_factory,
    )
    .await
}

// ---------------------------------------------------------------------------
// Response functions (crate-visible, registry + `now` injectable — this
// is what the before/after visibility tests call)
// ---------------------------------------------------------------------------

pub(crate) async fn listing_response(
    state: &AppState,
    user: Option<crate::models::user::User>,
    registry: &[ChallengeDef],
    sets: &[SetDef],
    now: DateTime<Utc>,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    let live = live_challenges(registry, now);
    // Nothing is released yet: the URL behaves exactly like an unknown
    // one (quiet until launch, no teaser — DEV-2118 requirement 2).
    if live.is_empty() {
        return Ok(crate::routes::render_not_found(page_factory));
    }
    let cleared = match &user {
        Some(user) => Some(
            cleared_by_challenge(&state.db, user.user_id)
                .await
                .wrap_err("Failed to load challenge clears")?,
        ),
        None => None,
    };
    Ok(page_factory
        .create_page(
            "Challenges".to_string(),
            Box::new(challenges_listing_body(&live, cleared.as_ref(), sets, now)),
        )
        .into_response())
}

#[allow(clippy::too_many_arguments)] // mirrors the web handler's
// extractor set — the plan binds this surface for the tests.
pub(crate) async fn challenge_page_response(
    state: &AppState,
    session: &crate::models::session::Session,
    user: Option<crate::models::user::User>,
    registry: &[ChallengeDef],
    sets: &[SetDef],
    now: DateTime<Utc>,
    slug: &str,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    // Unreleased and nonexistent slugs are the same 404 (status + body).
    let Some(def) = resolve_live(registry, slug, now) else {
        return Ok(crate::routes::render_not_found(page_factory));
    };

    let (snakes, cleared) = match &user {
        None => {
            // A guest gets the public challenge page plus a sign-in CTA
            // that returns here. The stored path is built from the
            // registry's canonical slug (validated [a-z0-9_]+ by
            // `validate_registry`) — never the raw request segment — so
            // the /challenges/ prefix allowlist can't become an open
            // redirect.
            session::set_post_login_redirect(
                &state.db,
                session.session_id,
                format!("/challenges/{}", def.slug),
            )
            .await
            .wrap_err("Failed to store post-login redirect")?;
            (Vec::new(), HashSet::new())
        }
        Some(user) => {
            // Same filter as `GameCreationFlow::get_user_battlesnakes`:
            // an owned-but-retired snake can't start a run (it would fail
            // the eligibility lock anyway) and shouldn't be offered.
            let mut snakes = battlesnake::get_battlesnakes_by_user_id(&state.db, user.user_id)
                .await
                .wrap_err("Failed to load battlesnakes")?;
            snakes.retain(|snake| snake.retired_at.is_none());
            let cleared = cleared_tiers(&state.db, user.user_id, def.slug)
                .await
                .wrap_err("Failed to load challenge clears")?;
            (snakes, cleared)
        }
    };

    Ok(page_factory
        .create_page(
            def.name.to_string(),
            Box::new(challenge_page_body(
                def,
                &snakes,
                &cleared,
                user.is_some(),
                sets,
                now,
            )),
        )
        .with_description(def.description.to_string())
        .into_response())
}

#[allow(clippy::too_many_arguments)] // mirrors the web handler's
// extractor set — the plan binds this surface for the tests.
pub(crate) async fn start_response(
    state: &AppState,
    user: &crate::models::user::User,
    session: &crate::models::session::Session,
    registry: &[ChallengeDef],
    now: DateTime<Utc>,
    slug: &str,
    form: StartChallengeForm,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    let outcome = start_challenge_run(
        state,
        user.user_id,
        registry,
        now,
        slug,
        form.tier.as_deref(),
        form.snake,
        "web",
    )
    .await?;
    // The engine may return before resolving the def (RateLimited), so
    // the raw request segment is the only slug available there; it goes
    // through urlencoding::encode so the Location header is always
    // well-formed. For a resolved slug it's the identity.
    let back = format!("/challenges/{}", urlencoding::encode(slug));
    match outcome {
        // Identical status + body to the GET page's not-found, for
        // unreleased and nonexistent slugs alike.
        StartOutcome::NotFound => Ok(crate::routes::render_not_found(page_factory)),
        StartOutcome::InvalidTier => {
            session::set_flash_message(
                &state.db,
                session.session_id,
                "Pick a valid tier to start.".to_string(),
                session::FLASH_TYPE_WARNING,
            )
            .await
            .wrap_err("Failed to set flash message")?;
            Ok(Redirect::to(&back).into_response())
        }
        StartOutcome::RateLimited {
            limit,
            window_minutes,
            retry_seconds,
        } => {
            session::set_flash_message(
                &state.db,
                session.session_id,
                rate_limit_flash(limit, window_minutes, retry_seconds),
                session::FLASH_TYPE_ERROR,
            )
            .await
            .wrap_err("Failed to set flash message")?;
            // NOTE (deliberate): when the slug never resolved, this
            // redirects back to a 404 — the flash is then spent on the
            // branded not-found page. That is the intended trade: the
            // rate-limit message must be identical for a rate-limited
            // probe of an unreleased slug and a real challenge, so no
            // information leaks through the flash.
            Ok(Redirect::to(&back).into_response())
        }
        StartOutcome::EmailVerificationRequired => {
            session::set_flash_message(
                &state.db,
                session.session_id,
                "Verify your email address before creating games.".to_string(),
                session::FLASH_TYPE_ERROR,
            )
            .await
            .wrap_err("Failed to set flash message")?;
            Ok(Redirect::to(&back).into_response())
        }
        StartOutcome::SnakeUnavailable => {
            session::set_flash_message(
                &state.db,
                session.session_id,
                "That battlesnake is no longer available. Pick another one and try again."
                    .to_string(),
                session::FLASH_TYPE_WARNING,
            )
            .await
            .wrap_err("Failed to set flash message")?;
            Ok(Redirect::to(&back).into_response())
        }
        StartOutcome::Created { game, tier } => {
            tracing::info!(
                event_type = "game_created",
                game_id = %game.game_id,
                board_size = game.board_size.as_str(),
                game_type = game.game_type.as_str(),
                user_id = %user.user_id,
                source = "web_ui",
                challenge = slug,
                challenge_tier = tier.key(),
                "challenge run created via web"
            );
            // 303 See Other to the game theater page — it takes
            // OptionalUser, renders for any signed-in player,
            // live-updates.
            Ok(Redirect::to(&format!("/games/{}", game.game_id)).into_response())
        }
    }
}

/// The start form: the snake to run, and the tier when the challenge's
/// tiers differ in setup (omitted otherwise). No board, no game type.
#[derive(Debug, Deserialize)]
pub struct StartChallengeForm {
    pub snake: Uuid,
    pub tier: Option<String>,
}

// ---------------------------------------------------------------------------
// DB helpers
// ---------------------------------------------------------------------------

/// Tiers the player has cleared for one challenge (per-tier status for
/// the run page). The `challenge` column stores the def's slug.
async fn cleared_tiers(
    pool: &PgPool,
    user_id: Uuid,
    challenge_slug: &str,
) -> cja::Result<HashSet<String>> {
    let rows = sqlx::query!(
        "SELECT tier FROM challenge_clears WHERE user_id = $1 AND challenge = $2",
        user_id,
        challenge_slug,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load cleared challenge tiers")?;
    Ok(rows.into_iter().map(|row| row.tier).collect())
}

/// All of the player's clears keyed by challenge slug (listing badges).
async fn cleared_by_challenge(
    pool: &PgPool,
    user_id: Uuid,
) -> cja::Result<HashMap<String, HashSet<String>>> {
    let rows = sqlx::query!(
        "SELECT challenge, tier FROM challenge_clears WHERE user_id = $1",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load cleared challenges")?;
    let mut map: HashMap<String, HashSet<String>> = HashMap::new();
    for row in rows {
        map.entry(row.challenge).or_default().insert(row.tier);
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// Pure body renderers
// ---------------------------------------------------------------------------

/// One reward swatch with its display name — the `cz-swatch` class keeps
/// the fixed light tile that makes black-on-transparent snake art legible
/// in dark mode.
fn reward_item(kind: &str, image_url: String, display_name: &str) -> Markup {
    html! {
        span class="ch-reward" {
            span class="cz-swatch" {
                img src=(image_url) alt=(display_name) loading="lazy";
            }
            span class="ch-reward-name" { (display_name) }
            code { (kind) }
        }
    }
}

/// The set-reward line (DEV-2841): one sentence naming the set and what
/// finishing it unlocks. Copy rules: Unlocked/Locked and Battlesnake
/// vocabulary only — never Free, Paid, Owned, or Arena.
fn set_reward_line(set: &SetDef) -> String {
    let count = set.members.len();
    let head = set.reward.head.def().display_name;
    match set.reward.tail {
        None => format!(
            "Part of the {}: finish all {count} to unlock the {head} head.",
            set.name
        ),
        Some(tail) => format!(
            "Part of the {}: finish all {count} to unlock the {head} head and the {} tail.",
            set.name,
            tail.def().display_name
        ),
    }
}

/// The listing page body. `cleared` is None for guests (no badges).
pub(crate) fn challenges_listing_body(
    live: &[&ChallengeDef],
    cleared: Option<&HashMap<String, HashSet<String>>>,
    sets: &[SetDef],
    now: DateTime<Utc>,
) -> Markup {
    // Fallback when a signed-in player has NOT cleared a given
    // challenge: per-tier status is for every signed-in player (DD 8/10)
    // — they still see "Locked" per tier, exactly as the run page shows
    // them. Only guests see no badges.
    let no_clears: HashSet<String> = HashSet::new();
    html! {
        section class="ch-section" {
            div class="page-head" {
                h1 { "Challenges" }
                p class="sub" {
                    "Solo goals for your battlesnake. Pick a challenge, start a run, \
                     and it plays out to the end."
                }
            }
            div class="ch-list" {
                @for def in live {
                    a class="ch-card" href={"/challenges/" (def.slug)} {
                        h2 { (def.name) }
                        p { (def.description) }
                        @if let Some(set) = live_set_for(def, sets, now) {
                            p class="ch-set-line" { (set_reward_line(set)) }
                            div class="ch-rewards" {
                                (reward_item(
                                    Head::KIND,
                                    set.reward.head.image_url(),
                                    set.reward.head.def().display_name,
                                ))
                                @if let Some(tail) = set.reward.tail {
                                    (reward_item(
                                        Tail::KIND,
                                        tail.image_url(),
                                        tail.def().display_name,
                                    ))
                                }
                            }
                        }
                        @if let Some(reward) = def.reward {
                            div class="ch-rewards" {
                                (reward_item(
                                    Head::KIND,
                                    reward.head.image_url(),
                                    reward.head.def().display_name,
                                ))
                                @if let Some(tail) = reward.tail {
                                    (reward_item(
                                        Tail::KIND,
                                        tail.image_url(),
                                        tail.def().display_name,
                                    ))
                                }
                            }
                        }
                        @if let Some(map) = cleared {
                            div class="ch-tier-badges" {
                                (tier_badges(def, map.get(def.slug).unwrap_or(&no_clears)))
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Per-tier Unlocked/Locked badges — the copy rule: never Free/Paid/
/// Owned/Arena. Rendered only for signed-in players. Each badge is
/// labeled with its tier ("Base · Locked", "Hard · Unlocked") so a
/// listing card never shows two anonymous badges.
fn tier_badges(def: &ChallengeDef, cleared: &HashSet<String>) -> Markup {
    html! {
        span class="ch-tier-badge" {
            span class="ch-tier-label" { "Base" }
            @if cleared.contains("base") { span class="badge ok" { "Unlocked" } }
            @else { span class="badge" { "Locked" } }
        }
        @if def.hard.is_some() {
            span class="ch-tier-badge" {
                span class="ch-tier-label" { "Hard" }
                @if cleared.contains("hard") { span class="badge ok" { "Unlocked" } }
                @else { span class="badge" { "Locked" } }
            }
        }
    }
}

/// The run page body. `snakes`/`cleared` are empty for guests;
/// `signed_in` switches the start card for the sign-in CTA.
pub(crate) fn challenge_page_body(
    def: &ChallengeDef,
    snakes: &[Battlesnake],
    cleared: &HashSet<String>,
    signed_in: bool,
    sets: &[SetDef],
    now: DateTime<Utc>,
) -> Markup {
    let mut tiers: Vec<(&'static str, &ChallengeTierDef)> = vec![("base", &def.base)];
    if let Some(hard) = &def.hard {
        tiers.push(("hard", hard));
    }
    html! {
        section class="ch-section" {
            div class="page-head" {
                h1 { (def.name) }
                p class="sub" { (def.description) }
            }

            h2 { "Tiers" }
            div class="ch-tiers" {
                @for (key, tier_def) in &tiers {
                    div class="ch-tier" {
                        div class="ch-tier-head" {
                            span class="ch-tier-name" { (tier_def.name) }
                            // Distinct from the Locked/Unlocked badge
                            // styling: this is the board, not a status.
                            span class="ch-board" { (tier_def.setup.board) }
                            @if signed_in {
                                @if cleared.contains(*key) {
                                    span class="badge ok" { "Unlocked" }
                                } @else {
                                    span class="badge" { "Locked" }
                                }
                            }
                        }
                        p class="ch-tier-rule" { (tier_rule(&tier_def.check)) }
                    }
                }
            }

            @if let Some(set) = live_set_for(def, sets, now) {
                h2 { "Reward" }
                p class="ch-set-line" { (set_reward_line(set)) }
                div class="ch-rewards" {
                    (reward_item(
                        Head::KIND,
                        set.reward.head.image_url(),
                        set.reward.head.def().display_name,
                    ))
                    @if let Some(tail) = set.reward.tail {
                        (reward_item(
                            Tail::KIND,
                            tail.image_url(),
                            tail.def().display_name,
                        ))
                    }
                }
            }

            @if let Some(reward) = def.reward {
                h2 { "Reward" }
                div class="ch-rewards" {
                    (reward_item(
                        Head::KIND,
                        reward.head.image_url(),
                        reward.head.def().display_name,
                    ))
                    @if let Some(tail) = reward.tail {
                        (reward_item(
                            Tail::KIND,
                            tail.image_url(),
                            tail.def().display_name,
                        ))
                    }
                }
            }

            @if !signed_in {
                // The page is public and shareable post-release; a guest
                // gets the rules plus a sign-in CTA that returns here
                // (post-login redirect, `resume=true` keeps the stored
                // path).
                div class="ch-start" {
                    a class="btn solid" href="/login?resume=true" {
                        "Sign in to start"
                    }
                }
            } @else if snakes.is_empty() {
                // A path to create one, not an error.
                div class="ch-start" {
                    p { "You don't have any battlesnakes yet." }
                    a href="/battlesnakes/new" class="btn solid" { "Create a Battlesnake" }
                }
            } @else {
                (start_form(def, snakes))
            }
        }
    }
}

/// The one-click start form: a single POST carrying only the snake (and
/// the tier when the challenge's tiers differ in setup). Board and game
/// type come from the challenge's tier setup — no request fields exist
/// for them.
fn start_form(def: &ChallengeDef, snakes: &[Battlesnake]) -> Markup {
    let split = tiers_differ(def);
    let first_snake = snakes.first().map(|snake| snake.battlesnake_id);
    let base_def = &def.base;
    let hard_def = def.hard.as_ref();
    html! {
        form class="ch-start" method="post" action={"/challenges/" (def.slug) "/start"} {
            fieldset {
                legend { "Pick your battlesnake" }
                @for snake in snakes {
                    label class="ch-snake-row" {
                        input type="radio" name="snake" value=(snake.battlesnake_id)
                            checked[Some(snake.battlesnake_id) == first_snake];
                        // snake.color is untrusted (imported rows hold
                        // arbitrary strings): chip_color sanitizes it for
                        // the style attribute.
                        span class="chip" style={"background:" (chip_color(&snake.color))} {}
                        span class="ch-snake-name" { (snake.name) }
                        span class="ch-snake-url" { (secret_url_inline(&snake.url)) }
                    }
                }
            }
            @if split {
                fieldset {
                    legend { "Pick the tier to run" }
                    label class="ch-snake-row" {
                        input type="radio" name="tier" value="base" checked[true];
                        span { (base_def.name) " · " (base_def.setup.board) }
                    }
                    @if let Some(hard_def) = hard_def {
                        label class="ch-snake-row" {
                            input type="radio" name="tier" value="hard";
                            span { (hard_def.name) " · " (hard_def.setup.board) }
                        }
                    }
                }
            }
            button type="submit" class="btn solid" { "Start run" }
            p class="ch-note" {
                "One solo game starts immediately and runs to the end. \
                 It's scored when the game ends."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::components::flash::Flash;
    use crate::customizations::challenges::{ChallengeReward, SoloSetup};
    use crate::customizations::release::Release;
    use crate::customizations::sets::{SetFamily, SetMember, SetReward};
    use crate::routes::test_support::create_user;
    use axum::http::{StatusCode, header};

    // ------------------------------------------------------------------
    // Fixture defs — NEVER part of PRODUCTION (no-leak rule). The names
    // deliberately mirror the Season 1 shapes; values are the calibrated
    // ones from the 2026-11-04 rules-crate simulations (Survive base 500
    // / hard 2,000 on 7x7, Corners 19x19 base + Perfect Frame 11x11
    // hard, BodyLength 50 is the true 7x7 maximum).
    // ------------------------------------------------------------------

    fn survive_box(release: Release) -> ChallengeDef {
        ChallengeDef {
            slug: "survive_box",
            name: "Survive the Box",
            description: "Survive 500 turns (base) or 2,000 turns (hard) of a 7x7 solo game.",
            reward: Some(ChallengeReward {
                head: Head::Antelope,
                tail: Some(Tail::Antelope),
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Survive 500",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 500 },
            },
            hard: Some(ChallengeTierDef {
                name: "Survive 2,000",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 2000 },
            }),
            release,
        }
    }

    fn corners(release: Release) -> ChallengeDef {
        ChallengeDef {
            slug: "corners",
            name: "Occupy 4 Corners",
            description: "Cover all four corners of a 19x19 board (base); fill the perfect frame on 11x11 (hard).",
            reward: Some(ChallengeReward {
                head: Head::Rose,
                tail: Some(Tail::Rose),
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Occupy 4 Corners",
                setup: SoloSetup { board: "19x19" },
                check: ChallengeCheck::OccupyCorners,
            },
            hard: Some(ChallengeTierDef {
                name: "Perfect Frame",
                setup: SoloSetup { board: "11x11" },
                check: ChallengeCheck::PerfectFrame,
            }),
            release,
        }
    }

    fn starter(release: Release) -> ChallengeDef {
        ChallengeDef {
            slug: "starter_avoid_walls",
            name: "Avoid Walls",
            description: "Survive 100 turns of a 7x7 solo game.",
            reward: None,
            set: Some("starter_ladder"),
            base: ChallengeTierDef {
                name: "Avoid Walls",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 100 },
            },
            hard: None,
            release,
        }
    }

    /// A runtime-constructible set matching the `starter()` fixture's
    /// "starter_ladder" tag, rewarding Head::Frog (not otherwise on the
    /// fixture pages, so leak needles don't collide).
    fn fixture_ladder_set(release: Release) -> SetDef {
        SetDef {
            slug: "starter_ladder",
            name: "Fixture Ladder",
            description: "Finish the fixture ladder.",
            members: Box::leak(
                vec![SetMember {
                    family: SetFamily::Challenge,
                    slug: "starter_avoid_walls",
                }]
                .into_boxed_slice(),
            ),
            reward: SetReward {
                head: Head::Frog,
                tail: None,
            },
            release,
            reveal_at: None,
        }
    }

    fn test_page_factory() -> PageFactory {
        PageFactory {
            flash: Flash {
                message: None,
                flash_type: None,
            },
            user: None,
            path: "/challenges".to_string(),
            base_url: "http://localhost:3000".to_string(),
            unread_count: None,
        }
    }
    async fn owned_snake(db: &sqlx::PgPool, owner: Uuid, name: &str) -> Uuid {
        crate::models::battlesnake::create_battlesnake(
            db,
            owner,
            crate::models::battlesnake::CreateBattlesnake {
                name: name.to_string(),
                url: format!("https://{name}.example"),
                visibility: crate::models::battlesnake::Visibility::Public,
                engine_region: Default::default(),
            },
        )
        .await
        .unwrap()
        .battlesnake_id
    }

    async fn response_body(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    // ------------------------------------------------------------------
    // Pure unit tests (no DB)
    // ------------------------------------------------------------------

    #[test]
    fn resolve_live_indistinguishable_before_release() {
        let now = Utc::now();
        let registry = [survive_box(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];
        // Unreleased and nonexistent are indistinguishable: both None.
        assert!(resolve_live(&registry, "survive_box", now).is_none());
        assert!(resolve_live(&registry, "not-a-slug", now).is_none());
    }

    #[test]
    fn resolve_live_finds_released() {
        let now = Utc::now();
        let registry = [survive_box(Release::scheduled(
            None,
            now - chrono::Duration::hours(1),
        ))];
        let def = resolve_live(&registry, "survive_box", now).expect("released def");
        assert_eq!(def.slug, "survive_box");
        // Exact, case-sensitive match.
        assert!(resolve_live(&registry, "Survive_Box", now).is_none());
        let live = [survive_box(Release::LIVE)];
        assert!(resolve_live(&live, "survive_box", now).is_some());
    }

    #[test]
    fn live_challenges_filters_by_release() {
        let now = Utc::now();
        let scheduled = corners(Release::scheduled(None, now + chrono::Duration::hours(1)));
        let registry = [survive_box(Release::LIVE), scheduled.clone()];
        let before = live_challenges(&registry, now);
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].slug, "survive_box");
        let after = live_challenges(&registry, now + chrono::Duration::hours(2));
        assert_eq!(after.len(), 2);
        // Empty registry -> empty listing.
        assert!(live_challenges(&[], now).is_empty());
    }

    #[test]
    fn tiers_differ_matrix() {
        assert!(!tiers_differ(&survive_box(Release::LIVE))); // same setup
        assert!(tiers_differ(&corners(Release::LIVE))); // 19x19 vs 11x11
        assert!(!tiers_differ(&starter(Release::LIVE))); // single tier
    }

    #[test]
    fn parse_tier_matrix() {
        let survive = survive_box(Release::LIVE);
        let single = starter(Release::LIVE);
        assert_eq!(parse_tier(&survive, None).unwrap(), ChallengeTier::Base);
        assert_eq!(
            parse_tier(&survive, Some("base")).unwrap(),
            ChallengeTier::Base
        );
        assert_eq!(
            parse_tier(&survive, Some("hard")).unwrap(),
            ChallengeTier::Hard
        );
        assert!(parse_tier(&single, Some("hard")).is_err());
        assert!(parse_tier(&survive, Some("nonsense")).is_err());
        assert!(parse_tier(&survive, Some("BASE")).is_err());
    }

    #[test]
    fn tier_rule_copy() {
        assert_eq!(
            tier_rule(&ChallengeCheck::SurviveTurns { turns: 500 }),
            "Survive 500 turns"
        );
        assert_eq!(
            tier_rule(&ChallengeCheck::BodyLength { length: 50 }),
            "Reach a body length of 50"
        );
        assert_eq!(
            tier_rule(&ChallengeCheck::OccupyCorners),
            "Cover all four corners of the board with your body"
        );
        assert_eq!(
            tier_rule(&ChallengeCheck::PerfectFrame),
            "Fill every edge cell of the board with your body"
        );
    }

    #[test]
    fn challenges_listing_body_released_and_hidden() {
        let now = Utc::now();
        let scheduled = corners(Release::scheduled(None, now + chrono::Duration::hours(1)));
        let registry = [survive_box(Release::LIVE), scheduled];
        let live = live_challenges(&registry, now);

        let guest = challenges_listing_body(&live, None, &[], now).into_string();
        assert!(guest.contains("Survive the Box"));
        // The scheduled def's name and slug never appear.
        assert!(!guest.contains("Occupy 4 Corners"));
        assert!(!guest.contains("corners"));
        // Guests see no Unlocked/Locked badges.
        assert!(!guest.contains("Unlocked"));
        assert!(!guest.contains("Locked"));

        // A cleared player sees Unlocked/Locked badges.
        let mut cleared: HashMap<String, HashSet<String>> = HashMap::new();
        cleared.insert(
            "survive_box".to_string(),
            HashSet::from(["base".to_string()]),
        );
        let player = challenges_listing_body(&live, Some(&cleared), &[], now).into_string();
        assert!(player.contains(r#"class="badge ok""#));
        assert!(player.contains("Unlocked"));
        assert!(player.contains("Locked"));
    }

    fn page_snake(id: Uuid, name: &str) -> Battlesnake {
        Battlesnake {
            battlesnake_id: id,
            user_id: Uuid::new_v4(),
            name: name.to_string(),
            url: format!("https://{name}.example"),
            visibility: crate::models::battlesnake::Visibility::Public,
            engine_region: Default::default(),
            color: "#00ff00".to_string(),
            head: "default".to_string(),
            tail: "default".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            retired_at: None,
        }
    }

    #[test]
    fn challenge_page_body_same_setup_single_start() {
        let def = survive_box(Release::LIVE);
        let snake_id = Uuid::new_v4();
        let snake = page_snake(snake_id, "snek-one");
        let cleared: HashSet<String> = HashSet::from(["base".to_string()]);
        let body =
            challenge_page_body(&def, &[snake], &cleared, true, &[], Utc::now()).into_string();

        // Exactly one Start run button; no tier picker (same setup).
        assert_eq!(body.matches("Start run").count(), 1);
        assert!(!body.contains(r#"name="tier""#));
        assert!(body.contains(r#"action="/challenges/survive_box/start""#));
        // Both tier rules render; per-tier status from clears.
        assert!(body.contains("Survive 500"));
        assert!(body.contains("Survive 2,000"));
        assert!(body.contains("Unlocked"));
        assert!(body.contains("Locked"));
        // The snake radio row carries the name and is the checked one.
        assert!(body.contains(&format!(r#"value="{}""#, snake_id)));
        assert!(body.contains("snek-one"));
        assert!(body.contains("checked"));
        // The whole row stays a label; the mask lives inside it as an inline span.
        assert!(body.contains(r#"<label class="ch-snake-row""#));
        assert!(body.contains(crate::components::secret_url::URL_MASK));
    }

    #[test]
    fn challenge_page_body_split_setup_has_tier_picker() {
        let def = corners(Release::LIVE);
        let snake = page_snake(Uuid::new_v4(), "snek-two");
        let cleared = HashSet::new();
        let body =
            challenge_page_body(&def, &[snake], &cleared, true, &[], Utc::now()).into_string();

        assert!(body.contains(r#"name="tier""#));
        assert!(body.contains(r#"value="base""#));
        assert!(body.contains(r#"value="hard""#));
        assert!(body.contains("19x19"));
        assert!(body.contains("11x11"));
        assert_eq!(body.matches("Start run").count(), 1);
    }

    #[test]
    fn challenge_page_body_guest() {
        let def = survive_box(Release::LIVE);
        let cleared = HashSet::new();
        let body = challenge_page_body(&def, &[], &cleared, false, &[], Utc::now()).into_string();

        // The challenge renders publicly with the sign-in CTA; no form.
        assert!(body.contains("Survive the Box"));
        assert!(body.contains("Survive 500 turns (base)"));
        assert!(body.contains(r#"href="/login?resume=true""#));
        assert!(body.contains("Sign in to start"));
        assert!(!body.contains("<form"));
        // No badges for guests.
        assert!(!body.contains("Unlocked"));
        assert!(!body.contains("Locked"));
    }

    #[test]
    fn challenge_page_body_no_snakes() {
        let def = survive_box(Release::LIVE);
        let cleared = HashSet::new();
        let body = challenge_page_body(&def, &[], &cleared, true, &[], Utc::now()).into_string();

        // A path to create one, not an error.
        assert!(body.contains("You don't have any battlesnakes yet."));
        assert!(body.contains(r#"href="/battlesnakes/new""#));
        assert!(body.contains("Create a Battlesnake"));
        assert!(!body.contains("<form"));
    }

    #[test]
    fn rate_limit_flash_wording() {
        // Singular only at exactly 1.
        assert!(rate_limit_flash(40, 10, Some(60)).contains("Try again in about 1 minute."));
        assert!(rate_limit_flash(40, 10, Some(61)).contains("Try again in about 2 minutes."));
        // Window fallback when the hint is unavailable.
        assert!(rate_limit_flash(40, 10, None).contains("Try again in about 10 minutes."));
        // Always names the shared budget.
        for seconds in [None, Some(60), Some(6000)] {
            let message = rate_limit_flash(40, 10, seconds);
            assert!(message.contains("max 40 games per 10 minutes"), "{message}");
        }
        // Clamped at 1 minimum.
        assert!(rate_limit_flash(40, 10, Some(0)).contains("Try again in about 1 minute."));
    }

    // ------------------------------------------------------------------
    // DB tests
    // ------------------------------------------------------------------

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn cleared_tiers_and_cleared_map_read_clears(db: sqlx::PgPool) {
        let user = create_user(&db, 9921001, false).await;
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier, earned_at) VALUES \
             ($1, 'survive_box', 'base', NOW()), ($1, 'survive_box', 'hard', NOW()), \
             ($1, 'starter_avoid_walls', 'base', NOW())",
        )
        .bind(user)
        .execute(&db)
        .await
        .unwrap();

        let tiers = cleared_tiers(&db, user, "survive_box").await.unwrap();
        assert_eq!(
            tiers,
            HashSet::from(["base".to_string(), "hard".to_string()])
        );
        let empty = cleared_tiers(&db, user, "corners").await.unwrap();
        assert!(empty.is_empty());

        let map = cleared_by_challenge(&db, user).await.unwrap();
        assert_eq!(
            map.get("survive_box"),
            Some(&HashSet::from(["base".to_string(), "hard".to_string()]))
        );
        assert_eq!(
            map.get("starter_avoid_walls"),
            Some(&HashSet::from(["base".to_string()]))
        );
        assert!(!map.contains_key("corners"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_creates_solo_game_with_tier_setup(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921002, false).await;
        let snake = owned_snake(&db, user, "challenge-solo").await;
        let registry = [survive_box(Release::LIVE)];

        let outcome = start_challenge_run(
            &state,
            user,
            &registry,
            Utc::now(),
            "survive_box",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();

        let StartOutcome::Created { game, tier } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(tier, ChallengeTier::Base);
        let game_id = game.game_id;

        // The game row: the tier's setup, solo type, waiting, owned.
        let (board_size, game_type, status, created_by, enqueued_at, created_at) =
            sqlx::query_as::<
                _,
                (
                    String,
                    String,
                    String,
                    Uuid,
                    Option<chrono::DateTime<Utc>>,
                    chrono::DateTime<Utc>,
                ),
            >(
                "SELECT board_size, game_type, status, created_by_user_id, enqueued_at, created_at \
                 FROM games WHERE game_id = $1",
            )
            .bind(game_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(board_size, "7x7");
        // games.game_type stores display strings ('Solo') — bind the
        // enum's display string, never a lowercase literal.
        assert_eq!(game_type, GameType::Solo.as_str());
        assert_eq!(status, "waiting");
        assert_eq!(created_by, user);
        assert!(enqueued_at.is_some());
        // Release-earnable: created_at passes the release gate.
        assert!(registry[0].release.earnable_by(created_at));

        // Exactly one participant row.
        let participants: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM game_battlesnakes WHERE game_id = $1 AND battlesnake_id = $2",
        )
        .bind(game_id)
        .bind(snake)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(participants, 1);

        // The runner job was enqueued for this game.
        let jobs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE name = 'GameRunnerJob' AND payload->>'game_id' = $1",
        )
        .bind(game_id.to_string())
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(jobs, 1);

        // The start charged the shared budget with the web label.
        let attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM game_creation_attempts WHERE user_id = $1 AND source = 'web'",
        )
        .bind(user)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(attempts, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_uses_hard_tier_board_when_split(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921003, false).await;
        let snake = owned_snake(&db, user, "challenge-hard").await;
        let registry = [corners(Release::LIVE)];
        let now = Utc::now();

        let hard = start_challenge_run(
            &state,
            user,
            &registry,
            now,
            "corners",
            Some("hard"),
            snake,
            "web",
        )
        .await
        .unwrap();
        let StartOutcome::Created { game, tier } = hard else {
            panic!("expected Created, got {hard:?}");
        };
        assert_eq!(tier, ChallengeTier::Hard);
        let board: String = sqlx::query_scalar("SELECT board_size FROM games WHERE game_id = $1")
            .bind(game.game_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(board, "11x11");

        let base = start_challenge_run(
            &state,
            user,
            &registry,
            now,
            "corners",
            Some("base"),
            snake,
            "web",
        )
        .await
        .unwrap();
        let StartOutcome::Created { game, .. } = base else {
            panic!("expected Created, got {base:?}");
        };
        let board: String = sqlx::query_scalar("SELECT board_size FROM games WHERE game_id = $1")
            .bind(game.game_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(board, "19x19");
    }

    /// Seed staggered in-window attempts: one at -8 min, `recent` at -2 min,
    /// mixed sources (the budget is shared per account across sources).
    async fn seed_attempts(db: &PgPool, user: Uuid, recent: i64) {
        let mut plan = vec![(8i64, "api")];
        for index in 0..recent {
            plan.push((2i64, if index % 2 == 0 { "web" } else { "api" }));
        }
        for (minutes_ago, source) in plan {
            sqlx::query(
                "INSERT INTO game_creation_attempts (user_id, source, attempted_at) \
                 VALUES ($1, $2, NOW() - ($3 * INTERVAL '1 minute'))",
            )
            .bind(user)
            .bind(source)
            .bind(minutes_ago)
            .execute(db)
            .await
            .unwrap();
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_rate_limited_shared_budget_and_precise_hint(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921004, false).await;
        let snake = owned_snake(&db, user, "challenge-limited").await;
        let registry = [survive_box(Release::LIVE)];

        // 40 seeded (one at -8 min, 39 at -2 min, mixed sources); the
        // engine's own record makes 41 against the 40-per-10-min budget.
        seed_attempts(&db, user, 39).await;

        let outcome = start_challenge_run(
            &state,
            user,
            &registry,
            Utc::now(),
            "survive_box",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();
        let StartOutcome::RateLimited {
            limit,
            window_minutes,
            retry_seconds,
        } = outcome
        else {
            panic!("expected RateLimited, got {outcome:?}");
        };
        assert_eq!(limit, 40);
        assert_eq!(window_minutes, 10);
        // The binding attempt is the second-oldest (-2 min): expiry ~8 min
        // away. A MIN(attempted_at) hint (~2 min) fails this assertion.
        let retry = retry_seconds.expect("precise retry hint");
        assert!((7 * 60..=9 * 60).contains(&retry), "retry_seconds={retry}");

        // No game was created; the attempt count is now 41.
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 0);
        let attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM game_creation_attempts WHERE user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(attempts, 41);
    }

    /// PR review round 2: pin the limit boundary from the allowed side.
    /// The refusal test above seeds 40 and proves the 41st is refused;
    /// the success test starts from an empty budget. Neither proves a
    /// player with 39 in-window attempts can create the 40th game —
    /// flipping the engine's guard from `attempts > limit` to
    /// `attempts >= limit` would silently cut the live 40-game
    /// allowance to 39 and leave both green. This test fails instead.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_succeeds_on_the_last_allowed_attempt(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921014, false).await;
        let snake = owned_snake(&db, user, "challenge-boundary").await;
        let registry = [survive_box(Release::LIVE)];

        // 39 seeded (one at -8 min, 38 at -2 min, mixed sources); the
        // engine's own record makes exactly 40 = the limit.
        seed_attempts(&db, user, 38).await;

        let outcome = start_challenge_run(
            &state,
            user,
            &registry,
            Utc::now(),
            "survive_box",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, StartOutcome::Created { .. }),
            "the 40th attempt is the last allowed one, got {outcome:?}"
        );

        // The 40th game exists, and the budget is exactly full.
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 1);
        let attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM game_creation_attempts WHERE user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(attempts, 40);

        // The 41st start is refused: the boundary is inclusive.
        let next = start_challenge_run(
            &state,
            user,
            &registry,
            Utc::now(),
            "survive_box",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();
        assert!(
            matches!(next, StartOutcome::RateLimited { .. }),
            "the 41st attempt must be refused, got {next:?}"
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_snake_unavailable_for_foreign_public_snake(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let owner = create_user(&db, 9921005, false).await;
        let other = create_user(&db, 9921006, false).await;
        // The foreign snake is PUBLIC: the eligibility lock alone would
        // accept it — this test proves the ownership gate rejects it.
        let foreign = owned_snake(&db, other, "foreign-public").await;
        let registry = [survive_box(Release::LIVE)];

        let outcome = start_challenge_run(
            &state,
            owner,
            &registry,
            Utc::now(),
            "survive_box",
            None,
            foreign,
            "web",
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, StartOutcome::SnakeUnavailable),
            "{outcome:?}"
        );

        // No game — but the rate-limit attempt WAS recorded (the gate
        // runs after the record).
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(owner)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 0);
        let attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM game_creation_attempts WHERE user_id = $1")
                .bind(owner)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(attempts, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_snake_unavailable_for_retired_owned_snake(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921007, false).await;
        let snake = owned_snake(&db, user, "retired-owned").await;
        sqlx::query("UPDATE battlesnakes SET retired_at = NOW() WHERE battlesnake_id = $1")
            .bind(snake)
            .execute(&db)
            .await
            .unwrap();
        let registry = [survive_box(Release::LIVE)];

        // Passes belongs_to_user (no retired_at check), then the
        // eligibility lock rejects it — fail-closed.
        let outcome = start_challenge_run(
            &state,
            user,
            &registry,
            Utc::now(),
            "survive_box",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, StartOutcome::SnakeUnavailable),
            "{outcome:?}"
        );
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 0);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_not_found_before_release_and_after_no_resurrection(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921008, false).await;
        let snake = owned_snake(&db, user, "challenge-release").await;
        let now = Utc::now();
        let registry = [survive_box(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];

        // Before release: NotFound, and the attempt is recorded (slug
        // probing burns the prober's own budget).
        let outcome = start_challenge_run(
            &state,
            user,
            &registry,
            now,
            "survive_box",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();
        assert!(matches!(outcome, StartOutcome::NotFound), "{outcome:?}");
        let attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM game_creation_attempts WHERE user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(attempts, 1);
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(user)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 0);

        // An unknown slug gets the identical outcome.
        let outcome = start_challenge_run(
            &state,
            user,
            &registry,
            now,
            "not-a-slug",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();
        assert!(matches!(outcome, StartOutcome::NotFound), "{outcome:?}");

        // After release: the same start creates the game.
        let after = now + chrono::Duration::hours(2);
        let outcome = start_challenge_run(
            &state,
            user,
            &registry,
            after,
            "survive_box",
            None,
            snake,
            "web",
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, StartOutcome::Created { .. }),
            "{outcome:?}"
        );
    }

    // ------------------------------------------------------------------
    // Response-function tests (per-surface before/after)
    // ------------------------------------------------------------------

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn listing_response_before_and_after_release(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921009, false).await;
        let now = Utc::now();
        let scheduled = [survive_box(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];

        // Before release: 404, byte-equal to the not-a-slug case.
        let before = listing_response(&state, None, &scheduled, &[], now, test_page_factory())
            .await
            .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND);
        let before_body = response_body(before).await;

        let probe = listing_response(&state, None, &[], &[], now, test_page_factory())
            .await
            .unwrap();
        assert_eq!(probe.status(), StatusCode::NOT_FOUND);
        let probe_body = response_body(probe).await;
        assert_eq!(before_body, probe_body);

        // After release: 200 with the def's name; the scheduled name
        // (from a second, still-scheduled def) stays absent.
        let released = [
            survive_box(Release::scheduled(None, now - chrono::Duration::hours(1))),
            corners(Release::scheduled(None, now + chrono::Duration::hours(1))),
        ];
        let user_model = crate::models::user::get_user_by_id(&state.db, user)
            .await
            .unwrap()
            .expect("user");
        let after = listing_response(
            &state,
            Some(user_model),
            &released,
            &[],
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(after.status(), StatusCode::OK);
        let after_body = response_body(after).await;
        assert!(after_body.contains("Survive the Box"));
        assert!(!after_body.contains("Occupy 4 Corners"));

        // PR review round 2: per-tier status must flow through the
        // response function, not just the pure renderer (the round-1 pin
        // calls challenges_listing_body directly). A signed-in player
        // with no clears sees a Locked badge per tier on the real page.
        assert_eq!(
            after_body
                .matches(r#"<span class="badge">Locked</span>"#)
                .count(),
            2,
            "signed-in no-clears listing should show a Locked badge per tier: {after_body}"
        );

        // Seed a base clear: the listing must show Base Unlocked / Hard
        // Locked from challenge_clears (requirement 6 wiring).
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier, earned_at) \
             VALUES ($1, 'survive_box', 'base', NOW())",
        )
        .bind(user)
        .execute(&db)
        .await
        .unwrap();
        let user_model = crate::models::user::get_user_by_id(&state.db, user)
            .await
            .unwrap()
            .expect("user");
        let cleared = listing_response(
            &state,
            Some(user_model),
            &released,
            &[],
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(cleared.status(), StatusCode::OK);
        let cleared_body = response_body(cleared).await;
        assert_eq!(
            cleared_body
                .matches(
                    r#"<span class="ch-tier-label">Base</span><span class="badge ok">Unlocked</span>"#
                )
                .count(),
            1,
            "cleared base tier should show Base Unlocked: {cleared_body}"
        );
        assert_eq!(
            cleared_body
                .matches(
                    r#"<span class="ch-tier-label">Hard</span><span class="badge">Locked</span>"#
                )
                .count(),
            1,
            "uncleared hard tier should show Hard Locked: {cleared_body}"
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn challenge_page_response_before_and_after_release(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let session_id =
            crate::routes::test_support::create_user_session(&state.db, 9921010, false).await;
        let (session, user) = crate::models::session::get_session_with_user(&state.db, session_id)
            .await
            .unwrap()
            .expect("session");
        let user = user.expect("signed in");
        let snake = owned_snake(&state.db, user.user_id, "challenge-page").await;
        let now = Utc::now();
        let registry = [survive_box(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];

        // Before release: 404, byte-equal to the not-found case.
        let before = challenge_page_response(
            &state,
            &session,
            Some(user.clone()),
            &registry,
            &[],
            now,
            "survive_box",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND);
        let before_body = response_body(before).await;
        let probe = challenge_page_response(
            &state,
            &session,
            Some(user.clone()),
            &registry,
            &[],
            now,
            "not-a-slug",
            test_page_factory(),
        )
        .await
        .unwrap();
        let probe_body = response_body(probe).await;
        assert_eq!(before_body, probe_body);

        // After release, signed in: the start form is present with the
        // snake radio; same-setup challenges have no tier input.
        let released = [survive_box(Release::LIVE)];
        let page = challenge_page_response(
            &state,
            &session,
            Some(user.clone()),
            &released,
            &[],
            now,
            "survive_box",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let body = response_body(page).await;
        assert!(body.contains("Survive the Box"));
        assert!(body.contains("Start run"));
        assert!(!body.contains(r#"name="tier""#));
        assert!(body.contains(&format!(r#"value="{}""#, snake)));

        // PR review round 2: per-tier status must flow through the
        // response function, not just the pure renderer (the body tests
        // call challenge_page_body directly). No clears yet — both
        // tiers show Locked on the real page.
        assert_eq!(
            body.matches(r#"<span class="badge">Locked</span>"#).count(),
            2,
            "signed-in no-clears page should show a Locked badge per tier: {body}"
        );

        // Seed a base clear: the run page must show the base tier
        // Unlocked and the hard tier Locked from challenge_clears
        // (requirement 6 wiring).
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier, earned_at) \
             VALUES ($1, 'survive_box', 'base', NOW())",
        )
        .bind(user.user_id)
        .execute(&state.db)
        .await
        .unwrap();
        let cleared_page = challenge_page_response(
            &state,
            &session,
            Some(user.clone()),
            &released,
            &[],
            now,
            "survive_box",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(cleared_page.status(), StatusCode::OK);
        let cleared_body = response_body(cleared_page).await;
        assert!(
            cleared_body.contains(
                r#"<span class="ch-tier-name">Survive 500</span><span class="ch-board">7x7</span><span class="badge ok">Unlocked</span>"#
            ),
            "cleared base tier should be Unlocked: {cleared_body}"
        );
        assert!(
            cleared_body.contains(
                r#"<span class="ch-tier-name">Survive 2,000</span><span class="ch-board">7x7</span><span class="badge">Locked</span>"#
            ),
            "uncleared hard tier should be Locked: {cleared_body}"
        );

        // Guest (a session row with user_id = NULL): 200 with the
        // sign-in CTA, and the session row stores the canonical
        // post-login redirect.
        let guest_session_id: Uuid =
            sqlx::query_scalar("INSERT INTO sessions (user_id) VALUES (NULL) RETURNING session_id")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let (guest_session, guest_user) =
            crate::models::session::get_session_with_user(&state.db, guest_session_id)
                .await
                .unwrap()
                .expect("guest session");
        assert!(guest_user.is_none());
        let guest_page = challenge_page_response(
            &state,
            &guest_session,
            None,
            &released,
            &[],
            now,
            "survive_box",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(guest_page.status(), StatusCode::OK);
        let guest_body = response_body(guest_page).await;
        assert!(guest_body.contains(r#"href="/login?resume=true""#));
        let redirect: Option<String> =
            sqlx::query_scalar("SELECT post_login_redirect FROM sessions WHERE session_id = $1")
                .bind(guest_session_id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(redirect.as_deref(), Some("/challenges/survive_box"));
    }

    /// DEV-2841 wiring proof through `listing_response`: the set line
    /// gates on the SET's release, not the member challenge's — both
    /// viewer states.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn listing_response_set_line_gates_on_set_release(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let user = create_user(&db, 9921021, false).await;
        let now = Utc::now();
        let registry = [starter(Release::LIVE)];

        // Before the set's release (challenge live, set scheduled):
        // 200 with the challenge, but no line, reward name, or art URL.
        let scheduled = [fixture_ladder_set(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];
        let guest = listing_response(
            &state,
            None,
            &registry,
            &scheduled,
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(guest.status(), StatusCode::OK);
        let guest_body = response_body(guest).await;
        assert!(guest_body.contains("Avoid Walls"), "{guest_body}");
        let user_model = crate::models::user::get_user_by_id(&state.db, user)
            .await
            .unwrap()
            .expect("user");
        let player = listing_response(
            &state,
            Some(user_model),
            &registry,
            &scheduled,
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(player.status(), StatusCode::OK);
        let player_body = response_body(player).await;
        for body in [&guest_body, &player_body] {
            assert!(!body.contains("Part of the Fixture Ladder"), "{body}");
            assert!(!body.contains("Frog"), "{body}");
            assert!(!body.contains("media.battlesnake.com"));
            assert!(
                !body.contains("/media/customizations/heads/frog.svg"),
                "{body}"
            );
        }

        // After the set's release: both viewers get the line and art.
        let released = [fixture_ladder_set(Release::LIVE)];
        let guest = listing_response(&state, None, &registry, &released, now, test_page_factory())
            .await
            .unwrap();
        assert_eq!(guest.status(), StatusCode::OK);
        let guest_body = response_body(guest).await;
        assert!(
            guest_body.contains("Part of the Fixture Ladder"),
            "{guest_body}"
        );
        assert!(!guest_body.contains("media.battlesnake.com"));
        assert!(
            guest_body.contains("/media/customizations/heads/frog.svg"),
            "{guest_body}"
        );
        let user_model = crate::models::user::get_user_by_id(&state.db, user)
            .await
            .unwrap()
            .expect("user");
        let player = listing_response(
            &state,
            Some(user_model),
            &registry,
            &released,
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(player.status(), StatusCode::OK);
        let player_body = response_body(player).await;
        assert!(
            player_body.contains("Part of the Fixture Ladder"),
            "{player_body}"
        );
        assert!(!player_body.contains("media.battlesnake.com"));
        assert!(
            player_body.contains("/media/customizations/heads/frog.svg"),
            "{player_body}"
        );
    }

    /// DEV-2841 wiring proof through `challenge_page_response`: the run
    /// page's set line gates on the SET's release — both viewer states,
    /// and the guest post-login redirect is untouched.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn challenge_page_response_set_line_gates_on_set_release(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let session_id =
            crate::routes::test_support::create_user_session(&state.db, 9921022, false).await;
        let (session, user) = crate::models::session::get_session_with_user(&state.db, session_id)
            .await
            .unwrap()
            .expect("session");
        let user = user.expect("signed in");
        let now = Utc::now();
        let registry = [starter(Release::LIVE)];

        // A guest session row (user_id = NULL).
        let guest_session_id: Uuid =
            sqlx::query_scalar("INSERT INTO sessions (user_id) VALUES (NULL) RETURNING session_id")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let (guest_session, guest_user) =
            crate::models::session::get_session_with_user(&state.db, guest_session_id)
                .await
                .unwrap()
                .expect("guest session");
        assert!(guest_user.is_none());

        // Before the set's release (challenge live, set scheduled): 200
        // with the tiers and (guest) the sign-in CTA, but no line,
        // reward name, or art URL — both viewer states.
        let scheduled = [fixture_ladder_set(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];
        let page = challenge_page_response(
            &state,
            &session,
            Some(user.clone()),
            &registry,
            &scheduled,
            now,
            "starter_avoid_walls",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let body = response_body(page).await;
        assert!(body.contains("Tiers"), "{body}");
        let guest_page = challenge_page_response(
            &state,
            &guest_session,
            None,
            &registry,
            &scheduled,
            now,
            "starter_avoid_walls",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(guest_page.status(), StatusCode::OK);
        let guest_body = response_body(guest_page).await;
        assert!(
            guest_body.contains(r#"href="/login?resume=true""#),
            "{guest_body}"
        );
        for body in [&body, &guest_body] {
            assert!(!body.contains("Part of the Fixture Ladder"), "{body}");
            assert!(!body.contains("Frog"), "{body}");
            assert!(!body.contains("media.battlesnake.com"));
            assert!(
                !body.contains("/media/customizations/heads/frog.svg"),
                "{body}"
            );
        }

        // After the set's release: the line and the art — both viewer
        // states.
        let released = [fixture_ladder_set(Release::LIVE)];
        let page = challenge_page_response(
            &state,
            &session,
            Some(user.clone()),
            &registry,
            &released,
            now,
            "starter_avoid_walls",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let body = response_body(page).await;
        assert!(body.contains("Part of the Fixture Ladder"), "{body}");
        assert!(!body.contains("media.battlesnake.com"));
        assert!(
            body.contains("/media/customizations/heads/frog.svg"),
            "{body}"
        );
        let guest_page = challenge_page_response(
            &state,
            &guest_session,
            None,
            &registry,
            &released,
            now,
            "starter_avoid_walls",
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(guest_page.status(), StatusCode::OK);
        let guest_body = response_body(guest_page).await;
        assert!(
            guest_body.contains("Part of the Fixture Ladder"),
            "{guest_body}"
        );
        assert!(!guest_body.contains("media.battlesnake.com"));
        assert!(
            guest_body.contains("/media/customizations/heads/frog.svg"),
            "{guest_body}"
        );

        // The guest post-login redirect is stored as before (existing
        // behavior, unchanged by the set block).
        let redirect: Option<String> =
            sqlx::query_scalar("SELECT post_login_redirect FROM sessions WHERE session_id = $1")
                .bind(guest_session_id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(redirect.as_deref(), Some("/challenges/starter_avoid_walls"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn challenge_start_surfaces_require_email_verification(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let session_id =
            crate::routes::test_support::create_native_user_session(&db, "challenge-unverified")
                .await;
        let (session, user) = crate::models::session::get_session_with_user(&db, session_id)
            .await
            .unwrap()
            .unwrap();
        let user = user.unwrap();
        let snake = owned_snake(&db, user.user_id, "claimed-challenge-snake").await;
        let registry = [survive_box(Release::LIVE)];
        let now = Utc::now();
        let auth = crate::routes::auth::ApiAuth::session(user.clone());
        let request =
            || crate::routes::api::challenges::ChallengeStartRequest { snake, tier: None };
        // A successful GitHub control leaves real game/job rows to protect.
        let github_id = create_user(&db, 2911002, false).await;
        let github_snake = owned_snake(&db, github_id, "github-challenge-snake").await;
        let outcome = start_challenge_run(
            &state,
            github_id,
            &registry,
            now,
            "survive_box",
            None,
            github_snake,
            "api",
        )
        .await
        .unwrap();
        assert!(matches!(outcome, StartOutcome::Created { .. }));
        let before_games = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM games")
            .fetch_one(&db)
            .await
            .unwrap();
        let before_jobs = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!((before_games, before_jobs), (1, 1));
        let response = start_response(
            &state,
            &user,
            &session,
            &registry,
            now,
            "survive_box",
            StartChallengeForm { snake, tier: None },
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/challenges/survive_box"
        );
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(session_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(flash, "Verify your email address before creating games.");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM games")
                .fetch_one(&db)
                .await
                .unwrap(),
            before_games
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs")
                .fetch_one(&db)
                .await
                .unwrap(),
            before_jobs
        );
        let error = crate::routes::api::challenges::start_challenge_response(
            &state,
            &auth,
            &registry,
            now,
            "survive_box",
            request(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            (
                StatusCode::FORBIDDEN,
                "Verify your email address before creating games.".to_string()
            )
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM games")
                .fetch_one(&db)
                .await
                .unwrap(),
            before_games
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs")
                .fetch_one(&db)
                .await
                .unwrap(),
            before_jobs
        );
        sqlx::query(
            "UPDATE users SET notification_email = 'challenge@example.com' WHERE user_id = $1",
        )
        .bind(user.user_id)
        .execute(&db)
        .await
        .unwrap();
        let response = crate::routes::api::challenges::start_challenge_response(
            &state,
            &auth,
            &registry,
            now,
            "survive_box",
            request(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body: serde_json::Value = serde_json::from_str(&response_body(response).await).unwrap();
        assert_eq!(body["challenge"], "survive_box");
        let game_id = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
        assert!(game::get_game_by_id(&db, game_id).await.unwrap().is_some());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM games")
                .fetch_one(&db)
                .await
                .unwrap(),
            before_games + 1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs")
                .fetch_one(&db)
                .await
                .unwrap(),
            before_jobs + 1
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_response_redirects_to_the_live_game(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let session_id =
            crate::routes::test_support::create_user_session(&state.db, 9921011, false).await;
        let (session, user) = crate::models::session::get_session_with_user(&state.db, session_id)
            .await
            .unwrap()
            .expect("session");
        let user = user.expect("signed in");
        let snake = owned_snake(&state.db, user.user_id, "challenge-redirect").await;
        let registry = [survive_box(Release::LIVE)];
        let now = Utc::now();

        let response = start_response(
            &state,
            &user,
            &session,
            &registry,
            now,
            "survive_box",
            StartChallengeForm { snake, tier: None },
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .expect("Location header")
            .to_string();
        let game_id: Uuid = location
            .strip_prefix("/games/")
            .and_then(|id| id.parse().ok())
            .expect("game id in Location");
        let (board_size, game_type): (String, String) =
            sqlx::query_as("SELECT board_size, game_type FROM games WHERE game_id = $1")
                .bind(game_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(board_size, "7x7");
        assert_eq!(game_type, GameType::Solo.as_str());

        // Before release: 404 with the branded body, no games row.
        let scheduled = [survive_box(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];
        let refused = start_response(
            &state,
            &user,
            &session,
            &scheduled,
            now,
            "survive_box",
            StartChallengeForm { snake, tier: None },
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(refused.status(), StatusCode::NOT_FOUND);
        let refused_body = response_body(refused).await;
        assert!(refused_body.contains("404 — Page not found"));
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(user.user_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 1, "only the released-start game exists");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn start_response_flash_mappings(db: PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let session_id =
            crate::routes::test_support::create_user_session(&state.db, 9921012, false).await;
        let (session, user) = crate::models::session::get_session_with_user(&state.db, session_id)
            .await
            .unwrap()
            .expect("session");
        let user = user.expect("signed in");
        let snake = owned_snake(&state.db, user.user_id, "challenge-flash").await;
        let foreign_owner = create_user(&db, 9921013, false).await;
        let foreign = owned_snake(&db, foreign_owner, "foreign-flash").await;
        let registry = [survive_box(Release::LIVE)];
        let now = Utc::now();

        // (a) Rate limited: 303 back with the error flash.
        seed_attempts(&db, user.user_id, 39).await;
        let rate = start_response(
            &state,
            &user,
            &session,
            &registry,
            now,
            "survive_box",
            StartChallengeForm { snake, tier: None },
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(rate.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            rate.headers().get(header::LOCATION).unwrap(),
            "/challenges/survive_box"
        );
        let (flash_message, flash_type): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT flash_message, flash_type FROM sessions WHERE session_id = $1")
                .bind(session_id)
                .fetch_one(&db)
                .await
                .unwrap();
        let flash_message = flash_message.expect("flash");
        assert!(
            flash_message.contains("creating games too fast"),
            "{flash_message}"
        );
        assert!(
            flash_message.contains("Try again in about"),
            "{flash_message}"
        );
        assert_eq!(flash_type.as_deref(), Some("error"));

        // (b) Invalid tier: 303 back with the warning flash.
        sqlx::query(
            "UPDATE sessions SET flash_message = NULL, flash_type = NULL WHERE session_id = $1",
        )
        .bind(session_id)
        .execute(&db)
        .await
        .unwrap();
        // The rate-limit window is still full from (a) — clear it so the
        // later cases exercise their own outcomes, not the rate limit.
        sqlx::query("DELETE FROM game_creation_attempts WHERE user_id = $1")
            .bind(user.user_id)
            .execute(&db)
            .await
            .unwrap();
        let invalid = start_response(
            &state,
            &user,
            &session,
            &registry,
            now,
            "survive_box",
            StartChallengeForm {
                snake,
                tier: Some("nonsense".to_string()),
            },
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(invalid.status(), StatusCode::SEE_OTHER);
        let (flash_message, flash_type): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT flash_message, flash_type FROM sessions WHERE session_id = $1")
                .bind(session_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            flash_message.as_deref(),
            Some("Pick a valid tier to start.")
        );
        assert_eq!(flash_type.as_deref(), Some("warning"));

        // (c) A foreign public snake: 303 back with the unavailable flash.
        sqlx::query(
            "UPDATE sessions SET flash_message = NULL, flash_type = NULL WHERE session_id = $1",
        )
        .bind(session_id)
        .execute(&db)
        .await
        .unwrap();
        let unavailable = start_response(
            &state,
            &user,
            &session,
            &registry,
            now,
            "survive_box",
            StartChallengeForm {
                snake: foreign,
                tier: None,
            },
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(unavailable.status(), StatusCode::SEE_OTHER);
        let (flash_message, flash_type): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT flash_message, flash_type FROM sessions WHERE session_id = $1")
                .bind(session_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            flash_message.as_deref(),
            Some("That battlesnake is no longer available. Pick another one and try again.")
        );
        assert_eq!(flash_type.as_deref(), Some("warning"));

        // No game was ever created by any of the three refused starts.
        let games: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE created_by_user_id = $1")
                .bind(user.user_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(games, 0);
    }

    /// PR review pin (round 1): the listing's per-tier status is for every
    /// signed-in player (DD 8/10: "per-tier Unlocked/Locked badges for the
    /// signed-in player"; only guests see none). A signed-in player who has
    /// cleared nothing — `cleared` is `Some(empty map)` — must see "Locked"
    /// for each tier, exactly as the run page shows them, not no badges.
    #[test]
    fn listing_shows_locked_badges_for_signed_in_player_with_no_clears() {
        let registry = [survive_box(Release::LIVE)];
        let live = live_challenges(&registry, Utc::now());
        let no_clears: HashMap<String, HashSet<String>> = HashMap::new();
        let body = challenges_listing_body(&live, Some(&no_clears), &[], Utc::now()).into_string();
        assert_eq!(
            body.matches(r#"<span class="badge">Locked</span>"#).count(),
            2,
            "signed-in player with no clears should see a Locked badge per tier: {body}"
        );
    }

    // ------------------------------------------------------------------
    // DEV-2841: the set-reward line
    // ------------------------------------------------------------------

    #[test]
    fn set_reward_line_copy() {
        // Head only, three members — the exact copy.
        let set = SetDef {
            slug: "fixture_ladder",
            name: "Fixture Ladder",
            description: "Finish the fixture ladder.",
            members: Box::leak(
                vec![
                    SetMember {
                        family: SetFamily::Challenge,
                        slug: "starter_avoid_walls",
                    },
                    SetMember {
                        family: SetFamily::Challenge,
                        slug: "starter_avoid_yourself",
                    },
                    SetMember {
                        family: SetFamily::Challenge,
                        slug: "starter_find_food",
                    },
                ]
                .into_boxed_slice(),
            ),
            reward: SetReward {
                head: Head::Frog,
                tail: None,
            },
            release: Release::LIVE,
            reveal_at: None,
        };
        let head_only = set_reward_line(&set);
        assert_eq!(
            head_only,
            "Part of the Fixture Ladder: finish all 3 to unlock the Frog head."
        );

        // Head + tail variant.
        let set = SetDef {
            reward: SetReward {
                head: Head::Frog,
                tail: Some(Tail::Antelope),
            },
            ..set
        };
        let head_and_tail = set_reward_line(&set);
        assert_eq!(
            head_and_tail,
            "Part of the Fixture Ladder: finish all 3 to unlock the Frog head and the Antelope tail."
        );

        // Copy rules: Unlocked/Locked and Battlesnake vocabulary only —
        // never Free, Paid, Owned, or Arena.
        for text in [head_only, head_and_tail] {
            for banned in ["Free", "Paid", "Owned", "Arena"] {
                assert!(
                    !text.contains(banned),
                    "{text} contains banned word {banned}"
                );
            }
        }
    }

    #[test]
    fn live_set_for_gate() {
        let now = Utc::now();
        // Untagged def: None even with a live set present.
        let untagged = survive_box(Release::LIVE);
        assert!(live_set_for(&untagged, &[fixture_ladder_set(Release::LIVE)], now).is_none());

        // Tagged def, but no set with that slug in `sets` (neither an
        // empty registry nor a differently-slugged set matches).
        let tagged = starter(Release::LIVE);
        assert!(live_set_for(&tagged, &[], now).is_none());
        let other = SetDef {
            slug: "other_set",
            name: "Other Set",
            ..fixture_ladder_set(Release::LIVE)
        };
        assert!(live_set_for(&tagged, &[other], now).is_none());

        // Tagged def, set scheduled in the future (the "reward releases
        // after its members" shape): the set gates the line, not the
        // (already-live) member challenge.
        let future = fixture_ladder_set(Release::scheduled(None, now + chrono::Duration::hours(1)));
        assert!(live_set_for(&tagged, &[future], now).is_none());

        // Live set: Some, carrying the matching slug.
        let binding = [fixture_ladder_set(Release::LIVE)];
        let found = live_set_for(&tagged, &binding, now).expect("live set");
        assert_eq!(found.slug, "starter_ladder");
    }

    #[test]
    fn challenges_listing_body_set_line_before_and_after_set_release() {
        let now = Utc::now();
        let registry = [starter(Release::LIVE), survive_box(Release::LIVE)];
        let live = live_challenges(&registry, now);
        // The challenge is live, but the set's reward is NOT (scheduled
        // an hour out) — the "reward releases after its members" shape.
        let scheduled = [fixture_ladder_set(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];

        // Before the set's release: the line, the reward name, its
        // slug, and its art URL appear nowhere — guest and signed-in
        // bodies alike.
        let guest = challenges_listing_body(&live, None, &scheduled, now).into_string();
        let no_clears: HashMap<String, HashSet<String>> = HashMap::new();
        let player =
            challenges_listing_body(&live, Some(&no_clears), &scheduled, now).into_string();
        for body in [&guest, &player] {
            assert!(!body.contains("Part of the Fixture Ladder"), "{body}");
            assert!(!body.contains("Fixture Ladder"), "{body}");
            assert!(!body.contains("Frog"), "{body}");
            assert!(!body.contains("frog"), "{body}");
            assert!(!body.contains("media.battlesnake.com"));
            assert!(
                !body.contains("/media/customizations/heads/frog.svg"),
                "{body}"
            );
        }
        // Own-reward control: the survive_box card still renders its
        // rewards exactly as today.
        assert!(guest.contains("ch-rewards"));
        assert!(!guest.contains("media.battlesnake.com"));
        assert!(guest.contains("/media/customizations/heads/antelope.svg"));
        assert!(guest.contains("/media/customizations/tails/antelope.svg"));

        // After the set's release (same `now`, live set): the line, the
        // reward name, and the art URL appear for both viewers.
        let released = [fixture_ladder_set(Release::LIVE)];
        let guest_after = challenges_listing_body(&live, None, &released, now).into_string();
        let player_after =
            challenges_listing_body(&live, Some(&no_clears), &released, now).into_string();
        for body in [&guest_after, &player_after] {
            assert!(
                body.contains("Part of the Fixture Ladder: finish all 1 to unlock the Frog head."),
                "{body}"
            );
            assert!(!body.contains("media.battlesnake.com"));
            assert!(
                body.contains("/media/customizations/heads/frog.svg"),
                "{body}"
            );
        }
        // The set block doesn't disturb the badges block: the
        // signed-in body still shows its Locked badges.
        assert!(player_after.contains("Locked"), "{player_after}");
    }

    #[test]
    fn challenge_page_body_set_line_before_and_after_set_release() {
        let now = Utc::now();
        let def = starter(Release::LIVE);
        // Challenge live, set's reward NOT: nothing leaks.
        let scheduled = [fixture_ladder_set(Release::scheduled(
            None,
            now + chrono::Duration::hours(1),
        ))];

        // Before the set's release — guest and signed-in alike: no
        // line, no reward name, no art URL; the tiers and (guest) the
        // sign-in CTA still render.
        let guest =
            challenge_page_body(&def, &[], &HashSet::new(), false, &scheduled, now).into_string();
        let snake = page_snake(Uuid::new_v4(), "set-line-snake");
        let player = challenge_page_body(&def, &[snake], &HashSet::new(), true, &scheduled, now)
            .into_string();
        for body in [&guest, &player] {
            assert!(!body.contains("Part of the Fixture Ladder"), "{body}");
            assert!(!body.contains("Frog"), "{body}");
            assert!(!body.contains("frog"), "{body}");
            assert!(!body.contains("media.battlesnake.com"));
            assert!(
                !body.contains("/media/customizations/heads/frog.svg"),
                "{body}"
            );
        }
        assert!(guest.contains("Tiers"), "{guest}");
        assert!(guest.contains(r#"href="/login?resume=true""#), "{guest}");
        assert!(player.contains("Tiers"), "{player}");

        // After the set's release: the line, the art, and exactly one
        // Reward heading — for both viewers; the start form is
        // untouched.
        let released = [fixture_ladder_set(Release::LIVE)];
        let guest_after =
            challenge_page_body(&def, &[], &HashSet::new(), false, &released, now).into_string();
        let player_after = challenge_page_body(
            &def,
            &[page_snake(Uuid::new_v4(), "set-line-snake")],
            &HashSet::new(),
            true,
            &released,
            now,
        )
        .into_string();
        for body in [&guest_after, &player_after] {
            assert!(body.contains("Part of the Fixture Ladder"), "{body}");
            assert!(!body.contains("media.battlesnake.com"));
            assert!(
                body.contains("/media/customizations/heads/frog.svg"),
                "{body}"
            );
            assert_eq!(
                body.matches("<h2>Reward</h2>").count(),
                1,
                "exactly one Reward heading: {body}"
            );
        }
        assert_eq!(
            player_after.matches("Start run").count(),
            1,
            "{player_after}"
        );
    }

    // ------------------------------------------------------------------
    // DEV-2742: the REAL Season 1 registry — pure, injected-now tests
    // (replacing the wall-clock-dependent empty-registry absence checks
    // that went red at 2027-01-01T17:00Z).
    // ------------------------------------------------------------------

    #[test]
    fn production_registry_listing_before_and_after_release() {
        let registry = production_registry();
        let pre = crate::customizations::release::utc(1_797_000_000); // 2026-12-15

        // Pre-teaser: nothing is live.
        assert!(live_challenges(registry, pre).is_empty());
        // Unreleased and nonexistent are indistinguishable: both None.
        assert!(resolve_live(registry, "survive_box", pre).is_none());
        assert!(resolve_live(registry, "not-a-slug", pre).is_none());

        // Jan 2: exactly the four Jan-1 defs.
        let jan_2 = crate::customizations::release::utc(1_798_900_000);
        let jan_1_slugs: Vec<&str> = live_challenges(registry, jan_2)
            .iter()
            .map(|def| def.slug)
            .collect();
        assert_eq!(
            jan_1_slugs,
            vec!["avoid_walls", "avoid_yourself", "find_food", "survive_box"]
        );
        // resolve_live finds the released def.
        let def = resolve_live(registry, "survive_box", jan_2).expect("released");
        assert_eq!(def.name, "Survive the Box");
        assert_eq!(def.hard.as_ref().expect("hard tier").name, "Survive 2,000");

        // After the last drop: all six.
        let post = crate::customizations::season1::RELEASE_FEB_05 + chrono::Duration::hours(1);
        assert_eq!(live_challenges(registry, post).len(), 6);
        // The mid-season drops appear exactly at their own instants.
        let jan_14 = crate::customizations::release::utc(1_799_900_000); // before Jan 15
        assert!(
            live_challenges(registry, jan_14)
                .iter()
                .all(|def| def.slug != "max_snake"),
            "max_snake not yet live on Jan 14"
        );
        let jan_16 = crate::customizations::season1::RELEASE_JAN_15 + chrono::Duration::hours(24);
        assert!(
            live_challenges(registry, jan_16)
                .iter()
                .any(|def| def.slug == "max_snake"),
            "max_snake live on Jan 16"
        );
    }

    #[test]
    fn challenges_listing_body_renders_real_defs() {
        let registry = production_registry();
        let jan_2 = crate::customizations::release::utc(1_798_900_000);

        // Pre-release: the live list is empty, and the body renders no
        // Season 1 name (the route 404s on the empty list — pinned by
        // listing_response tests with fixture registries).
        let empty: Vec<&ChallengeDef> = live_challenges(registry, pre_release_now());
        let body = challenges_listing_body(&empty, None, &[], pre_release_now()).into_string();
        assert!(!body.contains("Survive the Box"));
        assert!(!body.contains("Avoid Walls"));

        // Post-release with a no-clears map: the real names,
        // descriptions, per-tier Base/Hard badges Locked, and the reward
        // art via the gated route. Tier NAMES render on the run page,
        // not the listing (the listing card shows per-tier badges) —
        // the run page body is asserted below.
        let live = live_challenges(registry, jan_2);
        let no_clears: HashMap<String, HashSet<String>> = HashMap::new();
        let body = challenges_listing_body(
            &live,
            Some(&no_clears),
            crate::customizations::sets::production_registry(),
            jan_2,
        )
        .into_string();
        assert!(body.contains("Survive the Box"));
        assert!(body.contains("Survive 500 turns (base) or 2,000 turns (hard)"));
        assert!(body.contains("Avoid Walls"));
        assert!(body.contains("Find Food"));
        // Locked badges for the no-clears viewer; reward art from the
        // gated route URL (the item's image_override).
        assert!(body.contains("Locked"));
        assert!(body.contains("/media/customizations/heads/survive-box.svg"));
        assert!(body.contains("/media/customizations/tails/survive-box.svg"));
        // The starter members carry no reward of their own: their card
        // instead carries the set line and the set's reward art
        // (DEV-2841). Scope the card exactly — from
        // its `ch-card` up to the NEXT card's — the old 1_500-char
        // window overran into the survive_box card and tripped on its
        // rewards (that assertion sat after the round-1 failure and
        // first ran in CI round 2).
        let starter_card_start = body
            .find("href=\"/challenges/avoid_walls\"")
            .and_then(|href_at| body[..href_at].rfind("ch-card"))
            .expect("the avoid_walls card opens with ch-card");
        let starter_card_end = body[starter_card_start + 1..]
            .find("ch-card")
            .map(|offset| starter_card_start + 1 + offset)
            .unwrap_or(body.len());
        let starter_card = &body[starter_card_start..starter_card_end];
        assert!(starter_card.contains("Avoid Walls"));
        // DEV-2841: the starter card now carries the set line and the
        // set's reward art — it used to show nothing at all.
        assert!(starter_card.contains("Part of the Starter Ladder"));
        assert!(starter_card.contains("/media/customizations/heads/starter-ladder.svg"));
        assert!(starter_card.contains("ch-rewards"));
        assert!(starter_card.contains("<img"));

        // The run page carries the tier names the listing omits.
        let survive_box = resolve_live(registry, "survive_box", jan_2).expect("released");
        let run = challenge_page_body(
            survive_box,
            &[],
            &HashSet::new(),
            false,
            crate::customizations::sets::production_registry(),
            jan_2,
        )
        .into_string();
        assert!(run.contains("Survive 500"));
        assert!(run.contains("Survive 2,000"));
        assert!(run.contains("7x7"));
    }

    /// DEV-2841 against the REAL registries: the Starter Ladder line
    /// renders on all three starter cards and on their run pages at
    /// Jan 2 — and nowhere before the set's release.
    #[test]
    fn starter_ladder_set_line_renders_after_release() {
        let registry = production_registry();
        let sets = crate::customizations::sets::production_registry();
        let jan_2 = crate::customizations::release::utc(1_798_900_000);

        // Jan 2: all three starter cards carry the line and the art.
        let live = live_challenges(registry, jan_2);
        let no_clears: HashMap<String, HashSet<String>> = HashMap::new();
        let body = challenges_listing_body(&live, Some(&no_clears), sets, jan_2).into_string();
        assert_eq!(
            body.matches("Part of the Starter Ladder").count(),
            3,
            "one set line per starter card: {body}"
        );
        assert!(body.contains("/media/customizations/heads/starter-ladder.svg"));

        // Scoped avoid_walls card (same scoping technique as
        // challenges_listing_body_renders_real_defs): the line and the
        // art on the card.
        let starter_card_start = body
            .find("href=\"/challenges/avoid_walls\"")
            .and_then(|href_at| body[..href_at].rfind("ch-card"))
            .expect("the avoid_walls card opens with ch-card");
        let starter_card_end = body[starter_card_start + 1..]
            .find("ch-card")
            .map(|offset| starter_card_start + 1 + offset)
            .unwrap_or(body.len());
        let starter_card = &body[starter_card_start..starter_card_end];
        assert!(starter_card.contains("Part of the Starter Ladder"));
        assert!(starter_card.contains("/media/customizations/heads/starter-ladder.svg"));

        // The avoid_walls run page: the Reward heading, the line, the
        // art — this is the page a Jan 1 splash visitor lands on.
        let avoid_walls = resolve_live(registry, "avoid_walls", jan_2).expect("released");
        let run = challenge_page_body(avoid_walls, &[], &HashSet::new(), false, sets, jan_2)
            .into_string();
        assert!(run.contains("<h2>Reward</h2>"), "{run}");
        assert!(run.contains("Part of the Starter Ladder"), "{run}");
        assert!(
            run.contains("/media/customizations/heads/starter-ladder.svg"),
            "{run}"
        );

        // Control: the untagged survive_box run page (own reward) has
        // NO set line — it renders exactly as before DEV-2841.
        let survive = resolve_live(registry, "survive_box", jan_2).expect("released");
        let survive_run =
            challenge_page_body(survive, &[], &HashSet::new(), false, sets, jan_2).into_string();
        assert!(!survive_run.contains("Part of the"), "{survive_run}");

        // Control: pre-release (2026-12-15), the live list is empty and
        // neither the set name nor the art URL appears.
        let empty: Vec<&ChallengeDef> = live_challenges(registry, pre_release_now());
        let pre = challenges_listing_body(&empty, None, sets, pre_release_now()).into_string();
        assert!(!pre.contains("Starter Ladder"), "{pre}");
        assert!(
            !pre.contains("/media/customizations/heads/starter-ladder.svg"),
            "{pre}"
        );
    }

    /// Any pre-release instant (2026-12-15).
    fn pre_release_now() -> DateTime<Utc> {
        crate::customizations::release::utc(1_797_000_000)
    }
}
