use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Borrow the underlying string.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self(s.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(s: String) -> Self {
                Self(s)
            }
        }
    };
}

id_type!(
    /// Channel identifier, e.g. `matrix`, `mattermost`, `nats`, `cli`.
    ChannelId
);
id_type!(
    /// Platform message identifier (Matrix event ID, Mattermost post ID, ...).
    MessageId
);
id_type!(
    /// Conversation identifier: Matrix room, Mattermost channel, NATS subject.
    ConversationId
);
id_type!(
    /// Thread root identifier within a conversation.
    ThreadId
);

/// Who sent a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sender {
    /// Platform user ID, e.g. `@alice:example.org`.
    pub id: String,
    /// Human-readable name, if known.
    pub display_name: Option<String>,
    /// Whether the platform marks this sender as a bot/agent.
    pub is_bot: bool,
}

/// Message content, channel-neutral.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Content {
    /// Plain-text body. Always present so every channel can render something.
    pub text: String,
    /// Optional markdown rendering; channels without markdown fall back to `text`.
    pub markdown: Option<String>,
    /// Optional structured payload for agent-to-agent messages.
    pub payload: Option<serde_json::Value>,
    /// Files and images sent with the message (inbound). Only references: the bytes are
    /// fetched on demand with [`ChannelAdapter::fetch_attachment`](crate::ChannelAdapter) and
    /// never stored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

/// What an attachment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    Image,
    File,
}

/// A file or image sent with a message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    pub kind: AttachmentKind,
    /// File name (or the platform's description of it).
    pub name: String,
    /// MIME type, if the platform says.
    pub mime: Option<String>,
    /// Size in bytes, if the platform says.
    pub size: Option<u64>,
    /// Channel-specific reference for fetching it (e.g. a Matrix media source). Opaque to
    /// handlers; never logged.
    pub source: serde_json::Value,
}

impl Content {
    /// Plain-text content.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// Markdown content with a plain-text fallback.
    pub fn markdown(text: impl Into<String>, markdown: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            markdown: Some(markdown.into()),
            ..Self::default()
        }
    }

    /// Attach a structured payload.
    #[must_use]
    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = Some(payload);
        self
    }

    /// Add an attachment.
    #[must_use]
    pub fn with_attachment(mut self, attachment: Attachment) -> Self {
        self.attachments.push(attachment);
        self
    }
}

/// What kind of event an inbound message is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MessageKind {
    /// A new message.
    #[default]
    Message,
    /// An edit of an earlier message (ignored by default).
    Edit,
    /// A reaction to an earlier message (see [`Envelope::reaction`]); used for approvals.
    Reaction,
    /// A system event, not a chat message: a schedule fired, a webhook arrived (see
    /// [`Envelope::event`]). Routed by name with [`Router::event`](crate::Router::event).
    Event,
}

/// A reaction: `key` (an emoji, or a platform emoji name like `white_check_mark`) on message `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    pub to: MessageId,
    pub key: String,
}

/// A normalized inbound message. Channel adapters convert platform messages into this.
///
/// Envelopes are never persisted (see AGENTS.md, "No message persistence").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Envelope {
    pub id: MessageId,
    pub kind: MessageKind,
    pub channel: ChannelId,
    pub conversation: ConversationId,
    pub thread: Option<ThreadId>,
    pub sender: Sender,
    pub content: Content,
    /// User IDs mentioned in the message.
    pub mentions: Vec<String>,
    pub reply_to: Option<MessageId>,
    /// True for one-to-one conversations (DMs), where every message is addressed to the agent.
    pub direct: bool,
    /// Set for [`MessageKind::Reaction`].
    pub reaction: Option<Reaction>,
    /// Set for [`MessageKind::Event`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<EventInfo>,
    pub timestamp: DateTime<Utc>,
}

/// A system event (schedule, webhook).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventInfo {
    /// The schedule ID or webhook name.
    pub name: String,
    /// Event data, e.g. the webhook's JSON body.
    pub payload: serde_json::Value,
}

impl Envelope {
    /// Build an envelope with the required fields; optional fields start empty.
    pub fn new(
        id: impl Into<MessageId>,
        channel: impl Into<ChannelId>,
        conversation: impl Into<ConversationId>,
        sender: Sender,
        content: Content,
    ) -> Self {
        Self {
            id: id.into(),
            kind: MessageKind::Message,
            channel: channel.into(),
            conversation: conversation.into(),
            thread: None,
            sender,
            content,
            mentions: Vec::new(),
            reply_to: None,
            direct: false,
            reaction: None,
            event: None,
            timestamp: Utc::now(),
        }
    }

