use std::sync::LazyLock;

use maud::{DOCTYPE, Markup, PreEscaped, Render, html};

use crate::{
    arena_assets::asset_url, components::avatar::user_avatar, config::LOCAL_BASE_URL,
    models::user::User, routes::og::DEFAULT_CARD_PATH,
};

/// Render a compiled IIFE at its required synchronous position.
///
/// Panics like `asset_url` if the compile-time manifest is missing the entry or
/// contains invalid UTF-8; either case is a build/registration error.
pub(crate) fn inline_bundle(logical_name: &str) -> Markup {
    let Some(asset) = crate::arena_assets::MANIFEST
        .entries
        .iter()
        .find(|asset| asset.logical_name == logical_name)
    else {
        panic!("missing compiled inline bundle: {logical_name}");
    };
    let Ok(markup) = inline_source(asset.bytes) else {
        panic!("compiled inline bundle is not UTF-8: {logical_name}");
    };
    markup
}

fn inline_source(bytes: &[u8]) -> Result<Markup, std::str::Utf8Error> {
    let source = std::str::from_utf8(bytes)?;
    let source = source.trim_end();
    let source = source
        .rsplit_once('\n')
        .map_or(source, |(body, last_line)| {
            let relative_map =
                last_line
                    .strip_prefix("//# sourceMappingURL=")
                    .is_some_and(|path| {
                        !path.is_empty()
                            && !path.starts_with('/')
                            && !path.starts_with("http:")
                            && !path.starts_with("https:")
                    });
            if relative_map {
                body.trim_end()
            } else {
                source
            }
        });
    Ok(PreEscaped(source.to_owned()))
}

/// Site-wide fallback for social embeds (OpenGraph/Twitter) when a page
/// doesn't set its own description. Also the default social card's tagline.
pub const DEFAULT_DESCRIPTION: &str =
    "A competitive game where your code battles other Battlesnakes.";

const GOOGLE_FONTS_HREF: &str = "https://fonts.googleapis.com/css2?family=Bricolage+Grotesque:opsz,wght@12..96,300;12..96,500;12..96,600;12..96,700;12..96,800&family=Instrument+Sans:ital,wght@0,400;0,500;0,600;1,400&family=IBM+Plex+Mono:wght@400;500;600&display=swap";

/// Primary nav links: (label, href, authed_only). "Snakes" is the public
/// directory of every public snake and "Players" the directory of the people
/// behind them; "My Snakes" manages your own and is only shown logged in.
const NAV_LINKS: [(&str, &str, bool); 7] = [
    ("Leaderboards", "/leaderboards", false),
    ("Tournaments", "/tournaments", false),
    ("Snakes", "/snakes", false),
    ("Players", "/players", false),
    ("Rankings", "/rankings", false),
    ("My Snakes", "/battlesnakes", true),
    ("Customizations", "/customizations", false),
];

pub struct Page {
    pub title: String,
    pub content: Box<dyn Render>,
    pub flash: Option<String>,
    pub flash_type: Option<String>,
    pub user: Option<User>,
    /// Request path, used to highlight the active nav link.
    pub current_path: String,
    pub base_url: String,
    /// Theater pages (game live/replay) resolve their theme from the
    /// theater axis instead of the site axis.
    pub theater: bool,
    /// Page-specific description for social embeds (OpenGraph/Twitter).
    /// Falls back to a site-wide default when unset.
    pub description: Option<String>,
    /// Page-specific social card. Falls back to the site-wide default card.
    pub social_image: Option<SocialImage>,
    pub unread_count: Option<i64>,
    /// Ask search engines not to index this page (unlisted content that is
    /// shared by link, e.g. private leaderboards).
    pub noindex: bool,
    /// The Challenges nav link renders only when a production challenge is
    /// live (DEV-2118); computed by `PageFactory` per request, default off.
    /// Nothing renders before the first release — the surface appears by
    /// itself at the first `release_at` with no deploy.
    pub show_challenges_nav: bool,
}

