#![recursion_limit = "256"]
#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers may panic

//! End-to-end test against the local dev homeserver. Run with:
//!
//! ```bash
//! ./deploy/dev.sh up
//! cargo test -p agent-runtime --test matrix_e2e -- --ignored --nocapture
//! ```
//!
//! Checks, in an **encrypted** DM created by `@alice:localhost`:
//! 1. the agent auto-joins on invite and replies (alice decrypts the reply);
//! 2. after an agent restart it still decrypts and replies (crypto store persisted);
//! 3. no message plaintext appears anywhere in the agent's on-disk store;
//! 4. after the store is wiped, the agent starts over with a new device and replies again.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_core::prelude::*;
use agent_runtime::Settings;
use channel_matrix::{MatrixChannel, MatrixConfig};
use matrix_sdk::config::SyncSettings;
use matrix_sdk::deserialized_responses::EncryptionInfo;
use matrix_sdk::ruma::OwnedUserId;
use matrix_sdk::ruma::events::room::message::{
    MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}

fn homeserver() -> String {
    env("E2E_HOMESERVER", "http://localhost:8018")
}

/// The framework's own e2e accounts (created by dev.sh), separate from any running dev agent.
const BOT: &str = "@e2e-agent:localhost";
/// Accounts of the two-agent test. Every test uses its own accounts: tests run in parallel and
/// an agent deletes its own account's old devices, so sharing an account breaks the other test.
const ASKER: &str = "@e2e-asker:localhost";
const PEER: &str = "@e2e-peer:localhost";
/// The dev agent account the smoke test talks to (`./deploy/dev.sh up-all`).
const DEV_AGENT: &str = "@echo-agent:localhost";

struct Echo;
#[derive(Default, Deserialize)]
struct NoConfig {}

struct EchoHandler;
#[async_trait]
impl Handler for EchoHandler {
    async fn handle(&self, _ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        Ok(Reply::text(format!("echo: {}", msg.content.text)))
    }
}

#[async_trait]
impl Agent for Echo {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(Echo)
    }
    fn card(&self) -> AgentCard {
        AgentCard {
            name: "e2e".into(),
            description: String::new(),
            version: "0".into(),
            skills: vec![],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.mention(EchoHandler);
    }
}

fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{nanos:x}")
}

fn bot_config(store: &Path) -> MatrixConfig {
    MatrixConfig {
        enabled: true,
        homeserver: homeserver(),
        user: BOT.into(),
        password: Some(env("E2E_BOT_PASSWORD", "e2e-agent-dev-password")),
        // Own name so cleanup of old devices never touches the dev agent's device.
        device_name: "base-agent-e2e".into(),
        store_path: store.to_path_buf(),
        store_passphrase: Some("e2e-store-passphrase".into()),
        invite_allowlist: vec!["*:localhost".into()],
        ..MatrixConfig::default()
    }
}

/// Start the agent in-process; returns its shutdown token and task.
async fn start_agent(store: &Path) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let channel = MatrixChannel::new(bot_config(store)).unwrap();
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![Arc::new(channel)];
    let identity = AgentIdentity {
        id: "e2e".into(),
        name: "e2e".into(),
        user_ids: vec![],
    };
    let running = agent_runtime::testing::start_ready::<Echo>(
        identity,
        NoConfig {},
        channels,
        Settings::default(),
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    let task = tokio::spawn(async move { running.task.await.unwrap().unwrap() });
    (running.stop, task)
}

/// Bytes of every file under `dir`.
fn read_all(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(read_all(&path));
        } else {
            // SQLite may remove its -wal/-shm files while we scan; skip vanished files.
            match std::fs::read(&path) {
                Ok(bytes) => out.push((path.clone(), bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => panic!("reading {}: {e}", path.display()),
            }
        }
    }
    out
}

fn assert_no_plaintext(store: &Path, needles: &[&str]) {
    let files = read_all(store);
    assert!(!files.is_empty(), "crypto store is empty");
    for (path, bytes) in &files {
        for needle in needles {
            let found = bytes.windows(needle.len()).any(|w| w == needle.as_bytes());
            assert!(!found, "plaintext {needle:?} found in {}", path.display());
        }
    }
    eprintln!("store check ok: {} files, no plaintext", files.len());
}

