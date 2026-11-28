#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers may panic

//! Agent-to-agent tasks over the in-memory channel: serving tasks, requesting them, safety.

use std::sync::Arc;
use std::time::Duration;

use agent_core::prelude::*;
use agent_runtime::Settings;
use channel_cli::{MemoryChannel, MemoryHandle};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const ME: &str = "@me:x";
const PEER: &str = "@peer:x";

struct TaskAgent;
#[derive(Default, Deserialize)]
struct NoConfig {}

/// Task `reverse`: `{"text": "abc"}` → `"cba"`.
struct Reverse;
#[async_trait]
impl Handler for Reverse {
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

/// Task `boom`: always fails.
struct Boom;
#[async_trait]
impl Handler for Boom {
    async fn handle(&self, _ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        Err(Error::handler("kaboom"))
    }
}

/// `!ask <text>`: find a peer with `reverse`, ask it, reply with the result.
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
                Duration::from_millis(500),
            )
            .await;
        Ok(Reply::text(match status {
            Ok(s) if s.state == TaskState::Completed => {
                format!("reversed: {}", s.text().unwrap_or_default())
            }
            Ok(s) => format!("failed: {}", s.error.unwrap_or_default()),
            Err(e) => format!("error: {e}"),
        }))
    }
}

#[async_trait]
impl Agent for TaskAgent {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(TaskAgent)
    }
    fn card(&self) -> AgentCard {
        AgentCard {
            name: "Task Agent".into(),
            description: "test".into(),
            version: "1".into(),
            skills: vec![Skill::new("reverse", "Reverse", "Reverses text")],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.task("reverse", Reverse)
            .task("boom", Boom)
            .command("ask", Ask);
    }
}