/// A page's social card (`og:image`), served by `routes::og`.
#[derive(Debug, Clone)]
pub struct SocialImage {
    /// Site-relative path, e.g. `/og/games/{id}.png`.
    pub path: String,
    /// What the card shows, for screen readers.
    pub alt: String,
}

/// Alt text for the default card.
const DEFAULT_IMAGE_ALT: &str = "Battlesnake";

/// Official "BATTLE SNAKE" wordmark (brand/logo-light.svg), inlined so its
/// class fills can follow the theme variables. The vendored file is kept
/// byte-identical to upstream; the runtime swap only rewrites the two
/// `.cls-2`/`.cls-3` fills to `var(--ink)`/`var(--pink)` and adds the
/// class/aria attributes on the root — path data is never touched.
///
/// Panics if the vendored file no longer matches the official fills: a
/// silent miss renders a mis-colored trademark on every page.
static WORDMARK_LOGO: LazyLock<PreEscaped<&'static str>> = LazyLock::new(|| {
    let source = include_str!("../../static/brand/logo-light.svg");
    // Drop the `<?xml …?>` prolog (parses as a bogus comment in HTML).
    let source = &source[source.find("<svg").expect("wordmark root element")..];
    for official_fill in ["fill:#1c1e21", "fill:#e70b77"] {
        assert_eq!(
            source.matches(official_fill).count(),
            1,
            "official fill {official_fill} must appear exactly once"
        );
    }
    let themed = source
        .replace("fill:#1c1e21", "fill:var(--ink)")
        .replace("fill:#e70b77", "fill:var(--pink)");
    assert!(!themed.contains("#1c1e21") && !themed.contains("#e70b77"));
    let marked = themed.replacen(
        "<svg ",
        "<svg class=\"wordmark-word\" aria-hidden=\"true\" focusable=\"false\" ",
        1,
    );
    PreEscaped(String::leak(marked))
});

/// Circle snake-head badge (brand/icon.svg) for narrow viewports. The
/// official `.cls-1` style block is stripped into `fill="var(--pink)"`
/// presentation attributes so its `.cls-1` rule can never collide with the
/// wordmark's `.cls-1` (the two official files use different fills).
static WORDMARK_BADGE: LazyLock<PreEscaped<&'static str>> = LazyLock::new(|| {
    let source = include_str!("../../static/brand/icon.svg");
    let defs = "<defs><style>.cls-1{fill:#e02878;}</style></defs>";
    assert_eq!(
        source.matches(defs).count(),
        1,
        "official badge style block"
    );
    let stripped = source
        .replace(defs, "")
        .replace(" class=\"cls-1\"", " fill=\"var(--pink)\"");
    assert_eq!(stripped.matches("fill=\"var(--pink)\"").count(), 2);
    assert!(stripped.contains("M8,0A8,8"));
    assert!(!stripped.contains("cls-1"));
    let marked = stripped.replacen(
        "<svg ",
        "<svg class=\"wordmark-badge\" aria-hidden=\"true\" focusable=\"false\" ",
        1,
    );
    PreEscaped(String::leak(marked))
});

impl Page {
    pub fn new(title: String, content: Box<dyn Render>, flash: Option<String>) -> Self {
        Self {
            title,
            content,
            flash,
            flash_type: None,
            user: None,
            current_path: "/".to_string(),
            base_url: LOCAL_BASE_URL.to_string(),
            theater: false,
            description: None,
            social_image: None,
            unread_count: None,
            noindex: false,
            show_challenges_nav: false,
        }
    }

    /// Set a page-specific social-embed description (builder style, so it
    /// chains off `PageFactory::create_page` / `create_theater_page`).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set a page-specific social card (builder style, like `with_description`).
    pub fn with_social_image(mut self, path: impl Into<String>, alt: impl Into<String>) -> Self {
        self.social_image = Some(SocialImage {
            path: path.into(),
            alt: alt.into(),
        });
        self
    }

    /// Keep the page out of search indexes (builder style, like `with_description`).
    pub fn with_noindex(mut self, noindex: bool) -> Self {
        self.noindex = noindex;
        self
    }

