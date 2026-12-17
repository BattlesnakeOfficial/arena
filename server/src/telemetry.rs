use std::fmt;

use color_eyre::eyre::Context as _;
use tracing::{Event, Subscriber};
use tracing_subscriber::{
    EnvFilter, Layer,
    fmt::{self as fmt_layer, FmtContext, FormatEvent, FormatFields, MakeWriter},
    registry::LookupSpan,
};

/// Newtype for storing GCP trace context in span extensions.
pub struct TraceContext(pub String);

/// Custom JSON formatter that produces GCP Cloud Logging-compatible structured JSON.
struct GcpJsonFormatter;

impl<S, N> FormatEvent<S, N> for GcpJsonFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: fmt_layer::format::Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        use tracing_subscriber::registry::SpanRef;

        let mut map = serde_json::Map::new();

        // Map severity
        let severity = match *event.metadata().level() {
            tracing::Level::TRACE | tracing::Level::DEBUG => "DEBUG",
            tracing::Level::INFO => "INFO",
            tracing::Level::WARN => "WARNING",
            tracing::Level::ERROR => "ERROR",
        };
        map.insert(
            "severity".to_string(),
            serde_json::Value::String(severity.to_string()),
        );

        // Collect event fields via visitor
        let mut visitor = JsonVisitor::default();
        event.record(&mut visitor);

        // Extract message and put it at top level
        if let Some(message) = visitor.fields.remove("message") {
            map.insert("message".to_string(), message);
        }

        // Add timestamp
        map.insert(
            "time".to_string(),
            serde_json::Value::String(
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            ),
        );

        // Walk spans to find TraceContext
        if let Some(scope) = ctx.event_scope() {
            for span in scope {
                let span: SpanRef<'_, S> = span;
                let extensions = span.extensions();
                if let Some(trace_ctx) = extensions.get::<TraceContext>() {
                    map.insert(
                        "logging.googleapis.com/trace".to_string(),
                        serde_json::Value::String(trace_ctx.0.clone()),
                    );
                    break;
                }
            }
        }

        // Flatten all remaining event fields to top level
        for (key, value) in visitor.fields {
            map.insert(key, value);
        }

        let json = serde_json::Value::Object(map);
        write!(writer, "{json}")?;
        writeln!(writer)?;

        Ok(())
    }
}

/// Visitor that collects tracing event fields into a JSON map.
#[derive(Default)]
struct JsonVisitor {
    fields: serde_json::Map<String, serde_json::Value>,
}

impl tracing::field::Visit for JsonVisitor {
    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.fields.insert(
            field.name().to_string(),
            serde_json::Value::String(format!("{:?}", value)),
        );
    }
}

/// The structured JSON stdout layer.
///
/// `stdout_log` (`ARENA_STDOUT_LOG`) narrows what reaches stdout below the
/// global `RUST_LOG` filter without touching Eyes or PostHog, which keep
/// everything `RUST_LOG` admits: `"warn"` keeps warnings and errors, `"off"`
/// silences stdout. `None` passes through everything `RUST_LOG` admits.
pub(crate) fn stdout_layer<S, W>(
    stdout_log: Option<&str>,
    make_writer: W,
) -> color_eyre::Result<impl Layer<S>>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let filter = stdout_log
        .map(|directives| {
            EnvFilter::builder()
                .parse(directives)
                .wrap_err_with(|| format!("Couldn't create stdout filter from {directives}"))
        })
        .transpose()?;

    Ok(fmt_layer::Layer::default()
        .event_format(GcpJsonFormatter)
        .with_ansi(false)
        .with_writer(make_writer)
        .with_filter(filter))
}

/// Parse the `X-Cloud-Trace-Context` header value and return a GCP trace path.
///
/// Header format: `TRACE_ID/SPAN_ID;o=TRACE_TRUE`
/// Returns: `projects/{project_id}/traces/{trace_id}`
///
/// `project_id` comes from config (see `AppConfig::gcp_project_id`), not the
/// environment — this runs per request, so it must not read env.
pub fn extract_trace_context(header_value: &str, project_id: Option<&str>) -> Option<String> {
    let project_id = project_id?;

    // Extract trace_id (everything before the first '/')
    let trace_id = header_value.split('/').next()?;

    // Validate trace_id is non-empty and looks reasonable
    if trace_id.is_empty() {
        return None;
    }

    Some(format!("projects/{project_id}/traces/{trace_id}"))
}

/// Insert a GCP trace context path into the current span's extensions.
///
/// Uses the `with_subscriber` + downcast pattern since `tracing::Span` does not
/// have `extensions_mut()` directly. Silently no-ops if the subscriber is not a Registry.
pub fn insert_trace_context_into_current_span(trace_path: String) {
    let span = tracing::Span::current();
    span.with_subscriber(|(id, dispatch)| {
        if let Some(registry) = dispatch.downcast_ref::<tracing_subscriber::Registry>()
            && let Some(span_data) = tracing_subscriber::registry::LookupSpan::span(registry, id)
        {
            span_data.extensions_mut().insert(TraceContext(trace_path));
        }
    });
}

