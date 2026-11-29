#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Against a real OpenAI-compatible server: the agent answers using the MCP demo tool. Works
//! with a local Ollama (free) or any hosted API.
//!
//! ```bash
//! ollama pull qwen3 && ollama serve   # any model with tool calling
//! OPENAI_BASE_URL=http://localhost:11434/v1 LLM_MODEL=qwen3 \
//!   cargo test -p llm-agent --test live_openai -- --ignored --nocapture
//! ```
//!
//! Hosted APIs: also set `OPENAI_API_KEY`.

use std::sync::Arc;
use std::time::Duration;

use agent_core::prelude::*;
use agent_llm::{LlmConfig, ProviderKind};
use agent_mcp::{McpConfig, McpServerConfig};
use agent_runtime::Settings;
use channel_cli::MemoryChannel;
use llm_agent::{LlmAgent, LlmAgentConfig};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls a real model server: needs OPENAI_BASE_URL and LLM_MODEL"]
async fn openai_compatible_model_answers_with_the_mcp_tool() {
    let model = std::env::var("LLM_MODEL").expect("set LLM_MODEL");
    let cfg = LlmAgentConfig {
        llm: LlmConfig {
            provider: ProviderKind::Openai,
            model,
            read_timeout_secs: 600, // local models can be slow to start
            ..LlmConfig::default()
        },
        mcp: McpConfig {
            servers: vec![McpServerConfig {
                name: "demo".into(),
                command: Some(env!("CARGO_BIN_EXE_mcp-demo-server").into()),
                ..McpServerConfig::default()
            }],
        },
        ..LlmAgentConfig::default()
    };
    let (channel, mut h) = MemoryChannel::new("mem");
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel];
    let identity = AgentIdentity {
        id: "live".into(),
        name: "Helper".into(),
        user_ids: vec![],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let agent = tokio::spawn(async move {
        agent_runtime::run_with::<LlmAgent>(identity, cfg, channels, Settings::default(), token)
            .await
            .unwrap();
    });

    let sender = Sender {
        id: "@alice:x".into(),
        display_name: Some("Alice".into()),
        is_bot: false,
    };
    let question = "What's the shipping status of order 4711? Use the lookup tool.";
    h.inject(Envelope::new("1", "mem", "dm", sender, Content::text(question)).direct(true))
        .await;
    let reply = tokio::time::timeout(Duration::from_secs(600), h.recv())
        .await
        .expect("no answer within 10 minutes")
        .unwrap();
    eprintln!("model: {}", reply.content.text);
    assert!(
        reply.content.text.to_lowercase().contains("shipped"),
        "answer should use the tool result"
    );
    stop.cancel();
    agent.await.unwrap();
}
