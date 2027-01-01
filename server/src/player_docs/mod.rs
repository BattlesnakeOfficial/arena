//! Player docs: the markdown pages served under `/docs`.
//!
//! The pages in `content/` were copied from `BattlesnakeOfficial/docs` at
//! commit `c7c20c39110c956c7e6196193698d3ace7ad9c82`. Their Docusaurus-only
//! syntax was converted once, at copy time, to GitHub-flavored markdown, and
//! their internal links were rewritten to final site paths. Only image paths
//! (`/img/<name>`) are resolved here, because asset URLs are hashed.
//!
//! Raw HTML in the markdown passes straight through to the page. That is safe
//! only because every file is committed to this repository: never feed user
//! content to [`render`].

use std::collections::HashMap;

use maud::html;
use pulldown_cmark::{
    BlockQuoteKind, CodeBlockKind, CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};

#[cfg(test)]
mod tests;

/// One served page. The slug is the page's path on the old docs site, so old
/// URLs map one to one; `""` is the index.
pub struct DocPage {
    pub slug: &'static str,
    source: &'static str,
}

/// An entry in a navigation section.
pub enum NavEntry {
    /// A docs page, by slug. Its label is the page title.
    Page(&'static str),
    /// A page elsewhere on the site that already covers the topic.
    Link {
        label: &'static str,
        href: &'static str,
    },
}

/// A navigation group. Owns the order of its entries.
pub struct DocSection {
    pub label: &'static str,
    /// Slug of the section's listing page, if it has one.
    pub listing: Option<&'static str>,
    pub entries: &'static [NavEntry],
}

/// A page rendered from its markdown.
pub struct RenderedDoc {
    pub title: String,
    pub description: Option<String>,
    pub html: String,
}

macro_rules! doc_pages {
    ($($slug:literal => $file:literal),+ $(,)?) => {
        &[$(DocPage {
            slug: $slug,
            source: include_str!(concat!("content/", $file)),
        }),+]
    };
}

pub static DOC_PAGES: &[DocPage] = doc_pages![
    "" => "index.md",
    "quickstart" => "quickstart.md",
    "starter-projects" => "starter-projects.md",
    "rules" => "rules.md",
    "faq" => "faq.md",
    "api/introduction" => "api/introduction.md",
    "api/webhooks" => "api/webhooks.md",
    "api/example-move" => "api/example-move.md",
    "api/objects/game" => "api/objects/game.md",
    "api/objects/ruleset" => "api/objects/ruleset.md",
    "api/objects/ruleset-settings" => "api/objects/ruleset-settings.md",
    "api/objects/board" => "api/objects/board.md",
    "api/objects/battlesnake" => "api/objects/battlesnake.md",
    "maps/standard" => "maps/standard.md",
    "maps/royale" => "maps/royale.md",
    "maps/constrictor" => "maps/constrictor.md",
    "maps/snail-mode" => "maps/snail-mode.md",
    "guides/season-1" => "guides/season-1.md",
    "guides/customizations" => "guides/customizations.md",
    "guides/leaderboards" => "guides/leaderboards.md",
    "guides/tournaments" => "guides/tournaments.md",
    "guides/engine-regions" => "guides/engine-regions.md",
    "guides/competitive-play" => "guides/competitive-play.md",
    "guides/hosting-suggestions" => "guides/hosting-suggestions.md",
    "guides/useful-algorithms" => "guides/useful-algorithms.md",
    "policies/mission" => "policies/mission.md",
    "policies/diversity" => "policies/diversity.md",
];

pub static SECTIONS: &[DocSection] = &[
    DocSection {
        label: "Getting Started",
        listing: Some("getting-started"),
        entries: &[
            NavEntry::Page("quickstart"),
            NavEntry::Page("starter-projects"),
            NavEntry::Page("rules"),
            NavEntry::Page("faq"),
        ],
    },
    // The webhooks a snake answers. `/docs/api` is the site's own REST API
    // reference, a different thing, so no page or listing may use slug `api`.
    DocSection {
        label: "Webhook API",
        listing: None,
        entries: &[
            NavEntry::Page("api/introduction"),
            NavEntry::Page("api/webhooks"),
            NavEntry::Page("api/example-move"),
            NavEntry::Link {
                label: "REST API Reference",
                href: "/docs/api",
            },
        ],
    },
    DocSection {
        label: "Webhook API Objects",
        listing: None,
        entries: &[
            NavEntry::Page("api/objects/game"),
            NavEntry::Page("api/objects/ruleset"),
            NavEntry::Page("api/objects/ruleset-settings"),
            NavEntry::Page("api/objects/board"),
            NavEntry::Page("api/objects/battlesnake"),
        ],
    },
    DocSection {
        label: "Maps",
        listing: Some("maps"),
        entries: &[
            NavEntry::Page("maps/standard"),
            NavEntry::Page("maps/royale"),
            NavEntry::Page("maps/constrictor"),
            NavEntry::Page("maps/snail-mode"),
        ],
    },
    DocSection {
        label: "Guides",
        listing: None,
        entries: &[
            NavEntry::Page("guides/season-1"),
            NavEntry::Page("guides/customizations"),
            NavEntry::Page("guides/leaderboards"),
            NavEntry::Page("guides/tournaments"),
            NavEntry::Page("guides/engine-regions"),
            NavEntry::Page("guides/competitive-play"),
            NavEntry::Page("guides/hosting-suggestions"),
            NavEntry::Page("guides/useful-algorithms"),
        ],
    },
    DocSection {
        label: "Policies",
        listing: None,
        entries: &[
            NavEntry::Page("policies/mission"),
            NavEntry::Link {
                label: "Code of Conduct",
                href: "/conduct",
            },
            NavEntry::Page("policies/diversity"),
            NavEntry::Link {
                label: "Privacy Policy",
                href: "/privacy",
            },
            NavEntry::Link {
                label: "Terms of Service",
                href: "/terms",
            },
        ],
    },
];

/// Site path of a page or listing slug.
pub fn href(slug: &str) -> String {
    if slug.is_empty() {
        "/docs".to_string()
    } else {
        format!("/docs/{slug}")
    }
}

/// Render a page. `asset_url` maps a static file name such as
/// `docs/royale_game.png` to its public URL.
pub fn render(page: &DocPage, asset_url: &dyn Fn(&str) -> String) -> RenderedDoc {
    let (frontmatter, body) = split_frontmatter(page.source);

    // Listed explicitly: `Options::all()` also enables YAML metadata blocks,
    // which silently swallow content between `---` lines.
    let options = Options::ENABLE_TABLES | Options::ENABLE_GFM;
    let events: Vec<Event> = Parser::new_ext(body, options).collect();

    let h1 = first_h1_text(&events);
    let title = frontmatter_value(frontmatter, "title")
        .or_else(|| h1.clone())
        .unwrap_or_else(|| page.slug.to_string());

    let mut html = String::new();
    if h1.is_none() {
        html.push_str(&html! { h1 { (title) } }.into_string());
        html.push('\n');
    }
    pulldown_cmark::html::push_html(&mut html, rewrite(events, asset_url).into_iter());

    RenderedDoc {
        title,
        description: frontmatter_value(frontmatter, "description"),
        html,
    }
}

/// Split leading `---` frontmatter from the body.
fn split_frontmatter(source: &str) -> (&str, &str) {
    source
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .unwrap_or(("", source))
}

fn frontmatter_value(frontmatter: &str, key: &str) -> Option<String> {
    frontmatter
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim() == key)
        .map(|(_, value)| value.trim().trim_matches(['\'', '"']).to_string())
}

