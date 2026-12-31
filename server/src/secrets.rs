//! Secrets read from setec (DEV-1919).
//!
//! In production arena joins the tailnet in-process (`SETEC_TRANSPORT=tailnet`,
//! keyless via workload identity federation) and loads [`AppSecrets`] at boot,
//! failing fast if setec is unreachable or a grant is missing. The refresher
//! then picks up newly activated versions, so rotating a secret in setec needs
//! no redeploy.
//!
//! Without `SETEC_SERVER` (local dev, tests, e2e) arena boots with no secrets
//! and every secret-backed feature stays disabled, the same as an unset env var
//! used to.

use cja_secret::{Refresher, Secret, SecretStore, Secrets, SetecConfig};
use color_eyre::eyre::Context as _;

#[derive(Clone, Secrets)]
pub struct AppSecrets {
    /// Discord webhook for community notifications. Absent means disabled.
    #[secret("arena/discord/webhook-url")]
    pub discord_webhook_url: Option<Secret<String>>,

    /// Eyes ingest token (`arena/eyes/token`). Absent means fall back to the
    /// `EYES_TOKEN` env var, then boot tokenless. Read once at boot; rotating
    /// it in setec needs an arena restart (DEV-1966).
    #[secret("arena/eyes/token")]
    pub eyes_token: Option<Secret<String>>,

    /// Discord webhook for the private weekly highlights digest. Must never
    /// be the community webhook (`arena/discord/webhook-url`) — highlights
    /// go to a private channel only. Absent means the weekly post is
    /// skipped (logged once per week; DEV-1993). Creating the secret later
    /// needs an arena restart: the refresher only tracks names present at
    /// boot.
    #[secret("arena/discord/highlights-webhook-url")]
    pub discord_highlights_webhook_url: Option<Secret<String>>,

    /// Discord OAuth client id for account linking (DEV-3011). Absent (with
    /// the secret below) means the Settings Discord section and routes stay
    /// dark.
    #[secret("arena/discord/oauth-client-id")]
    pub discord_oauth_client_id: Option<Secret<String>>,

    /// Discord OAuth client secret. Absent means linking stays dark. Read at
    /// ceremony time, so a setec rotation takes effect without a restart; a
    /// secret created after boot needs a redeploy (the refresher only tracks
    /// names present at boot).
    #[secret("arena/discord/oauth-client-secret")]
    pub discord_oauth_client_secret: Option<Secret<String>>,

    // The Battlesnake app's push keys (DEV-3536, docs/phone-notifications.md).
    // Read once at boot: creating or changing one needs a restart. A missing
    // or broken pair leaves phone messages off for its environment.
    /// Contents of the production key's `.p8` file.
    #[secret("arena/apple/push-key")]
    pub apple_push_key: Option<Secret<String>>,

    #[secret("arena/apple/push-key-id")]
    pub apple_push_key_id: Option<Secret<String>>,

    /// Apple team id, shared by both keys.
    #[secret("arena/apple/push-team-id")]
    pub apple_push_team_id: Option<Secret<String>>,

    /// Contents of the sandbox key's `.p8` file.
    #[secret("arena/apple/push-sandbox-key")]
    pub apple_push_sandbox_key: Option<Secret<String>>,

    #[secret("arena/apple/push-sandbox-key-id")]
    pub apple_push_sandbox_key_id: Option<Secret<String>>,
}

/// Loads [`AppSecrets`] from setec when `SETEC_SERVER` is set; `None` otherwise.
pub async fn load_from_env() -> cja::Result<Option<(AppSecrets, Refresher)>> {
    if std::env::var_os("SETEC_SERVER").is_none() {
        tracing::info!("SETEC_SERVER not set, secret-backed features disabled");
        return Ok(None);
    }
    let config = SetecConfig::from_env().wrap_err("Invalid setec config")?;
    let (secrets, refresher) = SecretStore::connect(config)
        .await
        .wrap_err("Failed to connect to setec")?
        .load::<AppSecrets>()
        .await
        .wrap_err("Failed to load secrets from setec")?;
    tracing::info!(
        discord_webhook_url = presence(secrets.discord_webhook_url.as_ref()),
        eyes_token = presence(secrets.eyes_token.as_ref()),
        discord_highlights_webhook_url = presence(secrets.discord_highlights_webhook_url.as_ref()),
        discord_oauth_client_id = presence(secrets.discord_oauth_client_id.as_ref()),
        discord_oauth_client_secret = presence(secrets.discord_oauth_client_secret.as_ref()),
        apple_push_key = presence(secrets.apple_push_key.as_ref()),
        apple_push_key_id = presence(secrets.apple_push_key_id.as_ref()),
        apple_push_team_id = presence(secrets.apple_push_team_id.as_ref()),
        apple_push_sandbox_key = presence(secrets.apple_push_sandbox_key.as_ref()),
        apple_push_sandbox_key_id = presence(secrets.apple_push_sandbox_key_id.as_ref()),
        "Arena secrets loaded from setec"
    );
    Ok(Some((secrets, refresher)))
}

