#![recursion_limit = "256"]
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! NATS and Mattermost end-to-end, plus one agent on all three channels. Needs the dev stack:
//!
//! ```bash
//! ./deploy/dev.sh up && ./deploy/dev.sh mattermost
//! cargo test -p agent-runtime --test channels_e2e -- --ignored --nocapture
//! ```

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_core::prelude::*;
use agent_runtime::Settings;
use channel_mattermost::{MattermostChannel, MattermostConfig};
use channel_nats::{NatsChannel, NatsConfig};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const NATS_URL: &str = "nats://localhost:4222";
const MM_URL: &str = "http://localhost:8065";

fn unique() -> String {
    format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

// ---- test agents ---------------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct NoConfig {}

/// Echo on DMs/mentions; `!stream` sends "one" and edits it to "one two"; serves `reverse`;
/// `!ask <text>` asks a peer to reverse.
struct TestAgent;

struct Echo;
#[async_trait]
impl Handler for Echo {
    async fn handle(&self, _ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        Ok(Reply::text(format!("echo: {}", msg.content.text)))
    }
}

struct Stream;
#[async_trait]
impl Handler for Stream {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let id = ctx.send_reply(msg, Content::text("one")).await?;
        ctx.edit(&id, Outgoing::reply_to(msg, Content::text("one two")))
            .await?;
        Ok(Reply::None)
    }
}

struct ReverseTask;
#[async_trait]
impl Handler for ReverseTask {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let text = ctx
            .task
            .as_ref()
            .and_then(|t| t.input["text"].as_str().map(str::to_owned));
        Ok(Reply::text(
            text.unwrap_or_default().chars().rev().collect::<String>(),
        ))
    }
}

struct Ask;
#[async_trait]
impl Handler for Ask {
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
                json!({ "text": text }),
                Duration::from_secs(30),
            )
            .await?;
        Ok(Reply::text(format!(
            "reversed: {}",
            status.text().unwrap_or_default()
        )))
    }
}

#[async_trait]
impl Agent for TestAgent {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(TestAgent)
    }
    fn card(&self) -> AgentCard {
        AgentCard {
            name: "channels-e2e".into(),
            description: String::new(),
            version: "0".into(),
            skills: vec![Skill::new("reverse", "Reverse", "")],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.command("stream", Stream)
            .command("ask", Ask)
            .task("reverse", ReverseTask)
            .mention(Echo);
    }
}

/// Start an agent with the HTTP endpoints on a free port and wait until `/readyz` says every
/// channel is ready (connected, synced, subscribed) — no fixed sleeps.
async fn spawn_ready<A: Agent<Config = NoConfig>>(
    channels: Vec<Arc<dyn ChannelAdapter>>,
    id: &str,
    mut settings: Settings,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    settings.http = agent_runtime::config::HttpConfig {
        enabled: true,
        bind: format!("127.0.0.1:{port}"),
    };
    let identity = AgentIdentity {
        id: id.into(),
        name: id.into(),
        user_ids: vec![],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<A>(identity, NoConfig {}, channels, settings, token)
            .await
            .unwrap();
    });
    let url = format!("http://127.0.0.1:{port}/readyz");
    for _ in 0..240 {
        if let Ok(r) = reqwest::get(&url).await
            && r.status().is_success()
        {
            return (stop, task);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("agent {id} not ready within 60s");
}

fn spawn(
    channels: Vec<Arc<dyn ChannelAdapter>>,
    id: &str,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let identity = AgentIdentity {
        id: id.into(),
        name: id.into(),
        user_ids: vec![],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<TestAgent>(
            identity,
            NoConfig {},
            channels,
            Settings::default(),
            token,
        )
        .await
        .unwrap();
    });
    (stop, task)
}

// ---- NATS ------------------------------------------------------------------------------------------

