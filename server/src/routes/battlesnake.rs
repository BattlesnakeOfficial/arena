use axum::{
    extract::{Path, Query, RawForm, State},
    http::StatusCode,
    response::{IntoResponse, Redirect},
};
use color_eyre::eyre::{Context as _, eyre};
use maud::{Markup, html};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    components::{
        avatar::user_avatar,
        aws_move_banner,
        latency_chart::latency_chart,
        live_refresh::{LiveRefreshConfig, live_page_refresh},
        page_factory::PageFactory,
        snake_tags::snake_tag_chips,
    },
    customizations::chip_color,
    errors::{ServerResult, WithStatus},
    models::battlesnake::{self, CreateBattlesnake, EngineRegion, UpdateBattlesnake, Visibility},
    models::game_battlesnake,
    models::leaderboard,
    models::leaderboard_registration,
    models::oauth,
    models::session,
    models::snake_latency,
    models::tag,
    models::user::get_user_by_id,
    proxy_backend::{MovingSnake, SwitchOutcome, moving_snakes, switch_snake},
    routes::auth::{CurrentUser, CurrentUserWithSession, OptionalUser},
    routes::pagination::resolve_page,
    routes::users::featured_star,
    routes::{UuidPath, UuidPath2},
    snake_health,
    snake_region_run::{self, RegionOutcome, RegionRunView, RegionSwitch, Verdict},
    snake_test_run::{self, StartOutcome, TestRunStatus},
    state::AppState,
};

// Parsed new/edit battlesnake form. Parsed by hand from the urlencoded body
// because the tag checkboxes submit a repeated `tags` key, which
// `axum::Form` (serde_urlencoded) can't deserialize into a Vec.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct BattlesnakeFormData {
    name: String,
    url: String,
    visibility: Visibility,
    #[serde(default)]
    engine_region: EngineRegion,
    tag_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PendingBattlesnakeForm {
    target: BattlesnakeFormTarget,
    form: BattlesnakeFormData,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum BattlesnakeFormTarget {
    New,
    Edit(Uuid),
}

const MAX_DRAFT_URL_CHARS: usize = 2_048;

fn bounded_form_copy(form: &BattlesnakeFormData) -> BattlesnakeFormData {
    BattlesnakeFormData {
        name: form.name.chars().take(battlesnake::MAX_NAME_LEN).collect(),
        url: form.url.chars().take(MAX_DRAFT_URL_CHARS).collect(),
        visibility: form.visibility,
        engine_region: form.engine_region,
        tag_ids: form
            .tag_ids
            .iter()
            .take(tag::MAX_TAGS_PER_SNAKE * 4)
            .copied()
            .collect(),
    }
}

fn parse_battlesnake_form(bytes: &[u8]) -> Result<BattlesnakeFormData, String> {
    let mut name = None;
    let mut url = None;
    let mut visibility = None;
    let mut engine_region = None;
    let mut tag_ids = Vec::new();

    for (key, value) in url::form_urlencoded::parse(bytes) {
        match key.as_ref() {
            "name" => name = Some(value.into_owned()),
            "url" => url = Some(value.into_owned()),
            "visibility" => {
                visibility = Some(
                    value
                        .parse::<Visibility>()
                        .map_err(|_| format!("Invalid visibility: {value}"))?,
                );
            }
            "engine_region" => {
                engine_region = Some(
                    value
                        .parse::<EngineRegion>()
                        .map_err(|_| format!("Invalid engine region: {value}"))?,
                );
            }
            "tags" => tag_ids
                .push(Uuid::parse_str(&value).map_err(|_| "Invalid tag selection".to_string())?),
            _ => {}
        }
    }

    Ok(BattlesnakeFormData {
        name: name.ok_or_else(|| "Name is required".to_string())?,
        url: url
            .filter(|u| !u.is_empty())
            .ok_or_else(|| "URL is required".to_string())?,
        visibility: visibility.ok_or_else(|| "Visibility is required".to_string())?,
        engine_region: engine_region.ok_or_else(|| "Engine region is required".to_string())?,
        tag_ids,
    })
}

// One category's worth of tag checkboxes for the new/edit forms
fn tag_checkbox_group(title: &str, tags: &[tag::Tag], selected: &[Uuid]) -> Markup {
    html! {
        div {
            strong { (title) }
            div style="display:flex; flex-wrap:wrap; gap:6px 16px; margin:6px 0 12px;" {
                @for t in tags {
                    label style="display:inline-flex; align-items:center; gap:6px; font-weight:normal; margin:0;" {
                        input type="checkbox" name="tags" value=(t.tag_id)
                            checked[selected.contains(&t.tag_id)];
                        (t.name)
                    }
                }
            }
        }
    }
}

// Shared tag picker for the new + edit battlesnake forms: checkbox chips
// from the curated tag catalog, grouped by category. Multiple selections in
// the same category are fine (e.g. a snake written in two languages).
fn tag_form_fields(catalog: &tag::TagCatalog, selected: &[Uuid]) -> Markup {
    html! {
        div class="field" {
            label { "Tags" }
            (tag_checkbox_group("Language", &catalog.languages, selected))
            (tag_checkbox_group("Platform", &catalog.platforms, selected))
            p class="help" {
                "Pick up to " (tag::MAX_TAGS_PER_SNAKE)
                " tags — choosing several from one category is fine if your snake uses more than one. "
                "Missing a tag? "
                a href="/discord" { "Request it on Discord" }
                "."
            }
        }
    }
}

/// `snake_id` is `None` on the form for a new snake.
fn battlesnake_form(
    snake_id: Option<Uuid>,
    action: &str,
    submit_label: &str,
    form: &BattlesnakeFormData,
    catalog: &tag::TagCatalog,
) -> Markup {
    html! {
        form class="form-stack" action=(action) method="post" {
            div class="field" {
                label for="name" { "Name" }
                input type="text" id="name" name="name" required maxlength=(battlesnake::MAX_NAME_LEN) value=(form.name);
            }
            div class="field" {
                label for="url" { "URL" }
                input type="url" id="url" name="url" required
                    placeholder="https://your-battlesnake-server.com" value=(form.url);
                p class="help" { "The URL of your Battlesnake server" }
            }
            div class="field" {
                label for="visibility" { "Visibility" }
                select id="visibility" name="visibility" required {
                    option value="public" selected[form.visibility == Visibility::Public] { "Public — anyone can add it to their games" }
                    option value="private" selected[form.visibility == Visibility::Private] { "Private — only you can add it to games" }
                }
                p class="help" { "Only controls who can pick this snake in Create Game. It always shows on your profile and in the games it plays, and you can still enter it in leaderboards and tournaments." }
            }
            div class="field" {
                label for="engine_region" { "Engine region" }
                select id="engine_region" name="engine_region" required style="min-height:44px;font-size:16px;" {
                    @for region in EngineRegion::ALL {
                        option value=(region.as_str()) selected[form.engine_region == region] { (region.label()) }
                    }
                }
                p class="help" {
                    "Pick the region closest to where your snake is hosted. Not sure? "
                    @if let Some(snake_id) = snake_id {
                        a href={"/battlesnakes/"(snake_id)"/regions"} { "Compare regions" }
                    } @else {
                        "Create your snake, then use Compare regions on its page."
                    }
                }
            }
            (tag_form_fields(catalog, &form.tag_ids))
            script src=(crate::arena_assets::asset_url("url-normalization.js")) {}
            div class="form-cta" {
                button type="submit" class="btn solid" { (submit_label) }
                a href="/battlesnakes" class="btn" { "Cancel" }
            }
        }
    }
}

/// Rows per page in the public `/snakes` directory.
const PUBLIC_SNAKES_PER_PAGE: i64 = 50;

#[derive(Debug, serde::Deserialize)]
pub struct PublicBattlesnakePagination {
    #[serde(default)]
    pub page: Option<i64>,
    #[serde(default)]
    pub q: String,
}

struct PublicBattlesnakePage {
    snakes: Vec<battlesnake::PublicBattlesnakeListItem>,
    page: i64,
    total_pages: i64,
    total: i64,
}

/// Count public snakes, resolve the requested page against that count, and
/// fetch the matching batch.
async fn load_public_battlesnake_page(
    pool: &PgPool,
    requested: Option<i64>,
    search: &str,
) -> cja::Result<PublicBattlesnakePage> {
    let mut query = battlesnake::PublicBattlesnakeQuery {
        selectable_only: false,
        search,
        excluded_owner_id: None,
        page: 0,
        per_page: PUBLIC_SNAKES_PER_PAGE,
    };
    let total = battlesnake::count_public_battlesnakes(pool, &query).await?;
    let (page, total_pages) = resolve_page(requested, total, PUBLIC_SNAKES_PER_PAGE);
    query.page = page;
    let snakes = battlesnake::get_public_battlesnakes_paginated(pool, &query).await?;

    Ok(PublicBattlesnakePage {
        snakes,
        page,
        total_pages,
        total,
    })
}

fn public_snakes_href(search: &str, page: i64) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("page", &page.to_string());
    if !search.is_empty() {
        query.append_pair("q", search);
    }
    format!("/snakes?{}", query.finish())
}

fn profile_history_href(battlesnake_id: Uuid, page: i64, filter: HistoryFilter) -> String {
    // `Invalid` never renders a pager, so its arm is unreachable; keep the
    // match total with the unfiltered shape.
    let suffix = match filter {
        HistoryFilter::All | HistoryFilter::Invalid => String::new(),
        HistoryFilter::NonLadder => "&leaderboard=none".to_string(),
        HistoryFilter::Leaderboard(leaderboard_id) => {
            format!("&leaderboard={leaderboard_id}")
        }
    };
    format!("/battlesnakes/{battlesnake_id}/profile?page={page}{suffix}")
}

