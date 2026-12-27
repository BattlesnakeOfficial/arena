//! Apple's push service (APNs), over HTTP/2 with token authentication
//! (DEV-3536).
//!
//! [`ApplePush`] is off for an environment until its key is in setec, like
//! `Mailer` and `DiscordNotifier`: the code runs everywhere and answers
//! [`Answer::TransportDisabled`] without a network call. Apple limits our
//! topic-specific keys to one environment, so production and sandbox each
//! have their own signer and one never stands in for the other.
//!
//! The push token is part of the request URL. Nothing here may log a URL, a
//! token, a JWT or a key.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use cja_secret::Secret;
use color_eyre::eyre::{Context as _, eyre};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use uuid::Uuid;

use crate::models::phone::AppleEnvironment;
use crate::secrets::AppSecrets;

/// The Battlesnake app's bundle id.
pub const TOPIC: &str = "com.coreyja.battlesnake";

const PRODUCTION_URL: &str = "https://api.push.apple.com";
const SANDBOX_URL: &str = "https://api.sandbox.push.apple.com";

/// Apple refuses provider tokens older than 60 minutes.
const TOKEN_RENEW_AFTER: TimeDelta = TimeDelta::minutes(50);
/// Apple complains about provider tokens renewed more often than this.
const TOKEN_MIN_AGE: TimeDelta = TimeDelta::minutes(20);

const MAX_REASON_CHARS: usize = 64;

#[derive(Clone)]
pub struct ApplePush {
    inner: Option<Arc<Inner>>,
}

struct Inner {
    /// One client for every send: Apple wants long-lived connections.
    http: reqwest::Client,
    production_url: String,
    sandbox_url: String,
    production: Option<Signer>,
    sandbox: Option<Signer>,
}

impl Inner {
    fn target(&self, environment: AppleEnvironment) -> (&str, Option<&Signer>) {
        match environment {
            AppleEnvironment::Production => (&self.production_url, self.production.as_ref()),
            AppleEnvironment::Sandbox => (&self.sandbox_url, self.sandbox.as_ref()),
        }
    }
}

pub struct PushMessage<'a> {
    pub title: &'a str,
    pub body: &'a str,
    /// A later message with the same id replaces the earlier one on the
    /// lock screen.
    pub collapse_id: Option<&'a str>,
    pub notification_id: Uuid,
    pub kind: &'a str,
    pub link: Option<&'a str>,
    /// Nothing is sent, and Apple keeps nothing, from this moment on.
    pub expires_at: DateTime<Utc>,
}

impl PushMessage<'_> {
    fn payload(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "aps": {
                "alert": { "title": self.title, "body": self.body },
                "sound": "default",
            },
            "notification_id": self.notification_id,
            "kind": self.kind,
        });
        if let Some(link) = self.link {
            payload["link"] = link.into();
        }
        payload
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Too old to send; decided here, without a request.
    Expired,
    /// No key for this environment; decided here, without a request.
    TransportDisabled,
    Accepted {
        status: u16,
    },
    /// The phone no longer accepts messages for the app.
    DeadToken {
        status: u16,
        reason: String,
    },
    /// Sending the same thing again won't help. Usually our setup is wrong.
    Rejected {
        status: u16,
        reason: String,
    },
    /// Temporary.
    Retry {
        status: Option<u16>,
        reason: String,
    },
}

impl Answer {
    fn classify(status: u16, reason: String) -> Self {
        match (status, reason.as_str()) {
            (200, _) => Self::Accepted { status },
            (410, _) => Self::DeadToken { status, reason },
            (429 | 500..=599, _) | (403, "ExpiredProviderToken") | (400, "IdleTimeout") => {
                Self::Retry {
                    status: Some(status),
                    reason,
                }
            }
            _ => Self::Rejected { status, reason },
        }
    }

    /// Log what became of one phone's message. Ids, status and reason only.
    pub fn log(&self, notification_id: Uuid, phone_id: Uuid) {
        match self {
            Self::Expired => {
                tracing::info!(%notification_id, %phone_id, "Phone message expired before sending");
            }
            Self::TransportDisabled => {
                tracing::info!(%notification_id, %phone_id, "No Apple push key for this phone's environment");
            }
            Self::Accepted { status } => {
                tracing::info!(%notification_id, %phone_id, status, "Apple accepted the phone message");
            }
            Self::DeadToken { status, reason } => {
                tracing::info!(%notification_id, %phone_id, status, reason, "Apple says this phone's push token is dead");
            }
            // One odd phone, and it comes back with every message.
            Self::Rejected { status, reason } if reason == "BadDeviceToken" => {
                tracing::warn!(%notification_id, %phone_id, status, reason, "Apple rejected the phone's push token");
            }
            Self::Rejected { status, reason } => {
                tracing::error!(%notification_id, %phone_id, status, reason, "Apple rejected the phone message; check the push key and topic");
            }
            Self::Retry { status, reason } => {
                tracing::warn!(%notification_id, %phone_id, status, reason, "Apple didn't take the phone message yet");
            }
        }
    }
}

