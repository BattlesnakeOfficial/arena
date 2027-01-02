//! Player docs pages under `/docs`: one explicit route per page and section
//! listing. Content and rendering live in `arena::player_docs`; this module
//! adds the navigation and the site shell. `/docs/api` is a different page
//! with its own route (`api_docs`).

use std::{collections::HashMap, sync::LazyLock};

use arena::player_docs::{DOC_PAGES, DocSection, NavEntry, RenderedDoc, SECTIONS, href, render};
use axum::{
    response::{IntoResponse, Response},
    routing::get,
};
use maud::{Markup, PreEscaped, html};

use crate::{components::page_factory::PageFactory, state::AppState};

/// Every page by slug, rendered once per process.
static RENDERED: LazyLock<HashMap<&'static str, RenderedDoc>> = LazyLock::new(|| {
    DOC_PAGES
        .iter()
        .map(|page| {
            let doc = render(page, &|name| {
                crate::arena_assets::asset_url(name).to_string()
            });
            (page.slug, doc)
        })
        .collect()
});

/// Slugs of every docs page and section listing.
#[cfg(test)]
pub fn all_slugs() -> Vec<&'static str> {
    DOC_PAGES
        .iter()
        .map(|page| page.slug)
        .chain(SECTIONS.iter().filter_map(|section| section.listing))
        .collect()
}

pub fn register(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    for page in DOC_PAGES {
        router = router.route(
            &href(page.slug),
            get(move |page_factory: PageFactory| async move { doc_page(page_factory, page.slug) }),
        );
    }
    for section in SECTIONS {
        if let Some(slug) = section.listing {
            router = router.route(
                &href(slug),
                get(move |page_factory: PageFactory| async move {
                    listing_page(page_factory, section, slug)
                }),
            );
        }
    }
    router
}

fn doc_page(page_factory: PageFactory, slug: &'static str) -> Response {
    let Some(doc) = RENDERED.get(slug) else {
        return super::render_not_found(page_factory);
    };
    let content = layout(slug, &html! { (PreEscaped(doc.html.as_str())) });
    let page = page_factory.create_page(doc.title.clone(), Box::new(content));
    match &doc.description {
        Some(description) => page.with_description(description.as_str()).into_response(),
        None => page.into_response(),
    }
}

fn listing_page(
    page_factory: PageFactory,
    section: &'static DocSection,
    slug: &'static str,
) -> Response {
    let content = layout(slug, &listing(section));
    page_factory
        .create_page(section.label.to_string(), Box::new(content))
        .into_response()
}

fn listing(section: &DocSection) -> Markup {
    html! {
        h1 { (section.label) }
        ul class="docs-listing" {
            @for entry in section.entries {
                @let (label, href) = entry_link(entry);
                li {
                    a href=(href) { (label) }
                    @if let Some(description) = entry_description(entry) {
                        p { (description) }
                    }
                }
            }
        }
    }
}

fn layout(current_slug: &str, article: &Markup) -> Markup {
    html! {
        div class="docs-layout" {
            aside class="docs-sidebar" { (nav_links(current_slug)) }
            details class="docs-menu" {
                summary class="docs-menu-summary" { "Docs menu" }
                (nav_links(current_slug))
            }
            article class="docs-body" data-testid="docs-body" { (article) }
        }
    }
}

/// The docs navigation. Rendered twice per page: in the desktop sidebar and
/// in the phone menu.
fn nav_links(current_slug: &str) -> Markup {
    let current = href(current_slug);
    html! {
        nav class="docs-nav" aria-label="Docs" {
            (nav_link(&page_title(""), &href(""), &current))
            @for section in SECTIONS {
                @if let Some(listing) = section.listing {
                    div class="docs-nav-label" {
                        (nav_link(section.label, &href(listing), &current))
                    }
                } @else {
                    div class="docs-nav-label" { (section.label) }
                }
                ul {
                    @for entry in section.entries {
                        @let (label, href) = entry_link(entry);
                        li { (nav_link(&label, &href, &current)) }
                    }
                }
            }
        }
    }
}

fn nav_link(label: &str, href: &str, current: &str) -> Markup {
    html! {
        a href=(href) aria-current=[(href == current).then_some("page")] { (label) }
    }
}

fn page_title(slug: &str) -> String {
    RENDERED
        .get(slug)
        .map_or_else(|| slug.to_string(), |doc| doc.title.clone())
}

/// An entry's label and destination.
fn entry_link(entry: &NavEntry) -> (String, String) {
    match entry {
        NavEntry::Page(slug) => (page_title(slug), href(slug)),
        NavEntry::Link { label, href } => ((*label).to_string(), (*href).to_string()),
    }
}

fn entry_description(entry: &NavEntry) -> Option<&'static str> {
    match entry {
        NavEntry::Page(slug) => RENDERED.get(slug)?.description.as_deref(),
        NavEntry::Link { .. } => None,
    }
}
