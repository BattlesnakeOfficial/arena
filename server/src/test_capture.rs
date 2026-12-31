//! Shared telemetry capture for the bin test binary.
//!
//! Exactly ONE `set_global_default` lives in this binary, in
//! [`Capture::shared`] — a second would panic depending on test-thread
//! ordering, and a scoped `with_subscriber` races callsite interest caching
//! and can record nothing. Tests share the global capture and filter by
//! their own URI-keyed request close events or unique UUIDs; buffers are
//! never cleared.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tracing::field::Visit;
use tracing_subscriber::prelude::*;
use uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct Capture {
    /// (is_span, fields) rows for `arena.game.phase` spans / `game_phase`
    /// events — the moved storage_tests buffer.
    phases: Arc<Mutex<Vec<Record>>>,
    /// capture sequence -> full request URI (path + query, the span's
    /// `uri` field), one entry per `server.request` span. Entries live
    /// forever: sequences are never reused. Tests probe with unique
    /// `?probe=<uuid>` URIs so a group is exactly one test's own
    /// request, immune to sibling tests' traffic on shared paths.
    request_uris: Arc<Mutex<HashMap<u64, String>>>,
    /// `finished processing request` events, one (capture seq, fields)
    /// entry per event, tied to the emitting `server.request` span's
    /// capture sequence. Never cleared.
    request_close_events: Arc<Mutex<Vec<RequestCloseEvent>>>,
    /// Monotonic capture sequence for `server.request` spans. Do NOT key
    /// these buffers on tracing span ids: a registry id is a slab slot plus
    /// a generation, so the exact id repeats once a slot has closed 8191
    /// spans (measured on tracing-subscriber 0.3.23). These buffers outlive
    /// the span, so a repeated id would stitch a closed span's URI onto
    /// another span's close events.
    request_seq: Arc<AtomicU64>,
    /// Fields of product events (`battlesnake_created`, `user_authenticated`,
    /// `achievement_earned`, `challenge_attempt`, `moment_attempt`, and
    /// the achievement share events) — never cleared; each test filters on
    /// its own unique ids.
    events: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    /// Every event emitted from [`LOG_LINE_TARGETS`], `message` included,
    /// for tests that assert what reaches the log sinks. Never cleared;
    /// each test filters on its own unique values.
    log_lines: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    /// Fields of every event emitted with target EXACTLY
    /// `cja::jobs::worker` (the worker's outcome and infrastructure
    /// events), with the `target` retained in each record. Blink's job
    /// queries filter the instrumentation scope by exact equality
    /// (`splitByChar('@', instrumentation_scope)[1] =
    /// 'cja::jobs::worker'`), so this buffer pins the exact target: a
    /// prefix match would stay green if the events moved to a child
    /// module while Blink loses every worker outcome. Never cleared;
    /// each test filters on its own unique `job_id`.
    worker_outcome_lines: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    /// (probe id, statement summary) of every SQL statement that sqlx logged
    /// inside a `test.query_probe` span. Statements outside a probe aren't
    /// stored. Keyed on the span's own `probe` UUID, not on its tracing id,
    /// for the reason given at `request_seq`. Never cleared.
    probed_queries: Arc<Mutex<Vec<(String, String)>>>,
}

/// Modules whose log lines are captured into `log_lines`.
const LOG_LINE_TARGETS: &[&str] = &[
    "arena::email",
    "arena::discord",
    "arena::snake_client",
    "arena::snake_health_sweeper",
    "arena::customizations",
    "arena::apple_push",
    "arena::jobs",
    "arena::proxy_backend",
    "arena::aws_move_notice",
];

/// Extension payload tying a `server.request` span to its capture sequence.
#[derive(Debug)]
struct RequestSeq(u64);

/// Extension payload: the `probe` field of a `test.query_probe` span.
#[derive(Debug)]
struct QueryProbe(String);

