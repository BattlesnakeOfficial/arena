//! Discord webhook notifications for community events, plus the OAuth2
//! config for account linking (DEV-3011).
//!
//! [`DiscordNotifier`] is a no-op when no webhook URL is configured
//! (`arena/discord/webhook-url` absent from setec), mirroring the Mailer convention:
//! the code compiles and runs everywhere, and sending only becomes real
//! once the URL is set. Callers treat a send as best-effort — a failed
//! notification must never break the operation that triggered it.
//!
//! All payloads include `allowed_mentions: {parse: []}` to suppress
//! Discord's default mention parsing. This prevents `@everyone`/`@here`
//! injection from user-controlled identifiers (snake names, play
//! usernames) that appear in message content.
//!
//! [`DiscordOAuthConfig`] (built from the `arena/discord/oauth-client-*`
//! setec pair) drives the connect flow on Settings — `identify` scope only,
//! tokens never stored, identity only. Absent secrets leave the whole flow
//! dark.

use cja_secret::Secret;
use color_eyre::eyre::Context as _;
use serde::Deserialize;

use crate::secrets::AppSecrets;

// --- Account linking (DEV-3011) ---

/// Discord OAuth2 config for account linking. Built from setec secrets in
/// `AppState::from_config` (not env). URL fields are overridable so tests
/// can point at a mock OAuth server, like GitHubOAuthConfig.
#[derive(Clone, Debug)]
pub struct DiscordOAuthConfig {
    pub client_id: Secret<String>,
    pub client_secret: Secret<String>,
    /// Derived from the app's public base URL at boot:
    /// `{base_url}/settings/discord/callback`.
    pub redirect_uri: String,
    pub authorize_url: String, // prod: https://discord.com/oauth2/authorize
    pub token_url: String,     // prod: https://discord.com/api/oauth2/token
    pub api_url: String,       // prod: https://discord.com/api/v10 (users/@me base)
}

impl DiscordOAuthConfig {
    /// The production construction: the setec secret pair (as loaded into
    /// [`AppSecrets`]) plus the app's public base URL. `Some` only when
    /// BOTH halves of the pair are present (the optional-secret pairing —
    /// either one missing leaves linking dark: routes 404, the Settings
    /// section hides), with prod endpoint URLs and the redirect URI
    /// derived from the base URL. [`AppState::from_config`][state] builds
    /// the `discord_oauth` field with exactly this call; the method exists
    /// as a seam so tests can pin the secret-to-config path without
    /// booting full app state.
    ///
    /// [state]: crate::state::AppState::from_config
    pub fn from_app_secrets(secrets: Option<&AppSecrets>, base_url: &str) -> Option<Self> {
        let secrets = secrets?;
        let client_id = secrets.discord_oauth_client_id.clone()?;
        let client_secret = secrets.discord_oauth_client_secret.clone()?;
        Some(Self {
            client_id,
            client_secret,
            redirect_uri: format!(
                "{}/settings/discord/callback",
                base_url.trim_end_matches('/')
            ),
            authorize_url: "https://discord.com/oauth2/authorize".to_string(),
            token_url: "https://discord.com/api/oauth2/token".to_string(),
            api_url: "https://discord.com/api/v10".to_string(),
        })
    }
}

/// Callback query params. All optional: `error` (user denied / Discord
/// error) is handled before the code path.
#[derive(Debug, Deserialize)]
pub struct DiscordCallbackParams {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Token exchange response — only `access_token` is used; serde ignores the
/// rest (no deny_unknown_fields).
#[derive(Debug, Deserialize)]
pub struct DiscordTokenResponse {
    pub access_token: String,
}

/// `/users/@me` response. `id` is a string snowflake (Discord's
/// convention); parse to i64 before storing.
#[derive(Debug, Deserialize)]
pub struct DiscordUser {
    pub id: String,
    pub username: String,
}

/// Posts community events to a Discord webhook, or silently drops them
/// when no webhook URL is configured. Cloneable (the client is cheap to
/// clone) so it can live in `AppState` and be moved into spawned sends.
#[derive(Clone)]
pub struct DiscordNotifier {
    /// Read at send time, so a rotation in setec takes effect without a restart.
    webhook_url: Option<Secret<String>>,
    http: reqwest::Client,
}

impl DiscordNotifier {
    pub fn new(webhook_url: Option<Secret<String>>, http: reqwest::Client) -> Self {
        Self { webhook_url, http }
    }

