use axum::{
    extract::RawQuery,
    response::{IntoResponse, Redirect},
    routing::get,
};

use crate::state::AppState;

/// Community short links carried over from play.battlesnake.com. These paths
/// are pinned all over Discord, READMEs, and docs, so they need to keep
/// working after cutover.
pub const REDIRECTS: &[(&str, &str)] = &[
    // Sponsors
    (
        "/sponsor",
        "https://github.com/sponsors/BattlesnakeOfficial",
    ),
    (
        "/sponsors",
        "https://github.com/sponsors/BattlesnakeOfficial",
    ),
    // Docs
    ("/docs", "https://docs.battlesnake.com"),
    ("/faq", "https://docs.battlesnake.com/faq"),
    (
        "/feedback",
        "https://github.com/BattlesnakeOfficial/feedback/discussions",
    ),
    // Blog
    ("/blog", "https://docs.battlesnake.com/blog"),
    // Policy pages that live on the docs site now
    ("/mission", "https://docs.battlesnake.com/policies/mission"),
    (
        "/diversity",
        "https://docs.battlesnake.com/policies/diversity",
    ),
    // Socials
    ("/bluesky", "https://bsky.app/profile/battlesnake.com"),
    ("/bsky", "https://bsky.app/profile/battlesnake.com"),
    ("/discord", "https://discord.gg/BYubeHQ"),
    ("/facebook", "https://www.facebook.com/playbattlesnake/"),
    ("/github", "https://github.com/battlesnakeofficial"),
    (
        "/instagram",
        "https://www.instagram.com/battlesnakeofficial/",
    ),
    ("/reddit", "https://www.reddit.com/r/battlesnake"),
    ("/tiktok", "https://www.tiktok.com/@battlesnake"),
    ("/twitch", "https://twitch.tv/BattlesnakeOfficial"),
    ("/twitter", "https://twitter.com/playbattlesnake"),
    ("/youtube", "https://www.youtube.com/battlesnake"),
];

/// Short links to pages on this site.
pub const LOCAL_REDIRECTS: &[(&str, &str)] = &[
    // Head & Tail Studio (DEV-1539)
    ("/studio", "/customizations/studio"),
    // Tracked inbound links, `/t/{source}` (DEV-2894): the link in a social
    // profile's bio, landing new visitors on the home page with UTM params so
    // visits from that profile can be counted. Only the sources listed here
    // exist, so the namespace is never an open redirect.
    (
        "/t/tiktok",
        "/?utm_source=tiktok&utm_medium=social&utm_campaign=bio",
    ),
];

/// Register every short-link route on the given router.
pub fn register(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    for (path, target) in REDIRECTS.iter().chain(LOCAL_REDIRECTS) {
        router =
            router.route(
                path,
                get(move |RawQuery(query): RawQuery| async move {
                    redirect_to(target, query.as_deref())
                }),
            );
    }
    router
}

/// Temporary (not permanent) redirects: external targets can change (Discord
/// invites, social handles) and pages on this site can move, without us wanting
/// browsers to cache the old destination forever. Query strings pass through so
/// tracking params on shared links survive.
fn redirect_to(target: &str, query: Option<&str>) -> impl IntoResponse + use<> {
    Redirect::temporary(&append_query(target, query))
}

