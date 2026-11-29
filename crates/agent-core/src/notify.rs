//! Sending to a conversation outside a turn: [`ConversationHandle`] (reminders, schedules,
//! webhooks, handoff) and in-memory [`Reminders`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::approval::apply_guards;
use crate::guard::OutboundGuard;
use crate::{ChannelAdapter, Content, ConversationId, MessageId, Outgoing, Result, ThreadId};

/// Send messages to one conversation (outbound guards applied), usable after the turn that
/// created it has ended. Get one from
/// [`TurnContext::conversation_handle`](crate::TurnContext::conversation_handle).
#[derive(Clone)]
pub struct ConversationHandle {
    pub(crate) channel: Arc<dyn ChannelAdapter>,
    pub(crate) guards: Vec<Arc<dyn OutboundGuard>>,
    pub(crate) conversation: ConversationId,
    pub(crate) thread: Option<ThreadId>,
}

impl ConversationHandle {
    /// Send `content` to the conversation (and thread), with outbound guards applied.
    pub async fn send(&self, content: Content) -> Result<MessageId> {
        let mut out = Outgoing::new(self.conversation.clone(), content);
        out.thread = self.thread.clone();
        self.channel.send(apply_guards(&self.guards, out)).await
    }

    /// The target conversation.
    pub fn conversation(&self) -> &ConversationId {
        &self.conversation
    }

    /// The channel the messages go to.
    pub fn channel(&self) -> crate::ChannelId {
        self.channel.id()
    }
}

/// A pending reminder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReminderInfo {
    pub id: u64,
    pub due: DateTime<Utc>,
    pub text: String,
}

struct Item {
    user: String,
    info: ReminderInfo,
    task: tokio::task::AbortHandle,
}

/// Reminders kept in memory (lost on restart, by design), bounded per user and in time.
pub struct Reminders {
    max_per_user: usize,
    max_delay: Duration,
    items: Mutex<BTreeMap<u64, Item>>,
    next: AtomicU64,
}

impl Reminders {
    /// A store allowing `max_per_user` pending reminders, each at most `max_delay` ahead.
    pub fn new(max_per_user: usize, max_delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            max_per_user,
            max_delay,
            items: Mutex::default(),
            next: AtomicU64::new(1),
        })
    }

    fn items(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Item>> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remind `user` of `text` in `delay` via `handle`. Errors are for the user to read.
    pub fn add(
        self: &Arc<Self>,
        handle: ConversationHandle,
        user: &str,
        delay: Duration,
        text: String,
    ) -> std::result::Result<ReminderInfo, String> {
        if delay.is_zero() || delay > self.max_delay {
            return Err(format!(
                "reminders can be set up to {} hours ahead",
                self.max_delay.as_secs() / 3600
            ));
        }
        if self.items().values().filter(|i| i.user == user).count() >= self.max_per_user {
            return Err(format!("you have {} reminders already", self.max_per_user));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let due = Utc::now() + chrono::Duration::from_std(delay).unwrap_or_default();
        let info = ReminderInfo {
            id,
            due,
            text: text.clone(),
        };
        let this = Arc::downgrade(self);
        let who = user.to_owned();
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(this) = this.upgrade() else { return };
            if this.items().remove(&id).is_some()
                && let Err(e) = handle
                    .send(Content::text(format!("⏰ Reminder for {who}: {text}")))
                    .await
            {
                tracing::warn!(error = %e, "sending a reminder failed");
            }
        });
        self.items().insert(
            id,
            Item {
                user: user.to_owned(),
                info: info.clone(),
                task: task.abort_handle(),
            },
        );
        tracing::info!(target: "audit", event = "reminder_set", reminder = id, "reminder");
        Ok(info)
    }

    /// `user`'s pending reminders, soonest first.
    pub fn list(&self, user: &str) -> Vec<ReminderInfo> {
        let mut out: Vec<ReminderInfo> = self
            .items()
            .values()
            .filter(|i| i.user == user)
            .map(|i| i.info.clone())
            .collect();
        out.sort_by_key(|r| r.due);
        out
    }

    /// Cancel `user`'s reminder `id`; false if there is none.
    pub fn cancel(&self, user: &str, id: u64) -> bool {
        let mut items = self.items();
        match items.get(&id) {
            Some(i) if i.user == user => {
                i.task.abort();
                items.remove(&id);
                true
            }
            _ => false,
        }
    }
}

/// Parse a delay like `2h`, `90m`, `1h30m`, `45s`, `3d`, `10 minutes`, `2 hours`.
pub fn parse_delay(text: &str) -> Option<Duration> {
    let compact: String = text
        .trim()
        .to_ascii_lowercase()
        .replace("minutes", "m")
        .replace("minute", "m")
        .replace("mins", "m")
        .replace("min", "m")
        .replace("hours", "h")
        .replace("hour", "h")
        .replace("days", "d")
        .replace("day", "d")
        .replace("seconds", "s")
        .replace("second", "s")
        .replace(' ', "");
    if compact.is_empty() {
        return None;
    }
    let (mut total, mut num) = (0u64, String::new());
    for c in compact.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().ok()?;
        num.clear();
        total += n * match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return None,
        };
    }
    (num.is_empty() && total > 0).then(|| Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays() {
        assert_eq!(parse_delay("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_delay("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_delay("10 minutes"), Some(Duration::from_secs(600)));
        assert_eq!(parse_delay("3 days"), Some(Duration::from_secs(259_200)));
        assert_eq!(parse_delay("soon"), None);
        assert_eq!(parse_delay("10"), None, "a unit is required");
    }
}
