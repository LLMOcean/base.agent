#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers may panic

//! End-to-end pipeline tests: dedupe, filters, ordering, parallelism, history, shutdown.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_core::prelude::*;
use agent_runtime::Settings;
use agent_runtime::config::PipelineConfig;
use channel_cli::{MemoryChannel, MemoryHandle};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

const ME: &str = "@agent:x";

/// Test agent:
/// - `!sleep <ms> <tag>`: replies `<tag>` after sleeping
/// - `!history`: replies with the history as `sender:text|...`
/// - DM/mention: replies `ok:<text>`
struct TestAgent;

#[derive(Default, Deserialize)]
struct NoConfig {}

struct Sleep;
#[async_trait]
impl Handler for Sleep {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let args = ctx
            .command
            .as_ref()
            .map(|c| c.args.clone())
            .unwrap_or_default();
        let (ms, tag) = args.split_once(' ').unwrap_or((&args, ""));
        tokio::time::sleep(Duration::from_millis(ms.parse().unwrap_or(0))).await;
        Ok(Reply::text(tag))
    }
}

struct History;
#[async_trait]
impl Handler for History {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let text = ctx
            .history()
            .iter()
            .map(|h| {
                let who = if h.from_agent {
                    "agent"
                } else {
                    h.sender.id.as_str()
                };
                format!("{who}:{}", h.text)
            })
            .collect::<Vec<_>>()
            .join("|");
        Ok(Reply::text(text))
    }
}

struct Ok_;
#[async_trait]
impl Handler for Ok_ {
    async fn handle(&self, _ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        Ok(Reply::text(format!("ok:{}", msg.content.text)))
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
            name: "test".into(),
            description: String::new(),
            version: "0".into(),
            skills: vec![],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.command("sleep", Sleep)
            .command("history", History)
            .mention(Ok_);
    }
}

struct Harness {
    h: MemoryHandle,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn start(settings: Settings) -> Harness {
    let (channel, h) = MemoryChannel::new("mem");
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel];
    let shutdown = CancellationToken::new();
    let identity = AgentIdentity {
        id: "test".into(),
        name: "Test".into(),
        user_ids: vec![ME.into()],
    };
    let token = shutdown.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<TestAgent>(identity, NoConfig {}, channels, settings, token)
            .await
            .unwrap();
    });
    Harness { h, shutdown, task }
}

impl Harness {
    async fn send(&self, id: &str, conv: &str, text: &str) {
        self.send_from(id, conv, text, "@alice:x", false).await;
    }

    async fn send_from(&self, id: &str, conv: &str, text: &str, sender: &str, is_bot: bool) {
        let sender = Sender {
            id: sender.into(),
            display_name: None,
            is_bot,
        };
        let env = Envelope::new(id, "mem", conv, sender, Content::text(text)).direct(true);
        self.h.inject(env).await;
    }

    async fn reply(&mut self) -> (String, String) {
        let out = tokio::time::timeout(Duration::from_secs(5), self.h.recv())
            .await
            .expect("timed out waiting for reply")
            .expect("channel closed");
        (out.conversation.0, out.content.text)
    }

    async fn text(&mut self) -> String {
        self.reply().await.1
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.task.await.unwrap();
    }
}

#[tokio::test]
async fn duplicates_are_dropped() {
    let mut t = start(Settings::default());
    t.send("1", "c", "first").await;
    t.send("1", "c", "first again, same id").await;
    t.send("2", "c", "second").await;
    assert_eq!(t.text().await, "ok:first");
    assert_eq!(t.text().await, "ok:second");
    assert!(t.h.try_recv().is_none());
    t.stop().await;
}

#[tokio::test]
async fn bots_are_ignored_unless_allowlisted() {
    let settings = Settings {
        pipeline: PipelineConfig {
            bot_allowlist: vec!["@peer:x".into()],
            ..PipelineConfig::default()
        },
        ..Settings::default()
    };
    let mut t = start(settings);
    t.send_from("1", "c", "from bot", "@bot:x", true).await;
    t.send_from("2", "c", "from peer", "@peer:x", true).await;
    t.send_from("3", "c", "from me", ME, false).await;
    t.send("4", "c", "marker").await;
    assert_eq!(t.text().await, "ok:from peer");
    assert_eq!(t.text().await, "ok:marker");
    assert!(t.h.try_recv().is_none());
    t.stop().await;
}

