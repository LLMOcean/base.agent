#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The research agent with its real config and a scripted mock model.

use agent::Extension;
use agent_llm::testing::{MockReply, TestAgent};
use serde_json::json;

const CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/agent.yaml");

#[tokio::test]
async fn offers_web_search_fetch_and_delegates_reading() {
    let mut t = TestAgent::<Extension>::from_config_file(CONFIG)
        .mock([
            MockReply::tool(
                "delegate_researcher",
                json!({"task": "Read https://example.org/a and summarize."}),
            ),
            MockReply::text("The page says X (https://example.org/a)."), // the researcher
            MockReply::text("Summary: X. Source: https://example.org/a"),
        ])
        .start()
        .await;
    let turn = t.say("What does example.org say about X?").await;
    turn.expect_tool("delegate_researcher")
        .expect_reply_contains("Source");

    let first = &turn.requests[0];
    assert!(
        first.server_tools.iter().any(|s| s["name"] == "web_search"),
        "Claude web search"
    );
    let tools: Vec<&str> = first.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(
        tools.contains(&"web_fetch") && tools.contains(&"delegate_researcher"),
        "{tools:?}"
    );
    let researcher = &turn.requests[1];
    assert_eq!(researcher.model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(
        researcher
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["web_fetch"]
    );
    t.stop().await;
}
