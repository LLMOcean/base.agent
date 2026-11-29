//! Mattermost WebSocket events → envelopes.

use agent_core::a2a::{AGENT_MARKER, PAYLOAD_FIELD};
use agent_core::{Attachment, AttachmentKind, Content, Envelope, MessageKind, Sender};
use serde::Deserialize;
use serde_json::Value;

use crate::MATTERMOST_CHANNEL;

#[derive(Debug, Deserialize)]
struct Post {
    id: String,
    user_id: String,
    channel_id: String,
    #[serde(default)]
    root_id: String,
    #[serde(default)]
    message: String,
    /// Non-empty for system posts (joins, header changes, ...).
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    props: Value,
    #[serde(default)]
    create_at: i64,
    #[serde(default)]
    metadata: PostMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct PostMetadata {
    #[serde(default)]
    files: Vec<FileInfo>,
}

#[derive(Debug, Deserialize)]
struct FileInfo {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    size: u64,
}

pub(crate) struct Parsed {
    pub envelope: Envelope,
    /// `D`, `G`, `O`, `P` if the event says.
    pub channel_type: Option<String>,
}

/// Parse a `posted` / `post_edited` event; `None` for other events, system posts and the
/// agent's own posts.
pub(crate) fn parse(event: &Value, own_user_id: &str) -> Option<Parsed> {
    if event["event"] == "reaction_added" {
        return parse_reaction(event, own_user_id);
    }
    let kind = match event["event"].as_str()? {
        "posted" => MessageKind::Message,
        "post_edited" => MessageKind::Edit,
        _ => return None,
    };
    let data = &event["data"];
    // `post` (and `mentions`) are JSON encoded as strings.
    let post: Post = serde_json::from_str(data["post"].as_str()?).ok()?;
    if post.user_id == own_user_id || !post.kind.is_empty() {
        return None;
    }
    let props = &post.props;
    let from_bot = matches!(&props["from_bot"], Value::String(s) if s == "true")
        || props["from_bot"] == Value::Bool(true);
    let is_agent = props.get(AGENT_MARKER).is_some();
    let display_name = data["sender_name"]
        .as_str()
        .map(|n| n.trim_start_matches('@').to_owned())
        .filter(|n| !n.is_empty());
    let mentions: Vec<String> = data["mentions"]
        .as_str()
        .and_then(|m| serde_json::from_str(m).ok())
        .unwrap_or_default();

    let mut text = post.message;
    if text.trim().is_empty()
        && let Some(f) = post.metadata.files.first()
    {
        let label = if f.mime_type.starts_with("image/") {
            "image"
        } else {
            "file"
        };
        text = format!("[{label}: {}]", f.name);
    }
    let mut content = Content::text(text);
    for f in post.metadata.files {
        content = content.with_attachment(Attachment {
            kind: if f.mime_type.starts_with("image/") {
                AttachmentKind::Image
            } else {
                AttachmentKind::File
            },
            mime: (!f.mime_type.is_empty()).then_some(f.mime_type),
            size: Some(f.size),
            name: f.name,
            source: serde_json::json!({ "file_id": f.id }),
        });
    }
    if kind == MessageKind::Message
        && let Some(payload) = props.get(PAYLOAD_FIELD)
    {
        content = content.with_payload(payload.clone());
    }
    let sender = Sender {
        id: post.user_id,
        display_name,
        is_bot: from_bot || is_agent,
    };
    let mut envelope = Envelope::new(
        post.id,
        MATTERMOST_CHANNEL,
        post.channel_id,
        sender,
        content,
    )
    .with_kind(kind)
    .with_mentions(mentions);
    if !post.root_id.is_empty() {
        envelope.thread = Some(post.root_id.into());
    }
    if let Some(ts) = chrono_from_ms(post.create_at) {
        envelope.timestamp = ts;
    }
    Some(Parsed {
        envelope,
        channel_type: data["channel_type"].as_str().map(str::to_owned),
    })
}

#[derive(Debug, Deserialize)]
struct ReactionData {
    user_id: String,
    post_id: String,
    emoji_name: String,
    #[serde(default)]
    channel_id: String,
    #[serde(default)]
    create_at: i64,
}

/// `reaction_added` → a reaction envelope (`key` is the emoji name, e.g. `white_check_mark`).
fn parse_reaction(event: &Value, own_user_id: &str) -> Option<Parsed> {
    let r: ReactionData = serde_json::from_str(event["data"]["reaction"].as_str()?).ok()?;
    if r.user_id == own_user_id {
        return None;
    }
    let channel = if r.channel_id.is_empty() {
        event["broadcast"]["channel_id"].as_str()?.to_owned()
    } else {
        r.channel_id
    };
    let sender = Sender {
        id: r.user_id.clone(),
        display_name: None,
        is_bot: false,
    };
    let id = format!(
        "reaction:{}:{}:{}:{}",
        r.post_id, r.user_id, r.emoji_name, r.create_at
    );
    let mut envelope = Envelope::new(
        id,
        MATTERMOST_CHANNEL,
        channel,
        sender,
        Content::text(r.emoji_name.clone()),
    )
    .with_reaction(r.post_id, r.emoji_name);
    if let Some(ts) = chrono_from_ms(r.create_at) {
        envelope.timestamp = ts;
    }
    Some(Parsed {
        envelope,
        channel_type: None,
    })
}

fn chrono_from_ms(ms: i64) -> Option<agent_core::Timestamp> {
    agent_core::Timestamp::from_timestamp_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn posted(post: Value, channel_type: &str, mentions: &[&str]) -> Value {
        json!({
            "event": "posted",
            "data": {
                "post": post.to_string(),
                "channel_type": channel_type,
                "sender_name": "@alice",
                "mentions": serde_json::to_string(mentions).unwrap(),
            }
        })
    }

    #[test]
    fn files_become_attachments() {
        let post = json!({"id":"p9","user_id":"u-alice","channel_id":"c1","message":"",
            "metadata":{"files":[{"id":"f1abc","name":"shot.png","mime_type":"image/png","size":1234}]}});
        let event = json!({"event":"posted","data":{"post": post.to_string(), "channel_type":"D"}});
        let env = parse(&event, "u-bot").unwrap().envelope;
        assert_eq!(env.content.text, "[image: shot.png]");
        let a = &env.content.attachments[0];
        assert_eq!(
            (a.kind, a.name.as_str(), a.size),
            (AttachmentKind::Image, "shot.png", Some(1234))
        );
        assert_eq!(a.source, json!({"file_id": "f1abc"}));
    }

    #[test]
    fn parses_a_dm_post() {
        let ev = posted(
            json!({"id":"p1","user_id":"u-alice","channel_id":"c1","message":"hi","props":{},"create_at":1795877594130_i64}),
            "D",
            &[],
        );
        let p = parse(&ev, "u-bot").unwrap();
        assert_eq!(p.channel_type.as_deref(), Some("D"));
        let e = p.envelope;
        assert_eq!(
            (
                e.id.as_str(),
                e.conversation.as_str(),
                e.content.text.as_str()
            ),
            ("p1", "c1", "hi")
        );
        assert_eq!(e.sender.display_name.as_deref(), Some("alice"));
        assert!(!e.sender.is_bot && e.thread.is_none());
        assert_eq!(e.timestamp.timestamp_millis(), 1795877594130);
    }

    #[test]
    fn channel_posts_carry_mentions_threads_and_agent_payloads() {
        let ev = posted(
            json!({"id":"p2","user_id":"u-peer","channel_id":"c2","root_id":"p0","message":"🤖 task",
                   "props":{"io.baseagent.agent":true,"io.baseagent.payload":{"v":1,"kind":"task"}}}),
            "O",
            &["u-bot"],
        );
        let e = parse(&ev, "u-bot").unwrap().envelope;
        assert_eq!(e.mentions, vec!["u-bot".to_owned()]);
        assert_eq!(e.thread.as_ref().map(|t| t.as_str()), Some("p0"));
        assert!(e.sender.is_bot);
        assert_eq!(e.content.payload.unwrap()["kind"], "task");
    }

    #[test]
    fn reactions() {
        let reaction = json!({"user_id":"u-root","post_id":"p9","emoji_name":"white_check_mark","channel_id":"c1","create_at":1});
        let ev = json!({"event":"reaction_added","data":{"reaction": reaction.to_string()}});
        let e = parse(&ev, "u-bot").unwrap().envelope;
        assert_eq!(e.kind, MessageKind::Reaction);
        let r = e.reaction.unwrap();
        assert_eq!((r.to.as_str(), r.key.as_str()), ("p9", "white_check_mark"));
        assert_eq!(e.conversation.as_str(), "c1");
        let own = json!({"event":"reaction_added","data":{"reaction": json!({"user_id":"u-bot","post_id":"p","emoji_name":"x"}).to_string()}});
        assert!(parse(&own, "u-bot").is_none());
    }

    #[test]
    fn skips_own_system_and_other_events_and_marks_edits() {
        let own = posted(
            json!({"id":"p","user_id":"u-bot","channel_id":"c","message":"x"}),
            "D",
            &[],
        );
        assert!(parse(&own, "u-bot").is_none());
        let system = posted(
            json!({"id":"p","user_id":"u","channel_id":"c","message":"joined","type":"system_join_channel"}),
            "O",
            &[],
        );
        assert!(parse(&system, "u-bot").is_none());
        assert!(parse(&json!({"event":"typing","data":{}}), "u-bot").is_none());
        let mut edited = posted(
            json!({"id":"p","user_id":"u","channel_id":"c","message":"x","props":{"from_bot":"true"}}),
            "D",
            &[],
        );
        edited["event"] = json!("post_edited");
        let e = parse(&edited, "u-bot").unwrap().envelope;
        assert_eq!(e.kind, MessageKind::Edit);
        assert!(e.sender.is_bot, "from_bot posts are bots");
    }
}