fn first_h1_text(events: &[Event]) -> Option<String> {
    let start = events.iter().position(|event| {
        matches!(
            event,
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            })
        )
    })?;
    Some(heading_text(&events[start + 1..]))
}

/// Text from the events following a heading's start, up to its end.
fn heading_text(events: &[Event]) -> String {
    events
        .iter()
        .take_while(|event| !matches!(event, Event::End(TagEnd::Heading(_))))
        .filter_map(|event| match event {
            Event::Text(text) | Event::Code(text) => Some(text.as_ref()),
            _ => None,
        })
        .collect()
}

/// Heading id by Docusaurus's rules, so old `#fragment` links keep working.
fn slugify(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// `slug` the first time it is seen on a page, then `slug-1`, `slug-2`, ...
fn unique_id(seen: &mut HashMap<String, usize>, slug: String) -> String {
    let count = seen.entry(slug.clone()).or_insert(0);
    let id = if *count == 0 {
        slug
    } else {
        format!("{slug}-{count}")
    };
    *count += 1;
    id
}

fn rewrite<'a>(events: Vec<Event<'a>>, asset_url: &dyn Fn(&str) -> String) -> Vec<Event<'a>> {
    let heading_texts: Vec<Option<String>> = events
        .iter()
        .enumerate()
        .map(|(index, event)| match event {
            Event::Start(Tag::Heading { level, .. }) if *level != HeadingLevel::H1 => {
                Some(heading_text(&events[index + 1..]))
            }
            _ => None,
        })
        .collect();

    let mut seen_ids = HashMap::new();
    let mut out = Vec::with_capacity(events.len() + 16);
    for (event, heading) in events.into_iter().zip(heading_texts) {
        match event {
            Event::Start(Tag::Heading {
                level,
                id,
                classes,
                attrs,
            }) => {
                let id = heading
                    .map(|text| CowStr::from(unique_id(&mut seen_ids, slugify(&text))))
                    .or(id);
                out.push(Event::Start(Tag::Heading {
                    level,
                    id,
                    classes,
                    attrs,
                }));
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let dest_url = match dest_url.strip_prefix("/img/") {
                    Some(name) => CowStr::from(asset_url(&format!("docs/{name}"))),
                    None => dest_url,
                };
                out.push(Event::Start(Tag::Image {
                    link_type,
                    dest_url,
                    title,
                    id,
                }));
            }
            Event::Start(Tag::BlockQuote(Some(kind))) => {
                let label = note_label(kind);
                out.push(raw(format!(
                    "<aside class=\"docs-note docs-note-{label}\">\
                     <p class=\"docs-note-label\">{label}</p>\n"
                )));
            }
            Event::End(TagEnd::BlockQuote(Some(_))) => out.push(raw("</aside>\n".to_string())),
            Event::Start(Tag::CodeBlock(kind)) => {
                if let Some(title) = code_title(&kind) {
                    let title = html! { div class="docs-code-title" { (title) } };
                    out.push(raw(title.into_string()));
                }
                out.push(Event::Start(Tag::CodeBlock(kind)));
            }
            // The original table events stay: the HTML writer tracks its
            // header/body state from them.
            Event::Start(Tag::Table(alignments)) => {
                out.push(raw(
                    "<div class=\"table-scroll\" tabindex=\"0\">".to_string()
                ));
                out.push(Event::Start(Tag::Table(alignments)));
            }
            Event::End(TagEnd::Table) => {
                out.push(Event::End(TagEnd::Table));
                out.push(raw("</div>\n".to_string()));
            }
            other => out.push(other),
        }
    }
    out
}

fn raw<'a>(html: String) -> Event<'a> {
    Event::Html(CowStr::from(html))
}

fn note_label(kind: BlockQuoteKind) -> &'static str {
    match kind {
        BlockQuoteKind::Note => "info",
        BlockQuoteKind::Tip => "tip",
        BlockQuoteKind::Important => "important",
        BlockQuoteKind::Warning => "warning",
        BlockQuoteKind::Caution => "caution",
    }
}

/// The title in a fence info string such as `json title="200 OK"`.
fn code_title<'a>(kind: &'a CodeBlockKind) -> Option<&'a str> {
    let CodeBlockKind::Fenced(info) = kind else {
        return None;
    };
    let (_, rest) = info.split_once("title=\"")?;
    rest.split_once('"').map(|(title, _)| title)
}
