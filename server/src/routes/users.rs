use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use color_eyre::eyre::Context as _;
use maud::{Markup, html};
use uuid::Uuid;

use crate::{
    components::{
        avatar::user_avatar, page::Page, page_factory::PageFactory, snake_tags::snake_tag_chips,
    },
    errors::ServerResult,
    models::{
        battlesnake::{self, Visibility},
        global_ranking::{self, GlobalPlayerScore, GlobalRankingEntry},
        leaderboard, saved_game, tag,
        user::{self, PlayerDirectoryEntry, User},
    },
    routes::auth::OptionalUser,
    routes::pagination::resolve_page,
    state::AppState,
};

/// GET /users/{login} — public user profile, looked up by arena username.
///
/// Usernames are unique case-insensitively, so this resolves at most one
/// user. It is kept for hand-typed URLs; new links should prefer the stable
/// `/users/{login}/{user_id}` form, which stays UUID-authoritative.
pub async fn show_user_profile(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path(login): Path<String>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let Some(user) = user::get_user_by_username(&state.db, &login)
        .await
        .wrap_err("Failed to fetch user")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };

    Ok(render_user_profile(&state, viewer, user, page_factory)
        .await?
        .into_response())
}

/// GET /users/{login}/{user_id} — public user profile addressed by its stable
/// UUID.
///
/// The UUID is authoritative and stale login slugs redirect to the canonical URL.
pub async fn show_user_profile_by_id(
    State(state): State<AppState>,
    OptionalUser(viewer): OptionalUser,
    Path((login, user_id)): Path<(String, Uuid)>,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    let Some(user) = user::get_user_by_id(&state.db, user_id)
        .await
        .wrap_err("Failed to fetch user")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };

    if login != user.username {
        return Ok(
            Redirect::permanent(&format!("/users/{}/{}", user.username, user.user_id))
                .into_response(),
        );
    }

    Ok(render_user_profile(&state, viewer, user, page_factory)
        .await?
        .into_response())
}

