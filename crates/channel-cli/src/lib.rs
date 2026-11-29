//! Development channels.
//!
//! - [`CliChannel`]: chat with the agent in a terminal (stdin in, stdout out).
//! - [`MemoryChannel`]: inject messages and capture replies in tests.

mod memory;

pub use memory::{MemoryChannel, MemoryHandle};

use std::sync::atomic::{AtomicU64, Ordering};

use agent_core::{
    Capabilities, ChannelAdapter, ChannelId, Content, Envelope, MessageId, Outgoing, Result, Sender,
};
use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// Channel ID of [`CliChannel`].
pub const CLI_CHANNEL: &str = "cli";
/// The single conversation the CLI channel uses.
pub const CLI_CONVERSATION: &str = "terminal";

/// Terminal channel: each stdin line is a direct message from `local-user`; replies go to stdout.
/// Stops when stdin closes (EOF) or on shutdown.
pub struct CliChannel {
    agent_name: String,
    next_id: AtomicU64,
    stdout: Mutex<tokio::io::Stdout>,
}

impl CliChannel {
    /// Create a CLI channel; `agent_name` prefixes replies.
    pub fn new(agent_name: impl Into<String>) -> Self {
        Self {
            agent_name: agent_name.into(),
            next_id: AtomicU64::new(1),
            stdout: Mutex::new(tokio::io::stdout()),
        }
    }

    fn next_id(&self) -> MessageId {
        MessageId(format!(
            "cli-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed)
        ))
    }
}

#[async_trait]
impl ChannelAdapter for CliChannel {
    fn id(&self) -> ChannelId {
        CLI_CHANNEL.into()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::plain()
    }

    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()> {
        // Read stdin on a plain thread: a blocking read inside the tokio runtime would keep
        // the process from exiting on Ctrl-C. The thread ends with stdin or the process.
        let (line_tx, mut lines) = mpsc::channel::<std::io::Result<String>>(16);
        std::thread::Builder::new()
            .name("cli-stdin".into())
            .spawn(move || {
                for line in std::io::stdin().lines() {
                    if line_tx.blocking_send(line).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| agent_core::Error::channel(CLI_CHANNEL, e))?;

        loop {
            let line = tokio::select! {
                () = shutdown.cancelled() => break,
                line = lines.recv() => line,
            };
            let line = match line {
                Some(Ok(line)) => line,
                None => {
                    tracing::debug!("stdin closed");
                    break;
                }
                Some(Err(e)) => return Err(agent_core::Error::channel(CLI_CHANNEL, e)),
            };
            if line.trim().is_empty() {
                continue;
            }
            let sender = Sender {
                id: "local-user".into(),
                display_name: Some("you".into()),
                is_bot: false,
            };
            let env = Envelope::new(
                self.next_id(),
                CLI_CHANNEL,
                CLI_CONVERSATION,
                sender,
                Content::text(line),
            )
            .direct(true);
            if tx.send(env).await.is_err() {
                break; // runtime is gone
            }
        }
        Ok(())
    }

    async fn send(&self, out: Outgoing) -> Result<MessageId> {
        let text = format!("{}> {}\n", self.agent_name, out.content.text);
        let mut stdout = self.stdout.lock().await;
        stdout
            .write_all(text.as_bytes())
            .await
            .map_err(|e| agent_core::Error::channel(CLI_CHANNEL, e))?;
        stdout
            .flush()
            .await
            .map_err(|e| agent_core::Error::channel(CLI_CHANNEL, e))?;
        Ok(self.next_id())
    }
}