    /// A disabled notifier that drops every send. Used in tests and
    /// anywhere Discord must be inert.
    pub fn disabled() -> Self {
        Self {
            webhook_url: None,
            http: reqwest::Client::new(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.webhook_url.is_some()
    }

    /// Send a message to the Discord webhook. When disabled, logs at info
    /// and returns `Ok(())` without any network call. When enabled, POSTs
    /// the message and errors on a non-2xx response; callers log-and-continue
    /// rather than propagate.
    ///
    /// The payload includes `allowed_mentions: { "parse": [] }` to suppress
    /// all mention parsing — prevents `@everyone`/`@here` injection from
    /// user-controlled content like snake names.
    pub async fn send(&self, content: &str) -> cja::Result<()> {
        let Some(url) = self.webhook_url.as_ref().map(Secret::current) else {
            tracing::info!(content = %content, "Discord disabled (no webhook URL); not sending");
            return Ok(());
        };

        let response = self
            .http
            .post(url.as_str())
            .json(&serde_json::json!({
                "content": content,
                "allowed_mentions": { "parse": [] }
            }))
            .send()
            .await
            // The webhook URL is a credential; reqwest errors print it.
            .map_err(reqwest::Error::without_url)
            .wrap_err("Failed to send request to Discord webhook")?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(cja::color_eyre::eyre::eyre!(
                "Discord webhook returned {status}: {body}"
            ));
        }

        tracing::info!(content = %content, "Discord notification sent");
        Ok(())
    }

    /// Notify that a global cap tripped. Labels are static, with no caller
    /// identifiers; failures are logged without affecting the refused request.
    pub fn notify_global_cap_tripped(&self, what: &str, limit: i64) {
        let message = global_cap_message(what, limit);
        let notifier = self.clone();
        tokio::spawn(async move {
            if let Err(e) = notifier.send(&message).await {
                tracing::warn!(error = %e, "Failed to send Discord global-cap notification");
            }
        });
    }

    /// Notify that a new user signed up via GitHub OAuth. Fire-and-forget:
    /// runs in a spawned task, failures are logged, never propagated.
    pub fn notify_user_signup(&self, username: &str) {
        let message = user_signup_message(username);
        let notifier = self.clone();
        tokio::spawn(async move {
            if let Err(e) = notifier.send(&message).await {
                tracing::warn!(error = %e, "Failed to send Discord user-signup notification");
            }
        });
    }

    /// Notify that a play.battlesnake.com account was claimed. Fire-and-forget.
    pub fn notify_account_claimed(&self, play_username: &str, snakes_migrated: usize) {
        let message = account_claimed_message(play_username, snakes_migrated);
        let notifier = self.clone();
        tokio::spawn(async move {
            if let Err(e) = notifier.send(&message).await {
                tracing::warn!(error = %e, "Failed to send Discord account-claimed notification");
            }
        });
    }

    /// Notify that a new public snake was registered. Fire-and-forget.
    pub fn notify_snake_registered(&self, snake_name: &str, username: &str) {
        let message = snake_registered_message(snake_name, username);
        let notifier = self.clone();
        tokio::spawn(async move {
            if let Err(e) = notifier.send(&message).await {
                tracing::warn!(error = %e, "Failed to send Discord snake-registered notification");
            }
        });
    }
}

// --- Message builders (private, testable from in-file tests) ---

/// Longest interpolated name we'll show. Snake names have no length limit
/// anywhere, and a message past Discord's 2000-char content cap gets a 400
/// and is silently dropped — truncating keeps the notification deliverable
/// no matter what the name is.
const MAX_NAME_CHARS: usize = 100;

fn truncated(name: &str) -> String {
    if name.chars().count() <= MAX_NAME_CHARS {
        name.to_string()
    } else {
        let cut: String = name.chars().take(MAX_NAME_CHARS).collect();
        format!("{cut}…")
    }
}

fn global_cap_message(what: &str, limit: i64) -> String {
    format!(
        "⚠️ Global {what} cap tripped: more than {limit} in the last hour; new requests are being refused."
    )
}

fn user_signup_message(username: &str) -> String {
    format!("👋 {} just joined Battlesnake", truncated(username))
}

fn account_claimed_message(play_username: &str, snakes_migrated: usize) -> String {
    format!(
        "🎉 {} claimed their play.battlesnake.com account ({snakes_migrated} snake(s) migrated)",
        truncated(play_username)
    )
}

fn snake_registered_message(snake_name: &str, username: &str) -> String {
    format!(
        "🐍 {} slithered into the arena (by {})",
        truncated(snake_name),
        truncated(username)
    )
}

#[cfg(test)]
const WEBHOOK_SECRET: &str = "arena/discord/webhook-url";

#[cfg(test)]
const OAUTH_ID_SECRET: &str = "arena/discord/oauth-client-id";

#[cfg(test)]
const OAUTH_SECRET_SECRET: &str = "arena/discord/oauth-client-secret";

/// A webhook secret handle holding `url`, for tests that need an enabled
/// notifier.
#[cfg(test)]
pub async fn test_webhook_url(url: &str) -> Secret<String> {
    cja_secret::FakeSetec::new([(WEBHOOK_SECRET, url.as_bytes())])
        .store()
        .declare::<String>(WEBHOOK_SECRET)
        .await
        .expect("fake webhook secret")
}

/// A Discord OAuth config for tests, backed by the fake setec pair
/// (client id `discord-client`, secret `discord-secret`) and pointing at
/// the given mock OAuth server.
#[cfg(test)]
pub async fn test_oauth_config(
    authorize_url: &str,
    token_url: &str,
    api_url: &str,
) -> DiscordOAuthConfig {
    let fake = cja_secret::FakeSetec::new([
        (OAUTH_ID_SECRET, b"discord-client".as_slice()),
        (OAUTH_SECRET_SECRET, b"discord-secret".as_slice()),
    ]);
    let store = fake.store();
    let client_id = store
        .declare::<String>(OAUTH_ID_SECRET)
        .await
        .expect("fake oauth client id");
    let client_secret = store
        .declare::<String>(OAUTH_SECRET_SECRET)
        .await
        .expect("fake oauth client secret");
    DiscordOAuthConfig {
        client_id,
        client_secret,
        redirect_uri: "https://arena.example/settings/discord/callback".to_string(),
        authorize_url: authorize_url.to_string(),
        token_url: token_url.to_string(),
        api_url: api_url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn configured_notifier(base_url: String) -> DiscordNotifier {
        DiscordNotifier::new(
            Some(test_webhook_url(&base_url).await),
            reqwest::Client::new(),
        )
    }

    #[tokio::test]
    async fn send_uses_the_current_webhook_after_rotation() {
        let old = MockServer::start().await;
        let new = MockServer::start().await;
        for (server, hits) in [(&old, 1), (&new, 1)] {
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(204))
                .expect(hits)
                .mount(server)
                .await;
        }

        let fake = cja_secret::FakeSetec::new([(WEBHOOK_SECRET, old.uri().as_bytes())]);
        let (secrets, refresher) = fake
            .store()
            .load::<crate::secrets::AppSecrets>()
            .await
            .unwrap();
        let notifier = DiscordNotifier::new(secrets.discord_webhook_url, reqwest::Client::new());
        notifier.send("before").await.unwrap();

        fake.rotate(WEBHOOK_SECRET, new.uri().as_bytes());
        refresher.refresh().await.unwrap();
        notifier.send("after").await.unwrap();
    }

    #[tokio::test]
    async fn oauth_config_from_app_secrets_configures_with_the_full_pair() {
        // The production secret-to-OAuth path: AppSecrets loaded from setec
        // (FakeSetec stands in for setec; `load` is the same machinery
        // `load_from_env` uses), then the exact construction
        // `AppState::from_config` performs. Both halves present ->
        // configured, with the redirect URI derived from the public base
        // URL and the prod endpoints.
        let (secrets, _refresher) = cja_secret::FakeSetec::new([
            (OAUTH_ID_SECRET, "discord-client".as_bytes()),
            (OAUTH_SECRET_SECRET, "discord-secret".as_bytes()),
        ])
        .store()
        .load::<crate::secrets::AppSecrets>()
        .await
        .unwrap();

        let config =
            DiscordOAuthConfig::from_app_secrets(Some(&secrets), "https://arena.battlesnake.com")
                .expect("the full secret pair configures OAuth");
        assert_eq!(config.client_id.current().as_str(), "discord-client");
        assert_eq!(config.client_secret.current().as_str(), "discord-secret");
        assert_eq!(config.authorize_url, "https://discord.com/oauth2/authorize");
        assert_eq!(config.token_url, "https://discord.com/api/oauth2/token");
        assert_eq!(config.api_url, "https://discord.com/api/v10");
        assert_eq!(
            config.redirect_uri,
            "https://arena.battlesnake.com/settings/discord/callback"
        );

        // A trailing slash on the base URL must not double up.
        let slashed =
            DiscordOAuthConfig::from_app_secrets(Some(&secrets), "https://arena.battlesnake.com/")
                .expect("the full secret pair configures OAuth");
        assert_eq!(
            slashed.redirect_uri,
            "https://arena.battlesnake.com/settings/discord/callback"
        );
    }

    #[tokio::test]
    async fn oauth_config_from_app_secrets_stays_dark_without_the_full_pair() {
        // Only the client id: dark.
        let (secrets, _refresher) =
            cja_secret::FakeSetec::new([(OAUTH_ID_SECRET, "discord-client".as_bytes())])
                .store()
                .load::<crate::secrets::AppSecrets>()
                .await
                .unwrap();
        assert!(
            DiscordOAuthConfig::from_app_secrets(Some(&secrets), "https://arena.example").is_none()
        );

        // Only the client secret: dark.
        let (secrets, _refresher) =
            cja_secret::FakeSetec::new([(OAUTH_SECRET_SECRET, "discord-secret".as_bytes())])
                .store()
                .load::<crate::secrets::AppSecrets>()
                .await
                .unwrap();
        assert!(
            DiscordOAuthConfig::from_app_secrets(Some(&secrets), "https://arena.example").is_none()
        );

        // An empty setec loads both fields None: dark (the merge-before-
        // secrets world; the /me section and route 404s are pinned by the
        // route tests).
        let (secrets, _refresher) = cja_secret::FakeSetec::default()
            .store()
            .load::<crate::secrets::AppSecrets>()
            .await
            .unwrap();
        assert!(
            DiscordOAuthConfig::from_app_secrets(Some(&secrets), "https://arena.example").is_none()
        );

        // No setec at all (local dev, tests, e2e): dark.
        assert!(DiscordOAuthConfig::from_app_secrets(None, "https://arena.example").is_none());
    }

    #[tokio::test]
    async fn absent_secret_leaves_the_notifier_disabled() {
        let (secrets, _refresher) = cja_secret::FakeSetec::default()
            .store()
            .load::<crate::secrets::AppSecrets>()
            .await
            .unwrap();
        let notifier = DiscordNotifier::new(secrets.discord_webhook_url, reqwest::Client::new());
        assert!(!notifier.is_enabled());
        notifier.send("test").await.unwrap();
    }

    #[tokio::test]
    async fn disabled_notifier_is_a_noop_ok() {
        let notifier = DiscordNotifier::disabled();
        assert!(!notifier.is_enabled());
        // No network, no panic, just Ok.
        notifier.send("test").await.unwrap();
    }

    #[tokio::test]
    async fn configured_notifier_posts_to_webhook() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("test message"))
            .and(body_string_contains("content"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let notifier = configured_notifier(server.uri()).await;
        notifier.send("test message").await.unwrap();
    }

    #[tokio::test]
    async fn send_includes_allowed_mentions_to_suppress_pings() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("allowed_mentions"))
            .and(body_string_contains("\"parse\":[]"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let notifier = configured_notifier(server.uri()).await;
        notifier.send("test message").await.unwrap();
    }

    #[tokio::test]
    async fn send_logs_content() {
        let capture = crate::test_capture::Capture::shared();
        let login = format!("octocat-{}", uuid::Uuid::new_v4().simple());
        let message = user_signup_message(&login);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        configured_notifier(server.uri())
            .await
            .send(&message)
            .await
            .unwrap();
        DiscordNotifier::disabled().send(&message).await.unwrap();

        for line in [
            "Discord notification sent",
            "Discord disabled (no webhook URL); not sending",
        ] {
            assert!(
                capture.log_lines().iter().any(|fields| {
                    fields.get("message").map(String::as_str) == Some(line)
                        && fields.get("content") == Some(&message)
                }),
                "no {line:?} line with content={message:?}"
            );
        }
    }

    #[tokio::test]
    async fn transport_errors_do_not_print_the_webhook_url() {
        // A freed port refuses the connection.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}/api/webhooks/1/webhook-token");

        let err = configured_notifier(url).await.send("x").await.unwrap_err();
        assert!(!format!("{err:#}").contains("webhook-token"), "{err:#}");
    }

    #[tokio::test]
    async fn non_2xx_from_discord_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .mount(&server)
            .await;

        let notifier = configured_notifier(server.uri()).await;
        let err = notifier.send("test").await.unwrap_err();
        assert!(err.to_string().contains("429"));
    }

