#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The ops agent with its real config and a scripted mock model.

use agent::Extension;
use agent_llm::testing::{MockReply, TestAgent};
use serde_json::json;

const CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/agent.yaml");

#[tokio::test]
async fn ops_tools_are_only_for_the_ops_role() {
    let mut t = TestAgent::<Extension>::from_config_file(CONFIG)
        .role("@oncall:test", "ops")
        .mock([
            MockReply::text("I can't do that."),
            MockReply::text("Checking."),
        ])
        .start()
        .await;
    let outsider = t.say("Restart the api").await;
    assert!(
        outsider.requests[0].tools.is_empty(),
        "no ops tools for others"
    );
    let ops = t.as_user("@oncall:test").say("Status of api?").await;
    let tools: Vec<&str> = ops.requests[0]
        .tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(tools, ["get_service_status", "restart_service"]);
    t.stop().await;
}

#[tokio::test]
async fn restarts_wait_for_an_ops_lead() {
    let mut t = TestAgent::<Extension>::from_config_file(CONFIG)
        .role("@oncall:test", "ops")
        .role("@lead:test", "ops")
        .role("@lead:test", "ops-lead")
        .mock([
            MockReply::tool("restart_service", json!({"service": "api"})),
            MockReply::text("Restart requested."),
        ])
        .start()
        .await;
    t.as_user("@oncall:test")
        .say("Restart the api please")
        .await
        .expect_reply_contains("needs approval (ops-lead)");
    t.approve("@lead:test")
        .await
        .expect_reply_contains("Restart requested.");
    t.stop().await;
}
