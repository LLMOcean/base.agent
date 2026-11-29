#![allow(clippy::unwrap_used, clippy::expect_used)]

//! `TestAgent`: the harness fork authors use, exercised on an extension with a typed tool and
//! an approval-gated tool.

use agent_core::prelude::*;
use agent_llm::testing::{MockReply, TestAgent};
use agent_llm::{LlmAgentBuilder, LlmAgentConfig, LlmExtension, Part};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize, schemars::JsonSchema)]
struct Order {
    order_id: String,
}

struct Shop;

#[async_trait]
impl LlmExtension for Shop {
    type Config = agent_llm::NoExtensionConfig;

    async fn init(_: &Self::Config, agent: &mut LlmAgentBuilder) -> Result<Self> {
        agent
            .tool(agent_llm::tool(
                "lookup",
                "Order status.",
                |o: Order, _| async move { format!("order {} shipped", o.order_id) },
            ))
            .tool(agent_llm::tool(
                "refund",
                "Refund an order.",
                |o: Order, _| async move { format!("refunded {}", o.order_id) },
            ));
        Ok(Self)
    }
}

fn config() -> LlmAgentConfig {
    serde_json::from_value(json!({"tools": {"approval": {"refund": {"approvers": ["admin"]}}}}))
        .unwrap()
}

#[tokio::test]
async fn say_reports_tool_calls_and_the_reply() {
    let mut t = TestAgent::<Shop>::new(config())
        .mock([
            MockReply::tool("lookup", json!({"order_id": "4711"})),
            MockReply::text("Order 4711 has shipped."),
        ])
        .start()
        .await;
    let turn = t.say("Where is 4711?").await;
    turn.expect_tool("lookup").expect_reply_contains("shipped");
    let result = turn.requests[1].messages.last().unwrap().parts[0].clone();
    assert!(matches!(result, Part::ToolResult { content, .. } if content == "order 4711 shipped"));
    t.say("thanks").await.expect_no_tools();
    t.stop().await;
}

#[tokio::test]
async fn approvals_in_a_few_lines() {
    let mut t = TestAgent::<Shop>::new(config())
        .role("@boss:test", "admin")
        .mock([
            MockReply::tool("refund", json!({"order_id": "1"})),
            MockReply::text("Refunded."),
            MockReply::tool("refund", json!({"order_id": "2"})),
            MockReply::text("Not refunded."),
        ])
        .start()
        .await;
    let asked = t.say("Refund order 1").await;
    asked.expect_reply_contains("needs approval (admin)");
    t.approve("@boss:test")
        .await
        .expect_reply_contains("Refunded.");

    t.say("Refund order 2")
        .await
        .expect_reply_contains("needs approval");
    t.deny("@boss:test")
        .await
        .expect_reply_contains("Not refunded.");
    let denied = t
        .model()
        .requests()
        .last()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .parts[0]
        .clone();
    assert!(matches!(denied, Part::ToolResult { is_error: true, .. }));
    t.stop().await;
}
