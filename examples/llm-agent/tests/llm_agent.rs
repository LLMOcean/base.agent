#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The example LLM agent against a mock Claude API and the real MCP demo server: streaming via
//! edits, the tool loop (echo + tool results), history, tasks, refusals, errors, retries.

mod common;

use std::sync::Arc;
use std::time::Duration;

use agent_core::prelude::*;
use agent_llm::{LlmConfig, REFUSAL_TEXT, ToolContext};
use agent_mcp::{McpConfig, McpServerConfig, McpTools};
use agent_runtime::Settings;
use channel_cli::{MemoryChannel, MemoryHandle};
use common::*;
use llm_agent::{LlmAgent, LlmAgentConfig};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const ALICE: &str = "@alice:x";

fn demo_server() -> McpConfig {
    McpConfig {
        servers: vec![McpServerConfig {
            name: "demo".into(),
            command: Some(env!("CARGO_BIN_EXE_mcp-demo-server").into()),
            ..McpServerConfig::default()
        }],
    }
}

fn config(mock: &MockServer) -> LlmAgentConfig {
    LlmAgentConfig {
        llm: LlmConfig {
            api_key: Some("test-key".into()),
            base_url: Some(mock.base_url.clone()),
            stream_edit_interval_ms: 0, // edit on every delta so the test sees streaming
            max_retries: 2,
            ..LlmConfig::default()
        },
        mcp: demo_server(),
    }
}

struct Harness {
    channel: Arc<MemoryChannel>,
    h: MemoryHandle,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn start_agent(cfg: LlmAgentConfig, edits: bool) -> Harness {
    let mut caps = Capabilities::plain();
    caps.edits = edits;
    caps.markdown = true;
    let (channel, h) = MemoryChannel::with_capabilities("mem", caps);
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel.clone()];
    let identity = AgentIdentity {
        id: "llm-agent".into(),
        name: "Helper".into(),
        user_ids: vec!["@helper:x".into()],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<LlmAgent>(identity, cfg, channels, Settings::default(), token)
            .await
            .unwrap();
    });
    Harness {
        channel,
        h,
        stop,
        task,
    }
}

fn dm(id: &str, text: &str) -> Envelope {
    let sender = Sender {
        id: ALICE.into(),
        display_name: Some("Alice".into()),
        is_bot: false,
    };
    Envelope::new(id, "mem", "dm-alice", sender, Content::text(text)).direct(true)
}

impl Harness {
    async fn next(&mut self) -> Outgoing {
        tokio::time::timeout(Duration::from_secs(15), self.h.recv())
            .await
            .expect("timed out")
            .expect("closed")
    }

