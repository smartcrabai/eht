//! Process-wide tracing subscriber and optional OpenTelemetry (OTLP) export.
//!
//! Events and logs go to the given log file (stderr without one: a terminal UI
//! owns the screen). Logs, traces and metrics are exported via
//! OTLP over `http/protobuf` only when some `OTEL_*` environment variable is
//! set, so a plain launch never touches the network.

use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::filter::{EnvFilter, filter_fn};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{Layer as _, fmt};

/// Which OTLP signals to export, derived from the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Signals {
    traces: bool,
    metrics: bool,
    logs: bool,
}

/// Pure decision over `(name, value)` environment pairs.
fn signals_from_env<K, V>(vars: impl IntoIterator<Item = (K, V)>) -> Signals
where
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut any_otel = false;
    let mut disabled = false;
    let (mut traces, mut metrics, mut logs) = (true, true, true);
    for (key, value) in vars {
        let (key, value) = (key.as_ref(), value.as_ref().trim());
        if !key.starts_with("OTEL_") {
            continue;
        }
        any_otel = true;
        let none = value.eq_ignore_ascii_case("none");
        match key {
            "OTEL_SDK_DISABLED" => disabled = value.eq_ignore_ascii_case("true"),
            "OTEL_TRACES_EXPORTER" => traces = !none,
            "OTEL_METRICS_EXPORTER" => metrics = !none,
            "OTEL_LOGS_EXPORTER" => logs = !none,
            _ => {}
        }
    }
    if !any_otel || disabled {
        return Signals::default();
    }
    Signals {
        traces,
        metrics,
        logs,
    }
}

/// Crates whose own events must never be fed back into the `OTel` exporters
/// (exporting the exporter's HTTP logs loops or deadlocks).
fn is_exporter_internal(target: &str) -> bool {
    ["opentelemetry", "reqwest", "hyper", "h2", "tonic"]
        .iter()
        .any(|p| target.starts_with(p))
}

/// Guard owning the `OTel` providers. Shuts them down (flushing pending data)
/// on [`Telemetry::shutdown`] or on drop; repeated calls are no-ops.
#[must_use = "dropping the guard shuts telemetry down"]
#[derive(Default)]
pub struct Telemetry {
    tracer: Option<SdkTracerProvider>,
    meter: Option<SdkMeterProvider>,
    logger: Option<SdkLoggerProvider>,
}

