use axum::http::StatusCode;
use axum::response::IntoResponse;
use maud::{Markup, html};

use crate::{
    components::page_factory::PageFactory,
    errors::ServerResult,
    rate_limit::{POLICY, POLICY_PATH as RATE_LIMITS_PATH},
};

const EFFECTIVE_DATE: &str = "July 2026";
const TERMS_EFFECTIVE_DATE: &str = "January 2027";
const RATE_LIMITS_EFFECTIVE_DATE: &str = "December 2026";
/// Policy rules shared word-for-word by the Terms and the rate-limits page.
/// Policy only: nothing detects or enforces them in code.
const NO_EVASION_RULE: &str = "Spreading requests across multiple IP addresses, rotating IP \
     addresses or user agents, or otherwise getting around the rate limits is not allowed. \
     Clients that do may be blocked without notice.";
const CONTACT_UA_RULE: &str = "Automated or scripted clients that are not signed in \
     (scrapers, bots, dataset collectors) must include a contact email or URL in their \
     User-Agent, for example mytool/1.0 (+you@example.com). Clients that don't may be blocked.";
const PRIVACY_EFFECTIVE_DATE: &str = "January 2027";
/// Links the Battlesnake brand to its legal operator for business-verification
/// reviewers. Stated once, in the Terms; the site footer carries only the
/// "© <year> COREYJA LLC" line.
const OPERATOR_NOTICE: &str = "Battlesnake (arena.battlesnake.com) is operated by COREYJA LLC.";

pub async fn conduct_page(
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory.create_page("Code of Conduct".to_string(), Box::new(conduct_content())))
}

pub async fn privacy_page(
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory.create_page("Privacy Policy".to_string(), Box::new(privacy_content())))
}

pub async fn terms_page(page_factory: PageFactory) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory.create_page("Terms of Service".to_string(), Box::new(terms_content())))
}

pub async fn rate_limits_page(
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory.create_page(
        "API & Rate Limits".to_string(),
        Box::new(rate_limits_content()),
    ))
}

fn conduct_content() -> Markup {
    html! {
        div style="max-width: 800px; margin: 0 auto;" {
            h1 { "Code of Conduct" }
            p style="color: #666;" { "Effective: " (EFFECTIVE_DATE) }

            h2 { "Our Standards" }
            p {
                "Battlesnake is a community where developers build and "
                "compete with programmable snakes. We expect everyone to be "
                "welcoming, respectful, and collaborative. Whether you're a "
                "beginner or a veteran, treat fellow competitors with kindness."
            }
            p {
                "Good participation includes:"
            }
            ul {
                li { "Being welcoming and inclusive of all skill levels and backgrounds." }
                li { "Showing respect for other players and their work." }
                li { "Engaging in the spirit of fair competition." }
                li { "Helping others on the Battlesnake Discord." }
            }

            h2 { "Unacceptable Behavior" }
            p {
                "The following behaviors are unacceptable in the Battlesnake community:"
            }
            ul {
                li { "Harassment, discrimination, or intimidation of any kind." }
                li { "Cheating or abusing the platform — including flooding games, attacking other players' snake servers, or manipulating leaderboards." }
                li { "Posting abusive or offensive content in profiles or game names." }
                li { "Attempting to access or disrupt other users' accounts or data." }
            }

            h2 { "Enforcement" }
            p {
                "Battlesnake moderators may take action when this Code of Conduct "
                "is violated. Actions may include removing content, revoking "
                "customization unlocks, or suspending accounts. Tournament "
                "results may be invalidated for cheating."
            }

            h2 { "Reporting" }
            p {
                "If you witness or experience a violation, report it on the "
                a href="https://discord.gg/BYubeHQ" { "Battlesnake Discord" }
                ". Include screenshots, game IDs, or other relevant context "
                "where possible. Reports are reviewed by the moderation team."
            }
        }
    }
}

