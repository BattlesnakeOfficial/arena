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
        avatar::user_avatar, page::Page, page_factory::PageFactory, snake_avatar::snake_avatar,
        snake_tags::snake_tag_chips,
    },
    errors::ServerResult,
    models::{
        battlesnake::{self, Battlesnake, Visibility},
        global_ranking::{self, GlobalPlayerScore, GlobalRankingEntry},
        leaderboard, saved_game, tag,
        user::{self, PlayerDirectoryEntry, User},
    },
    routes::auth::OptionalUser,
    routes::pagination::resolve_page,
    routes::scoring_guide::SCORING_GUIDE_PATH,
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

    Ok(
        render_user_profile(&state, viewer, user, page_factory, chrono::Utc::now())
            .await?
            .into_response(),
    )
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

    Ok(
        render_user_profile(&state, viewer, user, page_factory, chrono::Utc::now())
            .await?
            .into_response(),
    )
}

/// Render the public profile of an already-resolved user. Shared by both
/// profile routes so the login and stable-ID URLs can never drift apart.
///
/// Everything here is visible to anonymous visitors, matching the public
/// profiles on play.battlesnake.com: identity fields the user chose to share,
/// their snakes, and where those snakes sit on the leaderboards. Snake
/// visibility only controls matchmaking eligibility, not who can see it, so
/// all snakes are listed (private ones badged). `now` pins the release
/// gates for every badge family, so tests never depend on the wall clock
/// relative to Season 1 dates.
async fn render_user_profile(
    state: &AppState,
    viewer: Option<User>,
    user: User,
    page_factory: PageFactory,
    now: chrono::DateTime<chrono::Utc>,
) -> ServerResult<Page, StatusCode> {
    let is_self = viewer.as_ref().is_some_and(|v| v.user_id == user.user_id);
    let global_score = global_ranking::get_global_player_score(&state.db, user.user_id)
        .await
        .wrap_err("Failed to fetch combined rating")?;
    // Read the picks before the snakes, not in parallel: a snake deleted between
    // the two reads is then missing from the second, so neither list shows it.
    let featured_ids = battlesnake::get_featured_battlesnake_ids(&state.db, user.user_id)
        .await
        .wrap_err("Failed to fetch featured battlesnakes")?;
    let owned = battlesnake::get_battlesnakes_by_user_id(&state.db, user.user_id)
        .await
        .wrap_err("Failed to fetch user's battlesnakes")?;

    // Snake counts per user are small, so per-snake entry lookups are fine.
    let mut snakes = Vec::with_capacity(owned.len());
    for snake in owned {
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
        snakes.push(ProfileSnake {
            snake,
            entries,
            tags,
        });
    }
    // Snakes competing on a ladder this viewer can see, then other active
    // snakes, then retired ones. Stable, so each group stays in name order.
    snakes.sort_by_key(|item| {
        let competing = item.entries.iter().any(|entry| entry.disabled_at.is_none());
        (item.snake.retired_at.is_some(), !competing)
    });
    let has_snakes = !snakes.is_empty();
    // Featured snakes move out of the list; `remove` keeps the rest in order.
    let mut featured = Vec::with_capacity(featured_ids.len());
    for id in featured_ids {
        if let Some(index) = snakes
            .iter()
            .position(|item| item.snake.battlesnake_id == id)
        {
            featured.push(snakes.remove(index));
        }
    }

    let saved_games = saved_game::list_saved_games_for_user(&state.db, user.user_id)
        .await
        .wrap_err("Failed to fetch saved games")?;

    let joined_at = crate::models::imported_account::profile_joined_at(&state.db, user.user_id)
        .await?
        .unwrap_or(user.created_at);

    let earned_achievements =
        crate::customizations::achievements::earned_for_profile(&state.db, user.user_id, now)
            .await
            .wrap_err("Failed to fetch profile achievements")?;
    let challenge_clears = crate::customizations::challenges::cleared_for_profile(
        &state.db,
        crate::customizations::challenges::production_registry(),
        user.user_id,
        now,
    )
    .await
    .wrap_err("Failed to fetch profile challenge clears")?;
    let moment_clears = crate::customizations::moments::cleared_for_profile(
        &state.db,
        crate::customizations::moments::production_registry(),
        user.user_id,
        now,
    )
    .await
    .wrap_err("Failed to fetch profile moment clears")?;
    let set_completions = crate::customizations::sets::completed_for_profile(
        &state.db,
        crate::customizations::sets::production_registry(),
        user.user_id,
        now,
    )
    .await
    .wrap_err("Failed to fetch profile set completions")?;

    let badges = profile_badges(
        earned_achievements,
        challenge_clears,
        moment_clears,
        set_completions,
    );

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

            @if !featured.is_empty() {
                (render_featured_snakes(&featured, now))
            } @else if is_self && has_snakes {
                (render_featured_nudge())
            }

            (render_profile_rating(global_score.as_ref()))

            (render_profile_badges(user.user_id, &badges))

            // Nothing left to list once every snake is featured.
            @if !has_snakes || !snakes.is_empty() {
                section class="section" {
                    h2 { "Battlesnakes" }
                    @if snakes.is_empty() {
                        p class="empty" { "No snakes yet." }
                    } @else {
                        div class="snakes" {
                            @for item in &snakes { (render_snake_card(item)) }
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

/// One snake as the profile shows it: its viewer-scoped ladder entries and tags.
struct ProfileSnake {
    snake: Battlesnake,
    entries: Vec<leaderboard::BattlesnakeLeaderboardSummary>,
    tags: Vec<tag::Tag>,
}

/// A snake's name, pills, tags and ladders. The featured row and the list
/// below it both use this, so they always show the same details.
fn render_snake_card(
    ProfileSnake {
        snake,
        entries,
        tags,
    }: &ProfileSnake,
) -> Markup {
    html! {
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
                                @if let Some(score) = entry.public_score {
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

/// The star that marks featured snakes: solid when featured, outlined when not.
pub(crate) fn featured_star(filled: bool) -> Markup {
    html! {
        svg class={"featured-star" @if !filled { " outline" }} viewBox="0 0 24 24"
            aria-hidden="true" focusable="false" {
            path d="M12 2l3.09 6.26L22 9.27l-5 4.87 1.18 6.88L12 17.77l-6.18 3.25L7 14.14 2 9.27l6.91-1.01z" {}
        }
    }
}

/// The owner's picks at the top of the profile, in the order they were added.
/// Art and accent wrap the shared details card. Stored art goes through the
/// release gate at `now`; an invalid color gets no accent.
fn render_featured_snakes(featured: &[ProfileSnake], now: chrono::DateTime<chrono::Utc>) -> Markup {
    html! {
        section class="section featured-snakes" {
            h2 { (featured_star(true)) "Featured" }
            div class={"featured-cards" @if featured.len() == 1 { " featured-solo" }} {
                @for item in featured {
                    @let color = crate::customizations::normalize_color(&item.snake.color);
                    @let accent = (!color.is_empty()).then(|| format!("--featured-accent: {color}"));
                    div class="featured-card" style=[accent] {
                        div class="featured-art" {
                            (snake_avatar(
                                &item.snake.head,
                                &item.snake.tail,
                                &item.snake.color,
                                crate::customizations::challenges::production_registry(),
                                now,
                            ))
                        }
                        (render_snake_card(item))
                    }
                }
            }
        }
    }
}

/// Shown only to an owner who has snakes but features none.
fn render_featured_nudge() -> Markup {
    html! {
        div class="featured-nudge" {
            (featured_star(false))
            div {
                p class="featured-nudge-title" { "Show off your favorites" }
                p {
                    "Feature up to " (battlesnake::MAX_FEATURED_BATTLESNAKES)
                    " snakes here. Only you can see this note."
                }
            }
            a class="btn" href="/battlesnakes" { "Choose snakes" }
        }
    }
}

fn render_profile_rating(score: Option<&GlobalPlayerScore>) -> Markup {
    html! {
        section class="section profile-rating" {
            h2 { "Combined rating" }
            @if let Some(score) = score {
                @let boards = score.contributing_leaderboards();
                p { strong { (score.display_total()) } " across " (boards) " " (if boards == 1 { "leaderboard" } else { "leaderboards" }) }
                (render_board_breakdown(score))
                div class="rating-note" { "The sum of this player's grades across every board they're ranked on. Each board is graded on a curve." }
            } @else {
                p { strong { "Unranked" } }
            }
            a href="/rankings" { "View global rankings" }
        }
    }
}

/// One row of the combined profile badge list (DEV-2869): everything a
/// player earned — classic achievements, cleared challenge tiers,
/// cleared moment tiers, and completed sets — in one chronological feed.
enum ProfileBadge<'a> {
    Achievement(
        crate::customizations::achievements::Achievement,
        chrono::DateTime<chrono::Utc>,
    ),
    ChallengeClear(crate::customizations::challenges::ProfileChallengeClear<'a>),
    MomentClear(crate::customizations::moments::ProfileMomentClear<'a>),
    SetCompletion(crate::customizations::sets::ProfileSetCompletion<'a>),
}

impl ProfileBadge<'_> {
    /// The row's date — the list sorts newest-first on this.
    fn earned_instant(&self) -> chrono::DateTime<chrono::Utc> {
        match self {
            ProfileBadge::Achievement(_, earned_at) => *earned_at,
            ProfileBadge::ChallengeClear(clear) => clear.cleared_at,
            ProfileBadge::MomentClear(clear) => clear.cleared_at,
            ProfileBadge::SetCompletion(completion) => completion.completed_at,
        }
    }

    /// A stable per-family key so same-instant rows (grant-dated
    /// clears can share an instant) render in a deterministic order.
    fn sort_key(&self) -> String {
        match self {
            ProfileBadge::Achievement(achievement, _) => {
                format!("achievement|{}", achievement.slug())
            }
            ProfileBadge::ChallengeClear(clear) => {
                format!("challenge|{}|{}", clear.def.slug, clear.tier.key())
            }
            ProfileBadge::MomentClear(clear) => {
                format!("moment|{}|{}", clear.def.slug, clear.tier.key())
            }
            ProfileBadge::SetCompletion(completion) => {
                format!("set|{}", completion.def.slug)
            }
        }
    }
}

/// Merge the four families into one badge list, newest first with a
/// stable tie-break.
fn profile_badges<'a>(
    earned: Vec<(
        crate::customizations::achievements::Achievement,
        chrono::DateTime<chrono::Utc>,
    )>,
    challenge_clears: Vec<crate::customizations::challenges::ProfileChallengeClear<'a>>,
    moment_clears: Vec<crate::customizations::moments::ProfileMomentClear<'a>>,
    set_completions: Vec<crate::customizations::sets::ProfileSetCompletion<'a>>,
) -> Vec<ProfileBadge<'a>> {
    let mut badges: Vec<ProfileBadge<'_>> = Vec::with_capacity(
        earned.len() + challenge_clears.len() + moment_clears.len() + set_completions.len(),
    );
    badges.extend(
        earned
            .into_iter()
            .map(|(achievement, earned_at)| ProfileBadge::Achievement(achievement, earned_at)),
    );
    badges.extend(
        challenge_clears
            .into_iter()
            .map(ProfileBadge::ChallengeClear),
    );
    badges.extend(moment_clears.into_iter().map(ProfileBadge::MomentClear));
    badges.extend(set_completions.into_iter().map(ProfileBadge::SetCompletion));
    badges.sort_by(|a, b| {
        b.earned_instant()
            .cmp(&a.earned_instant())
            .then_with(|| a.sort_key().cmp(&b.sort_key()))
    });
    badges
}

/// The player's earned badges — achievements, cleared challenge and
/// moment tiers, and completed sets — newest first, each linking to
/// its share page. Renders nothing at all for a player with no rows —
/// no heading, no empty section. The section never reads or shows game
/// context, so an earn from a private game looks the same as any other.
fn render_profile_badges(profile_user_id: Uuid, badges: &[ProfileBadge<'_>]) -> Markup {
    if badges.is_empty() {
        return html! {};
    }
    html! {
        section class="section profile-achievements" {
            h2 { "Achievements" }
            ul class="profile-achievements-list" {
                @for badge in badges {
                    li {
                        @match badge {
                            ProfileBadge::Achievement(achievement, earned_at) => {
                                @let def = achievement.def();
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
                            ProfileBadge::ChallengeClear(clear) => {
                                @let def = clear.def;
                                a class="profile-achievement"
                                   href=(crate::routes::clear_share::challenge_clear_page_path(def.slug, clear.tier.key(), profile_user_id)) {
                                    span class="profile-achievement-art" aria-hidden="true" {
                                        @if let Some(reward) = def.reward {
                                            @match clear.tier {
                                                crate::customizations::challenges::ChallengeTier::Base => {
                                                    img src=(reward.head.image_url()) alt="" width="44" height="44" loading="lazy";
                                                }
                                                crate::customizations::challenges::ChallengeTier::Hard => {
                                                    // Hard row: tail art, plus the head only
                                                    // when no base clear row exists for this
                                                    // (user, def) — the share pages' rule.
                                                    @if !clear.base_clear {
                                                        img src=(reward.head.image_url()) alt="" width="44" height="44" loading="lazy";
                                                    }
                                                    @if let Some(tail) = reward.tail {
                                                        img src=(tail.image_url()) alt="" width="44" height="44" loading="lazy";
                                                    }
                                                }
                                            }
                                        } @else {
                                            // Reward-less ladder steps: no item art, so
                                            // a neutral tile glyph keeps rows aligned.
                                            span class="profile-badge-tile" aria-hidden="true" { "✓" }
                                        }
                                    }
                                    span class="profile-achievement-copy" {
                                        span class="profile-achievement-name" { (def.name) }
                                        @if def.hard.is_some() {
                                            span class="profile-achievement-date" {
                                                "Cleared " (clear.cleared_at.format("%b %-d, %Y"))
                                                " · " (crate::routes::clear_share::challenge_tier_name(def, clear.tier))
                                            }
                                        } @else {
                                            span class="profile-achievement-date" {
                                                "Cleared " (clear.cleared_at.format("%b %-d, %Y"))
                                            }
                                        }
                                    }
                                }
                            }
                            ProfileBadge::MomentClear(clear) => {
                                @let def = clear.def;
                                a class="profile-achievement"
                                   href=(crate::routes::clear_share::moment_clear_page_path(def.slug, clear.tier.key(), profile_user_id)) {
                                    span class="profile-achievement-art" aria-hidden="true" {
                                        @if let Some(reward) = def.reward {
                                            @match clear.tier {
                                                crate::customizations::moments::MomentTier::Base => {
                                                    img src=(reward.head.image_url()) alt="" width="44" height="44" loading="lazy";
                                                }
                                                crate::customizations::moments::MomentTier::Hard => {
                                                    @if !clear.base_clear {
                                                        img src=(reward.head.image_url()) alt="" width="44" height="44" loading="lazy";
                                                    }
                                                    @if let Some(tail) = reward.tail {
                                                        img src=(tail.image_url()) alt="" width="44" height="44" loading="lazy";
                                                    }
                                                }
                                            }
                                        } @else {
                                            span class="profile-badge-tile" aria-hidden="true" { "✓" }
                                        }
                                    }
                                    span class="profile-achievement-copy" {
                                        span class="profile-achievement-name" { (def.name) }
                                        @if def.hard.is_some() {
                                            span class="profile-achievement-date" {
                                                "Cleared " (clear.cleared_at.format("%b %-d, %Y"))
                                                " · " (crate::routes::clear_share::moment_tier_name(def, clear.tier))
                                            }
                                        } @else {
                                            span class="profile-achievement-date" {
                                                "Cleared " (clear.cleared_at.format("%b %-d, %Y"))
                                            }
                                        }
                                    }
                                }
                            }
                            ProfileBadge::SetCompletion(completion) => {
                                @let def = completion.def;
                                @let season_one = def.slug == crate::customizations::sets::SEASON_ONE_SLUG;
                                a class={"profile-achievement" @if season_one { " season-complete" }}
                                   href=(crate::routes::clear_share::set_completion_page_path(def.slug, profile_user_id)) {
                                    span class="profile-achievement-art" aria-hidden="true" {
                                        img src=(def.reward.head.image_url()) alt="" width="44" height="44" loading="lazy";
                                        @if let Some(tail) = def.reward.tail {
                                            img src=(tail.image_url()) alt="" width="44" height="44" loading="lazy";
                                        }
                                    }
                                    span class="profile-achievement-copy" {
                                        span class="profile-achievement-name" { (def.name) }
                                        @if season_one {
                                            // The row already prints the set's name, so the
                                            // chip must not repeat it.
                                            span class="profile-achievement-season" { "Season complete" }
                                        }
                                        span class="profile-achievement-date" { "Completed " (completion.completed_at.format("%b %-d, %Y")) }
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

const RANKINGS_PER_PAGE: i64 = 50;

#[derive(Debug, serde::Deserialize)]
pub struct GlobalRankingParams {
    pub page: Option<i64>,
}

pub(super) fn render_board_breakdown(score: &GlobalPlayerScore) -> Markup {
    html! { div class="board-breakdown" { (score.board_labels().collect::<Vec<_>>().join(" · ")) } }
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
            div class="sub" {
                "Each board is graded on a curve: the typical snake (the median) gets 50 and the top-10% line gets 90. A player's score adds up their grades across every board they're ranked on. "
                a href=(SCORING_GUIDE_PATH) style="color:var(--pink)" { "How scoring works" }
            }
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
                                        (render_board_breakdown(&row.score))
                                    }
                                    td class="rating" {
                                        span class="total" { (row.score.display_total()) }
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
                board_names: vec!["<Board>".into(); boards],
                unranked_names: vec!["Empty".into()],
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
        assert!(html.contains(r#"<span class="total">15.0</span>"#));
        assert!(html.contains(r#"<span class="total">30.0</span>"#));
        assert!(html.contains("1<span class=\"board-suffix\"> board</span>"));
        assert!(html.contains("2<span class=\"board-suffix\"> boards</span>"));
        assert!(html.contains("&lt;Board&gt; 15.0 · Empty Unranked"));
        assert!(html.contains("Each board is graded on a curve: the typical snake (the median) gets 50 and the top-10% line gets 90. A player's score adds up their grades across every board they're ranked on."));
        assert!(!html.contains("average"));
        assert!(!html.contains("sum of their best snake score"));
        assert!(!html.contains("<details"));
        let mut sample = rows[1].clone();
        sample.score.best_scores = vec![110.87, 0.];
        sample.score.total_score = 110.87;
        let labels = render_global_rankings(&[sample], 0, 1, 1).into_string();
        assert!(labels.contains("&lt;Board&gt; 110.9 · &lt;Board&gt; 0.0 · Empty Unranked"));
        let profile = render_profile_rating(Some(&rows[0].score)).into_string();
        assert!(profile.contains("The sum of this player's grades across every board they're ranked on. Each board is graded on a curve."));
        assert!(!profile.contains("Average per leaderboard"));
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
        assert!(ranked.contains("The sum of this player's grades across every board they're ranked on. Each board is graded on a curve."));
        assert!(ranked.contains(r#"<div class="board-breakdown">&lt;Board&gt; 15.0 · &lt;Board&gt; 15.0 · Empty Unranked</div>"#));
        assert!(!ranked.contains("Average per leaderboard"));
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

    /// A raw challenge clear row (DEV-2869 profile seeding).
    /// `battlesnake_id`/`game_id` are nullable; profile rows never read
    /// them, so NULL keeps the seed minimal.
    async fn seed_challenge_clear(
        pool: &PgPool,
        user_id: Uuid,
        challenge: &str,
        tier: &str,
        earned_at: chrono::DateTime<chrono::Utc>,
    ) {
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier, earned_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(user_id)
        .bind(challenge)
        .bind(tier)
        .bind(earned_at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A raw moment clear row (DEV-2869 profile seeding).
    async fn seed_moment_clear(
        pool: &PgPool,
        user_id: Uuid,
        moment: &str,
        tier: &str,
        earned_at: chrono::DateTime<chrono::Utc>,
    ) {
        sqlx::query(
            "INSERT INTO moment_clears (user_id, moment, tier, earned_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(user_id)
        .bind(moment)
        .bind(tier)
        .bind(earned_at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A raw set completion row (DEV-2869 profile seeding).
    async fn seed_set_clear(
        pool: &PgPool,
        user_id: Uuid,
        set_slug: &str,
        completed_at: chrono::DateTime<chrono::Utc>,
    ) {
        sqlx::query(
            "INSERT INTO set_clears (user_id, set_slug, completed_at)
             VALUES ($1, $2, $3)",
        )
        .bind(user_id)
        .bind(set_slug)
        .bind(completed_at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Render the whole profile page HTML at a PINNED instant — the
    /// DEV-2869 tests must never depend on the wall clock relative to
    /// Season 1 dates.
    async fn render_profile_html(
        state: &AppState,
        user_id: Uuid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> String {
        let user = crate::models::user::get_user_by_id(&state.db, user_id)
            .await
            .unwrap()
            .expect("seeded user");
        let page_factory = crate::components::page_factory::PageFactory {
            flash: crate::components::flash::Flash {
                message: None,
                flash_type: None,
            },
            user: None,
            path: "/users".to_string(),
            base_url: "http://localhost:3000".to_string(),
            unread_count: None,
        };
        let page = render_user_profile(state, None, user, page_factory, now)
            .await
            .unwrap();
        use maud::Render as _;
        page.render().into_string()
    }

    /// 2027-03-01 — after every Season 1 release (the same pin the
    /// clear-share tests use as `ALL_LIVE_NOW`).
    const ALL_LIVE_NOW: chrono::DateTime<chrono::Utc> =
        crate::customizations::release::utc(1_803_859_200);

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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn active_snakes_list_before_retired_ones(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130403).await;
        // Name order alone would put both retired snakes first.
        let retired_a = profile_snake(&pool, owner, "a-retired").await;
        let retired_b = profile_snake(&pool, owner, "b-retired").await;
        let active_y = profile_snake(&pool, owner, "y-active").await;
        let active_z = profile_snake(&pool, owner, "z-active").await;
        sqlx::query("UPDATE battlesnakes SET retired_at = NOW() WHERE battlesnake_id = ANY($1)")
            .bind(vec![retired_a, retired_b])
            .execute(&pool)
            .await
            .unwrap();
        let cookie = profile_session_cookie(&state, &pool, owner).await;

        let profile_uri = format!("/users/profile-ach-2130403/{owner}");
        for (uri, cookie) in [
            (profile_uri.as_str(), None),
            ("/battlesnakes", Some(cookie.as_str())),
        ] {
            let (status, body) = get(&state, uri, cookie).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let positions = [active_y, active_z, retired_a, retired_b].map(|id| {
                body.find(&format!("href=\"/battlesnakes/{id}/profile\""))
                    .unwrap_or_else(|| panic!("{uri} is missing snake {id}"))
            });
            assert!(positions.is_sorted(), "{uri} order: {positions:?}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_lists_competing_snakes_first(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130404).await;
        // Name order alone would be the exact reverse of the wanted groups.
        let retired = profile_snake(&pool, owner, "a-retired").await;
        let paused = profile_snake(&pool, owner, "b-paused").await;
        let unlisted = profile_snake(&pool, owner, "c-no-ladder").await;
        let competing = profile_snake(&pool, owner, "d-competing").await;
        let ladder: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('profile-order') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        for snake in [paused, competing] {
            crate::models::leaderboard_registration::get_or_create_registration(
                &pool, ladder, snake,
            )
            .await
            .unwrap()
            .expect("live snake registers");
        }
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at = NOW() WHERE battlesnake_id = $1",
        )
        .bind(paused)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE battlesnakes SET retired_at = NOW() WHERE battlesnake_id = $1")
            .bind(retired)
            .execute(&pool)
            .await
            .unwrap();

        let uri = format!("/users/profile-ach-2130404/{owner}");
        let (status, body) = get(&state, &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        let positions = [competing, paused, unlisted, retired].map(|id| {
            body.find(&format!("href=\"/battlesnakes/{id}/profile\""))
                .unwrap_or_else(|| panic!("profile is missing snake {id}"))
        });
        assert!(positions.is_sorted(), "profile order: {positions:?}");
    }

    /// The part of the page from `start` through the end of its section.
    fn section_from<'a>(body: &'a str, start: &str) -> Option<&'a str> {
        let from = body.find(start)?;
        let len = body[from..].find("</section>").expect("section closes");
        Some(&body[from..from + len])
    }

    fn featured_section(body: &str) -> Option<&str> {
        section_from(body, "<section class=\"section featured-snakes\">")
    }

    fn lower_section(body: &str) -> Option<&str> {
        section_from(body, "<h2>Battlesnakes</h2>")
    }

    /// Every snake name linked in `html`, in order.
    fn snake_names(html: &str) -> Vec<&str> {
        html.split("/profile\">")
            .skip(1)
            .map(|rest| rest.split('<').next().unwrap())
            .collect()
    }

    /// Each whole `<div class="{class}...">` in `html`, nested divs included.
    fn divs<'a>(html: &'a str, class: &str) -> Vec<&'a str> {
        let open = format!("<div class=\"{class}\"");
        html.match_indices(&open)
            .map(|(start, _)| {
                let rest = &html[start..];
                let mut depth = 0;
                let mut at = 0;
                loop {
                    let next_open = rest[at..].find("<div").map(|i| at + i);
                    let close = at + rest[at..].find("</div>").expect("div closes");
                    if let Some(next_open) = next_open.filter(|i| *i < close) {
                        depth += 1;
                        at = next_open + "<div".len();
                    } else {
                        depth -= 1;
                        at = close + "</div>".len();
                        if depth == 0 {
                            return &rest[..at];
                        }
                    }
                }
            })
            .collect()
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

    async fn ladder(pool: &PgPool, name: &str) -> Uuid {
        sqlx::query_scalar("INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id")
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn private_ladder(pool: &PgPool, name: &str) -> Uuid {
        crate::models::private_leaderboard::create(
            pool,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: name.to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap()
    }

    /// Join a ladder with a set score and game count; returns the entry.
    async fn join(pool: &PgPool, ladder: Uuid, snake: Uuid, score: f64, games: i32) -> Uuid {
        let entry = leaderboard::get_or_create_entry(pool, ladder, snake)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query(
            "UPDATE leaderboard_entries SET public_mu = $2, public_sigma = 0, games_played = $3 WHERE leaderboard_entry_id = $1",
        )
        .bind(entry)
        .bind(score)
        .bind(games)
        .execute(pool)
        .await
        .unwrap();
        entry
    }

    async fn retire(pool: &PgPool, snake: Uuid) {
        sqlx::query("UPDATE battlesnakes SET retired_at = NOW() WHERE battlesnake_id = $1")
            .bind(snake)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn set_color(pool: &PgPool, snake: Uuid, color: &str) {
        sqlx::query("UPDATE battlesnakes SET color = $2 WHERE battlesnake_id = $1")
            .bind(snake)
            .bind(color)
            .execute(pool)
            .await
            .unwrap();
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_snakes_leave_the_ordered_lower_list(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639001).await;
        let board = ladder(&pool, "featured-order").await;
        // Name order alone would list the groups backwards, and each group is
        // inserted out of name order.
        let mut middles = Vec::new();
        for (group, names) in [
            ("competing", ["z-comp", "x-comp", "y-comp"]),
            ("other", ["o-other", "m-other", "n-other"]),
            ("retired", ["c-ret", "a-ret", "b-ret"]),
        ] {
            let mut last = Uuid::nil();
            for name in names {
                last = profile_snake(&pool, owner, name).await;
                match group {
                    "competing" => {
                        join(&pool, board, last, 10.0, 1).await;
                    }
                    "retired" => retire(&pool, last).await,
                    _ => {}
                }
            }
            middles.push(last);
        }
        let (competing, other, retired) = (middles[0], middles[1], middles[2]);
        feature(&pool, owner, &[other, competing, retired]).await;

        let uri = format!("/users/profile-ach-3639001/{owner}");
        let (status, body) = get(&state, &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            snake_names(featured_section(&body).expect("featured row")),
            ["n-other", "y-comp", "b-ret"]
        );
        assert_eq!(
            snake_names(lower_section(&body).expect("lower list")),
            ["x-comp", "z-comp", "m-other", "o-other", "a-ret", "c-ret"]
        );

        // The signed-in home page lists the same snakes in the same order.
        let cookie = profile_session_cookie(&state, &pool, owner).await;
        let (status, home) = get(&state, "/", Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK);
        let home = section_from(&home, "<h2>Your snakes</h2>").expect("home snakes");
        let names: Vec<&str> = home
            .split("<span class=\"sname\">")
            .skip(1)
            .map(|rest| rest.split('<').next().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "n-other", "y-comp", "b-ret", "x-comp", "z-comp", "m-other", "o-other", "a-ret",
                "c-ret"
            ]
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn lower_section_hides_only_when_every_snake_is_featured(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639011).await;
        let one = profile_snake(&pool, owner, "only-one").await;
        let two = profile_snake(&pool, owner, "only-two").await;
        let uri = format!("/users/profile-ach-3639011/{owner}");

        feature(&pool, owner, &[one]).await;
        let (_, body) = get(&state, &uri, None).await;
        assert_eq!(snake_names(lower_section(&body).unwrap()), ["only-two"]);
        assert!(body.contains("featured-solo"));

        feature(&pool, owner, &[two]).await;
        let (_, body) = get(&state, &uri, None).await;
        assert_eq!(
            snake_names(featured_section(&body).unwrap()),
            ["only-one", "only-two"]
        );
        assert!(!body.contains("featured-solo"));
        assert!(!body.contains("<h2>Battlesnakes</h2>"));
        assert!(!body.contains("No snakes yet."));

        let empty = profile_user(&pool, 3639012).await;
        let (_, body) = get(&state, &format!("/users/profile-ach-3639012/{empty}"), None).await;
        assert!(lower_section(&body).unwrap().contains("No snakes yet."));
        assert!(featured_section(&body).is_none());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn only_an_owner_with_snakes_and_no_pick_sees_the_nudge(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639021).await;
        let other = profile_user(&pool, 3639022).await;
        let admin = profile_user(&pool, 3639023).await;
        sqlx::query("UPDATE users SET is_admin = TRUE WHERE user_id = $1")
            .bind(admin)
            .execute(&pool)
            .await
            .unwrap();
        let snake = profile_snake(&pool, owner, "unpicked").await;
        let uri = format!("/users/profile-ach-3639021/{owner}");
        let owner_cookie = profile_session_cookie(&state, &pool, owner).await;
        let other_cookie = profile_session_cookie(&state, &pool, other).await;
        let admin_cookie = profile_session_cookie(&state, &pool, admin).await;

        for cookie in [None, Some(&other_cookie), Some(&admin_cookie)] {
            let (status, body) = get(&state, &uri, cookie.map(String::as_str)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(snake_names(lower_section(&body).unwrap()), ["unpicked"]);
            for absent in [
                "featured-snakes",
                "featured-nudge",
                "featured-star",
                "class=\"snake-avatar\"",
            ] {
                assert!(!body.contains(absent), "{absent} shown to {cookie:?}");
            }
        }
        let (_, body) = get(&state, &uri, Some(&owner_cookie)).await;
        assert!(body.contains("class=\"featured-nudge\""));
        assert!(body.contains("Feature up to 3 snakes here."));
        assert!(featured_section(&body).is_none());

        // An owner with nothing to feature isn't nudged.
        let (_, body) = get(
            &state,
            &format!("/users/profile-ach-3639022/{other}"),
            Some(&other_cookie),
        )
        .await;
        assert!(body.contains("Edit Profile"), "viewed as the owner");
        assert!(!body.contains("featured-nudge"));

        feature(&pool, owner, &[snake]).await;
        let (_, body) = get(&state, &uri, Some(&owner_cookie)).await;
        assert!(!body.contains("featured-nudge"));
        assert!(featured_section(&body).unwrap().contains("snake-avatar"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_card_keeps_every_ladder_detail(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639031).await;
        let snake = profile_snake(&pool, owner, "detailed").await;
        let scored = ladder(&pool, "detail-scored").await;
        let paused = ladder(&pool, "detail-paused").await;
        let waiting = ladder(&pool, "detail-waiting").await;
        let scored_entry = join(&pool, scored, snake, 42.5, 11).await;
        let paused_entry = join(&pool, paused, snake, 17.3, 7).await;
        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at = NOW() WHERE leaderboard_id = $1",
        )
        .bind(paused)
        .execute(&pool)
        .await
        .unwrap();
        crate::models::leaderboard_registration::get_or_create_registration(&pool, waiting, snake)
            .await
            .unwrap()
            .expect("live snake registers");

        let uri = format!("/users/profile-ach-3639031/{owner}");
        let (_, before) = get(&state, &uri, None).await;
        let listed = divs(lower_section(&before).unwrap(), "scard");
        assert_eq!(listed.len(), 1);
        for detail in [
            "42.5 · 11 games</dd>".to_string(),
            "17.3 · 7 games · paused</dd>".to_string(),
            "— · 0 games</dd>".to_string(),
            format!("href=\"/leaderboards/{scored}/entries/{scored_entry}\""),
            format!("href=\"/leaderboards/{paused}/entries/{paused_entry}\""),
            format!("href=\"/leaderboards/{waiting}\""),
        ] {
            assert!(listed[0].contains(&detail), "{detail}: {}", listed[0]);
        }

        feature(&pool, owner, &[snake]).await;
        let (_, after) = get(&state, &uri, None).await;
        let featured = divs(featured_section(&after).unwrap(), "scard");
        assert_eq!(featured, listed);
        assert!(lower_section(&after).is_none());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_retired_private_snake_keeps_both_pills(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639041).await;
        let veteran = profile_snake(&pool, owner, "veteran").await;
        let plain = profile_snake(&pool, owner, "plain").await;
        for (snake, visibility) in [(veteran, "private"), (plain, "public")] {
            sqlx::query("UPDATE battlesnakes SET visibility = $2 WHERE battlesnake_id = $1")
                .bind(snake)
                .bind(visibility)
                .execute(&pool)
                .await
                .unwrap();
        }
        retire(&pool, veteran).await;
        feature(&pool, owner, &[plain, veteran]).await;

        let (_, body) = get(&state, &format!("/users/profile-ach-3639041/{owner}"), None).await;
        let cards = divs(featured_section(&body).unwrap(), "scard");
        assert_eq!(cards.len(), 2);
        for pill in ["Retired", "Private"] {
            let pill = format!("<span class=\"live-pill quiet\">{pill}</span>");
            assert!(!cards[0].contains(&pill), "{}", cards[0]);
            assert!(cards[1].contains(&pill), "{}", cards[1]);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_card_hides_private_ladders_from_outsiders(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639051).await;
        let other = profile_user(&pool, 3639052).await;
        let snake = profile_snake(&pool, owner, "secretive").await;
        let secret = private_ladder(&pool, "Secret Featured Ladder").await;
        let open = ladder(&pool, "Open Featured Ladder").await;
        join(&pool, secret, snake, 50.0, 5).await;
        join(&pool, open, snake, 20.0, 2).await;
        feature(&pool, owner, &[snake]).await;

        let uri = format!("/users/profile-ach-3639051/{owner}");
        let owner_cookie = profile_session_cookie(&state, &pool, owner).await;
        let other_cookie = profile_session_cookie(&state, &pool, other).await;
        for (cookie, sees_secret) in [
            (None, false),
            (Some(other_cookie.as_str()), false),
            (Some(owner_cookie.as_str()), true),
        ] {
            let (_, body) = get(&state, &uri, cookie).await;
            let section = featured_section(&body).unwrap();
            assert!(section.contains("Open Featured Ladder"));
            assert_eq!(section.contains("Secret Featured Ladder"), sees_secret);
            assert_eq!(body.contains("Secret Featured Ladder"), sees_secret);
            assert_eq!(body.contains(&secret.to_string()), sees_secret);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_art_goes_through_the_release_gate(pool: PgPool) {
        use arena::design_kit::AssetKind;

        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639061).await;
        let snake = profile_snake(&pool, owner, "early-art").await;
        sqlx::query("UPDATE battlesnakes SET head = 'max-snake' WHERE battlesnake_id = $1")
            .bind(snake)
            .execute(&pool)
            .await
            .unwrap();
        feature(&pool, owner, &[snake]).await;
        let head = |slug| {
            crate::og::board::shape(AssetKind::Head, slug)
                .expect("catalog head")
                .d
        };
        assert_ne!(head("default"), head("max-snake"));

        let early = render_profile_html(&state, owner, earn_instant(2026, 12, 15, 0)).await;
        let section = featured_section(&early).unwrap();
        assert!(section.contains(head("default")));
        assert!(!early.contains(head("max-snake")));

        let released = render_profile_html(&state, owner, ALL_LIVE_NOW).await;
        let section = featured_section(&released).unwrap();
        assert!(section.contains(head("max-snake")));
        assert!(!section.contains(head("default")));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_accent_uses_only_valid_colors(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639071).await;
        let mut snakes = Vec::new();
        for (name, color) in [
            ("orange", "#FF8800"),
            ("hostile", "red;position:fixed"),
            ("colorless", ""),
        ] {
            let snake = profile_snake(&pool, owner, name).await;
            set_color(&pool, snake, color).await;
            snakes.push(snake);
        }
        feature(&pool, owner, &snakes).await;

        let body = render_profile_html(&state, owner, ALL_LIVE_NOW).await;
        let cards = divs(featured_section(&body).unwrap(), "featured-card");
        assert_eq!(cards.len(), 3);
        assert!(
            cards[0]
                .starts_with("<div class=\"featured-card\" style=\"--featured-accent: #ff8800\">"),
            "{}",
            cards[0]
        );
        assert!(cards[0].contains("--snake: #ff8800"));
        for card in &cards[1..] {
            assert!(card.contains("snake-avatar"), "{card}");
            assert!(!card.contains("--featured-accent"), "{card}");
            assert!(!card.contains("--snake:"), "{card}");
        }
        assert!(!body.contains("red;position:fixed"));

        let stars: Vec<&str> = body.split("<svg class=\"featured-star").skip(1).collect();
        assert!(!stars.is_empty());
        for star in stars {
            let tag = star.split('>').next().unwrap();
            assert!(tag.contains("aria-hidden=\"true\""), "{tag}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn private_ladder_does_not_move_a_snake_up_for_outsiders(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 3639081).await;
        let other = profile_user(&pool, 3639082).await;
        profile_snake(&pool, owner, "a-plain").await;
        let private = profile_snake(&pool, owner, "z-private").await;
        let secret = private_ladder(&pool, "Secret Order Ladder").await;
        join(&pool, secret, private, 50.0, 5).await;

        let uri = format!("/users/profile-ach-3639081/{owner}");
        let owner_cookie = profile_session_cookie(&state, &pool, owner).await;
        let other_cookie = profile_session_cookie(&state, &pool, other).await;
        for (cookie, order) in [
            (None, ["a-plain", "z-private"]),
            (Some(other_cookie.as_str()), ["a-plain", "z-private"]),
            (Some(owner_cookie.as_str()), ["z-private", "a-plain"]),
        ] {
            let (_, body) = get(&state, &uri, cookie).await;
            assert_eq!(snake_names(lower_section(&body).unwrap()), order);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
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

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_renders_clears_and_completions_with_share_links(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130501).await;
        // Seeded deliberately out of the expected display order: the
        // newest rows (set completions) are inserted FIRST.
        seed_set_clear(&pool, owner, "season_1", earn_instant(2027, 2, 6, 12)).await;
        seed_set_clear(&pool, owner, "starter_ladder", earn_instant(2027, 2, 4, 12)).await;
        seed_moment_clear(
            &pool,
            owner,
            "giant_slayer",
            "base",
            earn_instant(2027, 2, 3, 12),
        )
        .await;
        seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "hard",
            earn_instant(2027, 1, 20, 12),
        )
        .await;
        seed_challenge_clear(
            &pool,
            owner,
            "avoid_walls",
            "base",
            earn_instant(2027, 1, 12, 12),
        )
        .await;
        seed_challenge_clear(
            &pool,
            owner,
            "survive_box",
            "base",
            earn_instant(2027, 1, 10, 12),
        )
        .await;
        seed_earn(
            &pool,
            owner,
            "first_win",
            earn_instant(2027, 1, 5, 12),
            None,
            None,
            false,
        )
        .await;
        // Drift rows: an unknown slug and a tier the def doesn't define.
        seed_challenge_clear(
            &pool,
            owner,
            "mystery",
            "base",
            earn_instant(2027, 1, 8, 12),
        )
        .await;
        seed_challenge_clear(
            &pool,
            owner,
            "avoid_walls",
            "hard",
            earn_instant(2027, 1, 9, 12),
        )
        .await;

        let body = render_profile_html(&state, owner, ALL_LIVE_NOW).await;
        assert!(body.contains("<h2>Achievements</h2>"), "{body}");
        // Every family links its share page.
        for href in [
            format!("/challenges/survive_box/cleared/base/{owner}"),
            format!("/challenges/survive_box/cleared/hard/{owner}"),
            format!("/challenges/avoid_walls/cleared/base/{owner}"),
            format!("/moments/giant_slayer/cleared/base/{owner}"),
            format!("/sets/starter_ladder/completed/{owner}"),
            format!("/sets/season_1/completed/{owner}"),
            format!("/achievements/first_win/{owner}"),
        ] {
            assert!(body.contains(&format!("href=\"{href}\"")), "missing {href}");
        }
        for name in [
            "Survive the Box",
            "Avoid Walls",
            "Giant Slayer",
            "Starter Ladder",
        ] {
            assert!(body.contains(name), "missing name {name}");
        }
        // Tier labels ride the date line only for multi-tier defs.
        assert!(
            body.contains("Cleared Jan 10, 2027 · Survive 500"),
            "{body}"
        );
        assert!(
            body.contains("Cleared Jan 20, 2027 · Survive 2,000"),
            "{body}"
        );
        let avoid_row = body
            .split(&format!("/challenges/avoid_walls/cleared/base/{owner}"))
            .nth(1)
            .unwrap()
            .split("</a>")
            .next()
            .unwrap();
        assert!(
            avoid_row.contains("Cleared Jan 12, 2027"),
            "single-tier date line: {avoid_row}"
        );
        assert!(!avoid_row.contains(" · "), "no tier label: {avoid_row}");
        assert!(body.contains("Cleared Jan 10, 2027"));
        assert!(body.contains("Completed Feb 6, 2027"));
        assert!(body.contains("Completed Feb 4, 2027"));
        // The hard survive_box row renders tail art only (a base row
        // exists — the share pages' head-credit rule).
        let hard_row = body
            .split(&format!("/challenges/survive_box/cleared/hard/{owner}"))
            .nth(1)
            .unwrap()
            .split("</a>")
            .next()
            .unwrap();
        let survive_head = crate::customizations::Head::SurviveBox.image_url();
        let survive_tail = crate::customizations::Tail::SurviveBox.image_url();
        assert_eq!(hard_row.matches("<img").count(), 1, "{hard_row}");
        assert_eq!(hard_row.matches(&survive_head).count(), 0, "{hard_row}");
        assert_eq!(hard_row.matches(&survive_tail).count(), 1, "{hard_row}");
        // The base row renders head art only.
        let base_row = body
            .split(&format!("/challenges/survive_box/cleared/base/{owner}"))
            .nth(1)
            .unwrap()
            .split("</a>")
            .next()
            .unwrap();
        assert_eq!(base_row.matches("<img").count(), 1, "{base_row}");
        assert_eq!(base_row.matches(&survive_head).count(), 1, "{base_row}");
        // Reward-less ladder steps: the neutral tile, no item art.
        assert!(avoid_row.contains("profile-badge-tile"), "{avoid_row}");
        assert_eq!(avoid_row.matches("<img").count(), 0, "{avoid_row}");
        // Drift rows appear nowhere: the unknown slug, and the hard
        // tier for a def that doesn't define one.
        assert!(!body.contains("mystery"), "{body}");
        assert!(
            !body.contains(&format!("/challenges/avoid_walls/cleared/hard/{owner}")),
            "tier the def doesn't define is skipped: {body}"
        );
        // The Season One completion badge is set apart — and ONLY the
        // Season One row: the starter_ladder row is plain, and each
        // season marker appears exactly once in the body.
        assert!(
            body.contains("class=\"profile-achievement season-complete\""),
            "{body}"
        );
        let starter_row = body
            .split(&format!("/sets/starter_ladder/completed/{owner}"))
            .nth(1)
            .unwrap()
            .split("</a>")
            .next()
            .unwrap();
        assert!(!starter_row.contains("Season complete"), "{starter_row}");
        assert_eq!(
            body.matches("season-complete").count(),
            1,
            "only the Season One row carries the class: {body}"
        );
        assert_eq!(
            body.matches("Season complete").count(),
            1,
            "only the Season One row carries the chip: {body}"
        );
        // Newest first across families: the rows appear in this byte
        // order (set completion > moment clear > challenge hard >
        // achievement), proving the merged sort.
        let position = |needle: &str| body.find(needle).expect(needle);
        let season_one = position(&format!("/sets/season_1/completed/{owner}"));
        let moment = position(&format!("/moments/giant_slayer/cleared/base/{owner}"));
        let hard = position(&format!("/challenges/survive_box/cleared/hard/{owner}"));
        let achievement = position(&format!("/achievements/first_win/{owner}"));
        assert!(season_one < moment, "set completion is newest");
        assert!(moment < hard, "moment clear beats challenge hard");
        assert!(hard < achievement, "achievement is oldest");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_badges_hidden_before_release_needle_sweep(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130601).await;
        // Base+hard clears for EVERY production challenge and moment
        // def, plus both set completions, dated mid-January — plus one
        // LIVE earn as the sweep's positive control.
        for def in crate::customizations::challenges::production_registry() {
            seed_challenge_clear(
                &pool,
                owner,
                def.slug,
                "base",
                earn_instant(2027, 1, 15, 12),
            )
            .await;
            if def.hard.is_some() {
                seed_challenge_clear(
                    &pool,
                    owner,
                    def.slug,
                    "hard",
                    earn_instant(2027, 1, 16, 12),
                )
                .await;
            }
        }
        for def in crate::customizations::moments::production_registry() {
            seed_moment_clear(
                &pool,
                owner,
                def.slug,
                "base",
                earn_instant(2027, 1, 15, 12),
            )
            .await;
            if def.hard.is_some() {
                seed_moment_clear(
                    &pool,
                    owner,
                    def.slug,
                    "hard",
                    earn_instant(2027, 1, 16, 12),
                )
                .await;
            }
        }
        for def in crate::customizations::sets::production_registry() {
            seed_set_clear(&pool, owner, def.slug, earn_instant(2027, 1, 15, 12)).await;
        }
        seed_earn(
            &pool,
            owner,
            "first_win",
            earn_instant(2027, 1, 15, 12),
            None,
            None,
            false,
        )
        .await;

        let now = crate::customizations::season1::RELEASE_JAN_01 - chrono::Duration::hours(1);
        let body = render_profile_html(&state, owner, now).await;
        // Positive control: the sweep can't pass vacuously.
        assert!(body.contains(&format!("href=\"/achievements/first_win/{owner}\"")));
        for needle in crate::routes::test_support::unreleased_needles(now) {
            assert!(!body.contains(&needle), "leaked needle: {needle}");
        }
        assert!(!body.contains("/challenges/"), "{body}");
        assert!(!body.contains("/moments/"), "{body}");
        assert!(!body.contains("/sets/"), "{body}");
        assert!(!body.contains("Season complete"), "{body}");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_badges_needle_sweep_mid_season(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130701).await;
        for def in crate::customizations::challenges::production_registry() {
            seed_challenge_clear(
                &pool,
                owner,
                def.slug,
                "base",
                earn_instant(2027, 1, 15, 12),
            )
            .await;
            if def.hard.is_some() {
                seed_challenge_clear(
                    &pool,
                    owner,
                    def.slug,
                    "hard",
                    earn_instant(2027, 1, 16, 12),
                )
                .await;
            }
        }
        for def in crate::customizations::moments::production_registry() {
            seed_moment_clear(
                &pool,
                owner,
                def.slug,
                "base",
                earn_instant(2027, 1, 15, 12),
            )
            .await;
            if def.hard.is_some() {
                seed_moment_clear(
                    &pool,
                    owner,
                    def.slug,
                    "hard",
                    earn_instant(2027, 1, 16, 12),
                )
                .await;
            }
        }
        for def in crate::customizations::sets::production_registry() {
            seed_set_clear(&pool, owner, def.slug, earn_instant(2027, 1, 15, 12)).await;
        }

        // Jan 15 + 1h: survive_box/avoid_walls/starter_ladder (Jan 1),
        // giant_slayer (Jan 8) and max_snake (Jan 15 exactly) are live;
        // corners_frame (Jan 29), clean_sweep (Jan 22), double_kill and
        // season_1 (Feb 5) are not.
        let now = crate::customizations::season1::RELEASE_JAN_15 + chrono::Duration::hours(1);
        let body = render_profile_html(&state, owner, now).await;
        for href in [
            format!("/challenges/survive_box/cleared/base/{owner}"),
            format!("/challenges/avoid_walls/cleared/base/{owner}"),
            format!("/challenges/max_snake/cleared/base/{owner}"),
            format!("/moments/giant_slayer/cleared/base/{owner}"),
            format!("/sets/starter_ladder/completed/{owner}"),
        ] {
            assert!(body.contains(&format!("href=\"{href}\"")), "missing {href}");
        }
        for needle in crate::routes::test_support::unreleased_needles(now) {
            assert!(!body.contains(&needle), "leaked needle: {needle}");
        }
        // The seeded season_1 set_clears row stays hidden until the set's
        // own release (Feb 5) — no href, no chip.
        assert!(
            !body.contains(&format!("/sets/season_1/completed/{owner}")),
            "{body}"
        );
        assert!(!body.contains("Season complete"), "{body}");
        assert!(!body.contains(&format!("/challenges/corners_frame/cleared/base/{owner}")));
        assert!(!body.contains(&format!("/moments/clean_sweep/cleared/base/{owner}")));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn season_one_badge_requires_set_clear_row(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let owner = profile_user(&pool, 2130801).await;
        // All six season_1 member base clears, but NO season_1
        // set_clears row: the completion badge must not appear.
        for slug in [
            "survive_box",
            "max_snake",
            "corners_frame",
            "giant_slayer",
            "clean_sweep",
            "double_kill",
        ] {
            seed_challenge_or_moment_clear(&pool, owner, slug, earn_instant(2027, 1, 20, 12)).await;
        }
        let body = render_profile_html(&state, owner, ALL_LIVE_NOW).await;
        assert!(
            !body.contains(&format!("/sets/season_1/completed/{owner}")),
            "{body}"
        );
        assert!(!body.contains("Season complete"), "{body}");
        assert!(
            !body.contains("class=\"profile-achievement season-complete\""),
            "{body}"
        );

        // Insert the set_clears row: the badge, chip, and link appear.
        seed_set_clear(&pool, owner, "season_1", earn_instant(2027, 2, 6, 12)).await;
        let body = render_profile_html(&state, owner, ALL_LIVE_NOW).await;
        assert!(
            body.contains(&format!("/sets/season_1/completed/{owner}")),
            "{body}"
        );
        assert!(body.contains("Season complete"), "{body}");
        assert!(
            body.contains("class=\"profile-achievement season-complete\""),
            "{body}"
        );
    }

    /// Seed a season_1 member's base clear in the family the slug
    /// belongs to (three challenges, three moments).
    async fn seed_challenge_or_moment_clear(
        pool: &PgPool,
        user_id: Uuid,
        slug: &str,
        earned_at: chrono::DateTime<chrono::Utc>,
    ) {
        if crate::customizations::challenges::production_registry()
            .iter()
            .any(|def| def.slug == slug)
        {
            seed_challenge_clear(pool, user_id, slug, "base", earned_at).await;
        } else {
            seed_moment_clear(pool, user_id, slug, "base", earned_at).await;
        }
    }

    #[test]
    fn profile_achievements_render_nothing_for_no_earns() {
        assert!(
            render_profile_badges(Uuid::nil(), &[])
                .into_string()
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn profile_achievements_render_link_art_and_date() {
        let user_id = Uuid::from_u128(0x2123);
        let earned_at = earn_instant(2026, 11, 2, 12);
        let html = render_profile_badges(
            user_id,
            &[ProfileBadge::Achievement(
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
        let html = render_profile_badges(
            Uuid::nil(),
            &[ProfileBadge::Achievement(
                crate::customizations::achievements::Achievement::CrowdPleaser,
                earn_instant(2026, 10, 20, 0),
            )],
        )
        .into_string();
        assert_eq!(html.matches("<img").count(), 2, "{html}");
    }
}
