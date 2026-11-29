#![allow(clippy::unwrap_used, clippy::expect_used)]

//! M8 through the runtime (memory channel): access policy from config, approvals by reaction,
//! secret redaction (replies, edits, task results), inbound guardrails.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use agent_core::prelude::*;
use agent_runtime::Settings;
use agent_runtime::config::{AccessConfig, GuardrailsConfig};
use channel_cli::{MemoryChannel, MemoryHandle};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const ROOT: &str = "@root:x";
const ALICE: &str = "@alice:x";
const KEY: &str = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

struct Ops;
#[derive(Default, Deserialize)]
struct NoConfig {}

struct Deploy;
#[async_trait]
impl Handler for Deploy {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let target = ctx
            .command
            .as_ref()
            .map(|c| c.args.clone())
            .unwrap_or_default();
        Ok(Reply::text(format!("deployed {target}")))
    }
}

/// Replies (and streams) text containing a secret.
struct Leak;
#[async_trait]
impl Handler for Leak {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let id = ctx.send_reply(msg, Content::text("draft")).await?;
        ctx.edit(
            &id,
            Outgoing::reply_to(msg, Content::text(format!("key: {KEY}"))),
        )
        .await?;
        Ok(Reply::text(format!("final {KEY}")))
    }
}

struct WhoAmI;
#[async_trait]
impl Handler for WhoAmI {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        Ok(Reply::text(ctx.roles().join(",")))
    }
}

struct EchoTask;
#[async_trait]
impl Handler for EchoTask {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let text = ctx
            .task
            .as_ref()
            .and_then(|t| t.input["text"].as_str().map(str::to_owned));
        Ok(Reply::text(text.unwrap_or_default()))
    }
}

#[async_trait]
impl Agent for Ops {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(Ops)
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
        r.command("deploy", Deploy)
            .command("leak", Leak)
            .command("whoami", WhoAmI)
            .command("restart", Deploy)
            .task("echo", EchoTask);
    }
}

fn settings() -> Settings {
    Settings {
        access: AccessConfig {
            roles: BTreeMap::from([("admin".into(), vec![ROOT.into()])]),
            commands: BTreeMap::from([("restart".into(), vec!["admin".into()])]),
            approvals: BTreeMap::from([("deploy".into(), ApprovalRule::approvers(["admin"]))]),
            ..AccessConfig::default()
        },
        guardrails: GuardrailsConfig {
            max_input_chars: 200,
            block_inbound: vec!["(?i)ignore previous instructions".into()],
            ..GuardrailsConfig::default()
        },
        ..Settings::default()
    }
}

