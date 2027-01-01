//! Social card images (`og:image`): `GET /og/...png`.
//!
//! Cards render on the blocking pool, a couple at a time, and are cached by
//! clients: social platforms fetch a card once per shared link, so there is
//! no server-side cache beyond the static default card.

use axum::{
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use color_eyre::eyre::{Context as _, eyre};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::{OnceCell, Semaphore};
use uuid::Uuid;

use crate::customizations::{
    Head, Tail,
    achievements::Achievement,
    challenges::{ChallengeDef, ChallengeTier},
    moments::{MomentDef, MomentTier},
    sets::SetDef,
};
use arena::design_kit::AssetKind;

use crate::{
    components::page::DEFAULT_DESCRIPTION,
    engine_models::{EngineGameFrame, EngineSnake},
    errors::{ServerError, ServerResult},
    models::{
        battlesnake,
        game::{GameBoardSize, GameStatus, get_game_by_id},
        game_battlesnake::{
            GameBattlesnakeWithDetails, get_battlesnakes_by_game_id,
            get_game_stats_for_battlesnake, join_order_key,
        },
        global_ranking::get_global_player_score,
        leaderboard::{self, LeaderboardSort},
        leaderboard_season,
        tournament::{self, TournamentStatus},
        turn::{get_latest_frame, get_turn_frames_page},
        user::{User, get_user_by_id},
    },
    og::{
        board::{BoardArt, BoardSnake, is_dark, shape},
        canvas::{palette, parse_hex, snake_color},
        cards::{
            self, Entrant, GameCard, LadderRow, LeaderboardCard, ProfileCard, RosterSnake, Stat,
            TournamentCard, lineup_board, portrait_board,
        },
    },
    routes::game::view::{ViewGameParams, comma_separate},
    state::AppState,
};
use tiny_skia::Color;

/// Cards rendering at once. Each is ~50 ms of CPU; social scrapers arrive in
/// small bursts when a link is shared, so two keeps a burst off the request
/// workers without queueing anyone for long.
static RENDER_PERMITS: Semaphore = Semaphore::const_new(2);

const DAY: u32 = 24 * 60 * 60;
/// Running and waiting games change turn by turn.
const LIVE_MAX_AGE: u32 = 60;

/// Largest board side drawn. Real boards top out at 25×25; a malformed custom
/// size must not turn into a million grid cells.
const MAX_BOARD_SIDE: i32 = 25;

/// The spoiler-free card shows this turn: by turn 2 every snake has left its
/// starting cell, so the board shows bodies rather than stacked heads.
const UNFURLED_TURN: i64 = 2;

pub const DEFAULT_CARD_PATH: &str = "/og/default.png";

type ArtCell = Arc<OnceCell<Vec<u8>>>;
static ART_CACHE: LazyLock<Mutex<HashMap<(String, String), ArtCell>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
#[cfg(test)]
static ART_RENDER_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static ART_FAIL_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Format the public customization PNG URL for a KNOWN catalog slug.
/// DEV-2119: this stays ungated — it only formats URLs for *granted*
/// items (notifications/emails), which are live by construction because
/// grants for unreleased items can't be created; the route (and every
/// renderer) is the enforcement point.
pub fn customization_png_url(kind: AssetKind, slug: &str) -> Option<String> {
    let kind_path = match kind {
        AssetKind::Head if Head::from_slug(slug).is_some() => "heads",
        AssetKind::Tail if Tail::from_slug(slug).is_some() => "tails",
        _ => return None,
    };
    Some(format!(
        "{}/og/customizations/{kind_path}/{slug}.png",
        crate::config::ARENA_PUBLIC_BASE_URL
    ))
}

/// GET /og/customizations/{heads|tails}/{slug}.png
pub async fn customization_png(
    Path((kind, file)): Path<(String, String)>,
) -> ServerResult<Response, StatusCode> {
    let asset_kind = match kind.as_str() {
        "heads" => AssetKind::Head,
        "tails" => AssetKind::Tail,
        _ => return Err(not_found()),
    };
    let slug = file.strip_suffix(".png").ok_or_else(not_found)?;
    if customization_png_url(asset_kind, slug).is_none() {
        return Err(not_found());
    }
    // DEV-2119: an item rewarded only by unreleased defs must 404 —
    // before the ART_CACHE lookup, so no cache entry is ever created for
    // a gated slug. The route has no State: read the production registry
    // directly.
    let item_kind = match asset_kind {
        AssetKind::Head => crate::customizations::Head::KIND,
        AssetKind::Tail => crate::customizations::Tail::KIND,
    };
    if !crate::customizations::release::item_live(
        crate::customizations::challenges::production_registry(),
        item_kind,
        slug,
        chrono::Utc::now(),
    ) {
        return Err(not_found());
    }
    let key = (kind, slug.to_string());
    let cell = {
        let mut cache = ART_CACHE.lock().map_err(|_| eyre!("Art cache poisoned"))?;
        cache
            .entry(key)
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone()
    };
    let slug = slug.to_string();
    let bytes = cell
        .get_or_try_init(|| async move {
            tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                ART_RENDER_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                #[cfg(test)]
                if ART_FAIL_ONCE.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Err(eyre!("Test render failure"));
                }
                crate::og::customization::render(asset_kind, &slug)
            })
            .await
            .wrap_err("Art render task failed")?
        })
        .await?;
    Ok(png(bytes.clone(), 2_592_000))
}

/// GET /media/customizations/{heads|tails}/{file}.svg. Serve catalog art
/// anonymously without creating sessions. Unknown and unreleased files
/// return identical empty 404s.
///
/// Known limit: the `board.battlesnake.com` game iframe still uses the legacy media CDN (DEV-3126).
pub async fn customization_art(
    Path((kind, file)): Path<(String, String)>,
) -> ServerResult<Response, StatusCode> {
    customization_art_at(&kind, &file, chrono::Utc::now())
}

fn customization_art_at(
    kind: &str,
    file: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> ServerResult<Response, StatusCode> {
    use crate::customizations::catalog_art;
    let asset_kind = match kind {
        "heads" => AssetKind::Head,
        "tails" => AssetKind::Tail,
        _ => return Err(not_found()),
    };
    let stem = file.strip_suffix(".svg").ok_or_else(not_found)?;
    let art = catalog_art::svg(asset_kind, stem).ok_or_else(not_found)?;
    // DEV-2119: keep the release gate ahead of anything that allocates or warms a cache.
    if !catalog_art::file_live(asset_kind, stem, now) {
        return Err(not_found());
    }
    // max-age=3600 (not the OG route's 30 days) because the
    // placeholder→real art swap must propagate same-day.
    Ok((
        [
            (header::CONTENT_TYPE, "image/svg+xml".to_string()),
            (header::CACHE_CONTROL, "public, max-age=3600".to_string()),
        ],
        art,
    )
        .into_response())
}

pub fn game_card_path(game_id: Uuid, spoilers: bool) -> String {
    if spoilers {
        format!("/og/games/{game_id}.png?showSpoilers=true")
    } else {
        format!("/og/games/{game_id}.png")
    }
}

async fn render(
    card: impl FnOnce() -> cja::Result<Vec<u8>> + Send + 'static,
) -> cja::Result<Vec<u8>> {
    let _permit = RENDER_PERMITS
        .acquire()
        .await
        .wrap_err("Social card render limiter closed")?;
    tokio::task::spawn_blocking(card)
        .await
        .wrap_err("Social card render task failed")?
}

fn png(bytes: Vec<u8>, max_age: u32) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png".to_string()),
            (header::CACHE_CONTROL, format!("public, max-age={max_age}")),
        ],
        bytes,
    )
        .into_response()
}

fn not_found() -> ServerError<StatusCode> {
    ServerError(eyre!("Social card not found"), StatusCode::NOT_FOUND)
}

/// The id in a `{uuid}.png` path segment.
fn png_id(file: &str) -> Result<Uuid, ServerError<StatusCode>> {
    file.strip_suffix(".png")
        .and_then(|id| id.parse().ok())
        .ok_or_else(not_found)
}

/// GET /og/default.png — the site-wide card. Rendered once per process.
pub async fn default_card() -> ServerResult<Response, StatusCode> {
    static CARD: OnceCell<Vec<u8>> = OnceCell::const_new();
    let bytes = CARD
        .get_or_try_init(|| render(|| cards::default_card(DEFAULT_DESCRIPTION)))
        .await?;
    Ok(png(bytes.clone(), DAY))
}

