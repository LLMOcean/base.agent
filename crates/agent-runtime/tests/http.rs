#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers may panic

//! HTTP endpoints: health, readiness, agent card, metrics.

use std::sync::Arc;
use std::time::Duration;

use agent_core::prelude::*;
use agent_runtime::Settings;
use agent_runtime::config::HttpConfig;
use channel_cli::MemoryChannel;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

struct Echo;
#[derive(Default, Deserialize)]
struct NoConfig {}

struct EchoHandler;
#[async_trait]
impl Handler for EchoHandler {
    async fn handle(&self, _ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        Ok(Reply::text(msg.content.text.clone()))
    }
}

#[async_trait]
impl Agent for Echo {
    type Config = NoConfig;
    async fn init(_: NoConfig, _: &InitContext) -> Result<Self> {
        Ok(Echo)
    }
    fn card(&self) -> AgentCard {
        AgentCard {
            name: "HTTP Test Agent".into(),
            description: "test".into(),
            version: "1.2.3".into(),
            skills: vec![Skill::new("echo", "Echo", "Echoes")],
        }
    }
    fn routes(&self, r: &mut Router) {
        r.mention(EchoHandler);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Minimal HTTP/1.1 GET; returns (status, body).
async fn get(port: u16, path: &str) -> Option<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.ok()?;
    let status = raw.split_whitespace().nth(1)?.parse().ok()?;
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b.to_owned())?;
    Some((status, body))
}

async fn wait_for(port: u16, path: &str, status: u16) -> String {
    for _ in 0..100 {
        if let Some((s, body)) = get(port, path).await
            && s == status
        {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{path} never returned {status}");
}

#[tokio::test]
async fn health_readiness_card_and_metrics() {
    let port = free_port();
    let (channel, mut h) = MemoryChannel::new("mem");
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel];
    let settings = Settings {
        http: HttpConfig {
            enabled: true,
            bind: format!("127.0.0.1:{port}"),
        },
        ..Settings::default()
    };
    let identity = AgentIdentity {
        id: "http-test".into(),
        name: "HTTP".into(),
        user_ids: vec!["@me:x".into()],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<Echo>(identity, NoConfig {}, channels, settings, token)
            .await
            .unwrap();
    });

    assert_eq!(wait_for(port, "/healthz", 200).await, "ok");
    let ready = wait_for(port, "/readyz", 200).await;
    assert!(
        ready.contains(r#""ready":true"#) && ready.contains(r#""mem":true"#),
        "{ready}"
    );

    let card: serde_json::Value =
        serde_json::from_str(&wait_for(port, "/.well-known/agent-card.json", 200).await).unwrap();
    assert_eq!(card["name"], "HTTP Test Agent");
    assert_eq!(card["version"], "1.2.3");
    assert_eq!(card["agent_id"], "http-test");
    assert_eq!(card["skills"][0]["id"], "echo");
    assert_eq!(card["channels"][0]["id"], "mem");

    // Traffic shows up in metrics: one reply, one duplicate, one own message.
    let sender = Sender {
        id: "@alice:x".into(),
        display_name: None,
        is_bot: false,
    };
    let me = Sender {
        id: "@me:x".into(),
        display_name: None,
        is_bot: false,
    };
    let msg = |id: &str, who: &Sender| {
        Envelope::new(
            id,
            "mem",
            "c",
            who.clone(),
            Content::text("secret-content-xyz"),
        )
        .direct(true)
    };
    h.inject(msg("1", &sender)).await;
    h.inject(msg("1", &sender)).await;
    h.inject(msg("2", &me)).await;
    h.inject(msg("3", &sender)).await;
    tokio::time::timeout(Duration::from_secs(5), h.recv())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), h.recv())
        .await
        .unwrap();

    let metrics = wait_for(port, "/metrics", 200).await;
    for line in [
        r#"agent_messages_received_total{channel="mem"} 4"#,
        r#"agent_messages_dropped_total{channel="mem",reason="duplicate"} 1"#,
        r#"agent_messages_dropped_total{channel="mem",reason="own_message"} 1"#,
        r#"agent_messages_handled_total{channel="mem",outcome="replied"} 2"#,
        "agent_active_conversations 1",
    ] {
        assert!(metrics.contains(line), "missing {line:?} in:\n{metrics}");
    }
    assert!(
        !metrics.contains("secret-content-xyz"),
        "message content leaked into metrics"
    );

    stop.cancel();
    task.await.unwrap();
    assert!(
        get(port, "/healthz").await.is_none(),
        "http server still running"
    );
}
