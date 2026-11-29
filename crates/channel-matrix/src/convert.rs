//! Matrix event ⇄ envelope conversion.

use agent_core::{
    Attachment, AttachmentKind, Content, Envelope, MessageKind, Outgoing, Result, Sender,
};
use matrix_sdk::Room;
use matrix_sdk::ruma::events::relation::{InReplyTo, Reply, Thread};
use matrix_sdk::ruma::events::room::message::{
    MessageType, OriginalSyncRoomMessageEvent, Relation, RoomMessageEventContentWithoutRelation,
};
use matrix_sdk::ruma::{EventId, OwnedEventId};

use crate::{AGENT_MARKER, MATRIX_CHANNEL, PAYLOAD_KEY, err};

/// Fields our adapter adds to `m.room.message` content, read from the raw event (the typed
/// event drops unknown fields).
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Extras {
    /// `io.baseagent.payload`: structured agent-to-agent content.
    pub payload: Option<serde_json::Value>,
    /// `io.baseagent.agent`: the sender is a base-agent agent.
    pub from_agent: bool,
}

impl Extras {
    pub(crate) fn from_raw(raw: &serde_json::value::RawValue) -> Self {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(raw.get()) else {
            return Self::default();
        };
        let content = &event["content"];
        Self {
            payload: content.get(PAYLOAD_KEY).cloned(),
            from_agent: content.get(AGENT_MARKER).is_some(),
        }
    }
}

/// Outgoing content as JSON, with our extra fields added (marker always, payload if any).
pub(crate) fn content_json(
    content: &matrix_sdk::ruma::events::room::message::RoomMessageEventContent,
    payload: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    let mut json = serde_json::to_value(content).map_err(err)?;
    let obj = json
        .as_object_mut()
        .ok_or_else(|| err("message content is not an object"))?;
    obj.insert(AGENT_MARKER.into(), serde_json::json!(true));
    if let Some(payload) = payload {
        obj.insert(PAYLOAD_KEY.into(), payload.clone());
    }
    Ok(json)
}

/// Text body of supported message types; `None` for media and other types (ignored for now).
/// Text, whether it's a notice, and the attachment (images and files).
fn body(msgtype: &MessageType) -> Option<(String, bool, Option<Attachment>)> {
    let media = |kind, name: &str, caption: Option<&str>, mime, size: Option<u64>, source| {
        let label = match kind {
            AttachmentKind::Image => "image",
            AttachmentKind::File => "file",
        };
        let attachment = Attachment {
            kind,
            name: name.to_owned(),
            mime,
            size,
            source,
        };
        let text = caption.map_or_else(|| format!("[{label}: {name}]"), ToOwned::to_owned);
        Some((text, false, Some(attachment)))
    };
    match msgtype {
        MessageType::Text(t) => Some((t.body.clone(), false, None)),
        MessageType::Notice(n) => Some((n.body.clone(), true, None)),
        MessageType::Emote(e) => Some((e.body.clone(), false, None)),
        MessageType::Image(i) => media(
            AttachmentKind::Image,
            i.filename(),
            i.caption(),
            i.info.as_ref().and_then(|x| x.mimetype.clone()),
            i.info.as_ref().and_then(|x| x.size).map(u64::from),
            serde_json::to_value(&i.source).ok()?,
        ),
        MessageType::File(f) => media(
            AttachmentKind::File,
            f.filename(),
            f.caption(),
            f.info.as_ref().and_then(|x| x.mimetype.clone()),
            f.info.as_ref().and_then(|x| x.size).map(u64::from),
            serde_json::to_value(&f.source).ok()?,
        ),
        _ => None,
    }
}

/// A room with at most two joined members (the agent and one person) counts as direct.
pub(crate) async fn is_direct(room: &Room) -> bool {
    room.joined_members_count() <= 2 || room.is_direct().await.unwrap_or(false)
}