fn privacy_content() -> Markup {
    html! {
        div style="max-width: 800px; margin: 0 auto;" {
            h1 { "Privacy Policy" }
            p style="color: #666;" { "Effective: " (PRIVACY_EFFECTIVE_DATE) }

            h2 { "Information We Collect" }
            p {
                "When you create an account with a passkey, we store the "
                "username and email address you give us. For each passkey on "
                "your account, we store its public key, its name, and details "
                "about its use, such as when it was added and last used. The "
                "private key is never sent to us. We use your email address to "
                "verify your account, to help you recover it, and to email you "
                "about your account and snakes."
            }
            p {
                "When you sign in with GitHub, we receive and store your GitHub "
                "user ID, username (login), and avatar URL. If GitHub provides "
                "them, we also store your name and email, along with the OAuth "
                "tokens received during sign-in."
            }
            p {
                "If you create snakes, we store the name and URL you provide. "
                "Game history — including moves and outcomes — is stored for "
                "each game played."
            }
            p {
                "For signed-in web and API-token requests, we store your account ID "
                "and the UTC date of activity."
            }
            p {
                "We keep operational logs, traces, and product analytics in an "
                "observability system we run ourselves and in PostHog (US cloud), "
                "our analytics processor. This data can include account identifiers, "
                "usernames, email addresses, snake names and URLs, IP addresses, "
                "browser user agents, request URLs and referrers, game data, and "
                "message contents."
            }
            p {
                "Credentials, including passwords, tokens, secret URL parameters, "
                "authorization headers, and cookie headers, are removed before "
                "data goes to PostHog."
            }
            p {
                "This data has no fixed deletion date, and deleting your account "
                "does not remove what was already recorded."
            }

            h3 { "Play.battlesnake.com Migration Data" }
            p {
                "If you had an account on the old play.battlesnake.com, we "
                "imported your email, username, display name, profile fields "
                "(pronouns, country, backstory), and historical Play points totals "
                "as migration records. Points are not used to unlock customizations "
                "in Battlesnake. Your play password was imported "
                "in hashed form only — it is never stored in plaintext, and "
                "it is checked only to verify a claim. When you claim your "
                "account, your play snakes and customization unlocks are "
                "merged into your Battlesnake account."
            }

            h2 { "How We Use Your Information" }
            p {
                "We use your information to:"
            }
            ul {
                li { "Authenticate you and manage your session." }
                li { "Display your profile and snakes." }
                li { "Run games and store game results." }
                li { "Maintain leaderboards and tournament results." }
                li {
                    "Compute aggregate usage statistics, such as daily, weekly, and monthly active "
                    "accounts, to operate and improve Battlesnake. We may publish these statistics in "
                    "aggregate form; published statistics never identify individual accounts."
                }
                li { "Operate, debug, and improve Battlesnake using the technical logs described above." }
                li { "Analyze product events and server telemetry using PostHog." }
                li { "Send transactional email (via Mailgun) when your play account is claimed, as a security notice." }
                li { "Notify you by email if your snake is removed from leaderboard matchmaking because its server keeps failing." }
            }
            p {
                "We do not send marketing emails. We do not show "
                "advertisements. We do not sell your data. We share it only "
                "with the service providers that run Battlesnake on our behalf — "
                "Mailgun for transactional email, Google Cloud for hosting and "
                "storage, TypeSafe for automated moderation of snake names, "
                "tournament names and descriptions, saved game titles, and snake "
                "shouts, the providers that host our observability system, and "
                "PostHog (US cloud) for analytics. "
                "We also post new sign-ups, Play account claims, and newly "
                "registered snakes to the Battlesnake community Discord, and "
                "those posts include Battlesnake usernames (which may match your "
                "GitHub username), Play usernames, and snake names."
            }

            h2 { "Data Storage" }
            p {
                "Battlesnake is hosted on Google Cloud. Game data from the legacy "
                "Battlesnake Engine may be archived to Google Cloud Storage. "
                "Technical logs are stored with the providers that host our "
                "observability system and with PostHog (US cloud). PostHog product "
                "events and boot manifests have no fixed deletion date unless a "
                "verified project retention setting says otherwise. Google Cloud "
                "also keeps server and load "
                "balancer logs for a short time, which can contain account "
                "identifiers, usernames, email addresses, snake names and URLs, "
                "IP addresses, browser user agents, request URLs and referrers, "
                "game data, and message contents."
            }

            h2 { "Cookies" }
            p {
                "Battlesnake uses a single functional session cookie (HttpOnly, "
                "Secure, SameSite=Lax) to keep you logged in. We do not use "
                "tracking cookies, analytics cookies, or advertising cookies."
            }

            h2 { "Children Under 13" }
            p {
                "We don't knowingly collect personal information from children "
                "under 13. If you think a child has made an account, tell us on "
                "the "
                a href="https://discord.gg/BYubeHQ" { "Battlesnake Discord" }
                " and we'll delete the account."
            }

            h2 { "Contact" }
            p {
                "Questions about privacy? Reach us on the "
                a href="https://discord.gg/BYubeHQ" { "Battlesnake Discord" }
                "."
            }
        }
    }
}