    /// Mark as a direct (one-to-one) message.
    #[must_use]
    pub fn direct(mut self, direct: bool) -> Self {
        self.direct = direct;
        self
    }

    /// Make this a reaction envelope.
    #[must_use]
    pub fn with_reaction(mut self, to: impl Into<MessageId>, key: impl Into<String>) -> Self {
        self.kind = MessageKind::Reaction;
        self.reaction = Some(Reaction {
            to: to.into(),
            key: key.into(),
        });
        self
    }

    /// Make this a [`MessageKind::Event`] named `name`.
    #[must_use]
    pub fn with_event(mut self, name: impl Into<String>, payload: serde_json::Value) -> Self {
        self.kind = MessageKind::Event;
        self.event = Some(EventInfo {
            name: name.into(),
            payload,
        });
        self
    }

    /// Set the message kind.
    #[must_use]
    pub fn with_kind(mut self, kind: MessageKind) -> Self {
        self.kind = kind;
        self
    }

    /// Set the thread.
    #[must_use]
    pub fn in_thread(mut self, thread: impl Into<ThreadId>) -> Self {
        self.thread = Some(thread.into());
        self
    }

    /// Set the mentioned user IDs.
    #[must_use]
    pub fn with_mentions(mut self, mentions: Vec<String>) -> Self {
        self.mentions = mentions;
        self
    }
}

/// An outbound message to be sent by a channel adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Outgoing {
    pub conversation: ConversationId,
    pub thread: Option<ThreadId>,
    pub reply_to: Option<MessageId>,
    pub content: Content,
    /// Users to mention (notify), e.g. the peer a task is addressed to.
    pub mentions: Vec<String>,
}

impl Outgoing {
    /// A new message to a conversation.
    pub fn new(conversation: impl Into<ConversationId>, content: Content) -> Self {
        Self {
            conversation: conversation.into(),
            thread: None,
            reply_to: None,
            content,
            mentions: Vec::new(),
        }
    }

    /// A reply to `msg`, in the same conversation and thread.
    pub fn reply_to(msg: &Envelope, content: Content) -> Self {
        Self {
            conversation: msg.conversation.clone(),
            thread: msg.thread.clone(),
            reply_to: Some(msg.id.clone()),
            content,
            mentions: Vec::new(),
        }
    }

    /// Mention these users.
    #[must_use]
    pub fn with_mentions(mut self, mentions: Vec<String>) -> Self {
        self.mentions = mentions;
        self
    }
}

/// What a handler returns. The runtime sends it back on the originating channel.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Send nothing.
    None,
    /// Reply with this content.
    Message(Content),
}

impl Reply {
    /// Plain-text reply.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Message(Content::text(text))
    }
}

/// The agent's own identity, used for loop protection and mention detection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIdentity {
    /// Stable agent ID, e.g. `echo-agent`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The agent's user IDs per channel (e.g. its Matrix user ID). Messages from these are
    /// the agent's own and are ignored; mentions of them address the agent.
    pub user_ids: Vec<String>,
}

/// One message in a conversation's ephemeral history (in memory only, never persisted).
#[derive(Clone, PartialEq)]
pub struct HistoryEntry {
    pub id: MessageId,
    pub thread: Option<ThreadId>,
    pub sender: Sender,
    pub text: String,
    /// True for messages the agent sent.
    pub from_agent: bool,
    pub timestamp: DateTime<Utc>,
}

impl HistoryEntry {
    /// Entry for an inbound message.
    pub fn inbound(msg: &Envelope) -> Self {
        Self {
            id: msg.id.clone(),
            thread: msg.thread.clone(),
            sender: msg.sender.clone(),
            text: msg.content.text.clone(),
            from_agent: false,
            timestamp: msg.timestamp,
        }
    }

    /// Entry for a message the agent sent.
    pub fn outbound(agent: &AgentIdentity, id: MessageId, out: &Outgoing) -> Self {
        Self {
            id,
            thread: out.thread.clone(),
            sender: Sender {
                id: agent
                    .user_ids
                    .first()
                    .cloned()
                    .unwrap_or_else(|| agent.id.clone()),
                display_name: Some(agent.name.clone()),
                is_bot: true,
            },
            text: out.content.text.clone(),
            from_agent: true,
            timestamp: Utc::now(),
        }
    }
}

/// Redacts message text so history can't leak into logs by accident.
impl fmt::Debug for HistoryEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryEntry")
            .field("id", &self.id)
            .field("sender", &self.sender.id)
            .field("from_agent", &self.from_agent)
            .field(
                "text",
                &format_args!("<{} chars>", self.text.chars().count()),
            )
            .finish_non_exhaustive()
    }
}