type Inbox = mpsc::UnboundedReceiver<(String, bool)>;

/// Wait for `expected`; returns the other agent messages received before it.
async fn expect_reply(inbox: &mut Inbox, expected: &str) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut others = Vec::new();
    loop {
        let (body, encrypted) = tokio::time::timeout_at(deadline, inbox.recv())
            .await
            .unwrap_or_else(|_| panic!("no reply {expected:?} within 30s"))
            .expect("alice sync stopped");
        if body == expected {
            assert!(encrypted, "reply was not encrypted");
            return others;
        }
        others.push(body);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn encrypted_dm_roundtrip_survives_restart_without_plaintext_on_disk() {
    let _ = tracing_subscriber_init();
    let run = unique();
    let store = std::env::temp_dir().join(format!("base-agent-e2e-{run}"));

    // Agent, first run.
    let (stop, task) = start_agent(&store).await;

    // Alice: in-memory client, creates an encrypted DM with the agent.
    let alice = matrix_sdk::Client::builder()
        .homeserver_url(homeserver())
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

    let bot: OwnedUserId = BOT.parse().unwrap();
    let (tx, mut inbox) = mpsc::unbounded_channel();
    let bot_id = bot.clone();
    alice.add_event_handler(
        move |ev: OriginalSyncRoomMessageEvent, enc: Option<EncryptionInfo>| {
            let tx = tx.clone();
            let bot = bot_id.clone();
            async move {
                if ev.sender == bot
                    && let MessageType::Text(t) = &ev.content.msgtype
                {
                    let _ = tx.send((t.body.clone(), enc.is_some()));
                }
            }
        },
    );
    let syncer = alice.clone();
    let alice_sync = tokio::spawn(async move {
        let _ = syncer
            .sync(SyncSettings::default().timeout(Duration::from_secs(5)))
            .await;
    });

    let room = alice.create_dm(&bot).await.unwrap();
    assert!(
        room.latest_encryption_state().await.unwrap().is_encrypted(),
        "DM is not encrypted"
    );

    // Wait for the agent to auto-join.
    let joined = async {
        loop {
            if let Ok(Some(m)) = room.get_member(&bot).await
                && *m.membership() == matrix_sdk::ruma::events::room::member::MembershipState::Join
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), joined)
        .await
        .expect("agent did not join the DM");

    let secret1 = format!("secret-one-{run}");
    room.send(RoomMessageEventContent::text_plain(&secret1))
        .await
        .unwrap();
    expect_reply(&mut inbox, &format!("echo: {secret1}")).await;
    eprintln!("first reply ok");

    // Restart the agent with the same store and device.
    stop.cancel();
    task.await.unwrap();
    assert_no_plaintext(&store, &[&secret1]);

    let (stop, task) = start_agent(&store).await; // returns once the agent is ready

    let secret2 = format!("secret-two-{run}");
    room.send(RoomMessageEventContent::text_plain(&secret2))
        .await
        .unwrap();
    let before = expect_reply(&mut inbox, &format!("echo: {secret2}")).await;
    assert!(
        before.is_empty(),
        "agent re-handled old messages after restart: {before:?}"
    );
    eprintln!("reply after restart ok, no replays");

    stop.cancel();
    task.await.unwrap();
    assert_no_plaintext(&store, &[&secret1, &secret2]);

    // Wipe the store: the agent must start over with a new device and work again.
    let first_device = std::fs::read_to_string(store.join("device_id")).unwrap();
    std::fs::remove_dir_all(&store).unwrap();
    let (stop, task) = start_agent(&store).await;
    // Alice's client must learn about the new device before it sends, or it encrypts for the
    // old device only (a real client catches up on its next sync; here we wait for that).
    let new_device = std::fs::read_to_string(store.join("device_id")).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(devices) = alice.encryption().get_user_devices(&bot).await
                && devices
                    .devices()
                    .any(|d| d.device_id().as_str() == new_device.trim())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    })
    .await
    .expect("alice never saw the agent's new device");
    let secret3 = format!("secret-three-{run}");
    room.send(RoomMessageEventContent::text_plain(&secret3))
        .await
        .unwrap();
    expect_reply(&mut inbox, &format!("echo: {secret3}")).await;
    assert_ne!(
        first_device, new_device,
        "a new store must get a new device"
    );
    eprintln!("reply after store wipe ok (device {first_device} -> {new_device})");
    stop.cancel();
    task.await.unwrap();
    assert_no_plaintext(&store, &[&secret1, &secret2, &secret3]);

    alice_sync.abort();
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&store);
}

