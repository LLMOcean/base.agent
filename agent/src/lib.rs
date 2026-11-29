//! Echo agent — the default agent shipped with base-agent. Replace it with your own after forking.

mod handlers;

use agent_core::prelude::*;
use serde::Deserialize;

use handlers::{Echo, EchoTask, Help, WhoAmI};

/// Agent-specific config: the `agent:` section of `config/agent.yaml`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct EchoConfig {
    /// Text prepended to every echoed message.
    #[serde(default)]
    pub prefix: String,
}

/// Replies with whatever it is sent.
pub struct EchoAgent {
    config: EchoConfig,
}

#[async_trait]
impl Agent for EchoAgent {
    type Config = EchoConfig;

    /// Lets `agent check` catch typos in the `agent:` section and editors autocomplete it.
    fn config_schema() -> Option<serde_json::Value> {
        serde_json::to_value(schemars::schema_for!(EchoConfig)).ok()
    }

    async fn init(config: EchoConfig, _ctx: &InitContext) -> Result<Self> {
        Ok(Self { config })
    }

    fn card(&self) -> AgentCard {
        AgentCard {
            name: "Echo Agent".into(),
            description: "Echoes messages back. The base-agent example.".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            skills: vec![
                Skill::new(
                    "echo",
                    "Echo",
                    "Repeats your message. As a task: {\"text\": \"...\"}.",
                )
                .example("!echo hello")
                .example("hello (in a DM or when mentioned)"),
                Skill::new("help", "Help", "Lists what this agent can do.").example("!help"),
                Skill::new("whoami", "Who am I", "Shows your user ID and roles.")
                    .example("!whoami"),
            ],
        }
    }

    fn routes(&self, r: &mut Router) {
        let echo = Echo::new(self.config.prefix.clone());
        r.command("help", Help::new(self.card()))
            .command("echo", echo.clone())
            .command("whoami", WhoAmI)
            .mention(echo)
            .task("echo", EchoTask::new(self.config.prefix.clone()));
    }
}
