#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Against the real Claude API: the agent answers using the MCP demo tool.
//! Costs a few cents per run.
//!
//! ```bash
//! ANTHROPIC_API_KEY=... cargo test -p llm-agent --test live_claude -- --ignored --nocapture
//! ```

use std::sync::Arc;
use std::time::Duration;

use agent_core::prelude::*;
use agent_llm::LlmConfig;
use agent_mcp::{McpConfig, McpServerConfig};
use agent_runtime::Settings;
use channel_cli::MemoryChannel;
use llm_agent::{LlmAgent, LlmAgentConfig};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real Claude API: needs ANTHROPIC_API_KEY"]
async fn claude_answers_with_the_mcp_tool() {
    assert!(
        std::env::var("ANTHROPIC_API_KEY").is_ok_and(|k| !k.is_empty()),
        "set ANTHROPIC_API_KEY"
    );
    let cfg = LlmAgentConfig {
        llm: LlmConfig {
            effort: Some("low".into()),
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
    let (channel, mut h) = MemoryChannel::new("mem"); // no edits: one final reply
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
    let question =
        "What's the shipping status of order 4711? Look it up, then answer in one sentence.";
    h.inject(Envelope::new("1", "mem", "dm", sender, Content::text(question)).direct(true))
        .await;
    let reply = tokio::time::timeout(Duration::from_secs(180), h.recv())
        .await
        .expect("no answer within 3 minutes")
        .unwrap();
    eprintln!("Claude: {}", reply.content.text);
    let text = reply.content.text.to_lowercase();
    assert!(
        text.contains("shipped"),
        "answer should use the tool result: {text}"
    );
    assert!(
        !text.contains("sorry, i couldn't"),
        "request failed: {text}"
    );

    stop.cancel();
    agent.await.unwrap();
}