type Record = (bool, BTreeMap<String, String>);
type RequestCloseEvent = (u64, BTreeMap<String, String>);

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().into(), format!("{value:?}"));
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }
}

impl<S> tracing_subscriber::Layer<S> for Capture
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let name = attrs.metadata().name();
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        match name {
            "arena.game.phase" => self.phases.lock().unwrap().push((true, fields.0)),
            // cja's make_span records `uri` (the full Display form, path
            // + query) at span creation
            "server.request" => {
                let seq = self.request_seq.fetch_add(1, Ordering::Relaxed);
                if let Some(span) = ctx.span(id) {
                    span.extensions_mut().insert(RequestSeq(seq));
                }
                if let Some(uri) = fields.0.get("uri") {
                    self.request_uris.lock().unwrap().insert(seq, uri.clone());
                }
            }
            "test.query_probe" => {
                if let (Some(span), Some(probe)) = (ctx.span(id), fields.0.remove("probe")) {
                    span.extensions_mut().insert(QueryProbe(probe));
                }
            }
            _ => {}
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let target = event.metadata().target();
        if LOG_LINE_TARGETS.iter().any(|module| {
            target
                .strip_prefix(module)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        }) {
            self.log_lines.lock().unwrap().push(fields.0.clone());
        }
        // Exact-target capture for the worker's outcome events (see the
        // `worker_outcome_lines` field docs): equality, not the prefix
        // match above, because Blink's scope filter is equality.
        if target == "cja::jobs::worker" {
            let mut record = fields.0.clone();
            record.insert("target".into(), target.into());
            self.worker_outcome_lines.lock().unwrap().push(record);
        }
        if target == "sqlx::query"
            && let Some(scope) = ctx.event_scope(event)
        {
            let summary = fields.0.get("summary").cloned().unwrap_or_default();
            for span in scope {
                if let Some(QueryProbe(probe)) = span.extensions().get::<QueryProbe>() {
                    self.probed_queries
                        .lock()
                        .unwrap()
                        .push((probe.clone(), summary.clone()));
                }
            }
        }
        match fields.0.get("event_type").map(String::as_str) {
            Some("game_phase") => self.phases.lock().unwrap().push((false, fields.0)),
            Some("battlesnake_created")
            | Some("user_authenticated")
            | Some("play_claim_succeeded")
            | Some("achievement_earned")
            | Some("challenge_attempt")
            | Some("moment_attempt")
            | Some("share_page_view")
            | Some("share_action")
            | Some("share_cta_click")
            | Some("clip_rendered")
            | Some("video_rendered")
            | Some("game_clip_rendered") => {
                self.events.lock().unwrap().push(fields.0);
            }
            _ => {
                // The message is a `format_args!` value, so it captures
                // through `record_debug` as the bare unquoted string.
                if fields.0.get("message").map(String::as_str)
                    == Some("finished processing request")
                    && let Some(seq) = ctx.event_span(event).and_then(|span| {
                        span.extensions()
                            .get::<RequestSeq>()
                            .map(|RequestSeq(s)| *s)
                    })
                {
                    self.request_close_events
                        .lock()
                        .unwrap()
                        .push((seq, fields.0));
                }
            }
        }
    }
}