/// Convert a Matrix message into an envelope. Returns `None` for unsupported message types.
pub(crate) async fn envelope(
    ev: &OriginalSyncRoomMessageEvent,
    extras: Extras,
    room: &Room,
) -> Option<Envelope> {
    let mut kind = MessageKind::Message;
    let mut thread = None;
    let mut reply_to = None;
    let mut msgtype = &ev.content.msgtype;

    match &ev.content.relates_to {
        Some(Relation::Replacement(r)) => {
            kind = MessageKind::Edit;
            msgtype = &r.new_content.msgtype;
        }
        Some(Relation::Thread(t)) => {
            thread = Some(t.event_id.to_string());
            if !t.is_falling_back {
                reply_to = t.in_reply_to.as_ref().map(|r| r.event_id.to_string());
            }
        }
        Some(Relation::Reply(r)) => reply_to = Some(r.in_reply_to.event_id.to_string()),
        _ => {}
    }
    let (text, is_notice, attachment) = body(msgtype)?;

    let display_name = match room.get_member_no_sync(&ev.sender).await {
        Ok(Some(member)) => member.display_name().map(ToOwned::to_owned),
        _ => None,
    };
    let sender = Sender {
        id: ev.sender.to_string(),
        display_name,
        // Matrix has no bot flag: our agents mark their messages; `m.notice` is the
        // convention for other automated senders.
        is_bot: is_notice || extras.from_agent,
    };
    let mentions = ev
        .content
        .mentions
        .as_ref()
        .map(|m| m.user_ids.iter().map(ToString::to_string).collect())
        .unwrap_or_default();

    let mut env = Envelope::new(
        ev.event_id.to_string(),
        MATRIX_CHANNEL,
        room.room_id().to_string(),
        sender,
        {
            let mut content = match extras.payload {
                Some(payload) if kind == MessageKind::Message => {
                    Content::text(text).with_payload(payload)
                }
                _ => Content::text(text),
            };
            if let Some(a) = attachment {
                content = content.with_attachment(a);
            }
            content
        },
    )
    .direct(is_direct(room).await)
    .with_kind(kind)
    .with_mentions(mentions);
    env.thread = thread.map(Into::into);
    env.reply_to = reply_to.map(Into::into);
    if let Some(ts) = ev.origin_server_ts.to_system_time() {
        env.timestamp = ts.into();
    }
    Some(env)
}

/// Relation for an outgoing message: stay in the thread if there is one; in group rooms quote
/// the message being answered; in direct rooms just send.
pub(crate) fn relation_for(
    out: &Outgoing,
    direct: bool,
) -> Result<Option<Relation<RoomMessageEventContentWithoutRelation>>> {
    let parse = |id: &str| -> Result<OwnedEventId> { EventId::parse(id).map_err(err) };
    let reply_to = out
        .reply_to
        .as_ref()
        .map(|id| parse(id.as_str()))
        .transpose()?;
    if let Some(root) = &out.thread {
        let root = parse(root.as_str())?;
        let latest = reply_to.unwrap_or_else(|| root.clone());
        return Ok(Some(Relation::Thread(Thread::plain(root, latest))));
    }
    match reply_to {
        Some(id) if !direct => Ok(Some(Relation::Reply(Reply::new(InReplyTo::new(id))))),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{Content, Outgoing};

    const ROOT: &str = "$root:localhost";
    const MSG: &str = "$msg:localhost";

    fn out(thread: Option<&str>, reply_to: Option<&str>) -> Outgoing {
        let mut o = Outgoing::new("!room:localhost", Content::text("hi"));
        o.thread = thread.map(Into::into);
        o.reply_to = reply_to.map(Into::into);
        o
    }

    #[test]
    fn threads_are_kept() {
        let rel = relation_for(&out(Some(ROOT), Some(MSG)), true).unwrap();
        let Some(Relation::Thread(t)) = rel else {
            panic!("expected thread relation, got {rel:?}");
        };
        assert_eq!(t.event_id.as_str(), ROOT);
        assert_eq!(t.in_reply_to.unwrap().event_id.as_str(), MSG);
    }

    #[test]
    fn group_rooms_reply_direct_rooms_dont() {
        assert!(matches!(
            relation_for(&out(None, Some(MSG)), false).unwrap(),
            Some(Relation::Reply(_))
        ));
        assert!(relation_for(&out(None, Some(MSG)), true).unwrap().is_none());
        assert!(relation_for(&out(None, None), false).unwrap().is_none());
    }

    #[test]
    fn invalid_event_ids_are_errors() {
        assert!(relation_for(&out(None, Some("not-an-event-id")), false).is_err());
    }
}