fn terms_content() -> Markup {
    html! {
        div style="max-width: 800px; margin: 0 auto;" {
            h1 { "Terms of Service" }
            p style="color: #666;" { "Effective: " (TERMS_EFFECTIVE_DATE) }

            h2 { "Acceptance" }
            p {
                (OPERATOR_NOTICE)
                " By using Battlesnake, you agree to these terms. If you "
                "do not agree, do not use the service."
            }

            h2 { "Your Account" }
            p { "You must be at least 13 to have a Battlesnake account." }
            p {
                "You can create an account with an email address and a passkey, "
                "or by signing in with GitHub. You are responsible for keeping "
                "whatever you use to sign in or recover your account secure, "
                "including your passkeys, your email account, and your GitHub "
                "account."
            }

            h2 { "Your Content" }
            p {
                "You own the code and servers for your snakes. Battlesnake stores "
                "the URL you provide and calls it during games. You are "
                "responsible for ensuring your snake server is available and "
                "does not violate these terms."
            }

            h2 { "Acceptable Use" }
            p {
                "Do not abuse the platform. This includes flooding games with "
                "requests, attacking other players' snake servers, or "
                "manipulating leaderboards. Battlesnake may throttle or remove "
                "content, or suspend accounts that violate these terms."
            }
            p {
                "Requests to the site and API are rate limited; see "
                a href=(RATE_LIMITS_PATH) { "API & Rate Limits" }
                ". Account claiming has its own limits to prevent abuse."
            }
            p { (NO_EVASION_RULE) }
            p { (CONTACT_UA_RULE) }

            h2 { "Disclaimers" }
            p {
                "Battlesnake is provided \u{201C}as is\u{201D} without warranties of "
                "any kind. Tournament and leaderboard results are public. "
                "Battlesnake may modify or discontinue features at any time."
            }

            h2 { "Contact" }
            p {
                "Questions? Reach us on the "
                a href="https://discord.gg/BYubeHQ" { "Battlesnake Discord" }
                "."
            }
        }
    }
}