/// Render the public profile of an already-resolved user. Shared by both
/// profile routes so the login and stable-ID URLs can never drift apart.
///
/// Everything here is visible to anonymous visitors, matching the public
/// profiles on play.battlesnake.com: identity fields the user chose to share,
/// their snakes, and where those snakes sit on the leaderboards. Snake
/// visibility only controls matchmaking eligibility, not who can see it, so
/// all snakes are listed (private ones badged).
async fn render_user_profile(
    state: &AppState,
    viewer: Option<User>,
    user: User,
    page_factory: PageFactory,
) -> ServerResult<Page, StatusCode> {
    let is_self = viewer.as_ref().is_some_and(|v| v.user_id == user.user_id);
    let global_score = global_ranking::get_global_player_score(&state.db, user.user_id)
        .await
        .wrap_err("Failed to fetch combined rating")?;
    let snakes = battlesnake::get_battlesnakes_by_user_id(&state.db, user.user_id)
        .await
        .wrap_err("Failed to fetch user's battlesnakes")?;

    // Snake counts per user are small, so per-snake entry lookups are fine.
    let mut snakes_with_entries = Vec::with_capacity(snakes.len());
    for snake in snakes {
        // Private ladders are unlisted: only their members (and admins) see them.
        let entries = leaderboard::get_entries_for_battlesnake(
            &state.db,
            snake.battlesnake_id,
            viewer.as_ref(),
        )
        .await
        .wrap_err("Failed to fetch leaderboard entries")?;
        let tags = tag::get_tags_for_battlesnake(&state.db, snake.battlesnake_id)
            .await
            .wrap_err("Failed to fetch battlesnake tags")?;
        snakes_with_entries.push((snake, entries, tags));
    }

    let saved_games = saved_game::list_saved_games_for_user(&state.db, user.user_id)
        .await
        .wrap_err("Failed to fetch saved games")?;

    let joined_at = crate::models::imported_account::profile_joined_at(&state.db, user.user_id)
        .await?
        .unwrap_or(user.created_at);

    let earned_achievements = crate::customizations::achievements::earned_for_profile(
        &state.db,
        user.user_id,
        chrono::Utc::now(),
    )
    .await
    .wrap_err("Failed to fetch profile achievements")?;

    let name = user.public_name().to_string();
    let social_image = crate::routes::og::player_card_path(user.user_id);
    let social_alt = format!("{name} on Battlesnake");

    Ok(page_factory.create_page(
        name.clone(),
        Box::new(html! {
            header class="profile-head" {
                (user_avatar(user.avatar_url.as_deref(), &name, "avatar"))
                div class="who" {
                    h1 { (name) }
                    div class="meta" {
                        "@" (user.username)
                        @if !user.pronouns.is_empty() { " · " (user.pronouns) }
                        @if !user.country.is_empty() { " · " (crate::components::flag::country_meta(&user.country)) }
                        " · joined " (joined_at.format("%b %Y"))
                    }
                    @if !user.backstory.is_empty() {
                        p class="bio" { (user.backstory) }
                    }
                }
            }

            @if is_self {
                div class="profile-actions" {
                    a href="/me" class="btn" { "Edit Profile" }
                    a href="/battlesnakes" class="btn" { "Manage Battlesnakes" }
                }
            }

            (render_profile_rating(global_score.as_ref()))

            (render_profile_achievements(user.user_id, &earned_achievements))

            section class="section" {
                h2 { "Battlesnakes" }
                @if snakes_with_entries.is_empty() {
                    p class="empty" { "No snakes yet." }
                } @else {
                    div class="snakes" {
                        @for (snake, entries, tags) in &snakes_with_entries {
                            div class="scard" {
                                div class="top" {
                                    div {
                                        div class="name" {
                                            a href={"/battlesnakes/"(snake.battlesnake_id)"/profile"} {
                                                (snake.name)
                                            }
                                            @if snake.retired_at.is_some() {
                                                " " span class="live-pill quiet" { "Retired" }
                                            }
                                            @if snake.visibility == Visibility::Private {
                                                " "
                                                span class="live-pill quiet" { "Private" }
                                            }
                                        }
                                        (snake_tag_chips(tags))
                                    }
                                }
                                @if entries.is_empty() {
                                    p class="empty" { "Not on any leaderboards." }
                                } @else {
                                    dl class="meta-list" {
                                        @for entry in entries {
                                            div {
                                                dt {
                                                    @if let Some(entry_id) = entry.leaderboard_entry_id {
                                                        a href={"/leaderboards/"(entry.leaderboard_id)"/entries/"(entry_id)} {
                                                            (entry.leaderboard_name)
                                                        }
                                                    } @else {
                                                        a href={"/leaderboards/"(entry.leaderboard_id)} {
                                                            (entry.leaderboard_name)
                                                        }
                                                    }
                                                    @if entry.leaderboard_visibility == Visibility::Private {
                                                        " "
                                                        span class="live-pill quiet" { "Private ladder" }
                                                    }
                                                }
                                                dd {
                                                    @if let Some(score) = entry.display_score {
                                                        (format!("{score:.1}"))
                                                    } @else {
                                                        "—"
                                                    }
                                                    " · " (entry.games_played.unwrap_or(0)) " games"
                                                    @if entry.disabled_at.is_some() {
                                                        " · paused"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            section class="section" {
                h2 { "Saved Games" }
                @if saved_games.is_empty() {
                    p class="empty" { "No saved games yet." }
                } @else {
                    dl class="meta-list" {
                        @for saved in &saved_games {
                            div {
                                dt {
                                    a href={"/games/"(saved.game_id)} { (saved.display_title()) }
                                }
                                dd {
                                    (saved.game_created_at.format("%b %-d, %Y"))
                                    @if is_self {
                                        " "
                                        form
                                            action={"/saved-games/"(saved.saved_game_id)"/delete"}
                                            method="post"
                                            style="display:inline" {
                                            button type="submit" class="btn" { "Remove" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }),
    )
    .with_social_image(social_image, social_alt))
}

fn render_profile_rating(score: Option<&GlobalPlayerScore>) -> Markup {
    html! {
        section class="section profile-rating" {
            h2 { "Combined rating" }
            @if let Some(score) = score {
                @let boards = score.contributing_leaderboards();
                p { strong { (score.display_total()) } " across " (boards) " " (if boards == 1 { "leaderboard" } else { "leaderboards" }) }
                div class="rating-note" {
                    "The sum of the best snake score on each leaderboard. A leaderboard without one counts as 0. "
                    "Average per leaderboard played: " (score.display_average()) "."
                }
            } @else {
                p { strong { "Unranked" } }
            }
            a href="/rankings" { "View global rankings" }
        }
    }
}

/// The player's earned achievements, newest first, each linking to its
/// share page. Renders nothing at all for a player with no earns — no
/// heading, no empty section. The section never reads or shows game
/// context, so an earn from a private game looks the same as any other.
fn render_profile_achievements(
    profile_user_id: Uuid,
    earned: &[(
        crate::customizations::achievements::Achievement,
        chrono::DateTime<chrono::Utc>,
    )],
) -> Markup {
    if earned.is_empty() {
        return html! {};
    }
    html! {
        section class="section profile-achievements" {
            h2 { "Achievements" }
            ul class="profile-achievements-list" {
                @for (achievement, earned_at) in earned {
                    @let def = achievement.def();
                    li {
                        a class="profile-achievement"
                           href={"/achievements/"(achievement.slug())"/"(profile_user_id)} {
                            span class="profile-achievement-art" aria-hidden="true" {
                                img src=(def.head.image_url()) alt="" width="44" height="44" loading="lazy";
                                @if let Some(tail) = def.tail {
                                    img src=(tail.image_url()) alt="" width="44" height="44" loading="lazy";
                                }
                            }
                            span class="profile-achievement-copy" {
                                span class="profile-achievement-name" { (def.name) }
                                span class="profile-achievement-date" { "Unlocked " (earned_at.format("%b %-d, %Y")) }
                            }
                        }
                    }
                }
            }
        }
    }
}

const RANKINGS_PER_PAGE: i64 = 50;

#[derive(Debug, serde::Deserialize)]
pub struct GlobalRankingParams {
    pub page: Option<i64>,
}

fn render_global_rankings(
    rows: &[GlobalRankingEntry],
    page: i64,
    total_pages: i64,
    total: i64,
) -> Markup {
    html! {
        div class="page-head" {
            h1 { "Global rankings" }
            div class="sub" { "Each player's rating is the sum of their best snake score on every leaderboard, so a leaderboard they're not on counts as 0. The average covers only the leaderboards they play." }
        }
        @if total == 0 {
            p class="empty" { "No players are ranked yet." }
        } @else {
            section class="section" {
                @if rows.is_empty() {
                    p class="empty" { "No players remain on this page." }
                } @else {
                    table class="data global-rankings" {
                        thead { tr {
                            th aria-label="Rank" {
                                span class="ranking-heading-full" { "Rank" }
                                span class="ranking-heading-short" { "#" }
                            }
                            th { "Player" }
                            th { "Rating" }
                            th aria-label="Contributing leaderboards" {
                                span class="ranking-heading-full" { "Leaderboards" }
                                span class="ranking-heading-short" { "Boards" }
                            }
                        } }
                        tbody {
                            @for (index, row) in rows.iter().enumerate() {
                                tr {
                                    td class="rank" { (page * RANKINGS_PER_PAGE + index as i64 + 1) }
                                    td class="player" {
                                        div class="snake-cell" {
                                            (user_avatar(row.avatar_url.as_deref(), &row.public_name, "ranking-avatar"))
                                            (crate::components::flag::country_flag(&row.country))
                                            a class="name" href={"/users/"(row.username)"/"(row.score.user_id)} { (row.public_name) }
                                        }
                                    }
                                    td class="rating" {
                                        span class="total" { (row.score.display_total()) }
                                        span class="avg" { "avg " (row.score.display_average()) }
                                    }
                                    td class="num" {
                                        (row.score.contributing_leaderboards())
                                        span class="board-suffix" { " " (if row.score.contributing_leaderboards() == 1 { "board" } else { "boards" }) }
                                    }
                                }
                            }
                        }
                    }
                }
                div class="pager" {
                    @if page > 0 { a href={"/rankings?page="(page - 1)} { "‹ Prev" } }
                    @if total_pages > 1 { span class="cur" { "Page " (page + 1) " of " (total_pages) } }
                    @if page < total_pages - 1 { a href={"/rankings?page="(page + 1)} { "Next ›" } }
                }
            }
        }
    }
}

/// GET /rankings — current, combined player ratings.
pub async fn list_global_rankings(
    State(state): State<AppState>,
    Query(params): Query<GlobalRankingParams>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let total = global_ranking::count_global_players(&state.db).await?;
    let (page, total_pages) = resolve_page(params.page, total, RANKINGS_PER_PAGE);
    let entries =
        global_ranking::get_global_players_paginated(&state.db, page, RANKINGS_PER_PAGE).await?;
    Ok(page_factory
        .create_page(
            "Global rankings".to_string(),
            Box::new(render_global_rankings(&entries, page, total_pages, total)),
        )
        .with_description("Compare combined player ratings across every Battlesnake leaderboard."))
}

/// Rows per page in the public `/players` directory.
const PLAYERS_PER_PAGE: i64 = 50;

#[derive(Debug, serde::Deserialize)]
pub struct PlayerDirectoryParams {
    #[serde(default)]
    pub page: Option<i64>,
    #[serde(default)]
    pub q: String,
    /// Restrict the listing to players with at least one active snake.
    #[serde(default, deserialize_with = "de_lenient_bool")]
    pub active: bool,
}

/// Deserialize `?active=…` leniently. This is a public, crawlable, linkable
/// page, so a hand-edited `?active=1` or a bare `?active` should show a page
/// rather than a plain-text 400. Anything unrecognised reads as "off".
fn de_lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;

    // `?active` with no `=` deserializes as an empty string, which reads the
    // same way an HTML checkbox's presence does: on.
    let raw = String::deserialize(deserializer)?;

    Ok(matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "" | "true" | "t" | "1" | "yes" | "y" | "on"
    ))
}

/// Directory links preserve search and filters; omitting the page resets it.
fn players_href(active_only: bool, search: &str, page: Option<i64>) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if active_only {
        query.append_pair("active", "true");
    }
    if let Some(page) = page {
        query.append_pair("page", &page.to_string());
    }
    if !search.is_empty() {
        query.append_pair("q", search);
    }
    let query = query.finish();
    if query.is_empty() {
        "/players".to_string()
    } else {
        format!("/players?{query}")
    }
}

fn render_player_directory(
    players: &[PlayerDirectoryEntry],
    active_only: bool,
    search: &str,
    page: i64,
    total_pages: i64,
    total: i64,
) -> Markup {
    html! {
        div class="page-head" {
            h1 { "Players" }
            div class="sub" {
                "Everyone who has joined Battlesnake. Follow a name through to see their snakes."
            }
        }

        form action="/players" method="get" role="search" class="directory-search" {
            @if active_only {
                input type="hidden" name="active" value="true";
            }
            div class="field" {
                label for="player-search" { "Search players" }
                input type="search" id="player-search" name="q" value=(search)
                    placeholder="Name or GitHub handle";
            }
            button type="submit" class="btn solid" { "Search" }
            @if !search.is_empty() {
                a class="btn" href=(players_href(active_only, "", None)) { "Clear" }
            }
        }

        nav class="modes" aria-label="Player filter" {
            @if active_only {
                a class="mode" href=(players_href(false, search, None)) { "All players" }
                span class="mode on" aria-current="page" { "With active snakes" }
            } @else {
                span class="mode on" aria-current="page" { "All players" }
                a class="mode" href=(players_href(true, search, None)) { "With active snakes" }
            }
        }

        @if total == 0 {
            @if !search.is_empty() {
                p class="empty" { "No players match your search" @if active_only { " with active snakes" } "." }
            } @else if active_only {
                p class="empty" { "No players currently have an active snake." }
            } @else {
                p class="empty" { "No players have joined yet." }
            }
        } @else {
        div class="section" {
            @if players.is_empty() {
                // The count and the page fetch are separate statements, so a
                // player can drop out of the filter between them and empty
                // this page. Keep the pager so the visitor can step back to a
                // page that still has rows.
                p class="empty" { "No players remain on this page." }
            } @else {
                table class="data" {
                    thead {
                        tr { th { "Player" } }
                    }
                    tbody {
                        @for player in players {
                            tr {
                                td {
                                    div class="snake-cell" {
                                        a class="name" href={"/users/"(player.username)"/"(player.user_id)} {
                                            (player.public_name)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            div class="pager" {
                @if page > 0 {
                    a href=(players_href(active_only, search, Some(page - 1))) { "‹ Prev" }
                }
                @if total_pages > 1 {
                    span class="cur" { "Page " (page + 1) " of " (total_pages) }
                }
                @if page < total_pages - 1 {
                    a href=(players_href(active_only, search, Some(page + 1))) { "Next ›" }
                }
                @if !players.is_empty() {
                    span class="spacer" {}
                    span {
                        "Showing " (page * PLAYERS_PER_PAGE + 1)
                        "–" (page * PLAYERS_PER_PAGE + players.len() as i64)
                        " of " (total) " players"
                    }
                }
            }
        }
        }
    }
}

/// GET /players — browsable directory of everyone in the arena.
pub async fn list_players(
    State(state): State<AppState>,
    Query(params): Query<PlayerDirectoryParams>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let active_only = params.active;
    let search = params.q.trim();

    let total = user::count_players(&state.db, active_only, search)
        .await
        .wrap_err("Failed to count players")?;
    let (page, total_pages) = resolve_page(params.page, total, PLAYERS_PER_PAGE);
    let players =
        user::get_players_paginated(&state.db, active_only, search, page, PLAYERS_PER_PAGE)
            .await
            .wrap_err("Failed to fetch players")?;

    Ok(page_factory
        .create_page(
            "Players".to_string(),
            Box::new(render_player_directory(
                &players,
                active_only,
                search,
                page,
                total_pages,
                total,
            )),
        )
        .with_description("Browse the players competing on Battlesnake."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranking_entry(user_id: Uuid, login: &str, name: &str, boards: usize) -> GlobalRankingEntry {
        ranking_entry_with_country(user_id, login, name, boards, "")
    }

    fn ranking_entry_with_country(
        user_id: Uuid,
        login: &str,
        name: &str,
        boards: usize,
        country: &str,
    ) -> GlobalRankingEntry {
        GlobalRankingEntry {
            score: GlobalPlayerScore {
                user_id,
                best_scores: vec![15.0; boards],
                total_score: 15.0 * boards as f64,
                enabled_leaderboards: 4,
            },
            username: login.to_string(),
            public_name: name.to_string(),
            avatar_url: None,
            country: country.to_string(),
        }
    }

    #[test]
    fn rankings_render_stable_links_ranks_and_pager() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let rows = vec![
            ranking_entry(first, "twin", "First", 1),
            ranking_entry(second, "TWIN", "TWIN", 2),
        ];
        let html = render_global_rankings(&rows, 1, 3, 102).into_string();
        assert!(html.contains(&format!(r#"href="/users/twin/{first}""#)));
        assert!(html.contains(&format!(r#"href="/users/TWIN/{second}""#)));
        assert!(html.contains("<td class=\"rank\">51</td>"));
        assert!(html.contains("<td class=\"rank\">52</td>"));
        assert!(
            html.contains(r#"<span class="total">15.0</span><span class="avg">avg 15.0</span>"#)
        );
        assert!(
            html.contains(r#"<span class="total">30.0</span><span class="avg">avg 15.0</span>"#)
        );
        assert!(html.contains("1<span class=\"board-suffix\"> board</span>"));
        assert!(html.contains("2<span class=\"board-suffix\"> boards</span>"));
        assert!(html.contains("/rankings?page=0"));
        assert!(html.contains("/rankings?page=2"));
    }

    #[test]
    fn rankings_render_country_flags() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let rows = vec![
            ranking_entry_with_country(first, "twin", "First", 1, "CA"),
            ranking_entry_with_country(second, "TWIN", "TWIN", 2, ""),
        ];
        let html = render_global_rankings(&rows, 1, 3, 102).into_string();
        // The CA row shows a flag badge with the country name as alt text.
        assert!(html.contains(r#"alt="Canada flag""#), "{html}");
        // Exactly one flag badge: the country-less row renders none. Its
        // name link is positively asserted so this can't pass vacuously.
        assert!(html.contains(&format!(r#"href="/users/twin/{first}""#)));
        assert!(html.contains(&format!(r#"href="/users/TWIN/{second}""#)));
        assert_eq!(html.matches(r#"class="flag""#).count(), 1, "{html}");
    }

    #[test]
    fn rankings_empty_states_and_profile_rating() {
        assert!(
            render_global_rankings(&[], 0, 1, 0)
                .into_string()
                .contains("No players are ranked yet.")
        );
        let racing = render_global_rankings(&[], 1, 3, 101).into_string();
        assert!(racing.contains("No players remain on this page."));
        assert!(racing.contains("/rankings?page=0"));
        let unranked = render_profile_rating(None).into_string();
        assert!(unranked.contains("Unranked"));
        assert!(unranked.contains("/rankings"));
        let ranked = ranking_entry(Uuid::nil(), "two", "Two", 2).score;
        let ranked = render_profile_rating(Some(&ranked)).into_string();
        assert!(ranked.contains("<strong>30.0</strong> across 2 leaderboards"));
        assert!(ranked.contains("Average per leaderboard played: 15.0."));
    }

    fn test_user(display_name: Option<&str>) -> User {
        User {
            user_id: uuid::Uuid::nil(),
            username: "coreyja".to_string(),
            avatar_url: None,
            display_name: display_name.map(str::to_string),
            pronouns: String::new(),
            country: String::new(),
            backstory: String::new(),
            is_admin: false,
            site_theme: "system".to_string(),
            theater_theme: "dark".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn public_name_prefers_display_name() {
        assert_eq!(test_user(Some("Corey")).public_name(), "Corey");
    }

    #[test]
    fn public_name_falls_back_to_login_when_unset_or_empty() {
        assert_eq!(test_user(None).public_name(), "coreyja");
        assert_eq!(test_user(Some("")).public_name(), "coreyja");
    }

    fn directory_entry(user_id: Uuid, login: &str, public_name: &str) -> PlayerDirectoryEntry {
        PlayerDirectoryEntry {
            user_id,
            username: login.to_string(),
            public_name: public_name.to_string(),
        }
    }

    /// Parse a query string through the same extractor the route uses.
    fn parse_params(query: &str) -> PlayerDirectoryParams {
        let uri: axum::http::Uri = format!("/players?{query}")
            .parse()
            .expect("test URI should parse");

        Query::<PlayerDirectoryParams>::try_from_uri(&uri)
            .expect("query should deserialize")
            .0
    }

    #[test]
    fn active_filter_accepts_the_shapes_people_actually_type() {
        assert!(!parse_params("").active);
        assert!(parse_params("active=true").active);

        // A public page shouldn't 400 on a plausible hand-edit.
        assert!(parse_params("active=1").active);
        assert!(parse_params("active=yes").active);
        assert!(parse_params("active=On").active);
        assert!(parse_params("active").active);

        // Anything else reads as "off" rather than rejecting the request.
        assert!(!parse_params("active=false").active);
        assert!(!parse_params("active=0").active);
        assert!(!parse_params("active=maybe").active);
    }

    #[test]
    fn rows_link_by_stable_uuid_even_when_logins_collide() {
        // Two distinct accounts whose logins differ only by case: the login
        // alone can't tell them apart, so the UUID has to.
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let players = vec![
            directory_entry(first, "twin", "First Twin"),
            directory_entry(second, "TWIN", "Second Twin"),
        ];

        let html = render_player_directory(&players, false, "", 0, 1, 2).into_string();

        assert!(html.contains(&format!(r#"href="/users/twin/{first}""#)));
        assert!(html.contains(&format!(r#"href="/users/TWIN/{second}""#)));
        assert!(html.contains("First Twin"));
        assert!(html.contains("Second Twin"));
    }

    #[test]
    fn rows_label_with_the_public_name_fallback() {
        // The model already collapses NULL/empty display names to the login;
        // the row just renders whatever it was handed.
        let players = vec![directory_entry(Uuid::from_u128(3), "nameless", "nameless")];

        let html = render_player_directory(&players, false, "", 0, 1, 1).into_string();

        assert!(html.contains(r#"class="name""#));
        assert!(html.contains(">nameless</a>"));
    }

    #[test]
    fn empty_states_are_mode_specific_and_omit_a_row_range() {
        let all = render_player_directory(&[], false, "", 0, 1, 0).into_string();
        assert!(all.contains("No players have joined yet."));
        assert!(!all.contains("Showing"));
        assert!(!all.contains("<table"));
        assert!(!all.contains(r#"class="pager""#));

        let active = render_player_directory(&[], true, "", 0, 1, 0).into_string();
        assert!(active.contains("No players currently have an active snake."));
        assert!(!active.contains("Showing"));

        // Both modes still offer the toggle, so a visitor who filtered
        // themselves into an empty listing can get back out.
        assert!(active.contains(r#"href="/players">All players</a>"#));
    }

    #[test]
    fn a_page_emptied_by_a_racing_count_keeps_its_pager() {
        // The count said 101 players, but by the time the page was fetched
        // they'd dropped out of the filter. That is not "nobody has joined".
        let html = render_player_directory(&[], true, "", 1, 3, 101).into_string();

        assert!(html.contains("No players remain on this page."));
        assert!(!html.contains("No players currently have an active snake."));
        assert!(html.contains(r#"href="/players?active=true&amp;page=0""#));
        assert!(!html.contains("Showing"));
    }

    #[test]
    fn filter_toggle_switches_modes_and_drops_the_page() {
        let all = render_player_directory(&[], false, "", 0, 1, 0).into_string();
        assert!(all.contains(r#"<span class="mode on" aria-current="page">All players</span>"#));
        assert!(all.contains(r#"href="/players?active=true"#));
        assert!(!all.contains("active=true&amp;page="));

        let active = render_player_directory(&[], true, "", 0, 1, 0).into_string();
        assert!(
            active
                .contains(r#"<span class="mode on" aria-current="page">With active snakes</span>"#)
        );
        assert!(active.contains(r#"href="/players">All players</a>"#));
    }

    #[test]
    fn pager_links_preserve_the_active_filter() {
        let players = vec![directory_entry(Uuid::from_u128(4), "middle", "Middle")];

        // Page 1 of 3, active mode: both Prev and Next carry `active=true`.
        // Maud escapes the query separator, so expect `&amp;`.
        let html = render_player_directory(&players, true, "", 1, 3, 101).into_string();
        assert!(html.contains(r#"href="/players?active=true&amp;page=0""#));
        assert!(html.contains(r#"href="/players?active=true&amp;page=2""#));
        assert!(html.contains("Page 2 of 3"));
        assert!(html.contains("Showing 51–51 of 101 players"));

        // The same page in "all" mode has no filter to carry.
        let html = render_player_directory(&players, false, "", 1, 3, 101).into_string();
        assert!(html.contains(r#"href="/players?page=0""#));
        assert!(html.contains(r#"href="/players?page=2""#));
    }

    use axum::body::Body;
    use axum::http::Request;
    use sqlx::PgPool;
    use tower::ServiceExt as _;

    use crate::routes::test_support::signed_session_cookie;

    async fn profile_user(pool: &PgPool, github_id: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("profile-ach-{github_id}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn profile_snake(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn profile_game(pool: &PgPool, status: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', $1, CASE WHEN $1 = 'finished' THEN NOW() ELSE NULL END) RETURNING game_id",
        )
        .bind(status)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn profile_participant(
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

    /// A raw earn row. `live = false` rows must pass `None` for snake and
    /// game (the table CHECK rejects otherwise); live rows may carry them.
    async fn seed_earn(
        pool: &PgPool,
        user_id: Uuid,
        slug: &str,
        earned_at: chrono::DateTime<chrono::Utc>,
        snake: Option<Uuid>,
        game: Option<Uuid>,
        live: bool,
    ) {
        sqlx::query(
            "INSERT INTO achievement_earns (user_id, achievement, battlesnake_id, game_id, live, earned_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(user_id)
        .bind(slug)
        .bind(snake)
        .bind(game)
        .bind(live)
        .bind(earned_at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn get(state: &AppState, uri: &str, cookie: Option<&str>) -> (StatusCode, String) {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header(axum::http::header::COOKIE, cookie);
        }
        let response = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// A signed session cookie for an existing user, minted with the same
    /// state the requests will hit.
    async fn profile_session_cookie(
        state: &AppState,
        pool: &sqlx::PgPool,
        user_id: Uuid,
    ) -> String {
        let session_id: Uuid =
            sqlx::query_scalar("INSERT INTO sessions (user_id) VALUES ($1) RETURNING session_id")
                .bind(user_id)
                .fetch_one(pool)
                .await
                .unwrap();
        format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            signed_session_cookie(state, session_id)
        )
    }

    /// Just the achievements section of a rendered profile, so viewers can
    /// be compared byte for byte.
    fn section_html(body: &str) -> &str {
        let start = body
            .find("<section class=\"section profile-achievements\">")
            .expect("achievements section missing");
        let end = start
            + body[start..]
                .find("</section>")
                .expect("achievements section unterminated")
            + "</section>".len();
        &body[start..end]
    }

    fn earn_instant(y: i32, m: u32, d: u32, h: u32) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone as _;
        chrono::Utc
            .with_ymd_and_hms(y, m, d, h, 0, 0)
            .single()
            .expect("valid earn instant")
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn joined_date_prefers_claimed_play_account_creation(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let claimer = profile_user(&pool, 2130901).await;
        let fresh = profile_user(&pool, 2130902).await;
        sqlx::query(
            "INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, claimed_by_user_id, play_created_at)
             VALUES ('joined-play', 'joined-account', 'joined@example.com', 'joinedplayer', $1, '2021-03-15T12:00:00Z')",
        )
        .bind(claimer)
        .execute(&pool)
        .await
        .unwrap();
        let arena_joined = chrono::Utc::now().format("%b %Y").to_string();

        let (status, body) = get(
            &state,
            &format!("/users/profile-ach-2130901/{claimer}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("joined Mar 2021"),
            "claimed account should show its Play join date: {body}"
        );
        assert!(!body.contains(&format!("joined {arena_joined}")));

        let (status, body) =
            get(&state, &format!("/users/profile-ach-2130902/{fresh}"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(&format!("joined {arena_joined}")),
            "unclaimed account keeps its Arena signup date"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn earned_achievements_render_newest_first_on_both_profile_routes(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130001).await;
        // Seeded deliberately out of the expected order, with the
        // same-instant pair inserted opposite to the slug tie-break.
        seed_earn(
            &pool,
            owner,
            "crowd_pleaser",
            earn_instant(2026, 10, 20, 0),
            None,
            None,
            false,
        )
        .await;
        seed_earn(
            &pool,
            owner,
            "slow_and_steady",
            earn_instant(2026, 10, 31, 12),
            None,
            None,
            false,
        )
        .await;
        seed_earn(
            &pool,
            owner,
            "constrictor_champ",
            earn_instant(2026, 10, 31, 12),
            None,
            None,
            false,
        )
        .await;
        seed_earn(
            &pool,
            owner,
            "first_win",
            earn_instant(2026, 11, 2, 12),
            None,
            None,
            false,
        )
        .await;

        let login = format!("profile-ach-{}", 2130001);
        for uri in [format!("/users/{login}"), format!("/users/{login}/{owner}")] {
            let (status, body) = get(&state, &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{}", body);
            assert!(body.contains("<h2>Achievements</h2>"));
            for slug in [
                "first_win",
                "constrictor_champ",
                "slow_and_steady",
                "crowd_pleaser",
            ] {
                assert!(
                    body.contains(&format!("href=\"/achievements/{slug}/{owner}\"")),
                    "missing {slug} link"
                );
            }
            // Newest first: share links appear in this byte order.
            let position = |slug: &str| {
                body.find(&format!("/achievements/{slug}/{owner}"))
                    .expect("share link present")
            };
            let first = position("first_win");
            let constrictor = position("constrictor_champ");
            let slow = position("slow_and_steady");
            let crowd = position("crowd_pleaser");
            assert!(first < constrictor, "first_win must be first");
            assert!(
                constrictor < slow,
                "same-instant pair breaks by slug: constrictor_champ before slow_and_steady"
            );
            assert!(slow < crowd, "crowd_pleaser is oldest");
            assert!(body.contains("Unlocked Nov 2, 2026"));
            assert!(body.contains("Unlocked Oct 31, 2026"));
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn token_holder_without_earn_rows_gets_no_section(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let holder = profile_user(&pool, 2130101).await;
        // Holds every achievement's reward items through token grants,
        // without a single earn row.
        for achievement in crate::customizations::achievements::Achievement::ALL {
            let def = achievement.def();
            sqlx::query(
                "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'token')",
            )
            .bind(holder)
            .bind("head")
            .bind(def.head.slug())
            .execute(&pool)
            .await
            .unwrap();
            if let Some(tail) = def.tail {
                sqlx::query(
                    "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'token')",
                )
                .bind(holder)
                .bind("tail")
                .bind(tail.slug())
                .execute(&pool)
                .await
                .unwrap();
            }
        }

        let uri = format!("/users/profile-ach-{}", 2130101);
        let (status, body) = get(&state, &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("<h2>Achievements</h2>"));
        assert!(!body.contains("profile-achievement"));

        // Positive control: one real earn row makes the section appear,
        // proving the assertions above can fail.
        seed_earn(
            &pool,
            holder,
            "first_win",
            earn_instant(2026, 11, 1, 0),
            None,
            None,
            false,
        )
        .await;
        let (status, body) = get(&state, &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>Achievements</h2>"));
        assert!(body.contains(&format!("href=\"/achievements/first_win/{holder}\"")));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn unknown_slug_rows_are_skipped_without_error(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130201).await;
        seed_earn(
            &pool,
            owner,
            "mystery_badge",
            earn_instant(2026, 9, 1, 0),
            None,
            None,
            false,
        )
        .await;
        seed_earn(
            &pool,
            owner,
            "first_win",
            earn_instant(2026, 11, 1, 0),
            None,
            None,
            false,
        )
        .await;

        let (status, body) = get(&state, &format!("/users/profile-ach-{}", 2130201), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>Achievements</h2>"));
        assert!(body.contains(&format!("href=\"/achievements/first_win/{owner}\"")));
        assert!(!body.contains("mystery_badge"));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn earn_from_private_game_shows_no_game_context(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130301).await;
        let rival = profile_user(&pool, 2130302).await;
        let owner_snake = profile_snake(&pool, owner, "profile earn owner snake").await;
        let rival_snake = profile_snake(&pool, rival, "Profile Hidden Rival").await;
        let game_id = profile_game(&pool, "finished").await;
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
        let entry = crate::models::leaderboard::get_or_create_entry(&pool, private_lb, rival_snake)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        profile_participant(&pool, game_id, owner_snake, 1, None).await;
        profile_participant(&pool, game_id, rival_snake, 2, Some(entry)).await;
        crate::models::leaderboard::create_leaderboard_game(&pool, private_lb, game_id)
            .await
            .unwrap();
        seed_earn(
            &pool,
            owner,
            "first_win",
            earn_instant(2026, 11, 1, 0),
            Some(owner_snake),
            Some(game_id),
            true,
        )
        .await;

        let (status, body) = get(&state, &format!("/users/profile-ach-{}", 2130301), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>Achievements</h2>"));
        assert!(body.contains(&format!("href=\"/achievements/first_win/{owner}\"")));
        assert!(body.contains("First Win"));
        // Game UUIDs are capabilities: no link, no id, no opponent name.
        assert!(!body.contains(&game_id.to_string()), "game id leaked");
        assert!(!body.contains("/games/"), "game link leaked");
        assert!(
            !body.contains("Profile Hidden Rival"),
            "opponent name leaked"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn anonymous_other_and_owner_see_the_same_section(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130401).await;
        let other = profile_user(&pool, 2130402).await;
        seed_earn(
            &pool,
            owner,
            "first_win",
            earn_instant(2026, 11, 1, 0),
            None,
            None,
            false,
        )
        .await;
        let uri = format!("/users/profile-ach-{}/{}", 2130401, owner);

        let anonymous = get(&state, &uri, None).await;
        let signed_other = get(
            &state,
            &uri,
            Some(&profile_session_cookie(&state, &pool, other).await),
        )
        .await;
        let signed_owner = get(
            &state,
            &uri,
            Some(&profile_session_cookie(&state, &pool, owner).await),
        )
        .await;

        for (name, reply) in [
            ("anonymous", &anonymous),
            ("other", &signed_other),
            ("owner", &signed_owner),
        ] {
            assert_eq!(reply.0, StatusCode::OK, "{} viewer", name);
            assert!(reply.1.contains("<h2>Achievements</h2>"), "{} viewer", name);
        }
        assert_eq!(section_html(&anonymous.1), section_html(&signed_other.1));
        assert_eq!(section_html(&anonymous.1), section_html(&signed_owner.1));
        // Only the owner gets profile controls.
        assert!(!anonymous.1.contains("Edit Profile"));
        assert!(!signed_other.1.contains("Edit Profile"));
        assert!(signed_owner.1.contains("Edit Profile"));
    }

    #[test]
    fn profile_achievements_render_nothing_for_no_earns() {
        assert!(
            render_profile_achievements(Uuid::nil(), &[])
                .into_string()
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn profile_achievements_render_link_art_and_date() {
        let user_id = Uuid::from_u128(0x2123);
        let earned_at = earn_instant(2026, 11, 2, 12);
        let html = render_profile_achievements(
            user_id,
            &[(
                crate::customizations::achievements::Achievement::FirstWin,
                earned_at,
            )],
        )
        .into_string();
        assert!(html.contains("<h2>Achievements</h2>"));
        assert!(html.contains(&format!("href=\"/achievements/first_win/{user_id}\"")));
        assert!(html.contains("Unlocked Nov 2, 2026"));
        // First Win has a head but no tail: exactly one image.
        assert_eq!(html.matches("<img").count(), 1, "{html}");
    }

    #[test]
    fn profile_achievements_render_tail_art_when_defined() {
        let html = render_profile_achievements(
            Uuid::nil(),
            &[(
                crate::customizations::achievements::Achievement::CrowdPleaser,
                earn_instant(2026, 10, 20, 0),
            )],
        )
        .into_string();
        assert_eq!(html.matches("<img").count(), 2, "{html}");
    }
}
