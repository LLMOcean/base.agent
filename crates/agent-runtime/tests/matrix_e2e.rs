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

const BOT: &str = "@echo-agent:localhost";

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
        password: Some(env("E2E_BOT_PASSWORD", "echo-agent-dev-password")),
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
    let token = CancellationToken::new();
    let t = token.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<Echo>(identity, NoConfig {}, channels, Settings::default(), t)
            .await
            .unwrap();
    });
    (token, task)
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

    let (stop, task) = start_agent(&store).await;
    tokio::time::sleep(Duration::from_secs(2)).await; // let it finish the initial sync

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
    tokio::time::sleep(Duration::from_secs(3)).await;
    let secret3 = format!("secret-three-{run}");
    room.send(RoomMessageEventContent::text_plain(&secret3))
        .await
        .unwrap();
    expect_reply(&mut inbox, &format!("echo: {secret3}")).await;
    let new_device = std::fs::read_to_string(store.join("device_id")).unwrap();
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
