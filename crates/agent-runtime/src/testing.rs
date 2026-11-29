//! Helpers for end-to-end tests of agents (also usable in forks).
//!
//! [`start_ready`] runs an agent in-process and returns only once `/readyz` reports every channel
//! ready (connected, synced, subscribed). Tests must not use fixed sleeps instead: channels only
//! handle messages sent after they are ready (Matrix skips anything older than its start), so a
//! message sent too early is legitimately ignored and the test flakes on slow machines.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_core::{Agent, AgentIdentity, ChannelAdapter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::Settings;
use crate::config::HttpConfig;

/// An agent running in the background.
pub struct RunningAgent {
    pub stop: CancellationToken,
    pub task: tokio::task::JoinHandle<anyhow::Result<()>>,
    /// Port of the HTTP endpoints (`/readyz`, `/metrics`, ...).
    pub http_port: u16,
}

impl RunningAgent {
    /// Stop the agent and wait for it to finish.
    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.stop.cancel();
        self.task.await?
    }
}

/// Start `A` with `channels`, enabling the HTTP endpoints on a free local port, and wait until
/// `/readyz` returns 200 (up to `timeout`).
pub async fn start_ready<A: Agent>(
    identity: AgentIdentity,
    config: A::Config,
    channels: Vec<Arc<dyn ChannelAdapter>>,
    mut settings: Settings,
    timeout: Duration,
) -> anyhow::Result<RunningAgent>
where
    A::Config: 'static,
{
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    settings.http = HttpConfig {
        enabled: true,
        bind: format!("127.0.0.1:{port}"),
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        crate::run_with::<A>(identity, config, channels, settings, token).await
    });
    let deadline = Instant::now() + timeout;
    loop {
        if task.is_finished() {
            return Err(match task.await {
                Ok(Err(e)) => e.context("agent stopped before it was ready"),
                Ok(Ok(())) => anyhow::anyhow!("agent stopped before it was ready"),
                Err(e) => anyhow::anyhow!("agent task failed: {e}"),
            });
        }
        if readyz_ok(port).await {
            return Ok(RunningAgent {
                stop,
                task,
                http_port: port,
            });
        }
        if Instant::now() > deadline {
            stop.cancel();
            anyhow::bail!("agent not ready within {timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `GET /readyz` returns 200.
async fn readyz_ok(port: u16) -> bool {
    let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else {
        return false;
    };
    let request = "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).await.is_ok() && &head[9..12] == b"200"
}
