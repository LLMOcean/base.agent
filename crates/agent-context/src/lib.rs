//! Ephemeral state for a running agent. **Everything here lives in process memory only** and
//! is bounded by size and age; nothing is ever written to disk (AGENTS.md, hard rule 1).
//!
//! - [`ContextStore`]: recent messages per conversation, for handlers that need context.
//! - [`Dedupe`]: recently seen message IDs, to drop redelivered messages.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use agent_core::{ChannelId, ConversationId, HistoryEntry, MessageId};
use moka::sync::Cache;
use serde::Deserialize;

/// Identifies a conversation across channels.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConversationKey {
    pub channel: ChannelId,
    pub conversation: ConversationId,
}

impl ConversationKey {
    pub fn new(channel: ChannelId, conversation: ConversationId) -> Self {
        Self {
            channel,
            conversation,
        }
    }
}

/// `context:` config section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ContextConfig {
    /// Messages kept per conversation. `0` disables context entirely.
    pub max_messages: usize,
    /// Messages older than this are dropped; idle conversations are evicted after it too.
    pub max_age_secs: u64,
    /// Upper bound on conversations held in memory (least recently used are evicted).
    pub max_conversations: u64,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            max_messages: 20,
            max_age_secs: 30 * 60,
            max_conversations: 10_000,
        }
    }
}

type Window = Arc<Mutex<VecDeque<(Instant, HistoryEntry)>>>;

/// Bounded, expiring per-conversation message windows.
pub struct ContextStore {
    windows: Cache<ConversationKey, Window>,
    max_messages: usize,
    max_age: Duration,
}

impl ContextStore {
    pub fn new(cfg: &ContextConfig) -> Self {
        let max_age = Duration::from_secs(cfg.max_age_secs.max(1));
        Self::with_max_age(cfg.max_messages, max_age, cfg.max_conversations)
    }

    /// Like [`ContextStore::new`] with a precise max age (tests use sub-second ages).
    pub fn with_max_age(max_messages: usize, max_age: Duration, max_conversations: u64) -> Self {
        Self {
            windows: Cache::builder()
                .max_capacity(max_conversations)
                .time_to_idle(max_age)
                .build(),
            max_messages,
            max_age,
        }
    }

    /// Whether context is enabled (`max_messages > 0`).
    pub fn enabled(&self) -> bool {
        self.max_messages > 0
    }

    /// Append a message to the conversation's window.
    pub fn push(&self, key: &ConversationKey, entry: HistoryEntry) {
        if !self.enabled() {
            return;
        }
        let window = self.windows.get_with_by_ref(key, Window::default);
        let mut q = window.lock().unwrap_or_else(PoisonError::into_inner);
        q.push_back((Instant::now(), entry));
        while q.len() > self.max_messages {
            q.pop_front();
        }
        prune(&mut q, self.max_age);
    }

    /// Recent messages in the conversation, oldest first.
    pub fn recent(&self, key: &ConversationKey) -> Vec<HistoryEntry> {
        let Some(window) = self.windows.get(key) else {
            return Vec::new();
        };
        let mut q = window.lock().unwrap_or_else(PoisonError::into_inner);
        prune(&mut q, self.max_age);
        q.iter().map(|(_, e)| e.clone()).collect()
    }

    /// Forget a conversation.
    pub fn clear(&self, key: &ConversationKey) {
        self.windows.invalidate(key);
    }
}

fn prune(q: &mut VecDeque<(Instant, HistoryEntry)>, max_age: Duration) {
    while q.front().is_some_and(|(at, _)| at.elapsed() > max_age) {
        q.pop_front();
    }
}

/// Remembers recently seen `(channel, message id)` pairs.
pub struct Dedupe {
    seen: Cache<(ChannelId, MessageId), ()>,
}

impl Dedupe {
    pub fn new(ttl: Duration, capacity: u64) -> Self {
        Self {
            seen: Cache::builder()
                .max_capacity(capacity)
                .time_to_live(ttl)
                .build(),
        }
    }