fn nats_config(prefix: &str) -> NatsConfig {
    NatsConfig {
        enabled: true,
        url: NATS_URL.into(),
        subject_prefix: prefix.into(),
        ..NatsConfig::default()
    }
}

/// A "human" NATS client: listens on its own inbox, sends to agent inboxes.
struct NatsUser {
    client: async_nats::Client,
    inbox: String,
    sub: async_nats::Subscriber,
}

impl NatsUser {
    async fn new(prefix: &str, name: &str) -> Self {
        let client = async_nats::connect(NATS_URL).await.unwrap();
        let inbox = NatsChannel::inbox_of(prefix, name);
        let sub = client.subscribe(inbox.clone()).await.unwrap();
        client.flush().await.unwrap();
        Self { client, inbox, sub }
    }

    async fn send(&self, to: &str, id: &str, text: &str) {
        let body = json!({"v": 1, "id": id, "from": "alice", "name": "Alice", "text": text, "reply_to": self.inbox});
        self.client
            .publish(to.to_owned(), body.to_string().into())
            .await
            .unwrap();
        self.client.flush().await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let msg = tokio::time::timeout(Duration::from_secs(20), self.sub.next())
            .await
            .expect("no NATS reply")
            .unwrap();
        serde_json::from_slice(&msg.payload).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn nats_direct_message_round_trip() {
    let prefix = format!("e2e{}", unique());
    let nats = NatsChannel::new(nats_config(&prefix), "bot").unwrap();
    let (stop, task) = spawn(vec![Arc::new(nats)], "bot");
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut alice = NatsUser::new(&prefix, "alice").await;
    alice
        .send(&NatsChannel::inbox_of(&prefix, "bot"), "m1", "hello")
        .await;
    let reply = alice.next().await;
    assert_eq!(reply["text"], "echo: hello");
    assert_eq!(reply["from"], "bot");
    assert_eq!(reply["agent"], true);
    assert_eq!(reply["in_reply_to"], "m1");
    assert_eq!(reply["reply_to"], NatsChannel::inbox_of(&prefix, "bot"));

    // The same message ID again (a redelivery) is answered only once.
    alice
        .send(&NatsChannel::inbox_of(&prefix, "bot"), "m1", "hello")
        .await;
    alice
        .send(&NatsChannel::inbox_of(&prefix, "bot"), "m2", "second")
        .await;
    assert_eq!(alice.next().await["text"], "echo: second");
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn nats_jetstream_delivers_messages_sent_while_offline() {
    let prefix = format!("e2ejs{}", unique());
    let mut cfg = nats_config(&prefix);
    cfg.jetstream = true;
    cfg.stream = format!("E2E_{}", prefix.to_uppercase());

    // The stream exists before the agent ever ran (as it would after the first deployment).
    let client = async_nats::connect(NATS_URL).await.unwrap();
    let js = async_nats::jetstream::new(client.clone());
    js.get_or_create_stream(async_nats::jetstream::stream::Config {
        name: cfg.stream.clone(),
        subjects: vec![format!("{prefix}.*.inbox")],
        max_age: Duration::from_secs(7 * 24 * 3600),
        ..Default::default()
    })
    .await
    .unwrap();

    let mut alice = NatsUser::new(&prefix, "alice").await;
    // Agent offline: the message waits in the stream.
    alice
        .send(
            &NatsChannel::inbox_of(&prefix, "bot"),
            "offline-1",
            "sent while you were away",
        )
        .await;

    let (stop, task) = spawn(
        vec![Arc::new(NatsChannel::new(cfg.clone(), "bot").unwrap())],
        "bot",
    );
    assert_eq!(alice.next().await["text"], "echo: sent while you were away");
    stop.cancel();
    task.await.unwrap();

    // Restart: already acked, so nothing is redelivered; new messages still arrive.
    let (stop, task) = spawn(vec![Arc::new(NatsChannel::new(cfg, "bot").unwrap())], "bot");
    alice
        .send(
            &NatsChannel::inbox_of(&prefix, "bot"),
            "after-1",
            "after restart",
        )
        .await;
    assert_eq!(alice.next().await["text"], "echo: after restart");
    stop.cancel();
    task.await.unwrap();
    let _ = js
        .delete_stream(format!("E2E_{}", prefix.to_uppercase()))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack: ./deploy/dev.sh up"]
async fn nats_agents_discover_each_other_via_kv_and_exchange_a_task() {
    let prefix = format!("e2ekv{}", unique());
    let bucket = format!("e2e-cards-{}", unique());
    let mut cfg = nats_config(&prefix);
    cfg.registry_bucket = Some(bucket.clone());

    let (stop_peer, peer) = spawn(
        vec![Arc::new(NatsChannel::new(cfg.clone(), "reverser").unwrap())],
        "reverser",
    );
    let (stop_asker, asker) = spawn(
        vec![Arc::new(NatsChannel::new(cfg, "asker").unwrap())],
        "asker",
    );
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut alice = NatsUser::new(&prefix, "alice").await;
    alice
        .send(&NatsChannel::inbox_of(&prefix, "asker"), "q1", "!ask hello")
        .await;
    let reply = alice.next().await;
    assert_eq!(
        reply["text"], "reversed: olleh",
        "asker found the reverser in KV and got the result"
    );

    stop_asker.cancel();
    stop_peer.cancel();
    asker.await.unwrap();
    peer.await.unwrap();
    // Cards are withdrawn on shutdown.
    let js = async_nats::jetstream::new(async_nats::connect(NATS_URL).await.unwrap());
    let store = js.get_key_value(&bucket).await.unwrap();
    assert!(store.get("reverser").await.unwrap().is_none());
    let _ = js.delete_key_value(&bucket).await;
}

// ---- Mattermost ------------------------------------------------------------------------------------

fn mm_token(bot: &str) -> String {
    let path = format!(
        "{}/../../deploy/.dev-secrets/mattermost/{bot}.token",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("{path} missing: run ./deploy/dev.sh mattermost"))
        .trim()
        .to_owned()
}

struct MmUser {
    http: reqwest::Client,
    token: String,
    id: String,
}

impl MmUser {
    async fn login(user: &str, password: &str) -> Self {
        let http = reqwest::Client::new();
        let resp = http
            .post(format!("{MM_URL}/api/v4/users/login"))
            .json(&json!({"login_id": user, "password": password}))
            .send()
            .await
            .unwrap();
        let token = resp.headers()["Token"].to_str().unwrap().to_owned();
        let me: Value = resp.json().await.unwrap();
        Self {
            http,
            token,
            id: me["id"].as_str().unwrap().to_owned(),
        }
    }

    async fn api(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Value {
        let mut req = self
            .http
            .request(method, format!("{MM_URL}/api/v4{path}"))
            .bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        assert!(resp.status().is_success(), "{path}: {}", resp.status());
        resp.json().await.unwrap_or(Value::Null)
    }

    async fn user_id(&self, username: &str) -> String {
        self.api(
            reqwest::Method::GET,
            &format!("/users/username/{username}"),
            None,
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn post(&self, channel: &str, message: &str, root: Option<&str>) -> String {
        let body =
            json!({"channel_id": channel, "message": message, "root_id": root.unwrap_or_default()});
        self.api(reqwest::Method::POST, "/posts", Some(body)).await["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Wait for a post by `author` in `channel` satisfying `pred`.
    async fn wait_post(&self, channel: &str, author: &str, pred: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..100 {
            let posts = self
                .api(
                    reqwest::Method::GET,
                    &format!("/channels/{channel}/posts?per_page=20"),
                    None,
                )
                .await;
            if let Some(p) = posts["posts"].as_object().and_then(|ps| {
                ps.values()
                    .find(|p| p["user_id"] == author && pred(p))
                    .cloned()
            }) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("no matching post from {author} in {channel}");
    }
}

fn mm_channel(bot: &str) -> MattermostChannel {
    MattermostChannel::new(MattermostConfig {
        enabled: true,
        url: MM_URL.into(),
        token: Some(mm_token(bot)),
        reply_in_thread: true,
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack with Mattermost: ./deploy/dev.sh mattermost"]
async fn mattermost_dm_channel_threads_and_edits() {
    let (stop, task) = spawn_ready::<TestAgent>(
        vec![Arc::new(mm_channel("e2e-agent"))],
        "e2e-agent",
        Settings::default(),
    )
    .await;

    let alice = MmUser::login("alice", "alice-dev-password").await;
    let bot = alice.user_id("e2e-agent").await;
    let dm = alice
        .api(
            reqwest::Method::POST,
            "/channels/direct",
            Some(json!([alice.id, bot])),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // DM: plain reply, not in a thread, marked as agent message.
    let tag = unique();
    alice.post(&dm, &format!("hello {tag}"), None).await;
    let reply = alice
        .wait_post(&dm, &bot, |p| p["message"] == format!("echo: hello {tag}"))
        .await;
    assert_eq!(reply["root_id"], "", "DM replies are not threaded");
    assert_eq!(reply["props"]["io.baseagent.agent"], true);

    // Edits: "one" becomes "one two".
    alice.post(&dm, "!stream", None).await;
    let streamed = alice
        .wait_post(&dm, &bot, |p| p["message"] == "one two")
        .await;
    assert!(streamed["edit_at"].as_i64().unwrap() > 0, "edited in place");

    // Channel: answers a mention, in a thread under the message.
    let team = alice
        .api(reqwest::Method::GET, "/teams/name/dev", None)
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let channel = alice
        .api(
            reqwest::Method::GET,
            &format!("/teams/{team}/channels/name/town-square"),
            None,
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    alice
        .api(
            reqwest::Method::POST,
            &format!("/channels/{channel}/members"),
            Some(json!({"user_id": bot})),
        )
        .await;
    let question = alice
        .post(&channel, &format!("@e2e-agent ping {tag}"), None)
        .await;
    let threaded = alice
        .wait_post(&channel, &bot, |p| {
            p["message"]
                .as_str()
                .is_some_and(|m| m.contains(&format!("ping {tag}")))
        })
        .await;
    assert_eq!(
        threaded["root_id"], question,
        "channel replies go into a thread"
    );
    // Unaddressed channel chatter is ignored.
    alice
        .post(&channel, &format!("just chatting {tag}"), None)
        .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let posts = alice
        .api(
            reqwest::Method::GET,
            &format!("/channels/{channel}/posts?per_page=10"),
            None,
        )
        .await;
    let answered_chatter = posts["posts"].as_object().unwrap().values().any(|p| {
        p["user_id"] == bot
            && p["message"]
                .as_str()
                .is_some_and(|m| m.contains("just chatting"))
    });
    assert!(!answered_chatter);

    stop.cancel();
    task.await.unwrap();
}

// ---- All three ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack with Mattermost: ./deploy/dev.sh up && ./deploy/dev.sh mattermost"]
async fn one_agent_on_matrix_nats_and_mattermost() {
    use matrix_sdk::config::SyncSettings;
    use matrix_sdk::ruma::OwnedUserId;
    use matrix_sdk::ruma::events::room::member::MembershipState;
    use matrix_sdk::ruma::events::room::message::{
        MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
    };

    let run = unique();
    let prefix = format!("e2emulti{run}");
    let store = std::env::temp_dir().join(format!("base-agent-e2e-multi-{run}"));
    let matrix = channel_matrix::MatrixChannel::new(channel_matrix::MatrixConfig {
        enabled: true,
        homeserver: "http://localhost:8018".into(),
        user: "@e2e-multi:localhost".into(),
        password: Some("e2e-multi-dev-password".into()),
        device_name: "base-agent-e2e".into(),
        store_path: store.clone(),
        store_passphrase: Some("e2e".into()),
        invite_allowlist: vec!["*:localhost".into()],
        ..channel_matrix::MatrixConfig::default()
    })
    .unwrap();
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![
        Arc::new(matrix),
        Arc::new(NatsChannel::new(nats_config(&prefix), "multi").unwrap()),
        Arc::new(mm_channel("e2e-multi")),
    ];
    let (stop, task) = spawn_ready::<TestAgent>(channels, "e2e-multi", Settings::default()).await;

    // NATS
    let mut nats_user = NatsUser::new(&prefix, "alice").await;
    nats_user
        .send(&NatsChannel::inbox_of(&prefix, "multi"), "n1", "via nats")
        .await;
    assert_eq!(nats_user.next().await["text"], "echo: via nats");

    // Mattermost
    let mm = MmUser::login("alice", "alice-dev-password").await;
    let bot = mm.user_id("e2e-multi").await;
    let dm = mm
        .api(
            reqwest::Method::POST,
            "/channels/direct",
            Some(json!([mm.id, bot])),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    mm.post(&dm, &format!("via mattermost {run}"), None).await;
    mm.wait_post(&dm, &bot, |p| {
        p["message"] == format!("echo: via mattermost {run}")
    })
    .await;

    // Matrix (encrypted DM)
    let alice = matrix_sdk::Client::builder()
        .homeserver_url("http://localhost:8018")
        .build()
        .await
        .unwrap();
    alice
        .matrix_auth()
        .login_username("alice", "alice-dev-password")
        .send()
        .await
        .unwrap();
    alice.sync_once(SyncSettings::default()).await.unwrap();
    let agent: OwnedUserId = "@e2e-multi:localhost".parse().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let from = agent.clone();
    alice.add_event_handler(move |ev: OriginalSyncRoomMessageEvent| {
        let (tx, from) = (tx.clone(), from.clone());
        async move {
            if ev.sender == from
                && let MessageType::Text(t) = &ev.content.msgtype
            {
                let _ = tx.send(t.body.clone());
            }
        }
    });
    let syncer = alice.clone();
    let sync = tokio::spawn(async move {
        let _ = syncer.sync(SyncSettings::default()).await;
    });
    let room = alice.create_dm(&agent).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Some(m)) = room.get_member(&agent).await
                && *m.membership() == MembershipState::Join
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    })
    .await
    .expect("agent did not join");
    room.send(RoomMessageEventContent::text_plain("via matrix"))
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(body) = rx.recv().await
                && body == "echo: via matrix"
            {
                return body;
            }
        }
    })
    .await
    .expect("no Matrix reply");
    assert_eq!(got, "echo: via matrix");
    eprintln!("one agent answered on Matrix, NATS and Mattermost");

    stop.cancel();
    task.await.unwrap();
    sync.abort();
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&store);
}

// ---- Approvals (M8) ------------------------------------------------------------------------------

/// `!deploy` needs approval by an admin.
struct OpsAgent;
struct DeployCmd;
#[async_trait]
impl Handler for DeployCmd {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let target = ctx
            .command
            .as_ref()
            .map(|c| c.args.clone())
            .unwrap_or_default();
        Ok(Reply::text(format!("deployed {target}")))
    }
}
#[async_trait]
impl Agent for OpsAgent {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(OpsAgent)
    }
    fn card(&self) -> AgentCard {
        AgentCard {
            name: "ops".into(),
            description: String::new(),
            version: "0".into(),
            skills: vec![],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.command("deploy", DeployCmd);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev stack with Mattermost: ./deploy/dev.sh up && ./deploy/dev.sh mattermost"]
async fn sensitive_command_waits_for_an_approval_reaction_on_every_channel() {
    use matrix_sdk::config::SyncSettings;
    use matrix_sdk::ruma::OwnedUserId;
    use matrix_sdk::ruma::api::client::room::create_room::v3::Request as CreateRoom;
    use matrix_sdk::ruma::events::reaction::ReactionEventContent;
    use matrix_sdk::ruma::events::relation::Annotation;
    use matrix_sdk::ruma::events::room::member::MembershipState;
    use matrix_sdk::ruma::events::room::message::{
        MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
    };

    let run = unique();
    let prefix = format!("e2eops{run}");
    let mm_admin = MmUser::login("mmadmin", "mmadmin-dev-password").await;
    let access = agent_runtime::config::AccessConfig {
        roles: std::collections::BTreeMap::from([(
            "admin".to_owned(),
            vec![
                "@admin:localhost".to_owned(),
                format!("mattermost/{}", mm_admin.id),
                "nats/root".to_owned(),
            ],
        )]),
        approvals: std::collections::BTreeMap::from([(
            "deploy".to_owned(),
            ApprovalRule::approvers(["admin"]),
        )]),
        ..Default::default()
    };
    let store = std::env::temp_dir().join(format!("base-agent-e2e-ops-{run}"));
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![
        Arc::new(
            channel_matrix::MatrixChannel::new(channel_matrix::MatrixConfig {
                enabled: true,
                homeserver: "http://localhost:8018".into(),
                user: "@e2e-ops:localhost".into(),
                password: Some("e2e-ops-dev-password".into()),
                device_name: "base-agent-e2e".into(),
                store_path: store.clone(),
                store_passphrase: Some("e2e".into()),
                invite_allowlist: vec!["*:localhost".into()],
                ..channel_matrix::MatrixConfig::default()
            })
            .unwrap(),
        ),
        Arc::new(NatsChannel::new(nats_config(&prefix), "ops").unwrap()),
        Arc::new(mm_channel("e2e-ops")),
    ];
    let settings = Settings {
        access,
        ..Settings::default()
    };
    let (stop, task) = spawn_ready::<OpsAgent>(channels, "e2e-ops", settings).await;

    // --- NATS: root approves with a reaction message.
    let mut alice = NatsUser::new(&prefix, "alice").await;
    let inbox = NatsChannel::inbox_of(&prefix, "ops");
    alice.send(&inbox, "n1", "!deploy nats-prod").await;
    let prompt = alice.next().await;
    assert!(
        prompt["text"].as_str().unwrap().contains("needs approval"),
        "{prompt}"
    );
    let root = async_nats::connect(NATS_URL).await.unwrap();
    let reaction = json!({"v":1,"id":"r1","from":"root","text":"✅","reply_to": NatsChannel::inbox_of(&prefix, "root"),
                          "reaction":{"to": prompt["id"], "key":"✅"}});
    root.publish(inbox.clone(), reaction.to_string().into())
        .await
        .unwrap();
    root.flush().await.unwrap();
    assert!(
        alice.next().await["text"]
            .as_str()
            .unwrap()
            .starts_with("✅ Approved by root")
    );
    assert_eq!(alice.next().await["text"], "deployed nats-prod");
    eprintln!("NATS: approved by reaction");

    // --- Mattermost: mmadmin reacts ✅ on the prompt in town-square.
    let mm_alice = MmUser::login("alice", "alice-dev-password").await;
    let bot = mm_alice.user_id("e2e-ops").await;
    let team = mm_alice
        .api(reqwest::Method::GET, "/teams/name/dev", None)
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let town = mm_alice
        .api(
            reqwest::Method::GET,
            &format!("/teams/{team}/channels/name/town-square"),
            None,
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    mm_alice
        .api(
            reqwest::Method::POST,
            &format!("/channels/{town}/members"),
            Some(json!({"user_id": bot})),
        )
        .await;
    let request = mm_alice
        .post(&town, &format!("!deploy mm-prod-{run}"), None)
        .await;
    let prompt = mm_alice
        .wait_post(&town, &bot, |p| {
            p["root_id"] == request
                && p["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("needs approval"))
        })
        .await;
    // Nothing runs before the approval.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let early = mm_alice
        .api(
            reqwest::Method::GET,
            &format!("/channels/{town}/posts?per_page=10"),
            None,
        )
        .await;
    assert!(
        !early["posts"]
            .as_object()
            .unwrap()
            .values()
            .any(|p| p["message"] == format!("deployed mm-prod-{run}"))
    );
    mm_admin
        .api(reqwest::Method::POST, "/reactions", Some(json!({"user_id": mm_admin.id, "post_id": prompt["id"], "emoji_name": "white_check_mark"})))
        .await;
    mm_alice
        .wait_post(&town, &bot, |p| {
            p["message"] == format!("deployed mm-prod-{run}")
        })
        .await;
    eprintln!("Mattermost: approved by reaction");

    // --- Matrix: an encrypted room with alice, admin and the agent; admin reacts ✅.
    async fn login(user: &str, password: &str) -> matrix_sdk::Client {
        let c = matrix_sdk::Client::builder()
            .homeserver_url("http://localhost:8018")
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
    let alice_mx = login("alice", "alice-dev-password").await;
    let admin_mx = login("admin", "admin-dev-password").await;
    let agent: OwnedUserId = "@e2e-ops:localhost".parse().unwrap();
    let admin_id: OwnedUserId = "@admin:localhost".parse().unwrap();
    let (tx, mut agent_msgs) = tokio::sync::mpsc::unbounded_channel();
    let from = agent.clone();
    admin_mx.add_event_handler(move |ev: OriginalSyncRoomMessageEvent| {
        let (tx, from) = (tx.clone(), from.clone());
        async move {
            if ev.sender == from
                && let MessageType::Text(t) = &ev.content.msgtype
            {
                let _ = tx.send((ev.event_id.clone(), t.body.clone()));
            }
        }
    });
    for c in [alice_mx.clone(), admin_mx.clone()] {
        tokio::spawn(async move {
            let _ = c.sync(SyncSettings::default()).await;
        });
    }
    let mut create = CreateRoom::new();
    create.invite = vec![agent.clone(), admin_id.clone()];
    create.name = Some(format!("ops {run}"));
    let room = alice_mx.create_room(create).await.unwrap();
    let room_id = room.room_id().to_owned();
    let admin_room = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(r) = admin_mx.join_room_by_id(&room_id).await {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("admin could not join");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Some(m)) = room.get_member(&agent).await
                && *m.membership() == MembershipState::Join
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    })
    .await
    .expect("agent did not join");
    tokio::time::sleep(Duration::from_secs(2)).await; // keys shared with all members

    room.send(RoomMessageEventContent::text_plain(format!(
        "!deploy matrix-prod-{run}"
    )))
    .await
    .unwrap();
    type Rx = tokio::sync::mpsc::UnboundedReceiver<(matrix_sdk::ruma::OwnedEventId, String)>;
    async fn next_from_agent(
        rx: &mut Rx,
        pred: impl Fn(&str) -> bool,
    ) -> (matrix_sdk::ruma::OwnedEventId, String) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let (id, body) = rx.recv().await.unwrap();
                if pred(&body) {
                    return (id, body);
                }
            }
        })
        .await
        .expect("agent message not seen")
    }
    let (prompt_id, _) = next_from_agent(&mut agent_msgs, |b| b.contains("needs approval")).await;
    admin_room
        .send(ReactionEventContent::new(Annotation::new(
            prompt_id,
            "✅".into(),
        )))
        .await
        .unwrap();
    let expected = format!("deployed matrix-prod-{run}");
    let (_, body) = next_from_agent(&mut agent_msgs, |b| b == expected).await;
    eprintln!("Matrix: {body} after admin's ✅ reaction");

    stop.cancel();
    task.await.unwrap();
    let _ = room.leave().await;
    let _ = std::fs::remove_dir_all(&store);
}
