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

mod approvals;
mod check;
pub mod config;
mod dev;
mod guardrails;
mod http;
mod runtime;
mod schedule;
mod tasks;
pub mod testing;

use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{Agent, AgentIdentity, ChannelAdapter};
use clap::Parser;
use tokio_util::sync::CancellationToken;

pub use config::{Config, Settings};
pub use runtime::{run_built, run_with};
pub use schedule::{RemindersConfig, ScheduleConfig};

/// Command-line arguments shared by every agent binary.
#[derive(Debug, Clone, Parser)]
#[command(about = "base-agent process")]
pub struct Args {
    /// Path to the YAML config file.
    #[arg(
        short,
        long,
        global = true,
        env = "BASE_AGENT_CONFIG",
        default_value = "config/agent.yaml"
    )]
    pub config: PathBuf,

    /// Only start these channels (comma-separated), overriding `enabled` in config.
    #[arg(long, global = true, value_delimiter = ',')]
    pub channel: Vec<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Subcommands (default: `run`).
#[derive(Debug, Clone, clap::Subcommand)]
pub enum Command {
    /// Run the agent.
    Run,
    /// Check the config without connecting anywhere: syntax, unknown keys (typos), secrets
    /// and files the agent needs. Exit code 1 on errors.
    Check {
        /// Machine-readable output (for scripts and coding assistants).
        #[arg(long)]
        json: bool,
        /// Treat warnings (e.g. unknown keys) as errors.
        #[arg(long)]
        strict: bool,
    },
    /// `check` plus live checks: channels log in, the model API key and model are valid, MCP
    /// servers start. Calls the services; spends no model tokens.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Write the config's JSON Schema (editor autocomplete and validation).
    Schema {
        /// Output file (`-` for stdout).
        #[arg(long, default_value = "config/agent.schema.json")]
        out: PathBuf,
    },
    /// Chat with the agent in the terminal (only the CLI channel).
    Chat,
    /// Development mode: the browser playground (`channels.dev`, default
    /// http://127.0.0.1:8099) and a restart whenever the config, `.env` or `agent/assets` change.
    Dev {
        /// Don't restart on changes.
        #[arg(long)]
        no_watch: bool,
    },
}

/// Parse arguments, load config, start channels and run until shutdown (Ctrl-C / SIGTERM,
/// or every channel finishing).
pub async fn run<A: Agent>() -> anyhow::Result<()> {
    // First, so `.env` can provide everything below (config path, secrets, RUST_LOG, API keys).
    let env_file = load_env_file()?;
    let mut args = Args::parse();
    let mut watch = false;
    match args.command.take() {
        Some(Command::Check { json, strict }) => {
            let (checks, _) = check::check::<A>(&args.config, false).await;
            return finish(check::report(&checks, json, strict));
        }
        Some(Command::Doctor { json }) => {
            let checks = doctor::<A>(&args).await;
            return finish(check::report(&checks, json, false));
        }
        Some(Command::Schema { out }) => {
            let schema = serde_json::to_string_pretty(&check::config_schema::<A>())?;
            if out.as_os_str() == "-" {
                // Command output, not logging.
                std::io::Write::write_all(&mut std::io::stdout(), (schema + "\n").as_bytes())?;
            } else {
                std::fs::write(&out, schema + "\n")?;
                std::io::Write::write_all(
                    &mut std::io::stdout(),
                    format!("wrote {}\n", out.display()).as_bytes(),
                )?;
            }
            return Ok(());
        }
        Some(Command::Chat) => args.channel = vec!["cli".into()],
        Some(Command::Dev { no_watch }) => {
            args.channel = vec!["dev".into()];
            watch = !no_watch;
        }
        Some(Command::Run) | None => {}
    }
    let cfg: Config<A::Config> = config::load(&args.config)?;
    // Flushes pending trace spans when dropped at the end of `run`.
    let _telemetry = agent_telemetry::init(&cfg.telemetry, DEFAULT_LOG_FILTER, &cfg.identity.id)?;
    if let Some(env) = &env_file {
        // Values never go into the log (they are usually secrets); names are fine.
        tracing::info!(file = %env.path.display(), variables = env.loaded, "loaded environment file");
        if !env.altered.is_empty() {
            tracing::warn!(
                file = %env.path.display(),
                variables = ?env.altered,
                "these unquoted values contain quotes, `$` or `\\`, which .env syntax changes; \
                 wrap each value in double quotes (or single quotes if it contains `$` or `\\`)"
            );
        }
        if !env.shadowed.is_empty() {
            tracing::warn!(
                file = %env.path.display(),
                variables = ?env.shadowed,
                "already set in the environment, so the value in the file is IGNORED \
                 (unset them to use the file)"
            );
        }
    }
    let shutdown = CancellationToken::new();
    tokio::spawn(shutdown_on_signal(shutdown.clone()));
    if !watch {
        return run_once::<A>(cfg, &args, shutdown).await;
    }

    // `agent dev`: restart in-process when the config, `.env` or agent/assets change.
    let watched = watched_files(&args.config);
    let mut cfg = Some(cfg);
    loop {
        let cfg_now = match cfg.take() {
            Some(c) => c,
            None => match config::load::<A::Config>(&args.config) {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "config error; fix it and save again");
                    wait_for_change(&watched, &shutdown).await;
                    if shutdown.is_cancelled() {
                        return Ok(());
                    }
                    continue;
                }
            },
        };
        let child = shutdown.child_token();
        let args_now = args.clone();
        let token = child.clone();
        let mut task = tokio::spawn(async move { run_once::<A>(cfg_now, &args_now, token).await });
        tokio::select! {
            () = shutdown.cancelled() => {
                let _ = task.await;
                return Ok(());
            }
            result = &mut task => {
                // The agent stopped on its own (e.g. init failed): wait for a fix.
                if let Ok(Err(e)) = result {
                    tracing::error!(error = %format!("{e:#}"), "agent stopped; fix it and save again");
                }
                wait_for_change(&watched, &shutdown).await;
                if shutdown.is_cancelled() {
                    return Ok(());
                }
            }
            () = wait_for_change(&watched, &shutdown) => {
                tracing::info!("change detected; restarting the agent");
                child.cancel();
                let _ = task.await;
            }
        }
    }
}

