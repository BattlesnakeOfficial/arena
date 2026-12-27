//! Usage logs for the legacy media and exporter hosts (DEV-3490).
//!
//! Each response emits one INFO event with a small set of fixed labels, because
//! `PostHog` metrics can filter only by equality. Labels come from the
//! requested URL alone. They never say whether an item exists or is unreleased.
use arena::observability_declarations::{LEGACY_EXPORTER, LEGACY_GIF, LEGACY_MEDIA};
use axum::{extract::Request, middleware::Next, response::Response};
use std::time::Instant;

pub(super) async fn media(req: Request, next: Next) -> Response {
    observe(LEGACY_MEDIA, media_kind, req, next).await
}

pub(super) async fn exporter(req: Request, next: Next) -> Response {
    observe(LEGACY_EXPORTER, exporter_kind, req, next).await
}

async fn observe(
    host: &'static str,
    classify: fn(&str) -> &'static str,
    req: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let kind = classify(req.uri().path());
    let crawler = (host == LEGACY_EXPORTER && kind == LEGACY_GIF).then(|| {
        if super::achievements::is_crawler(req.headers()) {
            "yes"
        } else {
            "no"
        }
    });
    let response = next.run(req).await;
    // The declarations match this message exactly. An absent crawler records no field.
    tracing::info!(
        legacy_host = host,
        legacy_kind = kind,
        legacy_status = response.status().as_str(),
        legacy_elapsed_ms = start.elapsed().as_secs_f64() * 1000.0,
        legacy_crawler = crawler,
        "legacy host response"
    );
    response
}

/// Decode once, refusing anything that would change the path's shape.
fn decode(path: &str) -> Option<std::borrow::Cow<'_, str>> {
    let decoded = urlencoding::decode(path).ok()?;
    let same_shape = decoded.matches('/').count() == path.matches('/').count()
        && !decoded.contains('\\')
        && !decoded.split('/').any(|part| matches!(part, "." | ".."));
    same_shape.then_some(decoded)
}

fn media_kind(path: &str) -> &'static str {
    let Some(decoded) = decode(path) else {
        return "other";
    };
    // The media host has no routes. It decodes every segment itself.
    match decoded.split('/').collect::<Vec<_>>().as_slice() {
        ["", "snakes", "heads", file] if !file.is_empty() => "head",
        ["", "snakes", "tails", file] if !file.is_empty() => "tail",
        _ => "other",
    }
}

fn exporter_kind(path: &str) -> &'static str {
    let Some(decoded) = decode(path) else {
        return "other";
    };
    if path.starts_with("/avatars/") {
        return "avatar";
    }
    // Axum matches literal segments and nonempty parameters on the raw path.
    // The game handler then reads the decoded file name.
    let raw = path.split('/').collect::<Vec<_>>();
    let file = decoded.rsplit('/').next().unwrap_or_default();
    let gif = file == "gif" || file.ends_with(".gif");
    match raw.as_slice() {
        ["", "customizations", kind, file] if !kind.is_empty() && !file.is_empty() => {
            "customization"
        }
        ["", "games", id, _] if !id.is_empty() && gif => LEGACY_GIF,
        ["", "games", id, "frames", _] if !id.is_empty() && file.ends_with(".txt") => "ascii",
        ["", "games", id, "frames", turn, _] if !id.is_empty() && !turn.is_empty() => match file {
            "ascii" => "ascii",
            _ if gif => LEGACY_GIF,
            _ => "other",
        },
        _ => "other",
    }
}

