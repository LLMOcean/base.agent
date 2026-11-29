#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The triage workflow with a scripted mock model: classification, then extraction.

use agent::Extension;
use agent_llm::testing::{MockReply, TestAgent};
use serde_json::json;

const CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/agent.yaml");

#[tokio::test]
async fn bugs_become_tickets_with_a_fixed_reply() {
    let mut t = TestAgent::<Extension>::from_config_file(CONFIG)
        .mock([
            MockReply::json(json!({"label": "bug"})),
            MockReply::json(json!({"title": "Checkout button does nothing", "priority": 1, "component": "checkout"})),
        ])
        .start()
        .await;
    let turn = t
        .say("!triage The checkout button does nothing since this morning!")
        .await;
    turn.expect_reply_contains("🐞 Bug — P1 · checkout · Checkout button does nothing");
    assert_eq!(
        turn.requests[0].model.as_deref(),
        Some("claude-haiku-5-5"),
        "cheap model"
    );
    assert!(
        turn.requests[0].output_schema.is_some(),
        "structured output"
    );
    t.stop().await;
}

#[tokio::test]
async fn billing_gets_the_billing_template() {
    let mut t = TestAgent::<Extension>::from_config_file(CONFIG)
        .mock([MockReply::json(json!({"label": "billing"}))])
        .start()
        .await;
    t.say("!triage I was charged twice")
        .await
        .expect_reply_contains("💳 Billing");
    t.stop().await;
}