struct CachedToken {
    jwt: String,
    issued_at: DateTime<Utc>,
}

/// One topic-specific key and its provider token.
struct Signer {
    key: EcdsaKeyPair,
    key_id: String,
    team_id: String,
    cached: Mutex<Option<CachedToken>>,
}

impl Signer {
    fn new(pkcs8: &[u8], key_id: &str, team_id: &str) -> cja::Result<Self> {
        // FIXED (raw r||s) is what a JWT needs. Apple answers an ASN.1
        // signature with the same 403 as a wrong key.
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8,
            &SystemRandom::new(),
        )
        .map_err(|_| eyre!("not a P-256 PKCS#8 private key"))?;
        Ok(Self {
            key,
            key_id: key_id.to_owned(),
            team_id: team_id.to_owned(),
            cached: Mutex::new(None),
        })
    }

    /// The provider token to use at `now`, signed again after 50 minutes.
    fn token(&self, now: DateTime<Utc>) -> cja::Result<String> {
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(token) = cached.as_ref()
            && now - token.issued_at < TOKEN_RENEW_AFTER
        {
            return Ok(token.jwt.clone());
        }
        let encode = |value: serde_json::Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let signed_part = format!(
            "{}.{}",
            encode(serde_json::json!({ "alg": "ES256", "kid": self.key_id })),
            encode(serde_json::json!({ "iss": self.team_id, "iat": now.timestamp() })),
        );
        let signature = self
            .key
            .sign(&SystemRandom::new(), signed_part.as_bytes())
            .map_err(|_| eyre!("Failed to sign the Apple provider token"))?;
        let jwt = format!(
            "{signed_part}.{}",
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        );
        *cached = Some(CachedToken {
            jwt: jwt.clone(),
            issued_at: now,
        });
        Ok(jwt)
    }

    /// Apple called the token expired: sign a new one next time, unless this
    /// one is so young that Apple would complain about the renewal.
    fn forget_expired_token(&self, now: DateTime<Utc>) {
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if cached
            .as_ref()
            .is_some_and(|token| now - token.issued_at > TOKEN_MIN_AGE)
        {
            *cached = None;
        }
    }
}

/// The DER bytes of a `.p8` file.
fn decode_p8(pem: &str) -> cja::Result<Vec<u8>> {
    let base64: String = pem
        .lines()
        .filter(|line| !line.trim_start().starts_with("-----"))
        .flat_map(str::chars)
        .filter(|character| !character.is_whitespace())
        .collect();
    // The decoder's error quotes a byte of the key, so it is dropped.
    STANDARD
        .decode(base64)
        .map_err(|_| eyre!("not a base64 .p8 file"))
}

fn signer_from_secrets(
    environment: AppleEnvironment,
    team_id: Option<&Secret<String>>,
    key: Option<&Secret<String>>,
    key_id: Option<&Secret<String>>,
) -> Option<Signer> {
    let environment = environment.key();
    let (Some(team_id), Some(key), Some(key_id)) = (team_id, key, key_id) else {
        if key.is_none() && key_id.is_none() {
            tracing::info!(
                environment,
                "No Apple push key in setec, phone messages off"
            );
        } else {
            tracing::error!(
                environment,
                "Apple push secrets are incomplete, phone messages off"
            );
        }
        return None;
    };
    let (team_id, key, key_id) = (team_id.current(), key.current(), key_id.current());
    let (team_id, key_id) = (team_id.trim(), key_id.trim());
    if team_id.is_empty() || key_id.is_empty() || key.trim().is_empty() {
        tracing::error!(
            environment,
            "An Apple push secret is empty, phone messages off"
        );
        return None;
    }
    match decode_p8(&key).and_then(|pkcs8| Signer::new(&pkcs8, key_id, team_id)) {
        Ok(signer) => {
            tracing::info!(environment, "Apple push key loaded, phone messages on");
            Some(signer)
        }
        Err(error) => {
            tracing::error!(environment, error = %error, "Apple push key is unreadable, phone messages off");
            None
        }
    }
}