impl Telemetry {
    /// Flushes and shuts down every provider. Call before `process::exit`,
    /// which skips `Drop`.
    pub fn shutdown(&mut self) {
        if let Some(p) = self.tracer.take()
            && let Err(e) = p.shutdown()
        {
            eprintln!("EHT telemetry: trace shutdown failed: {e}");
        }
        if let Some(p) = self.meter.take()
            && let Err(e) = p.shutdown()
        {
            eprintln!("EHT telemetry: metrics shutdown failed: {e}");
        }
        if let Some(p) = self.logger.take()
            && let Err(e) = p.shutdown()
        {
            eprintln!("EHT telemetry: logs shutdown failed: {e}");
        }
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Reports an exporter build failure to stderr (the subscriber is not
/// installed yet) and drops that signal.
fn exporter_or_report<T, E: std::fmt::Display>(signal: &str, r: Result<T, E>) -> Option<T> {
    r.inspect_err(|e| eprintln!("EHT telemetry: {signal} exporter: {e}; continuing without it"))
        .ok()
}

fn resource() -> Resource {
    // `Resource::builder()` applies the env detectors (OTEL_SERVICE_NAME,
    // OTEL_RESOURCE_ATTRIBUTES); fall back to `eht` only when they are absent.
    let detected = Resource::builder().build();
    let has_name = detected
        .get(&opentelemetry::Key::from_static_str("service.name"))
        .is_some_and(|v| !v.as_str().starts_with("unknown_service"));
    let mut builder = Resource::builder();
    if !has_name {
        builder = builder.with_service_name("eht");
    }
    builder
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Installs the global `tracing` subscriber and, when `OTEL_*` variables are
/// present, OTLP trace/metric/log export. Call once at process start.
pub fn init(log_file: Option<std::fs::File>) -> Telemetry {
    let signals = signals_from_env(std::env::vars());
    let mut telemetry = Telemetry::default();
    let res = (signals.traces || signals.metrics || signals.logs).then(resource);

    if let Some(res) = &res {
        telemetry.tracer = signals
            .traces
            .then(|| {
                opentelemetry_otlp::SpanExporter::builder()
                    .with_http()
                    .build()
            })
            .and_then(|r| exporter_or_report("trace", r))
            .map(|exporter| {
                SdkTracerProvider::builder()
                    .with_batch_exporter(exporter)
                    .with_resource(res.clone())
                    .build()
            });
        telemetry.meter = signals
            .metrics
            .then(|| {
                opentelemetry_otlp::MetricExporter::builder()
                    .with_http()
                    .build()
            })
            .and_then(|r| exporter_or_report("metric", r))
            .map(|exporter| {
                SdkMeterProvider::builder()
                    .with_reader(PeriodicReader::builder(exporter).build())
                    .with_resource(res.clone())
                    .build()
            });
        telemetry.logger = signals
            .logs
            .then(|| {
                opentelemetry_otlp::LogExporter::builder()
                    .with_http()
                    .build()
            })
            .and_then(|r| exporter_or_report("log", r))
            .map(|exporter| {
                SdkLoggerProvider::builder()
                    .with_batch_exporter(exporter)
                    .with_resource(res.clone())
                    .build()
            });
    }

    let otel_filter = || filter_fn(|meta| !is_exporter_internal(meta.target()));
    let trace_layer = telemetry.tracer.as_ref().map(|p| {
        tracing_opentelemetry::layer()
            .with_tracer(p.tracer("eht"))
            .with_filter(otel_filter())
    });
    let log_layer = telemetry
        .logger
        .as_ref()
        .map(|p| OpenTelemetryTracingBridge::new(p).with_filter(otel_filter()));

    // The SDK announces provider setup at info; keep only its warnings by default.
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,opentelemetry=warn,opentelemetry_sdk=warn"));
    let installed = tracing_subscriber::registry()
        .with(env_filter)
        .with(match log_file {
            Some(file) => fmt::layer()
                .with_ansi(false)
                .with_writer(fmt::writer::BoxMakeWriter::new(std::sync::Mutex::new(file))),
            None => fmt::layer().with_writer(fmt::writer::BoxMakeWriter::new(std::io::stderr)),
        })
        .with(trace_layer)
        .with(log_layer)
        .try_init();
    if let Err(e) = installed {
        eprintln!("EHT telemetry: tracing subscriber already installed: {e}");
    }

    if let Some(p) = &telemetry.tracer {
        opentelemetry::global::set_tracer_provider(p.clone());
    }
    if let Some(p) = &telemetry.meter {
        opentelemetry::global::set_meter_provider(p.clone());
    }
    telemetry
}

#[cfg(test)]
mod tests {
    use super::{Signals, signals_from_env};

    fn sig(vars: &[(&str, &str)]) -> Signals {
        signals_from_env(vars.iter().copied())
    }

    #[test]
    fn disabled_without_otel_vars() {
        assert_eq!(
            sig(&[("PATH", "/bin"), ("RUST_LOG", "debug")]),
            Signals::default()
        );
    }

    #[test]
    fn any_otel_var_enables_all_signals() {
        let s = sig(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://x:4318")]);
        assert!(s.traces && s.metrics && s.logs);
    }

    #[test]
    fn sdk_disabled_wins() {
        let s = sig(&[("OTEL_SDK_DISABLED", "TRUE"), ("OTEL_SERVICE_NAME", "x")]);
        assert_eq!(s, Signals::default());
        assert!(sig(&[("OTEL_SDK_DISABLED", "false")]).traces);
    }

    #[test]
    fn per_signal_none_disables_only_that_signal() {
        let s = sig(&[
            ("OTEL_TRACES_EXPORTER", "none"),
            ("OTEL_LOGS_EXPORTER", "otlp"),
        ]);
        assert!(!s.traces && s.metrics && s.logs);
        let s = sig(&[
            ("OTEL_METRICS_EXPORTER", "none"),
            ("OTEL_LOGS_EXPORTER", "none"),
        ]);
        assert!(s.traces && !s.metrics && !s.logs);
    }
}
