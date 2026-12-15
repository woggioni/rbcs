//! OpenTelemetry integration for RBCS.
//!
//! [`init_logging`] installs a `tracing` subscriber that keeps the usual
//! console output and additionally exports spans through OTLP/HTTP when an
//! endpoint is configured. The standard OpenTelemetry environment variables
//! are honored, including `OTEL_SDK_DISABLED`, `OTEL_EXPORTER_OTLP_ENDPOINT`,
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` and `OTEL_SERVICE_NAME`. Span export
//! stays disabled unless `OTEL_EXPORTER_OTLP_ENDPOINT` or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set to a non-empty value.

use std::sync::OnceLock;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::runtime;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

/// Installs the logging subscriber, with OTLP span export when enabled.
pub fn init_logging(default_filter: &str) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let fmt_layer = tracing_subscriber::fmt::layer().with_target(true);
    if otel_disabled() {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(fmt_layer)
            .try_init();
        return;
    }
    match build_provider() {
        Ok(provider) => {
            let tracer = provider.tracer("rbcs");
            let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(fmt_layer)
                .with(otel_layer)
                .try_init();
            let _ = PROVIDER.set(provider);
        }
        Err(error) => {
            eprintln!("failed to initialize OpenTelemetry, continuing without it: {error}");
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(fmt_layer)
                .try_init();
        }
    }
}

/// Flushes and shuts down the OpenTelemetry provider.
pub fn shutdown() {
    if let Some(provider) = PROVIDER.get() {
        let _ = provider.shutdown();
    }
}

fn otel_disabled() -> bool {
    let explicitly_disabled = std::env::var("OTEL_SDK_DISABLED")
        .map(|value| value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    explicitly_disabled || !endpoints_configured(|name| std::env::var(name).ok())
}

fn endpoints_configured(lookup: impl Fn(&str) -> Option<String>) -> bool {
    [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    ]
    .into_iter()
    .any(|name| lookup(name).is_some_and(|value| !value.trim().is_empty()))
}

fn build_provider() -> Result<SdkTracerProvider, Box<dyn std::error::Error + Send + Sync>> {
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()?;
    // Export spans on the tokio runtime: the HTTP exporter must be polled
    // from a runtime context.
    let processor = BatchSpanProcessor::builder(exporter, runtime::Tokio).build();
    let resource = Resource::builder().build();
    Ok(SdkTracerProvider::builder()
        .with_span_processor(processor)
        .with_resource(resource)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_configured_endpoint() {
        assert!(!endpoints_configured(|_| None));
        assert!(!endpoints_configured(|_| Some(" ".to_string())));
        assert!(endpoints_configured(|name| {
            (name == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| "http://collector:4318".to_string())
        }));
        assert!(endpoints_configured(|name| {
            (name == "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
                .then(|| "http://collector:4318/v1/traces".to_string())
        }));
    }
}
