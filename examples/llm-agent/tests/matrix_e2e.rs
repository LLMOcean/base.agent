#![recursion_limit = "256"]
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The LLM agent on real Matrix (dev stack), with a mock Claude API and the real MCP demo
//! server: alice sees one encrypted message that is edited until it holds the full answer.
//!
//! ```bash
//! ./deploy/dev.sh up
//! cargo test -p llm-agent --test matrix_e2e -- --ignored --nocapture
//! ```

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_core::prelude::*;
use agent_llm::LlmConfig;
use agent_mcp::{McpConfig, McpServerConfig};
use agent_runtime::Settings;
use channel_matrix::{MatrixChannel, MatrixConfig};
use common::*;
use llm_agent::{LlmAgent, LlmAgentConfig};
use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::OwnedUserId;
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::room::message::{
    MessageType, OriginalSyncRoomMessageEvent, Relation, RoomMessageEventContent,
};

const AGENT: &str = "@e2e-llm:localhost";

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}

fn body(msgtype: &MessageType) -> Option<String> {
    match msgtype {
        MessageType::Text(t) => Some(t.body.clone()),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn llm_reply_streams_into_matrix_via_edits() {
    let homeserver = env("E2E_HOMESERVER", "http://localhost:8018");
    let mock = MockServer::anthropic(vec![
        response(
            vec![
                thinking(0),
                text(1, &["Checking."]),
                tool_use(
                    2,
                    "toolu_1",
                    "demo__lookup_order",
                    &["{\"order_id\": \"4711\"}"],
                ),
            ],
            "tool_use",
        ),
        answer(&["Order 4711 ", "has shipped ", "with DHL."]),
    ])
    .await;

    let run = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let store = std::env::temp_dir().join(format!("base-agent-e2e-llm-{run}"));
    let matrix = MatrixChannel::new(MatrixConfig {
        enabled: true,
        homeserver: homeserver.clone(),
        user: AGENT.into(),
        password: Some(env("E2E_LLM_PASSWORD", "e2e-llm-dev-password")),
        device_name: "base-agent-e2e".into(),
        store_path: store.clone(),
        store_passphrase: Some("e2e".into()),
        invite_allowlist: vec!["*:localhost".into()],
        ..MatrixConfig::default()
    })
    .unwrap();
    let cfg = LlmAgentConfig {
        llm: LlmConfig {
            api_key: Some("test-key".into()),
            base_url: Some(mock.base_url.clone()),
            stream_edit_interval_ms: 300,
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
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![Arc::new(matrix)];
    let identity = AgentIdentity {
        id: "e2e-llm".into(),
        name: "Helper".into(),
        user_ids: vec![],
    };
    // Returns once the agent is ready: messages sent earlier would be (correctly) ignored.
    let running = agent_runtime::testing::start_ready::<LlmAgent>(
        identity,
        cfg,
        channels,
        Settings::default(),
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    let stop = running.stop.clone();
    let agent = tokio::spawn(async move { running.task.await.unwrap().unwrap() });

    // Alice: tracks the latest content of the agent's message (original or m.replace).
    let alice = matrix_sdk::Client::builder()
        .homeserver_url(&homeserver)
        .build()
        .await
        .unwrap();
    alice
        .matrix_auth()
        .login_username("alice", &env("E2E_ALICE_PASSWORD", "alice-dev-password"))
        .send()
        .await
        .unwrap();
    alice.sync_once(SyncSettings::default()).await.unwrap();
    let agent_id: OwnedUserId = AGENT.parse().unwrap();
    let latest: Arc<Mutex<(Option<String>, usize)>> = Arc::default();
    let (seen, sender) = (latest.clone(), agent_id.clone());
    alice.add_event_handler(move |ev: OriginalSyncRoomMessageEvent| {
        let (seen, sender) = (seen.clone(), sender.clone());
        async move {
            if ev.sender != sender {
                return;
            }
            let text = match &ev.content.relates_to {
                Some(Relation::Replacement(r)) => body(&r.new_content.msgtype),
                _ => body(&ev.content.msgtype),
            };
            if let Some(text) = text {
                let mut s = seen.lock().unwrap();
                s.0 = Some(text);
                s.1 += 1;
            }
        }
    });
    let syncer = alice.clone();
    let alice_sync = tokio::spawn(async move {
        let _ = syncer
            .sync(SyncSettings::default().timeout(Duration::from_secs(5)))
            .await;
    });
    let room = alice.create_dm(&agent_id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Some(m)) = room.get_member(&agent_id).await
                && *m.membership() == MembershipState::Join
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    })
    .await
    .expect("agent did not join");

    room.send(RoomMessageEventContent::text_plain("Where is order 4711?"))
        .await
        .unwrap();
    let expected = "Checking.\n\nOrder 4711 has shipped with DHL.";
    let events = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (text, count) = latest.lock().unwrap().clone();
            if text.as_deref() == Some(expected) {
                return count;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "final answer never shown; last: {:?}",
            latest.lock().unwrap()
        )
    });
    assert!(
        events >= 2,
        "answer arrived as a message plus edits ({events} events)"
    );
    let result = &mock.requests()[1].body["messages"][2]["content"][0];
    assert!(
        result["content"].as_str().unwrap().contains("shipped"),
        "MCP tool ran"
    );
    eprintln!("alice saw the streamed answer in {events} events (message + edits)");

    stop.cancel();
    agent.await.unwrap();
    alice_sync.abort();
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&store);
}
