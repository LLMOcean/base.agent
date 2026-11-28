#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers may panic

use std::sync::Arc;
use std::time::Duration;

use agent::{EchoAgent, EchoConfig};
use agent_core::{AgentIdentity, ChannelAdapter, Content, Envelope, Sender};
use agent_runtime::config::RuntimeConfig;
use channel_cli::{MemoryChannel, MemoryHandle};
use tokio_util::sync::CancellationToken;

const BOT: &str = "@echo:example.org";

fn identity() -> AgentIdentity {
    AgentIdentity {
        id: "echo-agent".into(),
        name: "Echo".into(),
        user_ids: vec![BOT.into()],
    }
}

fn user() -> Sender {
    Sender {
        id: "@alice:example.org".into(),
        display_name: None,
        is_bot: false,
    }
}

fn msg(id: &str, text: &str) -> Envelope {
    Envelope::new(id, "mem", "room-1", user(), Content::text(text))
}

async fn start(prefix: &str) -> (MemoryHandle, CancellationToken, tokio::task::JoinHandle<()>) {
    let (channel, handle) = MemoryChannel::new("mem");
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel];
    let shutdown = CancellationToken::new();
    let config = EchoConfig {
        prefix: prefix.into(),
    };
    let token = shutdown.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<EchoAgent>(
            identity(),
            config,
            channels,
            RuntimeConfig::default(),
            token,
        )
        .await
        .unwrap();
    });
    (handle, shutdown, task)
}

async fn next_text(h: &mut MemoryHandle) -> String {
    tokio::time::timeout(Duration::from_secs(5), h.recv())
        .await
        .expect("timed out waiting for reply")
        .expect("channel closed")
        .content
        .text
}

#[tokio::test]
async fn echoes_direct_messages_and_commands() {
    let (mut h, shutdown, task) = start("> ").await;

    h.inject(msg("1", "hello").direct(true)).await;
    assert_eq!(next_text(&mut h).await, "> hello");

    h.inject(msg("2", "!echo from a command")).await;
    assert_eq!(next_text(&mut h).await, "> from a command");

    h.inject(msg("3", "hey bot").with_mentions(vec![BOT.into()]))
        .await;
    assert_eq!(next_text(&mut h).await, "> hey bot");

    h.inject(msg("4", "/help")).await;
    assert!(next_text(&mut h).await.contains("Echo Agent"));

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn ignores_unaddressed_and_own_messages() {
    let (mut h, shutdown, task) = start("").await;

    // Group message, not addressed to the agent: no reply.
    h.inject(msg("1", "just chatting")).await;
    // Own message, even if direct: no reply.
    let own = Sender {
        id: BOT.into(),
        display_name: None,
        is_bot: true,
    };
    h.inject(Envelope::new("2", "mem", "room-1", own, Content::text("loop?")).direct(true))
        .await;
    // A marker message proves the two above were processed without replies.
    h.inject(msg("3", "!echo marker")).await;
    assert_eq!(next_text(&mut h).await, "marker");
    assert!(h.try_recv().is_none());

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn stops_when_channels_finish() {
    let (mut h, _shutdown, task) = start("").await;
    h.close_inbound();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("runtime did not stop")
        .unwrap();
}
