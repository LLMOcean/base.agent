//! Logging, tracing and metrics.
//!
//! - **Logs**: `tracing` to stderr, text or JSON, filtered by `RUST_LOG` or config.
//! - **Traces**: optional OpenTelemetry export over OTLP/HTTP (`telemetry.otlp_endpoint` or
//!   `OTEL_EXPORTER_OTLP_ENDPOINT`). Each inbound message is one trace.
//! - **Metrics**: Prometheus text format via [`Metrics::encode`], served at `/metrics`.
//!
//! All signals carry metadata only — never message content (AGENTS.md hard rule 3).

mod metrics;
pub mod turns;

pub use metrics::{Metrics, Outcome};

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::SdkTracerProvider;
use serde::Deserialize;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Log line format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

/// `telemetry:` config section.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct TelemetryConfig {
    /// `text` (default) or `json`.
    pub log_format: LogFormat,
    /// Log filter, e.g. `info,channel_matrix=debug`. `RUST_LOG` takes precedence.
    pub log_filter: Option<String>,
    /// OTLP/HTTP base URL, e.g. `http://localhost:4318`. Falls back to
    /// `OTEL_EXPORTER_OTLP_ENDPOINT`; tracing export is off when neither is set.
    pub otlp_endpoint: Option<String>,
    /// `service.name` of exported traces. Defaults to the agent ID.
    pub service_name: Option<String>,
    /// Which spans are exported (EnvFilter syntax). Defaults to [`DEFAULT_TRACE_FILTER`]:
    /// the agent's spans, without matrix-sdk / ruma / HTTP-stack internals.
    pub trace_filter: Option<String>,
}

/// Exported spans: everything at info except library internals, which would otherwise add
/// hundreds of spans per sync. A denylist, so a fork's own crates are traced without config.
pub const DEFAULT_TRACE_FILTER: &str = "info,matrix_sdk=off,matrix_sdk_base=off,\
    matrix_sdk_crypto=off,matrix_sdk_common=off,matrix_sdk_sqlite=off,ruma=off,\
    ruma_common=off,ruma_events=off,ruma_client_api=off,hyper=off,hyper_util=off,\
    reqwest=off,h2=off,tower=off,eyeball=off,eyeball_im=off,opentelemetry=off";

/// Keeps exporters alive; flushes pending spans when dropped.
#[must_use = "dropping the guard stops trace export"]
pub struct TelemetryGuard {
    tracer_provider: Option<SdkTracerProvider>,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Some(provider) = self.tracer_provider.take()
            && let Err(e) = provider.shutdown()
        {
            eprintln!("telemetry: flushing traces failed: {e}");
        }
    }
}

/// Install the global tracing subscriber. `default_filter` applies when neither `RUST_LOG`
/// nor `log_filter` is set; `default_service` names the service when `service_name` isn't.
pub fn init(
    cfg: &TelemetryConfig,
    default_filter: &str,
    default_service: &str,
) -> anyhow::Result<TelemetryGuard> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(cfg.log_filter.as_deref().unwrap_or(default_filter)));

    let endpoint = cfg
        .otlp_endpoint
        .clone()
        .or_else(|| std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok())
        .filter(|e| !e.is_empty());
    let service = cfg.service_name.as_deref().unwrap_or(default_service);
    let tracer_provider = endpoint
        .as_deref()
        .map(|e| tracer_provider(e, service))
        .transpose()?;
    let trace_filter = EnvFilter::new(cfg.trace_filter.as_deref().unwrap_or(DEFAULT_TRACE_FILTER));
    let otel_layer = tracer_provider.as_ref().map(|p| {
        tracing_opentelemetry::layer()
            .with_tracer(p.tracer(service.to_owned()))
            .with_filter(trace_filter)
    });

    // Box the fmt layer so text and JSON have one type.
    let fmt_layer = match cfg.log_format {
        LogFormat::Text => tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .boxed(),
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_writer(std::io::stderr)
            .boxed(),
    };

    // Per-layer filters: log verbosity (RUST_LOG) and exported spans are independent.
    tracing_subscriber::registry()
        .with(fmt_layer.with_filter(filter))
        .with(otel_layer)
        // Dev playground turn inspector (idle unless enabled; metadata only).
        .with(
            turns::TurnLayer.with_filter(tracing_subscriber::filter::filter_fn(
                turns::TurnLayer::wanted,
            )),
        )
        .try_init()
        .map_err(|e| anyhow::anyhow!("installing tracing subscriber: {e}"))?;

    if let Some(e) = &endpoint {
        tracing::info!(endpoint = %e, service, "exporting traces over OTLP/HTTP");
    }
    Ok(TelemetryGuard { tracer_provider })
}

use tracing_subscriber::Layer as _;

fn tracer_provider(endpoint: &str, service: &str) -> anyhow::Result<SdkTracerProvider> {
    let endpoint = traces_url(endpoint);
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_headers(Default::default())
        .build()?;
    Ok(SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            Resource::builder()
                .with_service_name(service.to_owned())
                .build(),
        )
        .build())
}

/// OTLP/HTTP needs the per-signal path; accept the base URL like the OTel env var does.
fn traces_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/v1/traces") {
        base.to_owned()
    } else {
        format!("{base}/v1/traces")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traces_url_appends_signal_path_once() {
        assert_eq!(traces_url("http://h:4318"), "http://h:4318/v1/traces");
        assert_eq!(traces_url("http://h:4318/"), "http://h:4318/v1/traces");
        assert_eq!(
            traces_url("http://h:4318/v1/traces"),
            "http://h:4318/v1/traces"
        );
    }
}
