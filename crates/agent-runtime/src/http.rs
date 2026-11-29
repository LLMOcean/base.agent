//! Operational HTTP endpoints:
//!
//! | Path | Purpose |
//! |---|---|
//! | `GET /healthz` | Liveness: the process is up (200). |
//! | `GET /readyz` | Readiness: started, not shutting down, every channel ready (200/503). |
//! | `GET /.well-known/agent-card.json` | The agent card (503 until the agent is initialized). |
//! | `GET /metrics` | Prometheus / OpenMetrics text. |

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use agent_core::ChannelAdapter;
use agent_telemetry::Metrics;
use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// `http:` config section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct HttpConfig {
    /// Serve the endpoints. Off by default so embedded/test runtimes don't bind ports.
    pub enabled: bool,
    /// Listen address. Keep it on localhost unless a trusted network needs it.
    pub bind: String,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8090".into(),
        }
    }
}

/// Runtime status shared with the HTTP handlers.
pub(crate) struct Status {
    pub ready: AtomicBool,
    pub card: OnceLock<serde_json::Value>,
    pub channels: Vec<Arc<dyn ChannelAdapter>>,
    pub metrics: Arc<Metrics>,
}

impl Status {
    pub fn new(channels: Vec<Arc<dyn ChannelAdapter>>, metrics: Arc<Metrics>) -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            card: OnceLock::new(),
            channels,
            metrics,
        })
    }
}

/// Bind and serve until `stop` is cancelled. Returns the bound address.
pub(crate) async fn serve(
    cfg: &HttpConfig,
    status: Arc<Status>,
    stop: CancellationToken,
) -> anyhow::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(&cfg.bind)
        .await
        .map_err(|e| anyhow::anyhow!("binding http server to {}: {e}", cfg.bind))?;
    let addr = listener.local_addr()?;
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/.well-known/agent-card.json", get(card))
        .route("/metrics", get(metrics))
        .with_state(status);
    let task = tokio::spawn(async move {
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await;
        if let Err(e) = result {
            tracing::error!(error = %e, "http server failed");
        }
    });
    tracing::info!(%addr, "http endpoints listening");
    Ok((addr, task))
}

async fn readyz(State(status): State<Arc<Status>>) -> Response {
    let channels: serde_json::Map<String, serde_json::Value> = status
        .channels
        .iter()
        .map(|c| (c.id().to_string(), json!(c.is_ready())))
        .collect();
    let ready =
        status.ready.load(Ordering::Acquire) && channels.values().all(|v| v == &json!(true));
    let code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        axum::Json(json!({ "ready": ready, "channels": channels })),
    )
        .into_response()
}

async fn card(State(status): State<Arc<Status>>) -> Response {
    match status.card.get() {
        Some(card) => axum::Json(card.clone()).into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, "agent not initialized").into_response(),
    }
}

async fn metrics(State(status): State<Arc<Status>>) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )],
        status.metrics.encode(),
    )
        .into_response()
}
