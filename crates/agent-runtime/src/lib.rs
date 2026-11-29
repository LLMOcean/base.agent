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
mod guardrails;
mod http;
mod runtime;
mod tasks;

use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{Agent, AgentIdentity, ChannelAdapter};
use clap::Parser;
use tokio_util::sync::CancellationToken;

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
    // First, so `.env` can provide everything below (config path, secrets, RUST_LOG, API keys).
    let env_file = load_env_file()?;
    let args = Args::parse();
    let cfg: Config<A::Config> = config::load(&args.config)?;
    // Flushes pending trace spans when dropped at the end of `run`.
    let _telemetry = agent_telemetry::init(&cfg.telemetry, DEFAULT_LOG_FILTER, &cfg.identity.id)?;
    if let Some((path, count)) = &env_file {
        // Names and values stay out of the log: they are usually secrets.
        tracing::info!(file = %path.display(), variables = count, "loaded environment file (already-set variables kept)");
    }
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

/// Load `.env` (or the file in `BASE_AGENT_ENV_FILE`) into the process environment.
/// Variables that are already set win, so real environment variables, CI secrets and container
/// env always override the file. A missing `.env` is fine; a missing explicit file is an error.
fn load_env_file() -> anyhow::Result<Option<(PathBuf, usize)>> {
    let explicit = std::env::var_os("BASE_AGENT_ENV_FILE").map(PathBuf::from);
    let path = explicit.clone().unwrap_or_else(|| PathBuf::from(".env"));
    if !path.exists() {
        if let Some(path) = explicit {
            anyhow::bail!("BASE_AGENT_ENV_FILE: {} not found", path.display());
        }
        return Ok(None);
    }
    // Validate first. Errors name the position only: a malformed line is often a secret.
    let mut count = 0;
    let entries = dotenvy::from_path_iter(&path)
        .map_err(|_| anyhow::anyhow!("cannot read {}", path.display()))?;
    for entry in entries {
        if entry.is_err() {
            anyhow::bail!(
                "{}: invalid line after {count} valid entries (expected KEY=value; quote values with spaces)",
                path.display()
            );
        }
        count += 1;
    }
    dotenvy::from_path(&path).map_err(|_| anyhow::anyhow!("cannot load {}", path.display()))?;
    Ok(Some((path, count)))
}

/// Default log filter when `RUST_LOG` is unset. matrix-sdk logs routine 404s (e.g. missing
/// account data) at ERROR in its HTTP client; our adapter reports real failures itself.
/// Undecryptable *history* (normal for a new device) is logged per event by matrix-sdk-crypto
/// and the event cache; the Matrix adapter itself warns about undecryptable *live* messages.
const DEFAULT_LOG_FILTER: &str = "info,matrix_sdk=warn,matrix_sdk_base=warn,\
    matrix_sdk_crypto=error,matrix_sdk_common=warn,matrix_sdk::http_client=off,\
    matrix_sdk::latest_events=off,matrix_sdk::event_cache=error,async_nats=warn";

fn build_channels(
    cfg: &config::ChannelsConfig,
    only: &[String],
    identity: &AgentIdentity,
) -> anyhow::Result<Vec<Arc<dyn ChannelAdapter>>> {
    const KNOWN: &[&str] = &["cli", "matrix", "nats", "mattermost"];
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

    if wanted("nats", nats_enabled(cfg)) {
        #[cfg(feature = "nats")]
        channels.push(Arc::new(channel_nats::NatsChannel::new(
            cfg.nats.clone(),
            &identity.id,
        )?));
        #[cfg(not(feature = "nats"))]
        anyhow::bail!("channel `nats` requested but the `nats` feature is disabled");
    }

    if wanted("mattermost", mattermost_enabled(cfg)) {
        #[cfg(feature = "mattermost")]
        channels.push(Arc::new(channel_mattermost::MattermostChannel::new(
            cfg.mattermost.clone(),
        )?));
        #[cfg(not(feature = "mattermost"))]
        anyhow::bail!("channel `mattermost` requested but the `mattermost` feature is disabled");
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

fn nats_enabled(cfg: &config::ChannelsConfig) -> bool {
    #[cfg(feature = "nats")]
    {
        cfg.nats.enabled
    }
    #[cfg(not(feature = "nats"))]
    {
        let _ = cfg;
        false
    }
}

fn mattermost_enabled(cfg: &config::ChannelsConfig) -> bool {
    #[cfg(feature = "mattermost")]
    {
        cfg.mattermost.enabled
    }
    #[cfg(not(feature = "mattermost"))]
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
