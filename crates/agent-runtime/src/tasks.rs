//! Outgoing agent-to-agent tasks: send a task, wait for the peer's status.
//!
//! Statuses are delivered by the dispatcher directly (not through a conversation worker), so a
//! handler waiting for a peer never blocks the conversation the status arrives in.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agent_core::{
    AgentMessage, ChannelAdapter, ChannelId, Error, Outgoing, Result, TaskClient, TaskRequest,
    TaskState, TaskStatus,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::oneshot;

struct Pending {
    peer: String,
    tx: oneshot::Sender<TaskStatus>,
}

/// Runtime implementation of [`TaskClient`].
pub(crate) struct TaskBroker {
    channels: HashMap<ChannelId, Arc<dyn ChannelAdapter>>,
    pending: Mutex<HashMap<String, Pending>>,
}

impl TaskBroker {
    pub fn new(channels: HashMap<ChannelId, Arc<dyn ChannelAdapter>>) -> Arc<Self> {
        Arc::new(Self {
            channels,
            pending: Mutex::default(),
        })
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hand a status from `from` to the waiting request. Returns `false` if nobody is waiting
    /// for it (unknown task, or sent by someone other than the peer the task went to).
    pub fn deliver(&self, from: &str, status: TaskStatus) -> bool {
        let mut pending = self.pending();
        match pending.get(&status.task_id) {
            Some(p) if p.peer == from => {}
            _ => return false,
        }
        if status.state == TaskState::Working {
            return true; // progress only; keep waiting for the final status
        }
        if let Some(p) = pending.remove(&status.task_id) {
            let _ = p.tx.send(status);
        }
        true
    }
}

/// Removes the pending entry if the request ends early (timeout, send error, cancellation).
struct PendingGuard<'a> {
    broker: &'a TaskBroker,
    task_id: String,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.broker.pending().remove(&self.task_id);
    }
}

#[async_trait]
impl TaskClient for TaskBroker {
    async fn request(
        &self,
        channel: &ChannelId,
        peer: &str,
        skill: &str,
        input: Value,
        timeout: Duration,
    ) -> Result<TaskStatus> {
        let adapter = self
            .channels
            .get(channel)
            .ok_or_else(|| Error::UnknownChannel(channel.to_string()))?;
        let conversation = adapter.direct_conversation(peer).await?;

        let task_id = uuid::Uuid::new_v4().simple().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending().insert(
            task_id.clone(),
            Pending {
                peer: peer.to_owned(),
                tx,
            },
        );
        let _guard = PendingGuard {
            broker: self,
            task_id: task_id.clone(),
        };

        let task = AgentMessage::Task(TaskRequest {
            task_id: task_id.clone(),
            skill: skill.to_owned(),
            input,
        });
        let out =
            Outgoing::new(conversation, task.to_content()).with_mentions(vec![peer.to_owned()]);
        adapter.send(out).await?;
        tracing::info!(task_id, peer, skill, "task sent");

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(status)) => {
                tracing::info!(task_id, peer, state = ?status.state, "task finished");
                Ok(status)
            }
            Ok(Err(_)) => Err(Error::handler(format!("task {task_id} was cancelled"))),
            Err(_) => Err(Error::handler(format!(
                "task {task_id} to {peer} timed out after {timeout:?}"
            ))),
        }
    }
}