    /// Returns `true` the first time a message is seen, `false` for repeats within the TTL.
    pub fn first_seen(&self, channel: &ChannelId, id: &MessageId) -> bool {
        self.seen
            .entry((channel.clone(), id.clone()))
            .or_insert(())
            .is_fresh()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{Content, Envelope, Sender};

    fn key(conv: &str) -> ConversationKey {
        ConversationKey::new("mem".into(), conv.into())
    }

    fn entry(id: &str) -> HistoryEntry {
        let sender = Sender {
            id: "@alice:x".into(),
            display_name: None,
            is_bot: false,
        };
        HistoryEntry::inbound(&Envelope::new(id, "mem", "c", sender, Content::text(id)))
    }

    fn ids(v: &[HistoryEntry]) -> Vec<&str> {
        v.iter().map(|e| e.id.as_str()).collect()
    }

    #[test]
    fn keeps_last_n_messages_in_order() {
        let store = ContextStore::with_max_age(3, Duration::from_secs(60), 100);
        for id in ["1", "2", "3", "4", "5"] {
            store.push(&key("a"), entry(id));
        }
        assert_eq!(ids(&store.recent(&key("a"))), ["3", "4", "5"]);
    }

    #[test]
    fn conversations_are_separate() {
        let store = ContextStore::with_max_age(10, Duration::from_secs(60), 100);
        store.push(&key("a"), entry("a1"));
        store.push(&key("b"), entry("b1"));
        assert_eq!(ids(&store.recent(&key("a"))), ["a1"]);
        assert_eq!(ids(&store.recent(&key("b"))), ["b1"]);
        assert!(store.recent(&key("c")).is_empty());
    }

    #[test]
    fn messages_expire() {
        let store = ContextStore::with_max_age(10, Duration::from_millis(50), 100);
        store.push(&key("a"), entry("old"));
        std::thread::sleep(Duration::from_millis(80));
        store.push(&key("a"), entry("new"));
        assert_eq!(ids(&store.recent(&key("a"))), ["new"]);
        std::thread::sleep(Duration::from_millis(80));
        assert!(store.recent(&key("a")).is_empty());
    }

    #[test]
    fn zero_max_messages_disables_context() {
        let store = ContextStore::with_max_age(0, Duration::from_secs(60), 100);
        store.push(&key("a"), entry("1"));
        assert!(!store.enabled());
        assert!(store.recent(&key("a")).is_empty());
    }

    #[test]
    fn clear_forgets_conversation() {
        let store = ContextStore::with_max_age(10, Duration::from_secs(60), 100);
        store.push(&key("a"), entry("1"));
        store.clear(&key("a"));
        assert!(store.recent(&key("a")).is_empty());
    }

    #[test]
    fn dedupe_detects_repeats_per_channel() {
        let d = Dedupe::new(Duration::from_secs(60), 100);
        let (mem, other) = (ChannelId::from("mem"), ChannelId::from("other"));
        let id = MessageId::from("m1");
        assert!(d.first_seen(&mem, &id));
        assert!(!d.first_seen(&mem, &id));
        assert!(d.first_seen(&other, &id));
    }

    #[test]
    fn dedupe_forgets_after_ttl() {
        let d = Dedupe::new(Duration::from_millis(50), 100);
        let (ch, id) = (ChannelId::from("mem"), MessageId::from("m1"));
        assert!(d.first_seen(&ch, &id));
        std::thread::sleep(Duration::from_millis(80));
        assert!(d.first_seen(&ch, &id));
    }

    #[test]
    fn history_debug_redacts_text() {
        let sender = Sender {
            id: "@alice:x".into(),
            display_name: None,
            is_bot: false,
        };
        let env = Envelope::new("m1", "mem", "c", sender, Content::text("secret-text"));
        let dbg = format!("{:?}", HistoryEntry::inbound(&env));
        assert!(!dbg.contains("secret-text"), "{dbg}");
        assert!(dbg.contains("chars>"));
    }
}
