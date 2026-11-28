//! Process runtime for `base-agent`.
//!
//! A fork's `main.rs` is just:
//!
//! ```ignore
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     agent_runtime::run::<MyAgent>().await
//! }
//! ```

pub mod config;
mod runtime;

use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{Agent, AgentIdentity, ChannelAdapter};
use clap::Parser;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

pub use config::{Config, Settings};
pub use runtime::run_with;

/// Command-line arguments shared by every agent binary.
#[derive(Debug, Parser)]
#[command(about = "base-agent process")]
pub struct Args {
    /// Path to the YAML config file.
    #[arg(
        short,
        long,
        env = "BASE_AGENT_CONFIG",
        default_value = "config/agent.yaml"
    )]
    pub config: PathBuf,

    /// Only start these channels (comma-separated), overriding `enabled` in config.
    #[arg(long, value_delimiter = ',')]
    pub channel: Vec<String>,
}

/// Parse arguments, load config, start channels and run until shutdown (Ctrl-C / SIGTERM,
/// or every channel finishing).
pub async fn run<A: Agent>() -> anyhow::Result<()> {
    let args = Args::parse();
    init_tracing();

    let cfg: Config<A::Config> = config::load(&args.config)?;
    let settings = cfg.settings();
    let identity: AgentIdentity = cfg.identity.into();
    let channels = build_channels(&cfg.channels, &args.channel, &identity)?;
    if channels.is_empty() {
        anyhow::bail!("no channels enabled");
    }

    let shutdown = CancellationToken::new();
    tokio::spawn(shutdown_on_signal(shutdown.clone()));

    run_with::<A>(identity, cfg.agent, channels, settings, shutdown).await
}

/// Default log filter when `RUST_LOG` is unset. matrix-sdk logs routine 404s (e.g. missing
/// account data) at ERROR in its HTTP client; our adapter reports real failures itself.
const DEFAULT_LOG_FILTER: &str = "info,matrix_sdk=warn,matrix_sdk_base=warn,\
    matrix_sdk_crypto=warn,matrix_sdk_common=warn,matrix_sdk::http_client=off,\
    matrix_sdk::latest_events=off";

/// Logs go to stderr so stdout stays clean for the CLI channel. Filter with `RUST_LOG`.
fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn build_channels(
    cfg: &config::ChannelsConfig,
    only: &[String],
    identity: &AgentIdentity,
) -> anyhow::Result<Vec<Arc<dyn ChannelAdapter>>> {
    const KNOWN: &[&str] = &["cli", "matrix"];
    if let Some(unknown) = only.iter().find(|c| !KNOWN.contains(&c.as_str())) {
        anyhow::bail!("unknown channel `{unknown}` (known: {})", KNOWN.join(", "));
    }
    let wanted = |name: &str, enabled: bool| {
        if only.is_empty() {
            enabled
        } else {
            only.iter().any(|c| c == name)
        }
    };

    #[allow(unused_mut)] // only pushed to when channel features are enabled
    let mut channels: Vec<Arc<dyn ChannelAdapter>> = Vec::new();

    if wanted("cli", cfg.cli.enabled) {
        #[cfg(feature = "cli")]
        channels.push(Arc::new(channel_cli::CliChannel::new(
            identity.name.clone(),
        )));
        #[cfg(not(feature = "cli"))]
        anyhow::bail!("channel `cli` requested but the `cli` feature is disabled");
    }

    if wanted("matrix", matrix_enabled(cfg)) {
        #[cfg(feature = "matrix")]
        channels.push(Arc::new(channel_matrix::MatrixChannel::new(
            cfg.matrix.clone(),
        )?));
        #[cfg(not(feature = "matrix"))]
        anyhow::bail!("channel `matrix` requested but the `matrix` feature is disabled");
    }

    let _ = identity; // used by channels behind features
    Ok(channels)
}

fn matrix_enabled(cfg: &config::ChannelsConfig) -> bool {
    #[cfg(feature = "matrix")]
    {
        cfg.matrix.enabled
    }
    #[cfg(not(feature = "matrix"))]
    {
        let _ = cfg;
        false
    }
}

async fn shutdown_on_signal(token: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    tracing::info!("shutdown signal received");
    token.cancel();
}