    /// Wait until the streamed message's latest content equals `expected`.
    async fn wait_final(&self, expected: &str) -> Vec<String> {
        for _ in 0..300 {
            let edits = self.channel.edits();
            if edits
                .last()
                .is_some_and(|(_, o)| o.content.text == expected)
            {
                return edits.into_iter().map(|(_, o)| o.content.text).collect();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "final edit {expected:?} not seen; edits: {:?}",
            self.channel.edits()
        );
    }

    async fn stop(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}

#[tokio::test]
async fn mcp_demo_server_tools_work() {
    let mcp = McpTools::connect(&demo_server()).await.unwrap();
    let tools = mcp.tools();
    let mut names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    names.sort_unstable();
    assert_eq!(names, ["demo__lookup_order", "demo__roll_dice"]);
    let lookup = tools
        .iter()
        .find(|t| t.name() == "demo__lookup_order")
        .unwrap();
    assert_eq!(lookup.input_schema()["required"], json!(["order_id"]));
    let out = lookup
        .call(json!({"order_id": "4711"}), &ToolContext::detached())
        .await;
    assert!(!out.is_error && out.text.contains("shipped"), "{out:?}");
    let missing = lookup
        .call(json!({"order_id": "999"}), &ToolContext::detached())
        .await;
    assert!(missing.is_error, "{missing:?}");
}

#[tokio::test]
async fn streams_answer_using_an_mcp_tool_and_remembers_it() {
    let mock = MockServer::anthropic(vec![
        // 1st request: say something, then call the MCP tool (input split across deltas).
        response(
            vec![
                thinking(0),
                text(1, &["Let me ", "look that up."]),
                tool_use(
                    2,
                    "toolu_1",
                    "demo__lookup_order",
                    &["{\"order", "_id\": \"4711\"}"],
                ),
            ],
            "tool_use",
        ),
        // 2nd request (with the tool result): the answer.
        answer(&["Order 4711 ", "has shipped ", "with DHL."]),
        // 3rd request (next message): uses the conversation history.
        answer(&["You're welcome!"]),
    ])
    .await;
    let mut t = start_agent(config(&mock), true);

    t.h.inject(dm("m1", "Where is my order 4711?")).await;
    let first = t.next().await; // the streamed message is sent once, then edited
    assert_eq!(first.content.text, "Let me ");
    let full = "Let me look that up.\n\nOrder 4711 has shipped with DHL.";
    let edits = t.wait_final(full).await;
    assert!(
        edits
            .iter()
            .any(|e| e.contains("🔧 using demo__lookup_order")),
        "tool status shown while the tool runs: {edits:?}"
    );
    assert!(
        edits.len() >= 4,
        "answer streamed in several edits: {edits:?}"
    );

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    // Request shape: headers, model, streaming, effort, fallbacks, caching, tools.
    let r0 = &reqs[0];
    assert_eq!(r0.headers["x-api-key"], "test-key");
    assert_eq!(r0.headers["anthropic-version"], "2026-10-21");
    assert_eq!(
        r0.headers["anthropic-beta"],
        "server-side-fallback-2026-07-01"
    );
    let b0 = &r0.body;
    assert_eq!(b0["model"], "claude-opus-5-5");
    assert_eq!(b0["stream"], true);
    assert_eq!(b0["output_config"], json!({"effort": "medium"}));
    assert_eq!(b0["fallbacks"], "default");
    assert_eq!(b0["cache_control"], json!({"type": "ephemeral"}));
    assert!(b0.get("thinking").is_none() && b0.get("temperature").is_none());
    assert!(
        b0["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("You are Helper")
    );
    let tool_names: Vec<&str> = b0["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tool_names,
        ["demo__lookup_order", "demo__roll_dice"],
        "sorted, stable"
    );
    assert!(
        b0["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["eager_input_streaming"] == true)
    );
    assert_eq!(
        b0["messages"],
        json!([{"role": "user", "content": "Where is my order 4711?"}])
    );

    // Tool loop: assistant content echoed unchanged (thinking + signature), one tool_result.
    let m1 = reqs[1].body["messages"].as_array().unwrap();
    assert_eq!(m1.len(), 3);
    assert_eq!(
        m1[0], b0["messages"][0],
        "append-only: earlier turns unchanged"
    );
    assert_eq!(m1[1]["role"], "assistant");
    let echoed = m1[1]["content"].as_array().unwrap();
    assert_eq!(
        echoed[0],
        json!({"type": "thinking", "thinking": "", "signature": "sig-0"})
    );
    assert_eq!(
        echoed[1],
        json!({"type": "text", "text": "Let me look that up."})
    );
    assert_eq!(echoed[2]["input"], json!({"order_id": "4711"}));
    let result = &m1[2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_1");
    assert_eq!(result["is_error"], false);
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("\"status\":\"shipped\""),
        "real MCP result"
    );

    // Next message: the streamed answer is in the history.
    t.h.inject(dm("m2", "thanks!")).await;
    // A one-delta answer is a single new message (nothing to edit afterwards).
    assert_eq!(t.next().await.content.text, "You're welcome!");
    let m2 = mock.requests()[2].body["messages"].clone();
    assert_eq!(
        m2,
        json!([
            {"role": "user", "content": "Where is my order 4711?"},
            {"role": "assistant", "content": full},
            {"role": "user", "content": "thanks!"},
        ])
    );
    t.stop().await;
}

#[tokio::test]
async fn invalid_tool_input_goes_back_as_an_error_result() {
    let mock = MockServer::anthropic(vec![
        response(
            vec![tool_use(
                0,
                "toolu_x",
                "demo__lookup_order",
                &["{\"order_id\": 47"],
            )],
            "tool_use",
        ),
        response(
            vec![tool_use(
                0,
                "toolu_y",
                "demo__lookup_order",
                &["{\"order_id\": 4711}"],
            )],
            "tool_use",
        ),
        answer(&["Fixed it."]),
    ])
    .await;
    let mut t = start_agent(config(&mock), false);
    t.h.inject(dm("m1", "order 4711?")).await;
    assert_eq!(t.next().await.content.text, "Fixed it.");
    let reqs = mock.requests();
    let invalid = &reqs[1].body["messages"][2]["content"][0];
    assert_eq!(invalid["is_error"], true);
    assert!(
        invalid["content"]
            .as_str()
            .unwrap()
            .contains("INVALID_JSON")
    );
    let wrong_type = &reqs[2].body["messages"][4]["content"][0];
    assert_eq!(wrong_type["is_error"], true);
    assert!(
        wrong_type["content"]
            .as_str()
            .unwrap()
            .contains("must be of type string"),
        "validated before calling"
    );
    t.stop().await;
}

#[tokio::test]
async fn refusal_and_truncation_never_run_tools() {
    let mock = MockServer::anthropic(vec![
        response(
            vec![
                text(0, &["partial secret"]),
                tool_use(
                    1,
                    "toolu_r",
                    "demo__lookup_order",
                    &["{\"order_id\":\"4711\"}"],
                ),
            ],
            "refusal",
        ),
        response(
            vec![
                text(0, &["long answer"]),
                tool_use(1, "toolu_m", "demo__lookup_order", &["{\"order_id\":\"47"]),
            ],
            "max_tokens",
        ),
    ])
    .await;
    let mut t = start_agent(config(&mock), false);
    t.h.inject(dm("m1", "something")).await;
    assert_eq!(
        t.next().await.content.text,
        REFUSAL_TEXT,
        "partial output discarded"
    );
    t.h.inject(dm("m2", "something long")).await;
    assert_eq!(
        t.next().await.content.text,
        "long answer\n\n_(response truncated)_"
    );
    assert_eq!(mock.requests().len(), 2, "no tool round trips");
    t.stop().await;
}

#[tokio::test]
async fn retries_overload_and_reports_hard_errors() {
    let overloaded =
        json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}});
    let bad = json!({"type":"error","error":{"type":"invalid_request_error","message":"bad"}});
    let mock = MockServer::anthropic(vec![
        Scripted::Error(529, overloaded),
        answer(&["Worked on retry."]),
        Scripted::Error(400, bad),
    ])
    .await;
    let mut t = start_agent(config(&mock), false);
    t.h.inject(dm("m1", "hi")).await;
    assert_eq!(t.next().await.content.text, "Worked on retry.");
    t.h.inject(dm("m2", "again")).await;
    assert_eq!(
        t.next().await.content.text,
        "Sorry, I couldn't answer that right now."
    );
    assert_eq!(mock.requests().len(), 3, "400 is not retried");
    t.stop().await;
}

#[tokio::test]
async fn answers_chat_tasks_from_other_agents() {
    let mock = MockServer::anthropic(vec![answer(&["42."])]).await;
    let mut t = start_agent(config(&mock), true);
    let task = AgentMessage::Task(TaskRequest {
        task_id: "t1".into(),
        skill: "chat".into(),
        input: json!({"text": "What is 6 x 7?"}),
    });
    let peer = Sender {
        id: "@peer:x".into(),
        display_name: None,
        is_bot: true,
    };
    t.h.inject(Envelope::new("1", "mem", "dm-peer", peer, task.to_content()).direct(true))
        .await;
    let out = t.next().await;
    let Some(AgentMessage::TaskStatus(status)) = AgentMessage::from_content(&out.content) else {
        panic!("expected a task status, got {:?}", out.content.text)
    };
    assert_eq!(status.state, TaskState::Completed);
    assert_eq!(status.text(), Some("42."));
    assert!(
        t.channel.edits().is_empty(),
        "tasks are answered in one message, not streamed"
    );
    assert_eq!(
        mock.requests()[0].body["messages"],
        json!([{"role": "user", "content": "What is 6 x 7?"}])
    );
    t.stop().await;
}

/// Messages API access is required here; the value is only read in this test.
#[allow(dead_code)]
fn _unused(_: Value) {}

#[tokio::test]
async fn openai_compatible_provider_streams_and_runs_the_mcp_tool() {
    use agent_llm::ProviderKind;
    use agent_llm::testing::openai;

    let mock = MockServer::openai(vec![
        openai::response(
            vec![
                openai::text(&["Checking."]),
                openai::tool_call(
                    0,
                    "call_1",
                    "demo__lookup_order",
                    &["{\"order_id\"", ": \"4711\"}"],
                ),
            ],
            "tool_calls",
        ),
        openai::answer(&["Order 4711 ", "has shipped."]),
    ])
    .await;
    let mut cfg = config(&mock);
    cfg.llm.provider = ProviderKind::Openai;
    cfg.llm.model = "llama-test".into();
    let mut t = start_agent(cfg, true);

    t.h.inject(dm("m1", "Where is order 4711?")).await;
    assert_eq!(t.next().await.content.text, "Checking.");
    t.wait_final("Checking.\n\nOrder 4711 has shipped.").await;

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].headers["authorization"], "Bearer test-key");
    let b0 = &reqs[0].body;
    assert_eq!(b0["model"], "llama-test");
    assert_eq!(b0["stream"], true);
    assert!(
        b0["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("You are Helper")
    );
    assert_eq!(b0["messages"][0]["role"], "system");
    assert_eq!(b0["tools"][0]["type"], "function");
    assert!(b0.get("output_config").is_none() && b0.get("fallbacks").is_none());
    let m1 = reqs[1].body["messages"].as_array().unwrap();
    assert_eq!(m1[2]["role"], "assistant");
    assert_eq!(m1[2]["content"], "Checking.");
    assert_eq!(
        m1[2]["tool_calls"][0]["function"]["arguments"],
        "{\"order_id\":\"4711\"}"
    );
    assert_eq!(m1[3]["role"], "tool");
    assert_eq!(m1[3]["tool_call_id"], "call_1");
    assert!(
        m1[3]["content"].as_str().unwrap().contains("shipped"),
        "real MCP result"
    );
    t.stop().await;
}