fn http_client() -> cja::Result<reqwest::Client> {
    reqwest::Client::builder()
        // Apple speaks only HTTP/2, which is negotiated by ALPN. A plain
        // builder uses native-tls here (google-cloud-* turns on
        // `default-tls`), and that one is built without ALPN.
        .use_rustls_tls()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        // Covers sending the request and reading the answer.
        .timeout(Duration::from_secs(10))
        .build()
        .wrap_err("Failed to create Apple push HTTP client")
}

impl ApplePush {
    /// Off for both environments.
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// Read once at boot: a new key needs a restart. A missing or broken
    /// key turns off its own environment and never stops the boot.
    pub fn from_app_secrets(secrets: Option<&AppSecrets>) -> cja::Result<Self> {
        let Some(secrets) = secrets else {
            return Ok(Self::disabled());
        };
        let team_id = secrets.apple_push_team_id.as_ref();
        let production = signer_from_secrets(
            AppleEnvironment::Production,
            team_id,
            secrets.apple_push_key.as_ref(),
            secrets.apple_push_key_id.as_ref(),
        );
        let sandbox = signer_from_secrets(
            AppleEnvironment::Sandbox,
            team_id,
            secrets.apple_push_sandbox_key.as_ref(),
            secrets.apple_push_sandbox_key_id.as_ref(),
        );
        if production.is_none() && sandbox.is_none() {
            return Ok(Self::disabled());
        }
        Ok(Self {
            inner: Some(Arc::new(Inner {
                http: http_client()?,
                production_url: PRODUCTION_URL.to_owned(),
                sandbox_url: SANDBOX_URL.to_owned(),
                production,
                sandbox,
            })),
        })
    }

    /// Can this environment's phones get messages?
    pub fn is_enabled(&self, environment: AppleEnvironment) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.target(environment).1.is_some())
    }

    /// Send one message to one phone. Never errors: whatever goes wrong is
    /// an [`Answer`].
    pub async fn send(
        &self,
        environment: AppleEnvironment,
        push_token: &str,
        message: &PushMessage<'_>,
    ) -> Answer {
        let Some(inner) = &self.inner else {
            return Answer::TransportDisabled;
        };
        let (base_url, Some(signer)) = inner.target(environment) else {
            return Answer::TransportDisabled;
        };
        let request = match build_request(&inner.http, base_url, signer, push_token, message) {
            Ok(request) => request,
            Err(error) => {
                tracing::error!(notification_id = %message.notification_id, error = %error, "Failed to build an Apple push request");
                return Answer::Retry {
                    status: None,
                    reason: "request_not_built".to_owned(),
                };
            }
        };
        // Last thing before the request, with no await in between.
        if Utc::now() >= message.expires_at {
            return Answer::Expired;
        }
        let response = match inner.http.execute(request).await {
            Ok(response) => response,
            Err(error) => {
                let reason = if error.is_timeout() {
                    "timeout"
                } else {
                    "connection_failed"
                };
                // reqwest errors print the URL, and it contains the token.
                let error = cja::color_eyre::Report::new(error.without_url());
                tracing::warn!(notification_id = %message.notification_id, reason, error = %format!("{error:#}"), "No answer from Apple");
                return Answer::Retry {
                    status: None,
                    reason: reason.to_owned(),
                };
            }
        };
        let status = response.status().as_u16();
        let reason = if status == 200 {
            String::new()
        } else {
            read_reason(response).await
        };
        if reason == "ExpiredProviderToken" {
            signer.forget_expired_token(Utc::now());
        }
        Answer::classify(status, reason)
    }
}

fn build_request(
    http: &reqwest::Client,
    base_url: &str,
    signer: &Signer,
    push_token: &str,
    message: &PushMessage<'_>,
) -> cja::Result<reqwest::Request> {
    let mut authorization = HeaderValue::from_str(&format!("bearer {}", signer.token(Utc::now())?))
        .map_err(|_| eyre!("Apple provider token is not a valid header"))?;
    authorization.set_sensitive(true);
    let mut request = http
        .post(format!("{base_url}/3/device/{push_token}"))
        .header(AUTHORIZATION, authorization)
        .header("apns-topic", TOPIC)
        .header("apns-push-type", "alert")
        .header("apns-priority", "10")
        .header("apns-expiration", message.expires_at.timestamp())
        .header("apns-id", Uuid::new_v4().to_string())
        .json(&message.payload());
    if let Some(collapse_id) = message.collapse_id {
        request = request.header("apns-collapse-id", collapse_id);
    }
    request
        .build()
        .map_err(reqwest::Error::without_url)
        .wrap_err("Invalid Apple push request")
}