// r[impl rate-limit.policy.page]
fn rate_limits_content() -> Markup {
    let m = POLICY.signed_in_multiplier;
    html! {
        div style="max-width: 800px; margin: 0 auto;" {
            h1 { "API & Rate Limits" }
            p style="color: #666;" { "Effective: " (RATE_LIMITS_EFFECTIVE_DATE) }

            p {
                "Battlesnake is free to use and its game data is public. These limits "
                "keep the site fast for everyone. Normal browsing, watching games, and "
                "the board viewer stay well under them."
            }

            h2 { "Limits" }
            p {
                "Visitors who aren't signed in are limited per IP address. Signed-in "
                "users and API token clients are limited per account, at "
                (m) "\u{00D7} the anonymous limits."
            }
            h3 { "Game replays and frames" }
            p { "These load a whole game, so their limits are tighter:" }
            ul {
                li { code { "GET /games/{id}/events" } " (the replay WebSocket), on the API and engine hosts" }
                li { code { "GET /games/{id}/frames" } ", on the API and engine hosts" }
            }
            ul {
                li {
                    (POLICY.replay_per_minute) " requests per minute per IP, or "
                    (POLICY.replay_per_minute * m) " per minute per account"
                }
                li {
                    (POLICY.replay_sockets) " replay WebSockets open at once per IP, or "
                    (POLICY.replay_sockets * m) " per account"
                }
            }
            h3 { "Leaderboard entries" }
            p { "These pages load a snake's full leaderboard history, so they are the most limited:" }
            ul {
                li { code { "GET /leaderboards/{id}/entries/{entry_id}" } }
            }
            ul {
                li {
                    (POLICY.leaderboard_entry_per_minute) " requests per minute per IP, or "
                    (POLICY.leaderboard_entry_per_minute * m) " per minute per account"
                }
            }
            h3 { "Everything else" }
            ul {
                li {
                    (POLICY.general_per_minute) " requests per minute per IP, or "
                    (POLICY.general_per_minute * m) " per minute per account"
                }
                li {
                    "Static assets, health checks, and "
                    code { "/.well-known/apple-app-site-association" }
                    " are not limited."
                }
            }
            p {
                "Each limit is a token bucket: you can burst up to the per-minute number, "
                "and it refills steadily over the minute."
            }

            h2 { "When you hit a limit" }
            p {
                "You get " code { "429 Too Many Requests" } " with a "
                code { "Retry-After" } " header giving the number of seconds to wait. "
                "Wait at least that long before retrying, and never retry in a tight loop."
            }

            h2 { "Rules for automated clients" }
            p { (CONTACT_UA_RULE) }
            p { (NO_EVASION_RULE) }
            p {
                "These rules are part of the "
                a href="/terms" { "Terms of Service" }
                "."
            }

            h2 { "Tips" }
            ul {
                li {
                    "Use an API token so your limits follow your account, at " (m) "\u{00D7} the anonymous limits. "
                    "Create one under "
                    a href=(crate::routes::api_tokens_page::API_TOKENS_PATH) { "Settings \u{2192} API tokens" }
                    ", and send it as " code { "Authorization: Bearer <token>" } ". "
                    a href=(crate::routes::api_docs::API_DOCS_PATH) { "See the API reference" } "."
                }
                li { "Cache finished games. They never change." }
                li { "Fetch only the games you need instead of crawling everything." }
            }

            h2 { "Need more?" }
            p {
                "If a project needs bulk data or higher limits, ask on the "
                a href="https://discord.gg/BYubeHQ" { "Battlesnake Discord" }
                "."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conduct_content_renders_with_key_sections() {
        let html = conduct_content().into_string();
        assert!(html.contains("Code of Conduct"));
        assert!(html.contains("Our Standards"));
        assert!(html.contains("Unacceptable Behavior"));
        assert!(html.contains("Enforcement"));
        assert!(html.contains("Reporting"));
        assert!(html.contains(EFFECTIVE_DATE));
        assert!(
            !html.contains("COREYJA"),
            "operator is named only in the Terms"
        );
    }

    #[test]
    fn privacy_content_renders_with_key_sections() {
        let html = privacy_content().into_string();
        assert!(html.contains("Privacy Policy"));
        assert!(html.contains("Information We Collect"));
        assert!(html.contains("How We Use Your Information"));
        assert!(html.contains("Data Storage"));
        assert!(html.contains("Cookies"));
        assert!(html.contains("Contact"));
        assert!(html.contains(PRIVACY_EFFECTIVE_DATE));
        assert_eq!(PRIVACY_EFFECTIVE_DATE, "January 2027");
        for needle in [
            "When you create an account with a passkey, we store the username and \
             email address you give us.",
            "For each passkey on your account, we store its public key, its name, and \
             details about its use, such as when it was added and last used.",
            "The private key is never sent to us.",
            "We use your email address to verify your account, to help you recover it, \
             and to email you about your account and snakes.",
            "those posts include Battlesnake usernames (which may match your GitHub \
             username), Play usernames, and snake names.",
            "Children Under 13",
            "We don't knowingly collect personal information from children under 13.",
            r#"If you think a child has made an account, tell us on the <a href="https://discord.gg/BYubeHQ">Battlesnake Discord</a> and we'll delete the account."#,
            "deleting your account does not remove what was already recorded.",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
        assert!(!html.contains("those posts include GitHub usernames"));
        assert!(
            !html.contains("COREYJA"),
            "operator is named only in the Terms"
        );
        assert!(html.contains("PostHog (US cloud)"));
        assert!(html.contains("operational logs, traces, and product analytics"));
        assert!(html.contains(
            "balancer logs for a short time, which can contain account identifiers, \
             usernames, email addresses, snake names and URLs, IP addresses, \
             browser user agents, request URLs and referrers, game data, and message contents."
        ));
    }

    #[test]
    fn terms_content_renders_with_key_sections() {
        let html = terms_content().into_string();
        assert!(html.contains("Terms of Service"));
        assert!(html.contains("Acceptance"));
        assert!(html.contains("Your Account"));
        assert!(html.contains("Your Content"));
        assert!(html.contains("Acceptable Use"));
        assert!(html.contains("Disclaimers"));
        assert!(html.contains(TERMS_EFFECTIVE_DATE));
        assert_eq!(TERMS_EFFECTIVE_DATE, "January 2027");
        for needle in [
            "You must be at least 13 to have a Battlesnake account.",
            "You can create an account with an email address and a passkey, or by \
             signing in with GitHub.",
            "You are responsible for keeping whatever you use to sign in or recover \
             your account secure, including your passkeys, your email account, and \
             your GitHub account.",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
        assert!(!html.contains("created and accessed through GitHub"));
        assert!(html.contains(OPERATOR_NOTICE));
        assert!(html.contains(r#"href="/rate-limits""#));
        assert!(html.contains(NO_EVASION_RULE));
        assert!(html.contains(CONTACT_UA_RULE));
    }

    #[test]
    // r[verify rate-limit.policy.page]
    fn rate_limits_content_publishes_the_enforced_policy() {
        assert_eq!(
            POLICY,
            crate::rate_limit::RateLimitPolicy {
                replay_per_minute: 60,
                leaderboard_entry_per_minute: 20,
                general_per_minute: 120,
                replay_sockets: 20,
                signed_in_multiplier: 5,
            },
            "the approved numbers (DEV-2972; replays raised 12-09 after DEV-3002)"
        );
        let html = rate_limits_content().into_string();
        for needle in [
            "API &amp; Rate Limits",
            "60 requests per minute per IP, or 300 per minute per account",
            "20 replay WebSockets open at once per IP, or 100 per account",
            "20 requests per minute per IP, or 100 per minute per account",
            "120 requests per minute per IP, or 600 per minute per account",
            "429 Too Many Requests",
            "Retry-After",
            r#"href="/settings/api-tokens""#,
            "/.well-known/apple-app-site-association",
            "/games/{id}/events",
            "/games/{id}/frames",
            "/leaderboards/{id}/entries/{entry_id}",
            NO_EVASION_RULE,
            CONTACT_UA_RULE,
            r#"href="/terms""#,
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
    }

    #[test]
    fn footer_links_present_in_page_render() {
        use crate::components::page::Page;
        use maud::Render;
        let page = Page::new(
            "Test".to_string(),
            Box::new(html! { p { "content" } }),
            None,
        );
        let html = page.render().into_string();
        assert!(html.contains(r#"href="/conduct""#));
        assert!(html.contains(r#"href="/privacy""#));
        assert!(html.contains(r#"href="/terms""#));
        assert!(html.contains(r#"href="/rate-limits""#));
        assert!(html.contains(r#"href="/docs/api""#));
        let year = chrono::Utc::now().format("%Y");
        let expected = format!("© {year} COREYJA LLC<");
        assert!(
            html.contains(&expected),
            "footer missing copyright line for year {year}"
        );
        assert_eq!(
            html.matches("COREYJA LLC").count(),
            1,
            "a regular page names the operator once, in the footer"
        );
    }
}
