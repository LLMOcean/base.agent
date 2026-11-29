#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The agent with a scripted mock model (never the real one in `cargo test`).

use agent::Extension;
use agent_llm::testing::{MockReply, TestAgent};
use agent_llm::{LlmAgentConfig, Part};
use serde_json::json;

#[tokio::test]
async fn counts_words_with_the_tool() {
    let mut t = TestAgent::<Extension>::new(LlmAgentConfig::default())
        .mock([
            MockReply::tool("word_count", json!({"text": "one two three"})),
            MockReply::text("That's 3 words."),
        ])
        .start()
        .await;
    let turn = t.say("How many words are in 'one two three'?").await;
    turn.expect_tool("word_count")
        .expect_reply_contains("3 words");
    // The tool's result went back to the model.
    let result = turn.requests[1].messages.last().unwrap().parts[0].clone();
    assert!(matches!(result, Part::ToolResult { content, .. } if content == "3"));
    t.stop().await;
}