impl Capture {
    pub(crate) fn shared() -> &'static Self {
        static CAPTURE: OnceLock<Capture> = OnceLock::new();
        CAPTURE.get_or_init(|| {
            let capture = Capture::default();
            // Keep callsite interest stable for concurrent database tests. Each
            // assertion selects its own game UUID from the shared capture.
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(capture.clone()),
            )
            .unwrap();
            capture
        })
    }

    pub(crate) fn records(&self, game_id: Uuid, spans: bool) -> Vec<BTreeMap<String, String>> {
        self.phases
            .lock()
            .unwrap()
            .iter()
            .filter(|(span, fields)| {
                *span == spans && fields.get("game_id") == Some(&game_id.to_string())
            })
            .map(|(_, fields)| fields.clone())
            .collect()
    }

    /// Lifecycle states in emission order: `started` comes from the phase
    /// span's creation, terminal states from events.
    pub(crate) fn states(&self, game_id: Uuid) -> Vec<(String, String)> {
        self.phases
            .lock()
            .unwrap()
            .iter()
            .map(|(_, fields)| fields)
            .filter(|fields| fields.get("game_id") == Some(&game_id.to_string()))
            .map(|fields| {
                (
                    fields["phase"]
                        .trim_start_matches("persist_turn.")
                        .to_owned(),
                    fields["state"].clone(),
                )
            })
            .collect()
    }

    /// `finished processing request` events from requests whose full URI
    /// == `uri`, one Vec<fields> per request span (exactly one event per
    /// request is the contract). Grouping keys on the capture sequence,
    /// never the (reused) tracing span id. Never clears the buffers.
    pub(crate) fn request_close_event_groups(
        &self,
        uri: &str,
    ) -> Vec<Vec<BTreeMap<String, String>>> {
        let seqs: Vec<u64> = {
            let uris = self.request_uris.lock().unwrap();
            uris.iter()
                .filter(|(_, u)| u.as_str() == uri)
                .map(|(s, _)| *s)
                .collect()
        }; // uris lock released before the events lock — never hold two at once
        let events = self.request_close_events.lock().unwrap();
        seqs.into_iter()
            .map(|seq| {
                events
                    .iter()
                    .filter(|(s, _)| *s == seq)
                    .map(|(_, f)| f.clone())
                    .collect()
            })
            .collect()
    }

    /// Fields of `event_type` events whose `user_id` field equals `user_id`,
    /// in emission order. Never clear the buffer — each test filters on its
    /// own unique user id instead.
    pub(crate) fn events(&self, event_type: &str, user_id: Uuid) -> Vec<BTreeMap<String, String>> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|fields| {
                fields.get("event_type").map(String::as_str) == Some(event_type)
                    && fields.get("user_id").map(String::as_str) == Some(&user_id.to_string())
            })
            .cloned()
            .collect()
    }

    /// Fields of every event captured from [`LOG_LINE_TARGETS`], in emission
    /// order. Never clears the buffer — filter on your own unique values.
    pub(crate) fn log_lines(&self) -> Vec<BTreeMap<String, String>> {
        self.log_lines.lock().unwrap().clone()
    }

    /// Fields of every event with target exactly `cja::jobs::worker`,
    /// `target` retained in each record, in emission order. Never clears
    /// the buffer — filter on your own unique `job_id`.
    pub(crate) fn worker_outcome_lines(&self) -> Vec<BTreeMap<String, String>> {
        self.worker_outcome_lines.lock().unwrap().clone()
    }

    /// Summaries of the SQL statements inside the `test.query_probe` span
    /// with this `probe` field, in emission order. sqlx logs `COMMIT` but not
    /// `BEGIN`.
    pub(crate) fn probed_queries(&self, probe: Uuid) -> Vec<String> {
        let probe = probe.to_string();
        self.probed_queries
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| *id == probe)
            .map(|(_, summary)| summary.clone())
            .collect()
    }

    /// Captured log lines with `needle` in any field value or the message.
    pub(crate) fn log_lines_containing(&self, needle: &str) -> Vec<BTreeMap<String, String>> {
        self.log_lines()
            .into_iter()
            .filter(|fields| fields.values().any(|value| value.contains(needle)))
            .collect()
    }

    /// `event_type` events whose `field` equals `value`, in emission order.
    /// Never clears the buffer — each test filters on its own unique ids.
    pub(crate) fn events_with_field(
        &self,
        event_type: &str,
        field: &str,
        value: &str,
    ) -> Vec<BTreeMap<String, String>> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|fields| {
                fields.get("event_type").map(String::as_str) == Some(event_type)
                    && fields.get(field).map(String::as_str) == Some(value)
            })
            .cloned()
            .collect()
    }
}
