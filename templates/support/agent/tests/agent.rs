#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The support agent with its real config and a scripted mock model.

use agent::Extension;
use agent_llm::Part;
use agent_llm::testing::{MockReply, TestAgent};
use serde_json::json;

const CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/agent.yaml");

#[tokio::test]
async fn answers_from_the_knowledge_base() {
    let mut t = TestAgent::<Extension>::from_config_file(CONFIG)
        .mock([
            MockReply::tool("search_knowledge", json!({"query": "returns"})),
            MockReply::text("Returns are free within 30 days (returns.md)."),
        ])
        .start()
        .await;
    let turn = t.say("Can I return my shoes?").await;
    turn.expect_tool("search_knowledge")
        .expect_reply_contains("30 days");
    let found = turn.requests[1].messages.last().unwrap().parts[0].clone();
    assert!(matches!(found, Part::ToolResult { content, .. } if content.contains("returns.md")));
    t.stop().await;
}

#[tokio::test]
async fn refunds_wait_for_a_support_lead() {
    let mut t = TestAgent::<Extension>::from_config_file(CONFIG)
        .role("@lead:test", "support-lead")
        .mock([
            MockReply::tool(
                "refund_order",
                json!({"order_id": "4711", "reason": "damaged"}),
            ),
            MockReply::text("The refund was requested."),
        ])
        .start()
        .await;
    t.say("Order 4711 arrived damaged, I want my money back.")
        .await
        .expect_reply_contains("needs approval (support-lead)");
    t.approve("@lead:test")
        .await
        .expect_reply_contains("refund");
    t.stop().await;
}
