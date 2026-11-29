#![allow(clippy::unwrap_used, clippy::expect_used)]

//! LLM agents answering system events (schedules, webhooks) and setting reminders.

use agent_llm::testing::{MockReply, TestAgent};
use agent_llm::{LlmAgentConfig, NoExtension};
use serde_json::json;

#[tokio::test]
async fn events_are_answered_with_their_prompt_and_payload() {
    let config: LlmAgentConfig = serde_json::from_value(json!({
        "events": {"digest": "Write the morning digest. Data: {payload}"}
    }))
    .unwrap();
    let mut t = TestAgent::<NoExtension>::new(config)
        .mock([MockReply::text("Good morning! 3 open tickets.")])
        .start()
        .await;
    let turn = t.event("digest", json!({"open_tickets": 3})).await;
    turn.expect_reply_contains("3 open tickets")
        .expect_no_tools();
    let request = &turn.requests[0];
    assert_eq!(request.messages.len(), 1, "no chat history for events");
    assert_eq!(
        request.messages[0].text(),
        r#"Write the morning digest. Data: {"open_tickets":3}"#
    );
    t.stop().await;
}

#[tokio::test]
async fn the_model_sets_a_reminder_that_fires_later() {
    let mut t = TestAgent::<NoExtension>::new(LlmAgentConfig::default())
        .reminders()
        .mock([
            MockReply::tool("set_reminder", json!({"in": "1s", "text": "stretch"})),
            MockReply::text("I'll remind you in a second."),
        ])
        .start()
        .await;
    let turn = t.say("remind me to stretch in a second").await;
    turn.expect_tool("set_reminder")
        .expect_reply_contains("remind you");
    assert_eq!(
        t.next_message().await,
        "⏰ Reminder for @user:test: stretch"
    );
    t.stop().await;
}