/// Smoke test against an agent that is already running (e.g. the `agent` compose service):
/// alice DMs it and expects the echo. `./deploy/dev.sh up-all`, then:
/// `cargo test -p agent-runtime --test matrix_e2e running_agent -- --ignored`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a running agent: ./deploy/dev.sh up-all"]
async fn running_agent_replies_in_encrypted_dm() {
    let alice = matrix_sdk::Client::builder()
        .homeserver_url(homeserver())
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
    let bot: OwnedUserId = DEV_AGENT.parse().unwrap();
    let (tx, mut inbox) = mpsc::unbounded_channel();
    let bot_id = bot.clone();
    alice.add_event_handler(
        move |ev: OriginalSyncRoomMessageEvent, enc: Option<EncryptionInfo>| {
            let tx = tx.clone();
            let bot = bot_id.clone();
            async move {
                if ev.sender == bot
                    && let MessageType::Text(t) = &ev.content.msgtype
                {
                    let _ = tx.send((t.body.clone(), enc.is_some()));
                }
            }
        },
    );
    let syncer = alice.clone();
    let alice_sync = tokio::spawn(async move {
        let _ = syncer
            .sync(SyncSettings::default().timeout(Duration::from_secs(5)))
            .await;
    });
    let room = alice.create_dm(&bot).await.unwrap();
    let joined = async {
        loop {
            if let Ok(Some(m)) = room.get_member(&bot).await
                && *m.membership() == matrix_sdk::ruma::events::room::member::MembershipState::Join
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), joined)
        .await
        .expect("agent did not join the DM");
    let text = format!("smoke-{}", unique());
    room.send(RoomMessageEventContent::text_plain(&text))
        .await
        .unwrap();
    expect_reply(&mut inbox, &text).await;
    eprintln!("running agent replied (encrypted)");
    alice_sync.abort();
    let _ = room.leave().await;
}

fn tracing_subscriber_init() -> Option<()> {
    // Logs only with RUST_LOG set, e.g. RUST_LOG=info,matrix_sdk=warn
    std::env::var("RUST_LOG").ok()?;
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init()
        .ok()
}

// ---------------------------------------------------------------------------------------------
// Two agents: discovery through a registry room and a task over an encrypted DM.

/// Offers the `reverse` skill.
struct Reverser;
struct ReverseTask;
#[async_trait]
impl Handler for ReverseTask {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let input = ctx
            .task
            .as_ref()
            .map(|t| t.input.clone())
            .unwrap_or_default();
        let text = input["text"].as_str().unwrap_or_default();
        Ok(Reply::text(text.chars().rev().collect::<String>()))
    }
}
#[async_trait]
impl Agent for Reverser {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(Reverser)
    }
    fn card(&self) -> AgentCard {
        AgentCard {
            name: "Reverser".into(),
            description: "e2e peer".into(),
            version: "0".into(),
            skills: vec![Skill::new("reverse", "Reverse", "Reverses text")],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.task("reverse", ReverseTask);
    }
}

/// `!ask <text>`: finds a peer with `reverse` and asks it.
struct Asker;
struct AskCommand;
#[async_trait]
impl Handler for AskCommand {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let text = ctx
            .command
            .as_ref()
            .map(|c| c.args.clone())
            .unwrap_or_default();
        let Some(peer) = ctx.find_peer("reverse").await? else {
            return Ok(Reply::text("no peer offers reverse"));
        };
        let status = ctx
            .request(
                &peer.user_id,
                "reverse",
                serde_json::json!({ "text": text }),
                Duration::from_secs(60),
            )
            .await?;
        Ok(Reply::text(format!(
            "reversed: {}",
            status.text().unwrap_or("<no text>")
        )))
    }
}
#[async_trait]
impl Agent for Asker {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(Asker)
    }
    fn card(&self) -> AgentCard {
        AgentCard {
            name: "Asker".into(),
            description: "e2e requester".into(),
            version: "0".into(),
            skills: vec![],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.command("ask", AskCommand);
    }
}