pub(crate) fn webauthn_cap() -> tracing_subscriber::filter::Targets {
    tracing_subscriber::filter::Targets::new()
        .with_default(tracing::Level::TRACE)
        .with_target("webauthn_rs", tracing::Level::INFO)
        .with_target("webauthn_rs_core", tracing::Level::INFO)
}
#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;

    /// In-memory stand-in for stdout.
    #[derive(Clone, Default)]
    struct CapturedOutput(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedOutput {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedOutput {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// Emits one INFO and one WARN event under a global `info` filter (the
    /// `RUST_LOG` role). Returns what reached the stdout layer and what reached
    /// an unfiltered sibling layer (the Eyes role).
    fn emit_info_and_warn(stdout_log: Option<&str>) -> (String, String) {
        let stdout = CapturedOutput::default();
        let sibling = CapturedOutput::default();
        let (stdout_writer, sibling_writer) = (stdout.clone(), sibling.clone());

        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new("info"))
            .with(stdout_layer(stdout_log, move || stdout_writer.clone()).unwrap())
            .with(fmt_layer::layer().with_writer(move || sibling_writer.clone()));

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("info event");
            tracing::warn!("warn event");
            tracing::debug!("debug event");
        });

        (stdout.text(), sibling.text())
    }

    #[test]
    fn stdout_log_unset_passes_everything_rust_log_admits() {
        let (stdout, _) = emit_info_and_warn(None);
        assert!(stdout.contains("info event"), "{stdout}");
        assert!(stdout.contains("warn event"), "{stdout}");
        assert!(!stdout.contains("debug event"), "{stdout}");
    }

    #[test]
    fn stdout_log_warn_keeps_only_warnings_on_stdout() {
        let (stdout, sibling) = emit_info_and_warn(Some("warn"));
        assert!(!stdout.contains("info event"), "{stdout}");
        assert!(stdout.contains("\"severity\":\"WARNING\""), "{stdout}");
        // Narrowing stdout must not narrow Eyes.
        assert!(sibling.contains("info event"), "{sibling}");
        assert!(sibling.contains("warn event"), "{sibling}");
    }

    #[test]
    fn stdout_log_off_silences_stdout_only() {
        let (stdout, sibling) = emit_info_and_warn(Some("off"));
        assert!(stdout.is_empty(), "{stdout}");
        assert!(sibling.contains("info event"), "{sibling}");
    }

    #[test]
    fn stdout_log_rejects_invalid_directives() {
        let result =
            stdout_layer::<tracing_subscriber::Registry, _>(Some("arena=loud"), std::io::sink);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_trace_context_valid() {
        let result = extract_trace_context(
            "105445aa7843bc8bf206b12000100000/1;o=1",
            Some("test-project"),
        );
        assert_eq!(
            result,
            Some("projects/test-project/traces/105445aa7843bc8bf206b12000100000".to_string())
        );
    }

    #[test]
    fn test_extract_trace_context_no_options() {
        let result =
            extract_trace_context("105445aa7843bc8bf206b12000100000/1", Some("test-project"));
        assert_eq!(
            result,
            Some("projects/test-project/traces/105445aa7843bc8bf206b12000100000".to_string())
        );
    }

    #[test]
    fn test_extract_trace_context_empty() {
        let result = extract_trace_context("", Some("test-project"));
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_trace_context_no_project_id() {
        // No configured project id → no trace path, regardless of header.
        let result = extract_trace_context("105445aa7843bc8bf206b12000100000/1;o=1", None);
        assert_eq!(result, None);
    }

    #[test]
    fn webauthn_cap_applies_to_stdout_and_sibling_exports() {
        for mode in ["gcp", "json", "tree"] {
            let out = CapturedOutput::default();
            let sibling = CapturedOutput::default();
            let writer = out.clone();
            let export = sibling.clone();
            let layer: Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync> = match mode {
                "gcp" => stdout_layer(Some("trace"), move || writer.clone())
                    .unwrap()
                    .boxed(),
                "json" => fmt_layer::layer()
                    .json()
                    .with_writer(move || writer.clone())
                    .boxed(),
                _ => tracing_tree::HierarchicalLayer::default()
                    .with_writer(move || writer.clone())
                    .boxed(),
            };
            let subscriber = tracing_subscriber::registry()
                .with(webauthn_cap().and_then(layer).boxed())
                .with(fmt_layer::layer().with_writer(move || export.clone()))
                .with(EnvFilter::new("trace,[ceremony]=trace"));
            tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!("ceremony");
                let _guard = span.enter();
                macro_rules! probe {
                    ($target:literal) => {{
                        assert!(tracing::debug_span!(target: $target, "private_state").is_disabled());
                        assert!(tracing::trace_span!(target: $target, "private_trace").is_disabled());
                        assert!(!tracing::info_span!(target: $target, "allowed").is_disabled());
                        tracing::debug!(target: $target, "private_state");
                        tracing::trace!(target: $target, "private_trace");
                        tracing::info!(target: $target, "public_event");
                    }};
                }
                probe!("webauthn_rs");
                probe!("webauthn_rs::verify");
                probe!("webauthn_rs_core");
                probe!("webauthn_rs_core::verify");
                assert!(!tracing::debug_span!(target:"arena","control").is_disabled());
                tracing::debug!(target:"arena","control_event");
            });
            for text in [out.text(), sibling.text()] {
                assert!(text.contains("control_event"), "{mode}");
                assert_eq!(text.matches("public_event").count(), 4, "{mode}");
                assert!(!text.contains("private_"), "{mode}");
            }
        }
    }
}