fn render_public_battlesnake_list(
    snakes: &[battlesnake::PublicBattlesnakeListItem],
    is_authenticated: bool,
    search: &str,
    page: i64,
    total_pages: i64,
    total: i64,
) -> Markup {
    let now = chrono::Utc::now();
    let registry = crate::customizations::challenges::production_registry();
    html! {
        div class="page-head" {
            h1 { "Public Battlesnakes" }
            div class="sub" {
                "Every snake its owner has made public. Pick one and challenge it to a match."
            }
        }

        form action="/snakes" method="get" role="search" class="directory-search" {
            div class="field" {
                label for="snake-search" { "Search public battlesnakes" }
                input type="search" id="snake-search" name="q" value=(search)
                    placeholder="Snake name or owner handle";
            }
            button type="submit" class="btn solid" { "Search" }
            @if !search.is_empty() {
                a class="btn" href="/snakes" { "Clear" }
            }
        }

        @if total == 0 {
            p class="empty" {
                @if search.is_empty() {
                    "No public battlesnakes are available yet."
                } @else {
                    "No public battlesnakes match your search."
                }
            }
        } @else {
            div class="section" {
                @if snakes.is_empty() {
                    // The count and the page fetch can race (a snake going
                    // private between them). Keep the pager so the visitor
                    // can step back to a page that still has rows.
                    p class="empty" { "No public battlesnakes remain on this page." }
                } @else {
                    table class="data" {
                        thead {
                            tr {
                                th { "Battlesnake" }
                                th class="r" { "Actions" }
                            }
                        }
                        tbody {
                            @for snake in snakes {
                                tr {
                                    td {
                                        div class="snake-cell" {
                                            (crate::components::snake_avatar::snake_avatar(
                                                &snake.head, &snake.tail, &snake.color, registry, now,
                                            ))
                                            span {
                                                a class="name" href={"/battlesnakes/"(snake.battlesnake_id)"/profile"} {
                                                    (snake.name)
                                                }
                                                span class="owner" {
                                                    "by "
                                                    a href={"/users/"(snake.owner_login)} { (snake.owner_name) }
                                                }
                                            }
                                        }
                                    }
                                    td class="r" {
                                        div class="row-actions" {
                                            @if snake.retired_at.is_some() {
                                                span class="badge" { "Retired" }
                                            } @else if is_authenticated {
                                                form action={"/battlesnakes/"(snake.battlesnake_id)"/challenge"} method="post" {
                                                    button type="submit" class="btn sm solid" { "Challenge" }
                                                }
                                            } @else {
                                                a href="/login" class="btn sm" { "Sign in to challenge" }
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
                        a href=(public_snakes_href(search, page - 1)) { "‹ Prev" }
                    }
                    @if total_pages > 1 {
                        span class="cur" { "Page " (page + 1) " of " (total_pages) }
                    }
                    @if page < total_pages - 1 {
                        a href=(public_snakes_href(search, page + 1)) { "Next ›" }
                    }
                    @if !snakes.is_empty() {
                        span class="spacer" {}
                        span {
                            "Showing " (page * PUBLIC_SNAKES_PER_PAGE + 1)
                            "–" (page * PUBLIC_SNAKES_PER_PAGE + snakes.len() as i64)
                            " of " (total) " public snakes"
                        }
                    }
                }
            }
        }
    }
}

/// GET /snakes — browse public battlesnakes.
pub async fn list_public_battlesnakes(
    State(state): State<AppState>,
    Query(pagination): Query<PublicBattlesnakePagination>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let search = pagination.q.trim();
    let PublicBattlesnakePage {
        snakes,
        page,
        total_pages,
        total,
    } = load_public_battlesnake_page(&state.db, pagination.page, search)
        .await
        .wrap_err("Failed to load public battlesnakes page")?;

    // Captured before `page_factory` is consumed by `create_page`.
    let is_authenticated = page_factory.user.is_some();

    Ok(page_factory
        .create_page(
            "Public Battlesnakes".to_string(),
            Box::new(render_public_battlesnake_list(
                &snakes,
                is_authenticated,
                search,
                page,
                total_pages,
                total,
            )),
        )
        .with_description("Browse public Battlesnakes and challenge an opponent to a match."))
}

// List all battlesnakes for the current user
pub async fn list_battlesnakes(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    // Get all battlesnakes for the current user
    let (mut battlesnakes, moving) = tokio::try_join!(
        async {
            battlesnake::get_battlesnakes_by_user_id(&state.db, user.user_id)
                .await
                .wrap_err("Failed to get battlesnakes")
        },
        async {
            moving_snakes(&state.db, &state.config.engine_proxy, user.user_id)
                .await
                .wrap_err("Failed to get moving battlesnakes")
        },
    )?;
    // Stable sort: active snakes first, each group still in name order.
    battlesnakes.sort_by_key(|snake| snake.retired_at.is_some());
    let featured = battlesnake::get_featured_battlesnake_ids(&state.db, user.user_id)
        .await
        .wrap_err("Failed to get featured battlesnakes")?;

    // Hosting badges for the whole list in one round trip.
    let hosting = oauth::hosting_clients_for_snakes(
        &state.db,
        &battlesnakes
            .iter()
            .map(|snake| snake.battlesnake_id)
            .collect::<Vec<_>>(),
    )
    .await
    .wrap_err("Failed to get hosting clients for snakes")?;

    let now = chrono::Utc::now();
    let registry = crate::customizations::challenges::production_registry();
    // Use flash from page_factory (already extracted and cleared from DB)
    let flash = page_factory.flash.clone();

    // Render the battlesnake list page
    Ok(page_factory.create_page_with_flash(
        "Your Battlesnakes".to_string(),
        Box::new(html! {
            div class="crumb" { a href="/me" { "My Profile" } " / battlesnakes" }
            div class="page-head" {
                h1 { "Your Battlesnakes" }
                div class="sub" { "The snake servers Battlesnake calls when your games run." }
                div class="head-actions" {
                    a href="/battlesnakes/new" class="btn solid" { "Add New Battlesnake" }
                }
            }

            (aws_move_banner::short(&moving))

            @if battlesnakes.is_empty() {
                p class="empty" { "You don't have any battlesnakes yet." }
            } @else {
                div class="section" {
                    table class="data my-snakes" {
                        thead {
                            tr {
                                th { "Snake" }
                                th { "Visibility" }
                                th class="r" { "Actions" }
                            }
                        }
                        tbody {
                            @for snake in &battlesnakes {
                                @let is_featured = featured.contains(&snake.battlesnake_id);
                                tr {
                                    td {
                                        div class="snake-cell" {
                                            (crate::components::snake_avatar::snake_avatar(
                                                &snake.head, &snake.tail, &snake.color, registry, now,
                                            ))
                                            span class="snake-details" {
                                                a class="name" href={"/battlesnakes/"(snake.battlesnake_id)"/profile"} { (snake.name) }
                                                @if snake.retired_at.is_some() {
                                                    span class="badge" { "Retired" }
                                                }
                                                @if is_featured {
                                                    span class="badge featured-badge" { (featured_star(true)) "Featured" }
                                                }
                                                @if let Some(host) = hosting.get(&snake.battlesnake_id) {
                                                    @if let Some(homepage) = oauth::renderable_https_url(&host.homepage_url) {
                                                        a class="badge host-badge" href=(homepage) rel="noopener" {
                                                            @if let Some(logo) = oauth::renderable_https_url(&host.logo_url) {
                                                                img src=(logo) alt="";
                                                            }
                                                            "Hosted on " (host.name)
                                                        }
                                                    } @else {
                                                        span class="badge host-badge" {
                                                            @if let Some(logo) = oauth::renderable_https_url(&host.logo_url) {
                                                                img src=(logo) alt="";
                                                            }
                                                            "Hosted on " (host.name)
                                                        }
                                                    }
                                                }
                                                a class="snake-url" href=(snake.url) target="_blank" rel="noopener" { (snake.url) }
                                            }
                                        }
                                    }
                                    td {
                                        @if snake.visibility == Visibility::Public {
                                            span class="badge ok" { "Public" }
                                        } @else {
                                            span class="badge" { "Private" }
                                        }
                                    }
                                    td class="r" {
                                        div class="row-actions" {
                                            (feature_toggle(snake.battlesnake_id, is_featured))
                                            form action={"/battlesnakes/"(snake.battlesnake_id)"/test"} method="post" {
                                                button type="submit" class="btn sm" { "Test" }
                                            }
                                            a href={"/battlesnakes/"(snake.battlesnake_id)"/edit"} class="btn sm" { "Edit" }
                                            form action={"/battlesnakes/"(snake.battlesnake_id)"/delete"} method="post" {
                                                button type="submit" class="btn sm danger" data-confirm="Are you sure you want to delete this battlesnake?" { "Delete" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }),
        flash,
    ))
}

/// The add/remove button for the owner's featured snakes. It stays enabled at
/// the limit: the server refuses and says to unfeature one first.
fn feature_toggle(battlesnake_id: Uuid, is_featured: bool) -> Markup {
    let (action, label) = if is_featured {
        ("unfeature", "Unfeature")
    } else {
        ("feature", "Feature")
    };
    html! {
        form action={"/battlesnakes/"(battlesnake_id)"/"(action)} method="post" {
            button type="submit" class="btn sm featured-toggle" { (featured_star(is_featured)) (label) }
        }
    }
}

// Show the form to create a new battlesnake
/// The "Host with a partner" section of /battlesnakes/new: one card per
/// enabled hosting provider, above the unchanged self-host form. No JS,
/// mobile-first (≥44px tap targets, 16px text, flexes to 375px) — inline
/// styles following consent_screen's pattern in routes/oauth.rs. A card
/// whose onboarding URL is not a renderable https URL is skipped
/// (defense in depth against a stale or directly-inserted row).
fn hosting_fork_section(providers: &[oauth::HostingProviderDisplay]) -> Markup {
    html! {
        p style="font-size: 16px; color: var(--muted); margin-top: 6px;" {
            "Two ways to get a snake running — pick where it should live."
        }
        h2 style="margin-top: 28px;" { "Host with a partner" }
        p style="font-size: 16px; color: var(--muted);" {
            "Let a hosting partner run your snake for you — no server to manage."
        }
        div style="display: flex; flex-direction: column; gap: 12px; margin-top: 12px;" {
            @for provider in providers {
                @if let Some(onboarding) = oauth::renderable_https_url(&provider.onboarding_url) {
                    a href=(onboarding) rel="noopener" target="_blank"
                        style="display: flex; align-items: center; gap: 14px; min-height: 44px; padding: 12px 14px; border: 1px solid var(--border, #ddd); border-radius: 10px; text-decoration: none; color: inherit;" {
                        @if let Some(logo) = oauth::renderable_https_url(&provider.logo_url) {
                            img src=(logo) alt="" width="44" height="44"
                                style="width: 44px; height: 44px; border-radius: 8px; object-fit: cover; flex: none;";
                        }
                        span style="display: flex; flex-direction: column; gap: 4px; min-width: 0;" {
                            span style="font-size: 16px; font-weight: 600;" { (provider.name) }
                            @if let Some(description) = provider.description.as_deref().filter(|d| !d.is_empty()) {
                                span style="font-size: 16px; color: var(--muted); overflow-wrap: anywhere;" { (description) }
                            }
                        }
                    }
                }
            }
        }
        h2 style="margin-top: 28px;" { "Host it yourself" }
        p style="font-size: 16px; color: var(--muted);" {
            "Run your snake on your own server — you keep full control."
        }
    }
}

pub async fn new_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { session, .. }: CurrentUserWithSession,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let catalog = tag::get_tag_catalog(&state.db)
        .await
        .wrap_err("Failed to get tag catalog")?;

    let providers = oauth::list_enabled_hosting_providers(&state.db)
        .await
        .wrap_err("Failed to get hosting providers")?;

    let form = match session::take_pending_form_data(&state.db, session.session_id)
        .await
        .wrap_err("Failed to take pending battlesnake form data")?
    {
        Some(value) => {
            let pending: PendingBattlesnakeForm = serde_json::from_value(value)
                .wrap_err("Failed to deserialize pending battlesnake form data")?;
            if pending.target == BattlesnakeFormTarget::New {
                pending.form
            } else {
                BattlesnakeFormData::default()
            }
        }
        None => BattlesnakeFormData::default(),
    };

    let flash = page_factory.flash.clone();

    Ok(page_factory.create_page_with_flash(
        "Add New Battlesnake".to_string(),
        Box::new(html! {
            div class="crumb" { a href="/battlesnakes" { "Your Battlesnakes" } " / new" }
            div class="page-head" {
                h1 { "Add New Battlesnake" }
                div class="sub" { "Point Battlesnake at your snake server and pick who can play it." }
            }

            // Zero providers: the page is exactly what it is today.
            @if !providers.is_empty() {
                (hosting_fork_section(&providers))
            }
            (battlesnake_form(None, "/battlesnakes", "Create Battlesnake", &form, &catalog))
        }),
        flash,
    ))
}

// Handle the creation of a new battlesnake
/// Users regularly paste a bare hostname ("mysnake.fly.dev"). Assume https
/// instead of bouncing them off the form with a URL validation error.
fn normalize_snake_url(url: &str) -> String {
    let url = url.trim();
    if url.is_empty() || url.contains("://") {
        url.to_string()
    } else {
        format!("https://{url}")
    }
}

/// Set an error flash and bounce back to `to` — the web form's channel for
/// every validation failure (name, URL, tag cap), so the user never lands on
/// a bare error page.
async fn flash_form_and_redirect(
    pool: &PgPool,
    session_id: Uuid,
    message: String,
    form: &BattlesnakeFormData,
    target: BattlesnakeFormTarget,
    to: &str,
) -> cja::Result<axum::response::Response> {
    let pending = PendingBattlesnakeForm {
        target,
        form: bounded_form_copy(form),
    };
    let form_data = serde_json::to_value(pending)
        .wrap_err("Failed to serialize pending battlesnake form data")?;
    session::set_error_flash_with_form_data(pool, session_id, message, form_data)
        .await
        .wrap_err("Failed to set flash message and battlesnake form data")?;
    Ok(Redirect::to(to).into_response())
}

pub async fn create_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    RawForm(form_bytes): RawForm,
) -> ServerResult<impl IntoResponse, StatusCode> {
    // Native accounts must verify their email before creating snakes
    // (DEV-2852): one predicate, four entry points, this is the web one.
    if crate::models::user::needs_email_verification(&state.db, user.user_id).await? {
        crate::flasher::Flasher::new(session.session_id, state.db.clone())
            .error("Verify your email address before creating snakes.")
            .await?;
        return Ok(Redirect::to("/battlesnakes/new").into_response());
    }

    let form = parse_battlesnake_form(&form_bytes).with_status(StatusCode::BAD_REQUEST)?;

    let name = match battlesnake::validate_name(&form.name) {
        Ok(name) => name,
        Err(msg) => {
            return Ok(flash_form_and_redirect(
                &state.db,
                session.session_id,
                msg,
                &form,
                BattlesnakeFormTarget::New,
                "/battlesnakes/new",
            )
            .await?);
        }
    };

    // Enforce the tag cap before creating anything
    if form.tag_ids.len() > tag::MAX_TAGS_PER_SNAKE {
        let msg = format!(
            "A battlesnake can have at most {} tags",
            tag::MAX_TAGS_PER_SNAKE
        );
        return Ok(flash_form_and_redirect(
            &state.db,
            session.session_id,
            msg,
            &form,
            BattlesnakeFormTarget::New,
            "/battlesnakes/new",
        )
        .await?);
    }

    let url = normalize_snake_url(&form.url);
    if let Err(msg) = battlesnake::validate_url(&url) {
        return Ok(flash_form_and_redirect(
            &state.db,
            session.session_id,
            msg.to_string(),
            &form,
            BattlesnakeFormTarget::New,
            "/battlesnakes/new",
        )
        .await?);
    }

    // Moderation runs outside any DB transaction and before the insert, so
    // a flagged/unchecked row may reference a snake that was never created —
    // the row records what was submitted.
    let decision = crate::moderation::moderate_field(
        &state.db,
        &state.moderation,
        user.user_id,
        None,
        crate::moderation::FieldKind::SnakeName,
        &name,
        form.visibility == Visibility::Public,
    )
    .await;
    if decision == crate::moderation::Decision::Block {
        return Ok(flash_form_and_redirect(
            &state.db,
            session.session_id,
            crate::moderation::FieldKind::SnakeName
                .rejection_message()
                .to_string(),
            &form,
            BattlesnakeFormTarget::New,
            "/battlesnakes/new",
        )
        .await?);
    }

    let create_data = CreateBattlesnake {
        name,
        url,
        visibility: form.visibility,
        engine_region: form.engine_region,
    };

    // Create the new battlesnake in the database
    let battlesnake_result =
        battlesnake::create_battlesnake(&state.db, user.user_id, create_data.clone()).await;

    match battlesnake_result {
        Ok(snake) => {
            cja::product_event!(
                name: "battlesnake_created",
                user_id: Some(&user.user_id),
                message: "battlesnake created",
                properties: {
                    battlesnake_id = %snake.battlesnake_id,
                    snake_name = %snake.name,
                    source = "web",
                }
            );
            tag::set_tags_for_battlesnake(&state.db, snake.battlesnake_id, &form.tag_ids)
                .await
                .wrap_err("Failed to set battlesnake tags")?;

            session::take_pending_form_data(&state.db, session.session_id)
                .await
                .wrap_err("Failed to clear stale battlesnake form data")?;

            // Relay only clean names: flagged, blocked, and unchecked
            // names never reach Discord.
            if snake.visibility == Visibility::Public
                && decision == crate::moderation::Decision::Allow
            {
                state
                    .discord
                    .notify_snake_registered(&snake.name, &user.username);
            }
            // Flash message for success and redirect
            session::set_flash_message(
                &state.db,
                session.session_id,
                "Battlesnake created successfully!".to_string(),
                session::FLASH_TYPE_SUCCESS,
            )
            .await
            .wrap_err("Failed to set flash message")?;

            Ok(Redirect::to("/battlesnakes").into_response())
        }
        Err(err) => {
            // Check if it's a name uniqueness error
            if err.to_string().contains("already have a battlesnake named") {
                Ok(flash_form_and_redirect(
                    &state.db,
                    session.session_id,
                    err.to_string(),
                    &form,
                    BattlesnakeFormTarget::New,
                    "/battlesnakes/new",
                )
                .await
                .wrap_err("Failed to preserve invalid battlesnake form")?)
            } else {
                // For other errors, propagate them
                Err(err).wrap_err("Failed to create battlesnake")?
            }
        }
    }
}

// Show the form to edit an existing battlesnake
pub async fn edit_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    UuidPath(battlesnake_id): UuidPath,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    // Get the battlesnake by ID
    let Some(battlesnake) = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get battlesnake")?
    else {
        return Ok(crate::routes::render_not_found(page_factory));
    };

    // Check if the battlesnake belongs to the current user
    if battlesnake.user_id != user.user_id {
        return Err("You don't have permission to edit this battlesnake".to_string())
            .with_status(StatusCode::FORBIDDEN);
    }

    let catalog = tag::get_tag_catalog(&state.db)
        .await
        .wrap_err("Failed to get tag catalog")?;
    let selected_tag_ids: Vec<Uuid> = tag::get_tags_for_battlesnake(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get battlesnake tags")?
        .iter()
        .map(|t| t.tag_id)
        .collect();

    let fallback = BattlesnakeFormData {
        name: battlesnake.name.clone(),
        url: battlesnake.url.clone(),
        visibility: battlesnake.visibility,
        engine_region: battlesnake.engine_region,
        tag_ids: selected_tag_ids,
    };
    let form = match session::take_pending_form_data(&state.db, session.session_id)
        .await
        .wrap_err("Failed to take pending battlesnake form data")?
    {
        Some(value) => {
            let pending: PendingBattlesnakeForm = serde_json::from_value(value)
                .wrap_err("Failed to deserialize pending battlesnake form data")?;
            if pending.target == BattlesnakeFormTarget::Edit(battlesnake_id) {
                pending.form
            } else {
                fallback
            }
        }
        None => fallback,
    };

    // Use flash from page_factory (already extracted and cleared from DB)
    let flash = page_factory.flash.clone();

    Ok(page_factory
        .create_page_with_flash(
            format!("Edit Battlesnake: {}", battlesnake.name),
            Box::new(html! {
                div class="crumb" { a href="/battlesnakes" { "Your Battlesnakes" } " / edit" }
                div class="page-head" {
                    h1 { "Edit Battlesnake: " (battlesnake.name) }
                }

                (battlesnake_form(
                    Some(battlesnake_id),
                    &format!("/battlesnakes/{battlesnake_id}/update"),
                    "Update Battlesnake",
                    &form,
                    &catalog,
                ))
            }),
            flash,
        )
        .into_response())
}

// Handle the update of an existing battlesnake
pub async fn update_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
    RawForm(form_bytes): RawForm,
) -> ServerResult<impl IntoResponse, StatusCode> {
    // First check if the battlesnake exists and belongs to the user
    let exists = battlesnake::belongs_to_user(&state.db, battlesnake_id, user.user_id)
        .await
        .wrap_err("Failed to check battlesnake ownership")?;

    if !exists {
        return Err("Battlesnake not found or you don't have permission to update it".to_string())
            .with_status(StatusCode::FORBIDDEN);
    }

    let form = parse_battlesnake_form(&form_bytes).with_status(StatusCode::BAD_REQUEST)?;
    let edit_path = format!("/battlesnakes/{battlesnake_id}/edit");

    // Snakes created before name validation existed may have names that
    // wouldn't pass it today. Leaving the name untouched must still let the
    // owner edit everything else, so only validate when it actually changes.
    let existing = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to fetch battlesnake")?
        .ok_or_else(|| {
            eyre!("Battlesnake {battlesnake_id} vanished between ownership check and update")
        })?;
    // Compute BEFORE the name-resolution match below moves existing.name.
    // Trimmed comparison so "Foo " on an existing "Foo" doesn't burn a Jev
    // call (validate_name trims; the update result equals the existing name).
    let name_changed = form.name.trim() != existing.name;
    let name = if form.name == existing.name {
        existing.name
    } else {
        match battlesnake::validate_name(&form.name) {
            Ok(name) => name,
            Err(msg) => {
                return Ok(flash_form_and_redirect(
                    &state.db,
                    session.session_id,
                    msg,
                    &form,
                    BattlesnakeFormTarget::Edit(battlesnake_id),
                    &edit_path,
                )
                .await?);
            }
        }
    };

    // Enforce the tag cap before writing anything
    if form.tag_ids.len() > tag::MAX_TAGS_PER_SNAKE {
        let msg = format!(
            "A battlesnake can have at most {} tags",
            tag::MAX_TAGS_PER_SNAKE
        );
        return Ok(flash_form_and_redirect(
            &state.db,
            session.session_id,
            msg,
            &form,
            BattlesnakeFormTarget::Edit(battlesnake_id),
            &edit_path,
        )
        .await?);
    }

    let url = normalize_snake_url(&form.url);
    if let Err(msg) = battlesnake::validate_url(&url) {
        return Ok(flash_form_and_redirect(
            &state.db,
            session.session_id,
            msg.to_string(),
            &form,
            BattlesnakeFormTarget::Edit(battlesnake_id),
            &edit_path,
        )
        .await?);
    }

    // Only re-moderate when the name actually changes.
    if name_changed {
        let decision = crate::moderation::moderate_field(
            &state.db,
            &state.moderation,
            user.user_id,
            Some(battlesnake_id),
            crate::moderation::FieldKind::SnakeName,
            &name,
            form.visibility == Visibility::Public,
        )
        .await;
        if decision == crate::moderation::Decision::Block {
            return Ok(flash_form_and_redirect(
                &state.db,
                session.session_id,
                crate::moderation::FieldKind::SnakeName
                    .rejection_message()
                    .to_string(),
                &form,
                BattlesnakeFormTarget::Edit(battlesnake_id),
                &edit_path,
            )
            .await?);
        }
    }

    let update_data = UpdateBattlesnake {
        name,
        url,
        visibility: form.visibility,
        engine_region: Some(form.engine_region),
    };

    // Update the battlesnake
    let update_result = battlesnake::update_battlesnake(
        &state.db,
        battlesnake_id,
        user.user_id,
        update_data.clone(),
    )
    .await;

    match update_result {
        Ok(_) => {
            tag::set_tags_for_battlesnake(&state.db, battlesnake_id, &form.tag_ids)
                .await
                .wrap_err("Failed to set battlesnake tags")?;

            session::take_pending_form_data(&state.db, session.session_id)
                .await
                .wrap_err("Failed to clear stale battlesnake form data")?;

            // Flash message for success and redirect
            session::set_flash_message(
                &state.db,
                session.session_id,
                "Battlesnake updated successfully!".to_string(),
                session::FLASH_TYPE_SUCCESS,
            )
            .await
            .wrap_err("Failed to set flash message")?;

            Ok(Redirect::to("/battlesnakes").into_response())
        }
        Err(err) => {
            // Check if it's a name uniqueness error
            if err.to_string().contains("already have a battlesnake named") {
                Ok(flash_form_and_redirect(
                    &state.db,
                    session.session_id,
                    err.to_string(),
                    &form,
                    BattlesnakeFormTarget::Edit(battlesnake_id),
                    &edit_path,
                )
                .await
                .wrap_err("Failed to preserve invalid battlesnake form")?)
            } else {
                // For other errors, propagate them
                Err(err).wrap_err("Failed to update battlesnake")?
            }
        }
    }
}

// Handle the deletion of a battlesnake
pub async fn delete_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    match battlesnake::delete_battlesnake(&state.db, battlesnake_id, user.user_id)
        .await
        .wrap_err("Failed to delete battlesnake")?
    {
        battlesnake::DeleteBattlesnakeOutcome::Deleted => {}
        battlesnake::DeleteBattlesnakeOutcome::NotFound => {
            return Err(
                "Battlesnake not found or you don't have permission to delete it".to_string(),
            )
            .with_status(StatusCode::FORBIDDEN);
        }
        battlesnake::DeleteBattlesnakeOutcome::InActiveTournament => {
            session::set_flash_message(
                &state.db,
                session.session_id,
                "This battlesnake is registered in an active tournament and can't be deleted. Withdraw it from the tournament first.".to_string(),
                session::FLASH_TYPE_ERROR,
            )
            .await
            .wrap_err("Failed to set flash message")?;

            return Ok(Redirect::to("/battlesnakes").into_response());
        }
    }

    // Flash message for success and redirect
    session::set_flash_message(
        &state.db,
        session.session_id,
        "Battlesnake deleted successfully!".to_string(),
        session::FLASH_TYPE_SUCCESS,
    )
    .await
    .wrap_err("Failed to set flash message")?;

    Ok(Redirect::to("/battlesnakes").into_response())
}

pub async fn retire_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    use battlesnake::RetireBattlesnakeOutcome;
    let (message, kind) = match battlesnake::retire_battlesnake(
        &state.db,
        battlesnake_id,
        user.user_id,
    )
    .await
    .wrap_err("Failed to retire battlesnake")?
    {
        RetireBattlesnakeOutcome::Retired {
            withdrawn_registrations,
        } => (
            if withdrawn_registrations == 0 {
                "Enjoy the retirement!".to_string()
            } else {
                format!(
                    "Enjoy the retirement! Withdrawn from {withdrawn_registrations} unopened tournament registration(s); unretiring will not restore them."
                )
            },
            session::FLASH_TYPE_SUCCESS,
        ),
        RetireBattlesnakeOutcome::AlreadyRetired => (
            "This battlesnake is already retired.".to_string(),
            session::FLASH_TYPE_ERROR,
        ),
        RetireBattlesnakeOutcome::InActiveTournament => (
            "This battlesnake is registered in an active tournament. Withdraw it first."
                .to_string(),
            session::FLASH_TYPE_ERROR,
        ),
        RetireBattlesnakeOutcome::NotFound => {
            return Err(
                "Battlesnake not found or you don't have permission to retire it".to_string(),
            )
            .with_status(StatusCode::FORBIDDEN);
        }
    };
    session::set_flash_message(&state.db, session.session_id, message, kind)
        .await
        .wrap_err("Failed to set retirement flash")?;
    Ok(Redirect::to(&format!("/battlesnakes/{battlesnake_id}/profile")).into_response())
}

pub async fn unretire_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    use battlesnake::UnretireBattlesnakeOutcome;
    let (message, kind) =
        match battlesnake::unretire_battlesnake(&state.db, battlesnake_id, user.user_id)
            .await
            .wrap_err("Failed to unretire battlesnake")?
        {
            UnretireBattlesnakeOutcome::Unretired => (
                "Out of retirement and hungry 🐍".to_string(),
                session::FLASH_TYPE_SUCCESS,
            ),
            UnretireBattlesnakeOutcome::AlreadyActive => (
                "This battlesnake is already active.".to_string(),
                session::FLASH_TYPE_ERROR,
            ),
            UnretireBattlesnakeOutcome::NotFound => {
                return Err(
                    "Battlesnake not found or you don't have permission to unretire it".to_string(),
                )
                .with_status(StatusCode::FORBIDDEN);
            }
        };
    session::set_flash_message(&state.db, session.session_id, message, kind)
        .await
        .wrap_err("Failed to set unretirement flash")?;
    Ok(Redirect::to(&format!("/battlesnakes/{battlesnake_id}/profile")).into_response())
}

/// POST /battlesnakes/{id}/feature — add a snake to the owner's profile picks.
pub async fn feature_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    use battlesnake::FeatureBattlesnakeOutcome;
    let (message, kind) =
        match battlesnake::feature_battlesnake(&state.db, battlesnake_id, user.user_id)
            .await
            .wrap_err("Failed to feature battlesnake")?
        {
            FeatureBattlesnakeOutcome::Featured | FeatureBattlesnakeOutcome::AlreadyFeatured => (
                "Featured on your profile.".to_string(),
                session::FLASH_TYPE_SUCCESS,
            ),
            FeatureBattlesnakeOutcome::LimitReached => (
                format!(
                    "You already feature {} snakes. Unfeature one first.",
                    battlesnake::MAX_FEATURED_BATTLESNAKES
                ),
                session::FLASH_TYPE_ERROR,
            ),
            FeatureBattlesnakeOutcome::NotFound => {
                return Err(
                    "Battlesnake not found or you don't have permission to feature it".to_string(),
                )
                .with_status(StatusCode::FORBIDDEN);
            }
        };
    session::set_flash_message(&state.db, session.session_id, message, kind)
        .await
        .wrap_err("Failed to set feature flash")?;
    Ok(Redirect::to("/battlesnakes").into_response())
}

/// POST /battlesnakes/{id}/unfeature — take a snake off the owner's profile picks.
pub async fn unfeature_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    use battlesnake::UnfeatureBattlesnakeOutcome;
    match battlesnake::unfeature_battlesnake(&state.db, battlesnake_id, user.user_id)
        .await
        .wrap_err("Failed to unfeature battlesnake")?
    {
        UnfeatureBattlesnakeOutcome::Unfeatured | UnfeatureBattlesnakeOutcome::NotFeatured => {}
        UnfeatureBattlesnakeOutcome::NotFound => {
            return Err(
                "Battlesnake not found or you don't have permission to unfeature it".to_string(),
            )
            .with_status(StatusCode::FORBIDDEN);
        }
    }
    session::set_flash_message(
        &state.db,
        session.session_id,
        "No longer featured on your profile.".to_string(),
        session::FLASH_TYPE_SUCCESS,
    )
    .await
    .wrap_err("Failed to set unfeature flash")?;
    Ok(Redirect::to("/battlesnakes").into_response())
}

const PROFILE_HISTORY_PER_PAGE: i64 = 50;

/// DEV-3027: the Game History filter selected via `?leaderboard=`. `NonLadder`
/// is the snake's direct-participant games (custom, challenge and tournament
/// games — everything outside the ladders; NOT the same set as
/// `GameSource::Custom`, which excludes tournaments); `Invalid` is a
/// requested-but-refused filter (unknown/unrelated/private league id or a
/// garbage value) — it renders the empty state, never an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryFilter {
    All,
    NonLadder,
    Leaderboard(Uuid),
    Invalid,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct ProfilePagination {
    #[serde(default)]
    page: Option<i64>,
    /// `?leaderboard=<id|none>`: restrict Game History to one league's
    /// games, or (`none`) to the snake's non-ladder games.
    #[serde(default)]
    leaderboard: Option<String>,
}

/// POST /battlesnakes/{id}/reactivate — owner recovery from a health-sweeper
/// deactivation (BS-3534). Re-enables exactly the leaderboard entries the
/// sweeper disabled (manual pauses stay paused) and resets their health
/// streaks so the next sweep starts fresh.
pub async fn reactivate_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let owns = battlesnake::belongs_to_user(&state.db, battlesnake_id, user.user_id)
        .await
        .wrap_err("Failed to check battlesnake ownership")?;

    if !owns {
        return Err(
            "Battlesnake not found or you don't have permission to reactivate it".to_string(),
        )
        .with_status(StatusCode::FORBIDDEN);
    }

    let snake = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to fetch battlesnake for reactivation")?;
    if snake.is_some_and(|snake| snake.retired_at.is_some()) {
        session::set_flash_message(
            &state.db,
            session.session_id,
            "This battlesnake is retired — unretire it first.".to_string(),
            session::FLASH_TYPE_ERROR,
        )
        .await
        .wrap_err("Failed to set flash message")?;
        return Ok(
            Redirect::to(&format!("/battlesnakes/{battlesnake_id}/profile")).into_response(),
        );
    }

    let resumed = leaderboard_registration::reactivate_snake(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to reactivate battlesnake")?;

    if resumed == 0 {
        session::set_flash_message(
            &state.db,
            session.session_id,
            "This battlesnake isn't paused for health issues.".to_string(),
            session::FLASH_TYPE_ERROR,
        )
        .await
        .wrap_err("Failed to set flash message")?;

        return Ok(
            Redirect::to(&format!("/battlesnakes/{battlesnake_id}/profile")).into_response(),
        );
    }

    tracing::info!(
        battlesnake_id = %battlesnake_id,
        user_id = %user.user_id,
        resumed_entries = resumed,
        "Owner reactivated snake for leaderboard matchmaking"
    );

    session::set_flash_message(
        &state.db,
        session.session_id,
        "Matchmaking resumed! Your snake will be picked up in upcoming matches.".to_string(),
        session::FLASH_TYPE_SUCCESS,
    )
    .await
    .wrap_err("Failed to set flash message")?;

    Ok(Redirect::to(&format!("/battlesnakes/{battlesnake_id}/profile")).into_response())
}

/// POST /battlesnakes/{id}/move-to-aws — the owner of a snake with an ending
/// pin moves its new games to AWS before the pin ends (DEV-3656).
pub async fn move_battlesnake_to_aws(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    move_battlesnake(
        &state,
        user.user_id,
        session.session_id,
        battlesnake_id,
        true,
    )
    .await
}

/// POST /battlesnakes/{id}/move-to-google-cloud — undo
/// [`move_battlesnake_to_aws`] until the pin ends.
pub async fn move_battlesnake_to_google_cloud(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    move_battlesnake(
        &state,
        user.user_id,
        session.session_id,
        battlesnake_id,
        false,
    )
    .await
}

async fn move_battlesnake(
    state: &AppState,
    user_id: Uuid,
    session_id: Uuid,
    battlesnake_id: Uuid,
    to_aws: bool,
) -> ServerResult<Redirect, StatusCode> {
    let (message, kind) = match switch_snake(
        &state.db,
        &state.config.engine_proxy,
        battlesnake_id,
        user_id,
        to_aws,
    )
    .await
    .wrap_err("Failed to move battlesnake")?
    {
        SwitchOutcome::Switched { name, .. } => (
            if to_aws {
                format!("New games now call {name} from AWS.")
            } else {
                format!("New games now call {name} from Google Cloud.")
            },
            session::FLASH_TYPE_SUCCESS,
        ),
        SwitchOutcome::NotEnding { name } => (
            format!(
                "Nothing was changed: {name} can't be moved here anymore. If its move date has passed, it is on AWS for good."
            ),
            session::FLASH_TYPE_ERROR,
        ),
        SwitchOutcome::NotFound => {
            return Err(
                "Battlesnake not found or you don't have permission to move it".to_string(),
            )
            .with_status(StatusCode::FORBIDDEN);
        }
    };
    session::set_flash_message(&state.db, session_id, message, kind)
        .await
        .wrap_err("Failed to set move flash")?;
    Ok(Redirect::to(&format!(
        "/battlesnakes/{battlesnake_id}/profile"
    )))
}

/// Who is looking at a snake profile, which decides the header actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileViewer {
    Anonymous,
    Owner,
    Visitor,
}

/// Everything the snake profile renders, fetched up front by the handler.
struct ProfileView<'a> {
    snake: &'a battlesnake::Battlesnake,
    owner_login: &'a str,
    owner_name: &'a str,
    owner_avatar_url: Option<&'a str>,
    owner_exists: bool,
    owner_pronouns: &'a str,
    viewer: ProfileViewer,
    history: &'a [game_battlesnake::GameHistoryEntry],
    stats: &'a game_battlesnake::GameHistoryStats,
    page: i64,
    total_pages: i64,
    /// DEV-3027: active Game History filter. `Leaderboard(id)` is a
    /// viewer-visible league; `NonLadder` is direct-participant games;
    /// `Invalid` renders the empty state, never an error or a leak.
    history_filter: HistoryFilter,
    /// Total history rows for the current view: filtered count when a filter
    /// is active, else stats.total_games. Drives the pager's "of N games".
    history_total: i64,
    ladder_records: &'a std::collections::HashMap<Uuid, leaderboard::EntryRecord>,
    leaderboard_entries: &'a [leaderboard::BattlesnakeLeaderboardSummary],
    /// Entries the health sweeper pulled; only ever shown to the owner.
    health_paused: &'a [leaderboard_registration::HealthPausedLeague],
    /// Set if the snake is kept off AWS until its pin ends. Only loaded for
    /// the owner.
    moving: Option<&'a MovingSnake>,
    tags: &'a [tag::Tag],
    latency: &'a snake_latency::RecentLatency,
    /// The hosting client whose mark this snake carries, for the
    /// "Hosted on X" badge (public page — display projection only).
    host: Option<oauth::HostingProviderDisplay>,
    /// DEV-2119: the challenge registry and request time for stored-slug
    /// release gating (see `display_slug`).
    challenges: &'a [crate::customizations::challenges::ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
}

/// The head/tail a profile page should display for stored slugs: the
/// stored slug when its item is live, else "default" (DEV-2119 — stored
/// slugs can be Play-era raw values that bypass the wearing gate). Pure
/// so it is unit-testable.
fn display_slug(
    challenges: &[crate::customizations::challenges::ChallengeDef],
    kind: &str,
    stored: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    if stored.is_empty() {
        "default".to_string()
    } else {
        crate::customizations::release::visible_slug(challenges, kind, stored, now)
    }
}

#[allow(clippy::too_many_lines)]
fn render_battlesnake_profile(view: &ProfileView<'_>) -> Markup {
    let snake = view.snake;
    let battlesnake_id = snake.battlesnake_id;
    let stats = view.stats;
    let is_owner = view.viewer == ProfileViewer::Owner;
    let is_public = snake.visibility == Visibility::Public;

    let display_head = display_slug(
        view.challenges,
        crate::customizations::Head::KIND,
        &snake.head,
        view.now,
    );
    let display_tail = display_slug(
        view.challenges,
        crate::customizations::Tail::KIND,
        &snake.tail,
        view.now,
    );
    let raw_color = if snake.color.is_empty() {
        "#888888"
    } else {
        snake.color.as_str()
    };
    let url_color = raw_color
        .strip_prefix('#')
        .map_or_else(|| raw_color.to_string(), |hex| format!("%23{hex}"));
    let preview_url = format!(
        "/media/avatars/head:{display_head}/tail:{display_tail}/color:{url_color}/320x100.svg"
    );

    let health_paused: &[_] = if is_owner { view.health_paused } else { &[] };
    let overall_latency = view.latency.overall;

    html! {
        div class="snake-profile" {
            div class="crumb" {
                @if is_owner {
                    a href="/battlesnakes" { "Your Battlesnakes" }
                } @else {
                    a href="/snakes" { "Snakes" }
                }
                " / " span { (snake.name) }
            }

            div class="page-head" {
                img class="snake-preview" src=(preview_url) alt=(format!("{} snake preview", snake.name))
                    width="128" height="40";
                div class="snake-id" {
                    h1 { (snake.name) }
                    @if let Some(retired_at) = snake.retired_at {
                        div class="retired-notice" {
                            "Hung up its fangs on " (retired_at.format("%b %-d, %Y")) ". "
                            strong { "Retired" }
                            " from competition, legacy intact: stats and ratings live on."
                        }
                    }
                    div class="sub owner-line" {
                        "by "
                        (user_avatar(view.owner_avatar_url, view.owner_name, "owner-avatar"))
                        @if view.owner_exists {
                            a href={"/users/"(view.owner_login)} { (view.owner_name) }
                        } @else {
                            (view.owner_name)
                        }
                        @if !view.owner_pronouns.is_empty() {
                            " · " (view.owner_pronouns)
                        }
                    }
                    div class="snake-meta" {
                        @if is_public {
                            span class="badge ok" { "Public" }
                        } @else {
                            span class="badge" { "Private" }
                        }
                        span class="badge" { (snake.engine_region.label()) }
                        @if let Some(host) = &view.host {
                            @if let Some(homepage) = oauth::renderable_https_url(&host.homepage_url) {
                                a class="badge host-badge" href=(homepage) rel="noopener" {
                                    @if let Some(logo) = oauth::renderable_https_url(&host.logo_url) {
                                        img src=(logo) alt="";
                                    }
                                    "Hosted on " (host.name)
                                }
                            } @else {
                                span class="badge host-badge" {
                                    @if let Some(logo) = oauth::renderable_https_url(&host.logo_url) {
                                        img src=(logo) alt="";
                                    }
                                    "Hosted on " (host.name)
                                }
                            }
                        }
                        span { "created " (snake.created_at.format("%b %-d, %Y")) }
                        span { "head " (display_head) }
                        span { "tail " (display_tail) }
                        span {
                            span class="chip" style={"background:" (chip_color(&snake.color))} {}
                            (raw_color)
                        }
                    }
                    (snake_tag_chips(view.tags))
                    @if is_owner {
                        div class="url-cell snake-url" {
                            a href=(snake.url) target="_blank" rel="noopener" { (snake.url) }
                        }
                    }
                }
                div class="head-actions" {
                    @match view.viewer {
                        ProfileViewer::Owner => {
                            form action={"/battlesnakes/"(battlesnake_id)"/test"} method="post" {
                                button type="submit" class="btn" { "Test Snake" }
                            }
                            (compare_regions_form(battlesnake_id, "Compare regions"))
                            a href={"/battlesnakes/"(battlesnake_id)"/edit"} class="btn" { "Edit" }
                            @if snake.retired_at.is_some() {
                                form action={"/battlesnakes/"(battlesnake_id)"/unretire"} method="post" {
                                    button type="submit" class="btn" { "Unretire" }
                                }
                            } @else {
                                form action={"/battlesnakes/"(battlesnake_id)"/retire"} method="post" {
                                    button type="submit" class="btn"
                                        data-confirm="Retire this battlesnake? Registrations in unopened tournaments will be withdrawn. Unretiring will not restore them." { "Retire" }
                                }
                            }
                            form action={"/battlesnakes/"(battlesnake_id)"/delete"} method="post" {
                                button type="submit" class="btn danger"
                                    data-confirm="Are you sure you want to delete this battlesnake?" { "Delete" }
                            }
                        }
                        ProfileViewer::Visitor if is_public && snake.retired_at.is_none() => {
                            form action={"/battlesnakes/"(battlesnake_id)"/challenge"} method="post" {
                                button type="submit" class="btn solid" { "Challenge" }
                            }
                        }
                        ProfileViewer::Anonymous if is_public && snake.retired_at.is_none() => {
                            a href="/login" class="btn" { "Sign in to challenge" }
                        }
                        _ => {}
                    }
                }
            }

            @if let Some(moving) = view.moving {
                (aws_move_banner::full(moving))
            }

            // Auto-deactivation notice: the health sweeper pulled this snake
            // from matchmaking on some leaderboards; the owner can resume
            // once it's fixed.
            @if !health_paused.is_empty() && snake.retired_at.is_none() {
                div class="form-error snake-paused" {
                    p {
                        strong { "Paused from leaderboard matchmaking. " }
                        "This snake kept failing our health checks, so we stopped matching it to protect its rating on:"
                    }
                    ul class="fine" {
                        @for entry in health_paused {
                            li {
                                strong { (entry.leaderboard_name) }
                                " — failed " (entry.consecutive_failures) " checks in a row"
                                @if let Some(failure) = entry.last_failure.as_ref() {
                                    ". Most recent problem: " (failure)
                                }
                            }
                        }
                    }
                    p class="fine" {
                        "Fix your snake (Test Snake plays the same games, one per leaderboard), then resume."
                    }
                    form action={"/battlesnakes/"(battlesnake_id)"/reactivate"} method="post" {
                        button type="submit" class="btn solid sm" { "Resume Matchmaking" }
                    }
                }
            }

            div class="stats" {
                div class="stat" {
                    div class="label" { "Games" }
                    div class="value" {
                        (stats.total_games)
                        small { (stats.wins) " won" }
                    }
                    div class="stat-detail" { "all modes" }
                }
                div class="stat" {
                    div class="label" { "Win Rate" }
                    @if stats.finished_games > 0 {
                        div class="value" { (format!("{:.1}%", stats.win_rate)) }
                    } @else {
                        div class="value" { "—" }
                    }
                }
                div class="stat" {
                    div class="label" { "Avg. Placement" }
                    @if stats.placement_count > 0 {
                        div class="value" { (format!("{:.1}", stats.average_placement)) }
                    } @else {
                        div class="value" { "—" }
                    }
                    @if stats.finished_games > 0 {
                        div class="stat-detail" title="Finishes by placement" {
                            span { "🥇 " (stats.wins) }
                            span { "🤝 " (stats.draws) }
                            span { "🥈 " (stats.second_places) }
                            span { "🥉 " (stats.third_places) }
                            span { "4th " (stats.fourth_places) }
                        }
                    }
                }
                div class="stat" {
                    div class="label" { "p95 Latency" }
                    @if let Some(p95) = overall_latency.p95_ms {
                        div class="value" { (format!("{p95:.0}ms")) }
                        div class="stat-detail" {
                            @if let Some(p50) = overall_latency.p50_ms {
                                span { "p50 " (format!("{p50:.0}ms")) }
                            }
                            @if overall_latency.timeouts > 0 {
                                span class="warn" { (overall_latency.timeouts) " timeouts" }
                            }
                        }
                    } @else {
                        div class="value" { "—" }
                    }
                }
            }

            section class="section" {
                h2 { "Move Latency" }
                (latency_chart(view.latency, crate::engine::MOVE_TIMEOUT_MS))
            }

            @if !view.leaderboard_entries.is_empty() {
                section class="section" {
                    h2 { "Leaderboards" }
                    div class="table-scroll" {
                        table class="data" {
                            thead {
                                tr {
                                    th { "Leaderboard" }
                                    th class="r" { "Rating" }
                                    th class="r" { "Games" }
                                    th class="r" { "W / D / L" }
                                    th class="r" { "Win %" }
                                    th class="r" { "Status" }
                                }
                            }
                            tbody {
                                @for entry in view.leaderboard_entries {
                                    tr {
                                        td {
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
                                        @let games_played = entry.games_played.unwrap_or(0);
                                        td class="r num" {
                                            @if let Some(score) = entry.public_score {
                                                (format!("{score:.1}"))
                                            } @else {
                                                "—"
                                            }
                                        }
                                        td class="r num" { (games_played) }
                                        td class="r num" {
                                            @if let Some(entry_id) = entry.leaderboard_entry_id {
                                                @let rec = view.ladder_records.get(&entry_id).copied().unwrap_or_default();
                                                (rec.wins()) " · " (rec.draws) " · " (rec.losses())
                                            } @else {
                                                "—"
                                            }
                                        }
                                        td class="r num" {
                                            @if games_played > 0 {
                                                (format!("{:.0}%", f64::from(entry.first_place_finishes.unwrap_or(0)) / f64::from(games_played) * 100.0))
                                            } @else {
                                                "—"
                                            }
                                        }
                                        td class="r" {
                                            @if entry.disabled_reason.as_deref() == Some(battlesnake::DISABLED_REASON_RETIRED) {
                                                span class="badge" { "Retired" }
                                            } @else if entry.disabled_at.is_some()
                                                && entry.disabled_reason.as_deref() == Some(leaderboard_registration::DISABLED_REASON_HEALTH)
                                            {
                                                span class="badge warn" title="Automatically paused: this snake is failing health checks on this leaderboard." { "Auto-paused" }
                                            } @else if entry.disabled_at.is_some() {
                                                span class="badge" { "Paused" }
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
            }

            section class="section" {
                h2 { "Game History" }
                @if stats.total_games > 0 && !view.leaderboard_entries.is_empty() {
                    nav class="filter-row" aria-label="Filter game history" {
                        @if view.history_filter == HistoryFilter::All {
                            span class="on" aria-current="true" { "All games" }
                        } @else {
                            a href={"/battlesnakes/"(battlesnake_id)"/profile"} { "All games" }
                        }
                        @for entry in view.leaderboard_entries {
                            @if view.history_filter == HistoryFilter::Leaderboard(entry.leaderboard_id) {
                                span class="on" aria-current="true" { (entry.leaderboard_name) }
                            } @else {
                                a href={"/battlesnakes/"(battlesnake_id)"/profile?leaderboard="(entry.leaderboard_id)} {
                                    (entry.leaderboard_name)
                                }
                            }
                        }
                        @if view.history_filter == HistoryFilter::NonLadder {
                            span class="on" aria-current="true" { "Non-ladder games" }
                        } @else {
                            a href={"/battlesnakes/"(battlesnake_id)"/profile?leaderboard=none"} { "Non-ladder games" }
                        }
                    }
                }
                @if view.history_total == 0 && view.history_filter != HistoryFilter::All {
                    @if view.history_filter == HistoryFilter::NonLadder {
                        p class="empty" { "No games outside leaderboards yet." }
                    } @else {
                        p class="empty" { "No games in this leaderboard yet." }
                    }
                } @else if stats.total_games == 0 {
                    p class="empty" { "No games played yet." }
                } @else {
                    div class="table-scroll" {
                        table class="data" {
                            thead {
                                tr {
                                    th { "Date" }
                                    th { "Game" }
                                    th class="r" { "Snakes" }
                                    th { "Placement" }
                                    th { "Winner" }
                                    th class="r" { "Replay" }
                                }
                            }
                            tbody {
                                @for entry in view.history {
                                    @let finished = entry.status == crate::models::game::GameStatus::Finished;
                                    tr {
                                        td class="when" {
                                            (crate::components::local_time::local_time(
                                                entry.created_at,
                                                crate::components::local_time::LocalTimeStyle::Split,
                                            ))
                                        }
                                        td {
                                            (entry.game_type.as_str())
                                            span class="sub" { (entry.board_size.as_str()) }
                                        }
                                        td class="r num" { (entry.snake_count) }
                                        td {
                                            @if let Some(placement) = entry.placement {
                                                (super::leaderboard::placement_badge(
                                                    placement,
                                                    entry.is_draw(),
                                                    entry.is_duel(),
                                                ))
                                            } @else if finished {
                                                span class="badge" { "—" }
                                            } @else {
                                                span class="badge warn" { "Live" }
                                            }
                                        }
                                        td {
                                            @if let Some(winner) = &entry.winner_name {
                                                (winner)
                                            } @else if finished {
                                                span class="sub" { "No winner" }
                                            } @else {
                                                span class="sub" { "In progress" }
                                            }
                                        }
                                        td class="r" {
                                            a href={"/games/"(entry.game_id)} class="btn sm" {
                                                @if finished { "Watch" } @else { "Live" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                @if view.total_pages > 1 {
                    div class="pager" {
                        @if view.page > 0 {
                            a href=(profile_history_href(
                                battlesnake_id,
                                view.page - 1,
                                view.history_filter
                            )) { "‹ Prev" }
                        }
                        span class="cur" { "Page " (view.page + 1) " of " (view.total_pages) }
                        @if view.page + 1 < view.total_pages {
                            a href=(profile_history_href(
                                battlesnake_id,
                                view.page + 1,
                                view.history_filter
                            )) { "Next ›" }
                        }
                        @if !view.history.is_empty() {
                            span class="spacer" {}
                            span { "Showing " (view.page * PROFILE_HISTORY_PER_PAGE + 1) "–"
                                (view.page * PROFILE_HISTORY_PER_PAGE + view.history.len() as i64)
                                " of " (view.history_total) " games" }
                        }
                    }
                }
            }
        }
    }
}

// View a battlesnake's profile with game history and stats.
// Public to everyone: visibility only controls whether a snake can be
// matchmade against, not who can see it.
pub async fn view_battlesnake_profile(
    State(state): State<AppState>,
    OptionalUser(user): OptionalUser,
    UuidPath(battlesnake_id): UuidPath,
    Query(params): Query<ProfilePagination>,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let Some(snake) = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get battlesnake")?
    else {
        return Ok(
            crate::routes::render_missing_snake(&state.db, battlesnake_id, page_factory).await?,
        );
    };

    let viewer = match user.as_ref() {
        None => ProfileViewer::Anonymous,
        Some(u) if u.user_id == snake.user_id => ProfileViewer::Owner,
        Some(_) => ProfileViewer::Visitor,
    };

    let owner = get_user_by_id(&state.db, snake.user_id)
        .await
        .wrap_err("Failed to get owner user")?;

    // Private ladders are unlisted: only their members (and admins) see them.
    // Fetched before the history block: the DEV-3074 filter both renders
    // from this list and validates `?leaderboard=` against it.
    let leaderboard_entries =
        leaderboard::get_entries_for_battlesnake(&state.db, battlesnake_id, user.as_ref())
            .await
            .wrap_err("Failed to get leaderboard entries")?;

    // Only query visible entries, skipping registrations without an active entry.
    let entry_ids: Vec<_> = leaderboard_entries
        .iter()
        .filter_map(|e| e.leaderboard_entry_id)
        .collect();
    let ladder_records = if entry_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        leaderboard::get_entry_records(&state.db, &entry_ids)
            .await
            .wrap_err("Failed to get ladder records")?
    };

    let stats = game_battlesnake::get_game_stats_for_battlesnake(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get game stats")?;

    // DEV-3027/DEV-3074: `?leaderboard=<id|none>` filters Game History.
    // Only leaderboards the viewer can see this snake on are honored;
    // "none" selects the snake's non-ladder (direct-participant) games;
    // anything else (unknown, unrelated, private, or garbage) is the empty
    // state, never an error.
    let history_filter = match params.leaderboard.as_deref() {
        None => HistoryFilter::All,
        Some("none") => HistoryFilter::NonLadder,
        Some(raw) => match Uuid::parse_str(raw) {
            Ok(id) if leaderboard_entries.iter().any(|e| e.leaderboard_id == id) => {
                HistoryFilter::Leaderboard(id)
            }
            _ => HistoryFilter::Invalid,
        },
    };

    let (page, total_pages, history_total, history) = match history_filter {
        HistoryFilter::Leaderboard(leaderboard_id) => {
            let total = game_battlesnake::count_game_history_for_battlesnake_in_leaderboard(
                &state.db,
                battlesnake_id,
                leaderboard_id,
            )
            .await
            .wrap_err("Failed to count filtered game history")?;
            let (page, total_pages) = resolve_page(params.page, total, PROFILE_HISTORY_PER_PAGE);
            let history = game_battlesnake::get_game_history_for_battlesnake_in_leaderboard(
                &state.db,
                battlesnake_id,
                leaderboard_id,
                PROFILE_HISTORY_PER_PAGE,
                page * PROFILE_HISTORY_PER_PAGE,
            )
            .await
            .wrap_err("Failed to get filtered game history")?;
            (page, total_pages, total, history)
        }
        HistoryFilter::NonLadder => {
            let total = game_battlesnake::count_game_history_for_battlesnake_non_ladder(
                &state.db,
                battlesnake_id,
            )
            .await
            .wrap_err("Failed to count non-ladder game history")?;
            let (page, total_pages) = resolve_page(params.page, total, PROFILE_HISTORY_PER_PAGE);
            let history = game_battlesnake::get_game_history_for_battlesnake_non_ladder(
                &state.db,
                battlesnake_id,
                PROFILE_HISTORY_PER_PAGE,
                page * PROFILE_HISTORY_PER_PAGE,
            )
            .await
            .wrap_err("Failed to get non-ladder game history")?;
            (page, total_pages, total, history)
        }
        HistoryFilter::Invalid => (0, 1, 0, Vec::new()),
        HistoryFilter::All => {
            let (page, total_pages) =
                resolve_page(params.page, stats.total_games, PROFILE_HISTORY_PER_PAGE);
            let history = game_battlesnake::get_game_history_for_battlesnake(
                &state.db,
                battlesnake_id,
                PROFILE_HISTORY_PER_PAGE,
                page * PROFILE_HISTORY_PER_PAGE,
            )
            .await
            .wrap_err("Failed to get game history")?;
            (page, total_pages, stats.total_games, history)
        }
    };

    // Health-sweeper pauses, for the owner-facing deactivation banner
    let health_paused = leaderboard_registration::health_paused_leagues(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get health-paused entries")?;

    // Curated language/platform tags, recent latency, the hosting badge and
    // the owner's AWS move banner — independent fetches, waited on together.
    let (snake_tags, recent_latency, host, moving) = tokio::try_join!(
        tag::get_tags_for_battlesnake(&state.db, battlesnake_id),
        snake_latency::get_recent_latency_for_battlesnake(
            &state.db,
            battlesnake_id,
            snake_latency::RECENT_GAMES_LIMIT,
        ),
        oauth::hosting_client_for_snake(&state.db, battlesnake_id),
        async {
            if viewer != ProfileViewer::Owner {
                return Ok(None);
            }
            let snakes =
                moving_snakes(&state.db, &state.config.engine_proxy, snake.user_id).await?;
            Ok(snakes
                .into_iter()
                .find(|moving| moving.battlesnake_id == battlesnake_id))
        },
    )
    .wrap_err("Failed to load snake profile data")?;

    let (owner_login, owner_name) = owner.as_ref().map_or_else(
        || ("Unknown User".to_string(), "Unknown User".to_string()),
        |o| (o.username.clone(), o.public_name().to_string()),
    );
    let social_alt = format!("{}, a Battlesnake by {owner_name}", snake.name);
    let description = format!(
        "{}, a Battlesnake by {owner_name}: {} {} played on Battlesnake.",
        snake.name,
        crate::routes::game::view::comma_separate(stats.total_games),
        if stats.total_games == 1 {
            "game"
        } else {
            "games"
        },
    );
    let owner_pronouns = owner
        .as_ref()
        .map(|o| o.pronouns.clone())
        .unwrap_or_default();

    let content = render_battlesnake_profile(&ProfileView {
        snake: &snake,
        owner_login: &owner_login,
        owner_name: &owner_name,
        owner_avatar_url: owner.as_ref().and_then(|o| o.avatar_url.as_deref()),
        owner_exists: owner.is_some(),
        owner_pronouns: &owner_pronouns,
        viewer,
        history: &history,
        stats: &stats,
        page,
        total_pages,
        history_filter,
        history_total,
        ladder_records: &ladder_records,
        leaderboard_entries: &leaderboard_entries,
        health_paused: &health_paused,
        moving: moving.as_ref(),
        tags: &snake_tags,
        latency: &recent_latency,
        host,
        challenges: crate::customizations::challenges::production_registry(),
        now: chrono::Utc::now(),
    });

    // The page shell renders the flash; don't render it again in the body.
    let flash = page_factory.flash.clone();
    Ok(page_factory
        .create_page_with_flash(
            format!("Battlesnake: {}", snake.name),
            Box::new(content),
            flash,
        )
        .with_description(description)
        .with_social_image(
            crate::routes::og::snake_card_path(battlesnake_id),
            social_alt,
        )
        .into_response())
}

/// The snake, if this user owns it: 404 if it doesn't exist, 403 if it is
/// someone else's. Guards everything that calls a snake on demand.
async fn load_owned_snake(
    state: &AppState,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> ServerResult<battlesnake::Battlesnake, StatusCode> {
    let snake = battlesnake::get_battlesnake_by_id(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to get battlesnake")?
        .ok_or_else(|| "Battlesnake not found".to_string())
        .with_status(StatusCode::NOT_FOUND)?;
    if snake.user_id != user_id {
        return Err("You don't have permission to test this battlesnake".to_string())
            .with_status(StatusCode::FORBIDDEN);
    }
    Ok(snake)
}

/// Send the owner to the snake's profile with a message.
async fn flash_on_profile(
    state: &AppState,
    session_id: Uuid,
    battlesnake_id: Uuid,
    message: String,
    kind: &str,
) -> ServerResult<Redirect, StatusCode> {
    session::set_flash_message(&state.db, session_id, message, kind)
        .await
        .wrap_err("Failed to set flash message")?;
    Ok(Redirect::to(&format!(
        "/battlesnakes/{battlesnake_id}/profile"
    )))
}

// Start an on-demand health check against a battlesnake's URL (BS-015).
//
// Owner-only: the snake URL may be publicly visible, but the test makes the
// server poke the user's infrastructure on demand, so only the owner can
// trigger it. Plays one test game per active public leaderboard (enrolled or
// not) plus each private one the snake is on, shaped like that leaderboard's
// matches, so owners see exactly where their snake would break. Starts a
// background run (or attaches to the one already in flight — one active run
// per snake) and redirects to its results page, which fills in as each unit
// finishes; calls run one at a time so a shared host never sees overlap
// (DEV-3304). Starts nothing while a region comparison is going.
pub async fn test_battlesnake(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let snake = load_owned_snake(&state, battlesnake_id, user.user_id).await?;

    match snake_test_run::start_or_attach(&state, battlesnake_id, user.user_id)
        .await
        .wrap_err("Failed to start snake test run")?
    {
        StartOutcome::Run(run_id) => Ok(Redirect::to(&format!(
            "/battlesnakes/{battlesnake_id}/test/{run_id}"
        ))),
        StartOutcome::OtherRunInProgress => {
            let message = format!(
                "A region comparison is in progress for {}. Wait for it to finish, then run Test Snake.",
                snake.name
            );
            flash_on_profile(
                &state,
                session.session_id,
                battlesnake_id,
                message,
                session::FLASH_TYPE_WARNING,
            )
            .await
        }
    }
}

/// Live-refresh cadence for an in-progress test run page.
const TEST_RUN_REFRESH_INTERVAL_MS: u64 = 2_000;
const TEST_RUN_REFRESH_MAX_TICKS: u32 = 90;

// GET /battlesnakes/{id}/test/{run_id}: the run's results page. Owner-only on
// every read — the unguessable run id is never the only guard.
pub async fn view_test_run(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    UuidPath2(battlesnake_id, run_id): UuidPath2,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let snake = load_owned_snake(&state, battlesnake_id, user.user_id).await?;

    let view = crate::snake_test_run::load_run(&state.db, battlesnake_id, run_id)
        .await
        .wrap_err("Failed to load test run")?
        .ok_or_else(|| "Test run not found".to_string())
        .with_status(StatusCode::NOT_FOUND)?;

    Ok(page_factory.create_page(
        format!("Test Results: {}", snake.name),
        Box::new(render_test_run(&snake, view)),
    ))
}

fn render_test_run(snake: &battlesnake::Battlesnake, view: snake_test_run::TestRunView) -> Markup {
    let battlesnake_id = snake.battlesnake_id;
    let game_timeout_ms = crate::engine::MOVE_TIMEOUT_MS;
    let status = view.status;
    let complete = view.is_complete();
    let refresh_key = format!("snake-test:{}:{}", status.as_str(), view.call_count());
    let tested_url = view.tested_url;
    let tested_region = view.tested_region;
    let stale = snake.url != tested_url || snake.engine_region != tested_region;

    let body = match (status, view.identity) {
        (TestRunStatus::Finished, Some(identity)) if complete => {
            let report = snake_health::HealthCheckReport {
                identity,
                games: view
                    .games
                    .into_iter()
                    .map(|g| snake_health::GameCheck {
                        spec: g.spec,
                        calls: g.calls,
                    })
                    .collect(),
                game_timeout_ms,
            };
            html! {
                (test_summary_banner(&report))
                (test_results_table(std::slice::from_ref(&report.identity), game_timeout_ms))
                @for game in &report.games {
                    h2 { (game.spec.label) }
                    p class="text-muted" { (game.spec.describe()) }
                    (test_results_table(&game.calls, game_timeout_ms))
                }
                p class="text-muted" {
                    "Each test call was allowed "
                    (snake_health::HEALTH_CHECK_TIMEOUT.as_secs())
                    " seconds so you can see slow answers, but real games only allow "
                    (game_timeout_ms)
                    " ms per move — a slower move counts as a failure."
                }
            }
        }
        (status, identity) => {
            let running = status == TestRunStatus::Running;
            html! {
                @if running {
                    div class="alert alert-info" {
                        p { "Test in progress — results appear below as each unit finishes. This page refreshes automatically." }
                    }
                    (live_page_refresh(&LiveRefreshConfig {
                        interval_ms: TEST_RUN_REFRESH_INTERVAL_MS,
                        max_ticks: TEST_RUN_REFRESH_MAX_TICKS,
                        state_key: &refresh_key,
                    }))
                } @else if status == TestRunStatus::Error {
                    div class="alert alert-danger" {
                        p { "The test didn't finish (an arena-side error). Run the test again." }
                    }
                } @else {
                    div class="alert alert-danger" {
                        p { "The test didn't finish — results are incomplete. Run the test again." }
                    }
                }
                @if let Some(identity) = &identity {
                    (test_results_table(std::slice::from_ref(identity), game_timeout_ms))
                } @else if running {
                    p class="text-muted" { "Checking…" }
                }
                @for game in &view.games {
                    @if !game.calls.is_empty() || running {
                        h2 { (game.spec.label) }
                        p class="text-muted" { (game.spec.describe()) }
                        @if game.calls.is_empty() {
                            p class="text-muted" { "Waiting for results…" }
                        } @else {
                            (test_results_table(&game.calls, game_timeout_ms))
                        }
                    }
                }
            }
        }
    };

    html! {
        div class="container" {
            h1 { "Test Results: " (snake.name) }
            p {
                "Played a short game against "
                a href=(tested_url) target="_blank" { (tested_url) }
                " for each leaderboard, one call at a time, shaped like its matches (same mode, board size and number of snakes). "
                "The other snakes turn into their own necks on turn 1, so your snake wins and gets a real "
                code { "/end" } "."
            }
            @if stale {
                div class="alert alert-warning" {
                    p { "Recorded target: " (tested_url) " (" (tested_region.label()) ")" }
                    p { "Current target: " (snake.url) " (" (snake.engine_region.label()) ")" }
                    p { "The target has changed. Run the test again." }
                }
            }

            (body)

            div class="mt-4" {
                form action={"/battlesnakes/"(battlesnake_id)"/test"} method="post" class="inline" style="display: inline;" {
                    button type="submit" class="btn btn-primary" { "Run Test Again" }
                }
                a href={"/battlesnakes/"(battlesnake_id)"/profile"} class="btn btn-secondary ms-2" { "Back to Profile" }
            }
        }
    }
}

/// GET /battlesnakes/{id}/regions: the snake's latest region comparison
/// (DEV-3693). Starts nothing.
pub async fn view_region_run(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    UuidPath(battlesnake_id): UuidPath,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let snake = load_owned_snake(&state, battlesnake_id, user.user_id).await?;
    let view = snake_region_run::load_latest(&state.db, battlesnake_id)
        .await
        .wrap_err("Failed to load region comparison")?;
    Ok(page_factory.create_page(
        format!("Compare Regions: {}", snake.name),
        Box::new(render_region_run(&snake, view.as_ref())),
    ))
}

/// POST /battlesnakes/{id}/regions: start a comparison, or open the one
/// already going.
pub async fn compare_regions(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let snake = load_owned_snake(&state, battlesnake_id, user.user_id).await?;
    match snake_region_run::start(&state, battlesnake_id, user.user_id)
        .await
        .wrap_err("Failed to start region comparison")?
    {
        StartOutcome::Run(_) => Ok(Redirect::to(&format!(
            "/battlesnakes/{battlesnake_id}/regions"
        ))),
        StartOutcome::OtherRunInProgress => {
            let message = format!(
                "A Test Snake run is in progress for {}. Wait for it to finish, then compare regions.",
                snake.name
            );
            flash_on_profile(
                &state,
                session.session_id,
                battlesnake_id,
                message,
                session::FLASH_TYPE_WARNING,
            )
            .await
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct SwitchRegionForm {
    #[serde(default)]
    region: String,
}

/// POST /battlesnakes/{id}/regions/switch: move the snake to the region its
/// latest comparison recommends.
pub async fn switch_battlesnake_region(
    State(state): State<AppState>,
    CurrentUserWithSession { user, session }: CurrentUserWithSession,
    Path(battlesnake_id): Path<Uuid>,
    axum::Form(form): axum::Form<SwitchRegionForm>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    load_owned_snake(&state, battlesnake_id, user.user_id).await?;
    let (message, kind) = match snake_region_run::switch_region(
        &state.db,
        battlesnake_id,
        user.user_id,
        form.region.parse().ok(),
    )
    .await
    .wrap_err("Failed to switch engine region")?
    {
        RegionSwitch::Switched { name, region } => (
            format!(
                "New games now call {name} from {}. Games already running stay where they started.",
                region.label()
            ),
            session::FLASH_TYPE_SUCCESS,
        ),
        RegionSwitch::NotRecommended { name } => (
            format!(
                "Nothing was changed: that recommendation for {name} is no longer current. Compare regions again."
            ),
            session::FLASH_TYPE_ERROR,
        ),
        RegionSwitch::NotFound => {
            return Err(
                "Battlesnake not found or you don't have permission to switch it".to_string(),
            )
            .with_status(StatusCode::FORBIDDEN);
        }
    };
    flash_on_profile(&state, session.session_id, battlesnake_id, message, kind).await
}

/// A box that stays on the page, in the flash message's colours.
fn region_notice(content: &Markup) -> Markup {
    html! {
        div role="status" style="margin: 16px 0; background: var(--pink-wash); border: 1px solid var(--pink); color: var(--ink); padding: 12px 16px; border-radius: 12px;" {
            (content)
        }
    }
}

fn compare_regions_form(battlesnake_id: Uuid, label: &str) -> Markup {
    html! {
        form action={"/battlesnakes/"(battlesnake_id)"/regions"} method="post" style="display: inline;" {
            button type="submit" class="btn" { (label) }
        }
    }
}

fn render_region_run(snake: &battlesnake::Battlesnake, view: Option<&RegionRunView>) -> Markup {
    let battlesnake_id = snake.battlesnake_id;
    // `None` while there is a run to wait for.
    let start_label = match view {
        Some(view) if is_stale(snake, view) => Some("Compare regions"),
        Some(view) => match view.status {
            TestRunStatus::Running => None,
            TestRunStatus::Finished => Some("Compare again"),
            TestRunStatus::Error => Some("Compare regions"),
        },
        None => Some("Compare regions"),
    };
    html! {
        div class="container" {
            h1 { "Compare Regions: " (snake.name) }
            @if let Some(view) = view {
                (region_run_body(snake, view))
            } @else {
                p {
                    "We send the same board to " (snake.name)
                    " from each engine region, one call at a time, to find the region where it answers fastest."
                }
            }
            div class="region-actions" {
                @if let Some(label) = start_label {
                    (compare_regions_form(battlesnake_id, label))
                }
                a href={"/battlesnakes/"(battlesnake_id)"/profile"} class="btn" { "Back to Profile" }
            }
        }
    }
}

/// The snake isn't the one that was compared anymore.
fn is_stale(snake: &battlesnake::Battlesnake, view: &RegionRunView) -> bool {
    snake.url != view.tested_url || snake.engine_region != view.tested_region
}

fn region_run_body(snake: &battlesnake::Battlesnake, view: &RegionRunView) -> Markup {
    let current = view.tested_region;
    let running = view.status == TestRunStatus::Running;
    let stale = is_stale(snake, view);
    let finished = view.status == TestRunStatus::Finished && !stale;
    let best = finished
        .then(|| snake_region_run::best(&view.results, current))
        .flatten();
    // The call count restarts the script's tick budget on every new call.
    let refresh_key = format!(
        "snake-regions:{}:{}:{}",
        view.run_id,
        view.status.as_str(),
        view.call_count
    );

    html! {
        @if stale {
            (region_notice(&html! {
                p { (snake.name) "'s URL or region has changed since this comparison. Run a new one." }
            }))
        } @else if running {
            (region_notice(&html! {
                p { "Comparison in progress. Results appear below as they come in, and this page refreshes automatically." }
            }))
        } @else if finished {
            (region_notice(&region_verdict(
                snake,
                current,
                snake_region_run::verdict(&view.results, current),
            )))
        } @else {
            (region_notice(&html! {
                p { "The comparison didn't finish because of an error on our side. Run it again." }
            }))
        }
        @if running {
            (live_page_refresh(&LiveRefreshConfig {
                interval_ms: TEST_RUN_REFRESH_INTERVAL_MS,
                max_ticks: TEST_RUN_REFRESH_MAX_TICKS,
                state_key: &refresh_key,
            }))
        }
        table class="data region-results" {
            thead {
                tr {
                    th { "Region" }
                    th class="r" { "Typical" }
                    th class="r" { "Slowest" }
                    th class="r" { "Good moves" }
                }
            }
            tbody {
                @for (region, outcome) in &view.results {
                    tr {
                        td {
                            (region.label())
                            div class="region-badges" {
                                @if !stale && *region == current {
                                    span class="badge" { "Current" }
                                }
                                @if best == Some(*region) {
                                    span class="badge ok" { "Best" }
                                }
                                @if !running && matches!(outcome, RegionOutcome::Partial { .. }) {
                                    span class="badge warn" { "Not fully measured" }
                                }
                            }
                        }
                        (region_result_cells(outcome))
                    }
                }
            }
        }
        p class="text-muted" {
            "We sent the same board from each region, one call at a time. The time includes your snake's own thinking, so look at the difference between regions. Games allow "
            (crate::engine::MOVE_TIMEOUT_MS) " ms per move."
        }
    }
}

/// What a finished comparison means for the owner, with the button to act on
/// it.
fn region_verdict(
    snake: &battlesnake::Battlesnake,
    current: EngineRegion,
    verdict: Verdict,
) -> Markup {
    let battlesnake_id = snake.battlesnake_id;
    let name = &snake.name;
    html! {
        @match verdict {
            Verdict::Switch { to, to_ms, current_ms } => {
                p {
                    (to.label()) " is the best region for " (name) ": about " (to_ms) " ms per move"
                    @if let Some(current_ms) = current_ms {
                        ", against " (current_ms) " ms in " (current.label()) ", where it plays now."
                    } @else {
                        ". It gave no valid answer in " (current.label()) ", where it plays now."
                    }
                }
                form action={"/battlesnakes/"(battlesnake_id)"/regions/switch"} method="post" style="margin-top: 12px;" {
                    input type="hidden" name="region" value=(to.as_str());
                    button type="submit" class="btn solid" { "Switch to " (to.label()) }
                }
            }
            Verdict::CurrentIsFine => p { (name) " is already in a good region." },
            Verdict::NoValidMove => {
                p { "None of our regions got a valid move from " (name) ". Run Test Snake to see what's wrong." }
                form action={"/battlesnakes/"(battlesnake_id)"/test"} method="post" style="margin-top: 12px;" {
                    button type="submit" class="btn solid" { "Test Snake" }
                }
            }
            Verdict::CurrentNotMeasured => p {
                "We couldn't fully measure " (current.label()) ", so we can't compare. Try again in a few minutes."
            },
            Verdict::OthersNotMeasured => p {
                "We couldn't fully measure every region, so we can't compare. Try again in a few minutes."
            },
        }
    }
}

/// The last three cells of a region's row.
fn region_result_cells(outcome: &RegionOutcome) -> Markup {
    let time = |ms: Option<u64>| ms.map_or_else(|| "—".to_string(), |ms| format!("{ms} ms"));
    let measured = |typical_ms, slowest_ms, good: usize, counted: usize| {
        html! {
            td class="r num" { (time(typical_ms)) }
            td class="r num" { (time(slowest_ms)) }
            td class="r num" { (good) " of " (counted) }
        }
    };
    match outcome {
        RegionOutcome::Measured {
            good,
            typical_ms,
            slowest_ms,
        } => measured(
            *typical_ms,
            *slowest_ms,
            *good,
            snake_region_run::COUNTED_MOVES,
        ),
        RegionOutcome::Partial {
            counted,
            good,
            typical_ms,
            slowest_ms,
        } => measured(*typical_ms, *slowest_ms, *good, *counted),
        RegionOutcome::Failed { reason } => html! { td colspan="3" { "Failed: " (reason) } },
        RegionOutcome::Unavailable => html! {
            td colspan="3" { "Couldn't measure this region right now" }
        },
        RegionOutcome::Waiting => html! { td colspan="3" { "Waiting…" } },
    }
}

/// The pass / warn / fail / proxy-fault banner for a complete report.
fn test_summary_banner(report: &snake_health::HealthCheckReport) -> Markup {
    let failures = report.failure_count();
    let warnings = report.warning_count();
    let proxy_faults = report.proxy_fault_count();
    let total = report.calls().count();
    let failing_games: Vec<&str> = report
        .games
        .iter()
        .filter(|g| {
            g.calls
                .iter()
                .any(|c| c.status == snake_health::HealthCallStatus::SnakeFailure)
        })
        .map(|g| g.spec.label.as_str())
        .collect();

    html! {
        @if proxy_faults > 0 {
            div class="alert alert-warning" {
                p { (proxy_faults) " engine proxy calls failed. Snake health is unknown; try again shortly." }
            }
        } @else if failures > 0 {
            div class="alert alert-danger" {
                p {
                    (failures) " of " (total) " checks failed — real games would break on: "
                    @if failing_games.is_empty() {
                        "every leaderboard"
                    } @else {
                        (failing_games.join(", "))
                    }
                    ". See details below."
                }
            }
        } @else if warnings > 0 {
            div class="alert alert-warning" {
                p {
                    "Games will run, but " (warnings) " of " (total)
                    " responses don't follow the Battlesnake API spec. See details below."
                }
            }
        } @else {
            div class="alert alert-success" {
                p { "All " (total) " checks passed. This snake looks ready to play on every leaderboard!" }
            }
        }
    }
}

fn test_results_table(calls: &[snake_health::HealthCheckCall], game_timeout_ms: i64) -> Markup {
    html! {
        table class="data test-results" {
            thead {
                tr {
                    th { "Call" }
                    th { "Result" }
                    th class="r" { "HTTP Status" }
                    th class="r" { "Latency" }
                }
            }
            tbody {
                @for call in calls {
                    // Details get their own full-width row so long errors and
                    // body excerpts stay readable on a phone.
                    tr class="call" {
                        td { code { (call.name) } }
                        td {
                            @match call.status {
                                snake_health::HealthCallStatus::Healthy => span class="badge ok" { "OK" },
                                snake_health::HealthCallStatus::Warning => span class="badge warn" { "Warning" },
                                snake_health::HealthCallStatus::ProxyFault => span class="badge warn" { "Proxy error" },
                                snake_health::HealthCallStatus::SnakeFailure => span class="badge warn" { "Failed" },
                            }
                        }
                        td class="r num" {
                            @if let Some(status) = call.http_status {
                                (status)
                            } @else {
                                "—"
                            }
                        }
                        td class="r num" {
                            @if let Some(latency) = call.latency_ms {
                                (latency) " ms"
                                @if i64::try_from(latency).is_ok_and(|l| l > game_timeout_ms) {
                                    " "
                                    span class="badge warn" { "over game budget" }
                                }
                            } @else {
                                "—"
                            }
                        }
                    }
                    tr class="call-details" {
                        td colspan="4" {
                            (call.summary)
                            @if let Some(excerpt) = &call.body_excerpt {
                                pre { (excerpt) }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod form_tests {
    use super::{
        BattlesnakeFormData, MAX_DRAFT_URL_CHARS, bounded_form_copy, parse_battlesnake_form,
    };
    use crate::models::{battlesnake, battlesnake::EngineRegion, battlesnake::Visibility, tag};
    use uuid::Uuid;

    #[test]
    fn bounded_form_copy_preserves_order_and_unicode_prefixes() {
        let name: String = (0..battlesnake::MAX_NAME_LEN + 10)
            .map(|i| char::from_u32(0x400 + i as u32).unwrap())
            .collect();
        let url: String = (0..2_100)
            .map(|i| char::from_u32(0x500 + i as u32).unwrap())
            .collect();
        let tag_ids: Vec<Uuid> = (0..25).map(|_| Uuid::new_v4()).collect();
        let form = BattlesnakeFormData {
            name: name.clone(),
            url: url.clone(),
            visibility: Visibility::Private,
            engine_region: EngineRegion::UsEast4,
            tag_ids: tag_ids.clone(),
        };

        let bounded = bounded_form_copy(&form);

        assert_eq!(bounded.name.chars().count(), battlesnake::MAX_NAME_LEN);
        assert_eq!(bounded.url.chars().count(), MAX_DRAFT_URL_CHARS);
        assert_eq!(bounded.tag_ids.len(), tag::MAX_TAGS_PER_SNAKE * 4);
        assert_eq!(
            bounded.name,
            name.chars()
                .take(battlesnake::MAX_NAME_LEN)
                .collect::<String>()
        );
        assert_eq!(
            bounded.url,
            url.chars().take(MAX_DRAFT_URL_CHARS).collect::<String>()
        );
        assert_eq!(bounded.tag_ids, tag_ids[..tag::MAX_TAGS_PER_SNAKE * 4]);
        assert_eq!(bounded.visibility, Visibility::Private);
        assert_eq!(bounded.engine_region, EngineRegion::UsEast4);
    }

    #[test]
    fn form_requires_a_valid_engine_region() {
        let base = b"name=Example&url=https%3A%2F%2Fexample.com&visibility=public";
        assert_eq!(
            parse_battlesnake_form(base).unwrap_err(),
            "Engine region is required"
        );
        let invalid =
            b"name=Example&url=https%3A%2F%2Fexample.com&visibility=public&engine_region=moon";
        assert_eq!(
            parse_battlesnake_form(invalid).unwrap_err(),
            "Invalid engine region: moon"
        );
        let valid = b"name=Example&url=https%3A%2F%2Fexample.com&visibility=public&engine_region=europe-west4";
        assert_eq!(
            parse_battlesnake_form(valid).unwrap().engine_region,
            EngineRegion::EuropeWest4
        );
    }

    #[test]
    fn old_pending_form_defaults_to_west() {
        let old =
            r#"{"name":"Example","url":"https://example.com","visibility":"public","tag_ids":[]}"#;
        let form: BattlesnakeFormData = serde_json::from_str(old).unwrap();
        assert_eq!(form.engine_region, EngineRegion::UsWest1);
    }
}

#[cfg(test)]
mod public_list_tests {
    use super::*;
    use battlesnake::PublicBattlesnakeListItem;

    fn item(name: &str, owner: &str) -> PublicBattlesnakeListItem {
        PublicBattlesnakeListItem {
            battlesnake_id: Uuid::nil(),
            name: name.to_string(),
            color: "#ff0000".to_string(),
            head: "alligator".to_owned(),
            tail: "bolt".to_owned(),
            owner_login: owner.to_string(),
            owner_name: owner.to_string(),
            retired_at: None,
        }
    }

    // Page-number clamping is covered by `routes::pagination`'s own tests;
    // this module only covers what the directory renders.

    #[test]
    fn empty_directory_renders_message_without_table_or_pager() {
        let html = render_public_battlesnake_list(&[], true, "", 0, 1, 0).into_string();

        assert!(html.contains("No public battlesnakes are available yet."));
        assert!(!html.contains("<table"));
        assert!(!html.contains("pager"));
    }

    #[test]
    fn raced_empty_page_keeps_pager_navigation() {
        let html = render_public_battlesnake_list(&[], true, "", 1, 2, 60).into_string();

        assert!(html.contains("No public battlesnakes remain on this page."));
        assert!(html.contains(r#"href="/snakes?page=0""#));
        // No row range to show when the batch came back empty.
        assert!(!html.contains("Showing"));
    }

    #[test]
    fn rows_link_to_snake_profile_and_owner() {
        let mut snake = item("Solid Snake", "kojima");
        snake.battlesnake_id = Uuid::from_u128(1);
        snake.owner_name = "Hideo Kojima".to_string();

        let html = render_public_battlesnake_list(&[snake], true, "", 0, 1, 1).into_string();

        assert!(html.contains(&format!(
            r#"href="/battlesnakes/{}/profile""#,
            Uuid::from_u128(1)
        )));
        assert!(html.contains(r#"<a href="/users/kojima">Hideo Kojima</a>"#));
        assert!(html.contains("Solid Snake"));
        assert!(html.contains("Showing 1–1 of 1 public snakes"));
    }

    #[test]
    fn authenticated_rows_post_a_challenge_form() {
        let mut snake = item("Challenger", "owner");
        snake.battlesnake_id = Uuid::from_u128(2);

        let html = render_public_battlesnake_list(&[snake], true, "", 0, 1, 1).into_string();

        assert!(html.contains(&format!(
            r#"action="/battlesnakes/{}/challenge" method="post""#,
            Uuid::from_u128(2)
        )));
        assert!(html.contains("Challenge"));
        assert!(!html.contains("Sign in to challenge"));
    }

    #[test]
    fn anonymous_rows_offer_a_sign_in_link() {
        let html =
            render_public_battlesnake_list(&[item("Challenger", "owner")], false, "", 0, 1, 1)
                .into_string();

        assert!(html.contains(r#"href="/login""#));
        assert!(html.contains("Sign in to challenge"));
        assert!(!html.contains("/challenge"));
    }

    #[test]
    fn retired_public_row_keeps_profile_but_hides_challenge() {
        let mut snake = item("Veteran", "owner");
        snake.retired_at = Some(chrono::Utc::now());
        let html = render_public_battlesnake_list(&[snake], true, "", 0, 1, 1).into_string();
        assert!(html.contains("Veteran"));
        assert!(html.contains("Retired"));
        assert!(!html.contains("/challenge"));
        assert!(!html.contains("Sign in to challenge"));
    }

    #[test]
    fn middle_page_renders_both_prev_and_next_links() {
        let html = render_public_battlesnake_list(&[item("Middle", "owner")], true, "", 1, 3, 120)
            .into_string();

        assert!(html.contains(r#"href="/snakes?page=0""#));
        assert!(html.contains(r#"href="/snakes?page=2""#));
        assert!(html.contains("Page 2 of 3"));
        assert!(html.contains("Showing 51–51 of 120 public snakes"));
    }

    async fn seed_public_snakes(pool: &PgPool, count: usize) -> cja::Result<Uuid> {
        let user = sqlx::query!(
            "INSERT INTO users (username)
             VALUES ('loader-owner')
             RETURNING user_id"
        )
        .fetch_one(pool)
        .await?;

        for i in 0..count {
            sqlx::query!(
                "INSERT INTO battlesnakes (user_id, name, url, visibility)
                 VALUES ($1, $2, 'http://localhost:8000', 'public')",
                user.user_id,
                format!("Loader Snake {i:03}")
            )
            .execute(pool)
            .await?;
        }

        Ok(user.user_id)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn loader_resolves_pages_against_public_snake_count(pool: PgPool) -> cja::Result<()> {
        let user_id = seed_public_snakes(&pool, 55).await?;
        sqlx::query!(
            "INSERT INTO battlesnakes (user_id, name, url, visibility)
             VALUES ($1, 'Loader Hidden', 'http://localhost:8000', 'private')",
            user_id
        )
        .execute(&pool)
        .await?;

        let second = load_public_battlesnake_page(&pool, Some(1), "").await?;
        assert_eq!(second.total, 55);
        assert_eq!((second.page, second.total_pages), (1, 2));
        let names: Vec<String> = second.snakes.iter().map(|s| s.name.clone()).collect();
        assert_eq!(
            names,
            (50..55)
                .map(|i| format!("Loader Snake {i:03}"))
                .collect::<Vec<_>>()
        );

        // Negative requests fall back to the first page.
        let negative = load_public_battlesnake_page(&pool, Some(-1), "").await?;
        assert_eq!(negative.page, 0);
        assert_eq!(negative.snakes.len(), 50);
        assert_eq!(negative.snakes[0].name, "Loader Snake 000");

        // Oversized requests land on the final page.
        let oversized = load_public_battlesnake_page(&pool, Some(9_999), "").await?;
        assert_eq!(oversized.page, 1);
        assert_eq!(oversized.snakes.len(), 5);

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn loader_handles_an_empty_directory(pool: PgPool) -> cja::Result<()> {
        let empty = load_public_battlesnake_page(&pool, Some(4), "").await?;

        assert_eq!(empty.total, 0);
        assert_eq!((empty.page, empty.total_pages), (0, 1));
        assert!(empty.snakes.is_empty());

        Ok(())
    }
}

#[cfg(test)]
mod deleted_snake_route_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::battlesnake::{self, DeleteBattlesnakeOutcome};
    use crate::state::AppState;

    fn app(pool: &PgPool) -> axum::Router {
        crate::routes::routes(AppState::test_from_pool(pool.clone()))
            .expect("asset router")
            .into_router()
    }

    async fn send(
        app: &axum::Router,
        method: Method,
        path: &str,
        token: Option<&str>,
    ) -> (StatusCode, String) {
        let mut builder = Request::builder().method(method).uri(path);
        if path.starts_with("/api/") {
            builder = builder.header(header::ORIGIN, "https://example.com");
        }
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn owner_with_snake(pool: &PgPool, github_id: i64, name: &str) -> (Uuid, Uuid) {
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ($1) RETURNING user_id",
        )
        .bind(format!("route-owner-{github_id}"))
        .fetch_one(pool)
        .await
        .unwrap();
        let snake_id: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'http://localhost:8000') RETURNING battlesnake_id",
        )
        .bind(user_id)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap();
        (user_id, snake_id)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_snake_pages_render_the_deleted_page(pool: PgPool) {
        let (owner, snake) = owner_with_snake(&pool, 9101, "Ghost Snake").await;
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('Route Test') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let entry_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
             VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2) RETURNING leaderboard_entry_id",
        )
        .bind(leaderboard_id)
        .bind(snake)
        .fetch_one(&pool)
        .await
        .unwrap();
        crate::routes::test_support::register_snake_entries(&pool, snake).await;
        assert_eq!(
            battlesnake::delete_battlesnake(&pool, snake, owner)
                .await
                .unwrap(),
            DeleteBattlesnakeOutcome::Deleted
        );
        let app = app(&pool);

        for path in [
            format!("/battlesnakes/{snake}/profile"),
            format!("/leaderboards/{leaderboard_id}/entries/{entry_id}"),
        ] {
            let (status, body) = send(&app, Method::GET, &path, None).await;
            assert_eq!(status, StatusCode::GONE, "{path}");
            assert!(body.contains("Ghost Snake"), "{path}");
            assert!(body.contains("deleted by its owner"), "{path}");
        }

        // A snake that never existed is still a plain 404.
        let (status, body) = send(
            &app,
            Method::GET,
            &format!("/battlesnakes/{}/profile", Uuid::new_v4()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("deleted by its owner"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn api_delete_refuses_active_tournaments_then_soft_deletes(pool: PgPool) {
        let (owner, snake) = owner_with_snake(&pool, 9201, "Api Snake").await;
        let token = crate::models::api_token::create_api_token(
            &pool,
            owner,
            "delete-test",
            crate::models::api_token::Permission::ALL.as_slice(),
            crate::models::api_token::SnakeAccess::All,
            &[],
        )
        .await
        .unwrap();
        let tournament_id: Uuid = sqlx::query_scalar(
            "INSERT INTO tournaments (name, user_id, status)
             VALUES ('Open', $1, 'registration') RETURNING tournament_id",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        crate::models::tournament::create_registration(&pool, tournament_id, snake, owner, 1)
            .await
            .unwrap();
        let app = app(&pool);
        let path = format!("/api/snakes/{snake}");

        let (status, _) = send(&app, Method::DELETE, &path, Some(&token.secret)).await;
        assert_eq!(status, StatusCode::CONFLICT);

        sqlx::query("UPDATE tournaments SET status = 'completed' WHERE tournament_id = $1")
            .bind(tournament_id)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _) = send(&app, Method::DELETE, &path, Some(&token.secret)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = send(&app, Method::GET, &path, Some(&token.secret)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(&app, Method::DELETE, &path, Some(&token.secret)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[cfg(test)]
mod profile_page_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use tower::ServiceExt as _;

    use super::*;
    use crate::routes::test_support::{
        create_user_session, session_user_id, signed_session_cookie,
    };

    struct Fixture {
        app: axum::Router,
        state: AppState,
        db: PgPool,
        owner_session: Uuid,
        visitor_session: Uuid,
        snake_id: Uuid,
    }

    impl Fixture {
        async fn new(db: PgPool, visibility: &str) -> Self {
            Self::with_state(AppState::test_from_pool(db), visibility).await
        }

        /// The owner's snake has a pin that keeps it off AWS for a week
        /// (DEV-3656).
        async fn moving(db: PgPool) -> Self {
            let mut state = AppState::test_from_pool(db);
            let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
            config.engine_proxy.token = Some("proxy-token".to_string());
            config.engine_proxy.us_east4_url = "https://gcp-proxy.invalid".to_string();
            config.engine_proxy.aws_us_east_1_url = Some("https://aws-proxy.invalid".to_string());
            let fx = Self::with_state(state, "public").await;
            sqlx::query(
                "UPDATE engine_proxy_backends SET weight = 100 - weight WHERE region = 'us-east4'",
            )
            .execute(&fx.db)
            .await
            .unwrap();
            fx.pin(fx.snake_id, "cloud-run-us-east4", Some(7)).await;
            fx
        }

        /// Move the snake to us-east4 and pin it afresh for `days`.
        async fn pin(&self, snake_id: Uuid, backend: &str, days: Option<i32>) {
            sqlx::query(
                "UPDATE battlesnakes SET engine_region = 'us-east4' WHERE battlesnake_id = $1",
            )
            .bind(snake_id)
            .execute(&self.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
                 VALUES ($1, $2, date_trunc('second', now()) + make_interval(days => $3))
                 ON CONFLICT (battlesnake_id) DO UPDATE
                 SET backend = EXCLUDED.backend, ends_at = EXCLUDED.ends_at, owner_on_aws = false",
            )
            .bind(snake_id)
            .bind(backend)
            .bind(days)
            .execute(&self.db)
            .await
            .unwrap();
        }

        /// The end of the snake's pin, as the pages show it.
        async fn move_date(&self, snake_id: Uuid) -> String {
            let ends_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
                "SELECT ends_at FROM engine_proxy_pins WHERE battlesnake_id = $1",
            )
            .bind(snake_id)
            .fetch_one(&self.db)
            .await
            .unwrap();
            let date = crate::components::local_time::local_time(
                ends_at,
                crate::components::local_time::LocalTimeStyle::Short,
            )
            .into_string();
            assert!(date.contains("data-local-time="), "{date}");
            date
        }

        async fn pin_row(&self) -> Option<String> {
            sqlx::query_scalar(
                "SELECT to_jsonb(p)::text FROM engine_proxy_pins p WHERE battlesnake_id = $1",
            )
            .bind(self.snake_id)
            .fetch_optional(&self.db)
            .await
            .unwrap()
        }

        async fn with_state(state: AppState, visibility: &str) -> Self {
            let db = state.db.clone();
            let app = crate::routes::routes(state.clone())
                .expect("asset router")
                .into_router();
            let owner_session = create_user_session(&db, 51001, false).await;
            let visitor_session = create_user_session(&db, 51002, false).await;
            let owner_id = session_user_id(&db, owner_session).await;
            let snake_id: Uuid = sqlx::query_scalar(
                "INSERT INTO battlesnakes (user_id, name, url, visibility)
                 VALUES ($1, 'Profile Snake', 'https://snake.example.com/api', $2)
                 RETURNING battlesnake_id",
            )
            .bind(owner_id)
            .bind(visibility)
            .fetch_one(&db)
            .await
            .unwrap();
            Self {
                app,
                state,
                db,
                owner_session,
                visitor_session,
                snake_id,
            }
        }

        async fn get(&self, session: Option<Uuid>) -> (StatusCode, String) {
            self.get_page(session, None).await
        }

        async fn get_page(&self, session: Option<Uuid>, page: Option<i64>) -> (StatusCode, String) {
            let uri = if let Some(page) = page {
                profile_history_href(self.snake_id, page, HistoryFilter::All)
            } else {
                format!("/battlesnakes/{}/profile", self.snake_id)
            };
            self.get_uri(session, &uri).await
        }

        async fn get_uri(&self, session: Option<Uuid>, uri: &str) -> (StatusCode, String) {
            let mut builder = Request::builder().uri(uri);
            if let Some(session_id) = session {
                builder = builder.header(
                    header::COOKIE,
                    format!(
                        "{}={}",
                        session::SESSION_COOKIE_NAME,
                        signed_session_cookie(&self.state, session_id)
                    ),
                );
            }
            let response = self
                .app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }

        async fn get_page_filtered(
            &self,
            session: Option<Uuid>,
            page: Option<i64>,
            leaderboard: Option<String>,
        ) -> (StatusCode, String) {
            let mut uri = format!("/battlesnakes/{}/profile", self.snake_id);
            let mut query: Vec<String> = Vec::new();
            if let Some(page) = page {
                query.push(format!("page={page}"));
            }
            if let Some(raw) = leaderboard {
                query.push(format!("leaderboard={raw}"));
            }
            if !query.is_empty() {
                uri.push('?');
                uri.push_str(&query.join("&"));
            }
            self.get_uri(session, &uri).await
        }

        /// DEV-3074 fixture: one entry on the first leaderboard, 60 games
        /// (ladder n=0..=57, direct n=58..=59), and 57 of them linked to that
        /// league via `leaderboard_games` (ladder n=0..=55 plus direct
        /// n=58). Returns `(entry_id, leaderboard_id, leaderboard_name)`.
        async fn seed_league_games(&self) -> (Uuid, Uuid, String) {
            let (entry_id, lb_id): (Uuid, Uuid) = sqlx::query_as(
                "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
                 SELECT leaderboard_id,
                        (SELECT season_id FROM leaderboard_seasons s
                         WHERE s.leaderboard_id = leaderboards.leaderboard_id),
                        $1
                 FROM leaderboards ORDER BY created_at LIMIT 1
                 RETURNING leaderboard_entry_id, leaderboard_id",
            )
            .bind(self.snake_id)
            .fetch_one(&self.db)
            .await
            .unwrap();
            let lb_name: String =
                sqlx::query_scalar("SELECT name FROM leaderboards WHERE leaderboard_id = $1")
                    .bind(lb_id)
                    .fetch_one(&self.db)
                    .await
                    .unwrap();
            crate::routes::test_support::register_snake_entries(&self.db, self.snake_id).await;
            sqlx::query(
                "INSERT INTO games (game_id, board_size, game_type, status, created_at)
                 SELECT md5('profile-filter-' || n)::uuid, '11x11', 'Standard', 'finished',
                        now() - n * interval '1 minute'
                 FROM generate_series(0, 59) n",
            )
            .execute(&self.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO game_battlesnakes
                     (game_id, battlesnake_id, leaderboard_entry_id, placement, created_at)
                 SELECT g.game_id, CASE WHEN n >= 58 THEN $1 ELSE NULL END,
                        CASE WHEN n < 58 THEN $2 ELSE NULL END, 2, g.created_at
                 FROM generate_series(0, 59) n
                 JOIN games g ON g.game_id = md5('profile-filter-' || n)::uuid",
            )
            .bind(self.snake_id)
            .bind(entry_id)
            .execute(&self.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id)
                 SELECT $1, md5('profile-filter-' || n)::uuid,
                        (SELECT season_id FROM leaderboard_seasons s
                         WHERE s.leaderboard_id = $1)
                 FROM generate_series(0, 59) n
                 WHERE n <= 55 OR n = 58",
            )
            .bind(lb_id)
            .execute(&self.db)
            .await
            .unwrap();
            (entry_id, lb_id, lb_name)
        }

        async fn post_response(&self, session: Uuid, action: &str) -> axum::response::Response {
            let request = Request::builder()
                .method(axum::http::Method::POST)
                .uri(format!("/battlesnakes/{}/{action}", self.snake_id))
                .header(
                    header::COOKIE,
                    format!(
                        "{}={}",
                        session::SESSION_COOKIE_NAME,
                        signed_session_cookie(&self.state, session)
                    ),
                )
                .body(Body::empty())
                .unwrap();
            self.app.clone().oneshot(request).await.unwrap()
        }

        async fn post(&self, session: Uuid, action: &str) -> (StatusCode, String) {
            let response = self.post_response(session, action).await;
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }

        /// GET the run-scoped Test Snake results page (DEV-3304).
        async fn get_test_run(&self, session: Uuid, run_id: Uuid) -> (StatusCode, String) {
            let request = Request::builder()
                .uri(format!("/battlesnakes/{}/test/{run_id}", self.snake_id))
                .header(
                    header::COOKIE,
                    format!(
                        "{}={}",
                        session::SESSION_COOKIE_NAME,
                        signed_session_cookie(&self.state, session)
                    ),
                )
                .body(Body::empty())
                .unwrap();
            let response = self.app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }

        async fn deactivate(&self) {
            sqlx::query(
                "INSERT INTO leaderboard_entries
                     (leaderboard_id, season_id, battlesnake_id, disabled_at, disabled_reason,
                      health_consecutive_failures, health_last_failure)
                 SELECT leaderboard_id,
                        (SELECT season_id FROM leaderboard_seasons s WHERE s.leaderboard_id = leaderboards.leaderboard_id),
                        $1, NOW(), 'health', 4, 'POST /move timed out'
                 FROM leaderboards ORDER BY created_at, leaderboard_id LIMIT 1",
            )
            .bind(self.snake_id)
            .execute(&self.db)
            .await
            .unwrap();
            crate::routes::test_support::register_snake_entries(&self.db, self.snake_id).await;
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retire_routes_enforce_owner_and_preserve_profile(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let path = format!("/battlesnakes/{}/profile", fx.snake_id);
        let before = fx.get(Some(fx.owner_session)).await.1;
        assert!(before.contains("class=\"snake-preview\" src=\"/media/avatars/head:"));
        assert!(!before.contains("class=\"snake-preview\" src=\"https://"));
        assert!(
            before.contains("Registrations in unopened tournaments will be withdrawn"),
            "{before}"
        );

        let visitor = fx.post_response(fx.visitor_session, "retire").await;
        assert_eq!(visitor.status(), StatusCode::FORBIDDEN);
        let retired_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT retired_at FROM battlesnakes WHERE battlesnake_id = $1")
                .bind(fx.snake_id)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert!(retired_at.is_none());

        let owner = fx.post_response(fx.owner_session, "retire").await;
        assert_eq!(owner.status(), StatusCode::SEE_OTHER);
        assert_eq!(owner.headers()[header::LOCATION], path);
        let retired_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT retired_at FROM battlesnakes WHERE battlesnake_id = $1")
                .bind(fx.snake_id)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert!(retired_at.is_some());
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(fx.owner_session)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert_eq!(flash, "Enjoy the retirement!");
        let (status, profile) = fx.get(Some(fx.visitor_session)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(profile.contains("Hung up its fangs on "), "{profile}");
        assert!(
            profile.contains(
                "Retired</strong> from competition, legacy intact: stats and ratings live on."
            ),
            "{profile}"
        );
        assert!(profile.contains("No games played yet."));
        assert!(!profile.contains(challenge_form(fx.snake_id).as_str()));

        let reactivate = fx.post_response(fx.owner_session, "reactivate").await;
        assert_eq!(reactivate.status(), StatusCode::SEE_OTHER);
        assert_eq!(reactivate.headers()[header::LOCATION], path);
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(fx.owner_session)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert_eq!(flash, "This battlesnake is retired — unretire it first.");

        let visitor = fx.post_response(fx.visitor_session, "unretire").await;
        assert_eq!(visitor.status(), StatusCode::FORBIDDEN);
        let restored = fx.post_response(fx.owner_session, "unretire").await;
        assert_eq!(restored.status(), StatusCode::SEE_OTHER);
        assert_eq!(restored.headers()[header::LOCATION], path);
        let retired_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT retired_at FROM battlesnakes WHERE battlesnake_id = $1")
                .bind(fx.snake_id)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert!(retired_at.is_none());
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(fx.owner_session)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert_eq!(flash, "Out of retirement and hungry 🐍");
    }

    /// POST a feature action on any snake as `session`.
    async fn post_snake_action(
        fx: &Fixture,
        session: Uuid,
        snake_id: Uuid,
        action: &str,
    ) -> axum::response::Response {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/battlesnakes/{snake_id}/{action}"))
            .header(
                header::COOKIE,
                format!(
                    "{}={}",
                    session::SESSION_COOKIE_NAME,
                    signed_session_cookie(&fx.state, session)
                ),
            )
            .body(Body::empty())
            .unwrap();
        fx.app.clone().oneshot(request).await.unwrap()
    }

    async fn owned_snake(db: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, $2, 'https://snake.example.com/api') RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
    }

    /// The stored flash as `(message, type)`.
    async fn stored_flash(db: &PgPool, session: Uuid) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT flash_message, flash_type FROM sessions WHERE session_id = $1")
            .bind(session)
            .fetch_one(db)
            .await
            .unwrap()
    }

    fn flash(message: &str, kind: &str) -> (Option<String>, Option<String>) {
        (Some(message.to_string()), Some(kind.to_string()))
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn feature_routes_enforce_owner_and_flash(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let owner = session_user_id(&fx.db, fx.owner_session).await;
        let visitor = session_user_id(&fx.db, fx.visitor_session).await;

        // The second post of each pair repeats a done action: same answer.
        for (action, message, featured) in [
            ("feature", "Featured on your profile.", true),
            ("feature", "Featured on your profile.", true),
            ("unfeature", "No longer featured on your profile.", false),
            ("unfeature", "No longer featured on your profile.", false),
        ] {
            sqlx::query("UPDATE sessions SET flash_message = NULL, flash_type = NULL")
                .execute(&fx.db)
                .await
                .unwrap();
            let response = fx.post_response(fx.owner_session, action).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{action}");
            assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
            assert_eq!(
                stored_flash(&fx.db, fx.owner_session).await,
                flash(message, session::FLASH_TYPE_SUCCESS)
            );
            let ids = battlesnake::get_featured_battlesnake_ids(&fx.db, owner)
                .await
                .unwrap();
            assert_eq!(ids.contains(&fx.snake_id), featured, "{action}");
        }

        // A visitor can't add the snake, nor take it off once it's featured.
        let refused = fx.post_response(fx.visitor_session, "feature").await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(
            battlesnake::get_featured_battlesnake_ids(&fx.db, owner)
                .await
                .unwrap()
                .is_empty()
        );
        fx.post_response(fx.owner_session, "feature").await;
        let refused = fx.post_response(fx.visitor_session, "unfeature").await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            battlesnake::get_featured_battlesnake_ids(&fx.db, owner)
                .await
                .unwrap(),
            [fx.snake_id]
        );

        // Someone else's, a missing and a deleted snake all look the same.
        let foreign = owned_snake(&fx.db, visitor, "Visitor Snake").await;
        let deleted = owned_snake(&fx.db, owner, "Deleted Snake").await;
        battlesnake::delete_battlesnake(&fx.db, deleted, owner)
            .await
            .unwrap();
        for action in ["feature", "unfeature"] {
            let mut answers = Vec::new();
            for snake_id in [foreign, Uuid::new_v4(), deleted] {
                let response = post_snake_action(&fx, fx.owner_session, snake_id, action).await;
                let status = response.status();
                assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                answers.push((status, body));
            }
            assert_eq!(answers[0], answers[1], "{action}");
            assert_eq!(answers[0], answers[2], "{action}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn fourth_feature_is_refused_and_the_list_shows_each_state(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let owner = session_user_id(&fx.db, fx.owner_session).await;
        let mut featured = vec![fx.snake_id];
        for name in ["List B", "List C"] {
            featured.push(owned_snake(&fx.db, owner, name).await);
        }
        let spare = owned_snake(&fx.db, owner, "List D").await;
        for snake_id in &featured {
            post_snake_action(&fx, fx.owner_session, *snake_id, "feature").await;
        }

        let response = post_snake_action(&fx, fx.owner_session, spare, "feature").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
        assert_eq!(
            stored_flash(&fx.db, fx.owner_session).await,
            flash(
                "You already feature 3 snakes. Unfeature one first.",
                session::FLASH_TYPE_ERROR
            )
        );
        assert_eq!(
            battlesnake::get_featured_battlesnake_ids(&fx.db, owner)
                .await
                .unwrap(),
            featured
        );

        let request = Request::builder()
            .uri("/battlesnakes")
            .header(
                header::COOKIE,
                format!(
                    "{}={}",
                    session::SESSION_COOKIE_NAME,
                    signed_session_cookie(&fx.state, fx.owner_session)
                ),
            )
            .body(Body::empty())
            .unwrap();
        let response = fx.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        // Shown once, by the page shell.
        assert_eq!(
            body.matches("You already feature 3 snakes. Unfeature one first.")
                .count(),
            1
        );
        let row = |snake_id: Uuid| {
            body.split("<tr>")
                .find(|row| row.contains(&format!("/battlesnakes/{snake_id}/profile")))
                .unwrap_or_else(|| panic!("no row for {snake_id}"))
        };
        for snake_id in featured {
            let row = row(snake_id);
            assert!(row.contains("featured-badge"), "{row}");
            assert!(row.contains("</svg>Unfeature</button>"), "{row}");
            assert!(row.contains(&format!("action=\"/battlesnakes/{snake_id}/unfeature\"")));
            assert!(!row.contains(&format!("action=\"/battlesnakes/{snake_id}/feature\"")));
        }
        let row = row(spare);
        assert!(!row.contains("featured-badge"), "{row}");
        assert!(row.contains("</svg>Feature</button>"), "{row}");
        assert!(row.contains(&format!("action=\"/battlesnakes/{spare}/feature\"")));
        assert!(!row.contains(&format!("action=\"/battlesnakes/{spare}/unfeature\"")));
    }

    // --- DEV-3656: the banner and the switch of a snake we keep off AWS ---

    const MOVING: &str = r#"class="form-error snake-moving""#;

    fn profile_uri(snake_id: Uuid) -> String {
        format!("/battlesnakes/{snake_id}/profile")
    }

    fn full_banner(name: &str, date: &str) -> [String; 4] {
        [
            format!("<strong>{name} is having trouble with our move to AWS</strong>"),
            format!(
                "We're moving the servers that call your snake from Google Cloud to AWS. When we called {name} from AWS, it had more errors or timeouts than usual, so we've kept it on Google Cloud for now. On {date} it moves to AWS too, even if the problem is still there."
            ),
            "We can't tell for sure what's wrong. If your snake is behind Cloudflare, its bot protection may be blocking or slowing down calls from AWS. For one other snake, turning off the Cloudflare proxy (DNS only) fixed it.".to_string(),
            format!(
                "To check a fix, run Test Snake, which already calls {name} from AWS. Then move its real games over. You can move it back any time before {date}."
            ),
        ]
    }

    /// The owner's three pages: status 200, the snake's name, and no banner.
    async fn assert_no_banner(fx: &Fixture, case: &str) {
        for uri in [
            "/".to_string(),
            "/battlesnakes".to_string(),
            profile_uri(fx.snake_id),
        ] {
            let (status, html) = fx.get_uri(Some(fx.owner_session), &uri).await;
            assert_eq!(status, StatusCode::OK, "{case}: {uri}");
            assert!(html.contains("Profile Snake"), "{case}: {uri}");
            assert!(!html.contains(MOVING), "{case}: {uri}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_owner_of_a_moving_snake_sees_the_banners(db: PgPool) {
        let fx = Fixture::moving(db).await;
        let date = fx.move_date(fx.snake_id).await;
        let link = format!(
            r#"<a href="{}">Profile Snake</a>"#,
            profile_uri(fx.snake_id)
        );
        let short = format!(
            "We're moving to AWS, and {link} is having trouble there. Please take a look before {date}."
        );

        let (status, profile) = fx.get(Some(fx.owner_session)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(profile.matches(MOVING).count(), 1);
        for text in full_banner("Profile Snake", &date) {
            assert!(profile.contains(&text), "profile lacks {text}");
        }
        assert!(profile.contains(&format!(
            r#"action="/battlesnakes/{}/move-to-aws""#,
            fx.snake_id
        )));
        assert!(profile.contains("Move Profile Snake to AWS now</button>"));
        assert!(!profile.contains("is on AWS now"));
        assert!(!profile.contains("move-to-google-cloud"));

        let mut pages = vec![profile];
        for uri in ["/", "/battlesnakes"] {
            let (status, html) = fx.get_uri(Some(fx.owner_session), uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(html.matches(MOVING).count(), 1, "{uri}");
            assert!(html.contains(&short), "{uri}");
            pages.push(html);
        }
        for html in pages {
            for secret in [
                "cloud-run-",
                "aws-us-east-1",
                "-proxy.invalid",
                "proxy-token",
            ] {
                assert!(!html.contains(secret), "{secret}");
            }
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn nobody_else_sees_the_banners(db: PgPool) {
        let fx = Fixture::moving(db).await;
        let admin = create_user_session(&fx.db, 51003, true).await;
        let profile = profile_uri(fx.snake_id);
        for (session, uri, expected) in [
            (Some(fx.visitor_session), profile.as_str(), "Profile Snake"),
            (Some(fx.visitor_session), "/", "Welcome, "),
            (
                Some(fx.visitor_session),
                "/battlesnakes",
                "Your Battlesnakes",
            ),
            (Some(admin), profile.as_str(), "Profile Snake"),
            (Some(admin), "/", "Welcome, "),
            (Some(admin), "/battlesnakes", "Your Battlesnakes"),
            (None, profile.as_str(), "Profile Snake"),
            (None, "/", "A game for programmers"),
        ] {
            let (status, html) = fx.get_uri(session, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(html.contains(expected), "{uri}");
            assert!(!html.contains("snake-moving"), "{uri}");
        }
        let (_, html) = fx.get_uri(None, "/battlesnakes").await;
        assert!(!html.contains("snake-moving"));
        // The banner is there to be seen.
        assert!(fx.get(Some(fx.owner_session)).await.1.contains(MOVING));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_snake_without_an_ending_pin_has_no_banner(db: PgPool) {
        let fx = Fixture::moving(db).await;
        for (case, backend, days) in [
            ("no end time", "cloud-run-us-east4", None),
            ("ended", "cloud-run-us-east4", Some(-1)),
            ("AWS pin", "aws-us-east-1", Some(7)),
            ("other region", "cloud-run-europe-west4", Some(7)),
        ] {
            fx.pin(fx.snake_id, backend, days).await;
            assert_no_banner(&fx, case).await;
        }
        fx.pin(fx.snake_id, "cloud-run-us-east4", Some(7)).await;
        assert!(fx.get(Some(fx.owner_session)).await.1.contains(MOVING));

        for (case, change, undo) in [
            (
                "retired",
                "UPDATE battlesnakes SET retired_at = now()",
                "UPDATE battlesnakes SET retired_at = NULL",
            ),
            (
                "weights on Cloud Run",
                "UPDATE engine_proxy_backends SET weight = 100 - weight WHERE region = 'us-east4'",
                "UPDATE engine_proxy_backends SET weight = 100 - weight WHERE region = 'us-east4'",
            ),
        ] {
            sqlx::query(change).execute(&fx.db).await.unwrap();
            assert_no_banner(&fx, case).await;
            sqlx::query(undo).execute(&fx.db).await.unwrap();
            assert!(fx.get(Some(fx.owner_session)).await.1.contains(MOVING));
        }

        sqlx::query("DELETE FROM engine_proxy_pins")
            .execute(&fx.db)
            .await
            .unwrap();
        assert_no_banner(&fx, "no pin").await;
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn several_moving_snakes_share_one_short_banner(db: PgPool) {
        let fx = Fixture::moving(db).await;
        let owner = session_user_id(&fx.db, fx.owner_session).await;
        let second = owned_snake(&fx.db, owner, "Second Snake").await;
        fx.pin(second, "cloud-run-us-east4", Some(3)).await;
        let item = |id: Uuid, name: &str, date: &str| {
            format!(
                r#"<li><a href="{}">{name}</a>: {date}</li>"#,
                profile_uri(id)
            )
        };
        let first_item = item(
            fx.snake_id,
            "Profile Snake",
            &fx.move_date(fx.snake_id).await,
        );
        let second_date = fx.move_date(second).await;
        let second_item = item(second, "Second Snake", &second_date);

        for uri in ["/", "/battlesnakes"] {
            let (_, html) = fx.get_uri(Some(fx.owner_session), uri).await;
            assert_eq!(html.matches(MOVING).count(), 1, "{uri}");
            assert!(html.contains("We're moving to AWS, and these snakes are having trouble there. Please take a look before the date next to each one:"), "{uri}");
            assert!(html.contains(&first_item), "{uri}");
            assert!(html.contains(&second_item), "{uri}");
        }
        for (id, own, other) in [
            (fx.snake_id, "Profile Snake", "Second Snake"),
            (second, "Second Snake", "Profile Snake"),
        ] {
            let (_, html) = fx.get_uri(Some(fx.owner_session), &profile_uri(id)).await;
            assert_eq!(html.matches(MOVING).count(), 1);
            assert!(html.contains(&format!("{own} is having trouble with our move")));
            assert!(!html.contains(&format!("{other} is having trouble with our move")));
        }

        // Once the first is on AWS, only the second still needs a look.
        fx.post(fx.owner_session, "move-to-aws").await;
        for uri in ["/", "/battlesnakes"] {
            let (_, html) = fx.get_uri(Some(fx.owner_session), uri).await;
            assert_eq!(html.matches(MOVING).count(), 1, "{uri}");
            assert!(
                html.contains(&format!(
                    r#"We're moving to AWS, and <a href="{}">Second Snake</a> is having trouble there. Please take a look before {second_date}."#,
                    profile_uri(second)
                )),
                "{uri}"
            );
            assert!(!html.contains("these snakes are having trouble"), "{uri}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_moving_snake_can_also_be_paused(db: PgPool) {
        let fx = Fixture::moving(db).await;
        fx.deactivate().await;
        let (_, html) = fx.get(Some(fx.owner_session)).await;
        assert_eq!(html.matches(MOVING).count(), 1);
        assert!(html.contains("Paused from leaderboard matchmaking."));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn the_owner_can_move_the_snake_to_aws_and_back(db: PgPool) {
        let fx = Fixture::moving(db).await;
        let date = fx.move_date(fx.snake_id).await;

        let response = fx.post_response(fx.owner_session, "move-to-aws").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            profile_uri(fx.snake_id)
        );
        assert_eq!(
            stored_flash(&fx.db, fx.owner_session).await,
            flash(
                "New games now call Profile Snake from AWS.",
                session::FLASH_TYPE_SUCCESS
            )
        );
        let (_, html) = fx.get(Some(fx.owner_session)).await;
        assert_eq!(html.matches(MOVING).count(), 1);
        assert!(html.contains("<strong>Profile Snake is on AWS now</strong>"));
        assert!(html.contains(&format!(
            "New games and health checks call Profile Snake from AWS. If it has trouble there, you can move it back to Google Cloud until {date}. After that it stays on AWS."
        )));
        assert!(html.contains(&format!(
            r#"action="/battlesnakes/{}/move-to-google-cloud""#,
            fx.snake_id
        )));
        assert!(html.contains("Move Profile Snake back to Google Cloud</button>"));
        assert!(!html.contains("is having trouble with our move to AWS"));
        assert!(!html.contains("/move-to-aws"));
        for uri in ["/", "/battlesnakes"] {
            let (status, html) = fx.get_uri(Some(fx.owner_session), uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(html.contains("Profile Snake"), "{uri}");
            assert!(!html.contains(MOVING), "{uri}");
        }

        let response = fx
            .post_response(fx.owner_session, "move-to-google-cloud")
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            profile_uri(fx.snake_id)
        );
        assert_eq!(
            stored_flash(&fx.db, fx.owner_session).await,
            flash(
                "New games now call Profile Snake from Google Cloud.",
                session::FLASH_TYPE_SUCCESS
            )
        );
        let (_, html) = fx.get(Some(fx.owner_session)).await;
        for text in full_banner("Profile Snake", &date) {
            assert!(html.contains(&text), "profile lacks {text}");
        }
        assert!(!html.contains("is on AWS now"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_refused_move_changes_nothing(db: PgPool) {
        let fx = Fixture::moving(db).await;
        let admin = create_user_session(&fx.db, 51003, true).await;
        let signed_out = async |action: &str| {
            let request = Request::builder()
                .method("POST")
                .uri(format!("/battlesnakes/{}/{action}", fx.snake_id))
                .body(Body::empty())
                .unwrap();
            let response = fx.app.clone().oneshot(request).await.unwrap();
            (
                response.status(),
                response.headers().get(header::LOCATION).cloned(),
            )
        };
        let actions = ["move-to-aws", "move-to-google-cloud"];

        let before = fx.pin_row().await;
        assert!(before.is_some());
        for action in actions {
            for session in [fx.visitor_session, admin] {
                let (status, _) = fx.post(session, action).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
            }
            assert_eq!(signed_out(action).await, signed_out("retire").await);
            assert_eq!(fx.pin_row().await, before, "{action}");
        }

        // The owner, without an ending pin and with a page left open too long.
        for days in [None, Some(-1)] {
            fx.pin(fx.snake_id, "cloud-run-us-east4", days).await;
            let before = fx.pin_row().await;
            for action in actions {
                let response = fx.post_response(fx.owner_session, action).await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(
                    response.headers()[header::LOCATION],
                    profile_uri(fx.snake_id)
                );
                assert_eq!(
                    stored_flash(&fx.db, fx.owner_session).await,
                    flash(
                        "Nothing was changed: Profile Snake can't be moved here anymore. If its move date has passed, it is on AWS for good.",
                        session::FLASH_TYPE_ERROR
                    )
                );
                assert_eq!(fx.pin_row().await, before, "{action}, {days:?}");
            }
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retire_route_reports_tournament_block_and_withdrawal(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let owner = session_user_id(&fx.db, fx.owner_session).await;
        let tournament_id: Uuid = sqlx::query_scalar(
            "INSERT INTO tournaments (name, user_id, status) VALUES ('Active Route', $1, 'registration') RETURNING tournament_id",
        )
        .bind(owner)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tournament_registrations (tournament_id, battlesnake_id, user_id, seed) VALUES ($1, $2, $3, 1)",
        )
        .bind(tournament_id)
        .bind(fx.snake_id)
        .bind(owner)
        .execute(&fx.db)
        .await
        .unwrap();
        assert_eq!(
            fx.post_response(fx.owner_session, "retire").await.status(),
            StatusCode::SEE_OTHER
        );
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(fx.owner_session)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert!(flash.contains("Withdraw it first."));
        let retired: bool = sqlx::query_scalar(
            "SELECT retired_at IS NOT NULL FROM battlesnakes WHERE battlesnake_id = $1",
        )
        .bind(fx.snake_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        assert!(!retired);

        sqlx::query("UPDATE tournaments SET status = 'created' WHERE tournament_id = $1")
            .bind(tournament_id)
            .execute(&fx.db)
            .await
            .unwrap();
        assert_eq!(
            fx.post_response(fx.owner_session, "retire").await.status(),
            StatusCode::SEE_OTHER
        );
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(fx.owner_session)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert_eq!(
            flash,
            "Enjoy the retirement! Withdrawn from 1 unopened tournament registration(s); unretiring will not restore them."
        );
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tournament_registrations WHERE tournament_id = $1",
        )
        .bind(tournament_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retired_snake_web_join_and_registration_show_clear_flashes(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let owner = session_user_id(&fx.db, fx.owner_session).await;
        assert_eq!(
            fx.post_response(fx.owner_session, "retire").await.status(),
            StatusCode::SEE_OTHER
        );
        let cookie = format!(
            "{}={}",
            session::SESSION_COOKIE_NAME,
            signed_session_cookie(&fx.state, fx.owner_session)
        );
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('Retired Route Join') RETURNING leaderboard_id",
        )
        .fetch_one(&fx.db)
        .await
        .unwrap();
        let join = Request::builder()
            .method(axum::http::Method::POST)
            .uri(format!("/leaderboards/{leaderboard_id}/join"))
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("battlesnake_id={}", fx.snake_id)))
            .unwrap();
        let response = fx.app.clone().oneshot(join).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(fx.owner_session)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert_eq!(
            flash,
            "This battlesnake is retired — unretire it before joining."
        );
        let entries: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM leaderboard_entries WHERE leaderboard_id = $1 AND battlesnake_id = $2",
        )
        .bind(leaderboard_id)
        .bind(fx.snake_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        assert_eq!(entries, 0);

        let tournament_id: Uuid = sqlx::query_scalar(
            "INSERT INTO tournaments (name, user_id, status) VALUES ('Retired Route Tournament', $1, 'registration') RETURNING tournament_id",
        )
        .bind(owner)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        let register = Request::builder()
            .method(axum::http::Method::POST)
            .uri(format!("/tournaments/{tournament_id}/register"))
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("battlesnake_id={}", fx.snake_id)))
            .unwrap();
        let response = fx.app.clone().oneshot(register).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let flash: String =
            sqlx::query_scalar("SELECT flash_message FROM sessions WHERE session_id = $1")
                .bind(fx.owner_session)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert_eq!(
            flash,
            "This battlesnake is retired — unretire it before registering."
        );
        let registrations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tournament_registrations WHERE tournament_id = $1",
        )
        .bind(tournament_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        assert_eq!(registrations, 0);
    }

    /// Test Snake plays one game per active public leaderboard — enrolled or
    /// not — plus the private ones the snake is on, and names the leaderboards
    /// a real game would break on.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_snake_plays_every_active_leaderboard(db: PgPool) {
        use wiremock::matchers::{any, body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"apiversion":"1"}"#))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .and(body_partial_json(
                serde_json::json!({"game": {"map": "royale"}}),
            ))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/move"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"move":"up"}"#))
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let fx = Fixture::new(db, "public").await;
        sqlx::query("UPDATE battlesnakes SET url = $1 WHERE battlesnake_id = $2")
            .bind(server.uri())
            .bind(fx.snake_id)
            .execute(&fx.db)
            .await
            .unwrap();
        sqlx::query("UPDATE leaderboards SET disabled_at = NOW() WHERE name = 'Constrictor 11x11'")
            .execute(&fx.db)
            .await
            .unwrap();
        let active: Vec<String> =
            sqlx::query_scalar("SELECT name FROM leaderboards WHERE disabled_at IS NULL")
                .fetch_all(&fx.db)
                .await
                .unwrap();
        assert!(active.iter().any(|name| name == "Royale 11x11"));
        // A private ladder the snake is on gets tested (its own shape); one
        // it isn't on stays invisible.
        for (name, board_size) in [("Joined Private", "19x19"), ("Other Private", "7x7")] {
            crate::models::private_leaderboard::create(
                &fx.db,
                &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                    name: name.to_string(),
                    game_type: "Standard".to_string(),
                    board_size: board_size.to_string(),
                    match_size: 2,
                },
            )
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
             SELECT leaderboard_id, (SELECT season_id FROM leaderboard_seasons s WHERE s.leaderboard_id = leaderboards.leaderboard_id), $1
             FROM leaderboards WHERE name = 'Joined Private'",
        )
        .bind(fx.snake_id)
        .execute(&fx.db)
        .await
        .unwrap();
        crate::routes::test_support::register_snake_entries(&fx.db, fx.snake_id).await;

        let (status, _) = fx.post(fx.visitor_session, "test").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(server.received_requests().await.unwrap().is_empty());

        // The POST starts a background run and redirects to its results
        // page (DEV-3304). Route tests run no job worker, so the run is
        // driven to completion here against the wiremock snake.
        let response = fx.post_response(fx.owner_session, "test").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .expect("test run redirect")
            .to_string();
        let run_id: Uuid = location
            .rsplit('/')
            .next()
            .and_then(|id| id.parse().ok())
            .expect("run id in Location");
        assert_eq!(
            location,
            format!("/battlesnakes/{}/test/{run_id}", fx.snake_id)
        );
        crate::snake_test_run::execute_run(&fx.state, run_id, std::time::Duration::from_secs(3600))
            .await
            .unwrap();

        let (status, html) = fx.get_test_run(fx.owner_session, run_id).await;

        assert_eq!(status, StatusCode::OK);
        for name in &active {
            assert!(html.contains(&format!("<h2>{name}</h2>")), "missing {name}");
        }
        assert!(
            !html.contains("Constrictor 11x11"),
            "retired boards aren't tested"
        );
        assert!(html.contains("<h2>Joined Private</h2>"), "{html}");
        assert!(html.contains("2 snakes · Standard · 19x19"), "{html}");
        assert!(!html.contains("Other Private"), "{html}");
        assert!(html.contains("4 snakes · Royale · 11x11"));
        assert!(html.contains("real games would break on: Royale 11x11."));
        assert!(html.contains("POST /move (turn 1)"));
        let gets = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "GET")
            .count();
        assert_eq!(gets, 1, "GET / once, not once per leaderboard");
    }

    fn challenge_form(snake_id: Uuid) -> String {
        format!(r#"action="/battlesnakes/{snake_id}/challenge""#)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_history_paginates_leaderboard_and_direct_games(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let (_, empty) = fx.get(None).await;
        assert!(empty.contains("No games played yet."));
        assert!(!empty.contains("class=\"pager\""));
        let entry_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played)
             SELECT leaderboard_id, (SELECT season_id FROM leaderboard_seasons s WHERE s.leaderboard_id = leaderboards.leaderboard_id), $1, 7
             FROM leaderboards ORDER BY created_at LIMIT 1
             RETURNING leaderboard_entry_id",
        )
        .bind(fx.snake_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        crate::routes::test_support::register_snake_entries(&fx.db, fx.snake_id).await;
        sqlx::query(
            "INSERT INTO games (game_id, board_size, game_type, status, created_at)
             SELECT md5('profile-route-' || n)::uuid, '11x11', 'Standard', 'finished',
                    now() - n * interval '1 minute'
             FROM generate_series(0, 52) n",
        )
        .execute(&fx.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO game_battlesnakes
                 (game_id, battlesnake_id, leaderboard_entry_id, placement, created_at)
             SELECT g.game_id, CASE WHEN n >= 51 THEN $1 ELSE NULL END,
                    CASE WHEN n < 51 THEN $2 ELSE NULL END,
                    CASE WHEN n IN (0, 51) THEN 1 ELSE 2 END, g.created_at
             FROM generate_series(0, 52) n
             JOIN games g ON g.game_id = md5('profile-route-' || n)::uuid",
        )
        .bind(fx.snake_id)
        .bind(entry_id)
        .execute(&fx.db)
        .await
        .unwrap();

        for (requested, expected_rows, pager_link, label, showing) in [
            (None, 50, 1, "Page 1 of 2", "Showing 1–50 of 53 games"),
            (Some(1), 3, 0, "Page 2 of 2", "Showing 51–53 of 53 games"),
            (Some(-1), 50, 1, "Page 1 of 2", "Showing 1–50 of 53 games"),
            (Some(999), 3, 0, "Page 2 of 2", "Showing 51–53 of 53 games"),
        ] {
            let (status, html) = fx.get_page(None, requested).await;
            assert_eq!(status, StatusCode::OK);
            let history = html.split("Game History").nth(1).unwrap();
            let tbody = history.split("</tbody>").next().unwrap();
            assert_eq!(tbody.matches("class=\"btn sm\"").count(), expected_rows);
            assert!(html.contains("53<small>2 won</small>"));
            assert!(html.contains("all modes"));
            assert!(html.contains("<span class=\"cur\">"));
            assert!(html.contains(label));
            assert!(html.contains(showing));
            assert!(html.contains(&format!(
                "href=\"/battlesnakes/{}/profile?page={pager_link}\"",
                fx.snake_id
            )));
            assert!(html.contains("<td class=\"r num\">7</td>"));
            if pager_link == 1 {
                assert!(html.contains("Next ›"));
                assert!(!html.contains("‹ Prev"));
                assert!(history.contains("Profile Snake"));
            } else {
                assert!(html.contains("‹ Prev"));
                assert!(!html.contains("Next ›"));
            }
        }

        // Exercise the populated history through the owner action, for both
        // viewers and both pages. A retired-only filter in the profile query
        // must not turn this into an apparently valid empty profile.
        let history_section = |html: &str| {
            html.split("Game History")
                .nth(1)
                .unwrap()
                .split("</section>")
                .next()
                .unwrap()
                .to_string()
        };
        let before_pages = [
            fx.get_page(Some(fx.owner_session), None).await.1,
            fx.get_page(Some(fx.owner_session), Some(1)).await.1,
            fx.get_page(Some(fx.visitor_session), None).await.1,
            fx.get_page(Some(fx.visitor_session), Some(1)).await.1,
        ];
        let response = fx.post_response(fx.owner_session, "retire").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        for (index, (viewer, page)) in [
            (fx.owner_session, None),
            (fx.owner_session, Some(1)),
            (fx.visitor_session, None),
            (fx.visitor_session, Some(1)),
        ]
        .into_iter()
        .enumerate()
        {
            let (status, retired) = fx.get_page(Some(viewer), page).await;
            assert_eq!(status, StatusCode::OK);
            assert!(retired.contains("Hung up its fangs on "));
            assert!(retired.contains(
                "Retired</strong> from competition, legacy intact: stats and ratings live on."
            ));
            assert!(retired.contains("53<small>2 won</small>"));
            assert!(retired.contains("Avg. Placement</div><div class=\"value\">2.0</div>"));
            assert!(retired.contains("<td class=\"r num\">7</td>"));
            assert!(!retired.contains("No games played yet."));
            let history = history_section(&retired);
            assert_eq!(history, history_section(&before_pages[index]));
            assert!(history.contains("🥇 1st") || history.contains("🥈 2nd"));
        }
    }

    /// `?leaderboard=` on the profile's Game History (DEV-3074): the filter
    /// row, the filtered table and count, filter-preserving pager links, and
    /// the empty state for an unrelated leaderboard id.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_history_filters_by_leaderboard_and_keeps_pagination(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let (_entry_id, lb_id, lb_name) = fx.seed_league_games().await;
        let history_section = |html: &str| {
            html.split("Game History")
                .nth(1)
                .unwrap()
                .split("</section>")
                .next()
                .unwrap()
                .to_string()
        };
        let snake_url = format!("/battlesnakes/{}/profile", fx.snake_id);

        // Unfiltered: unchanged listing plus the filter row, "All games"
        // active and a pill linking to the league.
        let (status, html) = fx.get_page(None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Showing 1–50 of 60 games"));
        let history = history_section(&html);
        assert!(history.contains("aria-current=\"true\">All games<"));
        assert!(history.contains(&format!("{snake_url}?leaderboard={lb_id}\">{lb_name}<")));
        assert!(!history.contains(&format!("aria-current=\"true\">{lb_name}<")));

        // Filtered page 1: 50 of 57 league games, sticky pager links, the
        // league pill active, "All games" a plain link.
        let (status, html) = fx
            .get_page_filtered(None, None, Some(lb_id.to_string()))
            .await;
        assert_eq!(status, StatusCode::OK);
        let history = history_section(&html);
        let tbody = history.split("</tbody>").next().unwrap();
        assert_eq!(tbody.matches("class=\"btn sm\"").count(), 50);
        assert!(history.contains("Page 1 of 2"));
        assert!(history.contains("Showing 1–50 of 57 games"));
        // Maud escapes `&` in attribute values as `&amp;`.
        assert!(history.contains(&format!(
            "href=\"{snake_url}?page=1&amp;leaderboard={lb_id}\""
        )));
        assert!(history.contains(&format!("aria-current=\"true\">{lb_name}<")));
        assert!(history.contains(&format!("href=\"{snake_url}\">All games<")));
        assert!(!history.contains("aria-current=\"true\">All games<"));

        // Filtered page 2: the remaining 7 rows; the prev link keeps the filter.
        let (status, html) = fx
            .get_page_filtered(None, Some(1), Some(lb_id.to_string()))
            .await;
        assert_eq!(status, StatusCode::OK);
        let history = history_section(&html);
        let tbody = history.split("</tbody>").next().unwrap();
        assert_eq!(tbody.matches("class=\"btn sm\"").count(), 7);
        assert!(history.contains("Showing 51–57 of 57 games"));
        assert!(history.contains(&format!(
            "href=\"{snake_url}?page=0&amp;leaderboard={lb_id}\""
        )));

        // An unrelated leaderboard id is the empty state, never an error.
        let (status, html) = fx
            .get_page_filtered(None, None, Some(Uuid::new_v4().to_string()))
            .await;
        assert_eq!(status, StatusCode::OK);
        let history = history_section(&html);
        assert!(history.contains("No games in this leaderboard yet."));
        assert!(!history.contains("class=\"btn sm\""));
        assert!(!history.contains("class=\"pager\""));
        assert!(!history.contains("No games played yet."));
    }

    /// `?leaderboard=none` on the profile's Game History (DEV-3027): the
    /// non-ladder filter selects the snake's direct-participant games,
    /// pagination keeps the filter, garbage sentinel values render the
    /// empty state, and the unfiltered view gains the Non-ladder pill.
    /// (Red-first: the test-only first commit failed on the status
    /// assertion, where `?leaderboard=none` 400s on `Option<Uuid>`
    /// deserialization.)
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_history_filters_non_ladder_games_and_keeps_pagination(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let (_entry_id, lb_id, _lb_name) = fx.seed_league_games().await;
        // 58 more unlinked direct games so direct rows total 60: the seed
        // contributes n=58..=59, this adds n=60..=117.
        sqlx::query(
            "INSERT INTO games (game_id, board_size, game_type, status, created_at)
             SELECT md5('profile-filter-' || n)::uuid, '11x11', 'Standard', 'finished',
                    now() - n * interval '1 minute'
             FROM generate_series(60, 117) n",
        )
        .execute(&fx.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement, created_at)
             SELECT g.game_id, $1, 2, g.created_at
             FROM generate_series(60, 117) n
             JOIN games g ON g.game_id = md5('profile-filter-' || n)::uuid",
        )
        .bind(fx.snake_id)
        .execute(&fx.db)
        .await
        .unwrap();
        let ladder_game: Uuid = sqlx::query_scalar("SELECT md5('profile-filter-0')::uuid")
            .fetch_one(&fx.db)
            .await
            .unwrap();
        let snake_url = format!("/battlesnakes/{}/profile", fx.snake_id);
        let history_section = |html: &str| {
            html.split("Game History")
                .nth(1)
                .unwrap()
                .split("</section>")
                .next()
                .unwrap()
                .to_string()
        };

        // Unfiltered: the full 118-game listing now carries the Non-ladder
        // pill next to All games and the league pill.
        let (status, html) = fx.get_page(None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Showing 1–50 of 118 games"));
        let history = history_section(&html);
        assert!(history.contains("?leaderboard=none\">Non-ladder games<"));
        assert!(history.contains("aria-current=\"true\">All games<"));

        // Non-ladder page 1: 50 of 60 direct games, sticky pager links, the
        // Non-ladder pill active, "All games" a plain link, and the league
        // pill still a plain link.
        let (status, html) = fx.get_page_filtered(None, None, Some("none".into())).await;
        assert_eq!(status, StatusCode::OK);
        let history = history_section(&html);
        let tbody = history.split("</tbody>").next().unwrap();
        assert_eq!(tbody.matches("class=\"btn sm\"").count(), 50);
        assert!(history.contains("Page 1 of 2"));
        assert!(history.contains("Showing 1–50 of 60 games"));
        // Maud escapes `&` in attribute values as `&amp;`.
        assert!(history.contains(&format!("href=\"{snake_url}?page=1&amp;leaderboard=none\"")));
        assert!(history.contains("aria-current=\"true\">Non-ladder games<"));
        assert!(history.contains(&format!("href=\"{snake_url}\">All games<")));
        assert!(!history.contains("aria-current=\"true\">All games<"));
        assert!(history.contains(&format!("{snake_url}?leaderboard={lb_id}")));
        // The ladder game (n=0, entry-linked) is a league game, not a
        // direct participant: its replay link must be absent.
        assert!(!history.contains(&format!("/games/{ladder_game}")));

        // Non-ladder page 2: the remaining 10 direct rows; the prev link
        // keeps the filter.
        let (status, html) = fx
            .get_page_filtered(None, Some(1), Some("none".into()))
            .await;
        assert_eq!(status, StatusCode::OK);
        let history = history_section(&html);
        let tbody = history.split("</tbody>").next().unwrap();
        assert_eq!(tbody.matches("class=\"btn sm\"").count(), 10);
        assert!(history.contains("Showing 51–60 of 60 games"));
        assert!(history.contains(&format!("href=\"{snake_url}?page=0&amp;leaderboard=none\"")));

        // A garbage sentinel — including the retired name `custom` — is the
        // empty state, never an error.
        for sentinel in ["banana", "custom"] {
            let (status, html) = fx
                .get_page_filtered(None, None, Some(sentinel.into()))
                .await;
            assert_eq!(status, StatusCode::OK);
            let history = history_section(&html);
            assert!(history.contains("No games in this leaderboard yet."));
            assert!(!history.contains("class=\"btn sm\""));
            assert!(!history.contains("class=\"pager\""));
            assert!(!history.contains("No games played yet."));
        }
    }

    /// DEV-3027: `?leaderboard=none` with only ladder games renders the
    /// non-ladder empty state, keeps the selected pill active, and never
    /// falls back to the zero-games profile.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_history_non_ladder_filter_empty_state(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        fx.seed_league_games().await;
        // Drop the two direct rows: only the 58 ladder games remain, so
        // the stats band stays populated while the non-ladder filter has
        // nothing to show.
        sqlx::query(
            "DELETE FROM game_battlesnakes
             WHERE battlesnake_id = $1 AND leaderboard_entry_id IS NULL",
        )
        .bind(fx.snake_id)
        .execute(&fx.db)
        .await
        .unwrap();
        let snake_url = format!("/battlesnakes/{}/profile", fx.snake_id);
        let history_section = |html: &str| {
            html.split("Game History")
                .nth(1)
                .unwrap()
                .split("</section>")
                .next()
                .unwrap()
                .to_string()
        };

        let (status, html) = fx.get_page_filtered(None, None, Some("none".into())).await;
        assert_eq!(status, StatusCode::OK);
        let history = history_section(&html);
        assert!(history.contains("No games outside leaderboards yet."));
        assert!(!history.contains("class=\"btn sm\""));
        assert!(!history.contains("class=\"pager\""));
        assert!(!history.contains("No games played yet."));
        // The selected pill stays active even with zero results.
        assert!(history.contains("aria-current=\"true\">Non-ladder games<"));
        assert!(history.contains(&format!("href=\"{snake_url}\">All games<")));
    }

    /// DEV-3027: the `none` sentinel is not entry-gated — a snake with no
    /// leaderboard entries still gets the filtered listing, and no filter
    /// row renders (there is nothing to filter between).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_history_non_ladder_filter_without_entries(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        for _ in 0..3 {
            let game_id: Uuid = sqlx::query_scalar(
                "INSERT INTO games (board_size, game_type, status)
                 VALUES ('11x11', 'Standard', 'finished') RETURNING game_id",
            )
            .fetch_one(&fx.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement)
                 VALUES ($1, $2, 1)",
            )
            .bind(game_id)
            .bind(fx.snake_id)
            .execute(&fx.db)
            .await
            .unwrap();
        }

        for page in [
            fx.get_page_filtered(None, None, Some("none".into())).await,
            fx.get_page(None, None).await,
        ] {
            let (status, html) = page;
            assert_eq!(status, StatusCode::OK);
            let history = html
                .split("Game History")
                .nth(1)
                .unwrap()
                .split("</section>")
                .next()
                .unwrap();
            assert_eq!(history.matches("class=\"btn sm\"").count(), 3);
            assert!(!html.contains("filter-row"));
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn finished_unplaced_game_has_no_average_placement(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'Standard', 'finished') RETURNING game_id",
        )
        .fetch_one(&fx.db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO game_battlesnakes (game_id, battlesnake_id) VALUES ($1, $2)")
            .bind(game_id)
            .bind(fx.snake_id)
            .execute(&fx.db)
            .await
            .unwrap();

        let stats = game_battlesnake::get_game_stats_for_battlesnake(&fx.db, fx.snake_id)
            .await
            .unwrap();
        assert_eq!(stats.finished_games, 1);
        assert_eq!(stats.placement_count, 0);

        let (status, html) = fx.get(None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Avg. Placement</div><div class=\"value\">—</div>"));
        assert!(!html.contains("Avg. Placement</div><div class=\"value\">0.0</div>"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn owner_sees_management_actions_url_and_pause_notice(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        fx.deactivate().await;

        let (status, html) = fx.get(Some(fx.owner_session)).await;

        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(r#"<a href="/battlesnakes">Your Battlesnakes</a>"#));
        for action in ["test", "delete", "reactivate"] {
            assert!(
                html.contains(&format!(
                    r#"action="/battlesnakes/{}/{action}""#,
                    fx.snake_id
                )),
                "owner should get the {action} form"
            );
        }
        assert!(html.contains(&format!(r#"href="/battlesnakes/{}/edit""#, fx.snake_id)));
        assert!(html.contains("https://snake.example.com/api"));
        assert!(html.contains("Paused from leaderboard matchmaking."));
        assert!(html.contains("POST /move timed out"));
        assert!(!html.contains(&challenge_form(fx.snake_id)));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn visitors_can_challenge_but_never_see_owner_details(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        fx.deactivate().await;

        let (status, html) = fx.get(Some(fx.visitor_session)).await;

        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&challenge_form(fx.snake_id)));
        assert!(html.contains(r#"<a href="/snakes">Snakes</a>"#));
        assert!(
            !html.contains("https://snake.example.com/api"),
            "URL is owner-only"
        );
        assert!(!html.contains("Paused from leaderboard matchmaking."));
        assert!(!html.contains(&format!(r#"action="/battlesnakes/{}/delete""#, fx.snake_id)));
        assert!(!html.contains(&format!(r#"href="/battlesnakes/{}/edit""#, fx.snake_id)));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn anonymous_visitors_are_asked_to_sign_in_to_challenge(db: PgPool) {
        let fx = Fixture::new(db, "public").await;

        let (status, html) = fx.get(None).await;

        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Sign in to challenge"));
        assert!(html.contains(r#"href="/login""#));
        assert!(!html.contains(&challenge_form(fx.snake_id)));
        assert!(!html.contains("https://snake.example.com/api"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn private_snakes_offer_no_challenge(db: PgPool) {
        let fx = Fixture::new(db, "private").await;

        let (_, visitor) = fx.get(Some(fx.visitor_session)).await;
        let (_, anonymous) = fx.get(None).await;

        for html in [visitor, anonymous] {
            assert!(html.contains("Private"));
            assert!(!html.contains(&challenge_form(fx.snake_id)));
            assert!(!html.contains("Sign in to challenge"));
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn flash_message_renders_once(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        session::set_flash_message(
            &fx.db,
            fx.owner_session,
            "Battlesnake updated successfully!".to_string(),
            session::FLASH_TYPE_SUCCESS,
        )
        .await
        .unwrap();

        let (_, html) = fx.get(Some(fx.owner_session)).await;

        assert_eq!(html.matches("Battlesnake updated successfully!").count(), 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn leaderboard_games_feed_the_latency_chart(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status) VALUES ('11x11', 'Standard', 'finished')
             RETURNING game_id",
        )
        .fetch_one(&fx.db)
        .await
        .unwrap();
        let game_battlesnake_id: Uuid = sqlx::query_scalar(
            "WITH entry AS (
                 INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
                 SELECT leaderboard_id, (SELECT season_id FROM leaderboard_seasons s WHERE s.leaderboard_id = leaderboards.leaderboard_id), $2
                 FROM leaderboards ORDER BY created_at LIMIT 1
                 RETURNING leaderboard_entry_id
             )
             INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id)
             SELECT $1, leaderboard_entry_id FROM entry
             RETURNING game_battlesnake_id",
        )
        .bind(game_id)
        .bind(fx.snake_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        crate::routes::test_support::register_snake_entries(&fx.db, fx.snake_id).await;
        for (turn, latency) in [(0, Some(40)), (1, Some(60)), (2, None)] {
            let turn_id: Uuid = sqlx::query_scalar(
                "INSERT INTO turns (game_id, turn_number) VALUES ($1, $2) RETURNING turn_id",
            )
            .bind(game_id)
            .bind(turn)
            .fetch_one(&fx.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO snake_turns (turn_id, game_battlesnake_id, direction, latency_ms, timed_out)
                 VALUES ($1, $2, 'up', $3, $4)",
            )
            .bind(turn_id)
            .bind(game_battlesnake_id)
            .bind(latency)
            .bind(latency.is_none())
            .execute(&fx.db)
            .await
            .unwrap();
        }

        let (_, html) = fx.get(None).await;

        assert!(html.contains(r#"class="latency-chart""#));
        assert!(html.contains(&format!(r#"href="/games/{game_id}""#)));
        assert!(html.contains("1 of 3 moves timed out"));
        assert!(html.contains("p95 Latency"));
    }

    /// One game in the given status with direct `(snake, placement)`
    /// participants; `None` placement keeps the row unplaced (live games).
    /// Stamped `age_minutes` old so history order is deterministic.
    async fn game_with_snakes(
        db: &PgPool,
        status: &str,
        age_minutes: i64,
        participants: &[(Uuid, Option<i32>)],
    ) -> Uuid {
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status, created_at)
             VALUES ('11x11', 'Standard', $1, now() - $2 * interval '1 minute')
             RETURNING game_id",
        )
        .bind(status)
        .bind(age_minutes)
        .fetch_one(db)
        .await
        .unwrap();
        for &(snake_id, placement) in participants {
            sqlx::query(
                "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement, created_at)
                 SELECT $1, $2, $3, created_at FROM games WHERE game_id = $1",
            )
            .bind(game_id)
            .bind(snake_id)
            .bind(placement)
            .execute(db)
            .await
            .unwrap();
        }
        game_id
    }

    /// A finished ladder duel — two entry-linked `game_battlesnakes` rows,
    /// no direct snake links — that the fixture's snake loses, aged for
    /// deterministic history order. Pins the entry-linked participant arm.
    async fn ladder_duel(fx: &Fixture, rival: Uuid) -> Uuid {
        let snake_entry: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
             SELECT leaderboard_id,
                    (SELECT season_id FROM leaderboard_seasons s
                     WHERE s.leaderboard_id = leaderboards.leaderboard_id
                       AND s.starts_at <= clock_timestamp()
                       AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at)),
                    $1
             FROM leaderboards ORDER BY created_at LIMIT 1
             RETURNING leaderboard_entry_id",
        )
        .bind(fx.snake_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        let rival_entry: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
             SELECT leaderboard_id,
                    (SELECT season_id FROM leaderboard_seasons s
                     WHERE s.leaderboard_id = leaderboards.leaderboard_id
                       AND s.starts_at <= clock_timestamp()
                       AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at)),
                    $1
             FROM leaderboards ORDER BY created_at LIMIT 1
             RETURNING leaderboard_entry_id",
        )
        .bind(rival)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        crate::routes::test_support::register_snake_entries(&fx.db, fx.snake_id).await;
        crate::routes::test_support::register_snake_entries(&fx.db, rival).await;
        let game_id: Uuid = sqlx::query_scalar(
            "INSERT INTO games (board_size, game_type, status, created_at)
             VALUES ('11x11', 'Standard', 'finished', now() - 6 * interval '1 minute')
             RETURNING game_id",
        )
        .fetch_one(&fx.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id, placement, created_at)
             SELECT $1, $2, 2, created_at FROM games WHERE game_id = $1",
        )
        .bind(game_id)
        .bind(snake_entry)
        .execute(&fx.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, leaderboard_entry_id, placement, created_at)
             SELECT $1, $2, 1, created_at FROM games WHERE game_id = $1",
        )
        .bind(game_id)
        .bind(rival_entry)
        .execute(&fx.db)
        .await
        .unwrap();
        game_id
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_leaderboards_table_shows_wins_draws_losses(pool: PgPool) -> cja::Result<()> {
        use crate::leaderboard_ratings::{
            tests::{create_snake, finished_game},
            update_ratings,
        };
        use crate::models::private_leaderboard::{CreatePrivateLeaderboard, create};
        let fx = Fixture::new(pool.clone(), "public").await;
        let owner = session_user_id(&pool, fx.owner_session).await;
        let ladders: Vec<Uuid> = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE visibility='public' ORDER BY created_at, leaderboard_id LIMIT 3",
        ).fetch_all(&pool).await?;
        let (played, empty, ended) = (ladders[0], ladders[1], ladders[2]);
        crate::scoring::win_rate::tests::seed_record(&pool, played, fx.snake_id, owner).await?;
        leaderboard::get_or_create_entry(&pool, empty, fx.snake_id)
            .await?
            .unwrap();
        let rival = create_snake(&pool, owner, "Opponent").await?;
        let private = create(
            &pool,
            &CreatePrivateLeaderboard {
                name: "Hidden results".into(),
                game_type: "Standard".into(),
                board_size: "11x11".into(),
                match_size: 2,
            },
        )
        .await?;
        let mut state = AppState::test_from_pool(pool.clone());
        state.scoring = std::sync::Arc::new(crate::scoring::default_registry());
        for (id, games) in [(ended, vec![(1, 2), (2, 1)]), (private, vec![(1, 1)])] {
            let a = leaderboard::get_or_create_entry(&pool, id, fx.snake_id)
                .await?
                .unwrap()
                .leaderboard_entry_id;
            let b = leaderboard::get_or_create_entry(&pool, id, rival)
                .await?
                .unwrap()
                .leaderboard_entry_id;
            for (x, y) in games {
                let game = finished_game(&pool, id, &[(a, x), (b, y)]).await?;
                update_ratings(&state, game).await?;
            }
        }
        sqlx::query(
            "UPDATE leaderboard_seasons SET starts_at = now() - interval '2 days', ends_at = now() - interval '1 day' WHERE leaderboard_id = $1",
        ).bind(ended).execute(&pool).await?;
        sqlx::query(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at) VALUES ($1,'Season 2',now())",
        ).bind(ended).execute(&pool).await?;

        let (status, body) = fx.get_page(Some(fx.owner_session), None).await;
        assert_eq!(status, StatusCode::OK);
        let table = body
            .split_once("<h2>Leaderboards</h2>")
            .unwrap()
            .1
            .split_once("</table>")
            .unwrap()
            .0;
        assert!(table.contains(">W / D / L</th>"));
        let cells = |id: Uuid| {
            let link = format!("/leaderboards/{id}");
            let row = table.split("</tr>").find(|r| r.contains(&link)).unwrap();
            row.split(r#"<td class="r num">"#)
                .skip(1)
                .map(|v| v.split_once("</td>").unwrap().0)
                .collect::<Vec<_>>()
        };
        assert_eq!(&cells(played)[1..], ["4", "1 · 1 · 2", "25%"]);
        assert_eq!(&cells(empty)[1..], ["0", "0 · 0 · 0", "—"]);
        assert_eq!(&cells(ended)[1..], ["0", "—", "—"]);
        assert!(!body.contains("1 · 0 · 1"));
        assert!(table.contains("Hidden results"));
        assert_eq!(&cells(private)[1..], ["1", "0 · 1 · 0", "0%"]);
        for session in [Some(fx.visitor_session), None] {
            let (status, body) = fx.get_page(session, None).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains("1 · 1 · 2"));
            assert!(!body.contains("Hidden results"));
            assert!(!body.contains("0 · 1 · 0"));
        }
        Ok(())
    }

    /// Duel history on the snake profile reads as win/lose — Win for sole
    /// first, Loss for second, Draw for a shared first — while solo,
    /// multiplayer, failed and live games keep their existing badges, and
    /// the ladder arm classifies duels by participant count too.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_history_marks_duels_as_win_loss_and_draw(db: PgPool) {
        let fx = Fixture::new(db, "public").await;
        let owner_id = session_user_id(&fx.db, fx.owner_session).await;
        let rival: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, visibility)
             VALUES ($1, 'Duel Rival', 'https://rival.example.com/api', 'public')
             RETURNING battlesnake_id",
        )
        .bind(owner_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        let third: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, visibility)
             VALUES ($1, 'Duel Third', 'https://third.example.com/api', 'public')
             RETURNING battlesnake_id",
        )
        .bind(owner_id)
        .fetch_one(&fx.db)
        .await
        .unwrap();

        let ladder_loss = ladder_duel(&fx, rival).await;
        let win = game_with_snakes(
            &fx.db,
            "finished",
            5,
            &[(fx.snake_id, Some(1)), (rival, Some(2))],
        )
        .await;
        let draw = game_with_snakes(
            &fx.db,
            "finished",
            4,
            &[(fx.snake_id, Some(1)), (rival, Some(1))],
        )
        .await;
        let silver = game_with_snakes(
            &fx.db,
            "finished",
            3,
            &[(rival, Some(1)), (fx.snake_id, Some(2)), (third, Some(3))],
        )
        .await;
        let solo = game_with_snakes(&fx.db, "finished", 2, &[(fx.snake_id, Some(1))]).await;
        let failed = game_with_snakes(
            &fx.db,
            "failed",
            1,
            &[(fx.snake_id, Some(1)), (rival, Some(2))],
        )
        .await;
        let live =
            game_with_snakes(&fx.db, "running", 0, &[(fx.snake_id, None), (rival, None)]).await;

        let (status, body) = fx.get_page(None, None).await;
        assert_eq!(status, StatusCode::OK);
        let history = body
            .split("Game History")
            .nth(1)
            .unwrap()
            .split("</tbody>")
            .next()
            .unwrap();
        let row = |gid: Uuid| {
            history
                .split("<tr>")
                .find(|c| c.contains(&format!("/games/{gid}")))
                .unwrap_or_else(|| panic!("row for {gid}"))
                .to_string()
        };
        assert_row(
            &row(win),
            &[r#"<span class="badge ok">Win</span>"#],
            &["🥇"],
        );
        assert_row(
            &row(ladder_loss),
            &[r#"<span class="badge">Loss</span>"#],
            &["🥈"],
        );
        assert_row(&row(draw), &["🤝 Draw"], &["🥇"]);
        assert_row(&row(silver), &["🥈 2nd"], &["Loss"]);
        assert_row(&row(solo), &["🥇 1st"], &["Win"]);
        assert_row(&row(failed), &["🥇 1st"], &["Win"]);
        assert_row(
            &row(live),
            &[r#"<span class="badge warn">Live</span>"#],
            &["Win", "Loss"],
        );
    }

    /// Asserts a history row contains each `must` string and no `must_not`
    /// string, failing with the row for diagnosis.
    fn assert_row(row: &str, must: &[&str], must_not: &[&str]) {
        for text in must {
            assert!(row.contains(text), "expected {text} in {row}");
        }
        for text in must_not {
            assert!(!row.contains(text), "unexpected {text} in {row}");
        }
    }
}

#[cfg(test)]
mod hosting_route_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::battlesnake::{self, MarkHostingOutcome};
    use crate::state::AppState;

    fn app(state: &AppState) -> axum::Router {
        crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
    }

    async fn send(
        app: &axum::Router,
        method: Method,
        path: &str,
        cookie: Option<&str>,
        form: Option<String>,
    ) -> (StatusCode, String) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        let body = match form {
            Some(form) => {
                builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                Body::from(form)
            }
            None => Body::empty(),
        };
        let response = app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn owner_with_snake(
        pool: &PgPool,
        github_id: i64,
        name: &str,
        url: &str,
    ) -> (Uuid, Uuid) {
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ($1) RETURNING user_id",
        )
        .bind(format!("hosting-owner-{github_id}"))
        .fetch_one(pool)
        .await
        .unwrap();
        let snake_id: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, $3) RETURNING battlesnake_id",
        )
        .bind(user_id)
        .bind(name)
        .bind(url)
        .fetch_one(pool)
        .await
        .unwrap();
        (user_id, snake_id)
    }

    async fn hosted_mark(pool: &PgPool, snake_id: Uuid) -> Option<Uuid> {
        sqlx::query_scalar!(
            "SELECT hosted_by_oauth_client_id FROM battlesnakes WHERE battlesnake_id = $1",
            snake_id
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_hosting_provider(pool: &PgPool) -> Uuid {
        let created = crate::models::oauth::create_client(
            pool,
            crate::models::oauth::CreateOauthClientInput {
                name: "Softmax Host".to_string(),
                logo_url: Some("https://softmax.example/logo.png".to_string()),
                homepage_url: Some("https://softmax.example".to_string()),
                onboarding_url: Some("https://soft.max/start".to_string()),
                description: Some("We run your snake for you".to_string()),
                kind: crate::models::oauth::OauthClientKind::HostingProvider,
                redirect_uris: vec!["https://softmax.example/cb".to_string()],
                hosting_domains: vec!["softmax.example".to_string()],
            },
        )
        .await
        .unwrap();
        created.client.id
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn fork_hidden_with_zero_providers(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let session = crate::routes::test_support::create_user_session(&pool, 9301, false).await;
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            crate::routes::test_support::signed_session_cookie(&state, session)
        );

        let (status, body) =
            send(&app, Method::GET, "/battlesnakes/new", Some(&cookie), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Create Battlesnake"), "form still renders");
        assert!(
            !body.contains("Host with a partner"),
            "zero providers must render today's page byte-for-byte in spirit"
        );
        assert!(!body.contains("Host it yourself"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn fork_shown_with_one_provider(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        seed_hosting_provider(&pool).await;
        let app = app(&state);
        let session = crate::routes::test_support::create_user_session(&pool, 9302, false).await;
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            crate::routes::test_support::signed_session_cookie(&state, session)
        );

        let (status, body) =
            send(&app, Method::GET, "/battlesnakes/new", Some(&cookie), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Host with a partner"), "{body}");
        assert!(body.contains("Softmax Host"));
        assert!(body.contains("We run your snake for you"));
        assert!(
            body.contains("font-size: 16px; color: var(--muted); overflow-wrap: anywhere;\">We run your snake for you"),
            "partner description must use at least 16px text at mobile width"
        );
        assert!(body.contains(r#"href="https://soft.max/start""#));
        // The unchanged self-host form is still there, under its own header.
        assert!(body.contains("Host it yourself"));
        assert!(body.contains("Create Battlesnake"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn snake_lists_render_custom_avatar(pool: PgPool) {
        use crate::og::board::shape;
        use crate::routes::test_support::{
            create_user_session, session_user_id, signed_session_cookie,
        };
        use arena::design_kit::AssetKind;

        let session = create_user_session(&pool, 9304, false).await;
        let user = session_user_id(&pool, session).await;
        let snake: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url, visibility, head, tail, color)
             VALUES ($1, 'Art Snake', 'https://example.com/art', 'public', 'alligator', 'bolt', '#FF4F86')
             RETURNING battlesnake_id",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();

        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            signed_session_cookie(&state, session)
        );
        for (path, auth) in [
            ("/battlesnakes", Some(cookie.as_str())),
            ("/", Some(cookie.as_str())),
            ("/snakes", None),
        ] {
            let (status, body) = send(&app, Method::GET, path, auth, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            let (start, end) = if path == "/" {
                (r#"<section class="section snakes">"#, "</a>")
            } else {
                ("<tbody><tr>", "</tr>")
            };
            let row = body.split_once(start).unwrap().1.split_once(end).unwrap().0;
            assert!(row.contains("Art Snake"), "{path}");
            assert!(
                row.contains(&format!(r#"href="/battlesnakes/{snake}/profile""#)),
                "{path}"
            );
            assert!(!row.contains(r#"class="chip""#), "{path}");
            assert!(
                row.to_ascii_lowercase().contains("--snake: #ff4f86"),
                "{path}"
            );
            for tag in [
                r#"<svg class="snake-avatar""#,
                r#"<svg class="head""#,
                r#"<rect class="body""#,
                r#"<svg class="tail""#,
            ] {
                assert!(row.contains(tag), "{path} missing {tag}");
            }
            for (kind, slug) in [(AssetKind::Head, "alligator"), (AssetKind::Tail, "bolt")] {
                let d = shape(kind, slug).unwrap().d;
                assert_ne!(d, shape(kind, "default").unwrap().d);
                assert!(
                    row.contains(&format!(r#"d="{d}""#)),
                    "{path} missing {slug}"
                );
            }
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn badge_on_profile_and_owner_list(pool: PgPool) {
        let client = seed_hosting_provider(&pool).await;
        let session = crate::routes::test_support::create_user_session(&pool, 9303, false).await;
        let user = crate::routes::test_support::session_user_id(&pool, session).await;
        let snake: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, 'Badged Snake', 'https://softmax.example/s') RETURNING battlesnake_id",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            battlesnake::mark_hosted_by(&pool, snake, user, client, "https://softmax.example/s")
                .await
                .unwrap(),
            MarkHostingOutcome::Marked
        );

        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);

        // Profile badge is public: no cookie at all.
        let (status, body) = send(
            &app,
            Method::GET,
            &format!("/battlesnakes/{snake}/profile"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Hosted on Softmax Host"), "{body}");
        assert!(body.contains(r#"href="https://softmax.example""#));
        assert!(body.contains(r#"src="https://softmax.example/logo.png""#));

        // Owner's snake list carries the same badge (same user, session
        // minted once above).
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            crate::routes::test_support::signed_session_cookie(&state, session)
        );
        let (status, body) = send(&app, Method::GET, "/battlesnakes", Some(&cookie), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Hosted on Softmax Host"), "{body}");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn web_update_clears_and_keeps_hosting_mark(pool: PgPool) {
        let client = seed_hosting_provider(&pool).await;
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let session = crate::routes::test_support::create_user_session(&pool, 9304, false).await;
        let user = crate::routes::test_support::session_user_id(&pool, session).await;
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            crate::routes::test_support::signed_session_cookie(&state, session)
        );
        let snake: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, 'Web Clear Snake', 'https://softmax.example/s') RETURNING battlesnake_id",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            battlesnake::mark_hosted_by(&pool, snake, user, client, "https://softmax.example/s")
                .await
                .unwrap(),
            MarkHostingOutcome::Marked
        );

        // Off-domain URL via the web form: redirect + mark cleared.
        let (status, _) = send(
            &app,
            Method::POST,
            &format!("/battlesnakes/{snake}/update"),
            Some(&cookie),
            Some("name=Web+Clear+Snake&url=https://elsewhere.example/s&visibility=public&engine_region=us-west1".to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(hosted_mark(&pool, snake).await, None);

        // Move back on-domain via the web form, re-mark, then edit within
        // the client's domains: mark kept.
        let (status, _) = send(
            &app,
            Method::POST,
            &format!("/battlesnakes/{snake}/update"),
            Some(&cookie),
            Some("name=Web+Clear+Snake&url=https://api.softmax.example/s&visibility=public&engine_region=us-west1".to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            battlesnake::mark_hosted_by(
                &pool,
                snake,
                user,
                client,
                "https://api.softmax.example/s"
            )
            .await
            .unwrap(),
            MarkHostingOutcome::Marked
        );
        let (status, _) = send(
            &app,
            Method::POST,
            &format!("/battlesnakes/{snake}/update"),
            Some(&cookie),
            Some("name=Web+Clear+Snake&url=https://deep.softmax.example/s&visibility=public&engine_region=us-west1".to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(hosted_mark(&pool, snake).await, Some(client));
    }

    /// The snake form no longer carries the tournament-import opt-out
    /// checkbox.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn snake_form_has_no_tournament_import_checkbox(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let session = crate::routes::test_support::create_user_session(&pool, 9305, false).await;
        let user = crate::routes::test_support::session_user_id(&pool, session).await;
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            crate::routes::test_support::signed_session_cookie(&state, session)
        );
        let snake: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, 'No Checkbox Snake', 'https://nocheckbox.example/s')
             RETURNING battlesnake_id",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();

        let (status, body) = send(
            &app,
            Method::GET,
            &format!("/battlesnakes/{snake}/edit"),
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("allow_tournament_import"), "{body}");
        assert!(!body.contains("Allow leaderboard imports"), "{body}");
    }
}

#[cfg(test)]
mod creation_event_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::routes::test_support::{
        create_user_session, session_user_id, signed_session_cookie,
    };
    use crate::state::AppState;

    /// DEV-2061: creating a snake through the web form emits exactly one
    /// `battlesnake_created` event carrying the snake, its owner, and
    /// `source = "web"`. Asserted through the shared global capture (events
    /// dispatch to the global subscriber; no scoped `with_subscriber`).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn web_create_emits_battlesnake_created_event(db: PgPool) {
        let capture = crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let session = create_user_session(&db, 61001, false).await;
        let user_id = session_user_id(&db, session).await;
        let cookie = format!(
            "{}={}",
            crate::models::session::SESSION_COOKIE_NAME,
            signed_session_cookie(&state, session)
        );

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/battlesnakes")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(
                        "name=Web+Event+Snake&url=https%3A%2F%2Fweb-event.example%2Fapi&visibility=public&engine_region=us-west1",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "{}",
            String::from_utf8_lossy(&body)
        );

        let snake_id: Uuid = sqlx::query_scalar(
            "SELECT battlesnake_id FROM battlesnakes WHERE user_id = $1 AND name = 'Web Event Snake'",
        )
        .bind(user_id)
        .fetch_one(&db)
        .await
        .unwrap();

        let events = capture.events("battlesnake_created", user_id);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["snake_name"], "Web Event Snake");
        assert_eq!(
            events[0].get("battlesnake_id").map(String::as_str),
            Some(snake_id.to_string().as_str()),
            "{events:?}"
        );
        assert_eq!(
            events[0].get("source").map(String::as_str),
            Some("web"),
            "{events:?}"
        );
    }
}

#[cfg(test)]
mod release_display_tests {
    use super::display_slug;

    /// DEV-2119: the profile page's stored-slug display gate — pure test.
    #[test]
    fn display_slug_gates_unreleased_stored_slugs() {
        let now = chrono::Utc::now();
        let fixture = vec![crate::customizations::challenges::ChallengeDef {
            slug: "fixture_antelope",
            name: "Fixture Antelope",
            description: "Test-only fixture rewarding an antelope head.",
            reward: Some(crate::customizations::challenges::ChallengeReward {
                head: crate::customizations::Head::Antelope,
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
        assert_eq!(
            display_slug(&fixture, crate::customizations::Head::KIND, "antelope", now),
            "default"
        );
        // Past release: the stored slug displays again.
        let mut released = fixture.clone();
        released[0].release = crate::customizations::release::Release::scheduled(
            None,
            now - chrono::Duration::hours(1),
        );
        assert_eq!(
            display_slug(
                &released,
                crate::customizations::Head::KIND,
                "antelope",
                now
            ),
            "antelope"
        );
        // Empty stays "default" (the page's own fallback).
        assert_eq!(
            display_slug(&fixture, crate::customizations::Head::KIND, "", now),
            "default"
        );
    }
}

#[cfg(test)]
mod test_run_route_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, header},
    };
    use std::time::Duration;
    use tower::ServiceExt as _;

    use super::*;
    use crate::fake_snake::FakeSnake;
    use crate::routes::test_support::{
        create_user_session, session_user_id, signed_session_cookie,
    };
    use crate::snake_test_run::test_util::*;

    const BIG_BUDGET: Duration = Duration::from_secs(3600);
    const REFRESH_MARKER: &str = "data-live-page-refresh";

    struct Fixture {
        app: axum::Router,
        state: AppState,
        db: PgPool,
        owner_session: Uuid,
        visitor_session: Uuid,
        owner_id: Uuid,
        snake_id: Uuid,
        fake: FakeSnake,
    }

    struct Reply {
        status: StatusCode,
        location: Option<String>,
        body: String,
    }

    impl Fixture {
        async fn new(db: PgPool) -> Self {
            let state = AppState::test_from_pool(db.clone());
            let app = crate::routes::routes(state.clone())
                .expect("asset router")
                .into_router();
            let owner_session = create_user_session(&db, 72001, false).await;
            let visitor_session = create_user_session(&db, 72002, false).await;
            let owner_id = session_user_id(&db, owner_session).await;
            let fake = FakeSnake::start(Duration::from_millis(0)).await;
            let snake_id = seed_snake(&db, owner_id, fake.origin()).await;
            Self {
                app,
                state,
                db,
                owner_session,
                visitor_session,
                owner_id,
                snake_id,
                fake,
            }
        }

        async fn send(&self, method: Method, uri: &str, session: Option<Uuid>) -> Reply {
            let mut builder = Request::builder().method(method).uri(uri);
            if let Some(session_id) = session {
                builder = builder.header(
                    header::COOKIE,
                    format!(
                        "{}={}",
                        session::SESSION_COOKIE_NAME,
                        signed_session_cookie(&self.state, session_id)
                    ),
                );
            }
            let response = self
                .app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let location = response
                .headers()
                .get(header::LOCATION)
                .map(|v| v.to_str().unwrap().to_string());
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            Reply {
                status,
                location,
                body: String::from_utf8(body.to_vec()).unwrap(),
            }
        }

        fn test_uri(&self) -> String {
            format!("/battlesnakes/{}/test", self.snake_id)
        }

        async fn post_test(&self, session: Option<Uuid>) -> Reply {
            self.send(Method::POST, &self.test_uri(), session).await
        }

        /// POST as the owner; returns the run id from the redirect.
        async fn start(&self) -> Uuid {
            let reply = self.post_test(Some(self.owner_session)).await;
            assert_eq!(reply.status, StatusCode::SEE_OTHER);
            let location = reply.location.unwrap();
            location
                .rsplit('/')
                .next()
                .unwrap()
                .parse()
                .expect("run id in Location")
        }

        async fn get_run(&self, run_id: Uuid, session: Option<Uuid>) -> Reply {
            self.send(
                Method::GET,
                &format!("{}/{run_id}", self.test_uri()),
                session,
            )
            .await
        }

        async fn run_to_end(&self, run_id: Uuid) {
            crate::snake_test_run::execute_run(&self.state, run_id, BIG_BUDGET)
                .await
                .unwrap();
        }

        async fn owner_page(&self, run_id: Uuid) -> String {
            let reply = self.get_run(run_id, Some(self.owner_session)).await;
            assert_eq!(reply.status, StatusCode::OK);
            reply.body
        }
    }

    fn assert_shared_controls(body: &str, snake_id: Uuid) {
        assert!(body.contains("Run Test Again"), "{body}");
        assert!(body.contains(&format!("action=\"/battlesnakes/{snake_id}/test\"")));
        assert!(body.contains("method=\"post\""));
        assert!(body.contains(&format!("href=\"/battlesnakes/{snake_id}/profile\"")));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn post_starts_a_run_and_redirects(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        let reply = f.post_test(Some(f.owner_session)).await;

        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        let (run_id, status, url, region): (Uuid, String, String, String) =
            sqlx::query_as("SELECT run_id, status, tested_url, tested_region FROM snake_test_runs")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            reply.location.as_deref(),
            Some(format!("/battlesnakes/{}/test/{run_id}", f.snake_id).as_str())
        );
        assert_eq!(status, "running");
        assert_eq!(url, f.fake.origin());
        let snake_region: String =
            sqlx::query_scalar("SELECT engine_region FROM battlesnakes WHERE battlesnake_id = $1")
                .bind(f.snake_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(region, snake_region);
        let job_run: String = sqlx::query_scalar(
            "SELECT payload->>'run_id' FROM jobs WHERE name = 'RunSnakeTestJob'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(job_run, run_id.to_string());
        assert!(f.fake.entries().is_empty(), "the POST itself calls nothing");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn double_post_attaches_to_the_single_run(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        let first = f.post_test(Some(f.owner_session)).await;
        let second = f.post_test(Some(f.owner_session)).await;

        assert_eq!(first.status, StatusCode::SEE_OTHER);
        assert_eq!(second.status, StatusCode::SEE_OTHER);
        assert!(first.location.is_some());
        assert_eq!(first.location, second.location);
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(job_count(&db).await, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn non_owner_and_logged_out_are_rejected_on_both_endpoints(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        let run_id = f.start().await;

        assert_eq!(
            f.post_test(Some(f.visitor_session)).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(f.post_test(None).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            f.get_run(run_id, Some(f.visitor_session)).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            f.get_run(run_id, None).await.status,
            StatusCode::UNAUTHORIZED
        );
        // The rejected attempts started nothing and revealed nothing.
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(job_count(&db).await, 1);
        let denied = f.get_run(run_id, Some(f.visitor_session)).await;
        assert!(!denied.body.contains(f.fake.origin()));
        // The owner still gets in.
        assert_eq!(
            f.get_run(run_id, Some(f.owner_session)).await.status,
            StatusCode::OK
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn run_page_renders_progressive_and_final_states(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let run_id = f.start().await;

        let running = f.owner_page(run_id).await;
        assert!(running.contains(REFRESH_MARKER));
        assert!(running.contains("Test in progress"));
        assert!(running.contains("Waiting for results…"));
        for label in ["Sequencing Duel", "Sequencing Royale", "Sequencing Wide"] {
            assert!(running.contains(label), "{label}");
        }
        assert!(!running.contains("checks passed"));
        assert_shared_controls(&running, f.snake_id);

        f.run_to_end(run_id).await;
        let done = f.owner_page(run_id).await;
        assert!(done.contains("All 13 checks passed."), "{done}");
        assert!(done.contains("alert-success"));
        assert!(!done.contains(REFRESH_MARKER));
        assert!(!done.contains("Test in progress"));
        assert!(!done.contains("Waiting for results"));
        assert_shared_controls(&done, f.snake_id);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn run_page_renders_partial_progress_when_a_game_is_gated(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let (arrived, release) = f.fake.set_gate(2);
        let run_id = f.start().await;

        let state = f.state.clone();
        let task = tokio::spawn(async move {
            crate::snake_test_run::execute_run(&state, run_id, BIG_BUDGET).await
        });
        tokio::time::timeout(Duration::from_secs(3), arrived)
            .await
            .expect("game 2 never started")
            .unwrap();

        let partial = f.owner_page(run_id).await;
        assert!(partial.contains(REFRESH_MARKER));
        assert!(partial.contains("GET /"));
        assert!(partial.contains("Sequencing Duel"));
        assert!(partial.contains("POST /start"));
        assert_eq!(partial.matches("Waiting for results…").count(), 2);
        assert!(!partial.contains("checks passed"));

        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("run did not finish")
            .unwrap()
            .unwrap();
        assert!(!f.fake.gate_expired());
        let done = f.owner_page(run_id).await;
        assert!(done.contains("All 13 checks passed."));
        assert!(!done.contains(REFRESH_MARKER));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn run_page_scopes_run_ids_to_the_snake(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let run_id = f.start().await;

        assert_eq!(
            f.get_run(Uuid::new_v4(), Some(f.owner_session))
                .await
                .status,
            StatusCode::NOT_FOUND
        );

        // The owner's second snake cannot read the first snake's run.
        let other_snake = seed_snake(&db, f.owner_id, f.fake.origin()).await;
        let reply = f
            .send(
                Method::GET,
                &format!("/battlesnakes/{other_snake}/test/{run_id}"),
                Some(f.owner_session),
            )
            .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);

        // Deleting the snake removes the run and its page.
        let outcome = battlesnake::delete_battlesnake(&db, f.snake_id, f.owner_id)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            battlesnake::DeleteBattlesnakeOutcome::Deleted
        ));
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(runs, 0);
        assert_eq!(
            f.get_run(run_id, Some(f.owner_session)).await.status,
            StatusCode::NOT_FOUND
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn error_state_renders_banner_without_refresh(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let run_id = f.start().await;
        sqlx::query("UPDATE snake_test_runs SET status = 'error', finished_at = now()")
            .execute(&db)
            .await
            .unwrap();

        let body = f.owner_page(run_id).await;
        assert!(
            body.contains("The test didn&#39;t finish (an arena-side error)")
                || body.contains("The test didn't finish (an arena-side error)"),
            "{body}"
        );
        assert!(!body.contains(REFRESH_MARKER));
        assert!(!body.contains("Test in progress"));
        assert!(!body.contains("Waiting for results"));
        assert_shared_controls(&body, f.snake_id);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn failure_banner_and_per_game_table(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        f.fake.script("/move", 1, 500, None);
        let run_id = f.start().await;
        f.run_to_end(run_id).await;

        let body = f.owner_page(run_id).await;
        assert!(body.contains("alert-danger"));
        assert!(
            body.contains(
                "1 of 13 checks failed — real games would break on: Sequencing Duel. See details below."
            ),
            "{body}"
        );
        assert!(body.contains("Failed"));
        assert!(!body.contains("checks passed"));

        // A wrong apiversion and a failing /start are warnings, not failures.
        let warn = FakeSnake::start(Duration::from_millis(0)).await;
        warn.set_info_response("2", "someone");
        warn.script("/start", 1, 500, None);
        sqlx::query("UPDATE battlesnakes SET url = $1 WHERE battlesnake_id = $2")
            .bind(warn.origin())
            .bind(f.snake_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE snake_test_runs SET status = 'finished'")
            .execute(&db)
            .await
            .unwrap();
        let run_id = f.start().await;
        f.run_to_end(run_id).await;
        let body = f.owner_page(run_id).await;
        assert!(
            body.contains(
                "Games will run, but 2 of 13 responses don&#39;t follow the Battlesnake API spec."
            ) || body.contains(
                "Games will run, but 2 of 13 responses don't follow the Battlesnake API spec."
            ),
            "{body}"
        );
        assert!(!body.contains("checks failed"));
        assert!(!body.contains("checks passed"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn proxy_fault_precedence(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let run_id = f.start().await;
        f.run_to_end(run_id).await;
        for (game_index, seq, status) in [(1, 0, "proxy_fault"), (2, 1, "snake_failure")] {
            let affected = sqlx::query(
                "UPDATE snake_test_run_calls SET status = $4
                 WHERE run_id = $1 AND game_index = $2 AND seq = $3",
            )
            .bind(run_id)
            .bind(game_index)
            .bind(seq)
            .bind(status)
            .execute(&db)
            .await
            .unwrap()
            .rows_affected();
            assert_eq!(affected, 1);
        }

        let body = f.owner_page(run_id).await;
        assert!(
            body.contains("1 engine proxy calls failed. Snake health is unknown"),
            "{body}"
        );
        assert!(!body.contains("checks failed — real games would break on"));
        assert!(!body.contains("checks passed"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn orphaned_page_recovers_by_post(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let old_run = f.start().await;
        sqlx::query("DELETE FROM jobs WHERE name = 'RunSnakeTestJob'")
            .execute(&db)
            .await
            .unwrap();

        let body = f.owner_page(old_run).await;
        assert_shared_controls(&body, f.snake_id);

        let reply = f.post_test(Some(f.owner_session)).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        let new_location = reply.location.unwrap();
        assert!(!new_location.ends_with(&old_run.to_string()));
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(job_count(&db).await, 1);
        assert_eq!(
            f.get_run(old_run, Some(f.owner_session)).await.status,
            StatusCode::NOT_FOUND
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn incomplete_finished_run_never_reports_success(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let run_id = f.start().await;
        f.run_to_end(run_id).await;
        sqlx::query("DELETE FROM snake_test_run_calls WHERE run_id = $1 AND game_index = 2")
            .bind(run_id)
            .execute(&db)
            .await
            .unwrap();

        let body = f.owner_page(run_id).await;
        assert!(body.contains("results are incomplete"), "{body}");
        assert!(!body.contains("checks passed"));
        assert!(!body.contains("alert-success"));
        assert!(!body.contains(REFRESH_MARKER));
        assert_shared_controls(&body, f.snake_id);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn stale_target_notice_after_edit(db: PgPool) {
        three_ladders(&db).await;
        let f = Fixture::new(db.clone()).await;
        let run_id = f.start().await;
        f.run_to_end(run_id).await;
        sqlx::query(
            "UPDATE battlesnakes SET url = 'http://127.0.0.1:1/changed' WHERE battlesnake_id = $1",
        )
        .bind(f.snake_id)
        .execute(&db)
        .await
        .unwrap();

        let body = f.owner_page(run_id).await;
        assert!(body.contains("Recorded target"));
        assert!(body.contains("Current target"));
        assert!(body.contains("The target has changed. Run the test again."));
        assert!(body.contains(f.fake.origin()));
        assert!(body.contains("http://127.0.0.1:1/changed"));
        assert!(!body.contains(REFRESH_MARKER));
    }
}

/// Compare regions (DEV-3693).
#[cfg(test)]
mod region_run_route_tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, header},
    };
    use tower::ServiceExt as _;

    use super::*;
    use crate::routes::test_support::{
        create_user_session, session_user_id, signed_session_cookie,
    };
    use crate::snake_region_run::test_util::{
        Seed, engine_region, region_job_count, run_statuses, seed_run,
    };

    const NAME: &str = "Slither & Sons";
    const ESCAPED_NAME: &str = "Slither &amp; Sons";
    const WEST: &str = "US-West (Oregon)";
    const EAST: &str = "US-East (Virginia)";
    const EUROPE: &str = "Europe (Frankfurt)";
    const REFRESH_MARKER: &str = "data-live-page-refresh";
    const TOKEN: &str = "route-test-token";
    const FAST: Seed = Seed::Moves(&[12, 11, 13, 12, 40]);
    const SLOW: Seed = Seed::Moves(&[96, 95, 97, 96, 140]);

    struct Fixture {
        app: axum::Router,
        state: AppState,
        db: PgPool,
        owner: Uuid,
        visitor: Uuid,
        snake_id: Uuid,
    }

    struct Reply {
        status: StatusCode,
        location: Option<String>,
        body: String,
    }

    impl Fixture {
        /// A private us-west1 snake, its owner and someone else.
        async fn new(db: PgPool) -> Self {
            let mut state = AppState::test_from_pool(db.clone());
            let config = std::sync::Arc::get_mut(&mut state.config).unwrap();
            config.engine_proxy.token = Some(TOKEN.to_string());
            let app = crate::routes::routes(state.clone())
                .expect("asset router")
                .into_router();
            let owner = create_user_session(&db, 74001, false).await;
            let visitor = create_user_session(&db, 74002, false).await;
            let snake_id = sqlx::query_scalar(
                "INSERT INTO battlesnakes (user_id, name, url, visibility)
                 VALUES ($1, $2, 'https://snake.example', 'private') RETURNING battlesnake_id",
            )
            .bind(session_user_id(&db, owner).await)
            .bind(NAME)
            .fetch_one(&db)
            .await
            .unwrap();
            Self {
                app,
                state,
                db,
                owner,
                visitor,
                snake_id,
            }
        }

        fn uri(&self, page: &str) -> String {
            format!("/battlesnakes/{}/{page}", self.snake_id)
        }

        async fn send(
            &self,
            method: Method,
            uri: &str,
            session: Option<Uuid>,
            form: &'static str,
        ) -> Reply {
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            if let Some(session_id) = session {
                request = request.header(
                    header::COOKIE,
                    format!(
                        "{}={}",
                        session::SESSION_COOKIE_NAME,
                        signed_session_cookie(&self.state, session_id)
                    ),
                );
            }
            let response = self
                .app
                .clone()
                .oneshot(request.body(Body::from(form)).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let location = response
                .headers()
                .get(header::LOCATION)
                .map(|value| value.to_str().unwrap().to_string());
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            Reply {
                status,
                location,
                body: String::from_utf8(body.to_vec()).unwrap(),
            }
        }

        /// POST as the owner; returns where the owner lands.
        async fn post(&self, page: &str, form: &'static str) -> String {
            let reply = self
                .send(Method::POST, &self.uri(page), Some(self.owner), form)
                .await;
            assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
            reply.location.unwrap()
        }

        async fn get(&self, uri: &str) -> String {
            let reply = self.send(Method::GET, uri, Some(self.owner), "").await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
            reply.body
        }

        /// The results page, after checking what must never be on it.
        async fn page(&self) -> String {
            let body = self.get(&self.uri("regions")).await;
            let proxies = &self.state.config.engine_proxy;
            for secret in [
                "cloud-run",
                "aws-",
                "AWS",
                "Google Cloud",
                TOKEN,
                &proxies.us_east4_url,
                &proxies.europe_west4_url,
            ] {
                assert!(!body.contains(secret), "{secret} in {body}");
            }
            let main = main_text(&body);
            assert!(
                !main
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| word == "Arena"),
                "{main}"
            );
            body
        }

        async fn seed(&self, status: &str, seeds: [Seed; 3]) {
            seed_run(&self.db, self.snake_id, status, seeds).await;
        }
    }

    /// The page's own text, without tags, from its heading on.
    fn main_text(body: &str) -> String {
        let start = body
            .find("Compare Regions: Slither &amp; Sons</h1>")
            .unwrap();
        let end = start + body[start..].find("Back to Profile").unwrap();
        let mut text = String::new();
        let mut in_tag = false;
        for c in body[start..end].chars() {
            match c {
                '<' => in_tag = true,
                '>' => in_tag = false,
                c if !in_tag => text.push(c),
                _ => {}
            }
        }
        text
    }

    /// One region's row, markup included.
    fn row<'a>(body: &'a str, region: &str) -> &'a str {
        let table = &body[body.find("region-results").expect("results table")..];
        table[..table.find("</table>").unwrap()]
            .split("<tr>")
            .find(|row| row.contains(region))
            .unwrap_or_else(|| panic!("no row for {region}"))
    }

    fn assert_row(body: &str, region: &str, must: &[&str], must_not: &[&str]) {
        let row = row(body, region);
        for text in must {
            assert!(row.contains(text), "{text} missing in {row}");
        }
        for text in must_not {
            assert!(!row.contains(text), "{text} in {row}");
        }
    }

    /// Exactly one of the page's messages is shown.
    fn assert_only_message(body: &str, expected: &str) {
        let text = main_text(body);
        assert!(text.contains(expected), "{expected} missing in {text}");
        let all = [
            "to find the region where it answers fastest.",
            "Comparison in progress.",
            "because of an error on our side",
            "URL or region has changed",
            "is the best region for",
            "is already in a good region",
            "None of our regions got a valid move",
            "so we can't compare",
        ];
        let shown: Vec<_> = all
            .into_iter()
            .filter(|message| text.contains(message))
            .collect();
        assert_eq!(shown.len(), 1, "{shown:?} in {text}");
    }

    fn assert_note(body: &str) {
        assert!(main_text(body).contains(
            "We sent the same board from each region, one call at a time. The time includes your snake's own thinking, so look at the difference between regions. Games allow 500 ms per move."
        ));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn only_the_owner_gets_in(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        f.seed("finished", [SLOW, FAST, SLOW]).await;
        for (method, page, form) in [
            (Method::GET, "regions", ""),
            (Method::POST, "regions", ""),
            (Method::POST, "regions/switch", "region=us-east4"),
        ] {
            for (session, status) in [
                (None, StatusCode::UNAUTHORIZED),
                (Some(f.visitor), StatusCode::FORBIDDEN),
            ] {
                let reply = f.send(method.clone(), &f.uri(page), session, form).await;
                assert_eq!(reply.status, status, "{method} {page}");
                assert!(!reply.body.contains("region-results"));
            }
            let unknown = format!("/battlesnakes/{}/{page}", Uuid::new_v4());
            let reply = f.send(method.clone(), &unknown, Some(f.owner), form).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method} {page}");
        }
        assert_eq!(run_statuses(&db).await, ["finished"]);
        assert_eq!(region_job_count(&db).await, 0);
        assert_eq!(engine_region(&db, f.snake_id).await, "us-west1");
        // The owner does get in.
        assert!(f.page().await.contains("region-results"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn opening_the_page_starts_nothing(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        let body = f.page().await;
        assert_only_message(
            &body,
            &format!(
                "We send the same board to {ESCAPED_NAME} from each engine region, one call at a time, to find the region where it answers fastest."
            ),
        );
        assert!(body.contains(">Compare regions</button>"));
        assert!(!body.contains("region-results"));
        assert!(!body.contains(REFRESH_MARKER));
        assert!(run_statuses(&db).await.is_empty());
        assert_eq!(region_job_count(&db).await, 0);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_press_starts_one_run_and_opens_it(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        for _ in 0..2 {
            assert_eq!(f.post("regions", "").await, f.uri("regions"));
            assert_eq!(run_statuses(&db).await, ["running"]);
            assert_eq!(region_job_count(&db).await, 1);
        }

        let body = f.page().await;
        assert_only_message(
            &body,
            "Comparison in progress. Results appear below as they come in, and this page refreshes automatically.",
        );
        assert!(body.contains(REFRESH_MARKER));
        assert!(body.contains(":running:0\""), "calls are in the key");
        assert!(!body.contains(">Compare regions</button>"));
        assert!(!body.contains(">Compare again</button>"));
        assert_row(&body, WEST, &["Current", "Waiting…"], &["Best"]);
        for region in [EAST, EUROPE] {
            assert_row(&body, region, &["Waiting…"], &["Current", "Best"]);
        }
        assert_note(&body);

        // Some calls are in: a region is measured, and the key has moved on.
        sqlx::query(
            "INSERT INTO snake_region_run_calls (run_id, seq, region, step, status, latency_ms, summary)
             SELECT run_id, n, 'us-west1', CASE n WHEN 0 THEN 'warmup' ELSE 'move' END,
                    'healthy', 20 + n, 'ok'
             FROM snake_region_runs, generate_series(0, 2) n",
        )
        .execute(&db)
        .await
        .unwrap();
        let body = f.page().await;
        assert!(body.contains(":running:3\""));
        assert_row(
            &body,
            WEST,
            &["22 ms", "2 of 2"],
            &["Waiting", "Not fully measured", "Best"],
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn either_run_keeps_the_other_kind_waiting(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        let test_runs = async || -> i64 {
            sqlx::query_scalar("SELECT count(*) FROM snake_test_runs")
                .fetch_one(&db)
                .await
                .unwrap()
        };
        f.post("regions", "").await;
        assert_eq!(f.post("test", "").await, f.uri("profile"));
        assert_eq!(test_runs().await, 0);
        let profile = f.get(&f.uri("profile")).await;
        let wait = format!(
            "A region comparison is in progress for {ESCAPED_NAME}. Wait for it to finish, then run Test Snake."
        );
        assert_eq!(profile.matches(&wait).count(), 1, "{profile}");

        sqlx::raw_sql("DELETE FROM jobs; DELETE FROM snake_region_runs")
            .execute(&db)
            .await
            .unwrap();
        assert!(f.post("test", "").await.starts_with(&f.uri("test/")));
        assert_eq!(f.post("regions", "").await, f.uri("profile"));
        assert!(run_statuses(&db).await.is_empty());
        assert_eq!(test_runs().await, 1);
        let profile = f.get(&f.uri("profile")).await;
        let wait = format!(
            "A Test Snake run is in progress for {ESCAPED_NAME}. Wait for it to finish, then compare regions."
        );
        assert_eq!(profile.matches(&wait).count(), 1, "{profile}");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_better_region_gets_a_switch_button(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        f.seed(
            "finished",
            [SLOW, FAST, Seed::Moves(&[15, 15, 15, 15, 501])],
        )
        .await;
        let body = f.page().await;
        assert_only_message(
            &body,
            &format!(
                "{EAST} is the best region for {ESCAPED_NAME}: about 12 ms per move, against 96 ms in {WEST}, where it plays now."
            ),
        );
        assert!(body.contains(&format!(">Switch to {EAST}</button>")));
        assert!(body.contains("name=\"region\" value=\"us-east4\""));
        assert!(body.contains(&format!("action=\"{}\"", f.uri("regions/switch"))));
        assert!(body.contains(">Compare again</button>"));
        assert!(!body.contains(REFRESH_MARKER));
        assert_row(
            &body,
            WEST,
            &["Current", "96 ms", "140 ms", "5 of 5"],
            &["Best"],
        );
        assert_row(
            &body,
            EAST,
            &["Best", "12 ms", "40 ms", "5 of 5"],
            &["Current"],
        );
        assert_row(
            &body,
            EUROPE,
            &["15 ms", "501 ms", "4 of 5"],
            &["Best", "Current"],
        );
        assert_note(&body);

        // The current region doesn't work at all.
        f.seed(
            "finished",
            [Seed::Failed("<b>Timed out</b>"), SLOW, Seed::NotCalled],
        )
        .await;
        let body = f.page().await;
        assert_only_message(
            &body,
            &format!(
                "{EAST} is the best region for {ESCAPED_NAME}: about 96 ms per move. It gave no valid answer in {WEST}, where it plays now."
            ),
        );
        assert!(body.contains(&format!(">Switch to {EAST}</button>")));
        assert_row(
            &body,
            WEST,
            &["Current", "Failed: &lt;b&gt;Timed out&lt;/b&gt;"],
            &["Not fully measured", "3 ms"],
        );
        assert_row(
            &body,
            EUROPE,
            &["Not fully measured", "0 of 0", "—"],
            &["Best"],
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn other_verdicts_offer_no_switch(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        let broken = Seed::Failed("Returned non-success HTTP status 403");
        let cases = [
            (
                [FAST, SLOW, SLOW],
                format!("{ESCAPED_NAME} is already in a good region."),
            ),
            (
                [broken; 3],
                format!(
                    "None of our regions got a valid move from {ESCAPED_NAME}. Run Test Snake to see what's wrong."
                ),
            ),
            (
                [Seed::Moves(&[12, 12]), FAST, SLOW],
                format!("We couldn't fully measure {WEST}, so we can't compare. Try again in a few minutes."),
            ),
            (
                [broken, Seed::Fault, broken],
                "We couldn't fully measure every region, so we can't compare. Try again in a few minutes."
                    .to_string(),
            ),
        ];
        for (i, (seeds, text)) in cases.into_iter().enumerate() {
            f.seed("finished", seeds).await;
            let body = f.page().await;
            assert_only_message(&body, &text);
            assert_note(&body);
            assert!(!body.contains("Switch to"), "{text}");
            assert!(body.contains(">Compare again</button>"), "{text}");
            // Only the "nothing works" page sends the owner to Test Snake.
            let test_form = format!("action=\"{}\"", f.uri("test"));
            assert_eq!(body.contains(&test_form), i == 1, "{text}");
            assert_eq!(body.contains(">Test Snake</button>"), i == 1, "{text}");
        }
        // The last one's proxy fault keeps its details to itself.
        assert_row(
            &f.page().await,
            EAST,
            &["Couldn't measure this region right now"],
            &[" ms", "502", "Failed", "Not fully measured"],
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_failed_run_can_be_repeated(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        // A run without a job is as dead as one that was marked.
        for status in ["error", "running"] {
            f.seed(status, [FAST, SLOW, Seed::NotCalled]).await;
            let body = f.page().await;
            assert_only_message(
                &body,
                "The comparison didn't finish because of an error on our side. Run it again.",
            );
            assert!(body.contains(">Compare regions</button>"));
            assert!(!body.contains(REFRESH_MARKER));
            assert_row(&body, WEST, &["Current", "12 ms"], &["Best"]);
            assert_row(&body, EUROPE, &["Not fully measured"], &["Waiting"]);
        }
        f.post("regions", "").await;
        assert!(f.page().await.contains(REFRESH_MARKER));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_changed_snake_needs_a_new_run(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        for change in [
            "UPDATE battlesnakes SET url = 'https://elsewhere.example'",
            "UPDATE battlesnakes SET engine_region = 'europe-west4'",
        ] {
            for status in ["finished", "error"] {
                f.seed(status, [SLOW, FAST, SLOW]).await;
                sqlx::raw_sql(change).execute(&db).await.unwrap();
                let body = f.page().await;
                assert_only_message(
                    &body,
                    &format!(
                        "{ESCAPED_NAME}'s URL or region has changed since this comparison. Run a new one."
                    ),
                );
                assert!(!body.contains("Switch to"));
                assert!(body.contains(">Compare regions</button>"));
                for region in [WEST, EAST, EUROPE] {
                    assert_row(&body, region, &["5 of 5"], &["Current", "Best"]);
                }
                sqlx::raw_sql(
                    "UPDATE battlesnakes SET url = 'https://snake.example', engine_region = 'us-west1'",
                )
                .execute(&db)
                .await
                .unwrap();
            }
        }

        // A run that is going keeps refreshing until it notices.
        f.post("regions", "").await;
        sqlx::raw_sql("UPDATE battlesnakes SET url = 'https://elsewhere.example'")
            .execute(&db)
            .await
            .unwrap();
        let body = f.page().await;
        assert!(body.contains("URL or region has changed"));
        assert!(body.contains(REFRESH_MARKER));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn switching_lands_on_the_profile(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        f.seed("finished", [SLOW, FAST, SLOW]).await;
        let refused = format!(
            "Nothing was changed: that recommendation for {ESCAPED_NAME} is no longer current. Compare regions again."
        );
        let switched = format!(
            "New games now call {ESCAPED_NAME} from {EAST}. Games already running stay where they started."
        );
        for (form, region, message) in [
            ("region=europe-west4", "us-west1", &refused),
            ("region=mars", "us-west1", &refused),
            ("", "us-west1", &refused),
            ("region=us-east4", "us-east4", &switched),
            ("region=us-east4", "us-east4", &refused),
        ] {
            assert_eq!(f.post("regions/switch", form).await, f.uri("profile"));
            assert_eq!(engine_region(&db, f.snake_id).await, region, "{form}");
            let profile = f.get(&f.uri("profile")).await;
            assert_eq!(profile.matches(message.as_str()).count(), 1, "{profile}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn profile_and_forms_point_to_the_page(db: PgPool) {
        let f = Fixture::new(db.clone()).await;
        sqlx::raw_sql(
            "UPDATE battlesnakes SET visibility = 'public', engine_region = 'europe-west4'",
        )
        .execute(&db)
        .await
        .unwrap();
        let button = format!("action=\"{}\"", f.uri("regions"));
        let own = f.get(&f.uri("profile")).await;
        assert!(own.contains(&button));
        assert!(own.contains(EUROPE));
        assert!(!own.contains("Netherlands"));
        for session in [None, Some(f.visitor)] {
            let reply = f.send(Method::GET, &f.uri("profile"), session, "").await;
            assert_eq!(reply.status, StatusCode::OK);
            assert!(reply.body.contains(ESCAPED_NAME));
            assert!(!reply.body.contains(&button));
        }

        let hint = "Pick the region closest to where your snake is hosted. Not sure? ";
        let link = format!("<a href=\"{}\">Compare regions</a>", f.uri("regions"));
        let create = "Create your snake, then use Compare regions on its page.";
        let edit_form = f.get(&f.uri("edit")).await;
        assert!(edit_form.contains(&format!("{hint}{link}")));
        assert!(!edit_form.contains(create));
        let new_form = f.get("/battlesnakes/new").await;
        assert!(new_form.contains(&format!("{hint}{create}")));
        assert!(!new_form.contains("/regions\""));
    }
}