    fn description(&self) -> &str {
        self.description.as_deref().unwrap_or(DEFAULT_DESCRIPTION)
    }

    fn canonical_url(&self) -> String {
        format!(
            "{}{}",
            self.base_url.trim_end_matches('/'),
            self.current_path
        )
    }

    fn social_image_url(&self) -> String {
        let path = self
            .social_image
            .as_ref()
            .map_or(DEFAULT_CARD_PATH, |image| image.path.as_str());
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }

    fn social_image_alt(&self) -> &str {
        self.social_image
            .as_ref()
            .map_or(DEFAULT_IMAGE_ALT, |image| image.alt.as_str())
    }

    /// Server-rendered initial theme, when it can be known without JS.
    /// `None` means "depends on prefers-color-scheme" — the bootstrap
    /// script resolves it before paint (no-JS visitors get light).
    fn initial_theme(&self) -> Option<&'static str> {
        let user = self.user.as_ref()?;
        let axis = if self.theater {
            match user.theater_theme.as_str() {
                "match" => user.site_theme.as_str(),
                explicit => explicit,
            }
        } else {
            user.site_theme.as_str()
        };
        match axis {
            "light" => Some("light"),
            "dark" => Some("dark"),
            _ => None,
        }
    }

    fn is_active(&self, href: &str) -> bool {
        self.current_path == href || self.current_path.starts_with(&format!("{href}/"))
    }

    fn wordmark(&self) -> Markup {
        html! {
            a class="wordmark" href="/" aria-label="Battlesnake — home" {
                (PreEscaped(WORDMARK_LOGO.0))
                (PreEscaped(WORDMARK_BADGE.0))
            }
        }
    }

    fn nav_links(&self) -> Markup {
        let mut links: Vec<(&str, &str, bool)> = NAV_LINKS.to_vec();
        if self.show_challenges_nav {
            // After "Rankings": the playing surfaces stay grouped. Nothing
            // renders before the first release (DEV-2118 requirement 2) —
            // the flag is per-request, so the link appears at the first
            // release_at with no deploy.
            let at = links
                .iter()
                .position(|(label, _, _)| *label == "Rankings")
                .map_or(links.len(), |index| index + 1);
            links.insert(at, ("Challenges", "/challenges", false));
        }
        html! {
            @for (label, href, authed_only) in links {
                @if !authed_only || self.user.is_some() {
                    a class=[self.is_active(href).then_some("active")] href=(href) { (label) }
                }
            }
            a href="https://docs.battlesnake.com" { "Docs" }
        }
    }

    fn theme_controls(&self) -> Markup {
        html! {
            div class="theme-ctl" {
                button class="theme-btn" id="theme-toggle" type="button" title="Toggle theme" aria-label="Toggle theme" {
                    svg class="ic-sun" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" aria-hidden="true" {
                        circle cx="8" cy="8" r="3.2" {}
                        path d="M8 1v2M8 13v2M1 8h2M13 8h2M3 3l1.4 1.4M11.6 11.6L13 13M13 3l-1.4 1.4M4.4 11.6L3 13" {}
                    }
                    svg class="ic-moon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" aria-hidden="true" {
                        path d="M13.5 9.5A6 6 0 1 1 6.5 2.5a5 5 0 0 0 7 7z" {}
                    }
                }
                button class="theme-btn" id="appearance-btn" type="button" title="Appearance settings" aria-label="Appearance settings" {
                    // sliders icon — must read distinct from the sun/moon toggle next to it
                    svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" aria-hidden="true" {
                        path d="M2 4.5h12M2 8h12M2 11.5h12" {}
                        circle cx="10.5" cy="4.5" r="1.7" fill="var(--card)" {}
                        circle cx="5.5" cy="8" r="1.7" fill="var(--card)" {}
                        circle cx="11" cy="11.5" r="1.7" fill="var(--card)" {}
                    }
                }
            }
        }
    }

    fn appearance_popover(&self) -> Markup {
        html! {
            div class="appearance" id="appearance" hidden {
                h4 { "Appearance" }
                fieldset {
                    legend { "Site theme" }
                    label { input type="radio" name="site" value="system"; "System" }
                    label { input type="radio" name="site" value="light"; "Light" }
                    label { input type="radio" name="site" value="dark"; "Dark" }
                }
                fieldset {
                    legend { "Game theater" }
                    label { input type="radio" name="theater" value="match"; "Match site theme" }
                    label { input type="radio" name="theater" value="dark"; "Always dark" }
                    label { input type="radio" name="theater" value="light"; "Always light" }
                }
                p class="hint" {
                    @if self.user.is_some() {
                        "Saved to your account."
                    } @else {
                        "Saved in this browser. Sign in to sync across devices."
                    }
                }
            }
        }
    }

    fn nav(&self) -> Markup {
        html! {
            nav class="site-nav" {
                (self.wordmark())
                div class="links" { (self.nav_links()) }
                div class="spacer" {}
                (self.theme_controls())
                details class="mobile-menu" {
                    summary aria-label="Menu" {
                        svg viewBox="0 0 18 18" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true" {
                            path d="M2 4.5h14M2 9h14M2 13.5h14" {}
                        }
                    }
                    div class="sheet" {
                        (self.nav_links())
                        @if self.user.is_none() {
                            a class="cta" href="/login" { "Sign in" }
                        }
                    }
                }
                @if let Some(user) = &self.user {
                    @let count = self.unread_count.unwrap_or(0);
                    a #notification-bell class="notification-bell" href="/notifications"
                        aria-label=(if count >= 10 { "9 or more unread notifications".to_string() } else if count == 1 { "1 unread notification".to_string() } else { format!("{count} unread notifications") }) {
                        svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true" {
                            path d="M18 8a6 6 0 0 0-12 0c0 7-3 7-3 9h18c0-2-3-2-3-9M10 21h4" {}
                        }
                        span class="notification-badge" hidden[count == 0] {
                            @if count >= 10 { "9+" } @else { (count) }
                        }
                    }
                    a class="nav-user" href="/me" {
                        (user_avatar(user.avatar_url.as_deref(), user.public_name(), "nav-avatar"))
                        span class="nav-user-name" { (user.public_name()) }
                    }
                } @else {
                    a class="btn solid" href="/login" { "Sign in" }
                }
            }
        }
    }

    fn footer(&self) -> Markup {
        let year = chrono::Utc::now().format("%Y").to_string();
        html! {
            footer class="site-footer" {
                div class="inner" {
                    span class="site-footer-copy" { "© " (year) " COREYJA LLC" }
                    div class="spacer" {}
                    a href="/conduct" { "Code of Conduct" }
                    a href="/privacy" { "Privacy Policy" }
                    a href="/terms" { "Terms of Service" }
                    a href=(crate::rate_limit::POLICY_PATH) { "API & Rate Limits" }
                    a href=(crate::routes::api_docs::API_DOCS_PATH) { "API Reference" }
                }
            }
        }
    }
}

