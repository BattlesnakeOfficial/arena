//! Route-level tests for the player docs: every page and listing is served
//! in the site shell, and every link in the docs layout (sidebar, phone menu
//! and article) lands somewhere that answers as expected.

use std::collections::{BTreeMap, BTreeSet};

use arena::player_docs::href;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::routes::{docs::all_slugs, redirects::REDIRECTS};
use crate::state::AppState;

const ORIGIN: &str = "https://arena.battlesnake.com";
/// Pages that ask a signed-out visitor to sign in.
const SIGN_IN_PATHS: [&str; 2] = ["/battlesnakes/new", "/games/new"];
/// Community short links the docs use.
const SHORT_LINKS: [&str; 2] = ["/discord", "/feedback"];
/// Existing pages the docs navigation links to.
const NAV_LINKS: [&str; 4] = ["/docs/api", "/conduct", "/privacy", "/terms"];

struct Answer {
    status: StatusCode,
    location: Option<String>,
    body: Vec<u8>,
}

async fn get(state: &AppState, path: &str) -> Answer {
    let response = crate::routes::routes(state.clone())
        .expect("asset router")
        .into_router()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .map(|value| value.to_str().unwrap().to_string());
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Answer {
        status,
        location,
        body,
    }
}

async fn get_page(state: &AppState, path: &str) -> String {
    let answer = get(state, path).await;
    assert_eq!(answer.status, StatusCode::OK, "{path}");
    String::from_utf8(answer.body).unwrap()
}

/// The part of `html` from `start` through the first `end` after it.
fn slice<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
    let from = html.find(start).unwrap_or_else(|| panic!("no {start}"));
    let len = html[from..]
        .find(end)
        .unwrap_or_else(|| panic!("no {end} after {start}"));
    &html[from..from + len + end.len()]
}

fn sidebar(layout: &str) -> &str {
    slice(layout, "<aside class=\"docs-sidebar\">", "</aside>")
}

fn menu(layout: &str) -> &str {
    slice(layout, "<details class=\"docs-menu\">", "</details>")
}

fn attribute_values<'a>(html: &'a str, attribute: &str) -> Vec<&'a str> {
    html.split(attribute)
        .skip(1)
        .filter_map(|rest| rest.split_once('"'))
        .map(|(value, _)| value)
        .collect()
}

/// Page path and docs layout HTML of every docs page and listing. Leaves out
/// the site header and footer.
async fn all_layouts(state: &AppState) -> Vec<(String, String)> {
    let mut layouts = Vec::new();
    for slug in all_slugs() {
        let path = href(slug);
        let html = get_page(state, &path).await;
        let layout = slice(&html, "<div class=\"docs-layout\">", "</article>");
        layouts.push((path, layout.to_string()));
    }
    layouts
}

/// Every distinct path on this site linked from the layouts, without its
/// fragment, and one page that links to it.
fn linked_paths(layouts: &[(String, String)]) -> BTreeMap<String, String> {
    let mut paths = BTreeMap::new();
    for (page, layout) in layouts {
        for target in attribute_values(layout, " href=\"") {
            let target = target.split('#').next().unwrap_or_default();
            let path = match target.strip_prefix(ORIGIN) {
                Some("") => "/",
                Some(path) => path,
                None => target,
            };
            if path.starts_with('/') {
                paths.entry(path.to_string()).or_insert(page.clone());
            }
        }
    }
    paths
}

