//! Example LLM agent, config only: the framework's [`LlmAgent`] answers DMs, mentions, `!ask`
//! and `chat` tasks with a model (Claude by default, or any OpenAI-compatible server) and tools
//! from MCP servers. See `agent.yaml` and `agent_llm::LlmAgentConfig` for the settings.

pub use agent_llm::{LlmAgent, LlmAgentConfig};