impl Render for Page {
    fn render(&self) -> Markup {
        html! {
            (DOCTYPE)
            html lang="en"
                data-app-theme=[self.initial_theme()]
                data-theater-page[self.theater]
                data-authed[self.user.is_some()]
                data-bs-site=[self.user.as_ref().map(|u| u.site_theme.as_str())]
                data-bs-theater=[self.user.as_ref().map(|u| u.theater_theme.as_str())]
            {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1.0";
                    title { (self.title) " — Battlesnake" }
                    meta name="description" content=(self.description());
                    @if self.noindex {
                        meta name="robots" content="noindex";
                    }
                    meta property="og:site_name" content="Battlesnake";
                    meta property="og:title" content=(self.title);
                    meta property="og:type" content="website";
                    meta property="og:description" content=(self.description());
                    meta property="og:url" content=(self.canonical_url());
                    meta property="og:image" content=(self.social_image_url());
                    meta property="og:image:type" content="image/png";
                    meta property="og:image:width" content="1200";
                    meta property="og:image:height" content="630";
                    meta property="og:image:alt" content=(self.social_image_alt());
                    meta name="twitter:card" content="summary_large_image";
                    meta name="twitter:image" content=(self.social_image_url());
                    meta name="twitter:image:alt" content=(self.social_image_alt());
                    link rel="preconnect" href="https://fonts.googleapis.com";
                    link rel="preconnect" href="https://fonts.gstatic.com" crossorigin;
                    link href=(GOOGLE_FONTS_HREF) rel="stylesheet";
                    link rel="stylesheet" href=(asset_url("arena.css"));
                    link rel="icon" href=(asset_url("favicon.ico")) sizes="32x32";
                    link rel="icon" href=(asset_url("favicon.svg")) type="image/svg+xml";
                    link rel="apple-touch-icon" href=(asset_url("apple-touch-icon.png"));
                    script { (inline_bundle("theme-bootstrap.js")) }
                    script src=(asset_url("viewTransition.js")) {}
                    script src=(asset_url("ui-actions.js")) {}
                    script src=(asset_url("theme.js")) defer {}
                    script src=(asset_url("local-time.js")) defer {}
                    @if self.user.is_some() { script src=(asset_url("notifications.js")) defer {} }
                }

                body {
                    (self.nav())

                    @if self.user.is_some() {
                        dialog #notification-drawer aria-labelledby="notification-drawer-title" {
                            div class="notification-drawer-head" {
                                h2 #notification-drawer-title { "Notifications" }
                                button #notification-drawer-close type="button" aria-label="Close notifications" { "×" }
                            }
                            div #notification-drawer-status role="status" {}
                            div #notification-drawer-content {}
                            div class="notification-drawer-footer" {
                                a href="/notifications" { "See all notifications" }
                            }
                        }
                    }

                    @if let Some(flash_message) = &self.flash {
                        div class="flash-message" data-flash-type=[self.flash_type.as_deref()] {
                            (flash_message)
                        }
                    }

                    main {
                        div class="page" {
                            (self.content.render())
                        }
                    }

                    (self.footer())
                    (self.appearance_popover())
                }
            }
        }
    }
}