/// Requests every linked path signed out and reports each one that doesn't
/// answer exactly as expected.
async fn link_problems(state: &AppState, layouts: &[(String, String)]) -> Vec<String> {
    let mut problems = Vec::new();
    for (path, page) in linked_paths(layouts) {
        let expected = if SIGN_IN_PATHS.contains(&path.as_str()) {
            (StatusCode::UNAUTHORIZED, None)
        } else if SHORT_LINKS.contains(&path.as_str()) {
            let target = REDIRECTS
                .iter()
                .find(|(link, _)| *link == path)
                .map(|(_, target)| (*target).to_string());
            assert!(target.is_some(), "{path} is a short link");
            (StatusCode::TEMPORARY_REDIRECT, target)
        } else {
            (StatusCode::OK, None)
        };
        let answer = get(state, &path).await;
        let actual = (answer.status, answer.location);
        if actual != expected {
            problems.push(format!(
                "{page} links to {path}: got {actual:?}, expected {expected:?}"
            ));
        }
    }
    problems
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn every_page_and_listing_renders_in_the_site_shell(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let slugs = all_slugs();
    assert_eq!(slugs.len(), 29);
    for slug in slugs {
        let path = href(slug);
        let html = get_page(&state, &path).await;
        assert!(html.contains("name=\"viewport\""), "{path}");
        assert!(html.contains("aria-label=\"Battlesnake — home\""), "{path}");
        assert!(html.contains("data-testid=\"docs-body\""), "{path}");

        // The current page is marked once in each copy of the navigation,
        // and its label there is the page title.
        let layout = slice(&html, "<div class=\"docs-layout\">", "</article>");
        let marker = format!("<a href=\"{path}\" aria-current=\"page\">");
        for nav in [sidebar(layout), menu(layout)] {
            assert_eq!(nav.matches("aria-current").count(), 1, "{path}");
            let label = slice(nav, &marker, "</a>");
            let label = label
                .trim_start_matches(marker.as_str())
                .trim_end_matches("</a>");
            assert!(
                html.contains(&format!("<title>{label} — Battlesnake</title>")),
                "{path} is titled {label}"
            );
        }
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn docs_index_replaced_the_redirect(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let answer = get(&state, "/docs").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.location, None);
    let html = String::from_utf8(answer.body).unwrap();
    assert!(html.contains("<title>What is Battlesnake? — Battlesnake</title>"));
    assert!(html.contains(
        "content=\"Battlesnake is a competitive programming game where your code is the controller.\""
    ));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn listings_link_their_pages(db: PgPool) {
    let state = AppState::test_from_pool(db);
    for (path, heading, page, description) in [
        (
            "/docs/getting-started",
            "<h1>Getting Started</h1>",
            "<a href=\"/docs/rules\">Game Rules</a>",
            Some("<p>Gameplay rules for Battlesnake.</p>"),
        ),
        (
            "/docs/maps",
            "<h1>Maps</h1>",
            "<a href=\"/docs/maps/royale\">Royale</a>",
            None,
        ),
    ] {
        let html = get_page(&state, path).await;
        let article = slice(&html, "data-testid=\"docs-body\"", "</article>");
        assert!(article.contains(heading), "{path}");
        assert!(article.contains(page), "{path}");
        match description {
            Some(description) => assert!(article.contains(description), "{path}"),
            None => assert!(!article.contains("<p>"), "{path}"),
        }
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn rest_api_reference_keeps_its_path(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let html = get_page(&state, "/docs/api").await;
    assert!(html.contains("data-testid=\"api-docs\""));
    assert!(!html.contains("docs-layout"));

    let webhooks = get_page(&state, "/docs/api/introduction").await;
    assert!(webhooks.contains("docs-layout"));
    assert!(!webhooks.contains("data-testid=\"api-docs\""));
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn unknown_docs_paths_are_not_found(db: PgPool) {
    let state = AppState::test_from_pool(db);
    for path in ["/docs/nope", "/docs/policies/terms"] {
        let answer = get(&state, path).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        let html = String::from_utf8(answer.body).unwrap();
        assert!(html.contains("404 — Page not found"), "{path}");
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn every_link_in_the_docs_layout_works(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let layouts = all_layouts(&state).await;
    assert_eq!(link_problems(&state, &layouts).await, Vec::<String>::new());

    // An empty or partial scan must not pass.
    let paths = linked_paths(&layouts);
    for path in SIGN_IN_PATHS.iter().chain(&SHORT_LINKS) {
        assert!(paths.contains_key(*path), "{path} was not scanned");
    }
    for (page, layout) in &layouts {
        for nav in [sidebar(layout), menu(layout)] {
            for target in NAV_LINKS {
                assert!(
                    nav.contains(&format!("href=\"{target}\"")),
                    "{page} navigation has no {target}"
                );
            }
        }
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn broken_menu_links_are_reported(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let html = get_page(&state, "/docs/rules").await;
    let layout = slice(&html, "<div class=\"docs-layout\">", "</article>");

    for nav in [menu(layout), sidebar(layout)] {
        let broken_nav = nav.replace("href=\"/terms\"", "href=\"/termz\"");
        assert_ne!(broken_nav, nav);
        let broken = layout.replace(nav, &broken_nav);
        assert_eq!(broken.matches("/termz").count(), 1);

        let problems = link_problems(&state, &[("/docs/rules".to_string(), broken)]).await;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("/termz"), "{problems:?}");
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn every_docs_image_is_served(db: PgPool) {
    let state = AppState::test_from_pool(db);
    let layouts = all_layouts(&state).await;
    let images: BTreeSet<&str> = layouts
        .iter()
        .flat_map(|(_, layout)| attribute_values(layout, "<img src=\""))
        .collect();
    assert_eq!(images.len(), 24);
    for src in images {
        let answer = get(&state, src).await;
        assert_eq!(answer.status, StatusCode::OK, "{src}");
        assert!(!answer.body.is_empty(), "{src}");
    }
}
