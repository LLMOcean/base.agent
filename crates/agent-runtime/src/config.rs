//! Configuration: YAML file, overridden by `BASE_AGENT__*` environment variables.
//!
//! Environment keys use `__` as the nesting separator, e.g.
//! `BASE_AGENT__IDENTITY__NAME=Echo` or `BASE_AGENT__AGENT__PREFIX=">> "`.

use std::path::Path;

use agent_core::AgentIdentity;
use figment::Figment;
use figment::providers::{Env, Format, Yaml};
use serde::Deserialize;

/// Environment variable prefix for config overrides.
pub const ENV_PREFIX: &str = "BASE_AGENT__";

/// Full configuration file. `A` is the agent's own config (the `agent:` section).
#[derive(Debug, Clone, Deserialize)]
pub struct Config<A> {
    pub identity: IdentityConfig,
    #[serde(default)]
    pub channels: ChannelsConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub agent: A,
}

/// `identity:` section.
#[derive(Debug, Clone, Deserialize)]
pub struct IdentityConfig {
    /// Stable agent ID, e.g. `echo-agent`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The agent's own user IDs on channels (filled in by channel adapters later as well).
    #[serde(default)]
    pub user_ids: Vec<String>,
}

impl From<IdentityConfig> for AgentIdentity {
    fn from(c: IdentityConfig) -> Self {
        AgentIdentity {
            id: c.id,
            name: c.name,
            user_ids: c.user_ids,
        }
    }
}

/// `channels:` section.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub cli: CliConfig,
}

/// `channels.cli:` section.
#[derive(Debug, Clone, Deserialize)]
pub struct CliConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `runtime:` section.
#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeConfig {
    /// Capacity of the inbound message queue (backpressure on channels when full).
    #[serde(default = "default_queue_size")]
    pub queue_size: usize,
    /// Seconds to wait for channels to stop on shutdown.
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout_secs: u64,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            queue_size: default_queue_size(),
            shutdown_timeout_secs: default_shutdown_timeout(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_queue_size() -> usize {
    256
}
fn default_shutdown_timeout() -> u64 {
    10
}

/// Load config from `path` (must exist) plus environment overrides.
pub fn load<A>(path: &Path) -> anyhow::Result<Config<A>>
where
    A: for<'de> Deserialize<'de> + Default,
{
    if !path.exists() {
        anyhow::bail!("config file not found: {}", path.display());
    }
    let config = Figment::new()
        .merge(Yaml::file(path))
        .merge(Env::prefixed(ENV_PREFIX).split("__"))
        .extract()?;
    Ok(config)
}

/// Parse config from a YAML string (no environment overrides). Useful in tests.
pub fn from_yaml<A>(yaml: &str) -> anyhow::Result<Config<A>>
where
    A: for<'de> Deserialize<'de> + Default,
{
    Ok(Figment::new().merge(Yaml::string(yaml)).extract()?)
}
