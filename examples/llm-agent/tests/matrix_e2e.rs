#![recursion_limit = "256"]
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The LLM agent on real Matrix (dev stack), with a mock Claude API and the real MCP demo
//! server: alice sees one encrypted message that is edited until it holds the full answer; and
//! a tool that needs approval runs only after admin reacts ✅ to the agent's request; and one
//! LLM agent delegates to another through a peer-skill tool (an A2A task over Matrix).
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn gated_tool_runs_after_an_admin_reacts_on_matrix() {
    use matrix_sdk::ruma::api::client::room::create_room::v3::Request as CreateRoom;
    use matrix_sdk::ruma::events::reaction::ReactionEventContent;
    use matrix_sdk::ruma::events::relation::Annotation;

    const TOOLS_AGENT: &str = "@e2e-tools:localhost";
    let homeserver = env("E2E_HOMESERVER", "http://localhost:8018");
    let mock = MockServer::anthropic(vec![
        response(
            vec![tool_use(
                0,
                "toolu_1",
                "demo__lookup_order",
                &["{\"order_id\": \"4711\"}"],
            )],
            "tool_use",
        ),
        answer(&["Order 4711 has shipped."]),
    ])
    .await;
    let run = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let store = std::env::temp_dir().join(format!("base-agent-e2e-tools-{run}"));
    let matrix = MatrixChannel::new(MatrixConfig {
        enabled: true,
        homeserver: homeserver.clone(),
        user: TOOLS_AGENT.into(),
        password: Some(env("E2E_TOOLS_PASSWORD", "e2e-tools-dev-password")),
        device_name: "base-agent-e2e".into(),
        store_path: store.clone(),
        store_passphrase: Some("e2e".into()),
        invite_allowlist: vec!["*:localhost".into()],
        ..MatrixConfig::default()
    })
    .unwrap();
    let mut cfg = LlmAgentConfig {
        llm: LlmConfig {
            api_key: Some("test-key".into()),
            base_url: Some(mock.base_url.clone()),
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
    cfg.tools.approval.insert(
        "demo__lookup_order".into(),
        ApprovalRule::approvers(["admin"]),
    );
    let mut settings = Settings::default();
    settings
        .access
        .roles
        .insert("admin".into(), vec!["@admin:localhost".into()]);
    let running = agent_runtime::testing::start_ready::<LlmAgent>(
        AgentIdentity {
            id: "e2e-tools".into(),
            name: "Helper".into(),
            user_ids: vec![],
        },
        cfg,
        vec![Arc::new(matrix) as Arc<dyn ChannelAdapter>],
        settings,
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    let stop = running.stop.clone();
    let agent_task = tokio::spawn(async move { running.task.await.unwrap().unwrap() });

    async fn login(homeserver: &str, user: &str, password: &str) -> matrix_sdk::Client {
        let c = matrix_sdk::Client::builder()
            .homeserver_url(homeserver)
            .build()
            .await
            .unwrap();
        c.matrix_auth()
            .login_username(user, password)
            .send()
            .await
            .unwrap();
        c.sync_once(SyncSettings::default()).await.unwrap();
        c
    }
    let alice = login(
        &homeserver,
        "alice",
        &env("E2E_ALICE_PASSWORD", "alice-dev-password"),
    )
    .await;
    let admin = login(
        &homeserver,
        "admin",
        &env("E2E_ADMIN_PASSWORD", "admin-dev-password"),
    )
    .await;
    let agent_id: OwnedUserId = TOOLS_AGENT.parse().unwrap();
    let admin_id: OwnedUserId = "@admin:localhost".parse().unwrap();
    let (tx, mut agent_msgs) = tokio::sync::mpsc::unbounded_channel();
    let from_agent = agent_id.clone();
    admin.add_event_handler(move |ev: OriginalSyncRoomMessageEvent| {
        let (tx, from_agent) = (tx.clone(), from_agent.clone());
        async move {
            if ev.sender == from_agent
                && let Some(text) = body(&ev.content.msgtype)
            {
                let _ = tx.send((ev.event_id.clone(), text));
            }
        }
    });
    let syncs: Vec<_> = [alice.clone(), admin.clone()]
        .into_iter()
        .map(|c| {
            tokio::spawn(async move {
                let _ = c.sync(SyncSettings::default()).await;
            })
        })
        .collect();
    let mut create = CreateRoom::new();
    create.invite = vec![agent_id.clone(), admin_id.clone()];
    create.name = Some(format!("tools {run}"));
    let room = alice.create_room(create).await.unwrap();
    let room_id = room.room_id().to_owned();
    let admin_room = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(r) = admin.join_room_by_id(&room_id).await {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("admin could not join");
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

    room.send(RoomMessageEventContent::text_plain(
        "!ask Where is order 4711?",
    ))
    .await
    .unwrap();
    type Rx = tokio::sync::mpsc::UnboundedReceiver<(matrix_sdk::ruma::OwnedEventId, String)>;
    async fn next(rx: &mut Rx, pred: fn(&str) -> bool) -> (matrix_sdk::ruma::OwnedEventId, String) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let (id, text) = rx.recv().await.unwrap();
                if pred(&text) {
                    return (id, text);
                }
            }
        })
        .await
        .expect("agent message not seen")
    }
    let (prompt_id, prompt) = next(&mut agent_msgs, |t| t.contains("needs approval")).await;
    assert!(prompt.contains("demo__lookup_order"), "{prompt}");
    assert!(mock.requests().len() == 1, "the tool loop is waiting");
    admin_room
        .send(ReactionEventContent::new(Annotation::new(
            prompt_id,
            "✅".into(),
        )))
        .await
        .unwrap();
    let (_, answer_text) = next(&mut agent_msgs, |t| t.contains("has shipped")).await;
    eprintln!("admin approved by reaction; agent answered: {answer_text}");
    let result = &mock.requests()[1].body["messages"][2]["content"][0];
    assert_eq!(result["is_error"], false);
    assert!(
        result["content"].as_str().unwrap().contains("shipped"),
        "the tool ran"
    );

    stop.cancel();
    agent_task.await.unwrap();
    syncs.iter().for_each(tokio::task::JoinHandle::abort);
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&store);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn llm_agent_delegates_to_a_peer_llm_agent_over_matrix() {
    let homeserver = env("E2E_HOMESERVER", "http://localhost:8018");
    let run = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let registry = format!("#e2e-llm-agents-{run}:localhost");
    let matrix = |user: &str, password: &str| {
        let store = std::env::temp_dir().join(format!("base-agent-{}-{run}", &user[1..9]));
        (
            MatrixConfig {
                enabled: true,
                homeserver: homeserver.clone(),
                user: user.into(),
                password: Some(password.into()),
                device_name: "base-agent-e2e".into(),
                store_path: store.clone(),
                store_passphrase: Some("e2e".into()),
                invite_allowlist: vec!["*:localhost".into()],
                registry_room: Some(registry.clone()),
                create_registry_room: true,
                ..MatrixConfig::default()
            },
            store,
        )
    };
    let llm = |mock: &MockServer| LlmConfig {
        api_key: Some("test-key".into()),
        base_url: Some(mock.base_url.clone()),
        stream_edit_interval_ms: 300,
        ..LlmConfig::default()
    };

    // The worker ("Billing") answers `refund` tasks with its own (mock) model.
    let worker_mock =
        MockServer::anthropic(vec![answer(&["Refund R-1 issued for order 4711."])]).await;
    let mut worker_cfg = LlmAgentConfig {
        llm: llm(&worker_mock),
        ..LlmAgentConfig::default()
    };
    worker_cfg.card.name = Some("Billing".into());
    worker_cfg.skills = vec![agent_llm::SkillConfig {
        id: "refund".into(),
        description: "Refunds an order.".into(),
        prompt: Some("Refund request: {text}".into()),
        ..Default::default()
    }];
    let (worker_matrix, worker_store) = matrix(
        "@e2e-worker:localhost",
        &env("E2E_WORKER_PASSWORD", "e2e-worker-dev-password"),
    );
    let worker = agent_runtime::testing::start_ready::<LlmAgent>(
        AgentIdentity {
            id: "e2e-worker".into(),
            name: "Billing".into(),
            user_ids: vec![],
        },
        worker_cfg,
        vec![Arc::new(MatrixChannel::new(worker_matrix).unwrap()) as Arc<dyn ChannelAdapter>],
        Settings::default(),
        Duration::from_secs(90),
    )
    .await
    .unwrap();

    // The orchestrator offers discovered skills as tools; its model calls the refund skill.
    let orch_mock = MockServer::anthropic(vec![
        response(
            vec![tool_use(
                0,
                "toolu_1",
                "ask_billing__refund",
                &["{\"text\": \"refund order 4711\"}"],
            )],
            "tool_use",
        ),
        answer(&["Done: billing issued refund R-1."]),
    ])
    .await;
    let mut orch_cfg = LlmAgentConfig {
        llm: llm(&orch_mock),
        ..LlmAgentConfig::default()
    };
    orch_cfg.peers.enabled = true;
    let (orch_matrix, orch_store) = matrix(
        "@e2e-orch:localhost",
        &env("E2E_ORCH_PASSWORD", "e2e-orch-dev-password"),
    );
    let orch = agent_runtime::testing::start_ready::<LlmAgent>(
        AgentIdentity {
            id: "e2e-orch".into(),
            name: "Helper".into(),
            user_ids: vec![],
        },
        orch_cfg,
        vec![Arc::new(MatrixChannel::new(orch_matrix).unwrap()) as Arc<dyn ChannelAdapter>],
        Settings::default(),
        Duration::from_secs(90),
    )
    .await
    .unwrap();

    // Alice DMs the orchestrator and watches its (streamed, edited) answer.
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
    let orch_id: OwnedUserId = "@e2e-orch:localhost".parse().unwrap();
    let latest: Arc<Mutex<Option<String>>> = Arc::default();
    let (seen, from) = (latest.clone(), orch_id.clone());
    alice.add_event_handler(move |ev: OriginalSyncRoomMessageEvent| {
        let (seen, from) = (seen.clone(), from.clone());
        async move {
            if ev.sender != from {
                return;
            }
            let text = match &ev.content.relates_to {
                Some(Relation::Replacement(r)) => body(&r.new_content.msgtype),
                _ => body(&ev.content.msgtype),
            };
            if text.is_some() {
                *seen.lock().unwrap() = text;
            }
        }
    });
    let syncer = alice.clone();
    let alice_sync = tokio::spawn(async move {
        let _ = syncer
            .sync(SyncSettings::default().timeout(Duration::from_secs(5)))
            .await;
    });
    let room = alice.create_dm(&orch_id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Some(m)) = room.get_member(&orch_id).await
                && *m.membership() == MembershipState::Join
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    })
    .await
    .expect("orchestrator did not join");

    room.send(RoomMessageEventContent::text_plain(
        "Please refund order 4711.",
    ))
    .await
    .unwrap();
    let expected = "Done: billing issued refund R-1.";
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if latest.lock().unwrap().as_deref() == Some(expected) {
                return;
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

    // The orchestrator's model saw the billing skill as a tool, and its result came back.
    let tools: Vec<String> = orch_mock.requests()[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        tools.contains(&"ask_billing__refund".to_owned()),
        "{tools:?}"
    );
    let result = &orch_mock.requests()[1].body["messages"][2]["content"][0];
    assert_eq!(result["content"], "Refund R-1 issued for order 4711.");
    assert_eq!(result["is_error"], false);
    // The worker's model got the task through its skill prompt.
    assert_eq!(
        worker_mock.requests()[0].body["messages"],
        serde_json::json!([{"role": "user", "content": "Refund request: refund order 4711"}])
    );
    eprintln!("orchestrator delegated the refund to the billing agent over Matrix");

    orch.shutdown().await.unwrap();
    worker.shutdown().await.unwrap();
    alice_sync.abort();
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&orch_store);
    let _ = std::fs::remove_dir_all(&worker_store);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn image_in_an_encrypted_room_reaches_the_model_decrypted() {
    const VISION_AGENT: &str = "@e2e-vision:localhost";
    let homeserver = env("E2E_HOMESERVER", "http://localhost:8018");
    let mock = MockServer::anthropic(vec![answer(&["I see a tiny PNG."])]).await;
    let run = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let store = std::env::temp_dir().join(format!("base-agent-e2e-vision-{run}"));
    let matrix = MatrixChannel::new(MatrixConfig {
        enabled: true,
        homeserver: homeserver.clone(),
        user: VISION_AGENT.into(),
        password: Some(env("E2E_VISION_PASSWORD", "e2e-vision-dev-password")),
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
            ..LlmConfig::default()
        },
        ..LlmAgentConfig::default()
    };
    let running = agent_runtime::testing::start_ready::<LlmAgent>(
        AgentIdentity {
            id: "e2e-vision".into(),
            name: "Helper".into(),
            user_ids: vec![],
        },
        cfg,
        vec![Arc::new(matrix) as Arc<dyn ChannelAdapter>],
        Settings::default(),
        Duration::from_secs(90),
    )
    .await
    .unwrap();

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
    let agent_id: OwnedUserId = VISION_AGENT.parse().unwrap();
    let latest: Arc<Mutex<Option<String>>> = Arc::default();
    let (seen, from) = (latest.clone(), agent_id.clone());
    alice.add_event_handler(move |ev: OriginalSyncRoomMessageEvent| {
        let (seen, from) = (seen.clone(), from.clone());
        async move {
            if ev.sender == from
                && let Some(text) = match &ev.content.relates_to {
                    Some(Relation::Replacement(r)) => body(&r.new_content.msgtype),
                    _ => body(&ev.content.msgtype),
                }
            {
                *seen.lock().unwrap() = Some(text);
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
    assert!(
        room.latest_encryption_state().await.unwrap().is_encrypted(),
        "DMs are encrypted"
    );

    let png = vec![0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 42];
    room.send_attachment(
        "pixel.png",
        &mime::IMAGE_PNG,
        png.clone(),
        matrix_sdk::attachment::AttachmentConfig::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if latest.lock().unwrap().as_deref() == Some("I see a tiny PNG.") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no answer; last: {:?}", latest.lock().unwrap()));

    use base64::Engine;
    let blocks = mock.requests()[0].body["messages"][0]["content"].clone();
    let image = blocks
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "image")
        .cloned()
        .expect("an image block");
    assert_eq!(image["source"]["media_type"], "image/png");
    assert_eq!(
        image["source"]["data"],
        base64::engine::general_purpose::STANDARD.encode(&png),
        "the agent decrypted the encrypted media"
    );
    eprintln!("encrypted image reached the model");

    running.shutdown().await.unwrap();
    alice_sync.abort();
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&store);
}