fn agent_config(user: &str, password: &str, store: &Path, registry: &str) -> MatrixConfig {
    MatrixConfig {
        enabled: true,
        homeserver: homeserver(),
        user: user.into(),
        password: Some(password.into()),
        device_name: "base-agent-e2e".into(),
        store_path: store.to_path_buf(),
        store_passphrase: Some("e2e-store-passphrase".into()),
        invite_allowlist: vec!["*:localhost".into()],
        registry_room: Some(registry.into()),
        create_registry_room: true,
        ..MatrixConfig::default()
    }
}

async fn spawn<A: Agent<Config = NoConfig>>(
    config: MatrixConfig,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let channels: Vec<Arc<dyn ChannelAdapter>> =
        vec![Arc::new(MatrixChannel::new(config).unwrap())];
    let identity = AgentIdentity {
        id: "e2e".into(),
        name: "e2e".into(),
        user_ids: vec![],
    };
    let running = agent_runtime::testing::start_ready::<A>(
        identity,
        NoConfig {},
        channels,
        Settings::default(),
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    let task = tokio::spawn(async move { running.task.await.unwrap().unwrap() });
    (running.stop, task)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn two_agents_discover_each_other_and_exchange_a_task() {
    let _ = tracing_subscriber_init();
    let run = unique();
    let registry = format!("#e2e-agents-{run}:localhost");
    let tmp = std::env::temp_dir();
    let (peer_store, asker_store) = (
        tmp.join(format!("base-agent-e2e-peer-{run}")),
        tmp.join(format!("base-agent-e2e-asker-{run}")),
    );

    // The reverser creates the registry and publishes its card; then the asker joins it.
    let (stop_peer, peer_task) = spawn::<Reverser>(agent_config(
        PEER,
        &env("E2E_PEER_PASSWORD", "e2e-peer-dev-password"),
        &peer_store,
        &registry,
    ))
    .await;
    let (stop_asker, asker_task) = spawn::<Asker>(agent_config(
        ASKER,
        &env("E2E_ASKER_PASSWORD", "e2e-asker-dev-password"),
        &asker_store,
        &registry,
    ))
    .await;

    // Alice DMs the asker.
    let alice = matrix_sdk::Client::builder()
        .homeserver_url(homeserver())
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
    let asker: OwnedUserId = ASKER.parse().unwrap();
    let (tx, mut inbox) = mpsc::unbounded_channel();
    let asker_id = asker.clone();
    alice.add_event_handler(
        move |ev: OriginalSyncRoomMessageEvent, enc: Option<EncryptionInfo>| {
            let tx = tx.clone();
            let asker = asker_id.clone();
            async move {
                if ev.sender == asker
                    && let MessageType::Text(t) = &ev.content.msgtype
                {
                    let _ = tx.send((t.body.clone(), enc.is_some()));
                }
            }
        },
    );
    let syncer = alice.clone();
    let alice_sync = tokio::spawn(async move {
        let _ = syncer
            .sync(SyncSettings::default().timeout(Duration::from_secs(5)))
            .await;
    });
    let room = alice.create_dm(&asker).await.unwrap();
    let joined = async {
        loop {
            if let Ok(Some(m)) = room.get_member(&asker).await
                && *m.membership() == matrix_sdk::ruma::events::room::member::MembershipState::Join
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), joined)
        .await
        .expect("asker did not join");

    room.send(RoomMessageEventContent::text_plain("!ask hello"))
        .await
        .unwrap();
    expect_reply(&mut inbox, "reversed: olleh").await;
    eprintln!("asker discovered the reverser and got the task result");

    stop_asker.cancel();
    stop_peer.cancel();
    asker_task.await.unwrap();
    peer_task.await.unwrap();
    alice_sync.abort();
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&peer_store);
    let _ = std::fs::remove_dir_all(&asker_store);
}
