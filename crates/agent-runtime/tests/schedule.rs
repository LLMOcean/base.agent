#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Scheduled events and the built-in reminder commands, end to end on a memory channel.

use std::sync::Arc;
use std::time::Duration;

use agent_core::prelude::*;
use agent_runtime::{ScheduleConfig, Settings};
use channel_cli::{MemoryChannel, MemoryHandle};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Default, Deserialize)]
struct NoConfig {}

struct Digest;

#[async_trait]
impl Handler for Digest {
    async fn handle(&self, _ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let event = msg.event.as_ref().expect("an event");
        assert_eq!(msg.kind, MessageKind::Event);
        Ok(Reply::text(format!(
            "digest for {} ({})",
            event.name,
            event.payload["schedule"].as_str().unwrap_or_default()
        )))
    }
}

struct Events;

#[async_trait]
impl Agent for Events {
    type Config = NoConfig;

    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(Self)
    }

    fn card(&self) -> AgentCard {
        AgentCard {
            name: "events".into(),
            description: String::new(),
            version: "0".into(),
            skills: vec![],
        }
    }

    fn routes(&self, r: &mut Router) {
        r.event("digest", Digest);
    }
}

fn start(settings: Settings) -> (MemoryHandle, CancellationToken, tokio::task::JoinHandle<()>) {
    let (channel, h) = MemoryChannel::new("mem");
    let identity = AgentIdentity {
        id: "events".into(),
        name: "Events".into(),
        user_ids: vec![],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<Events>(
            identity,
            NoConfig {},
            vec![channel as Arc<dyn ChannelAdapter>],
            settings,
            token,
        )
        .await
        .unwrap();
    });
    (h, stop, task)
}

async fn next(h: &mut MemoryHandle) -> Outgoing {
    tokio::time::timeout(Duration::from_secs(10), h.recv())
        .await
        .expect("no message within 10 s")
        .unwrap()
}

#[tokio::test]
async fn a_schedule_fires_an_event_into_its_conversation() {
    let settings = Settings {
        schedules: vec![ScheduleConfig {
            id: "digest".into(),
            cron: "* * * * * *".into(), // every second (seconds field optional)
            timezone: "Europe/Berlin".into(),
            channel: "mem".into(),
            conversation: "!team-room".into(),
        }],
        ..Settings::default()
    };
    let (mut h, stop, task) = start(settings);
    let out = next(&mut h).await;
    assert_eq!(out.content.text, "digest for digest (digest)");
    assert_eq!(out.conversation.as_str(), "!team-room");
    stop.cancel();
    task.await.unwrap();
}

fn dm(id: &str, user: &str, text: &str) -> Envelope {
    let sender = Sender {
        id: user.into(),
        display_name: None,
        is_bot: false,
    };
    Envelope::new(id, "mem", format!("dm-{user}"), sender, Content::text(text)).direct(true)
}

#[tokio::test]
async fn remind_list_cancel_and_deliver() {
    let mut settings = Settings::default();
    settings.reminders.enabled = true;
    let (mut h, stop, task) = start(settings);
    h.inject(dm("1", "@a:x", "!remind in 1s stretch")).await;
    assert!(
        next(&mut h)
            .await
            .content
            .text
            .starts_with("⏰ Reminder 1 set for")
    );
    h.inject(dm("2", "@a:x", "!remind in 2h call the bank"))
        .await;
    assert!(
        next(&mut h)
            .await
            .content
            .text
            .starts_with("⏰ Reminder 2 set")
    );
    h.inject(dm("3", "@a:x", "!remind tomorrow")).await;
    assert!(next(&mut h).await.content.text.starts_with("Usage"));

    // The 1 s reminder arrives in the same conversation.
    let fired = next(&mut h).await;
    assert_eq!(fired.content.text, "⏰ Reminder for @a:x: stretch");
    assert_eq!(fired.conversation.as_str(), "dm-@a:x");

    h.inject(dm("4", "@a:x", "!reminders")).await;
    let list = next(&mut h).await.content.text;
    assert!(
        list.starts_with("2 · ") && list.contains("call the bank"),
        "{list}"
    );
    h.inject(dm("5", "@b:x", "!reminders cancel 2")).await;
    assert_eq!(
        next(&mut h).await.content.text,
        "No such reminder.",
        "only the owner cancels"
    );
    h.inject(dm("6", "@a:x", "!reminders cancel 2")).await;
    assert_eq!(next(&mut h).await.content.text, "Cancelled.");
    h.inject(dm("7", "@a:x", "!remind in 900h too late")).await;
    assert!(next(&mut h).await.content.text.contains("up to 168 hours"));
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn invalid_schedules_stop_the_agent_with_a_clear_error() {
    let (channel, _h) = MemoryChannel::new("mem");
    let settings = Settings {
        schedules: vec![ScheduleConfig {
            id: "bad".into(),
            cron: "every monday".into(),
            timezone: "UTC".into(),
            channel: "mem".into(),
            conversation: "c".into(),
        }],
        ..Settings::default()
    };
    let identity = AgentIdentity {
        id: "e".into(),
        name: "e".into(),
        user_ids: vec![],
    };
    let err = agent_runtime::run_with::<Events>(
        identity,
        NoConfig {},
        vec![channel as Arc<dyn ChannelAdapter>],
        settings,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("schedules.bad: cron"), "{err}");
}