    #[test]
    fn global_cap_message_has_only_label_and_limit() {
        for what in ["signup", "recovery"] {
            let message = global_cap_message(what, 600);
            assert_eq!(
                message,
                format!(
                    "⚠️ Global {what} cap tripped: more than 600 in the last hour; new requests are being refused."
                )
            );
            assert!(!message.contains("run.app"));
            assert!(!message.contains('@'));
        }
    }

    #[test]
    fn user_signup_message_contains_login() {
        let msg = user_signup_message("octocat");
        assert!(msg.contains("octocat"));
        assert!(msg.contains("joined"));
    }

    #[test]
    fn account_claimed_message_contains_username_and_count() {
        let msg = account_claimed_message("old_snake_fan", 3);
        assert!(msg.contains("old_snake_fan"));
        assert!(msg.contains("3"));
        assert!(msg.contains("claimed"));
    }

    #[test]
    fn snake_registered_message_contains_name_and_login() {
        let msg = snake_registered_message("Slitherbot", "octocat");
        assert!(msg.contains("Slitherbot"));
        assert!(msg.contains("octocat"));
        assert!(msg.contains("slithered"));
    }

    #[test]
    fn oversized_names_are_truncated_below_discord_cap() {
        // A pathological snake name must not push content past Discord's
        // 2000-char cap (which drops the message with a 400).
        let huge = "n".repeat(5000);
        let msg = snake_registered_message(&huge, "dev");
        assert!(msg.chars().count() < 2000);
        assert!(msg.contains('…'));
    }
}
