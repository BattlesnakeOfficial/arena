//! The share-tools partial for public share pages (DEV-2866): the
//! share-actions block and the social post links. Shared by the
//! achievement share page today and the challenge/moment/set share
//! pages later (PR 3 of the Season 1 share push). UI only — every
//! page-specific value is a parameter.
use maud::{Markup, html};

/// One download affordance rendered inside the share-actions block.
/// share-card.ts counts a click on any `[data-share-download]` anchor
/// as the `download` share action — including downloads the page
/// renders outside this block (e.g. the achievement clip).
pub struct ShareDownload<'a> {
    /// Where the download points (e.g. the OG card path).
    pub href: &'a str,
    /// Value of the `download` attribute (the saved filename).
    pub filename: &'a str,
    /// Button label, e.g. "Download Card".
    pub label: &'a str,
}

/// The share-tools block: native sheet, link input, copy, downloads,
/// and the Bluesky/X post links. `page_url` is the page's absolute URL
/// (copy-input value and the URL baked into the post intents);
/// `share_text` is the prefilled post text — first person when the
/// viewer is the page's owner, third person otherwise (caller's call).
///
/// The share-action POST target is deliberately NOT a parameter:
/// share-card.ts resolves `{data-share-base}/share-action` from the
/// page root the caller renders, so each page supplies its own.
pub fn share_actions(page_url: &str, share_text: &str, downloads: &[ShareDownload<'_>]) -> Markup {
    html! {
        div class="share-actions" {
            button #share-native class="btn" type="button" hidden { "Share" }
            input #share-url type="text" readonly value=(page_url) aria-label="Shareable link";
            button #share-copy class="btn sm" type="button" { "Copy Link" }
            // The first download keeps the historical #share-download id
            // (pinned by existing tests); JS wires by data attribute.
            @if let Some((first, rest)) = downloads.split_first() {
                a #share-download class="btn" href=(first.href) data-share-download
                   download=(first.filename) { (first.label) }
                @for dl in rest {
                    a class="btn" href=(dl.href) data-share-download download=(dl.filename) { (dl.label) }
                }
            }
            (social_post_links(page_url, share_text))
        }
    }
}

/// The Bluesky and X post links alone — the visitor variant of the
/// share tools (visitors hype someone else's page; the copy/download
/// tools stay owner-only). Server-rendered hrefs, so both work without
/// JS; share-card.ts records the click on the way out.
pub fn social_post_links(page_url: &str, share_text: &str) -> Markup {
    html! {
        a class="btn" data-share-channel="bluesky" href=(bluesky_intent(page_url, share_text))
           target="_blank" rel="noopener noreferrer" { "Share to Bluesky" }
        a class="btn" data-share-channel="x" href=(x_intent(page_url, share_text))
           target="_blank" rel="noopener noreferrer" { "Share to X" }
    }
}

/// Bluesky's compose intent has no separate url parameter: the page URL
/// rides in the text, percent-encoded as one query value.
fn bluesky_intent(page_url: &str, share_text: &str) -> String {
    format!(
        "https://bsky.app/intent/compose?text={}",
        urlencoding::encode(&format!("{share_text} {page_url}"))
    )
}

/// X's web intent takes the text and the page URL as separate parameters.
fn x_intent(page_url: &str, share_text: &str) -> String {
    format!(
        "https://x.com/intent/post?text={}&url={}",
        urlencoding::encode(share_text),
        urlencoding::encode(page_url)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluesky_intent_carries_the_url_in_the_text() {
        assert_eq!(
            bluesky_intent("https://arena.test/a/b", "I won!"),
            "https://bsky.app/intent/compose?text=I%20won%21%20https%3A%2F%2Farena.test%2Fa%2Fb"
        );
    }

    #[test]
    fn x_intent_separates_text_and_url() {
        assert_eq!(
            x_intent("https://arena.test/a/b", "I won!"),
            "https://x.com/intent/post?text=I%20won%21&url=https%3A%2F%2Farena.test%2Fa%2Fb"
        );
    }

    #[test]
    fn share_actions_renders_downloads_and_social_links() {
        let rendered = share_actions(
            "https://arena.test/a",
            "I won!",
            &[ShareDownload {
                href: "/og/x.png",
                filename: "x.png",
                label: "Download Card",
            }],
        )
        .into_string();
        assert!(rendered.contains(r#"id="share-download""#));
        assert!(rendered.contains(r#"href="/og/x.png" data-share-download download="x.png""#));
        assert!(rendered.contains(r#"data-share-channel="bluesky""#));
        assert!(rendered.contains(r#"data-share-channel="x""#));
        assert!(rendered.contains(r#"target="_blank" rel="noopener noreferrer""#));
        assert!(rendered.contains("Download Card</a>"));
    }

    #[test]
    fn share_actions_without_downloads_omits_the_download_anchor() {
        let rendered = share_actions("https://arena.test/a", "I won!", &[]).into_string();
        assert!(!rendered.contains("share-download"));
        assert!(rendered.contains("data-share-channel"));
    }
}
