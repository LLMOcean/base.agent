//! Configuration: YAML file, overridden by `BASE_AGENT__*` environment variables.
//!
//! Environment keys use `__` as the nesting separator, e.g.
//! `BASE_AGENT__IDENTITY__NAME=Echo` or `BASE_AGENT__AGENT__PREFIX=">> "`.

use std::path::Path;

pub use crate::guardrails::GuardrailsConfig;
pub use crate::http::HttpConfig;
pub use agent_context::ContextConfig;
pub use agent_core::AccessConfig;
use agent_core::AgentIdentity;
pub use agent_telemetry::TelemetryConfig;
use figment::Figment;
use figment::providers::{Env, Format, Yaml};
use serde::Deserialize;

/// Environment variable prefix for config overrides.
pub const ENV_PREFIX: &str = "BASE_AGENT__";

/// Full configuration file. `A` is the agent's own config (the `agent:` section).
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[schemars(bound = "A: schemars::JsonSchema + Default")]
pub struct Config<A> {
    pub identity: IdentityConfig,
    #[serde(default)]
    pub channels: ChannelsConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub pipeline: PipelineConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub access: AccessConfig,
    #[serde(default)]
    pub guardrails: GuardrailsConfig,
    /// Scheduled events (see `agent_runtime` docs: schedules).
    #[serde(default)]
    pub schedules: Vec<crate::schedule::ScheduleConfig>,
    /// `!remind` and reminder tools (in memory).
    #[serde(default)]
    pub reminders: crate::schedule::RemindersConfig,
    #[serde(default)]
    pub agent: A,
}

impl<A> Config<A> {
    /// The runtime-facing parts of the config.
    pub fn settings(&self) -> Settings {
        Settings {
            runtime: self.runtime.clone(),
            pipeline: self.pipeline.clone(),
            context: self.context.clone(),
            http: self.http.clone(),
            access: self.access.clone(),
            guardrails: self.guardrails.clone(),
            schedules: self.schedules.clone(),
            reminders: self.reminders.clone(),
        }
    }
}

/// Everything [`run_with`](crate::run_with) needs besides identity, agent config and channels.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub runtime: RuntimeConfig,
    pub pipeline: PipelineConfig,
    pub context: ContextConfig,
    pub http: HttpConfig,
    pub access: AccessConfig,
    pub guardrails: GuardrailsConfig,
    pub schedules: Vec<crate::schedule::ScheduleConfig>,
    pub reminders: crate::schedule::RemindersConfig,
}

/// `pipeline:` section: built-in inbound filters.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PipelineConfig {
    /// Ignore messages from senders the platform marks as bots.
    pub ignore_bots: bool,
    /// Bot user IDs that are accepted even when `ignore_bots` is on (e.g. peer agents).
    pub bot_allowlist: Vec<String>,
    /// Ignore message edits.
    pub ignore_edits: bool,
    /// How long a message ID is remembered for duplicate detection.
    pub dedupe_ttl_secs: u64,
    /// Maximum message IDs remembered for duplicate detection.
    pub dedupe_capacity: u64,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            ignore_bots: true,
            bot_allowlist: Vec::new(),
            ignore_edits: true,
            dedupe_ttl_secs: 600,
            dedupe_capacity: 100_000,
        }
    }
}

/// `identity:` section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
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
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub cli: CliConfig,
    /// Browser playground for development (`agent dev`).
    #[serde(default)]
    pub dev: crate::dev::DevConfig,
    #[cfg(feature = "matrix")]
    #[serde(default)]
    pub matrix: channel_matrix::MatrixConfig,
    #[cfg(feature = "nats")]
    #[serde(default)]
    pub nats: channel_nats::NatsConfig,
    #[cfg(feature = "mattermost")]
    #[serde(default)]
    pub mattermost: channel_mattermost::MattermostConfig,
}

/// `channels.cli:` section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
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
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RuntimeConfig {
    /// Capacity of the inbound queue shared by all channels (backpressure when full).
    pub queue_size: usize,
    /// Capacity of each conversation's queue.
    pub conversation_queue_size: usize,
    /// Maximum messages handled concurrently across all conversations.
    pub max_concurrency: usize,
    /// A conversation's worker stops after this many idle seconds (restarted on demand).
    pub worker_idle_secs: u64,
    /// Seconds to wait for in-flight work and channels to finish on shutdown.
    pub shutdown_timeout_secs: u64,
    /// Refuse to start when the config has unknown keys (typos). Off: they are warnings.
    pub strict_config: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            queue_size: 256,
            conversation_queue_size: 32,
            max_concurrency: 32,
            worker_idle_secs: 60,
            shutdown_timeout_secs: 10,
            strict_config: false,
        }
    }
}

fn default_true() -> bool {
    true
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

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, Deserialize)]
    struct EchoLike {
        prefix: String,
    }

    #[test]
    fn example_config_parses_with_documented_values() {
        let yaml = include_str!("../../../config/agent.example.yaml");
        let cfg: Config<EchoLike> = from_yaml(yaml).unwrap();
        assert_eq!(cfg.identity.id, "echo-agent");
        assert_eq!(cfg.agent.prefix, "");
        assert_eq!(
            cfg.context.max_messages,
            ContextConfig::default().max_messages
        );
        assert_eq!(
            cfg.runtime.max_concurrency,
            RuntimeConfig::default().max_concurrency
        );
        assert!(cfg.pipeline.ignore_bots);
    }

    #[test]
    fn minimal_config_uses_defaults() {
        let cfg: Config<EchoLike> = from_yaml("identity: {id: a, name: A}").unwrap();
        assert!(cfg.channels.cli.enabled);
        assert_eq!(cfg.pipeline.dedupe_ttl_secs, 600);
        assert_eq!(cfg.context.max_age_secs, 1800);
    }
}