/// Per-caller capture of the two usage events. They carry no path or ID to
/// filter on, so each request under test gets its own scoped subscriber.
#[cfg(test)]
pub(crate) mod capture {
    use arena::observability_declarations::{LEGACY_GIF_RESULT, LEGACY_RESPONSE};
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };
    use tracing::{
        field::{Field, Visit},
        instrument::{WithDispatch, WithSubscriber},
    };
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    #[derive(Debug, Clone, PartialEq)]
    pub(crate) enum Value {
        Text(String),
        Number(f64),
        Debug(String),
    }
    pub(crate) type Event = BTreeMap<&'static str, Value>;

    #[derive(Default)]
    struct Fields(Event);
    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name(), Value::Debug(format!("{value:?}")));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name(), Value::Text(value.to_owned()));
        }
        fn record_f64(&mut self, field: &Field, value: f64) {
            self.0.insert(field.name(), Value::Number(value));
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct UsageCapture(Arc<Mutex<Vec<Event>>>);
    impl<S: tracing::Subscriber> Layer<S> for UsageCapture {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            let wanted = [LEGACY_RESPONSE, LEGACY_GIF_RESULT]
                .map(|message| Value::Debug(message.to_owned()));
            if fields
                .0
                .get("message")
                .is_some_and(|message| wanted.contains(message))
            {
                assert_eq!(*event.metadata().level(), tracing::Level::INFO);
                self.0.lock().unwrap().push(fields.0);
            }
        }
    }
    impl UsageCapture {
        pub(crate) fn attach<F: Future>(&self, future: F) -> WithDispatch<F> {
            future.with_subscriber(tracing_subscriber::registry().with(self.clone()))
        }
        fn with_message(&self, message: &str) -> Vec<Event> {
            let message = Value::Debug(message.to_owned());
            let events = self.0.lock().unwrap();
            events
                .iter()
                .filter(|event| event["message"] == message)
                .cloned()
                .collect()
        }
        /// The only response event, as (host, kind, status, crawler). Checks
        /// the exact field set and types.
        pub(crate) fn response(&self) -> (String, String, String, Option<String>) {
            let events = self.with_message(LEGACY_RESPONSE);
            assert_eq!(events.len(), 1, "{events:?}");
            let event = &events[0];
            let mut names = vec![
                "legacy_elapsed_ms",
                "legacy_host",
                "legacy_kind",
                "legacy_status",
                "message",
            ];
            let crawler = event.contains_key("legacy_crawler").then(|| {
                names.insert(0, "legacy_crawler");
                text(event, "legacy_crawler")
            });
            assert_eq!(event.keys().copied().collect::<Vec<_>>(), names);
            let Value::Number(elapsed) = event["legacy_elapsed_ms"] else {
                panic!("elapsed must be numeric: {event:?}");
            };
            assert!(elapsed.is_finite() && elapsed > 0.0, "{elapsed}");
            (
                text(event, "legacy_host"),
                text(event, "legacy_kind"),
                text(event, "legacy_status"),
                crawler,
            )
        }
        pub(crate) fn response_count(&self) -> usize {
            self.with_message(LEGACY_RESPONSE).len()
        }
        /// Every GIF pool result, in order. Checks the exact field set.
        pub(crate) fn results(&self) -> Vec<String> {
            self.with_message(LEGACY_GIF_RESULT)
                .iter()
                .map(|event| {
                    assert_eq!(
                        event.keys().copied().collect::<Vec<_>>(),
                        ["legacy_host", "legacy_kind", "legacy_result", "message"]
                    );
                    assert_eq!(text(event, "legacy_host"), "exporter");
                    assert_eq!(text(event, "legacy_kind"), "gif");
                    text(event, "legacy_result")
                })
                .collect()
        }
    }
    fn text(event: &Event, name: &str) -> String {
        match &event[name] {
            Value::Text(text) => text.clone(),
            other => panic!("{name} must be a plain string: {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{capture::UsageCapture, exporter_kind, media_kind};
    use crate::{config::AppConfig, state::AppState};
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    const BROWSER: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0";

    #[test]
    fn media_kinds() {
        for (path, kind) in [
            ("/snakes/heads/default.svg", "head"),
            ("/snakes/heads/survive-box.svg", "head"),
            ("/snakes/heads/no-such-head.svg", "head"),
            ("/snakes/heads/default.png", "head"),
            ("/snakes/h%65ads/default.svg", "head"),
            ("/snakes/tails/default.svg", "tail"),
            ("/snakes/tails/survive-box.svg", "tail"),
            ("/snakes/tails/no-such-tail.svg", "tail"),
            ("/snakes/tails/old.gif", "tail"),
            ("/", "other"),
            ("/snakes/heads", "other"),
            ("/snakes/heads/", "other"),
            ("/snakes/tails/", "other"),
            ("/snakes/heads/a/b.svg", "other"),
            ("/snakes/bodies/default.svg", "other"),
            ("/video/intro.mp4", "other"),
            ("/snakes/heads/a%2Fb.svg", "other"),
            ("/snakes/heads%2Fdefault.svg", "other"),
            ("/snakes/heads/a%5Cb.svg", "other"),
            ("/snakes/heads/..", "other"),
            ("/snakes/heads/%2E%2E", "other"),
            ("/snakes/../snakes/heads/default.svg", "other"),
            ("/snakes/heads/%FF.svg", "other"),
        ] {
            assert_eq!(media_kind(path), kind, "{path}");
        }
    }

    #[test]
    fn exporter_kinds() {
        for (path, kind) in [
            ("/games/a/gif", "gif"),
            ("/games/a/224x224.gif", "gif"),
            ("/games/a/bad.gif", "gif"),
            ("/games/a/%67if", "gif"),
            ("/games/a/224x224%2Egif", "gif"),
            ("/games/a/frames/1/gif", "gif"),
            ("/games/a/frames/1/224x224.gif", "gif"),
            ("/games/a/frames/x/bad.gif", "gif"),
            ("/games/a/frames/1/ascii", "ascii"),
            ("/games/a/frames/1.txt", "ascii"),
            ("/games/a/frames/x%2Etxt", "ascii"),
            ("/avatars/", "avatar"),
            ("/avatars/384x128.svg", "avatar"),
            ("/avatars/head:default/384x128.png", "avatar"),
            ("/avatars/head:survive-box/384x128.png", "avatar"),
            ("/avatars/head:no-such/384x128.png", "avatar"),
            ("/customizations/head/default.svg", "customization"),
            ("/customizations/head/survive-box.svg", "customization"),
            ("/customizations/tail/no-such.svg", "customization"),
            ("/customizations/bad/file", "customization"),
            ("/", "other"),
            ("/version", "other"),
            ("/avatars", "other"),
            ("/media/avatars/384x128.svg", "other"),
            ("/%61vatars/384x128.svg", "other"),
            ("/avatars/a%2F384x128.svg", "other"),
            ("/customizations/head", "other"),
            ("/customizations/head/", "other"),
            ("/customizations//default.svg", "other"),
            ("/customizations/head/a/b.svg", "other"),
            ("/games/a", "other"),
            ("/games/a/ascii", "other"),
            ("/games/a/gifs", "other"),
            ("/games//gif", "other"),
            ("/games/a/frames/1.gif", "other"),
            ("/games/a/frames/1.txtx", "other"),
            ("/games/a/frames//gif", "other"),
            ("/games//frames/1/gif", "other"),
            ("/games//frames/1.txt", "other"),
            ("/games/a/frames/1/png", "other"),
            ("/games/a/frames/1/2/gif", "other"),
            ("/%67ames/a/gif", "other"),
            ("/games/a/%66rames/1/gif", "other"),
            ("/games/a/frames/1%2Fgif", "other"),
            ("/games/a%5C/gif", "other"),
            ("/games/../gif", "other"),
            ("/games/a/%FF.gif", "other"),
        ] {
            assert_eq!(exporter_kind(path), kind, "{path}");
        }
    }

    async fn observed(
        router: &Router,
        host: &str,
        method: &str,
        path: &str,
        agent: Option<&str>,
    ) -> (StatusCode, UsageCapture) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", host)
            .extension(super::super::FixedNow(crate::customizations::release::utc(
                1_797_000_000,
            )));
        if let Some(agent) = agent {
            request = request.header("user-agent", agent);
        }
        let request = request.body(Body::empty()).unwrap();
        let capture = UsageCapture::default();
        let response = capture
            .attach(router.clone().oneshot(request))
            .await
            .unwrap();
        (response.status(), capture)
    }

    #[tokio::test]
    async fn media_records_each_response_once() {
        let _ = crate::test_capture::Capture::shared();
        let mut config = AppConfig::test_default();
        // Nothing listens here, so a proxied request fails fast.
        config.media_bucket_origin = "http://127.0.0.1:9".into();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let router = super::super::media_host::build_media_router(&config, slots).unwrap();
        let host = crate::config::DEFAULT_MEDIA_HOSTS[0];
        for (method, path, status, kind) in [
            ("GET", "/snakes/heads/default.svg", 200, "head"),
            ("HEAD", "/snakes/tails/default.svg", 200, "tail"),
            // Unreleased art and a refused path look alike.
            ("GET", "/snakes/heads/survive-box.svg", 404, "head"),
            ("GET", "/snakes/heads/%2E%2E", 404, "other"),
            ("GET", "/snakes/heads/no-such-head.svg", 502, "head"),
            ("OPTIONS", "/anything", 200, "other"),
            ("POST", "/snakes/tails/default.svg", 405, "tail"),
        ] {
            let (actual, usage) = observed(&router, host, method, path, Some(BROWSER)).await;
            assert_eq!(actual, status, "{method} {path}");
            assert_eq!(
                usage.response(),
                ("media".into(), kind.into(), status.to_string(), None),
                "{method} {path}"
            );
            assert!(usage.results().is_empty());
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn exporter_records_each_response_once(pool: sqlx::PgPool) {
        let _ = crate::test_capture::Capture::shared();
        let router = super::super::routes(AppState::test_from_pool(pool))
            .unwrap()
            .into_router();
        let host = crate::config::DEFAULT_EXPORTER_HOSTS[0];
        for (method, path, status, kind) in [
            ("GET", "/version", 200, "other"),
            ("HEAD", "/version", 200, "other"),
            ("OPTIONS", "/version", 404, "other"),
            ("GET", "/no/such/route", 404, "other"),
            ("GET", "/avatars/384x128.svg", 200, "avatar"),
            ("POST", "/avatars/384x128.svg", 404, "avatar"),
            ("GET", "/avatars/bad", 400, "avatar"),
            (
                "GET",
                "/customizations/head/default.svg",
                200,
                "customization",
            ),
            ("GET", "/games/missing/frames/1/ascii", 404, "ascii"),
            ("HEAD", "/games/missing/frames/1.txt", 404, "ascii"),
        ] {
            let (actual, usage) = observed(&router, host, method, path, Some(BROWSER)).await;
            assert_eq!(actual, status, "{method} {path}");
            assert_eq!(
                usage.response(),
                ("exporter".into(), kind.into(), status.to_string(), None),
                "{method} {path}"
            );
            assert!(usage.results().is_empty());
        }
        for (agent, crawler) in [
            (None, "yes"),
            (Some("curl/8.5.0"), "yes"),
            (Some(BROWSER), "no"),
        ] {
            let (_, usage) = observed(&router, host, "GET", "/games/missing/gif", agent).await;
            assert_eq!(
                usage.response(),
                (
                    "exporter".into(),
                    "gif".into(),
                    "404".into(),
                    Some(crawler.into())
                ),
                "{agent:?}"
            );
        }
        // The site shares these handlers but is not a legacy host.
        let (status, usage) =
            observed(&router, "localhost", "GET", "/games/missing/gif", None).await;
        assert_eq!(status, 404);
        assert_eq!(usage.response_count(), 0);
    }
}
