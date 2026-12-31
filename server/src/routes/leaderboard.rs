use std::collections::HashMap;

use axum::{
    Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect},
};
use chrono_humanize::HumanTime;
use color_eyre::eyre::Context as _;
use maud::{Markup, PreEscaped, html};
use ring::hmac;
use uuid::Uuid;

use crate::{
    arena_assets::asset_url,
    components::{
        avatar::user_avatar,
        live_refresh::{LiveRefreshConfig, live_page_refresh},
        local_time::{self, LocalTimeStyle, local_time},
        page_factory::PageFactory,
        snake_avatar::snake_avatar,
        snake_tags::snake_tag_chips,
    },
    cron::MATCHMAKER_INTERVAL_SECS,
    errors::{ServerResult, WithRedirect},
    models::leaderboard_registration,
    models::{
        battlesnake::{self, Visibility},
        game::GameType,
        leaderboard::{self, MIN_GAMES_FOR_RANKING},
        leaderboard_season::{self, SeasonLookup, SeasonPhase},
        private_leaderboard,
        rating_boost::{self, BoostAction},
        tag, user,
    },
    routes::auth::{CurrentSession, CurrentUser, OptionalUser},
    routes::oauth::{mint_consent_csrf, verify_consent_csrf},
    routes::scoring_guide::SCORING_GUIDE_PATH,
    routes::{UuidPath, UuidPath2},
    scoring::{
        EntryScore,
        weng_lin::{WENG_LIN_KEY, public_entry_score},
    },
    state::AppState,
};

#[derive(serde::Deserialize)]
pub struct PaginationParams {
    #[serde(default)]
    pub page: Option<i64>,
    #[serde(default)]
    pub sort: leaderboard::LeaderboardSort,
    /// `?season=<season_id>`: show that season (must belong to the league).
    /// Absent = the league's default season (see `select_season`).
    #[serde(default)]
    pub season: Option<Uuid>,
}