/// One run of the agent with `cfg` until `shutdown`.
async fn run_once<A: Agent>(
    cfg: Config<A::Config>,
    args: &Args,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    // Typos in the config would otherwise be silently ignored.
    let unknown = check::unknown_keys(
        &check::raw_config(&args.config).unwrap_or_default(),
        &check::config_schema::<A>(),
    );
    for c in &unknown {
        tracing::warn!(key = %c.name, hint = c.hint.as_deref().unwrap_or(""), "unknown config key (ignored)");
    }
    if cfg.runtime.strict_config && !unknown.is_empty() {
        anyhow::bail!(
            "unknown config keys (runtime.strict_config): {}; run `agent check` for details",
            unknown
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut settings = cfg.settings();
    if args.channel == ["dev"] {
        // `agent dev`: the playground is the UI; don't clash with another agent's HTTP port.
        settings.http.enabled = false;
    }
    let identity: AgentIdentity = cfg.identity.into();
    let channels = build_channels(&cfg.channels, &args.channel, &identity)?;
    if channels.is_empty() {
        anyhow::bail!("no channels enabled");
    }
    run_with::<A>(identity, cfg.agent, channels, settings, shutdown).await
}

/// Files `agent dev` watches: the config, `.env` and everything under `agent/assets`.
fn watched_files(config: &std::path::Path) -> Vec<PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
    }
    let mut files = vec![config.to_path_buf(), PathBuf::from(".env")];
    walk(std::path::Path::new("agent/assets"), &mut files);
    files
}

fn snapshot(files: &[PathBuf]) -> Vec<Option<std::time::SystemTime>> {
    files
        .iter()
        .map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
        .collect()
}

/// Resolve when a watched file changes (polled every second) or on shutdown.
async fn wait_for_change(files: &[PathBuf], shutdown: &CancellationToken) {
    let before = snapshot(files);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
        if snapshot(files) != before {
            return;
        }
    }
}

/// Exit status of `check` / `doctor`.
fn finish(ok: bool) -> anyhow::Result<()> {
    if ok {
        Ok(())
    } else {
        anyhow::bail!("problems found (see above)")
    }
}

