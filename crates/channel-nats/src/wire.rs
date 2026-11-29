use agent_core::{Attachment, AttachmentKind, Content, Envelope, MessageKind, Outgoing, Sender};
use serde::{Deserialize, Serialize};

use crate::NATS_CHANNEL;

/// JSON body of a NATS chat message (v1). Unknown fields are ignored.
///
/// ```json
/// {"v":1,"id":"…","from":"alice","name":"Alice","text":"hi @echo-agent",
///  "reply_to":"agents.alice.inbox","mentions":["echo-agent"]}
/// ```
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WireMessage {
    pub v: u32,
    /// Unique message ID (used for dedupe and replies). Generated if missing.
    pub id: String,
    /// Sender's NATS name.
    pub from: String,
    /// Display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    /// Where replies go. Default: the subject the message arrived on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    /// ID of the message this one answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    /// Sent by a base-agent agent (agents never trigger each other's chat handlers).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
    /// Structured agent-to-agent payload (see PROTOCOL.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    /// Set when this message replaces (edits) an earlier one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_of: Option<String>,
    /// Set when this message is a reaction (`key`, e.g. "✅") to message `to`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reaction: Option<WireReaction>,
    /// Small files sent inline (NATS has no media store; mind the server's max payload).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<WireAttachment>,
}

/// An inline attachment: `data` is standard base64.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAttachment {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    pub data: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireReaction {
    pub to: String,
    pub key: String,
}

impl WireMessage {
    /// Convert an inbound message. `reply` is the NATS reply subject, if any.
    pub fn into_envelope(self, subject: &str, reply: Option<&str>, inbox: &str) -> Envelope {
        let id = if self.id.is_empty() {
            uuid::Uuid::new_v4().simple().to_string()
        } else {
            self.id
        };
        let conversation = self
            .reply_to
            .or_else(|| reply.map(str::to_owned))
            .unwrap_or_else(|| subject.to_owned());
        let sender = Sender {
            id: self.from,
            display_name: self.name,
            is_bot: self.agent,
        };
        let mut content = match self.markdown {
            Some(md) => Content::markdown(self.text, md),
            None => Content::text(self.text),
        };
        if let Some(payload) = self.payload {
            content = content.with_payload(payload);
        }
        for a in self.attachments {
            let image = a.mime.as_deref().is_some_and(|m| m.starts_with("image/"));
            content = content.with_attachment(Attachment {
                kind: if image {
                    AttachmentKind::Image
                } else {
                    AttachmentKind::File
                },
                // base64 length × 3/4 ≈ decoded size
                size: Some(a.data.len() as u64 / 4 * 3),
                mime: a.mime,
                name: a.name,
                source: serde_json::json!({ "data": a.data }),
            });
        }
        let kind = if self.edit_of.is_some() {
            MessageKind::Edit
        } else {
            MessageKind::Message
        };
        let mut env = Envelope::new(id, NATS_CHANNEL, conversation, sender, content)
            .direct(subject == inbox)
            .with_kind(kind)
            .with_mentions(self.mentions);
        env.thread = self.thread.map(Into::into);
        env.reply_to = self.in_reply_to.map(Into::into);
        match self.reaction {
            Some(r) => env.with_reaction(r.to, r.key),
            None => env,
        }
    }

    /// Wire form of an outgoing message from agent `name`.
    pub fn from_outgoing(out: &Outgoing, name: &str, id: &str, reply_to: &str) -> Self {
        Self {
            v: 1,
            id: id.to_owned(),
            from: name.to_owned(),
            name: None,
            text: out.content.text.clone(),
            markdown: out.content.markdown.clone(),
            reply_to: Some(reply_to.to_owned()),
            thread: out.thread.as_ref().map(|t| t.0.clone()),
            in_reply_to: out.reply_to.as_ref().map(|r| r.0.clone()),
            mentions: out.mentions.clone(),
            agent: true,
            payload: out.content.payload.clone(),
            edit_of: None,
            reaction: None,
            attachments: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::Content;

    const INBOX: &str = "agents.echo.inbox";

    #[test]
    fn inbound_direct_message() {
        let w: WireMessage = serde_json::from_str(
            r#"{"id":"m1","from":"alice","name":"Alice","text":"hi","reply_to":"agents.alice.inbox","future":1}"#,
        )
        .unwrap();
        let env = w.into_envelope(INBOX, None, INBOX);
        assert_eq!(env.id.as_str(), "m1");
        assert!(env.direct);
        assert_eq!(env.conversation.as_str(), "agents.alice.inbox");
        assert_eq!(env.sender.display_name.as_deref(), Some("Alice"));
        assert!(!env.sender.is_bot);
    }

    #[test]
    fn group_message_replies_to_its_subject_and_marks_agents() {
        let w: WireMessage = serde_json::from_str(
            r#"{"from":"other-agent","text":"x","agent":true,"mentions":["echo"],"thread":"t1"}"#,
        )
        .unwrap();
        let env = w.into_envelope("team.chat", None, INBOX);
        assert!(!env.direct && env.sender.is_bot);
        assert_eq!(env.conversation.as_str(), "team.chat");
        assert_eq!(env.mentions, vec!["echo".to_owned()]);
        assert_eq!(env.thread.unwrap().as_str(), "t1");
        assert!(!env.id.as_str().is_empty(), "id generated");
    }

    #[test]
    fn request_reply_subject_and_edits() {
        let w: WireMessage =
            serde_json::from_str(r#"{"from":"cli","text":"x","edit_of":"m0"}"#).unwrap();
        let env = w.into_envelope(INBOX, Some("_INBOX.abc"), INBOX);
        assert_eq!(env.conversation.as_str(), "_INBOX.abc");
        assert_eq!(env.kind, MessageKind::Edit);
    }

    #[test]
    fn reactions() {
        let w: WireMessage =
            serde_json::from_str(r#"{"from":"root","reaction":{"to":"m1","key":"✅"}}"#).unwrap();
        let env = w.into_envelope("team.chat", None, INBOX);
        assert_eq!(env.kind, MessageKind::Reaction);
        assert_eq!(env.reaction.unwrap().to.as_str(), "m1");
    }

    #[test]
    fn outgoing_roundtrip_keeps_payload_and_marker() {
        let mut out = Outgoing::new(
            "agents.alice.inbox",
            Content::text("done").with_payload(serde_json::json!({"v": 1, "kind": "task_status"})),
        );
        out.reply_to = Some("m1".into());
        let w = WireMessage::from_outgoing(&out, "echo", "id1", INBOX);
        let json = serde_json::to_value(&w).unwrap();
        assert_eq!(json["agent"], true);
        assert_eq!(json["in_reply_to"], "m1");
        assert!(json.get("edit_of").is_none(), "empty fields are omitted");
        let back: WireMessage = serde_json::from_value(json).unwrap();
        let env = back.into_envelope("agents.alice.inbox", None, "agents.alice.inbox");
        assert_eq!(env.content.payload.unwrap()["kind"], "task_status");
        assert_eq!(
            env.conversation.as_str(),
            INBOX,
            "the peer answers to our inbox"
        );
    }
}