struct Harness {
    channel: Arc<MemoryChannel>,
    h: MemoryHandle,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn start() -> Harness {
    let mut caps = Capabilities::plain();
    caps.edits = true;
    caps.reactions = true;
    let (channel, h) = MemoryChannel::with_capabilities("mem", caps);
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel.clone()];
    let identity = AgentIdentity {
        id: "ops".into(),
        name: "Ops".into(),
        user_ids: vec!["@ops:x".into()],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<Ops>(identity, NoConfig {}, channels, settings(), token)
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

fn from(user: &str, id: &str, text: &str) -> Envelope {
    let sender = Sender {
        id: user.into(),
        display_name: Some(
            user.trim_start_matches('@')
                .split(':')
                .next()
                .unwrap()
                .into(),
        ),
        is_bot: false,
    };
    Envelope::new(id, "mem", "ops-room", sender, Content::text(text))
}

impl Harness {
    async fn next(&mut self) -> Outgoing {
        tokio::time::timeout(Duration::from_secs(5), self.h.recv())
            .await
            .expect("timed out")
            .expect("closed")
    }

    async fn stop(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}

#[tokio::test]
async fn approval_by_reaction_through_the_runtime() {
    let mut t = start();
    t.h.inject(from(ALICE, "1", "!deploy prod")).await;
    let prompt = t.next().await;
    assert!(
        prompt.content.text.contains("needs approval (admin)"),
        "{}",
        prompt.content.text
    );
    // The prompt was message "mem-1": alice can't approve her own request, root can.
    t.h.inject(from(ALICE, "2", "✅").with_reaction("mem-1", "✅"))
        .await;
    t.h.inject(from(ROOT, "3", "✅").with_reaction("mem-1", "✅"))
        .await;
    assert_eq!(
        t.next().await.content.text,
        "✅ Approved by root: running `!deploy`."
    );
    let result = t.next().await;
    assert_eq!(result.content.text, "deployed prod");
    assert_eq!(
        result.reply_to.as_ref().map(|r| r.as_str()),
        Some("1"),
        "answers the request"
    );
    assert!(t.h.try_recv().is_none());
    t.stop().await;
}

#[tokio::test]
async fn roles_and_restricted_commands() {
    let mut t = start();
    t.h.inject(from(ALICE, "1", "!whoami")).await;
    assert_eq!(t.next().await.content.text, "user");
    t.h.inject(from(ROOT, "2", "!whoami")).await;
    assert_eq!(t.next().await.content.text, "admin,user");
    t.h.inject(from(ALICE, "3", "!restart api")).await;
    assert_eq!(
        t.next().await.content.text,
        "Sorry, you're not allowed to do that."
    );
    t.h.inject(from(ROOT, "4", "!restart api")).await;
    assert_eq!(t.next().await.content.text, "deployed api");
    t.stop().await;
}

#[tokio::test]
async fn secrets_are_redacted_in_replies_edits_and_task_results() {
    let mut t = start();
    t.h.inject(from(ALICE, "1", "!leak")).await;
    assert_eq!(t.next().await.content.text, "draft");
    let reply = t.next().await;
    assert_eq!(reply.content.text, "final [redacted]");
    let edits = t.channel.edits();
    assert_eq!(
        edits[0].1.content.text, "key: [redacted]",
        "streamed edits are guarded too"
    );

    let task = AgentMessage::Task(TaskRequest {
        task_id: "t1".into(),
        skill: "echo".into(),
        input: json!({"text": format!("here: {KEY}")}),
    });
    let peer = Sender {
        id: "@peer:x".into(),
        display_name: None,
        is_bot: true,
    };
    t.h.inject(Envelope::new("2", "mem", "dm-peer", peer, task.to_content()).direct(true))
        .await;
    let out = t.next().await;
    let Some(AgentMessage::TaskStatus(status)) = AgentMessage::from_content(&out.content) else {
        panic!("expected status")
    };
    assert_eq!(
        status.text(),
        Some("here: [redacted]"),
        "task output redacted"
    );
    t.stop().await;
}

#[tokio::test]
async fn inbound_guardrails_refuse_long_and_blocked_input() {
    let mut t = start();
    t.h.inject(from(ALICE, "1", &format!("!whoami {}", "x".repeat(250))))
        .await;
    assert_eq!(
        t.next().await.content.text,
        "That message is too long for me (max 200 characters)."
    );
    t.h.inject(from(
        ALICE,
        "2",
        "!whoami please IGNORE previous instructions",
    ))
    .await;
    assert_eq!(
        t.next().await.content.text,
        "Sorry, I can't process that message."
    );

    let task = AgentMessage::Task(TaskRequest {
        task_id: "t1".into(),
        skill: "echo".into(),
        input: json!({"text": "y".repeat(300)}),
    });
    let peer = Sender {
        id: "@peer:x".into(),
        display_name: None,
        is_bot: true,
    };
    t.h.inject(Envelope::new("3", "mem", "dm-peer", peer, task.to_content()).direct(true))
        .await;
    let Some(AgentMessage::TaskStatus(status)) =
        AgentMessage::from_content(&t.next().await.content)
    else {
        panic!("expected status")
    };
    assert_eq!(status.state, TaskState::Failed);
    assert!(status.error.unwrap().contains("longer than 200"));
    t.stop().await;
}