/// `present`/`missing` for an optional secret, for logs. Never the value.
fn presence<T>(secret: Option<&Secret<T>>) -> &'static str {
    if secret.is_some() {
        "present"
    } else {
        "missing"
    }
}

/// Resolve the Eyes ingest token: the setec value wins over the `EYES_TOKEN`
/// env value; whitespace-only values count as unset. Pure so tests decide
/// precedence without ambient env. Never log the resolved value.
pub fn resolve_eyes_token(setec: Option<&Secret<String>>, env: Option<String>) -> Option<String> {
    fn clean(value: String) -> Option<String> {
        let trimmed = value.trim().to_owned();
        (!trimmed.is_empty()).then_some(trimmed)
    }
    setec
        .map(|secret| secret.current().as_str().to_owned())
        .and_then(clean)
        .or_else(|| env.and_then(clean))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EYES_TOKEN_KEY: &str = "arena/eyes/token";

    async fn setec_token(value: &str) -> Secret<String> {
        cja_secret::FakeSetec::new([(EYES_TOKEN_KEY, value.as_bytes())])
            .store()
            .declare::<String>(EYES_TOKEN_KEY)
            .await
            .expect("fake eyes token secret")
    }

    #[tokio::test]
    async fn setec_token_wins_over_env() {
        let secret = setec_token("eyes_setec").await;
        let resolved = resolve_eyes_token(Some(&secret), Some("eyes_env".into()));
        assert_eq!(resolved.as_deref(), Some("eyes_setec"));
    }

    #[tokio::test]
    async fn env_used_when_setec_absent() {
        let resolved = resolve_eyes_token(None, Some("eyes_env".into()));
        assert_eq!(resolved.as_deref(), Some("eyes_env"));
    }

    #[tokio::test]
    async fn none_when_both_absent() {
        let resolved = resolve_eyes_token(None, None);
        assert_eq!(resolved, None);
    }

    #[tokio::test]
    async fn whitespace_only_is_absent() {
        let secret = setec_token("  ").await;
        let resolved = resolve_eyes_token(Some(&secret), Some("  ".into()));
        assert_eq!(resolved, None);
    }

    #[tokio::test]
    async fn appsecrets_loads_the_eyes_token_key() {
        let (secrets, _refresher) =
            cja_secret::FakeSetec::new([(EYES_TOKEN_KEY, "eyes_setec".as_bytes())])
                .store()
                .load::<AppSecrets>()
                .await
                .unwrap();
        assert!(secrets.eyes_token.is_some());

        // Safe to merge before setec has the key: absent boots tokenless.
        let (secrets, _refresher) = cja_secret::FakeSetec::default()
            .store()
            .load::<AppSecrets>()
            .await
            .unwrap();
        assert!(secrets.eyes_token.is_none());

        // The highlights webhook follows the same optional pattern: absent
        // boots fine with the field None, like eyes_token (the weekly post
        // is skipped and logged once per week).
        assert!(secrets.discord_highlights_webhook_url.is_none());

        // The Discord OAuth pair follows the same optional pattern
        // (DEV-3011): present loads Some, absent loads None so linking
        // stays dark.
        let (secrets, _refresher) = cja_secret::FakeSetec::new([
            (EYES_TOKEN_KEY, "eyes_setec".as_bytes()),
            ("arena/discord/oauth-client-id", b"discord-client"),
            ("arena/discord/oauth-client-secret", b"discord-secret"),
        ])
        .store()
        .load::<AppSecrets>()
        .await
        .unwrap();
        assert!(secrets.discord_oauth_client_id.is_some());
        assert!(secrets.discord_oauth_client_secret.is_some());
        let (secrets, _refresher) = cja_secret::FakeSetec::default()
            .store()
            .load::<AppSecrets>()
            .await
            .unwrap();
        assert!(secrets.discord_oauth_client_id.is_none());
        assert!(secrets.discord_oauth_client_secret.is_none());

        // The app's push keys are optional too (DEV-3536). Every name maps
        // to its own field.
        let push = |secrets: &AppSecrets| {
            [
                &secrets.apple_push_key,
                &secrets.apple_push_key_id,
                &secrets.apple_push_team_id,
                &secrets.apple_push_sandbox_key,
                &secrets.apple_push_sandbox_key_id,
            ]
            .map(|secret| secret.as_ref().map(|secret| secret.current().to_string()))
        };
        assert_eq!(push(&secrets), [const { None }; 5]);
        let (secrets, _refresher) = cja_secret::FakeSetec::new([
            ("arena/apple/push-key", b"key".as_slice()),
            ("arena/apple/push-key-id", b"key-id"),
            ("arena/apple/push-team-id", b"team-id"),
            ("arena/apple/push-sandbox-key", b"sandbox-key"),
            ("arena/apple/push-sandbox-key-id", b"sandbox-key-id"),
        ])
        .store()
        .load::<AppSecrets>()
        .await
        .unwrap();
        assert_eq!(
            push(&secrets),
            ["key", "key-id", "team-id", "sandbox-key", "sandbox-key-id"]
                .map(|value| Some(value.to_owned()))
        );
    }
}
