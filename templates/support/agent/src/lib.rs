//! A customer-support agent: answers from the knowledge base (`agent/assets/knowledge`), looks
//! up orders through the shop API, and refunds only after a support lead approves. Behavior is
//! in `config/agent.yaml` (`agent:`) and `agent/assets/prompts/support.md`.

use agent_core::prelude::*;
use agent_llm::{LlmAgentBuilder, LlmExtension};
use schemars::JsonSchema;
use serde::Deserialize;

/// The agent: the framework's LLM agent plus this crate's extension.
pub type MyAgent = agent_llm::LlmAgent<Extension>;

/// Extension settings: extra keys in the `agent:` section, next to `llm:`, `instructions:`, ...
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ExtensionConfig {}

/// Add Rust tools or routes here (see the `add-tool` / `add-handler` skills).
pub struct Extension;

#[async_trait]
impl LlmExtension for Extension {
    type Config = ExtensionConfig;

    fn config_schema() -> Option<serde_json::Value> {
        Some(agent_llm::schema::of::<ExtensionConfig>())
    }

    async fn init(_config: &ExtensionConfig, _agent: &mut LlmAgentBuilder) -> Result<Self> {
        Ok(Self)
    }
}
