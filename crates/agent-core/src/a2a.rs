//! Agent-to-agent protocol (A2A-shaped): discovery cards and tasks.
//!
//! A task is a normal message with readable text **and** a structured payload in
//! [`Content::payload`]. Humans watching the room see the text; agents parse the payload.
//!
//! ```text
//! requester ── task {task_id, skill, input} ──────────────► peer
//! requester ◄── task_status {task_id, state, output|error} ─ peer
//! ```

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{AgentCard, ChannelId, Content, Result};

/// Field (in channel-specific message metadata: Matrix content, Mattermost props) carrying the
/// structured payload.
pub const PAYLOAD_FIELD: &str = "io.baseagent.payload";
/// Field marking a message as sent by a base-agent agent (loop protection).
pub const AGENT_MARKER: &str = "io.baseagent.agent";

/// Protocol version carried in every payload.
pub const PROTOCOL_VERSION: u32 = 1;

/// A structured agent-to-agent message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentMessage {
    /// Ask a peer to run one of its skills.
    Task(TaskRequest),
    /// Result (or progress) of a task.
    TaskStatus(TaskStatus),
}

/// `kind: task`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRequest {
    pub task_id: String,
    /// Skill ID from the peer's agent card.
    pub skill: String,
    /// Skill-specific input.
    #[serde(default)]
    pub input: Value,
}

/// `kind: task_status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskStatus {
    pub task_id: String,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Task lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Working,
    Completed,
    Failed,
}

impl TaskStatus {
    pub fn completed(task_id: impl Into<String>, output: Value) -> Self {
        Self {
            task_id: task_id.into(),
            state: TaskState::Completed,
            output: Some(output),
            error: None,
        }
    }

    pub fn failed(task_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            state: TaskState::Failed,
            output: None,
            error: Some(error.into()),
        }
    }

    /// The output's `text` field, if the output is `{"text": "..."}` (the default shape).
    pub fn text(&self) -> Option<&str> {
        self.output.as_ref()?.get("text")?.as_str()
    }
}

#[derive(Serialize, Deserialize)]
struct Wire {
    v: u32,
    #[serde(flatten)]
    message: AgentMessage,
}

impl AgentMessage {
    /// Parse from message content; `None` if it carries no (supported) agent payload.
    pub fn from_content(content: &Content) -> Option<Self> {
        let wire: Wire = serde_json::from_value(content.payload.clone()?).ok()?;
        (wire.v == PROTOCOL_VERSION).then_some(wire.message)
    }

    /// Message content: readable text plus the structured payload.
    pub fn to_content(&self) -> Content {
        let text = match self {
            AgentMessage::Task(t) => format!("🤖 task {} → skill `{}`", short(&t.task_id), t.skill),
            AgentMessage::TaskStatus(s) => match s.state {
                TaskState::Working => format!("🤖 task {} working…", short(&s.task_id)),
                TaskState::Completed => format!("🤖 task {} completed", short(&s.task_id)),
                TaskState::Failed => format!(
                    "🤖 task {} failed: {}",
                    short(&s.task_id),
                    s.error.as_deref().unwrap_or("unknown error")
                ),
            },
        };
        let wire = Wire {
            v: PROTOCOL_VERSION,
            message: self.clone(),
        };
        Content::text(text).with_payload(serde_json::to_value(wire).unwrap_or_default())
    }
}

fn short(task_id: &str) -> &str {
    task_id.get(..8).unwrap_or(task_id)
}

/// Another agent, as found in the registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerAgent {
    /// Channel it was discovered on.
    pub channel: ChannelId,
    /// Its user ID on that channel, e.g. `@weather-agent:example.org`.
    pub user_id: String,
    /// Its published card.
    pub card: AgentCard,
}

impl PeerAgent {
    /// Whether the peer offers a skill with this ID.
    pub fn has_skill(&self, skill: &str) -> bool {
        self.card.skills.iter().any(|s| s.id == skill)
    }
}

/// Sends tasks to peers and waits for their results. Implemented by the runtime and exposed to
/// handlers through [`TurnContext::request`](crate::TurnContext::request).
#[async_trait]
pub trait TaskClient: Send + Sync {
    /// Send `skill`/`input` to `peer` and wait up to `timeout` for a final status.
    async fn request(
        &self,
        channel: &ChannelId,
        peer: &str,
        skill: &str,
        input: Value,
        timeout: Duration,
    ) -> Result<TaskStatus>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_through_content() {
        let task = AgentMessage::Task(TaskRequest {
            task_id: "0123456789".into(),
            skill: "reverse".into(),
            input: serde_json::json!({"text": "hello"}),
        });
        let content = task.to_content();
        assert_eq!(content.text, "🤖 task 01234567 → skill `reverse`");
        assert_eq!(content.payload.as_ref().unwrap()["kind"], "task");
        assert_eq!(content.payload.as_ref().unwrap()["v"], 1);
        assert_eq!(AgentMessage::from_content(&content), Some(task));

        let status = AgentMessage::TaskStatus(TaskStatus::completed(
            "t1",
            serde_json::json!({"text": "olleh"}),
        ));
        let back = AgentMessage::from_content(&status.to_content()).unwrap();
        let AgentMessage::TaskStatus(s) = back else {
            panic!("wrong kind")
        };
        assert_eq!(s.text(), Some("olleh"));
    }

    #[test]
    fn ignores_other_payloads_and_versions() {
        assert_eq!(AgentMessage::from_content(&Content::text("hi")), None);
        let other = Content::text("x").with_payload(serde_json::json!({"foo": 1}));
        assert_eq!(AgentMessage::from_content(&other), None);
        let future = Content::text("x").with_payload(
            serde_json::json!({"v": 2, "kind": "task", "task_id": "t", "skill": "s"}),
        );
        assert_eq!(AgentMessage::from_content(&future), None);
    }
}