struct Harness {
    channel: Arc<MemoryChannel>,
    h: MemoryHandle,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn start() -> Harness {
    let (channel, h) = MemoryChannel::new("mem");
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel.clone()];
    let identity = AgentIdentity {
        id: "task-agent".into(),
        name: "Task".into(),
        user_ids: vec![ME.into()],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<TaskAgent>(
            identity,
            NoConfig {},
            channels,
            Settings::default(),
            token,
        )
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

fn sender(id: &str, is_bot: bool) -> Sender {
    Sender {
        id: id.into(),
        display_name: None,
        is_bot,
    }
}

/// An inbound protocol message from `from` in `conv`.
fn protocol(id: &str, conv: &str, from: &str, msg: AgentMessage) -> Envelope {
    // Agents are bots: protocol messages must get through the bot filter anyway.
    Envelope::new(id, "mem", conv, sender(from, true), msg.to_content()).direct(true)
}

fn task(task_id: &str, skill: &str, input: serde_json::Value) -> AgentMessage {
    AgentMessage::Task(TaskRequest {
        task_id: task_id.into(),
        skill: skill.into(),
        input,
    })
}

impl Harness {
    async fn next(&mut self) -> Outgoing {
        tokio::time::timeout(Duration::from_secs(5), self.h.recv())
            .await
            .expect("timed out waiting for outgoing message")
            .expect("channel closed")
    }

    async fn stop(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}

fn status_of(out: &Outgoing) -> TaskStatus {
    match AgentMessage::from_content(&out.content) {
        Some(AgentMessage::TaskStatus(s)) => s,
        other => panic!(
            "expected a task status, got {other:?} ({:?})",
            out.content.text
        ),
    }
}

#[tokio::test]
async fn serves_tasks_with_a_status_reply() {
    let mut t = start();
    let dm = MemoryChannel::dm(PEER).0;
    t.h.inject(protocol(
        "1",
        &dm,
        PEER,
        task("t1", "reverse", json!({"text": "hello"})),
    ))
    .await;
    let out = t.next().await;
    assert_eq!(out.conversation.0, dm);
    assert_eq!(out.mentions, vec![PEER.to_owned()]);
    let status = status_of(&out);
    assert_eq!(status.task_id, "t1");
    assert_eq!(status.state, TaskState::Completed);
    assert_eq!(status.text(), Some("olleh"));
    assert!(
        out.content.text.contains("completed"),
        "readable text for humans"
    );
    t.stop().await;
}

#[tokio::test]
async fn failing_and_unknown_tasks_report_failed() {
    let mut t = start();
    let dm = MemoryChannel::dm(PEER).0;
    t.h.inject(protocol("1", &dm, PEER, task("t1", "boom", json!({}))))
        .await;
    let s = status_of(&t.next().await);
    assert_eq!(
        (s.state, s.error.as_deref()),
        (TaskState::Failed, Some("handler: kaboom"))
    );

    t.h.inject(protocol("2", &dm, PEER, task("t2", "nope", json!({}))))
        .await;
    let s = status_of(&t.next().await);
    assert_eq!(s.state, TaskState::Failed);
    assert!(s.error.unwrap().contains("unknown skill `nope`"));
    t.stop().await;
}

fn reverse_peer() -> PeerAgent {
    PeerAgent {
        channel: "mem".into(),
        user_id: PEER.into(),
        card: AgentCard {
            name: "Reverser".into(),
            description: String::new(),
            version: "1".into(),
            skills: vec![Skill::new("reverse", "Reverse", "")],
        },
    }
}

#[tokio::test]
async fn requests_a_task_from_a_discovered_peer() {
    let mut t = start();
    t.channel.set_peers(vec![reverse_peer()]);
    t.h.inject(
        Envelope::new(
            "1",
            "mem",
            "room",
            sender("@alice:x", false),
            Content::text("!ask hello"),
        )
        .direct(true),
    )
    .await;

    // 1. The agent sends the task to the peer's DM.
    let out = t.next().await;
    assert_eq!(out.conversation, MemoryChannel::dm(PEER));
    assert_eq!(out.mentions, vec![PEER.to_owned()]);
    let Some(AgentMessage::Task(sent)) = AgentMessage::from_content(&out.content) else {
        panic!("expected a task, got {:?}", out.content.text)
    };
    assert_eq!(
        (sent.skill.as_str(), &sent.input),
        ("reverse", &json!({"text": "hello"}))
    );

    // 2. Someone else answering for the peer is ignored; a progress update keeps it waiting.
    let dm = MemoryChannel::dm(PEER).0;
    let spoof = AgentMessage::TaskStatus(TaskStatus::completed(
        &sent.task_id,
        json!({"text": "evil"}),
    ));
    t.h.inject(protocol("2", &dm, "@mallory:x", spoof)).await;
    let working = AgentMessage::TaskStatus(TaskStatus {
        task_id: sent.task_id.clone(),
        state: TaskState::Working,
        output: None,
        error: None,
    });
    t.h.inject(protocol("3", &dm, PEER, working)).await;

    // 3. The peer's final status completes the request; the user gets the result.
    let done = AgentMessage::TaskStatus(TaskStatus::completed(
        &sent.task_id,
        json!({"text": "olleh"}),
    ));
    t.h.inject(protocol("4", &dm, PEER, done)).await;
    let reply = t.next().await;
    assert_eq!(reply.conversation.0, "room");
    assert_eq!(reply.content.text, "reversed: olleh");
    assert!(
        t.h.try_recv().is_none(),
        "no extra messages (no reply to statuses)"
    );
    t.stop().await;
}

#[tokio::test]
async fn requests_time_out_and_late_statuses_are_dropped() {
    let mut t = start();
    t.channel.set_peers(vec![reverse_peer()]);
    t.h.inject(
        Envelope::new(
            "1",
            "mem",
            "room",
            sender("@alice:x", false),
            Content::text("!ask hi"),
        )
        .direct(true),
    )
    .await;
    let out = t.next().await;
    let Some(AgentMessage::Task(sent)) = AgentMessage::from_content(&out.content) else {
        panic!("expected a task")
    };
    let reply = t.next().await; // no status within 500 ms
    assert!(reply.content.text.starts_with("error:") && reply.content.text.contains("timed out"));

    let late =
        AgentMessage::TaskStatus(TaskStatus::completed(&sent.task_id, json!({"text": "ih"})));
    t.h.inject(protocol("2", &MemoryChannel::dm(PEER).0, PEER, late))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        t.h.try_recv().is_none(),
        "late status must not trigger anything"
    );
    t.stop().await;
}

#[tokio::test]
async fn no_peer_means_no_task() {
    let mut t = start();
    t.h.inject(
        Envelope::new(
            "1",
            "mem",
            "room",
            sender("@alice:x", false),
            Content::text("!ask hi"),
        )
        .direct(true),
    )
    .await;
    assert_eq!(t.next().await.content.text, "no peer offers reverse");
    t.stop().await;
}

#[tokio::test]
async fn publishes_the_agent_card() {
    let mut t = start();
    // Wait until the agent is up (it answers), then check the published card.
    t.h.inject(
        Envelope::new(
            "1",
            "mem",
            "room",
            sender("@alice:x", false),
            Content::text("!ask x"),
        )
        .direct(true),
    )
    .await;
    t.next().await;
    let card = t.channel.published_card().expect("card published");
    assert_eq!(card["name"], "Task Agent");
    assert_eq!(card["agent_id"], "task-agent");
    assert_eq!(card["skills"][0]["id"], "reverse");
    t.stop().await;
}