#[tokio::test]
async fn edits_are_ignored() {
    let mut t = start(Settings::default());
    let sender = Sender {
        id: "@alice:x".into(),
        display_name: None,
        is_bot: false,
    };
    let edit = Envelope::new("1", "mem", "c", sender, Content::text("edited"))
        .direct(true)
        .with_kind(MessageKind::Edit);
    t.h.inject(edit).await;
    t.send("2", "c", "marker").await;
    assert_eq!(t.text().await, "ok:marker");
    t.stop().await;
}

#[tokio::test]
async fn order_is_kept_within_a_conversation() {
    let mut t = start(Settings::default());
    t.send("1", "c", "!sleep 150 first").await;
    t.send("2", "c", "!sleep 0 second").await;
    t.send("3", "c", "!sleep 50 third").await;
    assert_eq!(t.text().await, "first");
    assert_eq!(t.text().await, "second");
    assert_eq!(t.text().await, "third");
    t.stop().await;
}

#[tokio::test]
async fn conversations_run_in_parallel() {
    let mut t = start(Settings::default());
    let started = Instant::now();
    t.send("1", "slow", "!sleep 400 slow").await;
    t.send("2", "fast", "!sleep 0 fast").await;
    let first = t.reply().await;
    assert_eq!(first, ("fast".into(), "fast".into()));
    assert!(started.elapsed() < Duration::from_millis(300));
    assert_eq!(t.text().await, "slow");
    t.stop().await;
}

#[tokio::test]
async fn history_includes_both_sides_and_is_per_conversation() {
    let mut t = start(Settings::default());
    t.send("1", "a", "one").await;
    assert_eq!(t.text().await, "ok:one");
    t.send("2", "b", "elsewhere").await;
    assert_eq!(t.text().await, "ok:elsewhere");
    t.send("3", "a", "two").await;
    assert_eq!(t.text().await, "ok:two");
    t.send("4", "a", "!history").await;
    assert_eq!(
        t.text().await,
        "@alice:x:one|agent:ok:one|@alice:x:two|agent:ok:two"
    );
    t.stop().await;
}

#[tokio::test]
async fn context_can_be_disabled() {
    let settings = Settings {
        context: agent_runtime::config::ContextConfig {
            max_messages: 0,
            ..Default::default()
        },
        ..Settings::default()
    };
    let mut t = start(settings);
    t.send("1", "a", "one").await;
    assert_eq!(t.text().await, "ok:one");
    t.send("2", "a", "!history").await;
    assert_eq!(t.text().await, "");
    t.stop().await;
}

#[tokio::test]
async fn idle_workers_restart_and_keep_order() {
    let settings = Settings {
        runtime: agent_runtime::config::RuntimeConfig {
            worker_idle_secs: 1,
            ..Default::default()
        },
        ..Settings::default()
    };
    let mut t = start(settings);
    t.send("1", "c", "before").await;
    assert_eq!(t.text().await, "ok:before");
    tokio::time::sleep(Duration::from_millis(1200)).await; // worker exits on idle
    t.send("2", "c", "!sleep 50 after-1").await;
    t.send("3", "c", "after-2").await;
    assert_eq!(t.text().await, "after-1");
    assert_eq!(t.text().await, "ok:after-2");
    t.stop().await;
}

#[tokio::test]
async fn shutdown_finishes_in_flight_messages() {
    let mut t = start(Settings::default());
    t.send("1", "c", "!sleep 200 finished").await;
    tokio::time::sleep(Duration::from_millis(50)).await; // let it start
    t.shutdown.cancel();
    assert_eq!(t.text().await, "finished");
    t.task.await.unwrap();
}

/// A channel whose `run` fails right away.
struct Failing;
#[async_trait]
impl ChannelAdapter for Failing {
    fn id(&self) -> ChannelId {
        "failing".into()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::plain()
    }
    async fn run(
        &self,
        _tx: tokio::sync::mpsc::Sender<Envelope>,
        _shutdown: CancellationToken,
    ) -> Result<()> {
        Err(Error::channel("failing", "connection lost for good"))
    }
    async fn send(&self, _out: Outgoing) -> Result<MessageId> {
        Ok("x".into())
    }
}

#[tokio::test]
async fn a_failing_channel_stops_the_agent_with_an_error() {
    // The healthy memory channel keeps running; the failing one must still stop everything.
    let (memory, _h) = MemoryChannel::new("mem");
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![memory, Arc::new(Failing)];
    let identity = AgentIdentity {
        id: "test".into(),
        name: "Test".into(),
        user_ids: vec![],
    };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        agent_runtime::run_with::<TestAgent>(
            identity,
            NoConfig {},
            channels,
            Settings::default(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("agent did not stop");
    let err = result.expect_err("agent must fail when a channel fails");
    assert!(
        err.to_string().contains("connection lost for good"),
        "{err}"
    );
}