/// GET /og/games/{id}.png[?showSpoilers]
pub async fn game_card(
    State(state): State<AppState>,
    Path(file): Path<String>,
    Query(params): Query<ViewGameParams>,
) -> ServerResult<Response, StatusCode> {
    let game_id = png_id(&file)?;
    let card = load_game_card(
        &state,
        game_id,
        params.show_spoilers(),
        crate::customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?
    .ok_or_else(not_found)?;
    let max_age = if card.status == cards::GameStatus::Finished {
        DAY
    } else {
        LIVE_MAX_AGE
    };
    let bytes = render(move || cards::game_card(&card)).await?;
    Ok(png(bytes, max_age))
}

/// A game's card, or `None` for an unknown game.
///
/// Spoiler-free unless the page was shared with `?showSpoilers` (the same
/// opt-in as the page's description): join order, an early board, everyone
/// alive. With spoilers on a finished game: placements and the final board.
async fn load_game_card(
    state: &AppState,
    game_id: Uuid,
    show_spoilers: bool,
    challenges: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> ServerResult<Option<GameCard>, StatusCode> {
    let Some(game) = get_game_by_id(&state.db, game_id)
        .await
        .wrap_err("Failed to get game for social card")?
    else {
        return Ok(None);
    };
    let mut snakes = get_battlesnakes_by_game_id(&state.db, game_id)
        .await
        .wrap_err("Failed to get game battlesnakes for social card")?;

    let spoilers = game.status == GameStatus::Finished && show_spoilers;
    let mut frame = if spoilers {
        get_latest_frame(&state.db, game_id)
            .await
            .wrap_err("Failed to get final frame for social card")?
    } else {
        // Up to the unfurled turn, or the last frame before it.
        get_turn_frames_page(&state.db, game_id, 0, UNFURLED_TURN + 1)
            .await
            .wrap_err("Failed to get opening frames for social card")?
            .into_iter()
            .rev()
            .find_map(|turn| turn.frame_data)
    };
    // DEV-1981: a pruned terminal native game has no `turns` rows, so its
    // card's frame comes from the archive. Terminal-gated: a live game's
    // empty frame is just a game that hasn't produced turns yet.
    if frame.is_none() && game.status.is_terminal() {
        frame = archived_card_frame(state, game_id, spoilers).await?;
    }
    // A frame that doesn't parse (an old import) just means an empty board.
    let frame = frame.and_then(|f| serde_json::from_value::<EngineGameFrame>(f).ok());

    if !spoilers {
        // Placement order would give the result away.
        snakes.sort_by_key(join_order_key);
    }

    let (width, height) = board_sides(&game.board_size);
    Ok(Some(GameCard {
        status: match game.status {
            GameStatus::Waiting => cards::GameStatus::Waiting,
            GameStatus::Running => cards::GameStatus::Live,
            GameStatus::Finished => cards::GameStatus::Finished,
            GameStatus::Failed => cards::GameStatus::Failed,
        },
        mode: game.game_type.as_str().to_string(),
        width,
        height,
        roster: roster(&snakes, frame.as_ref(), spoilers, challenges, now),
        board: board(width, height, frame.as_ref(), spoilers),
        spoilers,
        turns: frame.as_ref().filter(|_| spoilers).map(|f| f.turn),
    }))
}

/// Board sides for rendering, clamped to MAX_BOARD_SIDE: real boards top
/// out at 25×25, and a malformed or hostile custom size must not turn
/// into a million grid cells.
pub(crate) fn board_sides(size: &GameBoardSize) -> (i32, i32) {
    let side = |n: u32| {
        i32::try_from(n)
            .unwrap_or(MAX_BOARD_SIDE)
            .clamp(1, MAX_BOARD_SIDE)
    };
    let (w, h) = size.dimensions();
    (side(w), side(h))
}

/// DEV-1981 + DEV-3002: an archive-served terminal native game whose DB
/// frame fetch missed (pruned rows, or no frame in `turns`) takes the
/// social card's frame from the archive — the final frame for spoiler
/// cards, else the last of the first `UNFURLED_TURN + 1` frames (the
/// exact selection the DB path performs); the DB frame fetch still wins
/// when `turns` has frames. Native rows only, resolved by their arena
/// `game_id`: imported Play stubs carry `gcs_path` but Play-shaped frames
/// and keep today's empty board, and legacy Play ids resolve a different
/// row and keep it too. A missing archive object 404s the card (the
/// frames endpoints' mapping — the object was content-confirmed at
/// prune time, so its absence is data loss). Caller has already
/// established the game is terminal.
async fn archived_card_frame(
    state: &AppState,
    game_id: Uuid,
    spoilers: bool,
) -> ServerResult<Option<serde_json::Value>, StatusCode> {
    let Some(record) = crate::models::game::get_game_row_by_any_id(&state.db, game_id)
        .await
        .wrap_err("Failed to fetch game row for social card archive fallback")?
    else {
        return Ok(None);
    };
    // Native stub-by-arena-id gate, then Play-id-resolution gate (the
    // arena row wins get_game_row_by_any_id's ORDER BY, so the second
    // check only trips if the arena row vanished mid-request → 404 anyway).
    if record.engine_game_id.is_some() || record.game.game_id != game_id {
        return Ok(None);
    }
    if !crate::routes::game::api::serves_from_archive(&record) {
        return Ok(None);
    }
    let archived = crate::routes::game::api::load_archived_for_http(state, &record).await?;
    let limit = if spoilers {
        usize::MAX
    } else {
        usize::try_from(UNFURLED_TURN + 1).unwrap_or(usize::MAX)
    };
    Ok(state
        .archive
        .last_frame_within(archived, limit)
        .await
        .wrap_err("Failed to look up archived card frame")?)
}

/// Roster entries in `snakes` order. Colour and head come from the frame
/// when there is one (what the snake wore in this game), else the snake's
/// current settings. DEV-2119: the frame-miss fallback is a STORED slug,
/// so it passes through `visible_slug` (the worn frame value is
/// engine-resolved and safe).
fn roster(
    snakes: &[GameBattlesnakeWithDetails],
    frame: Option<&EngineGameFrame>,
    spoilers: bool,
    challenges: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<RosterSnake> {
    let in_frame: HashMap<&str, &EngineSnake> = frame
        .map(|f| f.snakes.iter().map(|s| (s.id.as_str(), s)).collect())
        .unwrap_or_default();
    let no_winner = crate::placement::outright_winner(snakes, |s| s.placement).is_none();
    snakes
        .iter()
        .map(|snake| {
            let id = snake.game_battlesnake_id.to_string();
            let worn = in_frame.get(id.as_str());
            let color = worn
                .and_then(|s| s.color.as_deref())
                .unwrap_or(&snake.color);
            let head = crate::customizations::release::visible_slug(
                challenges,
                crate::customizations::Head::KIND,
                worn.and_then(|s| s.head_type.as_deref())
                    .unwrap_or(&snake.head),
                now,
            );
            RosterSnake {
                name: snake.name.clone(),
                owner: snake.owner_name.clone(),
                color: snake_color(color),
                head: shape(AssetKind::Head, &head),
                placement: snake.placement.filter(|_| spoilers),
                draw: no_winner && snake.placement == Some(1),
            }
        })
        .collect()
}

pub(crate) fn board(
    width: i32,
    height: i32,
    frame: Option<&EngineGameFrame>,
    spoilers: bool,
) -> BoardArt {
    let cells = |points: &[crate::engine_models::Point]| -> Vec<(i32, i32)> {
        points.iter().map(|p| (p.x, p.y)).collect()
    };
    let Some(frame) = frame else {
        return BoardArt {
            width,
            height,
            ..BoardArt::default()
        };
    };
    BoardArt {
        width,
        height,
        snakes: frame
            .snakes
            .iter()
            .map(|s| BoardSnake {
                body: cells(&s.body),
                color: snake_color(s.color.as_deref().unwrap_or_default()),
                head: shape(AssetKind::Head, s.head_type.as_deref().unwrap_or_default()),
                tail: shape(AssetKind::Tail, s.tail_type.as_deref().unwrap_or_default()),
                // An early death would give the result away too.
                eliminated: spoilers && s.death.is_some(),
            })
            .collect(),
        food: cells(&frame.food),
        hazards: cells(&frame.hazards),
    }
}

pub fn snake_card_path(battlesnake_id: Uuid) -> String {
    format!("/og/battlesnakes/{battlesnake_id}.png")
}

pub fn entry_card_path(leaderboard_id: Uuid, entry_id: Uuid) -> String {
    format!("/og/leaderboards/{leaderboard_id}/entries/{entry_id}.png")
}

pub fn leaderboard_card_path(leaderboard_id: Uuid) -> String {
    format!("/og/leaderboards/{leaderboard_id}.png")
}

pub fn player_card_path(user_id: Uuid) -> String {
    format!("/og/users/{user_id}.png")
}

pub fn tournament_card_path(tournament_id: Uuid) -> String {
    format!("/og/tournaments/{tournament_id}.png")
}

pub fn achievement_card_path(slug: &str, user_id: Uuid) -> String {
    format!("/og/achievements/{slug}/{user_id}.png")
}

pub fn challenge_clear_card_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/og/challenges/{slug}/{tier}/{user_id}.png")
}

pub fn moment_clear_card_path(slug: &str, tier: &str, user_id: Uuid) -> String {
    format!("/og/moments/{slug}/{tier}/{user_id}.png")
}

pub fn set_completion_card_path(slug: &str, user_id: Uuid) -> String {
    format!("/og/sets/{slug}/{user_id}.png")
}

/// Ratings, records and ladders move every game; an hour is plenty fresh
/// for a link preview.
const HOUR: u32 = 60 * 60;

fn owner_name(owner: Option<&User>) -> String {
    owner.map_or_else(|| "Unknown".to_string(), |o| o.public_name().to_string())
}

fn rating(display_score: f64) -> String {
    format!("{display_score:.1}")
}

/// GET /og/battlesnakes/{id}.png
pub async fn snake_card(
    State(state): State<AppState>,
    Path(file): Path<String>,
) -> ServerResult<Response, StatusCode> {
    let battlesnake_id = png_id(&file)?;
    let card = load_snake_card(
        &state,
        battlesnake_id,
        crate::customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?
    .ok_or_else(not_found)?;
    let bytes = render(move || cards::profile_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

async fn load_snake_card(
    state: &AppState,
    battlesnake_id: Uuid,
    challenges: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Option<ProfileCard>> {
    let Some(snake) = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get battlesnake for social card")?
    else {
        return Ok(None);
    };
    let owner = get_user_by_id(&state.db, snake.user_id)
        .await
        .wrap_err("Failed to get snake owner for social card")?;
    let stats = get_game_stats_for_battlesnake(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get snake stats for social card")?;

    // The snake's best current rank across the ladders it's on.
    let mut best: Option<(i64, String)> = None;
    // Social cards are public, so they never name a private ladder.
    let entries = leaderboard::get_entries_for_battlesnake(&state.db, battlesnake_id, None)
        .await
        .wrap_err("Failed to get snake leaderboard entries for social card")?;
    // A registration without an active-season entry (a gap) has no rank.
    for entry in entries.into_iter().filter(|e| e.disabled_at.is_none()) {
        let Some(entry_id) = entry.leaderboard_entry_id else {
            continue;
        };
        let rank = leaderboard::get_rank_for_entry(&state.db, entry_id)
            .await
            .wrap_err("Failed to rank snake for social card")?;
        if let Some(rank) = rank
            && best.as_ref().is_none_or(|(b, _)| rank < *b)
        {
            best = Some((rank, entry.leaderboard_name));
        }
    }

    // DEV-2119: stored slugs bypass the wearing gate — normalize them so
    // unreleased items render default art on public cards.
    let head = crate::customizations::release::visible_slug(
        challenges,
        crate::customizations::Head::KIND,
        &snake.head,
        now,
    );
    let tail = crate::customizations::release::visible_slug(
        challenges,
        crate::customizations::Tail::KIND,
        &snake.tail,
        now,
    );

    let color = snake_color(&snake.color);
    let win_rate = if stats.finished_games > 0 {
        format!("{:.1}%", stats.win_rate)
    } else {
        "—".to_string()
    };
    Ok(Some(ProfileCard {
        kicker: "Battlesnake".to_string(),
        title: snake.name,
        subtitle: format!("by {}", owner_name(owner.as_ref())),
        avatar: Some((shape(AssetKind::Head, &head), color)),
        stats: vec![
            Stat::new("Games", comma_separate(stats.total_games)),
            Stat::new("Wins", comma_separate(stats.wins)),
            Stat::new("Win rate", win_rate),
        ],
        highlight: best.map(|(rank, name)| format!("#{rank} on {name}")),
        board: portrait_board(color, &head, &tail),
        accent: None,
    }))
}

/// GET /og/leaderboards/{id}/entries/{entry_id}.png
pub async fn entry_card(
    State(state): State<AppState>,
    Path((leaderboard_id, file)): Path<(String, String)>,
) -> ServerResult<Response, StatusCode> {
    let leaderboard_id: Uuid = leaderboard_id.parse().map_err(|_| not_found())?;
    let entry_id = png_id(&file)?;
    let card = load_entry_card(
        &state,
        leaderboard_id,
        entry_id,
        crate::customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?
    .ok_or_else(not_found)?;
    let bytes = render(move || cards::profile_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

pub(crate) async fn load_entry_card(
    state: &AppState,
    leaderboard_id: Uuid,
    entry_id: Uuid,
    challenges: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Option<ProfileCard>> {
    let Some(lb) = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .wrap_err("Failed to get leaderboard for social card")?
    else {
        return Ok(None);
    };
    let Some(entry) = leaderboard::get_entry_by_id(&state.db, entry_id)
        .await
        .wrap_err("Failed to get leaderboard entry for social card")?
        .filter(|e| e.leaderboard_id == leaderboard_id)
    else {
        return Ok(None);
    };
    let Some(snake) = battlesnake::get_battlesnake_by_id(&state.db, entry.battlesnake_id)
        .await
        .wrap_err("Failed to get entry snake for social card")?
    else {
        return Ok(None);
    };
    let owner = get_user_by_id(&state.db, snake.user_id)
        .await
        .wrap_err("Failed to get entry owner for social card")?;
    let rank = leaderboard::get_rank_for_entry(&state.db, entry.leaderboard_entry_id)
        .await
        .wrap_err("Failed to rank entry for social card")?;

    // DEV-2119: stored slugs bypass the wearing gate — normalize them so
    // unreleased items render default art on public cards.
    let head = crate::customizations::release::visible_slug(
        challenges,
        crate::customizations::Head::KIND,
        &snake.head,
        now,
    );
    let tail = crate::customizations::release::visible_slug(
        challenges,
        crate::customizations::Tail::KIND,
        &snake.tail,
        now,
    );

    let color = snake_color(&snake.color);
    Ok(Some(ProfileCard {
        kicker: format!("{} leaderboard", lb.name),
        title: snake.name,
        subtitle: format!("by {}", owner_name(owner.as_ref())),
        avatar: Some((shape(AssetKind::Head, &head), color)),
        stats: vec![
            Stat::new(
                "Rank",
                rank.map_or_else(|| "—".to_string(), |r| format!("#{r}")),
            ),
            Stat::new("Rating", rating(entry.public_score)),
            Stat::new("Games", comma_separate(entry.games_played)),
        ],
        highlight: None,
        board: portrait_board(color, &head, &tail),
        accent: None,
    }))
}

/// GET /og/users/{user_id}.png
pub async fn player_card(
    State(state): State<AppState>,
    Path(file): Path<String>,
) -> ServerResult<Response, StatusCode> {
    let user_id = png_id(&file)?;
    let card = load_player_card(
        &state,
        user_id,
        crate::customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?
    .ok_or_else(not_found)?;
    let bytes = render(move || cards::profile_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

async fn load_player_card(
    state: &AppState,
    user_id: Uuid,
    challenges: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Option<ProfileCard>> {
    let Some(user) = get_user_by_id(&state.db, user_id)
        .await
        .wrap_err("Failed to get player for social card")?
    else {
        return Ok(None);
    };
    // Before the snakes, so one deleted between the two reads is skipped.
    let featured_ids = battlesnake::get_featured_battlesnake_ids(&state.db, user_id)
        .await
        .wrap_err("Failed to get featured snakes for social card")?;
    let snakes = battlesnake::get_battlesnakes_by_user_id(&state.db, user_id)
        .await
        .wrap_err("Failed to get player snakes for social card")?;
    let featured: Vec<&battlesnake::Battlesnake> = featured_ids
        .iter()
        .filter_map(|id| snakes.iter().find(|s| s.battlesnake_id == *id))
        .collect();
    let first_featured = featured.first().copied();
    // This card is public and cached, so it names the snake but no ladder:
    // that ladder could be private.
    let highlight = first_featured.map(|s| format!("Featuring {}", s.name));
    // A near-black frame would vanish on the dark card.
    let accent = first_featured.map(|s| {
        parse_hex(&s.color)
            .filter(|color| !is_dark(*color))
            .unwrap_or_else(palette::pink)
    });
    let shown = if featured.is_empty() {
        snakes.iter().collect()
    } else {
        featured
    };
    let score = get_global_player_score(&state.db, user_id)
        .await
        .wrap_err("Failed to get player rating for social card")?;

    // DEV-2119: stored slugs bypass the wearing gate — normalize them so
    // unreleased items render default art on the lineup.
    let owned_lineup: Vec<(Color, String, String)> = shown
        .into_iter()
        .map(|s| {
            let head = crate::customizations::release::visible_slug(
                challenges,
                crate::customizations::Head::KIND,
                &s.head,
                now,
            );
            let tail = crate::customizations::release::visible_slug(
                challenges,
                crate::customizations::Tail::KIND,
                &s.tail,
                now,
            );
            (snake_color(&s.color), head, tail)
        })
        .collect();
    let lineup: Vec<(Color, &str, &str)> = owned_lineup
        .iter()
        .map(|(color, head, tail)| (*color, head.as_str(), tail.as_str()))
        .collect();
    Ok(Some(ProfileCard {
        kicker: "Player".to_string(),
        title: user.public_name().to_string(),
        subtitle: format!("@{}", user.username),
        avatar: None,
        stats: vec![
            Stat::new("Snakes", comma_separate(snakes.len() as i64)),
            Stat::new(
                "Rating",
                score
                    .as_ref()
                    .map_or_else(|| "Unranked".to_string(), |s| s.display_total()),
            ),
            Stat::new(
                "Ladders",
                score
                    .map_or(0, |s| s.contributing_leaderboards())
                    .to_string(),
            ),
        ],
        highlight,
        board: lineup_board(&lineup),
        accent,
    }))
}

/// GET /og/achievements/{slug}/{user_id}.png — the share card for one
/// earned achievement. It shows current owner and snake names, so it caches
/// for an hour like the player and snake cards.
/// The card never carries game or opponent data, so a hidden game is
/// indistinguishable from a public one here.
pub async fn achievement_card(
    State(state): State<AppState>,
    Path((slug, file)): Path<(String, String)>,
) -> ServerResult<Response, StatusCode> {
    let user_id = png_id(&file)?;
    let Some(achievement) = Achievement::from_slug(&slug) else {
        return Err(not_found());
    };
    // DEV-2119: defense in depth — an unreleased achievement has no earn
    // rows through code paths, but the invariant is local to each route.
    if !achievement.def().release.live(chrono::Utc::now()) {
        return Err(not_found());
    }
    let earn = crate::routes::achievements::load_earn(&state.db, user_id, achievement)
        .await
        .wrap_err("Failed to load achievement for social card")?
        .ok_or_else(not_found)?;
    let card = achievement_profile_card(&earn);
    let bytes = render(move || cards::profile_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

/// The card's entire input is the earn's core: achievement, owner, date,
/// snake. EarnView carries no replay or opponent data, so none can render.
fn achievement_profile_card(earn: &crate::routes::achievements::EarnView) -> ProfileCard {
    let def = earn.achievement.def();
    let color = earn
        .snake
        .as_ref()
        .map_or_else(palette::pink, |snake| snake_color(&snake.color));
    let subtitle = match &earn.snake {
        Some(snake) => format!("{} · {}", earn.owner.public_name(), snake.name),
        None => format!("Unlocked by {}", earn.owner.public_name()),
    };
    ProfileCard {
        kicker: "Achievement".to_string(),
        title: def.name.to_string(),
        subtitle,
        avatar: Some((shape(AssetKind::Head, def.head.slug()), color)),
        stats: vec![
            Stat::new("Unlocked", earn.earned_at.format("%b %-d, %Y").to_string()),
            Stat::new("Reward", def.head.def().display_name.to_string()),
        ],
        highlight: None,
        board: portrait_board(
            color,
            def.head.slug(),
            def.tail.map_or("default", |tail| tail.slug()),
        ),
        accent: None,
    }
}

/// The card for one challenge clear, or None when any gate fails
/// (unknown slug, unreleased def, tier that doesn't exist, no clear).
/// The card's input is the clear's core only, so no game or opponent
/// data can render.
pub(crate) async fn challenge_clear_card_response(
    state: &AppState,
    registry: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
    slug: &str,
    tier: &str,
    user_id: Uuid,
) -> ServerResult<Option<ProfileCard>, StatusCode> {
    let view = crate::routes::clear_share::load_challenge_clear_view(
        &state.db, registry, now, slug, tier, user_id,
    )
    .await
    .wrap_err("Failed to load challenge clear for social card")?;
    Ok(view.map(|view| challenge_clear_profile_card(&view)))
}

/// GET /og/challenges/{slug}/{tier}/{user_id}.png — the share card for
/// one challenge clear (DEV-2868).
pub async fn challenge_clear_card(
    State(state): State<AppState>,
    Path((slug, tier, file)): Path<(String, String, String)>,
) -> ServerResult<Response, StatusCode> {
    let user_id = png_id(&file)?;
    let card = challenge_clear_card_response(
        &state,
        crate::customizations::challenges::production_registry(),
        chrono::Utc::now(),
        &slug,
        &tier,
        user_id,
    )
    .await?;
    let Some(card) = card else {
        return Err(not_found());
    };
    let bytes = render(move || cards::profile_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

fn challenge_clear_profile_card(
    view: &crate::routes::clear_share::ChallengeClearView<'_>,
) -> ProfileCard {
    let def = view.def;
    let color = view
        .snake
        .as_ref()
        .map_or_else(palette::pink, |snake| snake_color(&snake.color));
    let subtitle = match &view.snake {
        Some(snake) => format!("{} · {}", view.owner.public_name(), snake.name),
        None => format!("Cleared by {}", view.owner.public_name()),
    };
    let tier_name = crate::routes::clear_share::challenge_tier_name(def, view.tier);
    let mut stats = vec![
        Stat::new("Cleared", view.cleared_at.format("%b %-d, %Y").to_string()),
        Stat::new("Tier", tier_name.to_string()),
    ];
    if let Some(reward) = def.reward {
        let reward_name = match view.tier {
            ChallengeTier::Base => reward.head.def().display_name,
            ChallengeTier::Hard => reward.tail.map_or(reward.head.def().display_name, |tail| {
                tail.def().display_name
            }),
        };
        stats.push(Stat::new("Reward", reward_name.to_string()));
    }
    ProfileCard {
        kicker: "Challenge".to_string(),
        title: def.name.to_string(),
        subtitle,
        avatar: def
            .reward
            .map(|reward| (shape(AssetKind::Head, reward.head.slug()), color)),
        stats,
        highlight: None,
        // The board wears the def's full reward: the head any tier's
        // owner holds, the tail a hard clear unlocked (reward-less defs
        // wear the default outfit).
        board: portrait_board(
            color,
            def.reward.map_or("default", |reward| reward.head.slug()),
            match (def.reward, view.tier) {
                (Some(reward), ChallengeTier::Hard) => {
                    reward.tail.map_or("default", |tail| tail.slug())
                }
                _ => "default",
            },
        ),
        accent: None,
    }
}

/// The card for one moment clear, or None when any gate fails.
pub(crate) async fn moment_clear_card_response(
    state: &AppState,
    registry: &[MomentDef],
    now: chrono::DateTime<chrono::Utc>,
    slug: &str,
    tier: &str,
    user_id: Uuid,
) -> ServerResult<Option<ProfileCard>, StatusCode> {
    let view = crate::routes::clear_share::load_moment_clear_view(
        &state.db, registry, now, slug, tier, user_id,
    )
    .await
    .wrap_err("Failed to load moment clear for social card")?;
    Ok(view.map(|view| moment_clear_profile_card(&view)))
}

/// GET /og/moments/{slug}/{tier}/{user_id}.png — the share card for one
/// moment clear (DEV-2868).
pub async fn moment_clear_card(
    State(state): State<AppState>,
    Path((slug, tier, file)): Path<(String, String, String)>,
) -> ServerResult<Response, StatusCode> {
    let user_id = png_id(&file)?;
    let card = moment_clear_card_response(
        &state,
        crate::customizations::moments::production_registry(),
        chrono::Utc::now(),
        &slug,
        &tier,
        user_id,
    )
    .await?;
    let Some(card) = card else {
        return Err(not_found());
    };
    let bytes = render(move || cards::profile_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

fn moment_clear_profile_card(
    view: &crate::routes::clear_share::MomentClearView<'_>,
) -> ProfileCard {
    let def = view.def;
    let color = view
        .snake
        .as_ref()
        .map_or_else(palette::pink, |snake| snake_color(&snake.color));
    let subtitle = match &view.snake {
        Some(snake) => format!("{} · {}", view.owner.public_name(), snake.name),
        None => format!("Earned by {}", view.owner.public_name()),
    };
    let tier_name = crate::routes::clear_share::moment_tier_name(def, view.tier);
    let mut stats = vec![
        Stat::new("Cleared", view.cleared_at.format("%b %-d, %Y").to_string()),
        Stat::new("Tier", tier_name.to_string()),
    ];
    if let Some(reward) = def.reward {
        let reward_name = match view.tier {
            MomentTier::Base => reward.head.def().display_name,
            MomentTier::Hard => reward.tail.map_or(reward.head.def().display_name, |tail| {
                tail.def().display_name
            }),
        };
        stats.push(Stat::new("Reward", reward_name.to_string()));
    }
    ProfileCard {
        kicker: "Moment".to_string(),
        title: def.name.to_string(),
        subtitle,
        avatar: def
            .reward
            .map(|reward| (shape(AssetKind::Head, reward.head.slug()), color)),
        stats,
        highlight: None,
        // The board wears the def's full reward, like the challenge card.
        board: portrait_board(
            color,
            def.reward.map_or("default", |reward| reward.head.slug()),
            match (def.reward, view.tier) {
                (Some(reward), MomentTier::Hard) => {
                    reward.tail.map_or("default", |tail| tail.slug())
                }
                _ => "default",
            },
        ),
        accent: None,
    }
}

/// The card for one set completion, or None when any gate fails (the
/// gate is the set's OWN release, the award gate — not the DEV-2864
/// reveal).
pub(crate) async fn set_completion_card_response(
    state: &AppState,
    sets: &[SetDef],
    challenges: &[ChallengeDef],
    moments: &[MomentDef],
    now: chrono::DateTime<chrono::Utc>,
    slug: &str,
    user_id: Uuid,
) -> ServerResult<Option<ProfileCard>, StatusCode> {
    // Takes all three registries because it delegates to
    // load_set_clear_view, whose member resolution it then ignores; the
    // card has no member list.
    let view = crate::routes::clear_share::load_set_clear_view(
        &state.db, sets, challenges, moments, now, slug, user_id,
    )
    .await
    .wrap_err("Failed to load set completion for social card")?;
    Ok(view.map(|view| set_completion_profile_card(&view)))
}

/// GET /og/sets/{slug}/{user_id}.png — the share card for one set
/// completion (DEV-2868).
pub async fn set_completion_card(
    State(state): State<AppState>,
    Path((slug, file)): Path<(String, String)>,
) -> ServerResult<Response, StatusCode> {
    let user_id = png_id(&file)?;
    let card = set_completion_card_response(
        &state,
        crate::customizations::sets::production_registry(),
        crate::customizations::challenges::production_registry(),
        crate::customizations::moments::production_registry(),
        chrono::Utc::now(),
        &slug,
        user_id,
    )
    .await?;
    let Some(card) = card else {
        return Err(not_found());
    };
    let bytes = render(move || cards::profile_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

fn set_completion_profile_card(view: &crate::routes::clear_share::SetClearView<'_>) -> ProfileCard {
    let def = view.def;
    ProfileCard {
        kicker: "Set complete".to_string(),
        title: def.name.to_string(),
        subtitle: format!("Completed by {}", view.owner.public_name()),
        // A set clear has no snake: the pink default, like a player card.
        avatar: Some((
            shape(AssetKind::Head, def.reward.head.slug()),
            palette::pink(),
        )),
        stats: vec![
            Stat::new(
                "Completed",
                view.completed_at.format("%b %-d, %Y").to_string(),
            ),
            Stat::new("Reward", def.reward.head.def().display_name.to_string()),
        ],
        highlight: None,
        board: portrait_board(
            palette::pink(),
            def.reward.head.slug(),
            def.reward.tail.map_or("default", |tail| tail.slug()),
        ),
        accent: None,
    }
}

/// GET /og/leaderboards/{id}.png
pub async fn leaderboard_card(
    State(state): State<AppState>,
    Path(file): Path<String>,
) -> ServerResult<Response, StatusCode> {
    let leaderboard_id = png_id(&file)?;
    let card = load_leaderboard_card(
        &state,
        leaderboard_id,
        crate::customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?
    .ok_or_else(not_found)?;
    let bytes = render(move || cards::leaderboard_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

/// Rows on the leaderboard card's ladder.
const LADDER_ROWS: i64 = 5;

async fn load_leaderboard_card(
    state: &AppState,
    leaderboard_id: Uuid,
    challenges: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Option<LeaderboardCard>> {
    let Some(lb) = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .wrap_err("Failed to get leaderboard for social card")?
    else {
        return Ok(None);
    };
    // The page's default season; zeros and an empty ladder when only
    // future seasons exist.
    let season_id = match leaderboard_season::select_season(&state.db, leaderboard_id, None)
        .await
        .wrap_err("Failed to select season for social card")?
    {
        leaderboard_season::SeasonLookup::Found(selection) => {
            selection.selected.map(|info| info.season.season_id)
        }
        leaderboard_season::SeasonLookup::Foreign => None,
    };
    let (ranked, status, top) = if let Some(season_id) = season_id {
        let ranked = leaderboard::count_ranked_entries(&state.db, leaderboard_id, season_id)
            .await
            .wrap_err("Failed to count ranked entries for social card")?;
        let status = leaderboard::get_leaderboard_status(&state.db, leaderboard_id, season_id)
            .await
            .wrap_err("Failed to get leaderboard status for social card")?;
        let top = leaderboard::get_ranked_entries_paginated(
            &state.db,
            leaderboard_id,
            season_id,
            0,
            LADDER_ROWS,
            LeaderboardSort::Rating,
        )
        .await
        .wrap_err("Failed to get top entries for social card")?;
        (ranked, status, top)
    } else {
        (
            0,
            leaderboard::LeaderboardStatus {
                last_game_created_at: None,
                games_in_progress: 0,
                total_games: 0,
            },
            vec![],
        )
    };
    let ids: Vec<Uuid> = top.iter().map(|e| e.battlesnake_id).collect();
    let looks = battlesnake::get_cosmetics_by_ids(&state.db, &ids)
        .await
        .wrap_err("Failed to get top snakes' cosmetics for social card")?;

    Ok(Some(LeaderboardCard {
        kicker: format!("Leaderboard · {} · {}", lb.game_type, lb.board_size),
        title: lb.name,
        stats: vec![
            Stat::new("Ranked snakes", comma_separate(ranked)),
            Stat::new("Games", comma_separate(status.total_games)),
            Stat::new("Live now", comma_separate(status.games_in_progress)),
        ],
        rows: top
            .into_iter()
            .zip(1..)
            .map(|(entry, rank)| {
                // DEV-2119: the cosmetics row holds a STORED slug, so it
                // passes through `visible_slug` — an unreleased reward
                // item renders default art. "" (the cosmetics lookup
                // skips deleted snakes, so a tombstone head is already
                // the default shape) passes through unchanged.
                let head = crate::customizations::release::visible_slug(
                    challenges,
                    crate::customizations::Head::KIND,
                    looks
                        .get(&entry.battlesnake_id)
                        .map_or("", |l| l.head.as_str()),
                    now,
                );
                LadderRow {
                    rank,
                    rating: rating(entry.public_score),
                    snake: RosterSnake {
                        // "" ⇒ snake_fallback gray for tombstones.
                        color: snake_color(entry.snake_color.as_deref().unwrap_or("")),
                        head: shape(AssetKind::Head, &head),
                        name: if entry.deleted {
                            "Deleted snake".to_string()
                        } else {
                            entry.snake_name.clone().unwrap_or_default()
                        },
                        // "" for tombstones: the card skips the owner line.
                        owner: entry.owner_name.clone().unwrap_or_default(),
                        placement: None,
                        draw: false,
                    },
                }
            })
            .collect(),
    }))
}

/// GET /og/tournaments/{id}.png — 404 for unlisted (participants_only)
/// tournaments, which signed-out visitors (and so scrapers) can't see.
pub async fn tournament_card(
    State(state): State<AppState>,
    Path(file): Path<String>,
) -> ServerResult<Response, StatusCode> {
    let tournament_id = png_id(&file)?;
    let card = load_tournament_card(
        &state,
        tournament_id,
        crate::customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?
    .ok_or_else(not_found)?;
    let bytes = render(move || cards::tournament_card(&card)).await?;
    Ok(png(bytes, HOUR))
}

async fn load_tournament_card(
    state: &AppState,
    tournament_id: Uuid,
    challenges: &[ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Option<TournamentCard>> {
    let Some(t) = tournament::get_tournament_by_id(&state.db, tournament_id)
        .await
        .wrap_err("Failed to get tournament for social card")?
    else {
        return Ok(None);
    };
    // Scrapers are anonymous: show exactly what a logged-out visitor sees.
    if !crate::routes::tournament::can_view(&t, None) {
        return Ok(None);
    }
    let registrations = tournament::get_registrations_with_details(&state.db, tournament_id)
        .await
        .wrap_err("Failed to get tournament registrations for social card")?;

    let matches = tournament::get_matches_for_tournament(&state.db, tournament_id)
        .await
        .wrap_err("Failed to get tournament matches for social card")?;
    let total_rounds = matches.iter().map(|m| m.round).max().unwrap_or(0);
    // The champion: the winner of the final, once the tournament is over.
    let champion_id = (t.status == TournamentStatus::Completed)
        .then(|| matches.iter().find(|m| m.round == total_rounds)?.winner_id)
        .flatten();

    let ids: Vec<Uuid> = registrations.iter().map(|r| r.battlesnake_id).collect();
    let looks = battlesnake::get_cosmetics_by_ids(&state.db, &ids)
        .await
        .wrap_err("Failed to get entrants' cosmetics for social card")?;
    // DEV-2119: the cosmetics row holds a STORED slug, so it passes
    // through `visible_slug` — an unreleased reward item renders default
    // art. "" (missing/deleted snakes) passes through unchanged.
    let head = |id: &Uuid| {
        let slug = crate::customizations::release::visible_slug(
            challenges,
            crate::customizations::Head::KIND,
            looks.get(id).map_or("", |l| l.head.as_str()),
            now,
        );
        shape(AssetKind::Head, &slug)
    };

    let status = match t.status {
        TournamentStatus::Created => ("COMING SOON".to_string(), false),
        TournamentStatus::Registration => ("REGISTRATION OPEN".to_string(), false),
        TournamentStatus::InProgress if total_rounds > 0 => (
            format!("ROUND {} OF {total_rounds}", t.current_round.max(1)),
            true,
        ),
        TournamentStatus::InProgress => ("LIVE".to_string(), true),
        TournamentStatus::Completed => ("COMPLETE".to_string(), false),
        TournamentStatus::Canceled => ("CANCELED".to_string(), false),
    };
    let (width, height) = t.board_size.dimensions();
    let snakes = registrations.len();
    Ok(Some(TournamentCard {
        status,
        kicker: format!("Tournament · {} · {width}×{height}", t.game_type.as_str()),
        subtitle: format!(
            "{} {} · {}",
            comma_separate(snakes as i64),
            if snakes == 1 { "snake" } else { "snakes" },
            t.match_style.label()
        ),
        title: t.name,
        champion: registrations
            .iter()
            .find(|r| Some(r.battlesnake_id) == champion_id)
            .map(|r| RosterSnake {
                name: r.snake_name.clone(),
                owner: r.owner_name.clone(),
                color: snake_color(&r.snake_color),
                head: head(&r.battlesnake_id),
                placement: Some(1),
                draw: false,
            }),
        entrants: registrations
            .iter()
            .map(|r| Entrant {
                color: snake_color(&r.snake_color),
                head: head(&r.battlesnake_id),
                champion: Some(r.battlesnake_id) == champion_id,
            })
            .collect(),
    }))
}

#[cfg(test)]
mod clear_card_stats {
    use super::*;
    use crate::{
        customizations::{challenges, moments, sets},
        routes::clear_share::{ChallengeClearView, MomentClearView, RenderedVideos, SetClearView},
    };
    use chrono::{TimeZone, Utc};

    const DATES: [(i32, u32, u32); 3] = [(2027, 1, 1), (2027, 1, 8), (2028, 5, 26)];

    fn clear_cards() -> Vec<(String, ProfileCard)> {
        let mut cards = vec![];
        for (year, month, day) in DATES {
            let date = Utc.with_ymd_and_hms(year, month, day, 12, 0, 0).unwrap();
            let dir = date.date_naive();
            let owner = || crate::models::user::User {
                user_id: Uuid::nil(),
                username: "nobody".to_string(),
                avatar_url: None,
                display_name: None,
                pronouns: String::new(),
                country: String::new(),
                backstory: String::new(),
                is_admin: false,
                site_theme: "system".to_string(),
                theater_theme: "match".to_string(),
                created_at: date,
                updated_at: date,
            };

            for def in challenges::production_registry() {
                for tier in ChallengeTier::ALL {
                    if tier == ChallengeTier::Hard && def.hard.is_none() {
                        continue;
                    }
                    let card = challenge_clear_profile_card(&ChallengeClearView {
                        def,
                        tier,
                        owner: owner(),
                        cleared_at: date,
                        snake: None,
                        game: None,
                        clip_ready: false,
                        videos: RenderedVideos::default(),
                        base_clear: false,
                    });
                    cards.push((
                        format!("{dir}/challenge-{}-{}.png", def.slug, tier.key()),
                        card,
                    ));
                }
            }

            for def in moments::production_registry() {
                for tier in MomentTier::ALL {
                    if tier == MomentTier::Hard && def.hard.is_none() {
                        continue;
                    }
                    let card = moment_clear_profile_card(&MomentClearView {
                        def,
                        tier,
                        owner: owner(),
                        cleared_at: date,
                        snake: None,
                        game: None,
                        clip_ready: false,
                        videos: RenderedVideos::default(),
                        base_clear: false,
                    });
                    cards.push((
                        format!("{dir}/moment-{}-{}.png", def.slug, tier.key()),
                        card,
                    ));
                }
            }

            for def in sets::production_registry() {
                let card = set_completion_profile_card(&SetClearView {
                    def,
                    owner: owner(),
                    completed_at: date,
                    members: vec![],
                });
                cards.push((format!("{dir}/set-{}-complete.png", def.slug), card));
            }
        }
        cards
    }

    #[test]
    fn every_production_clear_card_shows_its_stats_whole() {
        let expected = challenges::production_registry()
            .iter()
            .map(|d| 1 + usize::from(d.hard.is_some()))
            .sum::<usize>()
            + moments::production_registry()
                .iter()
                .map(|d| 1 + usize::from(d.hard.is_some()))
                .sum::<usize>()
            + sets::production_registry().len();
        let cards = clear_cards();
        assert!(!cards.is_empty());
        assert_eq!(cards.len(), expected * DATES.len());
        for (path, card) in &cards {
            println!("Checking {path}");
            cards::assert_stats_fit(&card.stats);
        }
        println!("Checked {} production clear cards", cards.len());
    }

    #[test]
    #[ignore = "writes clear card preview PNGs"]
    fn write_clear_previews() {
        let Ok(dir) = std::env::var("OG_PREVIEW_DIR") else {
            return;
        };
        for (name, card) in clear_cards() {
            let path = std::path::Path::new(&dir).join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, cards::profile_card(&card).unwrap()).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use sqlx::PgPool;
    use tower::ServiceExt as _;

    const ART_PATH: &str = "/media/customizations/{kind}/{file}";

    fn art_router_at(now: chrono::DateTime<chrono::Utc>) -> axum::Router {
        axum::Router::new().route(
            ART_PATH,
            axum::routing::get(
                move |Path((kind, file)): Path<(String, String)>| async move {
                    customization_art_at(&kind, &file, now)
                },
            ),
        )
    }

    async fn art_get(
        router: &axum::Router,
        path: &str,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        assert!(!parts.headers.contains_key(header::SET_COOKIE), "{path}");
        (
            parts.status,
            parts.headers,
            axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
    }

    async fn assert_art(router: &axum::Router, path: &str, bytes: &[u8]) {
        let (status, headers, body) = art_get(router, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .unwrap_or_else(|| panic!("{path}")),
            "image/svg+xml",
            "{path}"
        );
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .unwrap_or_else(|| panic!("{path}")),
            "public, max-age=3600",
            "{path}"
        );
        assert_eq!(body, bytes, "{path}");
    }

    #[tokio::test]
    async fn customization_art_serves_exact_catalog() {
        const SEASON_ONE: [&str; 14] = [
            "heads/starter-ladder.svg",
            "heads/survive-box.svg",
            "heads/giant-slayer.svg",
            "heads/max-snake.svg",
            "heads/clean-sweep.svg",
            "heads/occupy-corners.svg",
            "heads/double-kill.svg",
            "heads/season-one.svg",
            "tails/survive-box.svg",
            "tails/giant-slayer.svg",
            "tails/max-snake.svg",
            "tails/clean-sweep.svg",
            "tails/perfect-frame.svg",
            "tails/double-kill.svg",
        ];
        let production = axum::Router::new().route(ART_PATH, axum::routing::get(customization_art));
        let after = art_router_at(
            crate::customizations::season1::RELEASE_FEB_05 + chrono::Duration::hours(1),
        );
        for (dir, total, legacy) in [("heads", 109, 101), ("tails", 89, 83)] {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/customizations/catalog_art")
                .join(dir);
            let mut counts = (0, 0);
            for entry in std::fs::read_dir(root).unwrap() {
                let file = entry.unwrap().path();
                let name = format!("{dir}/{}", file.file_name().unwrap().to_str().unwrap());
                let path = format!("/media/customizations/{name}");
                let bytes = std::fs::read(file).unwrap();
                assert_art(&after, &path, &bytes).await;
                counts.0 += 1;
                if !SEASON_ONE.contains(&name.as_str()) {
                    assert_art(&production, &path, &bytes).await;
                    counts.1 += 1;
                }
            }
            assert_eq!(counts, (total, legacy), "{dir}");
        }
    }

    #[tokio::test]
    async fn customization_art_hides_unreleased_and_aliases() {
        let before = art_router_at(crate::customizations::release::utc(1_797_000_000));
        let missing = art_get(&before, "/media/customizations/heads/not-a-slug.svg").await;
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
        assert!(missing.2.is_empty());
        for file in [
            "heads/survive-box.svg",
            "other/antelope.svg",
            "heads/antelope",
            "heads/viper.svg",
            "heads/pruzze-special.svg",
            "tails/pruzze-special.svg",
            "tails/rattler.svg",
        ] {
            assert_eq!(
                art_get(&before, &format!("/media/customizations/{file}")).await,
                missing,
                "{file}"
            );
        }
        let after = art_router_at(
            crate::customizations::season1::RELEASE_JAN_01 + chrono::Duration::hours(1),
        );
        assert_art(
            &after,
            "/media/customizations/heads/survive-box.svg",
            include_bytes!("../customizations/catalog_art/heads/survive-box.svg"),
        )
        .await;
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn customization_art_is_mounted_without_sessions(pool: PgPool) {
        let router = crate::routes::routes(AppState::test_from_pool(pool))
            .unwrap()
            .into_router();
        assert_art(
            &router,
            &Head::Viper.image_url(),
            include_bytes!("../customizations/catalog_art/heads/rattler.svg"),
        )
        .await;
        let (status, _, body) =
            art_get(&router, "/media/customizations/heads/not-a-slug.svg").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.is_empty());
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn catalog_pngs_are_public_strict_and_cached(pool: PgPool) {
        let state = AppState::test_from_pool(pool);
        // DEV-2742: `Head::ALL.last()` is now the gated Season One head
        // (404 until 2027-02-05); Beluga is Standard, rewarded by
        // nothing, live at every wall clock.
        let slug = Head::Beluga.slug();
        let path = format!("/og/customizations/heads/{slug}.png");
        ART_FAIL_ONCE.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = get(&state, &path).await;
        assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(failed.cache_control.is_none());
        let before = ART_RENDER_COUNT.load(std::sync::atomic::Ordering::SeqCst);
        let requests = (0..8).map(|_| get(&state, &path));
        let replies = futures::future::join_all(requests).await;
        assert_eq!(
            ART_RENDER_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            before + 1
        );
        for reply in &replies {
            assert_eq!(reply.body, replies[0].body);
        }
        // DEV-2742: the sweep covers every LIVE item — the exact
        // `item_live` call the route's own gate makes — so the assertion
        // ("every live item renders 200") is valid at every wall clock.
        // The Season 1 items' 404-before/200-after is pinned at the
        // predicate level (`season1_art_route_predicate`), never at
        // wall-clock routes.
        for (kind, item_kind, slugs) in [
            (
                "heads",
                Head::KIND,
                Head::ALL.iter().map(|h| h.slug()).collect::<Vec<_>>(),
            ),
            (
                "tails",
                Tail::KIND,
                Tail::ALL.iter().map(|t| t.slug()).collect::<Vec<_>>(),
            ),
        ] {
            for slug in slugs {
                if !crate::customizations::release::item_live(
                    crate::customizations::challenges::production_registry(),
                    item_kind,
                    slug,
                    chrono::Utc::now(),
                ) {
                    continue;
                }
                let reply = get(&state, &format!("/og/customizations/{kind}/{slug}.png")).await;
                assert_eq!(reply.status, StatusCode::OK, "{kind}/{slug}");
                assert_eq!(reply.content_type.as_deref(), Some("image/png"));
                assert_eq!(
                    reply.cache_control.as_deref(),
                    Some("public, max-age=2592000")
                );
                let decoder = png::Decoder::new(std::io::Cursor::new(reply.body));
                let mut reader = decoder.read_info().unwrap();
                assert_eq!(
                    (
                        reader.info().width,
                        reader.info().height,
                        reader.info().color_type
                    ),
                    (128, 128, png::ColorType::Rgb)
                );
                let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
                reader.next_frame(&mut pixels).unwrap();
                assert!(
                    pixels
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .filter(|pixel| pixel[0] == 0xc1 && pixel[1] == 0x16 && pixel[2] == 0x55)
                        .count()
                        > 100,
                    "empty art: {kind}/{slug}"
                );
            }
        }
        assert!(std::ptr::eq(
            crate::og::board::shape(AssetKind::Head, "viper").unwrap(),
            arena::design_kit::catalog_shapes::find(AssetKind::Head, "rattler").unwrap(),
        ));
        let override_png = get(&state, "/og/customizations/heads/viper.png").await;
        let rattler = arena::design_kit::catalog_shapes::find(AssetKind::Head, "rattler")
            .expect("rattler catalog art");
        let source_png = crate::og::customization::render_shape(rattler).unwrap();
        assert_eq!(override_png.status, StatusCode::OK);
        assert_eq!(
            override_png.body, source_png,
            "viper must serve rattler art bytes"
        );
        for path in [
            "/og/customizations/other/default.png",
            "/og/customizations/heads/unknown.png",
            "/og/customizations/tails/default",
            "/og/customizations/heads/default.svg",
        ] {
            assert_eq!(get(&state, path).await.status, StatusCode::NOT_FOUND);
        }
    }

    struct Reply {
        status: StatusCode,
        content_type: Option<String>,
        cache_control: Option<String>,
        body: Vec<u8>,
    }

    async fn get(state: &AppState, uri: &str) -> Reply {
        let response = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let header = |name| {
            response
                .headers()
                .get(name)
                .map(|v: &axum::http::HeaderValue| v.to_str().unwrap().to_string())
        };
        let (content_type, cache_control) =
            (header(header::CONTENT_TYPE), header(header::CACHE_CONTROL));
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        Reply {
            status,
            content_type,
            cache_control,
            body,
        }
    }

    fn assert_card(reply: &Reply, max_age: u32) {
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.content_type.as_deref(), Some("image/png"));
        assert_eq!(
            reply.cache_control.as_deref(),
            Some(format!("public, max-age={max_age}").as_str())
        );
        let decoder = png::Decoder::new(std::io::Cursor::new(reply.body.clone()));
        let info = decoder.read_info().unwrap();
        assert_eq!((info.info().width, info.info().height), (1200, 630));
    }

    /// A finished duel: "Early Bird" joined first but placed 2nd and died on
    /// turn 3; "Late Comer" won. Frames for turns 0-4.
    async fn fixture_duel(pool: &PgPool, status: &str) -> (Uuid, [Uuid; 2]) {
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ('og-owner-' || gen_random_uuid())
             RETURNING user_id",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'standard', $1) RETURNING game_id",
        )
        .bind(status)
        .fetch_one(pool)
        .await
        .unwrap();
        let mut ids = [Uuid::nil(); 2];
        for (i, (name, placement)) in [("Early Bird", 2), ("Late Comer", 1)]
            .into_iter()
            .enumerate()
        {
            let snake_id: Uuid = sqlx::query_scalar(
                "INSERT INTO battlesnakes (user_id, name, url, color, head, tail)
                 VALUES ($1, $2, 'https://example.com', '#ff3d8a', 'bendr', 'bolt')
                 RETURNING battlesnake_id",
            )
            .bind(user_id)
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap();
            ids[i] = sqlx::query_scalar(
                "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement, created_at)
                 VALUES ($1, $2, $3, NOW() + make_interval(secs => $4)) RETURNING game_battlesnake_id",
            )
            .bind(game_id)
            .bind(snake_id)
            .bind((status == "finished").then_some(placement))
            .bind(i as f64)
            .fetch_one(pool)
            .await
            .unwrap();
        }
        for turn in 0..=4 {
            let death =
                (turn >= 3).then(|| serde_json::json!({"Cause": "wall-collision", "Turn": 3}));
            let frame = serde_json::json!({
                "Turn": turn,
                "Snakes": [
                    {"ID": ids[0].to_string(), "Name": "Early Bird",
                     "Body": [{"X": 1, "Y": 1 + turn}, {"X": 1, "Y": turn}],
                     "Color": "#3ddba0", "HeadType": "smile", "TailType": "curled", "Death": death},
                    {"ID": ids[1].to_string(), "Name": "Late Comer",
                     "Body": [{"X": 9, "Y": 9 - turn}, {"X": 9, "Y": 10 - turn}],
                     "Color": "#ff3d8a", "HeadType": "bendr", "TailType": "bolt", "Death": null}
                ],
                "Food": [{"X": 5, "Y": 5}],
                "Hazards": []
            });
            sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
                .bind(game_id)
                .bind(turn)
                .bind(frame)
                .execute(pool)
                .await
                .unwrap();
        }
        (game_id, ids)
    }

    /// A player ("OG Player") with one ranked snake ("Card Shark": 12 games on
    /// "OG Ladder") that won a one-match tournament ("OG Cup").
    struct World {
        user_id: Uuid,
        snake_id: Uuid,
        leaderboard_id: Uuid,
        entry_id: Uuid,
        tournament_id: Uuid,
    }

    async fn fixture_world(pool: &PgPool) -> World {
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username, display_name)
             VALUES ('og-player', 'OG Player') RETURNING user_id",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let snake_id: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, color, head, tail)
             VALUES ($1, 'Card Shark', 'https://example.com', '#3ddba0', 'bendr', 'bolt')
             RETURNING battlesnake_id",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('OG Ladder') RETURNING leaderboard_id",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let entry_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, public_sigma, public_mu)
             VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2, 12, 0, 33.3) RETURNING leaderboard_entry_id",
        )
        .bind(leaderboard_id)
        .bind(snake_id)
        .fetch_one(pool)
        .await
        .unwrap();
        crate::routes::test_support::register_snake_entries(pool, snake_id).await;
        let tournament_id: Uuid = sqlx::query_scalar(
            "INSERT INTO tournaments (name, user_id, status) VALUES ('OG Cup', $1, 'completed')
             RETURNING tournament_id",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tournament_registrations (tournament_id, battlesnake_id, user_id, seed)
             VALUES ($1, $2, $3, 1)",
        )
        .bind(tournament_id)
        .bind(snake_id)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tournament_matches
                 (tournament_id, round, position, visual_column, visual_row, winner_id)
             VALUES ($1, 1, 0, 0, 0, $2)",
        )
        .bind(tournament_id)
        .bind(snake_id)
        .execute(pool)
        .await
        .unwrap();
        World {
            user_id,
            snake_id,
            leaderboard_id,
            entry_id,
            tournament_id,
        }
    }

    fn stats(card: &ProfileCard) -> Vec<(&str, &str)> {
        card.stats
            .iter()
            .map(|s| (s.label.as_str(), s.value.as_str()))
            .collect()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn serves_entity_cards_and_404s_unknown_ones(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;
        for path in [
            snake_card_path(w.snake_id),
            entry_card_path(w.leaderboard_id, w.entry_id),
            leaderboard_card_path(w.leaderboard_id),
            player_card_path(w.user_id),
            tournament_card_path(w.tournament_id),
        ] {
            assert_card(&get(&state, &path).await, HOUR);
        }

        let nobody = Uuid::new_v4();
        for path in [
            snake_card_path(nobody),
            entry_card_path(w.leaderboard_id, nobody),
            // A real entry under the wrong leaderboard.
            entry_card_path(nobody, w.entry_id),
            format!("/og/leaderboards/not-a-uuid/entries/{}.png", w.entry_id),
            leaderboard_card_path(nobody),
            player_card_path(nobody),
            tournament_card_path(nobody),
            format!("/og/battlesnakes/{}", w.snake_id),
        ] {
            assert_eq!(
                get(&state, &path).await.status,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_cards_carry_the_record(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;

        let snake = load_snake_card(&state, w.snake_id, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snake.title, "Card Shark");
        assert_eq!(snake.subtitle, "by OG Player");
        assert_eq!(snake.highlight.as_deref(), Some("#1 on OG Ladder"));
        assert_eq!(
            stats(&snake),
            [("Games", "0"), ("Wins", "0"), ("Win rate", "—")]
        );
        assert_eq!(
            snake.avatar.and_then(|(h, _)| h).map(|h| h.file),
            Some("bendr")
        );
        assert_eq!(snake.accent, None);

        let entry = load_entry_card(
            &state,
            w.leaderboard_id,
            w.entry_id,
            &[],
            chrono::Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(entry.kicker, "OG Ladder leaderboard");
        assert_eq!(
            stats(&entry),
            [("Rank", "#1"), ("Rating", "33.3"), ("Games", "12")]
        );
        assert_eq!(entry.accent, None);

        let player = load_player_card(&state, w.user_id, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (player.title.as_str(), player.subtitle.as_str()),
            ("OG Player", "@og-player")
        );
        assert_eq!(player.stats[0].value, "1");
        assert_eq!(player.board.snakes.len(), 1);
        assert_eq!(player.board.snakes[0].head.map(|h| h.file), Some("bendr"));
    }

    /// DEV-2119: stored unreleased slugs render default art on the snake
    /// card (avatar and portrait) and the player card's lineup — grant
    /// holders included; past release, the real art returns.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn stored_unreleased_slugs_render_default_card_art(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let now = chrono::Utc::now();
        let fixture = vec![crate::customizations::challenges::ChallengeDef {
            slug: "fixture_antelope",
            name: "Fixture Antelope",
            description: "Test-only fixture rewarding an antelope head.",
            reward: Some(crate::customizations::challenges::ChallengeReward {
                head: Head::Antelope,
                tail: None,
            }),
            set: None,
            base: crate::customizations::challenges::ChallengeTierDef {
                name: "Base",
                setup: crate::customizations::challenges::SoloSetup { board: "7x7" },
                check: crate::customizations::challenges::ChallengeCheck::SurviveTurns {
                    turns: 10,
                },
            },
            hard: None,
            release: crate::customizations::release::Release::scheduled(
                None,
                now + chrono::Duration::hours(1),
            ),
        }];

        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username, display_name) \
             VALUES ('stored-slug-owner', 'Stored Slug Owner') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let snake_id: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, color, head, tail) \
             VALUES ($1, 'Stored Antelope', 'https://example.com', '#3ddba0', 'antelope', 'bolt') \
             RETURNING battlesnake_id",
        )
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();

        // Even WITH a grant, the unreleased stored slug renders default.
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) \
             VALUES ($1, 'head', 'antelope', 'admin') ON CONFLICT DO NOTHING",
        )
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();

        let card = load_snake_card(&state, snake_id, &fixture, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            card.avatar.and_then(|(h, _)| h).map(|h| h.file),
            Some("default"),
            "snake card avatar defaults the unreleased stored slug"
        );
        assert_eq!(
            card.board
                .snakes
                .first()
                .and_then(|s| s.head)
                .map(|h| h.file),
            Some("default"),
            "portrait board defaults the unreleased stored slug"
        );

        let player = load_player_card(&state, user_id, &fixture, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            player
                .board
                .snakes
                .first()
                .and_then(|s| s.head)
                .map(|h| h.file),
            Some("default"),
            "player card lineup defaults the unreleased stored slug"
        );

        // Featuring the snake takes the other lineup path, with the same gate.
        feature(&pool, user_id, &[snake_id]).await;
        let featured = load_player_card(&state, user_id, &fixture, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            featured.highlight.as_deref(),
            Some("Featuring Stored Antelope")
        );
        assert_eq!(
            featured.board.snakes[0].head.map(|h| h.file),
            Some("default"),
            "featured lineup defaults the unreleased stored slug"
        );

        // The leaderboard and tournament cards read the same stored slug
        // through `get_cosmetics_by_ids` — both must default it too
        // (DEV-2119 review round 1: these two loaders were the missed
        // render choke points for stored slugs).
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('Stored Slug Ladder') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, public_sigma, public_mu)
             VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2, 12, 0, 33.3)",
        )
        .bind(leaderboard_id)
        .bind(snake_id)
        .execute(&pool)
        .await
        .unwrap();
        crate::routes::test_support::register_snake_entries(&pool, snake_id).await;
        let ladder = load_leaderboard_card(&state, leaderboard_id, &fixture, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ladder.rows[0].snake.head.map(|h| h.file),
            Some("default"),
            "leaderboard card row defaults the unreleased stored slug"
        );

        let tournament_id: Uuid = sqlx::query_scalar(
            "INSERT INTO tournaments (name, user_id, status) VALUES ('Stored Slug Cup', $1, 'completed')
             RETURNING tournament_id",
        )
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tournament_registrations (tournament_id, battlesnake_id, user_id, seed)
             VALUES ($1, $2, $3, 1)",
        )
        .bind(tournament_id)
        .bind(snake_id)
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tournament_matches
                 (tournament_id, round, position, visual_column, visual_row, winner_id)
             VALUES ($1, 1, 0, 0, 0, $2)",
        )
        .bind(tournament_id)
        .bind(snake_id)
        .execute(&pool)
        .await
        .unwrap();
        let cup = load_tournament_card(&state, tournament_id, &fixture, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            cup.champion.as_ref().and_then(|c| c.head).map(|h| h.file),
            Some("default"),
            "tournament card champion defaults the unreleased stored slug"
        );
        assert_eq!(
            cup.entrants[0].head.map(|h| h.file),
            Some("default"),
            "tournament card entrant defaults the unreleased stored slug"
        );

        // Past release: the real art returns.
        let mut released = fixture;
        released[0].release = crate::customizations::release::Release::scheduled(
            None,
            now - chrono::Duration::hours(1),
        );
        let ungated = load_snake_card(&state, snake_id, &released, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ungated.avatar.and_then(|(h, _)| h).map(|h| h.file),
            Some("antelope")
        );
        assert_eq!(
            ungated
                .board
                .snakes
                .first()
                .and_then(|s| s.head)
                .map(|h| h.file),
            Some("antelope")
        );
        let ungated_player = load_player_card(&state, user_id, &released, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ungated_player.board.snakes[0].head.map(|h| h.file),
            Some("antelope"),
            "featured lineup renders the released stored slug"
        );
        let ungated_ladder = load_leaderboard_card(&state, leaderboard_id, &released, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ungated_ladder.rows[0].snake.head.map(|h| h.file),
            Some("antelope"),
            "leaderboard card row renders the released stored slug"
        );
        let ungated_cup = load_tournament_card(&state, tournament_id, &released, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ungated_cup.entrants[0].head.map(|h| h.file),
            Some("antelope"),
            "tournament card entrant renders the released stored slug"
        );
    }

    async fn feature(pool: &PgPool, owner: Uuid, snakes: &[Uuid]) {
        for snake in snakes {
            assert_eq!(
                battlesnake::feature_battlesnake(pool, *snake, owner)
                    .await
                    .unwrap(),
                battlesnake::FeatureBattlesnakeOutcome::Featured
            );
        }
    }

    async fn colored_snake(pool: &PgPool, owner: Uuid, name: &str, color: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, color)
             VALUES ($1, $2, 'https://example.com', $3) RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .bind(color)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn player(state: &AppState, user_id: Uuid) -> ProfileCard {
        load_player_card(state, user_id, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap()
    }

    fn lineup_colors(card: &ProfileCard) -> Vec<Color> {
        card.board.snakes.iter().map(|s| s.color).collect()
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn player_card_leads_with_featured_snakes(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        // Card Shark (#3ddba0) plus four: five snakes, of which a lineup draws four.
        let w = fixture_world(&pool).await;
        let alpha = colored_snake(&pool, w.user_id, "Alpha", "#ff0000").await;
        colored_snake(&pool, w.user_id, "Bravo", "#ffaa00").await;
        let delta = colored_snake(&pool, w.user_id, "Delta", "#00ffff").await;
        colored_snake(&pool, w.user_id, "Echo", "#ff00ff").await;
        let everyone: Vec<Color> = ["#ff0000", "#ffaa00", "#3ddba0", "#00ffff"]
            .map(snake_color)
            .to_vec();

        let plain = player(&state, w.user_id).await;
        assert_eq!(plain.highlight, None);
        assert_eq!(plain.accent, None);
        assert_eq!(plain.stats[0].value, "5");
        assert_eq!(lineup_colors(&plain), everyone);

        feature(&pool, w.user_id, &[delta, alpha]).await;
        let featured = player(&state, w.user_id).await;
        assert_eq!(featured.highlight.as_deref(), Some("Featuring Delta"));
        assert_eq!(featured.accent, Some(snake_color("#00ffff")));
        assert_eq!(
            lineup_colors(&featured),
            [snake_color("#00ffff"), snake_color("#ff0000")]
        );
        assert_eq!(stats(&featured)[0], ("Snakes", "5"));

        // The public route serves that card, not the plain lineup.
        let reply = get(&state, &player_card_path(w.user_id)).await;
        assert_card(&reply, HOUR);
        assert!(
            reply.body == cards::profile_card(&featured).unwrap(),
            "the served PNG is not the featured card"
        );
        assert!(
            reply.body != cards::profile_card(&plain).unwrap(),
            "the featured card renders like the plain one"
        );

        // Deleting every pick brings back the plain card.
        for snake in [delta, alpha] {
            battlesnake::delete_battlesnake(&pool, snake, w.user_id)
                .await
                .unwrap();
        }
        let after = player(&state, w.user_id).await;
        assert_eq!(after.highlight, None);
        assert_eq!(after.accent, None);
        assert_eq!(after.stats[0].value, "3");
        assert_eq!(
            lineup_colors(&after),
            ["#ffaa00", "#3ddba0", "#ff00ff"].map(snake_color)
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn player_card_accent_stays_visible(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;
        for (name, color) in [("Shadow", "#050505"), ("Broken", "not-a-color")] {
            let snake = colored_snake(&pool, w.user_id, name, color).await;
            feature(&pool, w.user_id, &[snake]).await;
            let card = player(&state, w.user_id).await;
            assert_eq!(card.highlight, Some(format!("Featuring {name}")));
            assert_eq!(card.accent, Some(palette::pink()), "{color}");
            battlesnake::unfeature_battlesnake(&pool, snake, w.user_id)
                .await
                .unwrap();
        }
    }

    /// The player card is public and cached: featuring a snake must not name
    /// the private ladder it plays on.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_player_card_never_names_a_private_ladder(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;
        let private = crate::models::private_leaderboard::create(
            &pool,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Secret Ladder".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 4,
            },
        )
        .await
        .unwrap();
        leaderboard::get_or_create_entry(&pool, private, w.snake_id)
            .await
            .unwrap()
            .expect("live snake joins");
        feature(&pool, w.user_id, &[w.snake_id]).await;

        let card = format!("{:?}", player(&state, w.user_id).await);
        assert!(card.contains("Featuring Card Shark"), "{card}");
        assert!(!card.contains("Secret Ladder"), "{card}");
    }

    /// Social cards are public, so a snake's best rank never names a private
    /// ladder — even when that's where it ranks highest.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn snake_card_skips_private_ladders(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;
        let private = crate::models::private_leaderboard::create(
            &pool,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Secret Ladder".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 4,
            },
        )
        .await
        .unwrap();
        let entry = leaderboard::get_or_create_entry(&pool, private, w.snake_id)
            .await
            .unwrap()
            .expect("live snake joins");
        sqlx::query(
            "UPDATE leaderboard_entries SET games_played = 50, public_sigma = 0, public_mu = 99
             WHERE leaderboard_entry_id = $1",
        )
        .bind(entry.leaderboard_entry_id)
        .execute(&pool)
        .await
        .unwrap();

        let snake = load_snake_card(&state, w.snake_id, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snake.highlight.as_deref(), Some("#1 on OG Ladder"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn leaderboard_and_tournament_cards_list_their_snakes(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;

        let ladder = load_leaderboard_card(&state, w.leaderboard_id, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ladder.title, "OG Ladder");
        assert_eq!(ladder.stats[0].value, "1");
        let row = &ladder.rows[0];
        assert_eq!((row.rank, row.rating.as_str()), (1, "33.3"));
        assert_eq!(row.snake.name, "Card Shark");
        assert_eq!(row.snake.owner, "OG Player");
        assert_eq!(row.snake.head.map(|h| h.file), Some("bendr"));

        let cup = load_tournament_card(&state, w.tournament_id, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cup.status, ("COMPLETE".to_string(), false));
        assert_eq!(cup.subtitle, "1 snake · Single game");
        assert_eq!(
            cup.champion.as_ref().map(|c| c.name.as_str()),
            Some("Card Shark")
        );
        assert_eq!(cup.entrants.len(), 1);
        assert!(cup.entrants[0].champion);

        // Participants-only tournaments are invisible to anonymous scrapers.
        sqlx::query(
            "UPDATE tournaments SET visibility = 'participants_only' WHERE tournament_id = $1",
        )
        .bind(w.tournament_id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            load_tournament_card(&state, w.tournament_id, &[], chrono::Utc::now())
                .await
                .unwrap()
                .is_none()
        );
        let reply = get(&state, &tournament_card_path(w.tournament_id)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }

    /// Ended-season ladder cards tombstone deleted snakes: neutral name, no
    /// owner, the gray fallback colour and the default head shape — and the
    /// skip-empty-owner layout still renders.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn leaderboard_card_tombstones_deleted_snakes(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;
        sqlx::query(
            "UPDATE leaderboard_seasons
             SET starts_at = clock_timestamp() - interval '30 days',
                 ends_at = clock_timestamp() - interval '1 day'
             WHERE leaderboard_id = $1",
        )
        .bind(w.leaderboard_id)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            crate::models::battlesnake::delete_battlesnake(&pool, w.snake_id, w.user_id)
                .await
                .unwrap(),
            crate::models::battlesnake::DeleteBattlesnakeOutcome::Deleted
        );

        let card = load_leaderboard_card(&state, w.leaderboard_id, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        let row = &card.rows[0];
        assert_eq!(row.snake.name, "Deleted snake");
        assert!(row.snake.owner.is_empty());
        assert_eq!(row.snake.color, palette::snake_fallback());
        // The cosmetics lookup skips deleted snakes, so the head falls back
        // to the default catalog shape — the same 'static entry
        // `shape(AssetKind::Head, "")` returns, never `None`.
        assert!(std::ptr::eq(
            row.snake.head.unwrap(),
            shape(AssetKind::Head, "").unwrap()
        ));
        // Guards the skip-empty-owner centering change.
        cards::leaderboard_card(&card).unwrap();
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entity_pages_point_at_their_cards(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;
        for (page, card) in [
            (
                format!("/battlesnakes/{}/profile", w.snake_id),
                snake_card_path(w.snake_id),
            ),
            (
                format!("/leaderboards/{}/entries/{}", w.leaderboard_id, w.entry_id),
                entry_card_path(w.leaderboard_id, w.entry_id),
            ),
            (
                format!("/leaderboards/{}", w.leaderboard_id),
                leaderboard_card_path(w.leaderboard_id),
            ),
            ("/users/og-player".to_string(), player_card_path(w.user_id)),
            (
                format!("/tournaments/{}", w.tournament_id),
                tournament_card_path(w.tournament_id),
            ),
        ] {
            let reply = get(&state, &page).await;
            assert_eq!(reply.status, StatusCode::OK, "{page}");
            let html = String::from_utf8(reply.body).unwrap();
            let tag =
                format!(r#"<meta property="og:image" content="http://localhost:3000{card}">"#);
            assert!(html.contains(&tag), "{page} should point at {card}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn private_tournament_pages_keep_the_default_card(pool: PgPool) {
        use crate::routes::test_support::{
            create_user_session, session_user_id, signed_session_cookie,
        };
        let state = AppState::test_from_pool(pool.clone());
        let w = fixture_world(&pool).await;
        // The owner can see their participants-only tournament, but a scraper
        // can't, so the page must not link a card that 404s.
        let session_id = create_user_session(&pool, 888002, false).await;
        sqlx::query(
            "UPDATE tournaments SET visibility = 'participants_only', user_id = $2
             WHERE tournament_id = $1",
        )
        .bind(w.tournament_id)
        .bind(session_user_id(&pool, session_id).await)
        .execute(&pool)
        .await
        .unwrap();
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            signed_session_cookie(&state, session_id)
        );
        let response = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(
                Request::get(format!("/tournaments/{}", w.tournament_id))
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains(
            r#"<meta property="og:image" content="http://localhost:3000/og/default.png">"#
        ));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn serves_the_default_card(pool: PgPool) {
        let state = AppState::test_from_pool(pool);
        assert_card(&get(&state, "/og/default.png").await, DAY);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn serves_game_cards_and_404s_unknown_ones(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let (game_id, _) = fixture_duel(&pool, "finished").await;

        let plain = get(&state, &format!("/og/games/{game_id}.png")).await;
        assert_card(&plain, DAY);
        let spoiled = get(
            &state,
            &format!("/og/games/{game_id}.png?showSpoilers=true"),
        )
        .await;
        assert_card(&spoiled, DAY);
        assert_ne!(plain.body, spoiled.body, "spoilers must change the card");

        for missing in [
            format!("/og/games/{}.png", Uuid::new_v4()),
            format!("/og/games/{game_id}"),
            "/og/games/not-a-game.png".to_string(),
        ] {
            assert_eq!(
                get(&state, &missing).await.status,
                StatusCode::NOT_FOUND,
                "{missing}"
            );
        }

        let (running, _) = fixture_duel(&pool, "running").await;
        assert_card(
            &get(&state, &format!("/og/games/{running}.png")).await,
            LIVE_MAX_AGE,
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn spoiler_free_game_cards_give_nothing_away(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let (game_id, _) = fixture_duel(&pool, "finished").await;

        let card = load_game_card(&state, game_id, false, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(!card.spoilers);
        // Join order, not placement order; no placements; no turn count.
        let names: Vec<&str> = card.roster.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Early Bird", "Late Comer"]);
        assert!(card.roster.iter().all(|r| r.placement.is_none()));
        assert_eq!(card.turns, None);
        // The turn-2 board, with everyone alive, in what they wore that game.
        assert_eq!(card.board.snakes[0].body, vec![(1, 3), (1, 2)]);
        assert!(card.board.snakes.iter().all(|s| !s.eliminated));
        assert_eq!(card.roster[0].head.map(|h| h.file), Some("smile"));
        assert_eq!(
            card.roster[0].color,
            crate::og::canvas::rgb(0x3d, 0xdb, 0xa0)
        );

        // A spoiler request on an unfinished game stays spoiler-free.
        sqlx::query("UPDATE games SET status = 'running' WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        let running = load_game_card(&state, game_id, true, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(!running.spoilers);
        assert!(running.roster.iter().all(|r| r.placement.is_none()));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn game_page_titles_list_snakes_in_join_order(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let (game_id, _) = fixture_duel(&pool, "finished").await;
        let page = get(&state, &format!("/games/{game_id}")).await;
        let html = String::from_utf8(page.body).unwrap();
        // The winner ("Late Comer") joined second, so it isn't named first.
        let title = html
            .split("<title>")
            .nth(1)
            .and_then(|rest| rest.split("</title>").next());
        assert_eq!(title, Some("Early Bird vs Late Comer — Battlesnake"));
        assert!(html.contains(r#"<meta property="og:title" content="Early Bird vs Late Comer">"#));
        assert!(html.contains(&format!(
            r#"<meta property="og:image" content="http://localhost:3000/og/games/{game_id}.png">"#
        )));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn spoiler_game_cards_show_the_result(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let (game_id, _) = fixture_duel(&pool, "finished").await;

        let card = load_game_card(&state, game_id, true, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(card.spoilers);
        let roster: Vec<(&str, Option<i32>)> = card
            .roster
            .iter()
            .map(|r| (r.name.as_str(), r.placement))
            .collect();
        assert_eq!(roster, [("Late Comer", Some(1)), ("Early Bird", Some(2))]);
        assert_eq!(card.turns, Some(4));
        // The final board, with the loser faded.
        assert_eq!(card.board.snakes[0].body, vec![(1, 5), (1, 4)]);
        assert!(card.board.snakes[0].eliminated);
        assert!(!card.board.snakes[1].eliminated);

        assert!(
            load_game_card(&state, Uuid::new_v4(), true, &[], chrono::Utc::now())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn png_ids_need_the_extension_and_a_uuid() {
        let id = Uuid::new_v4();
        assert_eq!(png_id(&format!("{id}.png")).ok(), Some(id));
        assert!(png_id(&id.to_string()).is_err());
        assert!(png_id(&format!("{id}.jpg")).is_err());
        assert!(png_id("nope.png").is_err());
    }

    #[test]
    fn game_card_paths_carry_the_spoiler_opt_in() {
        let id = Uuid::nil();
        assert_eq!(
            game_card_path(id, false),
            "/og/games/00000000-0000-0000-0000-000000000000.png"
        );
        assert_eq!(
            game_card_path(id, true),
            "/og/games/00000000-0000-0000-0000-000000000000.png?showSpoilers=true"
        );
    }

    fn frame(json: serde_json::Value) -> EngineGameFrame {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn spoiler_free_boards_hide_deaths() {
        let f = frame(serde_json::json!({
            "Turn": 2,
            "Snakes": [
                {"ID": "a", "Name": "A", "Body": [{"X": 1, "Y": 3}, {"X": 1, "Y": 2}],
                 "Color": "#ff0000", "HeadType": "bendr", "TailType": "bolt",
                 "Death": {"Cause": "wall-collision", "Turn": 2}},
                {"ID": "b", "Name": "B", "Body": [{"X": 5, "Y": 5}], "Color": "nope"}
            ],
            "Food": [{"X": 0, "Y": 0}],
            "Hazards": [{"X": 4, "Y": 4}]
        }));
        let hidden = board(11, 11, Some(&f), false);
        assert!(hidden.snakes.iter().all(|s| !s.eliminated));
        let shown = board(11, 11, Some(&f), true);
        assert!(shown.snakes[0].eliminated && !shown.snakes[1].eliminated);

        assert_eq!(shown.snakes[0].body, vec![(1, 3), (1, 2)]);
        assert_eq!(shown.snakes[0].head.map(|h| h.file), Some("bendr"));
        assert_eq!(shown.snakes[0].tail.map(|t| t.file), Some("bolt"));
        assert_eq!(shown.snakes[1].head.map(|h| h.file), Some("default"));
        assert_eq!(shown.food, vec![(0, 0)]);
        assert_eq!(shown.hazards, vec![(4, 4)]);

        let empty = board(7, 7, None, true);
        assert!(empty.snakes.is_empty());
        assert_eq!((empty.width, empty.height), (7, 7));
    }

    /// DEV-1981 review pin: the social card reads `turns` through
    /// `get_latest_frame`/`get_turn_frames_page`, so pruning a game must not
    /// change what its card shows (task: every reader of `models/turn.rs`
    /// must handle pruned games or touch only games inside retention; this
    /// endpoint takes any game id). The spoiler-free card loses its opening
    /// board and the spoiler card loses its final board and turn count.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn game_card_identical_before_and_after_prune(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let old = chrono::Utc::now() - chrono::Duration::days(40);
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status, created_at, updated_at)
             VALUES ('11x11', 'Solo', 'finished', $1, $1) RETURNING game_id",
        )
        .bind(old)
        .fetch_one(&pool)
        .await
        .unwrap();
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ('og-prune') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let snake_id: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, visibility)
             VALUES ($1, 'OG Prune', 'http://snake', 'public') RETURNING battlesnake_id",
        )
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let gb_id: Uuid = sqlx::query_scalar(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, created_at)
             VALUES ($1, $2, $3) RETURNING game_battlesnake_id",
        )
        .bind(game_id)
        .bind(snake_id)
        .bind(old)
        .fetch_one(&pool)
        .await
        .unwrap();
        for turn in 0..3 {
            let frame = serde_json::json!({
                "Turn": turn,
                "Snakes": [{
                    "ID": gb_id.to_string(), "Name": "OG Prune", "Health": 90,
                    "Body": [{"X": 5, "Y": 5}, {"X": 5, "Y": 4}],
                    "Color": "#123456", "HeadType": "beluga", "TailType": "curled",
                    "Latency": "42", "Shout": "", "Death": null
                }],
                "Food": [{"X": 9, "Y": 9}],
                "Hazards": []
            });
            sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
                .bind(game_id)
                .bind(turn)
                .bind(frame)
                .execute(&pool)
                .await
                .unwrap();
        }
        crate::native_backup::archive_native_game(&state, game_id)
            .await
            .unwrap();

        let opening_before = load_game_card(&state, game_id, false, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        let final_before = load_game_card(&state, game_id, true, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(
            !opening_before.board.snakes.is_empty(),
            "fixture draws a board"
        );
        assert_eq!(final_before.turns, Some(2), "fixture shows the final turn");

        crate::turn_retention::prune_game_turns(&state, game_id)
            .await
            .unwrap();
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM turns WHERE game_id = $1")
            .bind(game_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0, "fixture was actually pruned");

        let opening_after = load_game_card(&state, game_id, false, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        let final_after = load_game_card(&state, game_id, true, &[], chrono::Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            format!("{opening_after:?}"),
            format!("{opening_before:?}"),
            "spoiler-free card changed after pruning"
        );
        assert_eq!(
            format!("{final_after:?}"),
            format!("{final_before:?}"),
            "spoiler card changed after pruning"
        );
    }

    async fn share_user(pool: &PgPool, github_id: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("og-earn-{github_id}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn share_snake(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn share_earn(
        pool: &PgPool,
        user_id: Uuid,
        slug: &str,
        snake: Option<Uuid>,
        game: Option<Uuid>,
        live: bool,
    ) {
        sqlx::query(
            "INSERT INTO achievement_earns (user_id, achievement, battlesnake_id, game_id, live, earned_at)
             VALUES ($1, $2, $3, $4, $5, TIMESTAMPTZ '2026-10-31 12:00:00+00')",
        )
        .bind(user_id)
        .bind(slug)
        .bind(snake)
        .bind(game)
        .bind(live)
        .execute(pool)
        .await
        .unwrap();
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievement_card_serves_pngs_and_404s(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let owner = share_user(&pool, 2120901).await;
        share_earn(&pool, owner, "first_win", None, None, false).await;

        assert_card(
            &get(&state, &achievement_card_path("first_win", owner)).await,
            HOUR,
        );
        // Unknown slug and unknown earner.
        for path in [
            achievement_card_path("nope", owner),
            achievement_card_path("first_win", Uuid::new_v4()),
            format!("/og/achievements/first_win/{owner}"),
        ] {
            assert_eq!(
                get(&state, &path).await.status,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }

    /// The card carries the earn itself — achievement, owner, date, snake —
    /// and nothing about the game, so a hidden game is indistinguishable
    /// from a public one on the card.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievement_card_carries_the_earn_and_no_game(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());

        // A backfilled earn: no snake, still a finished-looking card.
        let backfilled = share_user(&pool, 2120911).await;
        share_earn(&pool, backfilled, "first_win", None, None, false).await;
        let earn =
            crate::routes::achievements::load_earn(&state.db, backfilled, Achievement::FirstWin)
                .await
                .unwrap()
                .unwrap();
        let card = achievement_profile_card(&earn);
        assert_eq!(card.kicker, "Achievement");
        assert_eq!(card.title, "First Win");
        assert_eq!(card.subtitle, "Unlocked by og-earn-2120911");
        assert_eq!(
            stats(&card),
            [("Unlocked", "Oct 31, 2026"), ("Reward", "Frog")]
        );
        assert_eq!(card.highlight, None);
        assert_eq!(card.accent, None);

        // A live earn with its snake.
        let winner = share_user(&pool, 2120912).await;
        let winner_snake = share_snake(&pool, winner, "card earning snake").await;
        let live_game: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', 'finished', NOW()) RETURNING game_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) VALUES ($1, $2, 1)",
        )
        .bind(live_game)
        .bind(winner_snake)
        .execute(&pool)
        .await
        .unwrap();
        share_earn(
            &pool,
            winner,
            "first_win",
            Some(winner_snake),
            Some(live_game),
            true,
        )
        .await;
        let earn = crate::routes::achievements::load_earn(&state.db, winner, Achievement::FirstWin)
            .await
            .unwrap()
            .unwrap();
        let card = achievement_profile_card(&earn);
        assert!(card.subtitle.contains("card earning snake"));
        assert_eq!(
            card.avatar.and_then(|(h, _)| h).map(|h| h.file),
            Some("frog")
        );

        // A private-leaderboard game: the card still serves, and no field
        // names the opponent, the game, or a replay path.
        let private_owner = share_user(&pool, 2120913).await;
        let private_snake = share_snake(&pool, private_owner, "card private snake").await;
        let rival = share_user(&pool, 2120914).await;
        let rival_snake = share_snake(&pool, rival, "Private Opponent").await;
        let private_game: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', 'finished', NOW()) RETURNING game_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) VALUES ($1, $2, 1), ($1, $3, 2)",
        )
        .bind(private_game)
        .bind(private_snake)
        .bind(rival_snake)
        .execute(&pool)
        .await
        .unwrap();
        let private_lb = crate::models::private_leaderboard::create(
            &pool,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: "Hidden".to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap();
        leaderboard::create_leaderboard_game(&pool, private_lb, private_game)
            .await
            .unwrap();
        share_earn(
            &pool,
            private_owner,
            "first_win",
            Some(private_snake),
            Some(private_game),
            true,
        )
        .await;

        let earn =
            crate::routes::achievements::load_earn(&state.db, private_owner, Achievement::FirstWin)
                .await
                .unwrap()
                .unwrap();
        let card = achievement_profile_card(&earn);
        let haystacks = [
            card.kicker.as_str(),
            card.title.as_str(),
            card.subtitle.as_str(),
            card.highlight.as_deref().unwrap_or_default(),
        ];
        let stat_values: Vec<&str> = card.stats.iter().map(|s| s.value.as_str()).collect();
        for haystack in haystacks.iter().chain(stat_values.iter()) {
            assert!(
                !haystack.contains("Private Opponent"),
                "opponent leaked: {haystack}"
            );
            assert!(
                !haystack.contains(&private_game.to_string()),
                "game id leaked"
            );
            assert!(!haystack.contains("/games/"), "replay path leaked");
        }
        // Control: the earn is real and the card serves over HTTP.
        assert_card(
            &get(&state, &achievement_card_path("first_win", private_owner)).await,
            HOUR,
        );
    }

    /// DEV-2742: the one predicate gating BOTH the Season 1 SVG art route
    /// (`/media/customizations/...`) and the OG PNG route, with the REAL
    /// production registry. Pinned at the pure level, never at
    /// wall-clock routes: pre-release false / post-release true, plus
    /// the `from_slug` resolution the OG route's URL formatting needs.
    #[test]
    fn season1_art_route_predicate() {
        use crate::customizations::release::utc;

        let pre = utc(1_797_000_000); // 2026-12-15: before everything
        let post = crate::customizations::season1::RELEASE_JAN_01 + chrono::Duration::hours(1);
        let challenges = crate::customizations::challenges::production_registry();

        assert!(!crate::customizations::release::item_live(
            challenges,
            Head::KIND,
            "survive-box",
            pre
        ));
        assert!(crate::customizations::release::item_live(
            challenges,
            Head::KIND,
            "survive-box",
            post
        ));
        // The set-rewarded item (starter-ladder) gates the same way.
        assert!(!crate::customizations::release::item_live(
            challenges,
            Head::KIND,
            "starter-ladder",
            pre
        ));
        assert!(crate::customizations::release::item_live(
            challenges,
            Head::KIND,
            "starter-ladder",
            post
        ));
        // The OG PNG URL resolves for a known Season 1 slug (the
        // from_slug half of customization_png_url).
        assert!(customization_png_url(AssetKind::Head, "survive-box").is_some());
        assert!(customization_png_url(AssetKind::Tail, "perfect-frame").is_some());
        // The art route hosts the same slugs.
        assert!(crate::customizations::catalog_art::svg(AssetKind::Head, "survive-box").is_some());
        assert!(
            crate::customizations::catalog_art::svg(AssetKind::Tail, "perfect-frame").is_some()
        );
    }

    // ------------------------------------------------------------------
    // DEV-2868: clear/set completion share cards
    // ------------------------------------------------------------------

    /// 2027-03-01T00:00:00Z — after every Season 1 release.
    const CLEAR_ALL_LIVE_NOW: chrono::DateTime<chrono::Utc> =
        crate::customizations::release::utc(1_803_859_200);

    async fn clear_share_user(pool: &PgPool, github_id: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("og-clear-{github_id}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn clear_share_snake(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_clear_share_challenge_clear(
        pool: &PgPool,
        user_id: Uuid,
        challenge: &str,
        tier: &str,
        snake: Option<Uuid>,
    ) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO challenge_clears (user_id, challenge, tier, battlesnake_id, game_id, turn_number, earned_at)
             VALUES ($1, $2, $3, $4, NULL, 30, TIMESTAMPTZ '2027-01-02 12:00:00+00')
             RETURNING challenge_clear_id",
        )
        .bind(user_id)
        .bind(challenge)
        .bind(tier)
        .bind(snake)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_clear_share_moment_clear(
        pool: &PgPool,
        user_id: Uuid,
        moment: &str,
        tier: &str,
        snake: Option<Uuid>,
    ) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO moment_clears (user_id, moment, tier, battlesnake_id, game_id, turn_number, earned_at)
             VALUES ($1, $2, $3, $4, NULL, 30, TIMESTAMPTZ '2027-01-02 12:00:00+00')
             RETURNING moment_clear_id",
        )
        .bind(user_id)
        .bind(moment)
        .bind(tier)
        .bind(snake)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_clear_share_set_clear(pool: &PgPool, user_id: Uuid, set_slug: &str) -> Uuid {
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn clear_cards_render_and_carry_the_core(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let now = CLEAR_ALL_LIVE_NOW;

        // A challenge base clear with its snake.
        let owner = clear_share_user(&pool, 2132101).await;
        let owner_snake = clear_share_snake(&pool, owner, "card clear snake").await;
        seed_clear_share_challenge_clear(&pool, owner, "survive_box", "base", Some(owner_snake))
            .await;
        let card = challenge_clear_card_response(
            &state,
            crate::customizations::challenges::production_registry(),
            now,
            "survive_box",
            "base",
            owner,
        )
        .await
        .unwrap()
        .expect("card");
        let challenge_clear_card = card.clone();
        assert_eq!(card.kicker, "Challenge");
        assert_eq!(card.title, "Survive the Box");
        assert_eq!(card.subtitle, "og-clear-2132101 · card clear snake");
        assert_eq!(
            stats(&card),
            [
                ("Cleared", "Jan 2, 2027"),
                ("Tier", "Survive 500"),
                ("Reward", "Survive the Box")
            ]
        );
        assert_eq!(
            card.avatar.and_then(|(h, _)| h).map(|h| h.file),
            Some("survive-box")
        );
        assert_eq!(card.highlight, None);
        // The board wears the head (base tier) with the default tail.
        assert_eq!(
            card.board.snakes[0].head.map(|h| h.file),
            Some("survive-box")
        );
        assert_eq!(card.board.snakes[0].tail.map(|t| t.file), Some("default"));

        // A snake-less clear: subtitle falls back to "Cleared by …".
        let snakeless = clear_share_user(&pool, 2132102).await;
        seed_clear_share_challenge_clear(&pool, snakeless, "survive_box", "base", None).await;
        let card = challenge_clear_card_response(
            &state,
            crate::customizations::challenges::production_registry(),
            now,
            "survive_box",
            "base",
            snakeless,
        )
        .await
        .unwrap()
        .expect("card");
        assert_eq!(card.subtitle, "Cleared by og-clear-2132102");

        // A reward-less def: two stats, no Reward, no avatar.
        let rewardless = clear_share_user(&pool, 2132103).await;
        seed_clear_share_challenge_clear(&pool, rewardless, "avoid_walls", "base", None).await;
        let card = challenge_clear_card_response(
            &state,
            crate::customizations::challenges::production_registry(),
            now,
            "avoid_walls",
            "base",
            rewardless,
        )
        .await
        .unwrap()
        .expect("card");
        assert_eq!(
            stats(&card),
            [("Cleared", "Jan 2, 2027"), ("Tier", "Avoid Walls")]
        );
        assert!(card.avatar.is_none());

        // A hard moment clear: the Reward stat names the tail.
        let moment_owner = clear_share_user(&pool, 2132104).await;
        seed_clear_share_moment_clear(&pool, moment_owner, "giant_slayer", "hard", None).await;
        let card = moment_clear_card_response(
            &state,
            crate::customizations::moments::production_registry(),
            now,
            "giant_slayer",
            "hard",
            moment_owner,
        )
        .await
        .unwrap()
        .expect("card");
        let moment_card = card.clone();
        assert_eq!(card.kicker, "Moment");
        assert_eq!(card.title, "Giant Slayer");
        assert_eq!(
            stats(&card),
            [
                ("Cleared", "Jan 2, 2027"),
                ("Tier", "Slay a snake 20+ longer"),
                ("Reward", "Giant Slayer")
            ]
        );
        // The board wears the hard-earned tail.
        assert_eq!(
            card.board.snakes[0].head.map(|h| h.file),
            Some("giant-slayer")
        );
        assert_eq!(
            card.board.snakes[0].tail.map(|t| t.file),
            Some("giant-slayer")
        );

        // A set completion: pink default board, the set reward head.
        let set_owner = clear_share_user(&pool, 2132105).await;
        seed_clear_share_set_clear(&pool, set_owner, "season_1").await;
        let card = set_completion_card_response(
            &state,
            crate::customizations::sets::production_registry(),
            crate::customizations::challenges::production_registry(),
            crate::customizations::moments::production_registry(),
            now,
            "season_1",
            set_owner,
        )
        .await
        .unwrap()
        .expect("card");
        let set_card = card.clone();
        assert_eq!(card.kicker, "Set complete");
        assert_eq!(card.title, "Season One");
        assert_eq!(card.subtitle, "Completed by og-clear-2132105");
        assert_eq!(
            stats(&card),
            [("Completed", "Feb 6, 2027"), ("Reward", "Season One")]
        );
        assert_eq!(
            card.avatar.and_then(|(h, _)| h).map(|h| h.file),
            Some("season-one")
        );
        assert_eq!(
            card.board.snakes[0].head.map(|h| h.file),
            Some("season-one")
        );

        // Each family's card renders a real 1200x630 PNG at the pinned
        // instant (the router handlers use the real wall clock, where
        // these defs are still unreleased — the router-level 404s are
        // pinned wall-clock-safely in clear_card_png_routes_404_with_no_clear_row).
        assert_eq!(challenge_clear_card.accent, None);
        assert_eq!(moment_card.accent, None);
        assert_eq!(set_card.accent, None);
        for card in [&challenge_clear_card, &moment_card, &set_card] {
            let bytes = cards::profile_card(card).unwrap();
            let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
            let info = decoder.read_info().unwrap();
            assert_eq!((info.info().width, info.info().height), (1200, 630));
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn clear_cards_404_on_every_gate(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let now = CLEAR_ALL_LIVE_NOW;
        let owner = clear_share_user(&pool, 2132111).await;
        // A clear exists for this owner, so the gates below fail on the
        // slug/tier/row — not the user.
        seed_clear_share_challenge_clear(&pool, owner, "survive_box", "base", None).await;
        seed_clear_share_moment_clear(&pool, owner, "giant_slayer", "base", None).await;
        seed_clear_share_set_clear(&pool, owner, "starter_ladder").await;
        let challenges = crate::customizations::challenges::production_registry();
        let moments = crate::customizations::moments::production_registry();
        let sets = crate::customizations::sets::production_registry();

        // Unknown slug.
        assert!(
            challenge_clear_card_response(&state, challenges, now, "not-a-slug", "base", owner)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            moment_clear_card_response(&state, moments, now, "not-a-slug", "base", owner)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            set_completion_card_response(
                &state,
                sets,
                challenges,
                moments,
                now,
                "not-a-slug",
                owner
            )
            .await
            .unwrap()
            .is_none()
        );
        // Unreleased at `now` (corners_frame releases Jan 29).
        let before = crate::customizations::season1::RELEASE_JAN_29 - chrono::Duration::hours(1);
        assert!(
            challenge_clear_card_response(
                &state,
                challenges,
                before,
                "corners_frame",
                "base",
                owner
            )
            .await
            .unwrap()
            .is_none()
        );
        // A tier the def doesn't have.
        assert!(
            challenge_clear_card_response(&state, challenges, now, "avoid_walls", "hard", owner)
                .await
                .unwrap()
                .is_none()
        );
        // No clear row for this user (a valid slug, a real tier).
        assert!(
            challenge_clear_card_response(&state, challenges, now, "max_snake", "base", owner)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            moment_clear_card_response(&state, moments, now, "clean_sweep", "base", owner)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            set_completion_card_response(&state, sets, challenges, moments, now, "season_1", owner)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn clear_card_png_routes_404_with_no_clear_row(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        // A random user id at every wall clock: no clear row exists, so
        // the 404 holds before and after every release (the gates with
        // pinned instants live in clear_cards_404_on_every_gate).
        let stranger = Uuid::new_v4();
        for path in [
            format!("/og/challenges/survive_box/base/{stranger}.png"),
            format!("/og/moments/giant_slayer/base/{stranger}.png"),
            format!("/og/sets/season_1/{stranger}.png"),
            // A def that is live at every wall clock since 2026-12: the
            // starter ladder members release Jan 1, so pre-2027 this
            // still 404s on the release gate; post-release it 404s on
            // the missing clear row. Either way: 404.
            format!("/og/challenges/avoid_walls/base/{stranger}.png"),
            // png_id rejects a malformed id before anything runs.
            "/og/challenges/survive_box/base/not-a-uuid.png".to_string(),
            "/og/moments/giant_slayer/base/not-a-uuid.png".to_string(),
            "/og/sets/season_1/not-a-uuid.png".to_string(),
        ] {
            assert_eq!(
                get(&state, &path).await.status,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }
}