/// `agent doctor`: offline checks, then each enabled channel connects, then the agent's live
/// checks.
async fn doctor<A: Agent>(args: &Args) -> Vec<agent_core::Check> {
    use agent_core::Check;
    let (mut checks, cfg) = check::check::<A>(&args.config, false).await;
    let Some(cfg) = cfg else {
        return checks;
    };
    if checks
        .iter()
        .any(|c| c.status == agent_core::CheckStatus::Error)
    {
        checks.push(Check::warning(
            "doctor",
            "skipped live checks: fix the errors first",
        ));
        return checks;
    }
    let identity: AgentIdentity = cfg.identity.clone().into();
    match build_channels(&cfg.channels, &args.channel, &identity) {
        Ok(channels) => {
            for channel in channels.iter().filter(|c| c.id().as_str() != "cli") {
                let name = format!("channels.{}", channel.id());
                let result =
                    tokio::time::timeout(std::time::Duration::from_secs(30), channel.connect())
                        .await;
                checks.push(match result {
                    Ok(Ok(())) => Check::ok(&name, "connected"),
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        let hint = if msg.contains("M_FORBIDDEN") || msg.contains("401") {
                            "wrong user name, password or token"
                        } else if msg.contains("connect")
                            || msg.contains("dns")
                            || msg.contains("resolve")
                        {
                            "server unreachable: check the URL and that it is running"
                        } else {
                            "see the message"
                        };
                        Check::error(&name, msg).hint(hint)
                    }
                    Err(_) => Check::error(&name, "no answer within 30 s")
                        .hint("server unreachable or very slow"),
                });
            }
        }
        Err(e) => checks.push(Check::error("channels", format!("{e:#}"))),
    }
    // Live agent checks (model API, MCP servers) on a fresh copy of the config.
    if let Ok(copy) = config::load::<A::Config>(&args.config) {
        checks.extend(A::doctor(copy.agent, true).await);
    }
    checks
}

/// Load `.env` (or the file in `BASE_AGENT_ENV_FILE`) into the process environment.
/// Variables that are already set win, so real environment variables, CI secrets and container
/// env always override the file. A missing `.env` is fine; a missing explicit file is an error.
/// Result of loading an environment file.
struct EnvFile {
    path: PathBuf,
    /// Variables taken from the file.
    loaded: usize,
    /// Names of variables in the file that were already set in the environment (file ignored).
    shadowed: Vec<String>,
    /// Names of unquoted values that `.env` syntax changed (inner quotes, `$`, `\` are
    /// interpreted): almost always an accident with passwords.
    altered: Vec<String>,
}

/// Unquoted raw values from the file, by key (to detect values `.env` syntax would change).
fn raw_unquoted_values(text: &str) -> std::collections::HashMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            let quoted = value.starts_with('\'') || value.starts_with('"');
            (!line.starts_with('#') && !quoted).then(|| (key.trim().to_owned(), value.to_owned()))
        })
        .collect()
}

fn load_env_file() -> anyhow::Result<Option<EnvFile>> {
    let explicit = std::env::var_os("BASE_AGENT_ENV_FILE").map(PathBuf::from);
    let path = explicit.clone().unwrap_or_else(|| PathBuf::from(".env"));
    if !path.exists() {
        if let Some(path) = explicit {
            anyhow::bail!("BASE_AGENT_ENV_FILE: {} not found", path.display());
        }
        return Ok(None);
    }
    // Validate first. Errors name the position only: a malformed line is often a secret.
    let raw = raw_unquoted_values(&std::fs::read_to_string(&path).unwrap_or_default());
    let mut count = 0;
    let mut shadowed = Vec::new();
    let mut altered = Vec::new();
    let entries = dotenvy::from_path_iter(&path)
        .map_err(|_| anyhow::anyhow!("cannot read {}", path.display()))?;
    for entry in entries {
        let Ok((key, value)) = entry else {
            anyhow::bail!(
                "{}: invalid line after {count} valid entries (expected KEY=value; quote values with spaces)",
                path.display()
            );
        };
        if raw.get(&key).is_some_and(|r| {
            // Inline comments (" #…") are expected to be dropped; anything else is a surprise.
            let r = r.split(" #").next().unwrap_or(r).trim_end();
            r != value
        }) {
            altered.push(key.clone());
        }
        if std::env::var_os(&key).is_some() {
            shadowed.push(key);
        }
        count += 1;
    }
    dotenvy::from_path(&path).map_err(|_| anyhow::anyhow!("cannot load {}", path.display()))?;
    Ok(Some(EnvFile {
        path,
        loaded: count - shadowed.len(),
        shadowed,
        altered,
    }))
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
    const KNOWN: &[&str] = &["cli", "dev", "matrix", "nats", "mattermost"];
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

    if wanted("dev", cfg.dev.enabled) {
        channels.push(dev::channel(&cfg.dev)?);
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
