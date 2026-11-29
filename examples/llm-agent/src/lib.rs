//! Example LLM agent: a model (Claude by default, or any OpenAI-compatible server) answers DMs,
//! mentions, `!ask …` and `chat` tasks from other agents, with tools from MCP servers. Replies
//! stream into the chat by editing one message.
//!
//! Config (`agent:` section):
//!
//! ```yaml
//! agent:
//!   llm:
//!     model: claude-opus-5-5
//!     effort: medium
//!     system_prompt: "You are {name}, …"
//!   mcp:
//!     servers:
//!       - name: demo
//!         command: target/debug/mcp-demo-server
//! ```
//!
//! API key: `ANTHROPIC_API_KEY` (or `BASE_AGENT__AGENT__LLM__API_KEY`). For OpenAI-compatible
//! servers set `llm.provider: openai`, `llm.model` and `llm.base_url` (or `OPENAI_BASE_URL`);
//! `OPENAI_API_KEY` is optional for local servers like Ollama.

use agent_core::prelude::*;
use agent_llm::{LlmConfig, LlmHandler, ToolSet};
use agent_mcp::{McpConfig, McpTools};
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LlmAgentConfig {
    pub llm: LlmConfig,
    pub mcp: McpConfig,
}

pub struct LlmAgent {
    handler: LlmHandler,
    tools: Vec<String>,
    // Keeps MCP server connections (and child processes) alive.
    _mcp: McpTools,
}

#[async_trait]
impl Agent for LlmAgent {
    type Config = LlmAgentConfig;

    async fn init(config: LlmAgentConfig, _ctx: &InitContext) -> Result<Self> {
        let provider = config
            .llm
            .build_provider()
            .map_err(|e| Error::Config(e.to_string()))?;
        let mcp = McpTools::connect(&config.mcp)
            .await
            .map_err(|e| Error::Config(e.to_string()))?;
        let mut tools = ToolSet::new();
        tools.extend(mcp.tools());
        let names = tools.names().into_iter().map(str::to_owned).collect();
        Ok(Self {
            handler: LlmHandler::new(provider, tools, &config.llm),
            tools: names,
            _mcp: mcp,
        })
    }

    fn card(&self) -> AgentCard {
        let mut description = "Answers questions with an LLM.".to_owned();
        if !self.tools.is_empty() {
            description.push_str(&format!(" Tools: {}.", self.tools.join(", ")));
        }
        AgentCard {
            name: "LLM Agent".into(),
            description,
            version: env!("CARGO_PKG_VERSION").into(),
            skills: vec![
                Skill::new(
                    "chat",
                    "Chat",
                    "Answers a question. As a task: {\"text\": \"...\"}.",
                )
                .example("@llm-agent what's the status of order 4711?")
                .example("!ask summarize this thread"),
            ],
        }
    }

    fn routes(&self, r: &mut Router) {
        r.command("ask", self.handler.clone())
            .mention(self.handler.clone())
            .task("chat", self.handler.clone());
    }
}