/// GET /leaderboards — list all leaderboards
pub async fn list_leaderboards(
    State(state): State<AppState>,
    OptionalUser(_user): OptionalUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let leaderboards = leaderboard::get_public_leaderboards(&state.db)
        .await
        .wrap_err("Failed to fetch leaderboards")?;

    Ok(page_factory.create_page(
        "Leaderboards".to_string(),
        Box::new(html! {
            div class="page-head" {
                h1 { "Leaderboards" }
                div class="sub" {
                    "Ranked ladders, one per game mode. Join with one of your snakes and the matchmaker takes it from there. "
                    a href=(SCORING_GUIDE_PATH) style="color:var(--pink)" { "How scoring works" }
                }
            }

            @if leaderboards.is_empty() {
                p class="empty" { "No leaderboards available yet." }
            } @else {
                div class="section" {
                    table class="data" {
                        thead {
                            tr {
                                th { "Leaderboard" }
                                th class="r" { "Status" }
                            }
                        }
                        tbody {
                            @for lb in &leaderboards {
                                tr {
                                    td {
                                        div class="snake-cell" {
                                            span {
                                                a class="name" href={"/leaderboards/"(lb.leaderboard_id)} { (lb.name) }
                                            }
                                        }
                                    }
                                    td class="r" {
                                        @if lb.disabled_at.is_some() {
                                            span class="badge" { "Inactive" }
                                        } @else {
                                            span class="badge ok" { "Active" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }),
    ))
}

/// GET /leaderboards/:id — leaderboard detail with rankings
#[allow(clippy::too_many_lines)]
pub async fn show_leaderboard(
    State(state): State<AppState>,
    OptionalUser(user): OptionalUser,
    UuidPath(leaderboard_id): UuidPath,
    Query(pagination): Query<PaginationParams>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let Some(lb) = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .wrap_err("Failed to fetch leaderboard")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };

    // Mode nav lists public ladders only; a private ladder is unlisted, so it
    // neither shows up in the nav nor shows it.
    let is_private = lb.visibility == Visibility::Private;
    let mode_nav = if is_private {
        vec![]
    } else {
        leaderboard::get_public_leaderboards(&state.db)
            .await
            .wrap_err("Failed to fetch leaderboards")?
    };

    let game_type: GameType = lb
        .game_type
        .parse()
        .wrap_err("Failed to parse leaderboard game type")?;
    let has_food = game_type.has_food();
    // Food-less modes have no food sort; an old ?sort=food_eaten link falls
    // back to rating instead of ranking a column of zeros.
    let sort = if has_food {
        pagination.sort
    } else {
        leaderboard::LeaderboardSort::Rating
    };

    let SeasonLookup::Found(selection) =
        leaderboard_season::select_season(&state.db, leaderboard_id, pagination.season)
            .await
            .wrap_err("Failed to select leaderboard season")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };
    let selected = selection.selected.clone();
    let league_active = selection.league_active().cloned();
    let next_season_starts_at = selection.next_season_starts_at;
    // Sort and pager links stay sticky to an explicit ?season= only, so the
    // canonical (default-season) URLs are unchanged.
    let season_param = pagination
        .season
        .map(|id| format!("&season={id}"))
        .unwrap_or_default();

    let per_page: i64 = 50;

    let (total_ranked, page, ranked, placement, status, activity, top_eaters) = if let Some(info) =
        &selected
    {
        let season_id = info.season.season_id;
        let total_ranked = leaderboard::count_ranked_entries(&state.db, leaderboard_id, season_id)
            .await
            .wrap_err("Failed to count ranked entries")?;

        let total_pages = if total_ranked > 0 {
            (total_ranked + per_page - 1) / per_page
        } else {
            1
        };
        let page = pagination.page.unwrap_or(0).clamp(0, total_pages - 1);

        let ranked = leaderboard::get_ranked_entries_paginated(
            &state.db,
            leaderboard_id,
            season_id,
            page,
            per_page,
            sort,
        )
        .await
        .wrap_err("Failed to fetch ranked entries")?;

        let placement = leaderboard::get_placement_entries(&state.db, leaderboard_id, season_id)
            .await
            .wrap_err("Failed to fetch placement entries")?;

        let status = leaderboard::get_leaderboard_status(&state.db, leaderboard_id, season_id)
            .await
            .wrap_err("Failed to fetch leaderboard status")?;

        let activity = leaderboard::get_activity_feed(&state.db, leaderboard_id, season_id, 8)
            .await
            .wrap_err("Failed to fetch activity feed")?;

        let top_eaters = if has_food {
            leaderboard::get_top_eaters(&state.db, leaderboard_id, season_id, 3)
                .await
                .wrap_err("Failed to fetch top eaters")?
        } else {
            vec![]
        };
        (
            total_ranked,
            page,
            ranked,
            placement,
            status,
            activity,
            top_eaters,
        )
    } else {
        // Only future seasons: the empty-league shape.
        (
            0,
            0,
            vec![],
            vec![],
            leaderboard::LeaderboardStatus {
                last_game_created_at: None,
                games_in_progress: 0,
                total_games: 0,
            },
            vec![],
            vec![],
        )
    };
    let total_pages = if total_ranked > 0 {
        (total_ranked + per_page - 1) / per_page
    } else {
        1
    };

    // Get user's snakes for the join form
    let user_snakes = if let Some(ref u) = user {
        battlesnake::get_battlesnakes_by_user_id(&state.db, u.user_id)
            .await
            .wrap_err("Failed to fetch user's battlesnakes")?
    } else {
        vec![]
    };

    // The user's snakes registered in this league
    let user_entries = if let Some(ref u) = user {
        leaderboard::get_user_memberships(&state.db, leaderboard_id, u.user_id)
            .await
            .wrap_err("Failed to fetch user's league memberships")?
    } else {
        vec![]
    };

    // Non-members of a private ladder must enter the invite code to join.
    let needs_invite_code = match &user {
        Some(u) if is_private => {
            !private_leaderboard::is_member(&state.db, leaderboard_id, u.user_id)
                .await
                .wrap_err("Failed to check leaderboard membership")?
        }
        _ => false,
    };

    // Compute next matchmaker run time — a league-live fact, keyed to the
    // league's active season, never to the selected (maybe past) one. When
    // the ladder is starved the matchmaker no-ops, so "last game + interval"
    // would show an ever-staler past timestamp — say why matchmaking is
    // paused instead.
    let enabled_count = leaderboard::count_active_entries(&state.db, leaderboard_id)
        .await
        .wrap_err("Failed to count active entries")?;
    let active_last_game_created_at = match &league_active {
        None => None,
        Some(active)
            if selected
                .as_ref()
                .is_some_and(|info| info.season.season_id == active.season.season_id) =>
        {
            status.last_game_created_at
        }
        Some(active) => {
            leaderboard::get_leaderboard_status(&state.db, leaderboard_id, active.season.season_id)
                .await
                .wrap_err("Failed to fetch active season status")?
                .last_game_created_at
        }
    };
    let next_run_str = if enabled_count < leaderboard::MIN_MATCH_SIZE as i64 {
        None
    } else {
        active_last_game_created_at.map(|last| {
            let next_run = last + chrono::Duration::seconds(MATCHMAKER_INTERVAL_SECS as i64);
            HumanTime::from(next_run).to_string()
        })
    };

    let rank_start = page * per_page;
    let sort_param = sort.as_str();
    // Collect entry IDs from the current page for scoring lookups
    let entry_ids: Vec<Uuid> = ranked
        .iter()
        .chain(placement.iter())
        .map(|e| e.leaderboard_entry_id)
        .collect();

    // Batch-load tags for the snakes visible on this page (ranked +
    // placement only). Untagged snakes are absent from the map.
    let visible_snake_ids: Vec<Uuid> = ranked
        .iter()
        .chain(placement.iter())
        .map(|e| e.battlesnake_id)
        .collect();
    let snake_tags = tag::get_tags_for_battlesnakes(&state.db, &visible_snake_ids)
        .await
        .wrap_err("Failed to fetch battlesnake tags")?;

    // Fetch per-algorithm scores for only the visible entries. The Weng-Lin
    // column is the public score on the ranked/placement row that ordered the
    // table, never a second read, so the cell always matches the ordering.
    let mut algo_scores: Vec<(&str, HashMap<Uuid, EntryScore>)> = vec![];
    for algo in state
        .scoring
        .algorithms()
        .iter()
        .filter(|algo| algo.applies_to(&game_type))
    {
        if algo.key() == WENG_LIN_KEY {
            let map = ranked
                .iter()
                .chain(placement.iter())
                .map(|e| {
                    let score =
                        public_entry_score(e.leaderboard_entry_id, e.public_score, e.mu, e.sigma);
                    (e.leaderboard_entry_id, score)
                })
                .collect();
            algo_scores.push((algo.score_column_name(), map));
            continue;
        }
        let scores = algo
            .get_scores(&state.db, &entry_ids)
            .await
            .wrap_err_with(|| format!("Failed to fetch {} scores", algo.key()))?;
        let map: HashMap<Uuid, EntryScore> = scores
            .into_iter()
            .map(|s| (s.leaderboard_entry_id, s))
            .collect();
        algo_scores.push((algo.score_column_name(), map));
    }

    let description = format!(
        "{} leaderboard on Battlesnake — {} ranked snakes, {} games played.",
        lb.name, total_ranked, status.total_games
    );
    let social_alt = format!("{}: the top of the leaderboard", lb.name);

    Ok(page_factory.create_page(
        lb.name.clone(),
        Box::new(html! {
            div class="crumb" {
                a href="/leaderboards" { "Leaderboards" }
                " / " (lb.name)
            }
            div class="page-head" {
                h1 {
                    (lb.name)
                    @if is_private {
                        " "
                        span class="badge" { "Private" }
                    }
                }
                div class="sub" {
                    @if is_private {
                        "Private ladder — only people with this link can find it, and "
                        "joining takes an invite code. "
                    }
                    "Ranked play — register a snake, join the ladder, and the "
                    "matchmaker starts new games every few minutes. "
                    a href=(SCORING_GUIDE_PATH) style="color:var(--pink)" { "How scoring works" }
                }
            }

            @if mode_nav.len() > 1 {
                nav class="modes" aria-label="Game modes" {
                    @for other in &mode_nav {
                        @if other.leaderboard_id == leaderboard_id {
                            span class="mode on" aria-current="page" { (other.name) }
                        } @else {
                            a class="mode" href={"/leaderboards/"(other.leaderboard_id)} { (other.name) }
                        }
                    }
                }
            }

            (season_picker(leaderboard_id, &selection.seasons, selected.as_ref().map(|info| info.season.season_id)))
            (season_notice(leaderboard_id, selected.as_ref(), league_active.as_ref(), next_season_starts_at))

            div class="stats" {
                div class="stat" {
                    div class="label" { "Ranked snakes" }
                    div class="value" { (total_ranked) }
                }
                div class="stat" {
                    div class="label" { "Games played" }
                    div class="value" { (status.total_games) }
                }
                div class="stat" {
                    div class="label" { "In progress" }
                    div class="value" {
                        span class="live" { (status.games_in_progress) }
                        small { "live now" }
                    }
                }
                div class="stat" {
                    div class="label" { "Next matchmaker run" }
                    div class="value sm" {
                        @if league_active.is_none() {
                            // Never "paused" here either (see below).
                            @if let Some(next) = next_season_starts_at {
                                "between seasons — next starts " (HumanTime::from(next).to_string())
                            } @else {
                                "between seasons"
                            }
                        } @else if enabled_count < leaderboard::MIN_MATCH_SIZE as i64 {
                            // "waiting", not "paused": entry status badges say
                            // "Paused" and e2e locators match text loosely.
                            "waiting for at least "
                            (leaderboard::MIN_MATCH_SIZE)
                            " healthy snakes ("
                            (enabled_count)
                            " enabled)"
                        } @else if let Some(ref next) = next_run_str {
                            (next)
                        } @else {
                            "waiting for first games"
                        }
                    }
                }
            }

            @if status.games_in_progress > 0 {
                (live_page_refresh(&LiveRefreshConfig {
                    interval_ms: 30_000,
                    max_ticks: 120,
                    state_key: &format!(
                        "leaderboard:{}:{}:{}",
                        status.total_games,
                        status.games_in_progress,
                        status.last_game_created_at.map_or_else(
                            || "none".to_string(),
                            |timestamp| timestamp.timestamp().to_string(),
                        ),
                    ),
                }))
            }

            div class="grid" {
                div {
                    @if has_food {
                        div class="sortbar" {
                            span { "sort" }
                            @if sort == leaderboard::LeaderboardSort::Rating {
                                span class="on" aria-current="true" { "Rating" }
                            } @else {
                                a href={"/leaderboards/"(leaderboard_id)"?sort=rating"(season_param)} { "Rating" }
                            }
                            @if sort == leaderboard::LeaderboardSort::FoodEaten {
                                span class="on" aria-current="true" { "Food eaten" }
                            } @else {
                                a href={"/leaderboards/"(leaderboard_id)"?sort=food_eaten"(season_param)} { "Food eaten" }
                            }
                        }
                    }

                    @if ranked.is_empty() {
                        p class="empty" {
                            "No snakes have completed enough games to be ranked yet. "
                            "(Minimum: " (MIN_GAMES_FOR_RANKING) " games)"
                        }
                    } @else {
                        div class="table-scroll" {
                            table class="data" {
                                thead {
                                    tr {
                                        th { "#" }
                                        th { "Battlesnake" }
                                        @for (col_name, _map) in &algo_scores {
                                            th .r { (col_name) }
                                        }
                                        th class="r" { "Games" }
                                    }
                                }
                                tbody {
                                    @for (i, entry) in ranked.iter().enumerate() {
                                        @let rank = rank_start + i as i64 + 1;
                                        // Tombstone rows are not "yours": no row highlight,
                                        // no "— you" (the user id is not nulled).
                                        @let is_you = !entry.deleted && user.as_ref().is_some_and(|u| u.user_id == entry.user_id);
                                        tr .top[rank <= 3] .you[is_you] {
                                            td class="rank" { (format!("{rank:02}")) }
                                            td {
                                                div class="snake-cell" {
                                                    (snake_avatar(entry.snake_head.as_deref().unwrap_or(""), entry.snake_tail.as_deref().unwrap_or(""), entry.snake_color.as_deref().unwrap_or(""), crate::customizations::challenges::production_registry(), chrono::Utc::now()))
                                                    div class="snake-details" {
                                                        @if entry.deleted {
                                                            span class="name" { "Deleted snake" }
                                                        } @else {
                                                            a class="name" href={"/leaderboards/"(leaderboard_id)"/entries/"(entry.leaderboard_entry_id)} {
                                                                (entry.snake_name.as_deref().unwrap_or_default())
                                                            }
                                                            span class="owner" {
                                                                "by "
                                                                (crate::components::flag::country_flag(entry.owner_country.as_deref().unwrap_or("")))
                                                                a href={"/users/"(entry.owner_login.as_deref().unwrap_or_default())} { (entry.owner_name.as_deref().unwrap_or_default()) }
                                                                @if is_you { " — you" }
                                                            }
                                                            (snake_tag_chips(snake_tags.get(&entry.battlesnake_id).map(Vec::as_slice).unwrap_or(&[])))
                                                        }
                                                    }
                                                }
                                            }
                                            @for (_col_name, map) in &algo_scores {
                                                td .r .rating {
                                                    @if let Some(score) = map.get(&entry.leaderboard_entry_id) {
                                                        (format!("{:.1}", score.score))
                                                    } @else {
                                                        "—"
                                                    }
                                                }
                                            }
                                            td class="r num" { (entry.games_played) }
                                        }
                                    }
                                }
                            }
                        }

                        div class="pager" {
                            @if page > 0 {
                                a href={"/leaderboards/"(leaderboard_id)"?sort="(sort_param)"&page="(page - 1)(season_param)} { "‹ Prev" }
                            }
                            @if total_pages > 1 {
                                span class="cur" { "Page " (page + 1) " of " (total_pages) }
                            }
                            @if page < total_pages - 1 {
                                a href={"/leaderboards/"(leaderboard_id)"?sort="(sort_param)"&page="(page + 1)(season_param)} { "Next ›" }
                            }
                            span class="spacer" {}
                            span {
                                "Showing " (rank_start + 1) "–" (rank_start + ranked.len() as i64)
                                " of " (total_ranked) " ranked snakes"
                            }
                        }
                    }

                    @if !placement.is_empty() {
                        div class="section" {
                            h2 { "In Placement" }
                            p class="empty" { "These snakes need more games before appearing in rankings." }
                            table class="data" {
                                thead {
                                    tr {
                                        th { "Battlesnake" }
                                        th class="r" { "Games played" }
                                        th class="r" { "Games remaining" }
                                    }
                                }
                                tbody {
                                    @for entry in &placement {
                                        tr {
                                            td {
                                                div class="snake-cell" {
                                                    (snake_avatar(entry.snake_head.as_deref().unwrap_or(""), entry.snake_tail.as_deref().unwrap_or(""), entry.snake_color.as_deref().unwrap_or(""), crate::customizations::challenges::production_registry(), chrono::Utc::now()))
                                                    div class="snake-details" {
                                                        @if entry.deleted {
                                                            span class="name" { "Deleted snake" }
                                                        } @else {
                                                            a class="name" href={"/leaderboards/"(leaderboard_id)"/entries/"(entry.leaderboard_entry_id)} {
                                                                (entry.snake_name.as_deref().unwrap_or_default())
                                                            }
                                                            span class="owner" {
                                                                "by "
                                                                (crate::components::flag::country_flag(entry.owner_country.as_deref().unwrap_or("")))
                                                                a href={"/users/"(entry.owner_login.as_deref().unwrap_or_default())} { (entry.owner_name.as_deref().unwrap_or_default()) }
                                                            }
                                                            (snake_tag_chips(snake_tags.get(&entry.battlesnake_id).map(Vec::as_slice).unwrap_or(&[])))
                                                        }
                                                    }
                                                }
                                            }
                                            td class="r num" { (entry.games_played) }
                                            td class="r num" { (MIN_GAMES_FOR_RANKING - entry.games_played) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                aside class="rail" {
                    @if !activity.is_empty() {
                        div class="block" {
                            h3 { span class="live-dot" {} "Recent games" }
                            ul class="feed" {
                                @for event in &activity {
                                    li {
                                        span class="t" { (fmt_ago(event.created_at)) }
                                        span {
                                            @if event.deleted {
                                                b { "Deleted snake" }
                                            } @else {
                                                a href={"/leaderboards/"(leaderboard_id)"/entries/"(event.leaderboard_entry_id)} {
                                                    b { (event.snake_name.as_deref().unwrap_or_default()) }
                                                }
                                            }
                                            " "
                                            (render_feed_place(event.placement, event.is_draw))
                                            " "
                                            (render_score_delta(event.display_score_change, "delta up", "delta down"))
                                        }
                                    }
                                }
                            }
                        }
                    }

                    @if user.is_some() {
                        div class="block" {
                            h3 { "Your Snakes" }
                            @for entry in &user_entries {
                                @if let Some(snake) = user_snakes.iter().find(|s| s.battlesnake_id == entry.battlesnake_id) {
                                    div class="mine" {
                                        (snake_avatar(&snake.head, &snake.tail, &snake.color, crate::customizations::challenges::production_registry(), chrono::Utc::now()))
                                        @if let Some(entry_id) = entry.leaderboard_entry_id {
                                            a class="mname" href={"/leaderboards/"(leaderboard_id)"/entries/"(entry_id)} { (snake.name) }
                                        } @else {
                                            span class="mname" { (snake.name) }
                                        }
                                        @if snake.retired_at.is_some() {
                                            span class="badge" { "Retired" }
                                        }
                                        @if entry.disabled_at.is_some() {
                                            @if entry.disabled_reason.as_deref() == Some(leaderboard_registration::DISABLED_REASON_HEALTH) {
                                                a class="badge warn" href={"/battlesnakes/"(snake.battlesnake_id)"/profile"}
                                                    title="Automatically paused: this snake is failing health checks. Resume re-tests it — details on its profile." {
                                                    "Auto-paused"
                                                }
                                            } @else if entry.disabled_reason.as_deref() != Some(battlesnake::DISABLED_REASON_RETIRED) {
                                                span class="badge" { "Paused" }
                                            }
                                            @if snake.retired_at.is_none() {
                                                form action={"/leaderboards/"(leaderboard_id)"/join"} method="post" {
                                                    input type="hidden" name="battlesnake_id" value=(snake.battlesnake_id);
                                                    button type="submit" class="btn sm" aria-label={"Resume " (snake.name)} { "Resume" }
                                                }
                                            }
                                        } @else {
                                            span class="badge ok" { "Active" }
                                            form action={"/leaderboards/"(leaderboard_id)"/leave"} method="post" {
                                                input type="hidden" name="battlesnake_id" value=(entry.battlesnake_id);
                                                button type="submit" class="btn sm" aria-label={"Pause " (snake.name)} { "Pause" }
                                            }
                                        }
                                    }
                                    div class="mstats" {
                                        "score " (format!("{:.1}", entry.public_score))
                                        " · games " (entry.games_played)
                                    }
                                }
                            }

                            @let joinable: Vec<_> = user_snakes.iter().filter(|snake| snake.retired_at.is_none()).collect();
                            @if !joinable.is_empty() {
                                form class="join-form" action={"/leaderboards/"(leaderboard_id)"/join"} method="post" {
                                    @if needs_invite_code {
                                        input type="text" name="invite_code" required
                                            aria-label="Invite code" placeholder="Invite code"
                                            autocomplete="off" autocapitalize="characters" spellcheck="false";
                                    }
                                    select name="battlesnake_id" aria-label="Snake to join with" {
                                        @for snake in joinable {
                                            option value=(snake.battlesnake_id) { (snake.name) }
                                        }
                                    }
                                    button type="submit" class="btn solid sm" { "Join" }
                                }
                            } @else if user_entries.is_empty() {
                                p class="railp" {
                                    "Register a snake to join. "
                                    a href="/battlesnakes/new" style="color:var(--pink)" { "Register one" }
                                }
                            }
                        }
                    }

                    @if !top_eaters.is_empty() {
                        div class="block" {
                            h3 { "Top eaters" }
                            ul class="feed" {
                                @for (i, eater) in top_eaters.iter().enumerate() {
                                    li {
                                        span class="t" { "#" (i + 1) }
                                        span {
                                            @if eater.deleted {
                                                b { "Deleted snake" }
                                            } @else {
                                                a href={"/leaderboards/"(leaderboard_id)"/entries/"(eater.leaderboard_entry_id)} {
                                                    b { (eater.snake_name.as_deref().unwrap_or_default()) }
                                                }
                                                span class="owner-inline" {
                                                    " by "
                                                    (crate::components::flag::country_flag(eater.owner_country.as_deref().unwrap_or("")))
                                                    a href={"/users/"(eater.owner_login.as_deref().unwrap_or_default())} { (eater.owner_name.as_deref().unwrap_or_default()) }
                                                }
                                            }
                                            " · "
                                            span class="place" { (eater.food_score) " food" }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    @if user.is_none() {
                        div class="block" {
                            h3 { "Your snake here" }
                            p class="railp" {
                                "Deploy a server, register your snake, and the matchmaker "
                                "takes it from there — new ranked games every few minutes."
                            }
                            a class="btn solid sm" style="margin-top:14px; display:inline-block" href="/login" { "Sign in to join" }
                        }
                    }
                }
            }
        }),
    )
    .with_description(description)
    .with_social_image(crate::routes::og::leaderboard_card_path(leaderboard_id), social_alt)
    .with_noindex(is_private)
    .into_response())
}
#[derive(serde::Deserialize)]
pub struct BoostForm {
    action: BoostAction,
    csrf: String,
}

impl BoostAction {
    fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::EnableAuto => "enable_auto",
            Self::DisableAuto => "disable_auto",
        }
    }
    fn message(self, session: Uuid, user: Uuid, board: Uuid, entry: Uuid) -> String {
        format!("{session}\n{user}\n{board}\n{entry}\n{}", self.name())
    }
}
fn boost_key(state: &AppState) -> hmac::Key {
    let root = hmac::Key::new(hmac::HMAC_SHA256, state.cookie_key.master());
    hmac::Key::new(
        hmac::HMAC_SHA256,
        hmac::sign(&root, b"arena.rating-boost.v1").as_ref(),
    )
}
pub async fn rating_boost(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    UuidPath2(board, entry): UuidPath2,
    form: Result<Form<BoostForm>, axum::extract::rejection::FormRejection>,
) -> ServerResult<axum::response::Response, StatusCode> {
    let (Some(user), Ok(Form(form))) = (user, form) else {
        return Ok(StatusCode::FORBIDDEN.into_response());
    };
    if !verify_consent_csrf(
        &boost_key(&state),
        &form
            .action
            .message(session.session_id, user.user_id, board, entry),
        &form.csrf,
    ) {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    if let Some(status) =
        rating_boost::owner_action(&state.db, user.user_id, board, entry, form.action).await?
    {
        return Ok(status.into_response());
    }
    Ok(Redirect::to(&format!("/leaderboards/{board}/entries/{entry}")).into_response())
}

async fn boost_controls(
    state: &AppState,
    session: Uuid,
    user: Uuid,
    board: Uuid,
    entry: Uuid,
) -> cja::Result<Markup> {
    let status = rating_boost::status(&state.db, entry).await?;
    let next = status.next.filter(|t| *t > chrono::Utc::now());
    let form = |action: BoostAction, label: &str, disabled: bool| {
        let token = mint_consent_csrf(
            &boost_key(state),
            &action.message(session, user, board, entry),
        );
        html! {
        form method="post" action={"/leaderboards/"(board)"/entries/"(entry)"/boost"} {
        input type="hidden" name="action" value=(action.name());
        input type="hidden" name="csrf" value=(token);
        button class="btn" type="submit" disabled[disabled] {(label)}
        }
        }
    };
    Ok(html! {
    section class="card" {
    h2 {"Rating boost"}
    p {"One score determines both rank and matchmaking. Before each game, σ becomes √(σ² + τ²). A boost raises τ from " (arena::rating_math::PUBLIC_DYNAMICS_FACTOR) " to " (arena::rating_math::PEAK_TAU) " for " (arena::rating_math::WINDOW_GAMES) " rated games on each active ladder. The extra uncertainty can briefly lower your score even if your code improved."}
    p {(status.remaining) " boosted games left here."}
    p {"Version changes trigger automatic boosts when enabled. One boost per snake every 24 hours. A new boost restarts the window. Manual boosts work even with automatic boosts off."}
    @if status.auto {(form(BoostAction::DisableAuto,"Disable automatic boosts on version changes",false))}
    @else {(form(BoostAction::EnableAuto,"Enable automatic boosts on version changes",false))}
    @if let Some(time)=next {p {"Next boost available " (local_time(time, LocalTimeStyle::DateTime)) "."}}
    @if status.eligible {(form(BoostAction::Manual,"Boost rating adaptation",next.is_some()))}
    }
    })
}

/// GET /leaderboards/:id/entries/:entry_id — snake detail on leaderboard
#[allow(clippy::too_many_lines)]
pub async fn show_leaderboard_entry(
    State(state): State<AppState>,
    CurrentSession { session, user }: CurrentSession,
    UuidPath2(leaderboard_id, entry_id): UuidPath2,
    Query(pagination): Query<PaginationParams>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let Some(lb) = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .wrap_err("Failed to fetch leaderboard")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };

    let Some(entry) = leaderboard::get_entry_by_id(&state.db, entry_id)
        .await
        .wrap_err("Failed to fetch leaderboard entry")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };

    if entry.leaderboard_id != leaderboard_id {
        return Ok(crate::routes::render_not_found(page_factory));
    }

    let Some(snake) = battlesnake::get_battlesnake_by_id(&state.db, entry.battlesnake_id)
        .await
        .wrap_err("Failed to fetch battlesnake")?
    else {
        return Ok(crate::routes::render_missing_snake(
            &state.db,
            entry.battlesnake_id,
            page_factory,
        )
        .await?);
    };

    let controls = if user.is_some_and(|u| u.user_id == snake.user_id) {
        boost_controls(
            &state,
            session.session_id,
            snake.user_id,
            leaderboard_id,
            entry_id,
        )
        .await?
    } else {
        html! {}
    };
    let owner = user::get_user_by_id(&state.db, snake.user_id)
        .await
        .wrap_err("Failed to fetch owner")?;

    // `owner_login` is the `/users/{login}` URL key; `owner_name` is the
    // public name shown as text.
    let (owner_login, owner_name) = owner.as_ref().map_or_else(
        || ("Unknown".to_string(), "Unknown".to_string()),
        |o| (o.username.clone(), o.public_name().to_string()),
    );
    let owner_avatar = owner.as_ref().and_then(|o| o.avatar_url.clone());
    let owner_country = owner
        .as_ref()
        .map_or_else(String::new, |o| o.country.clone());

    let per_page: i64 = 20;

    let total_games = leaderboard::count_game_results_for_entry(&state.db, entry_id)
        .await
        .wrap_err("Failed to count game results")?;

    let total_pages = if total_games > 0 {
        (total_games + per_page - 1) / per_page
    } else {
        1
    };
    let page = pagination.page.unwrap_or(0).max(0).min(total_pages - 1);

    let history = leaderboard::get_game_history_for_entry(&state.db, entry_id, page, per_page)
        .await
        .wrap_err("Failed to fetch game history")?;

    let game_ids: Vec<Uuid> = history.iter().map(|h| h.game_id).collect();
    let opponents_list = if !game_ids.is_empty() {
        leaderboard::get_opponents_for_games(&state.db, &game_ids, entry_id)
            .await
            .wrap_err("Failed to fetch opponents")?
    } else {
        vec![]
    };

    let mut opponents_map: HashMap<Uuid, Vec<leaderboard::GameOpponent>> = HashMap::new();
    for opp in opponents_list {
        opponents_map.entry(opp.game_id).or_default().push(opp);
    }

    let rating_points = leaderboard::get_rating_history_for_entry(&state.db, entry_id)
        .await
        .wrap_err("Failed to fetch rating history")?;

    // Rank within the entry's own season, so an old entry link keeps its
    // standing after a rollover.
    let rank = leaderboard::get_rank_for_entry(&state.db, entry.leaderboard_entry_id)
        .await
        .wrap_err("Failed to get rank")?;

    // Name the entry's season only once the league has more than one.
    let season_badge = match leaderboard_season::select_season(&state.db, leaderboard_id, None)
        .await
        .wrap_err("Failed to fetch leaderboard seasons")?
    {
        SeasonLookup::Found(selection) if selection.seasons.len() > 1 => selection
            .seasons
            .into_iter()
            .find(|info| info.season.season_id == entry.season_id)
            .map(|info| info.season.name),
        _ => None,
    };

    // Compute SVG chart data

    // One series: the public ranking score after each game, the same score
    // the "Rating" stat and rank use.
    let versions;
    let (public_points_str, grid_y_positions, y_labels, x_labels, trajectory_json, layout) =
        if let [first, .., _] = rating_points.as_slice() {
            // The first and last rating updates need not span all game start times.
            let first_at = first.game_created_at;
            let (earliest, latest) = rating_points
                .iter()
                .map(|point| point.game_created_at)
                .fold((first_at, first_at), |(min, max), at| {
                    (min.min(at), max.max(at))
                });
            versions = leaderboard::get_entry_chart_versions(
                &state.db,
                entry.battlesnake_id,
                earliest,
                latest,
            )
            .await
            .wrap_err("Failed to fetch chart versions")?;
            let scores = || rating_points.iter().map(|p| p.public_score_after);
            let min_score = scores().fold(f64::INFINITY, f64::min);
            let max_score = scores().fold(f64::NEG_INFINITY, f64::max);
            let score_range = max_score - min_score;
            let padding = if score_range < 0.01 {
                1.0
            } else {
                score_range * 0.1
            };
            let y_min = min_score - padding;
            let y_max = max_score + padding;

            let first_ts = earliest.timestamp() as f64;
            let last_ts = latest.timestamp() as f64;
            // Keep rating updates left to right even when games overlap or
            // share a timestamp. Only use elapsed time when it preserves that order.
            let chronological = rating_points.windows(2).all(|pair| {
                pair[0].game_created_at.timestamp() < pair[1].game_created_at.timestamp()
            });
            let xs: Vec<f64> = rating_points
                .iter()
                .enumerate()
                .map(|(index, point)| {
                    let fraction = if chronological {
                        (point.game_created_at.timestamp() as f64 - first_ts) / (last_ts - first_ts)
                    } else {
                        index as f64 / (rating_points.len() - 1) as f64
                    };
                    40.0 + fraction * 560.0
                })
                .collect();
            let public_points_str = rating_points
                .iter()
                .zip(&xs)
                .map(|(p, x)| {
                    let y = 210.0 - (p.public_score_after - y_min) / (y_max - y_min) * 200.0;
                    format!("{x:.0},{y:.0}")
                })
                .collect::<Vec<_>>()
                .join(" ");

            let grid_count = 4;
            let grid_y: Vec<String> = (0..=grid_count)
                .map(|i| format!("{:.0}", 10.0 + (i as f64 / grid_count as f64) * 200.0))
                .collect();

            let labels = rating_axis_labels(y_min, y_max, grid_count);

            // The chart only covers the most recent games (the query is
            // capped), so label the x axis with the span it actually shows.
            let x_labels = TrajectoryXLabels {
                start: local_time::utc_text(earliest, LocalTimeStyle::Short),
                start_iso: local_time::iso(earliest),
                end: local_time::utc_text(latest, LocalTimeStyle::Short),
                end_iso: local_time::iso(latest),
                games: format!(
                    "last {} games{}",
                    crate::routes::game::view::comma_separate(rating_points.len() as i64),
                    if chronological {
                        ""
                    } else {
                        " · by update order"
                    },
                ),
            };

            (
                public_points_str,
                grid_y,
                labels,
                Some(x_labels),
                Some(trajectory_data_json(&rating_points, &xs)),
                version_layout(&rating_points, &xs, &versions),
            )
        } else {
            (
                String::new(),
                vec![],
                vec![],
                None,
                None,
                VersionLayout::default(),
            )
        };

    // Recent form: always the 5 most recent games (independent of current page)
    let recent_games = leaderboard::get_game_history_for_entry(&state.db, entry_id, 0, 5)
        .await
        .wrap_err("Failed to fetch recent form")?;

    let game_type: GameType = lb
        .game_type
        .parse()
        .wrap_err("Failed to parse leaderboard game type")?;
    let has_food = game_type.has_food();

    // Fetch per-algorithm scores for this entry. The Weng-Lin row is the
    // public score on the entry row the stat and rank came from, never a
    // second read, so the page shows one public score.
    let mut algo_entry_scores: Vec<(&str, &str, Option<EntryScore>)> = vec![];
    for algo in state
        .scoring
        .algorithms()
        .iter()
        .filter(|algo| algo.applies_to(&game_type))
    {
        if algo.key() == WENG_LIN_KEY {
            let score = public_entry_score(
                entry.leaderboard_entry_id,
                entry.public_score,
                entry.public_mu,
                entry.public_sigma,
            );
            algo_entry_scores.push((algo.key(), algo.display_name(), Some(score)));
            continue;
        }
        let score = algo
            .get_entry_score(&state.db, entry_id)
            .await
            .wrap_err_with(|| format!("Failed to fetch {} entry score", algo.key()))?;
        algo_entry_scores.push((algo.key(), algo.display_name(), score));
    }

    let description = format!(
        "{} by {} on the {} leaderboard — rating {:.1}, {} games played.",
        snake.name, owner_name, lb.name, entry.public_score, entry.games_played
    );
    let social_alt = format!(
        "{} by {} on the {} leaderboard",
        snake.name, owner_name, lb.name
    );

    Ok(page_factory.create_page(
        format!("{} - {}", snake.name, lb.name),
        Box::new(html! {
            div class="crumb" {
                a href="/leaderboards" { "Leaderboards" }
                " / "
                a href={"/leaderboards/"(leaderboard_id)} { (lb.name) }
                " / " span { (snake.name) }
            }

            div class="page-head" {
                (user_avatar(owner_avatar.as_deref(), &owner_name, "entry-avatar"))
                div {
                    h1 {
                        a href={"/battlesnakes/"(snake.battlesnake_id)"/profile"} { (snake.name) }
                        @if snake.retired_at.is_some() {
                            span class="badge" { "Retired" }
                        }
                        @if let Some(season_name) = &season_badge {
                            " "
                            span class="badge season" { (season_name) }
                        }
                    }
                    div class="sub" {
                        "by "
                        (crate::components::flag::country_flag(&owner_country))
                        @if owner.is_some() {
                            a href={"/users/"(owner_login)} { (owner_name) }
                        } @else {
                            (owner_name)
                        }
                        " on "
                        a href={"/leaderboards/"(leaderboard_id)} { (lb.name) }
                        " · "
                        a href=(SCORING_GUIDE_PATH) style="color:var(--pink)" { "How scoring works" }
                    }
                }
                div class="spacer" {}
                a href={"/battlesnakes/"(entry.battlesnake_id)"/profile"} class="btn head-cta" { "Snake Profile" }
            }

            (controls) div class="stats" {
                div class="stat" {
                    div class="label" { "Rating" }
                    div class="value" { (format!("{:.1}", entry.public_score)) }
                }
                div class="stat" {
                    div class="label" { "Rank" }
                    @if let Some(r) = rank {
                        div class="value" { "#" (r) }
                    } @else if entry.games_played >= leaderboard::MIN_GAMES_FOR_RANKING {
                        // Enough games but outside the live ladder (paused).
                        div class="value sm" { "Unranked" }
                    } @else {
                        div class="value sm" { "In Placement" }
                    }
                }
                div class="stat" {
                    div class="label" { "Games" }
                    div class="value" {
                        (entry.games_played)
                        small { (entry.first_place_finishes) " won" }
                    }
                    @if !recent_games.is_empty() {
                        div class="formrow" title="Recent form, newest first" {
                            @for game in &recent_games {
                                @match (game.is_draw, game.is_duel, game.placement) {
                                    (true, _, _) => span role="img" title="Draw" aria-label="Draw" { "🤝" },
                                    (_, true, 1) => span role="img" title="Win" aria-label="Win" { "W" },
                                    (_, true, 2) => span role="img" title="Loss" aria-label="Loss" { "L" },
                                    (_, _, 1) => span { "🥇" },
                                    (_, _, 2) => span { "🥈" },
                                    (_, _, 3) => span { "🥉" },
                                    _ => span { "▪️" },
                                }
                            }
                        }
                    }
                }
                div class="stat" {
                    div class="label" { "Win Rate" }
                    div class="value" {
                        @if entry.games_played > 0 {
                            (format!("{:.0}%", entry.first_place_finishes as f64 / entry.games_played as f64 * 100.0))
                        } @else {
                            "—"
                        }
                    }
                }
            }

            div class="section" {
                h2 { "Rating Trajectory" }
                div class="rating-chart-container" {
                    @if rating_points.len() >= 2 {
                        svg class="rating-chart" width="100%" viewBox="0 0 620 236" {
                            @for y_line in &grid_y_positions {
                                line class="grid" x1="40" y1=(y_line) x2="600" y2=(y_line) stroke-width="1" {}
                            }
                            @for marker in &layout.markers {
                                @let time = local_time::utc_text(rating_points[marker.index].game_created_at, LocalTimeStyle::Short);
                                @let title = format!("Version {} · {time}", marker.label);
                                g class="version-marker" role="img" data-index=(marker.index) aria-label=(&title) {
                                    title { (title) }
                                    line x1=(marker.x) x2=(marker.x) y1="10" y2="210" {}
                                }
                            }
                            polyline class="line" points=(public_points_str) fill="none" stroke-width="2" {}
                            @for (label, y_pos) in &y_labels {
                                text class="lbl" x="35" y=(y_pos) text-anchor="end" { (label) }
                            }
                            @if let Some(x) = &x_labels {
                                text class="lbl" x="40" y="230" text-anchor="start" data-local-time=(x.start_iso) data-local-style="short" { (x.start) }
                                text class="lbl" x="320" y="230" text-anchor="middle" { (x.games) }
                                text class="lbl" x="600" y="230" text-anchor="end" data-local-time=(x.end_iso) data-local-style="short" { (x.end) }
                            }
                        }
                        // Hover payload for rating-trajectory.js: the plotted
                        // points (timestamps, public scores) and the x positions
                        // the polyline draws, embedded once so the crosshair
                        // can snap to the nearest game without recomputing
                        // the server's x mapping. Numbers only, so the block
                        // can't break out of its element.
                        @if let Some(json) = &trajectory_json {
                            script type="application/json" id="rating-trajectory-data" { (PreEscaped(json)) }
                            script src=(asset_url("rating-trajectory.js")) {}
                        }
                        div class="rating-chart-legend" {
                            span class="key" { span class="swatch" {} "Public rating after each game (ranks by this)" }
                            @if !layout.markers.is_empty() {
                                span class="key" { span class="version-tick" {} "Version change" }
                            }
                            @if let Some(caption) = &layout.caption {
                                span class="version-caption" {
                                    @match caption {
                                        VersionCaption::AtStart(label) => { "Version at start " bdi { (label) } }
                                        VersionCaption::FirstRecorded(label, at) => {
                                            "Version " bdi { (label) } " (first recorded " (local_time(*at, LocalTimeStyle::Short)) ")"
                                        }
                                    }
                                }
                            }
                        }
                    } @else {
                        p class="empty" { "Not enough games yet to chart a trajectory." }
                    }
                }
            }

            div class="section" {
                h2 { "Scores by Algorithm" }
                div class="table-scroll" {
                    table class="data" {
                        thead {
                            tr {
                                th { "Algorithm" }
                                th class="r" { "Score" }
                                th { "Details" }
                            }
                        }
                        tbody {
                            @for (_key, display_name, score) in &algo_entry_scores {
                                tr {
                                    td { (display_name) }
                                    @if let Some(s) = score {
                                        td class="r num" { (format!("{:.1}", s.score)) }
                                        td {
                                            span class="sub" {
                                                @for (j, (detail_name, detail_value)) in s.details.iter().enumerate() {
                                                    @if j > 0 { " · " }
                                                    (detail_name) " " (detail_value)
                                                }
                                            }
                                        }
                                    } @else {
                                        td class="r num" { "—" }
                                        td { span class="sub" { "No data" } }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            div class="section" {
                h2 { "Game History" }
                @if history.is_empty() {
                    p class="empty" { "No games played yet." }
                } @else {
                    div class="table-scroll" {
                        table class="data" {
                            thead {
                                tr {
                                    th { "Date" }
                                    th { "Opponents" }
                                    th class="r" { "Placement" }
                                    th class="r" { "Rating" }
                                    @if has_food {
                                        th class="r" { "Food" }
                                    }
                                    th class="r" { "Replay" }
                                }
                            }
                            tbody {
                                @for game in &history {
                                    tr {
                                        td { (local_time(game.game_created_at, LocalTimeStyle::DateTime)) }
                                        td {
                                            @if let Some(opps) = opponents_map.get(&game.game_id) {
                                                @for (j, opp) in opps.iter().enumerate() {
                                                    @if j > 0 { ", " }
                                                    @if let Some(opp_entry_id) = opp.leaderboard_entry_id {
                                                        a href={"/leaderboards/"(leaderboard_id)"/entries/"(opp_entry_id)} { (opp.snake_name) }
                                                    } @else {
                                                        (opp.snake_name)
                                                    }
                                                }
                                            } @else {
                                                span class="sub" { "—" }
                                            }
                                        }
                                        td class="r" {
                                            (placement_badge(game.placement, game.is_draw, game.is_duel))
                                        }
                                        td class="r num" {
                                            (render_score_delta(game.display_score_change, "rating-positive", "rating-negative"))
                                        }
                                        @if has_food {
                                            td class="r num" { (game.food_eaten) }
                                        }
                                        td class="r" {
                                            a href={"/games/"(game.game_id)} class="btn sm" { "Watch" }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Pagination
                    @if total_pages > 1 {
                        div class="pagination" {
                            @if page > 0 {
                                a href={"/leaderboards/"(leaderboard_id)"/entries/"(entry_id)"?page="(page - 1)} { "Previous" }
                            } @else {
                                span class="disabled" { "Previous" }
                            }
                            span class="current" { "Page " (page + 1) " of " (total_pages) }
                            @if page < total_pages - 1 {
                                a href={"/leaderboards/"(leaderboard_id)"/entries/"(entry_id)"?page="(page + 1)} { "Next" }
                            } @else {
                                span class="disabled" { "Next" }
                            }
                        }
                    }
                }
            }
        }),
    )
    .with_description(description)
    .with_social_image(
        crate::routes::og::entry_card_path(leaderboard_id, entry_id),
        social_alt,
    )
    .with_noindex(lb.visibility == Visibility::Private)
    .into_response())
}

#[derive(serde::Deserialize)]
pub struct JoinLeaveForm {
    pub battlesnake_id: Uuid,
    /// Required to join a private leaderboard you aren't a member of yet.
    #[serde(default)]
    pub invite_code: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct LeaveForm {
    pub battlesnake_id: Uuid,
}

/// POST /leaderboards/:id/join — opt-in a snake
pub async fn join_leaderboard(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    flasher: crate::flasher::Flasher,
    Path(leaderboard_id): Path<Uuid>,
    Form(form): Form<JoinLeaveForm>,
) -> ServerResult<impl IntoResponse, Redirect> {
    let redirect = Redirect::to(&format!("/leaderboards/{leaderboard_id}"));

    // Verify leaderboard exists and is active
    let lb = leaderboard::get_leaderboard_by_id(&state.db, leaderboard_id)
        .await
        .wrap_err("Failed to fetch leaderboard")
        .with_redirect(redirect.clone())?;

    let lb = lb.ok_or_else(|| {
        crate::errors::ServerError(
            color_eyre::eyre::eyre!("Leaderboard not found"),
            redirect.clone(),
        )
    })?;

    if lb.disabled_at.is_some() {
        flasher
            .error("That leaderboard is no longer active.")
            .await
            .wrap_err("Failed to flash")
            .with_redirect(redirect.clone())?;
        return Ok(redirect);
    }

    // Native accounts must verify their email before joining a ladder
    // (DEV-2852): the web twin of the API opt-in gate.
    if crate::models::user::needs_email_verification(&state.db, user.user_id)
        .await
        .wrap_err("Failed to check email-verification gate")
        .with_redirect(redirect.clone())?
    {
        flasher
            .error("Verify your email address before joining a ladder.")
            .await
            .wrap_err("Failed to flash")
            .with_redirect(redirect.clone())?;
        return Ok(redirect);
    }

    // Verify snake belongs to user. `get_battlesnake_by_id` filters
    // deleted snakes, so a missing/deleted snake is a flash, not a 500.
    let Some(snake) = battlesnake::get_battlesnake_by_id(&state.db, form.battlesnake_id)
        .await
        .wrap_err("Failed to fetch battlesnake")
        .with_redirect(redirect.clone())?
    else {
        flasher
            .error("That battlesnake doesn't exist or has been deleted.")
            .await
            .wrap_err("Failed to flash")
            .with_redirect(redirect.clone())?;
        return Ok(redirect);
    };

    if snake.user_id != user.user_id {
        return Err(crate::errors::ServerError(
            color_eyre::eyre::eyre!("You don't own this battlesnake"),
            redirect,
        ));
    }

    if snake.retired_at.is_some() {
        flasher
            .error("This battlesnake is retired — unretire it before joining.")
            .await
            .wrap_err("Failed to flash")
            .with_redirect(redirect.clone())?;
        return Ok(redirect);
    }

    if !private_leaderboard::join_allowed(&state.db, &lb, user.user_id, form.invite_code.as_deref())
        .await
        .wrap_err("Failed to check invite code")
        .with_redirect(redirect.clone())?
    {
        flasher
            .error("That invite code isn't right. Ask the leaderboard's organizer for the current one.")
            .await
            .wrap_err("Failed to flash")
            .with_redirect(redirect.clone())?;
        return Ok(redirect);
    }

    // Opt-in (or resume if paused). Resuming also clears the registration's
    // health streak, so a snake the sweeper pulled isn't re-paused on the very
    // next sweep (see `get_or_create_registration`).
    let Some(_registration) = leaderboard_registration::get_or_create_registration(
        &state.db,
        leaderboard_id,
        form.battlesnake_id,
    )
    .await
    .wrap_err("Failed to join leaderboard")
    .with_redirect(redirect.clone())?
    else {
        // Raced a delete: the snake was live at the pre-check but is gone (or
        // its registration is 'deleted'-marked) by the time the upsert ran.
        let retired = battlesnake::get_battlesnake_by_id(&state.db, form.battlesnake_id)
            .await
            .wrap_err("Failed to recheck battlesnake")
            .with_redirect(redirect.clone())?
            .is_some_and(|snake| snake.retired_at.is_some());
        flasher
            .error(if retired {
                "This battlesnake is retired — unretire it before joining."
            } else {
                "That battlesnake doesn't exist or has been deleted."
            })
            .await
            .wrap_err("Failed to flash")
            .with_redirect(redirect.clone())?;
        return Ok(redirect);
    };

    // The active season's entry, created lazily. `None` (a gap between
    // seasons) still means the join succeeded: the snake plays once the next
    // season starts.
    leaderboard::ensure_snake_season_entry(
        &state.db,
        &state.scoring,
        leaderboard_id,
        form.battlesnake_id,
    )
    .await
    .wrap_err("Failed to create season entry")
    .with_redirect(redirect.clone())?;

    flasher
        .success(format!(
            "{} is in the matchmaking rotation on {} — it'll be picked up in upcoming games.",
            snake.name, lb.name
        ))
        .await
        .wrap_err("Failed to flash")
        .with_redirect(redirect.clone())?;

    Ok(redirect)
}

/// POST /leaderboards/:id/leave — pause a snake's league registration
pub async fn leave_leaderboard(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    flasher: crate::flasher::Flasher,
    Path(leaderboard_id): Path<Uuid>,
    Form(form): Form<LeaveForm>,
) -> ServerResult<impl IntoResponse, Redirect> {
    let redirect = Redirect::to(&format!("/leaderboards/{leaderboard_id}"));

    // Verify snake belongs to user
    let snake = battlesnake::get_battlesnake_by_id(&state.db, form.battlesnake_id)
        .await
        .wrap_err("Failed to fetch battlesnake")
        .with_redirect(redirect.clone())?
        .ok_or_else(|| {
            crate::errors::ServerError(
                color_eyre::eyre::eyre!("Battlesnake not found"),
                redirect.clone(),
            )
        })?;

    if snake.user_id != user.user_id {
        return Err(crate::errors::ServerError(
            color_eyre::eyre::eyre!("You don't own this battlesnake"),
            redirect,
        ));
    }

    // A registration may have no entry yet (joined during a gap), so leave
    // is keyed on the snake, not an entry.
    let registration =
        leaderboard_registration::get_registration(&state.db, leaderboard_id, snake.battlesnake_id)
            .await
            .wrap_err("Failed to fetch registration")
            .with_redirect(redirect.clone())?;
    if registration.is_none() {
        flasher
            .error("That battlesnake is not in this leaderboard.")
            .await
            .wrap_err("Failed to flash")
            .with_redirect(redirect.clone())?;
        return Ok(redirect);
    }

    leaderboard_registration::set_registration_disabled(
        &state.db,
        leaderboard_id,
        snake.battlesnake_id,
        Some(chrono::Utc::now()),
    )
    .await
    .wrap_err("Failed to pause registration")
    .with_redirect(redirect.clone())?;

    Ok(redirect)
}

/// Season picker: every season of the league, the shown one marked current.
/// Always rendered — even a lone Preseason gets its chip.
fn season_picker(
    leaderboard_id: Uuid,
    seasons: &[leaderboard_season::SeasonInfo],
    selected: Option<Uuid>,
) -> Markup {
    html! {
        nav class="modes seasons" aria-label="Seasons" {
            @for info in seasons {
                @if selected == Some(info.season.season_id) {
                    span class="mode on" aria-current="page" { (info.season.name) }
                } @else {
                    a class="mode" href={"/leaderboards/"(leaderboard_id)"?season="(info.season.season_id)} {
                        (info.season.name)
                    }
                }
            }
        }
    }
}

/// The one-line note above the stats when the shown season isn't the live
/// one. Nothing for the active season.
fn season_notice(
    leaderboard_id: Uuid,
    selected: Option<&leaderboard_season::SeasonInfo>,
    league_active: Option<&leaderboard_season::SeasonInfo>,
    next_season_starts_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Markup {
    html! {
        @match selected.map(|info| info.phase) {
            Some(SeasonPhase::Active) => {}
            Some(SeasonPhase::Ended) => {
                p class="empty season-notice" {
                    @if let Some(active) = league_active {
                        "This season has ended — see the live standings in "
                        a href={"/leaderboards/"(leaderboard_id)} { (active.season.name) }
                        "."
                    } @else if let Some(next) = next_season_starts_at {
                        "This season has ended. The next one starts "
                        (HumanTime::from(next).to_string()) "."
                    } @else {
                        "This season has ended."
                    }
                }
            }
            Some(SeasonPhase::Upcoming) => {
                @if let Some(info) = selected {
                    p class="empty season-notice" {
                        "This season starts " (HumanTime::from(info.season.starts_at).to_string()) "."
                    }
                }
            }
            None => {
                p class="empty season-notice" {
                    @if let Some(next) = next_season_starts_at {
                        "The next season starts " (HumanTime::from(next).to_string()) "."
                    } @else {
                        "The next season hasn't started yet."
                    }
                }
            }
        }
    }
}

/// Y-axis labels (top to bottom) and their viewBox y for the trajectory chart.
///
/// Gridlines split the range evenly, so they rarely land on whole numbers.
/// Always keep a decimal: rounding 46.6 to "47" draws a 46.9 rating above the
/// "47" line, contradicting the Rating stat. Ranges under half a point need a
/// second decimal so adjacent gridlines don't share a label.
fn rating_axis_labels(y_min: f64, y_max: f64, grid_count: usize) -> Vec<(String, String)> {
    let span = y_max - y_min;
    let decimals: usize = if span < 0.5 { 2 } else { 1 };
    (0..=grid_count)
        .map(|i| {
            let fraction = i as f64 / grid_count as f64;
            let score = y_max - fraction * span;
            let y_pos = format!("{:.0}", 10.0 + fraction * 200.0 + 4.0);
            (format!("{score:.decimals$}"), y_pos)
        })
        .collect()
}

/// Date range and game count for the plotted rating updates.
struct TrajectoryXLabels {
    /// UTC fallback text; `local-time.js` rewrites it from the `_iso` instant.
    start: String,
    start_iso: String,
    end: String,
    end_iso: String,
    games: String,
}

#[derive(Debug, PartialEq, Clone, Copy)]
struct VersionMarker<'a> {
    index: usize,
    x: f64,
    label: &'a str,
}

#[derive(Debug, PartialEq)]
enum VersionCaption<'a> {
    AtStart(&'a str),
    FirstRecorded(&'a str, chrono::DateTime<chrono::Utc>),
}

#[derive(Default, Debug, PartialEq)]
struct VersionLayout<'a> {
    caption: Option<VersionCaption<'a>>,
    markers: Vec<VersionMarker<'a>>,
}

/// Games are in rating update order. Version observations are chronological.
fn version_layout<'a>(
    points: &[leaderboard::RatingPoint],
    xs: &[f64],
    versions: &'a [(chrono::DateTime<chrono::Utc>, String)],
) -> VersionLayout<'a> {
    let [first, .., _] = points else {
        return VersionLayout::default();
    };
    let start = first.game_created_at;
    let caption = versions
        .iter()
        .rev()
        .find(|(at, _)| *at <= start)
        .map(|(_, label)| VersionCaption::AtStart(label))
        .or_else(|| {
            versions
                .first()
                .filter(|(at, _)| points.iter().any(|game| game.game_created_at >= *at))
                .map(|(at, label)| VersionCaption::FirstRecorded(label, *at))
        });

    let mut markers = Vec::<VersionMarker>::new();
    for pair in versions.windows(2) {
        let (at, label) = &pair[1];
        if *at <= start || label == &pair[0].1 {
            continue;
        }
        let Some(index) = points.iter().position(|game| game.game_created_at >= *at) else {
            continue;
        };
        // Match the polyline's zero-decimal formatting. Only the newest
        // observation survives when games share a rendered column.
        let x = xs[index].round_ties_even();
        if markers.last().is_some_and(|previous| previous.x == x) {
            markers.pop();
        }
        markers.push(VersionMarker { index, x, label });
    }
    // Sample evenly by ordinal, including both endpoints (especially newest).
    let n = markers.len();
    if n > 8 {
        markers = (0..8).map(|k| markers[k * (n - 1) / 7]).collect();
    }
    VersionLayout { caption, markers }
}

/// Compact hover payload for the entry-page trajectory chart; parsed by
/// server/frontend/src/rating-trajectory.ts. `xs[i]` is the viewBox x of
/// plotted game i (the same x the polyline draws); `points[i]` is
/// [unix_seconds, public_score_after], the score rounded to 2 decimals,
/// xs to 1. Numbers only: the payload cannot break
/// out of its <script type="application/json"> element.
fn trajectory_data_json(points: &[leaderboard::RatingPoint], xs: &[f64]) -> String {
    let round2 = |v: f64| (v * 100.0).round() / 100.0;
    serde_json::json!({
        "xs": xs.iter().map(|x| (x * 10.0).round() / 10.0).collect::<Vec<_>>(),
        "points": points
            .iter()
            .map(|p| {
                serde_json::json!([
                    p.game_created_at.timestamp(),
                    round2(p.public_score_after),
                ])
            })
            .collect::<Vec<_>>(),
    })
    .to_string()
}

fn fmt_ago(t: chrono::DateTime<chrono::Utc>) -> String {
    let secs = (chrono::Utc::now() - t).num_seconds().max(0);
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

fn ordinal(n: i32) -> String {
    match n {
        1 => "1st".to_string(),
        2 => "2nd".to_string(),
        3 => "3rd".to_string(),
        _ => format!("{n}th"),
    }
}

/// Rating delta chip. Veteran snakes move by hundredths or thousandths of a
/// point per game, so the number keeps enough decimals to stay readable: two
/// from 0.01 up, three from 0.001, four below that. A change that would still
/// print as zero renders nothing, like an exact zero. Class names are
/// caller-supplied because each surface styles deltas differently
/// ("delta up"/"delta down" vs "rating-positive"/"rating-negative").
pub(crate) fn render_score_delta(delta: f64, up_class: &str, down_class: &str) -> Markup {
    let magnitude = delta.abs();
    if magnitude < 0.00005 {
        return html! {};
    }
    let class = if delta > 0.0 { up_class } else { down_class };
    let decimals = if magnitude >= 0.01 {
        2
    } else if magnitude >= 0.001 {
        3
    } else {
        4
    };
    html! {
        span class=(class) { (format!("{delta:+.decimals$}")) }
    }
}

/// A game's placement as a badge. Sharing first place is a draw, not a win, so
/// it never gets the gold medal. Duels — finished games with exactly two
/// actual participants — read as win/lose instead: sole first place is a Win
/// and second is a Loss, because silver in a two-player game is just a loss.
pub(crate) fn placement_badge(placement: i32, is_draw: bool, is_duel: bool) -> Markup {
    html! {
        @if is_draw {
            span class="badge" { "🤝 Draw" }
        } @else if is_duel && placement == 1 {
            span class="badge ok" { "Win" }
        } @else if is_duel && placement == 2 {
            span class="badge" { "Loss" }
        } @else {
            @match placement {
                1 => span class="badge ok" { "🥇 1st" },
                2 => span class="badge" { "🥈 2nd" },
                3 => span class="badge" { "🥉 3rd" },
                // 4+ (max 4 snakes/game) — "th" is always right
                p => span class="badge" { (p) "th" },
            }
        }
    }
}

/// A game's placement in an activity feed.
pub(crate) fn render_feed_place(placement: i32, is_draw: bool) -> Markup {
    html! {
        @if is_draw {
            span class="place" { "Draw" }
        } @else {
            span class={"place p"(placement)} { (ordinal(placement)) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{placement_badge, render_feed_place, render_score_delta};

    use super::{
        VersionCaption::*, VersionLayout, VersionMarker, leaderboard::RatingPoint, version_layout,
    };

    fn game(ms: i64) -> RatingPoint {
        RatingPoint {
            game_created_at: chrono::DateTime::from_timestamp_millis(ms).unwrap(),
            public_score_after: 25.0,
        }
    }

    fn observation(ms: i64, label: &str) -> (chrono::DateTime<chrono::Utc>, String) {
        (game(ms).game_created_at, label.to_owned())
    }

    #[test]
    fn version_layout_window_and_baseline() {
        let games = [game(10), game(20), game(30)];
        let xs = [40., 320., 600.];
        let versions = [
            observation(1, "old"),
            observation(5, "base"),
            observation(10, "start"),
            observation(30, "end"),
            observation(31, "future"),
        ];
        for n in 0..2 {
            assert_eq!(
                version_layout(&games[..n], &xs[..n], &versions),
                VersionLayout::default()
            );
        }
        for rows in [&versions[..0], &versions[4..]] {
            assert_eq!(version_layout(&games, &xs, rows), VersionLayout::default());
        }
        for (rows, label) in [
            (&versions[..2], "base"),
            (&versions[..3], "start"),
            (&versions[2..3], "start"),
        ] {
            assert_eq!(
                version_layout(&games, &xs, rows),
                VersionLayout {
                    caption: Some(AtStart(label)),
                    markers: vec![]
                }
            );
        }
        assert_eq!(
            version_layout(&games, &xs, &versions).markers,
            [VersionMarker {
                index: 2,
                x: 600.,
                label: "end"
            }]
        );
        let late = [observation(11, "a"), observation(16, "b")];
        for n in 1..=2 {
            let layout = version_layout(&games, &xs, &late[..n]);
            assert_eq!(layout.caption, Some(FirstRecorded("a", late[0].0)));
            assert_eq!(
                layout.markers,
                &[VersionMarker {
                    index: 1,
                    x: 320.,
                    label: "b"
                }][..n - 1]
            );
        }
    }

    #[test]
    fn version_layout_snaps_before_collapsing_columns() {
        let games = [game(10), game(20), game(20), game(21), game(30)];
        let rows = [
            observation(0, "a"),
            observation(11, "temp"),
            observation(20, "b"),
            observation(21, "a"),
            observation(22, "a"),
        ];
        let layout = version_layout(&games, &[40., 100.5, 101., 102.7, 600.], &rows);
        assert_eq!(
            layout.markers,
            [
                VersionMarker {
                    index: 1,
                    x: 100.,
                    label: "b"
                },
                VersionMarker {
                    index: 3,
                    x: 103.,
                    label: "a"
                },
            ]
        );
        assert_eq!(
            version_layout(&games, &[40., 100., 100.1, 100.4, 600.], &rows).markers,
            [VersionMarker {
                index: 3,
                x: 100.,
                label: "a"
            }]
        );
    }

    #[test]
    fn version_layout_thins_after_collisions_and_keeps_newest() {
        let games: Vec<_> = (0..=10).map(game).collect();
        let xs: Vec<_> = (0..=10).map(f64::from).collect();
        let mut rows = vec![observation(-1, "base")];
        rows.extend((1..=10).map(|i| observation(i, &i.to_string())));
        rows.push(observation(10, "latest"));
        for (n, expected) in [
            (8, [1, 2, 3, 4, 5, 6, 7, 8]),
            (9, [1, 2, 3, 4, 5, 6, 7, 9]),
            (10, [1, 2, 3, 4, 6, 7, 8, 10]),
        ] {
            let layout = version_layout(&games[..=n], &xs[..=n], &rows);
            assert_eq!(
                layout.markers.iter().map(|m| m.index).collect::<Vec<_>>(),
                expected
            );
        }
        assert_eq!(
            version_layout(&games, &xs, &rows)
                .markers
                .last()
                .unwrap()
                .label,
            "latest"
        );
    }

    #[test]
    fn deltas_from_a_hundredth_up_show_two_decimals() {
        assert_eq!(
            render_score_delta(1.26, "delta up", "delta down").into_string(),
            r#"<span class="delta up">+1.26</span>"#
        );
        assert_eq!(
            render_score_delta(-0.033, "rating-positive", "rating-negative").into_string(),
            r#"<span class="rating-negative">-0.03</span>"#
        );
        assert_eq!(
            render_score_delta(0.01, "delta up", "delta down").into_string(),
            r#"<span class="delta up">+0.01</span>"#
        );
    }

    #[test]
    fn deltas_under_a_hundredth_show_three_decimals() {
        assert_eq!(
            render_score_delta(-0.002, "rating-positive", "rating-negative").into_string(),
            r#"<span class="rating-negative">-0.002</span>"#
        );
        assert_eq!(
            render_score_delta(0.001, "delta up", "delta down").into_string(),
            r#"<span class="delta up">+0.001</span>"#
        );
    }

    #[test]
    fn deltas_under_a_thousandth_show_four_decimals() {
        assert_eq!(
            render_score_delta(0.0004, "delta up", "delta down").into_string(),
            r#"<span class="delta up">+0.0004</span>"#
        );
        assert_eq!(
            render_score_delta(-0.00005, "rating-positive", "rating-negative").into_string(),
            r#"<span class="rating-negative">-0.0001</span>"#
        );
    }

    #[test]
    fn deltas_that_would_print_as_zero_render_nothing() {
        for delta in [0.0, -0.0, 0.00004, -0.00004] {
            assert_eq!(
                render_score_delta(delta, "delta up", "delta down").into_string(),
                "",
                "{delta}"
            );
        }
    }

    #[test]
    fn draws_never_show_a_medal() {
        assert_eq!(
            placement_badge(1, true, false).into_string(),
            r#"<span class="badge">🤝 Draw</span>"#
        );
        assert_eq!(
            placement_badge(1, true, true).into_string(),
            r#"<span class="badge">🤝 Draw</span>"#
        );
        assert_eq!(
            render_feed_place(1, true).into_string(),
            r#"<span class="place">Draw</span>"#
        );
    }

    #[test]
    fn outright_placements_keep_their_labels() {
        assert_eq!(
            placement_badge(1, false, false).into_string(),
            r#"<span class="badge ok">🥇 1st</span>"#
        );
        assert_eq!(
            placement_badge(3, false, false).into_string(),
            r#"<span class="badge">🥉 3rd</span>"#
        );
        assert_eq!(
            render_feed_place(1, false).into_string(),
            r#"<span class="place p1">1st</span>"#
        );
    }

    #[test]
    fn duels_read_as_win_and_loss() {
        assert_eq!(
            placement_badge(1, false, true).into_string(),
            r#"<span class="badge ok">Win</span>"#
        );
        assert_eq!(
            placement_badge(2, false, true).into_string(),
            r#"<span class="badge">Loss</span>"#
        );
        // Corrupt data (a two-participant game with placement 3) falls back
        // to the medal rather than guessing.
        assert_eq!(
            placement_badge(3, false, true).into_string(),
            r#"<span class="badge">🥉 3rd</span>"#
        );
    }
}

#[cfg(test)]
mod owner_name_route_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::leaderboard::{self, MIN_GAMES_FOR_RANKING};
    use crate::state::AppState;

    async fn get(pool: &PgPool, path: &str) -> (StatusCode, String) {
        let app = crate::routes::routes(AppState::test_from_pool(pool.clone()))
            .expect("asset router")
            .into_router();
        let mut builder = Request::builder().uri(path);
        if path.starts_with("/api/") {
            builder = builder.header(header::ORIGIN, "https://example.com");
        }
        let response = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn owner(pool: &PgPool, login: &str, display_name: Option<&str>) -> Uuid {
        sqlx::query_scalar!(
            "INSERT INTO users (username, display_name)
             VALUES ($1, $2) RETURNING user_id",
            login,
            display_name
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Adds a snake to the leaderboard with the given games played and food
    /// score, returning its leaderboard entry id.
    async fn entry(
        pool: &PgPool,
        leaderboard_id: Uuid,
        user_id: Uuid,
        name: &str,
        games_played: i32,
        food_score: i64,
    ) -> Uuid {
        let battlesnake_id = sqlx::query_scalar!(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'http://snake') RETURNING battlesnake_id",
            user_id,
            name
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let entry_id = leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query!(
            "UPDATE leaderboard_entries SET games_played = $2 WHERE leaderboard_entry_id = $1",
            entry_id,
            games_played
        )
        .execute(pool)
        .await
        .unwrap();
        // get_or_create_entry initializes every algorithm's row, so overwrite it.
        sqlx::query(
            "INSERT INTO food_eaten_stats (leaderboard_entry_id, food_score) VALUES ($1, $2)
             ON CONFLICT (leaderboard_entry_id) DO UPDATE SET food_score = EXCLUDED.food_score",
        )
        .bind(entry_id)
        .bind(food_score)
        .execute(pool)
        .await
        .unwrap();
        entry_id
    }

    /// Records one finished leaderboard game with the given
    /// `(entry, placement, rating delta)` rows — two rows make a duel, three
    /// or more a multiplayer game. The game and its `leaderboard_games` row
    /// are stamped `age_minutes` old so history and recent-form order are
    /// deterministic.
    async fn finished_game(
        pool: &PgPool,
        leaderboard_id: Uuid,
        results: &[(Uuid, i32, f64)],
        age_minutes: i64,
    ) -> Uuid {
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status, created_at)
             VALUES ('11x11', 'Standard', 'finished', now() - $1 * interval '1 minute')
             RETURNING game_id",
        )
        .bind(age_minutes)
        .fetch_one(pool)
        .await
        .unwrap();
        let lb_game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
             SELECT $1, $2,
                    (SELECT season_id FROM leaderboard_seasons s
                     WHERE s.leaderboard_id = $1
                       AND s.starts_at <= clock_timestamp()
                       AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at)),
                    now() - $3 * interval '1 minute'
             RETURNING leaderboard_game_id",
        )
        .bind(leaderboard_id)
        .bind(game_id)
        .bind(age_minutes)
        .fetch_one(pool)
        .await
        .unwrap();
        for &(entry_id, placement, display_score_change) in results {
            sqlx::query(
                "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id, placement)
                 VALUES ($1, $2, $3)",
            )
            .bind(game_id)
            .bind(entry_id)
            .bind(placement)
            .execute(pool)
            .await
            .unwrap();
            // The public audit pair carries the rendered delta:
            // public_score_after − (public_mu_before − 3·public_sigma_before)
            // equals `display_score_change`. The legacy column disagrees on
            // purpose, so rendering it would fail every delta assertion.
            leaderboard::create_game_result(
                pool,
                leaderboard::CreateGameResult {
                    public_tau: arena::rating_math::PUBLIC_DYNAMICS_FACTOR,
                    public_score_after: (50.0 + display_score_change) - 3.0 * 0.6,
                    public_sequence: 1,
                    public_mu_before: 50.0,
                    public_sigma_before: 0.6,
                    public_mu_after: 50.0 + display_score_change,
                    public_sigma_after: 0.6,
                    leaderboard_game_id: lb_game_id,
                    leaderboard_entry_id: entry_id,
                    placement,
                },
            )
            .await
            .unwrap();
            sqlx::query("UPDATE leaderboard_game_results SET mu_before=50,mu_after=50,sigma_before=0.6,sigma_after=0.6,display_score_change=$3 WHERE leaderboard_game_id=$1 AND leaderboard_entry_id=$2").bind(lb_game_id).bind(entry_id).bind(display_score_change+1000.).execute(pool).await.unwrap();
        }
        game_id
    }

    /// A veteran's history shows real numbers for tiny rating changes, a
    /// shared first place reads as a draw, and a duel win reads as Win
    /// rather than a medal.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_history_shows_small_deltas_and_draws(pool: PgPool) {
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;
        let user = owner(&pool, "gh-veteran", None).await;
        let veteran = entry(&pool, leaderboard_id, user, "Veteran", 3000, 0).await;
        let rival = entry(&pool, leaderboard_id, user, "Rival", 3000, 0).await;

        let draw_game = finished_game(
            &pool,
            leaderboard_id,
            &[(veteran, 1, -0.013), (rival, 1, 0.013)],
            2,
        )
        .await;
        let path = format!("/leaderboards/{leaderboard_id}/entries/{veteran}");

        let (status, body) = get(&pool, &path).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("🤝 Draw"), "shared first place is a draw");
        assert!(!body.contains("🥇 1st"), "a draw never gets the medal");
        assert!(
            body.contains(r#"aria-label="Draw">🤝</span>"#),
            "recent form shows the draw"
        );
        assert!(
            body.contains(r#"<span class="rating-negative">-0.01</span>"#),
            "tiny loss shows its number"
        );

        for feed_path in ["/".to_string(), format!("/leaderboards/{leaderboard_id}")] {
            let (status, body) = get(&pool, &feed_path).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                body.contains(r#"<span class="place">Draw</span>"#),
                "{feed_path} feed shows the draw"
            );
            assert!(!body.contains(r#"class="place p1""#), "{feed_path} no 1st");
        }

        let battlesnake_id: Uuid = sqlx::query_scalar(
            "SELECT battlesnake_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(veteran)
        .fetch_one(&pool)
        .await
        .unwrap();
        let (status, body) = get(&pool, &format!("/battlesnakes/{battlesnake_id}/profile")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("🤝 Draw"), "profile history shows the draw");
        assert!(!body.contains("🥇 1st"), "profile history has no medal");

        let (status, body) = get(&pool, &format!("/games/{draw_game}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<div class="place">Draw</div>"#),
            "game page shows the draw"
        );
        assert!(!body.contains("1st Place"), "game page has no first place");
        assert!(!body.contains("scard p1"), "game page highlights no winner");

        finished_game(
            &pool,
            leaderboard_id,
            &[(veteran, 1, 0.033), (rival, 2, -0.033)],
            1,
        )
        .await;

        let (_, body) = get(&pool, &path).await;
        assert!(
            body.contains(r#"<span class="badge ok">Win</span>"#),
            "a duel win reads as Win, not a medal"
        );
        assert!(!body.contains("🥇 1st"), "no medal for the duel win");
        assert!(!body.contains("🥈 2nd"), "no silver for the duel loss");
        assert!(body.contains(r#"<span class="rating-positive">+0.03</span>"#));

        let (_, body) = get(&pool, &format!("/leaderboards/{leaderboard_id}")).await;
        assert!(body.contains(r#"<span class="place p1">1st</span>"#));
    }

    fn assert_history_badge(body: &str, game_id: Uuid, expected: &str) {
        let (_, history) = body.split_once("Game History").expect("game history");
        let (table, _) = history.split_once("</tbody>").expect("history table");
        let watch = format!(r#"href="/games/{game_id}""#);
        let row = table
            .split("<tr>")
            .find(|row| row.contains(&watch))
            .unwrap_or_else(|| panic!("missing history row for {game_id}"));
        // Placement is the first right-aligned cell, before rating and replay.
        let (_, cells) = row.split_once(r#"<td class="r">"#).expect("placement cell");
        let (badge, _) = cells.split_once("</td>").expect("end of placement cell");
        assert_eq!(badge, expected, "placement for {game_id}");
    }

    fn recent_form(body: &str) -> &str {
        let (_, form) = body.split_once(r#"class="formrow""#).expect("recent form");
        let (_, contents) = form.split_once('>').expect("form opening tag");
        contents.split_once("</div>").expect("end of recent form").0
    }

    /// Duel history reads as win/lose: sole first place in a finished
    /// two-participant game is a Win, second is a Loss, a shared first keeps
    /// Draw, and multiplayer placements keep their medals.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_history_marks_duels_as_win_loss_and_draw(pool: PgPool) {
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;
        let user = owner(&pool, "gh-duel-badges", None).await;
        let ace = entry(&pool, leaderboard_id, user, "Ace", 4, 0).await;
        let rival = entry(&pool, leaderboard_id, user, "Rival", 4, 0).await;
        let third = entry(&pool, leaderboard_id, user, "Third", 1, 0).await;

        let ace_win = finished_game(
            &pool,
            leaderboard_id,
            &[(ace, 1, 0.02), (rival, 2, -0.02)],
            3,
        )
        .await;
        let rival_win = finished_game(
            &pool,
            leaderboard_id,
            &[(rival, 1, 0.02), (ace, 2, -0.02)],
            2,
        )
        .await;
        let draw = finished_game(&pool, leaderboard_id, &[(ace, 1, 0.0), (rival, 1, 0.0)], 1).await;
        let multiplayer = finished_game(
            &pool,
            leaderboard_id,
            &[(rival, 1, 0.0), (ace, 2, -0.01), (third, 3, -0.01)],
            0,
        )
        .await;

        let win = r#"<span class="badge ok">Win</span>"#;
        let loss = r#"<span class="badge">Loss</span>"#;
        let shared_first = r#"<span class="badge">🤝 Draw</span>"#;
        let silver = r#"<span class="badge">🥈 2nd</span>"#;
        let gold = r#"<span class="badge ok">🥇 1st</span>"#;

        for (player, on_ace_win, on_rival_win, medal) in
            [(ace, win, loss, silver), (rival, loss, win, gold)]
        {
            let (status, body) = get(
                &pool,
                &format!("/leaderboards/{leaderboard_id}/entries/{player}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_history_badge(&body, ace_win, on_ace_win);
            assert_history_badge(&body, rival_win, on_rival_win);
            assert_history_badge(&body, draw, shared_first);
            assert_history_badge(&body, multiplayer, medal);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failed_two_player_game_keeps_silver_in_entry_history_and_recent_form(pool: PgPool) {
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;
        let user = owner(&pool, "gh-failed-game", None).await;
        let ace = entry(&pool, leaderboard_id, user, "Ace", 1, 0).await;
        let rival = entry(&pool, leaderboard_id, user, "Rival", 1, 0).await;
        let game_id =
            finished_game(&pool, leaderboard_id, &[(rival, 1, 0.0), (ace, 2, 0.0)], 0).await;
        // Keep both seats and placements so only the status rules out a duel.
        sqlx::query("UPDATE games SET status = 'failed' WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();

        let (status, body) = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{ace}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_history_badge(&body, game_id, r#"<span class="badge">🥈 2nd</span>"#);
        assert_eq!(recent_form(&body), "<span>🥈</span>");
    }

    /// Recent form always shows the five newest outcomes regardless of the
    /// history page being viewed — W/L/🤝 for duels and draws, medals for
    /// multiplayer placements.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn recent_form_shows_five_newest_outcomes_on_later_page(pool: PgPool) {
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;
        let user = owner(&pool, "gh-form-row", None).await;
        let ace = entry(&pool, leaderboard_id, user, "Ace", 26, 0).await;
        let rival = entry(&pool, leaderboard_id, user, "Rival", 26, 0).await;
        let third = entry(&pool, leaderboard_id, user, "Third", 1, 0).await;

        // Newest first: duel win, duel loss, duel draw, 3-player gold, 3-player
        // silver, then 21 filler duel wins to push page 2 of the history.
        finished_game(
            &pool,
            leaderboard_id,
            &[(ace, 1, 0.01), (rival, 2, -0.01)],
            0,
        )
        .await;
        finished_game(
            &pool,
            leaderboard_id,
            &[(rival, 1, 0.01), (ace, 2, -0.01)],
            1,
        )
        .await;
        finished_game(&pool, leaderboard_id, &[(ace, 1, 0.0), (rival, 1, 0.0)], 2).await;
        finished_game(
            &pool,
            leaderboard_id,
            &[(ace, 1, 0.01), (rival, 2, -0.01), (third, 3, 0.0)],
            3,
        )
        .await;
        finished_game(
            &pool,
            leaderboard_id,
            &[(rival, 1, 0.0), (ace, 2, -0.01), (third, 3, -0.01)],
            4,
        )
        .await;
        for age in 5i64..=25 {
            finished_game(
                &pool,
                leaderboard_id,
                &[(ace, 1, 0.01), (rival, 2, -0.01)],
                age,
            )
            .await;
        }

        let (status, body) = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{ace}?page=1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Page 2 of 2"), "{body}");
        let formrow = recent_form(&body);
        assert_eq!(formrow.matches("<span").count(), 5, "{formrow}");
        let expected = concat!(
            r#"<span role="img" title="Win" aria-label="Win">W</span>"#,
            r#"<span role="img" title="Loss" aria-label="Loss">L</span>"#,
            r#"<span role="img" title="Draw" aria-label="Draw">🤝</span>"#,
            "<span>🥇</span>",
            "<span>🥈</span>",
        );
        assert!(formrow.contains(expected), "{formrow}");
        let tbody = body
            .split("Game History")
            .nth(1)
            .unwrap()
            .split("</tbody>")
            .next()
            .unwrap();
        // Page 2's rows are all filler duel wins, so the formrow above is not
        // simply mirroring the table.
        assert_eq!(
            tbody.matches(r#"class="badge ok">Win"#).count(),
            6,
            "{tbody}"
        );
    }

    /// Leaderboard surfaces show the owner's display name as link text while
    /// keeping the GitHub login as the `/users/{login}` URL key; owners
    /// without a display name fall back to their login.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn leaderboard_pages_show_owner_display_name(pool: PgPool) {
        // The homepage features the first active leaderboard, so use it.
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;

        let named = owner(&pool, "gh-display", Some("Display Person")).await;
        let plain = owner(&pool, "gh-plain", None).await;
        let named_entry = entry(
            &pool,
            leaderboard_id,
            named,
            "named-ranked",
            MIN_GAMES_FOR_RANKING + 5,
            7,
        )
        .await;
        entry(&pool, leaderboard_id, named, "named-placement", 1, 0).await;
        entry(
            &pool,
            leaderboard_id,
            plain,
            "plain-ranked",
            MIN_GAMES_FOR_RANKING,
            2,
        )
        .await;

        let named_link = r#"<a href="/users/gh-display">Display Person</a>"#;
        let plain_link = r#"<a href="/users/gh-plain">gh-plain</a>"#;

        // Ranked table, placement table, and top-eaters rail.
        let (status, body) = get(&pool, &format!("/leaderboards/{leaderboard_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.matches(named_link).count(), 3, "{body}");
        assert_eq!(body.matches(plain_link).count(), 2, "{body}");
        assert!(!body.contains(">gh-display<"), "login shown as text");

        let (status, body) = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{named_entry}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(named_link), "{body}");
        assert!(body.contains("named-ranked by Display Person on the"));
        assert!(!body.contains(">gh-display<"), "login shown as text");

        let (status, body) = get(&pool, "/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("by Display Person"), "{body}");
        assert!(!body.contains("by gh-display"));

        let (status, body) = get(
            &pool,
            &format!("/api/leaderboards/{leaderboard_id}/rankings"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let owners = |key: &str| -> Vec<(String, String)> {
            let mut rows: Vec<(String, String)> = json[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| {
                    (
                        e["owner"].as_str().unwrap().to_string(),
                        e["owner_name"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            rows.sort();
            rows
        };
        let pair = |login: &str, name: &str| (login.to_string(), name.to_string());
        assert_eq!(
            owners("ranked"),
            vec![
                pair("gh-display", "Display Person"),
                pair("gh-plain", "gh-plain")
            ]
        );
        assert_eq!(
            owners("placement"),
            vec![pair("gh-display", "Display Person")]
        );
    }

    /// A result missing its public audit fails the entry page instead of
    /// rendering a zero or legacy delta, or silently shortening the chart.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn incomplete_public_audit_errors_instead_of_falling_back(pool: PgPool) {
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;
        let user = owner(&pool, "gh-incomplete", None).await;
        let a = entry(&pool, leaderboard_id, user, "Complete", 3000, 0).await;
        let b = entry(&pool, leaderboard_id, user, "Incomplete", 3000, 0).await;
        finished_game(&pool, leaderboard_id, &[(a, 1, 0.5), (b, 2, -0.5)], 2).await;
        sqlx::query(
            "UPDATE leaderboard_game_results SET public_mu_before = NULL WHERE leaderboard_entry_id = $1",
        )
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            leaderboard::get_game_history_for_entry(&pool, b, 0, 10)
                .await
                .is_err()
        );
        let season_id: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            leaderboard::get_activity_feed(&pool, leaderboard_id, season_id, 10)
                .await
                .is_err()
        );
        sqlx::query(
            "UPDATE leaderboard_game_results SET public_score_after = NULL WHERE leaderboard_entry_id = $1",
        )
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            leaderboard::get_rating_history_for_entry(&pool, a)
                .await
                .is_err()
        );
    }
}

#[cfg(test)]
mod tombstone_route_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::leaderboard::{self, MIN_GAMES_FOR_RANKING};
    use crate::scoring::{
        ScoringRegistry, food_eaten::FoodEatenScoring, weng_lin::WengLinScoring,
        win_rate::WinRateScoring,
    };
    use crate::state::AppState;

    /// GET `path` with the production scoring algorithms registered, so the
    /// rankings API returns real per-algorithm scores.
    async fn get(pool: &PgPool, path: &str) -> (StatusCode, String) {
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        let mut builder = Request::builder().uri(path);
        if path.starts_with("/api/") {
            builder = builder.header(header::ORIGIN, "https://example.com");
        }
        let app = crate::routes::routes(state)
            .expect("asset router")
            .into_router();
        let response = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn owner(pool: &PgPool, login: &str) -> Uuid {
        sqlx::query_scalar!(
            "INSERT INTO users (username)
             VALUES ($1) RETURNING user_id",
            login
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Adds a snake to the leaderboard with the given games played and food
    /// score, returning its leaderboard entry id.
    async fn entry(
        pool: &PgPool,
        leaderboard_id: Uuid,
        user_id: Uuid,
        name: &str,
        games_played: i32,
        food_score: i64,
    ) -> Uuid {
        let battlesnake_id = sqlx::query_scalar!(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'http://snake') RETURNING battlesnake_id",
            user_id,
            name
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let entry_id = leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query!(
            "UPDATE leaderboard_entries SET games_played = $2 WHERE leaderboard_entry_id = $1",
            entry_id,
            games_played
        )
        .execute(pool)
        .await
        .unwrap();
        // get_or_create_entry initializes every algorithm's row, so overwrite it.
        sqlx::query(
            "INSERT INTO food_eaten_stats (leaderboard_entry_id, food_score) VALUES ($1, $2)
             ON CONFLICT (leaderboard_entry_id) DO UPDATE SET food_score = EXCLUDED.food_score",
        )
        .bind(entry_id)
        .bind(food_score)
        .execute(pool)
        .await
        .unwrap();
        entry_id
    }

    /// Ended-season standings tombstone soft-deleted snakes on the league
    /// page and the rankings API: the row and its rank stay, identity is
    /// blanked, no links to the snake or its owner.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ended_season_standings_tombstone_deleted_snakes(pool: PgPool) {
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('tombstone-league') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let live_owner = owner(&pool, "gh-live").await;
        let ghost_owner = owner(&pool, "gh-ghost").await;
        let live = entry(
            &pool,
            leaderboard_id,
            live_owner,
            "Live Lass",
            MIN_GAMES_FOR_RANKING + 2,
            7,
        )
        .await;
        let ghost_ranked = entry(
            &pool,
            leaderboard_id,
            ghost_owner,
            "Ghost Racer",
            MIN_GAMES_FOR_RANKING + 1,
            0,
        )
        .await;
        let ghost_placement =
            entry(&pool, leaderboard_id, ghost_owner, "Ghost Placement", 1, 0).await;
        // Rank order: the live snake leads the frozen standings.
        for (entry_id, score) in [(live, 50.0), (ghost_ranked, 40.0)] {
            sqlx::query(
                "UPDATE leaderboard_entries SET display_score = $2, public_sigma = 0, public_mu = $2
                 WHERE leaderboard_entry_id = $1",
            )
            .bind(entry_id)
            .bind(score)
            .execute(&pool)
            .await
            .unwrap();
        }

        // The Preseason ends, then the ghosts are deleted through the real
        // flow (registrations disabled exactly as in prod).
        sqlx::query(
            "UPDATE leaderboard_seasons
             SET starts_at = clock_timestamp() - interval '30 days',
                 ends_at = clock_timestamp() - interval '1 day'
             WHERE leaderboard_id = $1",
        )
        .bind(leaderboard_id)
        .execute(&pool)
        .await
        .unwrap();
        for entry_id in [ghost_ranked, ghost_placement] {
            let snake_id: Uuid = sqlx::query_scalar(
                "SELECT battlesnake_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
            )
            .bind(entry_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                crate::models::battlesnake::delete_battlesnake(&pool, snake_id, ghost_owner)
                    .await
                    .unwrap(),
                crate::models::battlesnake::DeleteBattlesnakeOutcome::Deleted
            );
        }
        let season: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1",
        )
        .bind(leaderboard_id)
        .fetch_one(&pool)
        .await
        .unwrap();

        // League page: tombstones render in the ranked and placement rows
        // with their ranks; nothing links the ghosts' names or owner.
        let (status, body) = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}?season={season}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.matches("Deleted snake").count(),
            2,
            "ranked + placement rows: {body}"
        );
        assert!(body.contains("Live Lass"), "{body}");
        assert!(!body.contains("Ghost Racer"), "{body}");
        assert!(!body.contains("Ghost Placement"), "{body}");
        assert!(!body.contains("/users/gh-ghost"), "{body}");
        assert!(body.contains(r#"<td class="rank">01</td>"#), "{body}");
        assert!(body.contains(r#"<td class="rank">02</td>"#), "{body}");

        // Rankings API: tombstone rows keep id, rank, and stats; identity
        // fields are null. Both `ranked` and `placement` share the mapper.
        let (status, body) = get(
            &pool,
            &format!("/api/leaderboards/{leaderboard_id}/rankings?season={season}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ranked = json["ranked"].as_array().unwrap();
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0]["snake_name"], "Live Lass");
        assert_eq!(ranked[0]["owner"], "gh-live");
        assert_eq!(ranked[0]["deleted"], false);
        assert_eq!(ranked[1]["rank"], 2);
        assert_eq!(ranked[1]["snake_name"], serde_json::Value::Null);
        assert_eq!(ranked[1]["owner"], serde_json::Value::Null);
        assert_eq!(ranked[1]["owner_name"], serde_json::Value::Null);
        assert_eq!(ranked[1]["deleted"], true);
        assert_eq!(ranked[1]["games_played"], MIN_GAMES_FOR_RANKING + 1);
        assert_eq!(ranked[1]["display_score"], 40.0);
        let live_score_keys = {
            let mut keys: Vec<&str> = ranked[0]["scores"]
                .as_object()
                .unwrap()
                .keys()
                .map(|k| k.as_str())
                .collect();
            keys.sort_unstable();
            keys
        };
        let mut ghost_score_keys: Vec<&str> = ranked[1]["scores"]
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        ghost_score_keys.sort_unstable();
        assert_eq!(
            ghost_score_keys, live_score_keys,
            "tombstone keeps its per-algorithm scores"
        );

        let placement = json["placement"].as_array().unwrap();
        assert_eq!(placement.len(), 1);
        assert_eq!(placement[0]["snake_name"], serde_json::Value::Null);
        assert_eq!(placement[0]["owner"], serde_json::Value::Null);
        assert_eq!(placement[0]["owner_name"], serde_json::Value::Null);
        assert_eq!(placement[0]["deleted"], true);
        assert_eq!(placement[0]["games_played"], 1);
    }
}

#[cfg(test)]
mod column_route_tests {
    use super::{BoostAction, boost_key, mint_consent_csrf, rating_axis_labels};
    use crate::components::local_time::{LocalTimeStyle, local_time};
    use crate::models::session::SESSION_COOKIE_NAME;
    use crate::routes::test_support::{
        create_user_session, session_user_id, signed_session_cookie,
    };

    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::leaderboard::{self, MIN_GAMES_FOR_RANKING};
    use crate::scoring::{
        ScoringRegistry, food_eaten::FoodEatenScoring, weng_lin::WengLinScoring,
        win_rate::WinRateScoring,
    };
    use crate::state::AppState;

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn future_entry_can_opt_out(pool: PgPool) -> cja::Result<()> {
        let (board, id) = ranked_entry(&pool, 31322, "Standard 11x11").await;
        let state = AppState::test_from_pool(pool.clone());
        let (user,snake,season):(Uuid,Uuid,Uuid)=sqlx::query_as("SELECT user_id,battlesnake_id,season_id FROM battlesnakes JOIN leaderboard_entries USING(battlesnake_id) WHERE leaderboard_entry_id=$1").bind(id).fetch_one(&pool).await?;
        let sid: Uuid =
            sqlx::query_scalar("INSERT INTO sessions(user_id) VALUES($1) RETURNING session_id")
                .bind(user)
                .fetch_one(&pool)
                .await?;
        let cookie = format!(
            "{SESSION_COOKIE_NAME}={}",
            signed_session_cookie(&state, sid)
        );
        let path = format!("/leaderboards/{board}/entries/{id}");
        let post = format!("{path}/boost");
        sqlx::query("UPDATE leaderboard_seasons SET starts_at=now()+interval '1 day',ends_at=NULL WHERE season_id=$1").bind(season).execute(&pool).await?;
        let html = request(&state, &path, &cookie, None, StatusCode::OK).await;
        assert!(!html.contains("value=\"manual\""));
        request(
            &state,
            &post,
            &cookie,
            Some(&form(&html, "disable_auto")),
            StatusCode::SEE_OTHER,
        )
        .await;
        let token = mint_consent_csrf(
            &boost_key(&state),
            &BoostAction::Manual.message(sid, user, board, id),
        );
        request(
            &state,
            &post,
            &cookie,
            Some(&format!("action=manual&csrf={token}")),
            StatusCode::CONFLICT,
        )
        .await;
        sqlx::query(
            "UPDATE leaderboard_seasons SET starts_at=now()-interval '1 day' WHERE season_id=$1",
        )
        .bind(season)
        .execute(&pool)
        .await?;
        let game: Uuid = sqlx::query_scalar(
            "INSERT INTO games(board_size,game_type) VALUES('11x11','Standard') RETURNING game_id",
        )
        .fetch_one(&pool)
        .await?;
        for v in ["A", "B"] {
            crate::models::battlesnake_version::record_battlesnake_version(
                &pool,
                snake,
                game,
                Some(v),
            )
            .await?;
        }
        let state = crate::models::rating_boost::status(&pool, id).await?;
        assert!(state.eligible && !state.auto);
        assert_eq!((state.next, state.remaining), (None, 0));
        Ok(())
    }
    async fn boost_snapshot(pool: &PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT ROW(auto_rating_boost,last_rating_boost_at,boost_until_sequence,games_played,public_mu,public_sigma,public_score)::text FROM leaderboard_entries JOIN battlesnakes USING(battlesnake_id) ORDER BY leaderboard_entry_id").fetch_all(pool).await.unwrap()
    }
    async fn request(
        state: &AppState,
        path: &str,
        cookie: &str,
        body: Option<&str>,
        expected: StatusCode,
    ) -> String {
        let before = boost_snapshot(&state.db).await;
        let mut req = Request::builder().uri(path);
        if !cookie.is_empty() {
            req = req.header("cookie", cookie);
        }
        if body.is_some() {
            req = req
                .method("POST")
                .header("content-type", "application/x-www-form-urlencoded");
        }
        let res = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(
                req.body(Body::from(body.unwrap_or_default().to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), expected);
        if expected == StatusCode::SEE_OTHER {
            assert_eq!(
                res.headers()["location"],
                path.strip_suffix("/boost").unwrap()
            );
        } else {
            assert_eq!(before, boost_snapshot(&state.db).await);
        }
        String::from_utf8(
            to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }
    fn form(html: &str, action: &str) -> String {
        let token = html
            .split_once(&format!("name=\"action\" value=\"{action}\""))
            .unwrap()
            .1
            .split_once("name=\"csrf\" value=\"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        format!("action={action}&csrf={token}")
    }
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn owner_boost_forms(pool: PgPool) -> cja::Result<()> {
        use StatusCode as S;
        let (board, id) = ranked_entry(&pool, 31320, "Standard 11x11").await;
        let state = AppState::test_from_pool(pool.clone());
        let path = format!("/leaderboards/{board}/entries/{id}");
        let post = format!("{path}/boost");
        let (user,snake):(Uuid,Uuid)=sqlx::query_as("SELECT user_id,battlesnake_id FROM battlesnakes JOIN leaderboard_entries USING(battlesnake_id) WHERE leaderboard_entry_id=$1").bind(id).fetch_one(&pool).await?;
        let session = || {
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO sessions(user_id) VALUES($1) RETURNING session_id",
            )
            .bind(user)
            .fetch_one(&pool)
        };
        let sid = session().await?;
        let expired = session().await?;
        sqlx::query("UPDATE sessions SET expires_at=now()-interval '1 hour' WHERE session_id=$1")
            .bind(expired)
            .execute(&pool)
            .await?;
        let admin = create_user_session(&pool, 31321, true).await;
        let admin_id = session_user_id(&pool, admin).await;
        let cookie = |s| format!("{SESSION_COOKIE_NAME}={}", signed_session_cookie(&state, s));
        let owner = cookie(sid);
        let signed = |s, u, b, a: BoostAction| {
            format!(
                "action={}&csrf={}",
                a.name(),
                mint_consent_csrf(&boost_key(&state), &a.message(s, u, b, id))
            )
        };
        for (header, s, u) in [
            (String::new(), sid, user),
            (format!("{SESSION_COOKIE_NAME}=bad"), sid, user),
            (cookie(expired), expired, user),
            (cookie(admin), admin, admin_id),
        ] {
            let page = request(&state, &path, &header, None, S::OK).await;
            assert!(!page.contains(&post));
            for a in [
                BoostAction::Manual,
                BoostAction::EnableAuto,
                BoostAction::DisableAuto,
            ] {
                request(
                    &state,
                    &post,
                    &header,
                    Some(&signed(s, u, board, a)),
                    S::FORBIDDEN,
                )
                .await;
            }
        }
        sqlx::query("UPDATE sessions SET flash_message='boost flash',flash_type='success' WHERE session_id=$1").bind(sid).execute(&pool).await?;
        let html = request(&state, &path, &owner, None, S::OK).await;
        assert!(html.contains("boost flash"));
        assert!(html.contains(&format!(
            "for {} rated games",
            arena::rating_math::WINDOW_GAMES
        )));
        assert!(html.contains("briefly lower your score"));
        assert!(html.contains("Boost rating adaptation"));
        assert!(html.contains("One score determines both rank and matchmaking"));
        assert!(!html.contains("experimental track"));
        assert!(!html.contains("Boosts do not affect"));
        assert!(!html.contains("for 50 rated games"));
        assert!(!html.contains(&sid.to_string()));
        assert!(
            !request(&state, &path, &owner, None, S::OK)
                .await
                .contains("boost flash")
        );
        let manual = form(&html, "manual");
        let disable = form(&html, "disable_auto");
        assert!(!html.contains("value=\"enable_auto\""));
        request(&state, &post, &owner, None, S::METHOD_NOT_ALLOWED).await;
        for body in [
            "",
            "action=manual",
            "action=manual&csrf=bad",
            &manual.replace("manual", "disable_auto"),
        ] {
            request(&state, &post, &owner, Some(body), S::FORBIDDEN).await;
        }
        request(
            &state,
            &post,
            &cookie(session().await?),
            Some(&manual),
            S::FORBIDDEN,
        )
        .await;
        let wrong = Uuid::new_v4();
        request(
            &state,
            &format!("/leaderboards/{wrong}/entries/{id}/boost"),
            &owner,
            Some(&signed(sid, user, wrong, BoostAction::Manual)),
            S::NOT_FOUND,
        )
        .await;
        request(&state, &post, &owner, Some(&disable), S::SEE_OTHER).await;
        let off = request(&state, &path, &owner, None, S::OK).await;
        assert!(!off.contains("value=\"disable_auto\""));
        let enable = form(&off, "enable_auto");
        request(&state, &post, &owner, Some(&manual), S::SEE_OTHER).await;
        let snapshot = boost_snapshot(&pool).await;
        request(&state, &post, &owner, Some(&manual), S::SEE_OTHER).await;
        assert_eq!(snapshot, boost_snapshot(&pool).await);
        let page = request(&state, &path, &owner, None, S::OK).await;
        assert!(page.contains("Next boost available"));
        assert!(page.contains("disabled>Boost rating adaptation"));
        let status = crate::models::rating_boost::status(&pool, id).await?;
        assert!(!status.auto);
        assert_eq!(status.remaining, arena::rating_math::WINDOW_GAMES);
        sqlx::query("UPDATE leaderboard_seasons SET starts_at=now()-interval '2 days',ends_at=now()-interval '1 day' WHERE season_id=(SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id=$1)").bind(id).execute(&pool).await?;
        request(&state, &post, &owner, Some(&manual), S::CONFLICT).await;
        request(&state, &post, &owner, Some(&enable), S::SEE_OTHER).await;
        let after = crate::models::rating_boost::status(&pool, id).await?;
        assert!(after.auto);
        assert_eq!(
            (after.next, after.remaining),
            (status.next, status.remaining)
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM battlesnake_versions WHERE battlesnake_id=$1"
            )
            .bind(snake)
            .fetch_one(&pool)
            .await?,
            0
        );
        Ok(())
    }
    /// GET `path` with the production scoring algorithms registered.
    async fn get(pool: &PgPool, path: &str) -> String {
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(WengLinScoring));
        scoring.register(Box::new(WinRateScoring));
        scoring.register(Box::new(FoodEatenScoring));
        state.scoring = std::sync::Arc::new(scoring);
        let app = crate::routes::routes(state)
            .expect("asset router")
            .into_router();
        let response = app
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8_lossy(&body).into_owned()
    }

    /// A ranked entry with a nonzero food score on the named seeded ladder.
    async fn ranked_entry(pool: &PgPool, github_id: i64, leaderboard_name: &str) -> (Uuid, Uuid) {
        let leaderboard_id = sqlx::query_scalar!(
            "SELECT leaderboard_id FROM leaderboards WHERE name = $1",
            leaderboard_name
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let user_id = sqlx::query_scalar!(
            "INSERT INTO users (username)
             VALUES ($1) RETURNING user_id",
            format!("gh-{github_id}")
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let battlesnake_id = sqlx::query_scalar!(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, 'ranked', 'http://snake') RETURNING battlesnake_id",
            user_id
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let entry_id = leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query!(
            "UPDATE leaderboard_entries SET games_played = $2 WHERE leaderboard_entry_id = $1",
            entry_id,
            MIN_GAMES_FOR_RANKING
        )
        .execute(pool)
        .await
        .unwrap();
        // get_or_create_entry initializes every algorithm's row, so overwrite it.
        sqlx::query(
            "INSERT INTO food_eaten_stats (leaderboard_entry_id, food_score) VALUES ($1, 5)
             ON CONFLICT (leaderboard_entry_id) DO UPDATE SET food_score = EXCLUDED.food_score",
        )
        .bind(entry_id)
        .execute(pool)
        .await
        .unwrap();
        (leaderboard_id, entry_id)
    }

    /// Win % is the only win-rate column (#232: "1st place %" was the same
    /// number twice). Constrictor never has food, so its pages drop every
    /// food stat, even if stale scores exist and even when the URL asks to
    /// sort by food (#233).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn leaderboard_columns_by_mode(pool: PgPool) {
        for (github_id, name, has_food) in [
            (2331, "Standard 11x11", true),
            (2332, "Constrictor 11x11", false),
        ] {
            let (leaderboard_id, entry_id) = ranked_entry(&pool, github_id, name).await;
            for path in [
                format!("/leaderboards/{leaderboard_id}"),
                format!("/leaderboards/{leaderboard_id}?sort=food_eaten"),
            ] {
                let body = get(&pool, &path).await;
                assert!(body.contains(">Win %<"), "{path}");
                assert!(!body.contains("1st place"), "{path}");
                assert_eq!(body.contains(">Food<"), has_food, "{path} food column");
                assert_eq!(body.contains("Food eaten"), has_food, "{path} food sort");
                assert_eq!(body.contains("Top eaters"), has_food, "{path} top eaters");
            }

            let body = get(
                &pool,
                &format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
            )
            .await;
            assert_eq!(body.contains("Food Eaten"), has_food, "{name} entry scores");
            assert!(body.contains("Win Rate"), "{name} entry scores");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_page_shows_wins_draws_losses(pool: PgPool) -> cja::Result<()> {
        use crate::leaderboard_ratings::tests::{create_snake, create_user};
        let owner = create_user(&pool, 3398).await?;
        let snake = create_snake(&pool, owner, "Snake").await?;
        let ladder = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE name='Standard 11x11'",
        )
        .fetch_one(&pool)
        .await?;
        let (entry, rival) =
            crate::scoring::win_rate::tests::seed_record(&pool, ladder, snake, owner).await?;
        let url = |id: Uuid| format!("/leaderboards/{ladder}/entries/{id}");
        let body = get(&pool, &url(entry)).await;
        let played = r#"<td>Win Rate</td><td class="r num">25.0</td><td><span class="sub">wins 1 · draws 1 · losses 2 · games_played 4</span>"#;
        assert!(body.contains(played));
        assert!(!body.contains("losses 3"));
        assert!(body.contains(r#">Win Rate</div><div class="value">25%</div>"#));
        assert!(body.contains("<small>1 won</small>"));
        assert!(body.contains("<td>Weng-Lin</td>"));
        let rival_row = r#"<td>Win Rate</td><td class="r num">50.0</td><td><span class="sub">wins 3 · draws 2 · losses 1 · games_played 6</span>"#;
        assert!(get(&pool, &url(rival)).await.contains(rival_row));

        sqlx::query(
            "UPDATE leaderboard_seasons SET starts_at = now() - interval '2 days', ends_at = now() - interval '1 day' WHERE leaderboard_id = $1",
        ).bind(ladder).execute(&pool).await?;
        sqlx::query(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at) VALUES ($1,'Season 2',now())",
        ).bind(ladder).execute(&pool).await?;

        let next = crate::models::leaderboard::get_or_create_entry(&pool, ladder, snake)
            .await?
            .unwrap();
        let fresh = get(&pool, &url(next.leaderboard_entry_id)).await;
        assert!(fresh.contains(r#"<td>Win Rate</td><td class="r num">0.0</td><td><span class="sub">wins 0 · draws 0 · losses 0 · games_played 0</span>"#));
        assert!(!fresh.contains(played));
        assert!(get(&pool, &url(entry)).await.contains(played));
        assert!(get(&pool, &url(rival)).await.contains(rival_row));
        Ok(())
    }

    /// The entry page shows one public score: the big "Rating" stat is the
    /// public ranking score (matching the rank shown next to it), and the
    /// Weng-Lin details row carries that score's public μ/σ — never the live
    /// rating, which stays internal.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_page_shows_public_stat_and_public_details(pool: PgPool) {
        let (leaderboard_id, entry_id) = ranked_entry(&pool, 30201, "Standard 11x11").await;
        sqlx::query(
            "UPDATE leaderboard_entries SET display_score = 30.0, public_sigma = 0, public_mu = 39.1
             WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .execute(&pool)
        .await
        .unwrap();

        let body = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
        )
        .await;
        // Big stat = the public ranking score, not the live one: the live
        // 30.0 must not own the `value` div that the 39.1 stat renders into.
        assert!(body.contains(r#"class="value">39.1<"#), "{body}");
        assert!(!body.contains(r#"class="value">30.0<"#), "{body}");
        // Weng-Lin row: the public score and its pair, no live rating.
        assert!(body.contains("mu 39.10 · sigma 0.00"), "{body}");
        assert!(!body.contains("live rating"), "{body}");
    }

    /// A Weng-Lin algorithm that disagrees with the public columns on every
    /// read. Pages that show it would render 777.7.
    struct DisagreeingWengLin;

    #[async_trait::async_trait]
    impl crate::scoring::ScoringAlgorithm for DisagreeingWengLin {
        fn key(&self) -> &'static str {
            crate::scoring::weng_lin::WENG_LIN_KEY
        }
        fn display_name(&self) -> &'static str {
            "Weng-Lin"
        }
        fn score_column_name(&self) -> &'static str {
            "Rating"
        }
        async fn initialize_entry(&self, _pool: &PgPool, _id: Uuid) -> cja::Result<()> {
            Ok(())
        }
        async fn process_game_result(
            &self,
            _conn: &mut sqlx::PgConnection,
            _event: &crate::scoring::GameResultEvent,
        ) -> cja::Result<bool> {
            Ok(true)
        }
        async fn get_scores(
            &self,
            _pool: &PgPool,
            ids: &[Uuid],
        ) -> cja::Result<Vec<crate::scoring::EntryScore>> {
            Ok(ids.iter().map(|&id| self.score(id)).collect())
        }
        async fn get_entry_score(
            &self,
            _pool: &PgPool,
            id: Uuid,
        ) -> cja::Result<Option<crate::scoring::EntryScore>> {
            Ok(Some(self.score(id)))
        }
    }

    impl DisagreeingWengLin {
        fn score(&self, id: Uuid) -> crate::scoring::EntryScore {
            crate::scoring::EntryScore {
                leaderboard_entry_id: id,
                score: 777.7,
                details: vec![("mu".to_string(), "777.70".to_string())],
            }
        }
    }

    /// One public score per response: the league table's Rating cell and the
    /// entry page's Weng-Lin row come from the row that ordered the page,
    /// even when the registered algorithm reports something else.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn pages_render_the_ordering_rows_public_score_not_the_algorithm(pool: PgPool) {
        let (leaderboard_id, entry_id) = ranked_entry(&pool, 30205, "Standard 11x11").await;
        sqlx::query(
            "UPDATE leaderboard_entries SET public_sigma = 0, public_mu = 41.2
             WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut state = AppState::test_from_pool(pool.clone());
        let mut scoring = ScoringRegistry::new();
        scoring.register(Box::new(DisagreeingWengLin));
        state.scoring = std::sync::Arc::new(scoring);
        let app = crate::routes::routes(state)
            .expect("asset router")
            .into_router();
        for path in [
            format!("/leaderboards/{leaderboard_id}"),
            format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body = String::from_utf8_lossy(&body).into_owned();
            assert!(!body.contains("777.7"), "{path}: {body}");
            assert!(body.contains("41.2"), "{path}: {body}");
        }
    }

    /// A 5-point range puts gridlines 1.25 apart. Whole-number labels read
    /// 49, 48, 47, 45, 44 and put a 46.9 rating above the "47" line.
    #[test]
    fn rating_axis_labels_keep_fractional_gridlines() {
        let labels = |y_min, y_max| -> Vec<String> {
            rating_axis_labels(y_min, y_max, 4)
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        };
        assert_eq!(
            labels(44.08, 49.08),
            ["49.1", "47.8", "46.6", "45.3", "44.1"]
        );
        assert_eq!(
            labels(48.9, 49.3),
            ["49.30", "49.20", "49.10", "49.00", "48.90"]
        );
    }

    /// The trajectory chart covers only the most recent games, so its x axis
    /// says when the first and last plotted games were played and how many
    /// games it spans.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_page_labels_rating_trajectory_time_range(pool: PgPool) {
        let (leaderboard_id, entry_id) = ranked_entry(&pool, 30202, "Standard 11x11").await;
        let season_id: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        for (created_at, mu) in [
            ("2026-12-05 08:15:00+00", 25.0),
            ("2026-12-07 12:00:00+00", 26.0),
            ("2026-12-09 14:05:00+00", 27.0),
        ] {
            let game_id: Uuid = sqlx::query_scalar(
                "INSERT INTO games (board_size, game_type, status)
                 VALUES ('11x11', 'Standard', 'finished') RETURNING game_id",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let leaderboard_game_id: Uuid = sqlx::query_scalar(
                "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
                 VALUES ($1, $2, $3, $4::timestamptz) RETURNING leaderboard_game_id",
            )
            .bind(leaderboard_id)
            .bind(game_id)
            .bind(season_id)
            .bind(created_at)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO leaderboard_game_results
                     (leaderboard_game_id, leaderboard_entry_id, placement,
                      mu_before, mu_after, sigma_before, sigma_after, display_score_change, public_sequence, public_score_after,
                      public_mu_before, public_sigma_before, public_mu_after, public_sigma_after)
                 VALUES ($1, $2, 1, $3, $3, 0.0, 0.0, 0.0,(SELECT count(*) + 1 FROM leaderboard_game_results WHERE leaderboard_entry_id = $2), $3 - 1.0,
                         $3 - 1.0, 0.0, $3 - 1.0, 0.0)",
            )
            .bind(leaderboard_game_id)
            .bind(entry_id)
            .bind(mu)
            .execute(&pool)
            .await
            .unwrap();
        }

        let body = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
        )
        .await;
        let chart = body
            .split(r#"class="rating-chart""#)
            .nth(1)
            .and_then(|rest| rest.split("</svg>").next())
            .expect("rating chart renders");
        assert!(chart.contains(">Dec 5 08:15 UTC<"), "{chart}");
        assert!(chart.contains(">Dec 9 14:05 UTC<"), "{chart}");
        assert!(chart.contains(">last 3 games<"), "{chart}");
    }

    fn polyline_points(chart: &str, class: &str) -> Vec<(i32, i32)> {
        let prefix = format!(r#"<polyline class="{class}" points=""#);
        let (_, rest) = chart
            .split_once(&prefix)
            .unwrap_or_else(|| panic!("missing {class} polyline"));
        let (points, _) = rest.split_once('"').expect("closed points attribute");
        points
            .split_whitespace()
            .map(|point| {
                let (x, y) = point.split_once(',').expect("SVG coordinate pair");
                (x.parse().unwrap(), y.parse().unwrap())
            })
            .collect()
    }

    /// The entry page embeds the chart's plotted points — timestamps, public
    /// scores, and the x positions the polyline draws — as one numbers-only
    /// JSON block for the hover crosshair (DEV-3072). Order is charting order
    /// (oldest first) and every value matches get_rating_history_for_entry.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_page_embeds_trajectory_point_data(pool: PgPool) {
        let (leaderboard_id, entry_id) = ranked_entry(&pool, 30721, "Standard 11x11").await;
        let (season_id, snake_id) = sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT season_id, battlesnake_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        for (created_at, mu) in [
            ("2026-12-05 08:15:00+00", 25.0),
            ("2026-12-07 12:00:00+00", 26.0),
            ("2026-12-09 14:05:00+00", 27.0),
        ] {
            let game_id: Uuid = sqlx::query_scalar(
                "INSERT INTO games (board_size, game_type, status)
                 VALUES ('11x11', 'Standard', 'finished') RETURNING game_id",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let leaderboard_game_id: Uuid = sqlx::query_scalar(
                "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
                 VALUES ($1, $2, $3, $4::timestamptz) RETURNING leaderboard_game_id",
            )
            .bind(leaderboard_id)
            .bind(game_id)
            .bind(season_id)
            .bind(created_at)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO leaderboard_game_results
                     (leaderboard_game_id, leaderboard_entry_id, placement,
                      mu_before, mu_after, sigma_before, sigma_after, display_score_change,
                      created_at, public_sequence, public_score_after,
                      public_mu_before, public_sigma_before, public_mu_after, public_sigma_after)
                 VALUES ($1, $2, 1, $3, $3, 0.0, 0.0, 0.0, $4::timestamptz, (SELECT count(*) + 1 FROM leaderboard_game_results WHERE leaderboard_entry_id = $2), $3 - 1.0,
                         $3 - 1.0, 0.0, $3 - 1.0, 0.0)",
            )
            .bind(leaderboard_game_id)
            .bind(entry_id)
            .bind(mu)
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }

        let path = format!("/leaderboards/{leaderboard_id}/entries/{entry_id}");
        let escaped = "v&lt;/title&gt;&lt;script&gt;&amp;";
        for (day, label) in [(6, "v</title><script>&"), (4, "base&old"), (10, "future")] {
            sqlx::query("INSERT INTO battlesnake_versions (battlesnake_version_id,battlesnake_id,version,first_seen_at)
                         VALUES ($1,$2,$3,$4::timestamptz)")
                .bind(Uuid::new_v4()).bind(snake_id).bind(label).bind(format!("2026-12-{day:02} 00:00:00+00"))
                .execute(&pool).await.unwrap();
            if day == 6 {
                let body = get(&pool, &path).await;
                let first_seen: chrono::DateTime<chrono::Utc> =
                    "2026-12-06T00:00:00Z".parse().unwrap();
                assert!(body.contains(&format!(
                    "Version <bdi>{escaped}</bdi> (first recorded {})",
                    local_time(first_seen, LocalTimeStyle::Short).into_string()
                )));
                for absent in ["Version at start", "version-marker", "Version change"] {
                    assert!(!body.contains(absent));
                }
            }
        }

        let body = get(&pool, &path).await;
        let chart = body
            .split_once(r#"class="rating-chart""#)
            .unwrap()
            .1
            .split_once("</div>")
            .unwrap()
            .0;
        assert!(chart.contains("Version at start <bdi>base&amp;old</bdi>"));
        assert!(chart.contains("Version change"));
        for absent in ["first recorded", "future", "v</title><script>"] {
            assert!(!chart.contains(absent));
        }
        let marker = r#"<g class="version-marker""#;
        assert_eq!(chart.matches(marker).count(), 1);
        let group = chart
            .split_once(marker)
            .unwrap()
            .1
            .split_once("</g>")
            .unwrap()
            .0;
        let title = format!("Version {escaped} · Dec 7 12:00 UTC");
        assert!(group.contains(r#"data-index="1""#));
        assert!(group.contains(&format!(r#"aria-label="{title}"><title>{title}</title>"#)));
        let x = polyline_points(chart, "line")[1].0;
        assert!(group.contains(&format!(
            r#"<line x1="{x}" x2="{x}" y1="10" y2="210"></line>"#
        )));
        assert_eq!(
            body.matches(r#"id="rating-trajectory-data""#).count(),
            1,
            "{body}"
        );
        assert!(
            body.contains(&crate::arena_assets::asset_url("rating-trajectory.js")),
            "{body}"
        );
        let json = body
            .split(r#"<script type="application/json" id="rating-trajectory-data">"#)
            .nth(1)
            .and_then(|rest| rest.split("</script>").next())
            .expect("trajectory data block");
        assert!(!json.contains(escaped) && !json.contains("base") && !json.contains("v</title>"));
        let data: serde_json::Value = serde_json::from_str(json).expect("valid JSON");
        assert_eq!(data["xs"], serde_json::json!([40.0, 324.6, 600.0]));
        assert_eq!(
            data["points"],
            serde_json::json!([[1796458500, 24.0], [1796644800, 25.0], [1796825100, 26.0],]),
            "{json}"
        );
    }

    /// The `< 2 points` branch of the trajectory guard: an entry whose
    /// rating history has a single point (one rated game — the guard counts
    /// get_rating_history_for_entry rows) serves the empty-state message and
    /// neither the hover payload block nor the rating-trajectory script
    /// asset (DEV-3072). get() asserts a 200 response, so the page rendered.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_page_skips_trajectory_data_below_two_points(pool: PgPool) {
        let (leaderboard_id, entry_id) = ranked_entry(&pool, 30722, "Standard 11x11").await;
        let season_id: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        // Exactly one rated game: one point, below the `>= 2` guard.
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'Standard', 'finished') RETURNING game_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let leaderboard_game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
             VALUES ($1, $2, $3, '2026-12-09 14:05:00+00') RETURNING leaderboard_game_id",
        )
        .bind(leaderboard_id)
        .bind(game_id)
        .bind(season_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO leaderboard_game_results
                 (leaderboard_game_id, leaderboard_entry_id, placement,
                  mu_before, mu_after, sigma_before, sigma_after, display_score_change,
                  created_at, public_sequence, public_score_after,
                  public_mu_before, public_sigma_before, public_mu_after, public_sigma_after)
             VALUES ($1, $2, 1, 25.0, 25.0, 0.0, 0.0, 0.0, '2026-12-09 14:05:00+00', 1, 24,
                     24, 0, 24, 0)",
        )
        .bind(leaderboard_game_id)
        .bind(entry_id)
        .execute(&pool)
        .await
        .unwrap();

        // get() asserts the response is a 200, so the page is really rendered.
        let body = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
        )
        .await;
        assert!(
            body.contains("Not enough games yet to chart a trajectory."),
            "{body}"
        );
        assert!(!body.contains("rating-trajectory-data"), "{body}");
        assert!(!body.contains("rating-trajectory."), "{body}");
    }

    /// The trajectory chart draws one line, the public ranking score in
    /// application order, so for an idle entry its newest point is the big
    /// "Rating" stat, the page description and the social card's rating.
    /// Game timestamps run out of application order on purpose.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn entry_page_charts_the_public_score_only(pool: PgPool) {
        let (leaderboard_id, entry_id) = ranked_entry(&pool, 30203, "Standard 11x11").await;
        let season_id: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        for (created_at, mu) in [
            ("2026-12-01 00:00:00+00", 10.0),
            ("2026-12-12 00:00:00+00", 20.0),
            ("2026-12-11 00:00:00+00", 30.0),
        ] {
            let game_id: Uuid = sqlx::query_scalar(
                "INSERT INTO games (board_size, game_type, status)
                 VALUES ('11x11', 'Standard', 'finished') RETURNING game_id",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let leaderboard_game_id: Uuid = sqlx::query_scalar(
                "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
                 VALUES ($1, $2, $3, $4::timestamptz) RETURNING leaderboard_game_id",
            )
            .bind(leaderboard_id)
            .bind(game_id)
            .bind(season_id)
            .bind(created_at)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO leaderboard_game_results
                     (leaderboard_game_id, leaderboard_entry_id, placement,
                      mu_before, mu_after, sigma_before, sigma_after, display_score_change,
                      created_at, public_sequence, public_score_after,
                      public_mu_before, public_sigma_before, public_mu_after, public_sigma_after)
                 VALUES ($1, $2, 1, $3, $3, 0.0, 0.0, 0.0, $4::timestamptz, (SELECT count(*) + 1 FROM leaderboard_game_results WHERE leaderboard_entry_id = $2), $3 - 1.0,
                         $3 - 1.0, 0.0, $3 - 1.0, 0.0)",
            )
            .bind(leaderboard_game_id)
            .bind(entry_id)
            .bind(mu)
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }

        // Simulate the replayed entry at rest before the next game.
        sqlx::query("UPDATE leaderboard_entries SET public_mu = 35, public_sigma = 2, display_score = 30 WHERE leaderboard_entry_id = $1")
            .bind(entry_id).execute(&pool).await.unwrap();
        let points = leaderboard::get_rating_history_for_entry(&pool, entry_id)
            .await
            .unwrap();
        let public: Vec<f64> = points.iter().map(|p| p.public_score_after).collect();
        assert_eq!(public, vec![9.0, 19.0, 29.0]);

        // The middle game started after the final update's game. Its version
        // change must still be inside the plotted date range.
        sqlx::query(
            "INSERT INTO battlesnake_versions (battlesnake_id, version, first_seen_at)
             SELECT battlesnake_id, v.label, v.seen
             FROM leaderboard_entries CROSS JOIN (VALUES
                 ('base', TIMESTAMPTZ '2026-12-01 00:00:00+00'),
                 ('next', TIMESTAMPTZ '2026-12-11 12:00:00+00')
             ) AS v(label, seen)
             WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .execute(&pool)
        .await
        .unwrap();

        let body = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
        )
        .await;
        assert!(body.contains(">Rating<"), "{body}");
        assert!(body.contains(r#"class="value">29.0<"#));
        assert!(body.contains("rating 29.0,"));
        assert!(body.contains(r#""xs":[40.0,320.0,600.0]"#));
        let chart = body
            .split(r#"class="rating-chart""#)
            .nth(1)
            .and_then(|rest| rest.split("</svg>").next())
            .expect("rating chart renders");
        // One line on the padded 7–31 scale, ending at Rating 29 (y=27).
        assert_eq!(
            polyline_points(chart, "line"),
            [(40, 193), (320, 110), (600, 27)]
        );
        assert_eq!(chart.matches("<polyline").count(), 1, "{chart}");
        assert!(chart.contains(">Dec 1 00:00 UTC<"), "{chart}");
        assert!(chart.contains(">Dec 12 00:00 UTC<"), "{chart}");
        assert!(
            chart.contains(">Version next · Dec 12 00:00 UTC<"),
            "{chart}"
        );
        assert!(
            chart.contains(">last 3 games · by update order<"),
            "{chart}"
        );
        assert!(
            body.contains("Public rating after each game (ranks by this)"),
            "{body}"
        );
        assert!(!body.contains("Live rating"), "{body}");
        let card = crate::routes::og::load_entry_card(
            &AppState::test_from_pool(pool.clone()),
            leaderboard_id,
            entry_id,
            &[],
            chrono::Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(card.stats[1].label, "Rating");
        assert_eq!(card.stats[1].value, "29.0");
    }

    /// An idle entry with more history than the chart cap, whose game
    /// timestamps run backwards against application order: the chart keeps
    /// the newest 500 by `public_sequence`, oldest first, labels the span it
    /// actually plots, and ends on the stored Rating.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rating_history_keeps_the_500_game_cap(pool: PgPool) {
        let (leaderboard_id, entry_id) = ranked_entry(&pool, 30204, "Standard 11x11").await;
        let season_id: Uuid = sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_entries WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        // 503 games, one an hour, created newest-first: the game created at
        // hour h is applied as sequence 504 − h and scores 505 − h (σ = 0).
        sqlx::query(
            "WITH g AS (
                 INSERT INTO games (board_size, game_type, status)
                 SELECT '11x11', 'Standard', 'finished' FROM generate_series(1, 503)
                 RETURNING game_id
             ), numbered AS (
                 SELECT game_id, row_number() OVER (ORDER BY game_id) AS h FROM g
             ), lg AS (
                 INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
                 SELECT $1, game_id, $2,
                        TIMESTAMPTZ '2026-12-01 00:00:00+00' + make_interval(hours => h::int)
                 FROM numbered
                 RETURNING leaderboard_game_id, created_at
             ), hours AS (
                 SELECT leaderboard_game_id, created_at,
                        (EXTRACT(EPOCH FROM created_at - TIMESTAMPTZ '2026-12-01 00:00:00+00')
                            / 3600)::bigint AS h
                 FROM lg
             )
             INSERT INTO leaderboard_game_results
                 (leaderboard_game_id, leaderboard_entry_id, placement,
                  mu_before, mu_after, sigma_before, sigma_after, display_score_change,
                  created_at, public_sequence, public_score_after,
                  public_mu_before, public_sigma_before, public_mu_after, public_sigma_after)
             SELECT leaderboard_game_id, $3, 1, 0.0, 0.0, 0.0, 0.0, 0.0, created_at,
                    504 - h, (505 - h)::float8,
                    (505 - h)::float8, 0.0, (505 - h)::float8, 0.0
             FROM hours",
        )
        .bind(leaderboard_id)
        .bind(season_id)
        .bind(entry_id)
        .execute(&pool)
        .await
        .unwrap();
        // At rest after its newest game (sequence 503, score 504).
        sqlx::query(
            "UPDATE leaderboard_entries SET public_mu = 504, public_sigma = 0, display_score = 1
             WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .execute(&pool)
        .await
        .unwrap();

        let points = leaderboard::get_rating_history_for_entry(&pool, entry_id)
            .await
            .unwrap();
        assert_eq!(points.len(), 500);
        for (idx, point) in points.iter().enumerate() {
            // Sequences 1-3 fall outside the cap: the first plotted is 4.
            assert_eq!(point.public_score_after, idx as f64 + 5.0, "point {idx}");
        }
        let body = get(
            &pool,
            &format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
        )
        .await;
        assert!(
            body.contains(">last 500 games · by update order<"),
            "{body}"
        );
        assert_eq!(polyline_points(&body, "line").len(), 500);
        assert!(!body.contains("line raw"));
        // Plotted games were created from hour 1 to hour 500.
        assert!(body.contains(">Dec 1 01:00 UTC<"), "{body}");
        assert!(body.contains(">Dec 21 20:00 UTC<"), "{body}");
        // Newest point, stat, description and card agree at their precision.
        assert_eq!(points.last().unwrap().public_score_after, 504.0);
        assert!(body.contains(r#"class="value">504.0<"#), "{body}");
        assert!(body.contains("rating 504.0,"), "{body}");
        let card = crate::routes::og::load_entry_card(
            &AppState::test_from_pool(pool.clone()),
            leaderboard_id,
            entry_id,
            &[],
            chrono::Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(card.stats[1].value, "504.0");
    }
}

#[cfg(test)]
mod cosmetics_route_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::leaderboard::{self, MIN_GAMES_FOR_RANKING};
    use crate::state::AppState;

    async fn get(pool: &PgPool, path: &str) -> (StatusCode, String) {
        let app = crate::routes::routes(AppState::test_from_pool(pool.clone()))
            .expect("asset router")
            .into_router();
        let response = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn owner(pool: &PgPool, login: &str) -> Uuid {
        sqlx::query_scalar!(
            "INSERT INTO users (username)
             VALUES ($1) RETURNING user_id",
            login
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Adds a snake with the given cosmetic look (color, head, tail) to the
    /// leaderboard at the given games played, returning its entry id.
    async fn entry(
        pool: &PgPool,
        leaderboard_id: Uuid,
        user_id: Uuid,
        name: &str,
        games_played: i32,
        look: (&str, &str, &str),
    ) -> Uuid {
        let battlesnake_id = sqlx::query_scalar!(
            "INSERT INTO battlesnakes (user_id, name, url, color, head, tail)
             VALUES ($1, $2, 'http://snake', $3, $4, $5) RETURNING battlesnake_id",
            user_id,
            name,
            look.0,
            look.1,
            look.2
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let entry_id = leaderboard::get_or_create_entry(pool, leaderboard_id, battlesnake_id)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query!(
            "UPDATE leaderboard_entries SET games_played = $2 WHERE leaderboard_entry_id = $1",
            entry_id,
            games_played
        )
        .execute(pool)
        .await
        .unwrap();
        entry_id
    }

    /// Ranked and placement rows each show their own snake's head and tail
    /// art (the mini avatar that replaced the plain colour chip), and the
    /// declared colour flows through `--snake`.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ranked_and_placement_rows_show_their_own_head_and_tail(pool: PgPool) {
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;

        let user = owner(&pool, "gh-cosmetic").await;
        entry(
            &pool,
            leaderboard_id,
            user,
            "cosmetic-ranked",
            MIN_GAMES_FOR_RANKING,
            ("#FF4F86", "alligator", "bolt"),
        )
        .await;
        entry(
            &pool,
            leaderboard_id,
            user,
            "cosmetic-placement",
            MIN_GAMES_FOR_RANKING - 1,
            ("", "", ""),
        )
        .await;
        entry(
            &pool,
            leaderboard_id,
            user,
            "cosmetic-puffin",
            MIN_GAMES_FOR_RANKING,
            ("#da8a1a", "beach-puffin-special", "beach-puffin-special"),
        )
        .await;

        let (status, body) = get(&pool, &format!("/leaderboards/{leaderboard_id}")).await;
        assert_eq!(status, StatusCode::OK);

        let head_d = crate::og::board::shape(arena::design_kit::AssetKind::Head, "alligator")
            .expect("alligator in catalog")
            .d;
        let tail_d = crate::og::board::shape(arena::design_kit::AssetKind::Tail, "bolt")
            .expect("bolt in catalog")
            .d;
        let default_d = crate::og::board::shape(arena::design_kit::AssetKind::Head, "default")
            .expect("default in catalog")
            .d;

        // Exactly once each: a regression that gives every row the same art
        // trips these, and the default shape doubling as the fallback means
        // only an exact count distinguishes "default snake rendered" from
        // "custom slug ignored".
        assert_eq!(body.matches(head_d).count(), 1, "alligator head once");
        assert_eq!(body.matches(tail_d).count(), 1, "bolt tail once");
        assert_eq!(body.matches(default_d).count(), 1, "default head once");

        assert!(
            body.contains(r#"style="--snake: #ff4f86""#),
            "declared colour not lowered into --snake"
        );
        assert!(body.contains(r#"class="snake-avatar""#), "{body}");

        // Multi-colour special art keeps its fixed accents end to end
        // (DB slug -> avatar markup): the puffin's orange beak.
        assert!(
            body.contains(r#"style="fill: #e84600""#),
            "puffin beak layer missing from the leaderboard page"
        );
    }

    /// The home page's "Top of the ladder" preview shows the same avatar.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn home_ladder_preview_shows_head_and_tail(pool: PgPool) {
        let leaderboard_id = leaderboard::get_active_leaderboards(&pool)
            .await
            .unwrap()
            .first()
            .expect("migrations seed an active leaderboard")
            .leaderboard_id;

        let user = owner(&pool, "gh-home-cosmetic").await;
        entry(
            &pool,
            leaderboard_id,
            user,
            "home-cosmetic-ranked",
            MIN_GAMES_FOR_RANKING,
            ("#FF4F86", "alligator", "bolt"),
        )
        .await;

        let (status, body) = get(&pool, "/").await;
        assert_eq!(status, StatusCode::OK);
        let head_d = crate::og::board::shape(arena::design_kit::AssetKind::Head, "alligator")
            .expect("alligator in catalog")
            .d;
        assert!(body.contains(head_d), "home ladder avatar missing");
    }
}

#[cfg(test)]
mod your_snakes_rail_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::leaderboard;
    use crate::routes::test_support::signed_session_cookie;
    use crate::state::AppState;

    /// The signed-in "Your Snakes" rail links each snake with an
    /// active-season entry to that entry's page (rating trajectory).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn your_snakes_rail_links_to_entry_page(pool: PgPool) {
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username) VALUES ('rail-owner') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let battlesnake_id: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, 'Rail Snake', 'http://snake') RETURNING battlesnake_id",
        )
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let entry_id = leaderboard::get_or_create_entry(&pool, leaderboard_id, battlesnake_id)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;

        let state = AppState::test_from_pool(pool.clone());
        let session_id: Uuid =
            sqlx::query_scalar("INSERT INTO sessions (user_id) VALUES ($1) RETURNING session_id")
                .bind(user_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            signed_session_cookie(&state, session_id)
        );
        let app = crate::routes::routes(state)
            .expect("asset router")
            .into_router();
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/leaderboards/{leaderboard_id}"))
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8_lossy(&body);

        let rail = &body[body.find("Your Snakes").expect("rail rendered")..];
        let link = format!(
            r#"<a class="mname" href="/leaderboards/{leaderboard_id}/entries/{entry_id}">Rail Snake</a>"#
        );
        assert!(rail.contains(&link), "rail snake not linked to its entry");
    }
}