/// Apple's machine-readable reason, or `unknown`.
async fn read_reason(response: reqwest::Response) -> String {
    #[derive(serde::Deserialize)]
    struct Body {
        reason: String,
    }
    response.json::<Body>().await.map_or_else(
        |_| "unknown".to_owned(),
        |body| body.reason.chars().take(MAX_REASON_CHARS).collect(),
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A throwaway key, with the public half to check signatures.
    pub(crate) struct TestKey {
        pub key_id: String,
        pub pkcs8: Vec<u8>,
    }

    impl TestKey {
        pub(crate) fn generate(key_id: &str) -> Self {
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(
                &ECDSA_P256_SHA256_FIXED_SIGNING,
                &SystemRandom::new(),
            )
            .expect("generate a test key");
            Self {
                key_id: key_id.to_owned(),
                pkcs8: pkcs8.as_ref().to_vec(),
            }
        }

        pub(crate) fn p8(&self) -> String {
            format!(
                "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                STANDARD.encode(&self.pkcs8)
            )
        }

        /// Check a JWT's signature with this key and return header and claims.
        pub(crate) fn verify(&self, jwt: &str) -> (serde_json::Value, serde_json::Value) {
            use ring::signature::{ECDSA_P256_SHA256_FIXED, KeyPair as _, UnparsedPublicKey};

            let (signed_part, signature) = jwt.rsplit_once('.').expect("three JWT parts");
            let signature = URL_SAFE_NO_PAD.decode(signature).expect("base64url");
            assert_eq!(signature.len(), 64, "raw r||s, not ASN.1");
            let pair = EcdsaKeyPair::from_pkcs8(
                &ECDSA_P256_SHA256_FIXED_SIGNING,
                &self.pkcs8,
                &SystemRandom::new(),
            )
            .expect("test key");
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, pair.public_key().as_ref())
                .verify(signed_part.as_bytes(), &signature)
                .expect("signature made by this key");
            let (header, claims) = signed_part.split_once('.').expect("header and claims");
            let decode = |part: &str| {
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).expect("base64url"))
                    .expect("JSON")
            };
            (decode(header), decode(claims))
        }
    }

    pub(crate) const TEAM_ID: &str = "TESTTEAM01";

    impl ApplePush {
        /// The production client pointed at fake Apple servers.
        pub(crate) fn for_tests(
            production_url: &str,
            sandbox_url: &str,
            production: Option<&TestKey>,
            sandbox: Option<&TestKey>,
        ) -> Self {
            let signer =
                |key: &TestKey| Signer::new(&key.pkcs8, &key.key_id, TEAM_ID).expect("test signer");
            Self {
                inner: Some(Arc::new(Inner {
                    http: http_client().expect("test client"),
                    production_url: production_url.to_owned(),
                    sandbox_url: sandbox_url.to_owned(),
                    production: production.map(signer),
                    sandbox: sandbox.map(signer),
                })),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{TEAM_ID, TestKey};
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    const PUSH_TOKEN: &str = "00aa11bb22cc33dd44ee55ff66778899";

    fn message(expires_at: DateTime<Utc>) -> PushMessage<'static> {
        PushMessage {
            title: "Hovering Hobbs is out",
            body: "It gets no games.",
            collapse_id: Some("snake:1"),
            notification_id: Uuid::nil(),
            kind: "snake_matchmaking_paused",
            link: None,
            expires_at,
        }
    }

    #[test]
    fn payload_leaves_out_a_missing_link() {
        let mut message = message(Utc::now());
        let expected = serde_json::json!({
            "aps": {
                "alert": { "title": "Hovering Hobbs is out", "body": "It gets no games." },
                "sound": "default",
            },
            "notification_id": Uuid::nil(),
            "kind": "snake_matchmaking_paused",
        });
        assert_eq!(message.payload(), expected);
        message.link = Some("/battlesnakes");
        assert_eq!(message.payload()["link"], "/battlesnakes");
    }

    #[tokio::test]
    async fn every_answer_is_classified() {
        let accepted = |status| Answer::Accepted { status };
        let dead = |status, reason: &str| Answer::DeadToken {
            status,
            reason: reason.into(),
        };
        let rejected = |status, reason: &str| Answer::Rejected {
            status,
            reason: reason.into(),
        };
        let retry = |status, reason: &str| Answer::Retry {
            status: Some(status),
            reason: reason.into(),
        };
        let key = TestKey::generate("KEY1");
        for (status, reason, expected) in [
            (200, "", accepted(200)),
            (410, "Unregistered", dead(410, "Unregistered")),
            (410, "ExpiredToken", dead(410, "ExpiredToken")),
            (429, "TooManyRequests", retry(429, "TooManyRequests")),
            (
                429,
                "TooManyProviderTokenUpdates",
                retry(429, "TooManyProviderTokenUpdates"),
            ),
            (
                500,
                "InternalServerError",
                retry(500, "InternalServerError"),
            ),
            (503, "ServiceUnavailable", retry(503, "ServiceUnavailable")),
            (
                403,
                "ExpiredProviderToken",
                retry(403, "ExpiredProviderToken"),
            ),
            (400, "IdleTimeout", retry(400, "IdleTimeout")),
            (400, "BadDeviceToken", rejected(400, "BadDeviceToken")),
            (
                400,
                "DeviceTokenNotForTopic",
                rejected(400, "DeviceTokenNotForTopic"),
            ),
            (400, "TopicDisallowed", rejected(400, "TopicDisallowed")),
            (400, "BadTopic", rejected(400, "BadTopic")),
            (
                403,
                "InvalidProviderToken",
                rejected(403, "InvalidProviderToken"),
            ),
            (
                403,
                "BadEnvironmentKeyIdInToken",
                rejected(403, "BadEnvironmentKeyIdInToken"),
            ),
            (413, "PayloadTooLarge", rejected(413, "PayloadTooLarge")),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(serde_json::json!({ "reason": reason })),
                )
                .mount(&server)
                .await;
            let push = ApplePush::for_tests(&server.uri(), "http://unused", Some(&key), None);
            let answer = push
                .send(
                    AppleEnvironment::Production,
                    PUSH_TOKEN,
                    &message(Utc::now() + TimeDelta::hours(1)),
                )
                .await;
            assert_eq!(answer, expected, "{status} {reason}");
        }
    }

    #[tokio::test]
    async fn unreadable_and_long_reasons_are_bounded() {
        let key = TestKey::generate("KEY1");
        for (body, expected) in [
            ("not json".to_owned(), "unknown".to_owned()),
            (
                serde_json::json!({ "reason": "x".repeat(65) }).to_string(),
                "x".repeat(64),
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(400).set_body_string(body))
                .mount(&server)
                .await;
            let push = ApplePush::for_tests(&server.uri(), "http://unused", Some(&key), None);
            let answer = push
                .send(
                    AppleEnvironment::Production,
                    PUSH_TOKEN,
                    &message(Utc::now() + TimeDelta::hours(1)),
                )
                .await;
            assert_eq!(
                answer,
                Answer::Rejected {
                    status: 400,
                    reason: expected
                }
            );
        }
    }

    #[tokio::test]
    async fn local_answers_make_no_request() {
        let server = MockServer::start().await;
        let key = TestKey::generate("KEY1");
        let push = ApplePush::for_tests(&server.uri(), &server.uri(), Some(&key), None);
        let later = message(Utc::now() + TimeDelta::hours(1));
        assert_eq!(
            push.send(AppleEnvironment::Sandbox, PUSH_TOKEN, &later)
                .await,
            Answer::TransportDisabled
        );
        assert_eq!(
            ApplePush::disabled()
                .send(AppleEnvironment::Production, PUSH_TOKEN, &later)
                .await,
            Answer::TransportDisabled
        );
        assert_eq!(
            push.send(
                AppleEnvironment::Production,
                PUSH_TOKEN,
                &message(Utc::now())
            )
            .await,
            Answer::Expired
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn provider_token_is_signed_reused_and_renewed() {
        let key = TestKey::generate("KEY1");
        let signer = Signer::new(&key.pkcs8, &key.key_id, TEAM_ID).unwrap();
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let first = signer.token(start).unwrap();
        let (header, claims) = key.verify(&first);
        assert_eq!(header, serde_json::json!({ "alg": "ES256", "kid": "KEY1" }));
        assert_eq!(
            claims,
            serde_json::json!({ "iss": TEAM_ID, "iat": 1_800_000_000 })
        );

        let almost = start + TOKEN_RENEW_AFTER - TimeDelta::seconds(1);
        assert_eq!(signer.token(almost).unwrap(), first);
        let renewed = signer.token(start + TOKEN_RENEW_AFTER).unwrap();
        assert_ne!(renewed, first);
        assert_eq!(
            key.verify(&renewed).1["iat"],
            (start + TOKEN_RENEW_AFTER).timestamp()
        );
    }

    #[test]
    fn expired_provider_token_is_dropped_only_after_twenty_minutes() {
        let key = TestKey::generate("KEY1");
        let signer = Signer::new(&key.pkcs8, &key.key_id, TEAM_ID).unwrap();
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let first = signer.token(start).unwrap();

        let young = start + TOKEN_MIN_AGE;
        signer.forget_expired_token(young);
        assert_eq!(signer.token(young).unwrap(), first);

        let old = young + TimeDelta::seconds(1);
        signer.forget_expired_token(old);
        assert_ne!(signer.token(old).unwrap(), first);
    }

    async fn push_from_secrets(secrets: &[(&'static str, &str)]) -> ApplePush {
        let (secrets, _refresher) = cja_secret::FakeSetec::new(
            secrets
                .iter()
                .map(|(name, value)| (*name, value.as_bytes())),
        )
        .store()
        .load::<AppSecrets>()
        .await
        .unwrap();
        ApplePush::from_app_secrets(Some(&secrets)).unwrap()
    }

    /// (production, sandbox)
    fn enabled(push: &ApplePush) -> (bool, bool) {
        (
            push.is_enabled(AppleEnvironment::Production),
            push.is_enabled(AppleEnvironment::Sandbox),
        )
    }

    #[tokio::test]
    async fn each_environment_needs_its_own_readable_key() {
        const TEAM: &str = "arena/apple/push-team-id";
        const KEY: &str = "arena/apple/push-key";
        const KEY_ID: &str = "arena/apple/push-key-id";
        const SANDBOX_KEY: &str = "arena/apple/push-sandbox-key";
        const SANDBOX_KEY_ID: &str = "arena/apple/push-sandbox-key-id";
        let production = TestKey::generate("PROD").p8();
        let sandbox = TestKey::generate("SAND").p8();

        let both = [
            (TEAM, TEAM_ID),
            (KEY, production.as_str()),
            (KEY_ID, "PROD"),
            (SANDBOX_KEY, sandbox.as_str()),
            (SANDBOX_KEY_ID, "SAND"),
        ];
        assert_eq!(enabled(&push_from_secrets(&both).await), (true, true));
        assert_eq!(enabled(&push_from_secrets(&both[..3]).await), (true, false));
        // No team id: neither.
        assert_eq!(
            enabled(&push_from_secrets(&both[1..]).await),
            (false, false)
        );
        // An unreadable, empty or incomplete sandbox key leaves production on.
        for broken in ["nonsense", " ", "bm90IGEga2V5"] {
            let push = push_from_secrets(&[
                both[0],
                both[1],
                both[2],
                (SANDBOX_KEY, broken),
                (SANDBOX_KEY_ID, "SAND"),
            ])
            .await;
            assert_eq!(enabled(&push), (true, false), "{broken:?}");
        }
        assert_eq!(enabled(&push_from_secrets(&both[..4]).await), (true, false));
        // The sandbox key alone never serves production.
        let push = push_from_secrets(&[both[0], both[3], both[4]]).await;
        assert_eq!(enabled(&push), (false, true));

        assert_eq!(enabled(&push_from_secrets(&[]).await), (false, false));
        assert_eq!(
            enabled(&ApplePush::from_app_secrets(None).unwrap()),
            (false, false)
        );
    }

    /// Needs the internet, so CI doesn't run it: only Apple itself can show
    /// that the client negotiates HTTP/2 and that Apple reads our JWT.
    #[tokio::test]
    #[ignore = "talks to Apple's sandbox"]
    async fn apple_sandbox_speaks_http2_and_refuses_a_throwaway_key() {
        let key = TestKey::generate("ABCDE12345");
        let signer = Signer::new(&key.pkcs8, &key.key_id, TEAM_ID).unwrap();
        let http = http_client().unwrap();
        let request = build_request(
            &http,
            SANDBOX_URL,
            &signer,
            &"0".repeat(64),
            &message(Utc::now() + TimeDelta::hours(1)),
        )
        .unwrap();
        let response = http.execute(request).await.unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        assert_eq!(response.status().as_u16(), 403);
        assert_eq!(read_reason(response).await, "InvalidProviderToken");
    }
}