/// `url` with an incoming query string appended. A target that already
/// carries its own query (a tracked `/t/{source}` link) gets the incoming
/// params after an `&`, so the result never holds a second `?`.
pub fn append_query(url: &str, query: Option<&str>) -> String {
    match query.filter(|q| !q.is_empty()) {
        Some(q) if url.contains('?') => format!("{url}&{q}"),
        Some(q) => format!("{url}?{q}"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{StatusCode, header::LOCATION};

    #[test]
    fn all_redirect_targets_are_absolute_urls() {
        for (path, target) in REDIRECTS {
            assert!(path.starts_with('/'), "{path} must start with /");
            assert!(
                target.starts_with("https://"),
                "{target} must be an absolute https URL"
            );
        }
    }

    #[test]
    fn local_redirect_targets_are_site_paths() {
        for (path, target) in LOCAL_REDIRECTS {
            assert!(path.starts_with('/'), "{path} must start with /");
            assert!(
                target.starts_with('/') && !target.starts_with("//"),
                "{target} must be a path on this site"
            );
            assert!(
                REDIRECTS.iter().all(|(p, _)| p != path),
                "{path} is also an external short link"
            );
        }
    }

    #[test]
    fn play_policy_pages_point_at_the_docs_site() {
        for (path, target) in [
            ("/mission", "https://docs.battlesnake.com/policies/mission"),
            (
                "/diversity",
                "https://docs.battlesnake.com/policies/diversity",
            ),
        ] {
            assert!(
                REDIRECTS.contains(&(path, target)),
                "{path} must redirect to {target}"
            );
        }
    }

    #[test]
    fn redirect_preserves_query_string() {
        let response =
            redirect_to("https://example.com", Some("utm_source=discord")).into_response();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(LOCATION).unwrap(),
            "https://example.com?utm_source=discord"
        );
    }

    #[test]
    fn redirect_without_query_uses_bare_target() {
        let response = redirect_to("https://example.com", None).into_response();
        assert_eq!(
            response.headers().get(LOCATION).unwrap(),
            "https://example.com"
        );
    }

    #[test]
    fn redirect_merges_query_into_a_target_that_has_one() {
        let response = redirect_to("/?utm_source=tiktok", Some("ref=bio")).into_response();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(LOCATION).unwrap(),
            "/?utm_source=tiktok&ref=bio"
        );
        assert_eq!(
            append_query("/?utm_source=tiktok", Some("")),
            "/?utm_source=tiktok"
        );
        assert_eq!(
            append_query("/?utm_source=tiktok", None),
            "/?utm_source=tiktok"
        );
    }

    fn local_target(path: &str) -> &'static str {
        LOCAL_REDIRECTS
            .iter()
            .find(|(link, _)| *link == path)
            .map(|(_, target)| *target)
            .unwrap_or_else(|| panic!("{path} is not a local short link"))
    }

    #[test]
    fn tiktok_short_links() {
        assert!(REDIRECTS.contains(&("/tiktok", "https://www.tiktok.com/@battlesnake")));

        let response = redirect_to(local_target("/t/tiktok"), None).into_response();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(LOCATION).unwrap(),
            "/?utm_source=tiktok&utm_medium=social&utm_campaign=bio"
        );

        let response = redirect_to(local_target("/t/tiktok"), Some("ref=x")).into_response();
        assert_eq!(
            response.headers().get(LOCATION).unwrap(),
            "/?utm_source=tiktok&utm_medium=social&utm_campaign=bio&ref=x"
        );
    }

    #[test]
    fn tracked_links_tag_their_own_source() {
        let tracked: Vec<_> = LOCAL_REDIRECTS
            .iter()
            .filter(|(path, _)| path.starts_with("/t/"))
            .collect();
        assert!(!tracked.is_empty());
        for (path, target) in tracked {
            let source = path.trim_start_matches("/t/");
            assert!(
                !source.is_empty() && !source.contains('/'),
                "{path} must be /t/{{source}}"
            );
            let (_, query) = target
                .split_once('?')
                .unwrap_or_else(|| panic!("{path} -> {target} has no UTM params"));
            let params: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect();
            assert!(
                params.contains(&("utm_source".to_string(), source.to_string())),
                "{path} -> {target} must carry utm_source={source}"
            );
            for key in ["utm_medium", "utm_campaign"] {
                assert!(
                    params.iter().any(|(k, v)| k == key && !v.is_empty()),
                    "{path} -> {target} must carry {key}"
                );
            }
        }
    }
}