impl axum::response::IntoResponse for Page {
    fn into_response(self) -> axum::response::Response {
        self.render().into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_page() -> Page {
        Page::new(
            "Test Title".to_string(),
            Box::new(html! { p { "content" } }),
            None,
        )
    }

    #[test]
    fn compiled_inline_scripts_keep_order_and_raw_javascript() {
        let html = test_page().render().into_string();
        let bootstrap = html.find("<script>").expect("bootstrap");
        let transition = html
            .find(&crate::arena_assets::asset_url("viewTransition.js"))
            .expect("transition");
        let actions = html
            .find(&crate::arena_assets::asset_url("ui-actions.js"))
            .expect("actions");
        let theme = html
            .find(&crate::arena_assets::asset_url("theme.js"))
            .expect("theme");
        assert!(bootstrap < transition && transition < actions && actions < theme);
        let body = html[bootstrap..]
            .split_once("</script>")
            .expect("inline script")
            .0;
        assert!(!body.contains("sourceMappingURL="));
        assert!(!body.contains("&amp;&amp;"));
        assert!(!body.contains("&lt;"));
        assert_eq!(
            inline_source(b"a&&b<c\n//# sourceMappingURL=relative.js.map\n")
                .expect("UTF-8")
                .into_string(),
            "a&&b<c"
        );
        assert_eq!(
            inline_source(b"a&&b<c\n//# sourceMappingURL=/assets/map.js.map")
                .expect("UTF-8")
                .into_string(),
            "a&&b<c\n//# sourceMappingURL=/assets/map.js.map"
        );
        assert!(inline_source(&[0xff]).is_err());
    }

    #[test]
    #[should_panic(expected = "missing compiled inline bundle")]
    fn missing_inline_bundle_fails_explicitly() {
        inline_bundle("absent.js");
    }

    #[test]
    fn signed_in_page_without_count_keeps_one_zero_badge() {
        let mut page = test_page();
        page.user = Some(User {
            user_id: uuid::Uuid::new_v4(),
            username: "test-player".into(),
            avatar_url: None,
            display_name: None,
            pronouns: String::new(),
            country: String::new(),
            backstory: String::new(),
            is_admin: false,
            site_theme: "light".into(),
            theater_theme: "dark".into(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        });
        let html = page.render().into_string();
        assert_eq!(html.matches("id=\"notification-bell\"").count(), 1);
        assert!(html.contains("0 unread notifications"));
        assert!(html.contains("class=\"notification-badge\" hidden"));
    }

    #[test]
    fn head_contains_baseline_og_tags() {
        let mut page = test_page();
        page.base_url = "https://arena.battlesnake.com/".to_string();
        page.current_path = "/games/example".to_string();
        let html = page.render().into_string();
        assert!(html.contains(r#"<meta property="og:site_name" content="Battlesnake">"#));
        assert!(html.contains(r#"<meta property="og:title" content="Test Title">"#));
        assert!(html.contains(r#"<meta property="og:type" content="website">"#));
        assert!(html.contains(&format!(
            r#"<meta property="og:description" content="{DEFAULT_DESCRIPTION}">"#
        )));
        let image_url = "https://arena.battlesnake.com/og/default.png";
        let expected = [
            (
                r#"property="og:url""#,
                "https://arena.battlesnake.com/games/example",
            ),
            (r#"property="og:image""#, image_url),
            (r#"property="og:image:type""#, "image/png"),
            (r#"property="og:image:width""#, "1200"),
            (r#"property="og:image:height""#, "630"),
            (r#"property="og:image:alt""#, "Battlesnake"),
            (r#"name="twitter:card""#, "summary_large_image"),
            (r#"name="twitter:image""#, image_url),
            (r#"name="twitter:image:alt""#, "Battlesnake"),
        ];
        for (selector, value) in expected {
            assert_eq!(html.matches(selector).count(), 1, "{selector}");
            assert!(html.contains(&format!(r#"{selector} content="{value}""#)));
        }
        assert!(!html.contains("arena.battlesnake.com//"));
        assert!(html.contains(&format!(
            r#"<meta name="description" content="{DEFAULT_DESCRIPTION}">"#
        )));
    }

    #[test]
    fn custom_description_overrides_default() {
        let html = test_page()
            .with_description("Standard game on an 11x11 board — watch the replay")
            .render()
            .into_string();
        assert!(html.contains(
            r#"<meta property="og:description" content="Standard game on an 11x11 board — watch the replay">"#
        ));
        assert!(!html.contains(DEFAULT_DESCRIPTION));
    }

    #[test]
    fn wordmark_is_official_artwork_with_theme_fills() {
        let html = test_page().render().into_string();
        // Official wordmark artwork, inlined with theme-following fills.
        assert!(html.contains(r#"aria-label="Battlesnake — home""#));
        assert!(html.contains("class=\"wordmark-word\""));
        assert!(html.contains("viewBox=\"0 0 710 260\""));
        assert!(html.contains("fill:var(--ink)"));
        assert!(html.contains("fill:var(--pink)"));
        // Circle snake-head fallback badge.
        assert!(html.contains("class=\"wordmark-badge\""));
        assert!(html.contains("M8,0A8,8"));
        // The old four-square glyph and text wordmark are gone, and no
        // un-themed official fill leaks through.
        assert!(!html.contains("wordmark-text"));
        assert!(!html.contains("class=\"glyph\""));
        assert!(!html.contains("#1c1e21"));
        assert!(!html.contains("#e70b77"));
        assert!(!html.contains("#e02878"));
        // The inlined artwork passes through maud verbatim: maud's trailing
        // `;` shorthand would render a BARE start tag, and in HTML foreign
        // content an unclosed SVG shape swallows every following sibling.
        // The official artwork self-closes its shapes, so prove the wordmark
        // svg substring still carries exactly the official 13 self-closing
        // paths (+1 polygon) and no unclosed `</path>`-style mismatches.
        let start = html
            .find(r#"<svg class="wordmark-word""#)
            .expect("wordmark svg");
        let end = start + html[start..].find("</svg>").expect("wordmark close");
        let wordmark_svg = &html[start..=end];
        assert_eq!(wordmark_svg.matches("<path").count(), 13);
        assert_eq!(wordmark_svg.matches("</path>").count(), 0);
        assert_eq!(wordmark_svg.matches("/>").count(), 14);
        assert!(html.matches("<path").count() > 0);
    }

    #[test]
    fn players_directory_is_in_the_anonymous_nav() {
        let html = test_page().render().into_string();
        // Rendered twice: the desktop link row and the mobile menu sheet.
        assert_eq!(html.matches(r#"href="/players">Players</a>"#).count(), 2);
    }

    #[test]
    fn players_nav_link_is_active_on_the_directory() {
        let mut page = test_page();
        page.current_path = "/players".to_string();
        let html = page.render().into_string();
        assert_eq!(
            html.matches(r#"<a class="active" href="/players">Players</a>"#)
                .count(),
            2
        );
    }

    #[test]
    fn rankings_is_in_both_anonymous_navs_and_active_on_its_page() {
        let mut page = test_page();
        assert_eq!(
            page.render()
                .into_string()
                .matches(r#"href="/rankings">Rankings</a>"#)
                .count(),
            2
        );
        page.current_path = "/rankings".to_string();
        assert_eq!(
            page.render()
                .into_string()
                .matches(r#"<a class="active" href="/rankings">Rankings</a>"#)
                .count(),
            2
        );
    }

    #[test]
    fn challenges_nav_hidden_by_default() {
        // The flag defaults off: `Page` reads no registry — the
        // default-off behavior is pinned regardless of what PRODUCTION
        // holds (DEV-2742: the flag is derived from `release.live(now)`
        // per request in the page factory, never here).
        let html = test_page().render().into_string();
        assert_eq!(html.matches(r#"href="/challenges""#).count(), 0);
        assert!(!html.contains(">Challenges</a>"));
    }

    #[test]
    fn challenges_nav_renders_when_live() {
        let mut page = test_page();
        page.show_challenges_nav = true;
        // Rendered twice: the desktop link row and the mobile menu sheet,
        // inserted after "Rankings".
        let html = page.render().into_string();
        assert_eq!(
            html.matches(r#"href="/challenges">Challenges</a>"#).count(),
            2
        );
        let rankings = html
            .find(r#"href="/rankings">Rankings</a>"#)
            .expect("rankings");
        let challenges = html
            .find(r#"href="/challenges">Challenges</a>"#)
            .expect("challenges");
        assert!(rankings < challenges);

        // Active on a challenge page (both navs).
        page.current_path = "/challenges/survive-box".to_string();
        let html = page.render().into_string();
        assert_eq!(
            html.matches(r#"<a class="active" href="/challenges">Challenges</a>"#)
                .count(),
            2
        );
    }

    #[test]
    fn description_is_html_escaped() {
        let html = test_page()
            .with_description(r#"<script>"quotes" & snakes</script>"#)
            .render()
            .into_string();
        assert!(html.contains("&lt;script&gt;&quot;quotes&quot; &amp; snakes&lt;/script&gt;"));
        assert!(!html.contains(r#"<script>"quotes""#));
    }

    #[test]
    fn page_specific_social_image_and_alt() {
        let mut page = test_page()
            .with_social_image("/og/games/abc.png?showSpoilers=true", r#"Snek "A" vs <B>"#);
        page.base_url = "https://arena.battlesnake.com".to_string();
        let html = page.render().into_string();
        let url = "https://arena.battlesnake.com/og/games/abc.png?showSpoilers=true";
        assert!(html.contains(&format!(r#"<meta property="og:image" content="{url}">"#)));
        assert!(html.contains(&format!(r#"<meta name="twitter:image" content="{url}">"#)));
        let alt = "Snek &quot;A&quot; vs &lt;B&gt;";
        assert!(html.contains(&format!(
            r#"<meta property="og:image:alt" content="{alt}">"#
        )));
        assert!(html.contains(&format!(
            r#"<meta name="twitter:image:alt" content="{alt}">"#
        )));
    }
}
