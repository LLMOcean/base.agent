//! Message flow:
//!
//! ```text
//! channels ──► inbound queue ──► dispatcher: dedupe → filters ──► per-conversation queue
//!                                                                     │
//!                         worker (one per active conversation, ordered, idle-timeout)
//!                                                                     │
//!          semaphore (max_concurrency) → history → middleware → router → reply → history
//! ```
//!
//! Ordering is guaranteed within a conversation; conversations run in parallel.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_context::{ContextStore, ConversationKey, Dedupe};
use agent_core::{
    Agent, AgentIdentity, ChannelAdapter, ChannelId, Envelope, HistoryEntry, InitContext,
    MessageKind, MiddlewareStack, Outgoing, Reply, Router, TurnContext,
};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::config::{PipelineConfig, Settings};

/// State shared by all conversation workers.
struct Shared {
    identity: Arc<AgentIdentity>,
    stack: MiddlewareStack,
    router: Router,
    context: ContextStore,
    permits: Semaphore,
}

/// Run an agent on the given channels until `shutdown` is cancelled or all channels finish.
///
/// This is what [`run`](crate::run) calls after loading config; tests call it directly with
/// in-memory channels.
pub async fn run_with<A: Agent>(
    identity: AgentIdentity,
    agent_config: A::Config,
    channels: Vec<Arc<dyn ChannelAdapter>>,
    settings: Settings,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let Settings {
        runtime,
        pipeline,
        context,
    } = settings;

    // Connect every channel first (fail fast) and learn the agent's own user IDs.
    let mut identity = identity;
    for channel in &channels {
        channel
            .connect()
            .await
            .map_err(|e| anyhow::anyhow!("connecting channel `{}`: {e}", channel.id()))?;
        if let Some(user_id) = channel.user_id()
            && !identity.user_ids.contains(&user_id)
        {
            identity.user_ids.push(user_id);
        }
    }

    let identity = Arc::new(identity);
    let agent = A::init(agent_config, &InitContext::new((*identity).clone())).await?;
    let card = agent.card();

    let mut router = Router::new();
    agent.routes(&mut router);
    let mut stack = MiddlewareStack::new();
    agent.middleware(&mut stack);

    let registry: HashMap<ChannelId, Arc<dyn ChannelAdapter>> =
        channels.iter().map(|c| (c.id(), Arc::clone(c))).collect();

    tracing::info!(
        agent = %identity.id,
        name = %card.name,
        version = %card.version,
        channels = ?registry.keys().map(ChannelId::as_str).collect::<Vec<_>>(),
        commands = ?router.command_names(),
        "agent started"
    );

    let shared = Arc::new(Shared {
        identity,
        stack,
        router,
        context: ContextStore::new(&context),
        permits: Semaphore::new(runtime.max_concurrency.max(1)),
    });

    // Channels → inbound queue.
    let (tx, rx) = mpsc::channel::<Envelope>(runtime.queue_size.max(1));
    let mut adapters = JoinSet::new();
    for channel in channels {
        let tx = tx.clone();
        let token = shutdown.child_token();
        adapters.spawn(async move {
            let id = channel.id();
            match channel.run(tx, token).await {
                Ok(()) => tracing::info!(channel = %id, "channel stopped"),
                Err(e) => tracing::error!(channel = %id, error = %e, "channel stopped with error"),
            }
        });
    }
    drop(tx); // the dispatcher ends once every channel has dropped its sender

    let dispatcher = Dispatcher {
        shared,
        registry,
        filters: pipeline.clone(),
        dedupe: Dedupe::new(
            Duration::from_secs(pipeline.dedupe_ttl_secs.max(1)),
            pipeline.dedupe_capacity,
        ),
        conversation_queue_size: runtime.conversation_queue_size.max(1),
        worker_idle: Duration::from_secs(runtime.worker_idle_secs.max(1)),
        conversations: HashMap::new(),
        workers: JoinSet::new(),
    };
    let mut workers = dispatcher.run(rx, shutdown.clone()).await;

    // Shutdown: stop channels, let workers finish queued and in-flight messages.
    shutdown.cancel();
    let timeout = Duration::from_secs(runtime.shutdown_timeout_secs);
    let drained = tokio::time::timeout(timeout, async {
        while workers.join_next().await.is_some() {}
        while adapters.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!("in-flight work did not finish within {timeout:?}; aborting");
        workers.abort_all();
        adapters.abort_all();
    }
    tracing::info!("agent stopped");
    Ok(())
}

struct Dispatcher {
    shared: Arc<Shared>,
    registry: HashMap<ChannelId, Arc<dyn ChannelAdapter>>,
    filters: PipelineConfig,
    dedupe: Dedupe,
    conversation_queue_size: usize,
    worker_idle: Duration,
    conversations: HashMap<ConversationKey, Slot>,
    workers: JoinSet<ConversationKey>,
}

/// A conversation's live worker: its queue and a token cancelled when the worker exits.
struct Slot {
    tx: mpsc::Sender<Envelope>,
    done: CancellationToken,
}

impl Dispatcher {
    /// Route inbound messages to conversation workers until shutdown or all channels end.
    /// Returns the still-running workers so the caller can drain them.
    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Envelope>,
        shutdown: CancellationToken,
    ) -> JoinSet<ConversationKey> {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                Some(done) = self.workers.join_next() => self.reap(done),
                env = rx.recv() => match env {
                    Some(env) => self.dispatch(env).await,
                    None => break,
                },
            }
        }
        // Dropping the senders lets each worker drain its queue and exit.
        self.conversations.clear();
        self.workers
    }

    async fn dispatch(&mut self, env: Envelope) {
        if !self.dedupe.first_seen(&env.channel, &env.id) {
            tracing::debug!(msg_id = %env.id, channel = %env.channel, "duplicate dropped");
            return;
        }
        if let Some(reason) = rejection(&env, &self.shared.identity, &self.filters) {
            tracing::debug!(msg_id = %env.id, channel = %env.channel, reason, "message filtered");
            return;
        }
        let Some(channel) = self.registry.get(&env.channel).cloned() else {
            tracing::warn!(channel = %env.channel, "message from unregistered channel dropped");
            return;
        };

        let key = ConversationKey::new(env.channel.clone(), env.conversation.clone());
        let mut env = env;
        // At most two attempts: the worker may have just exited on idle timeout.
        for _ in 0..2 {
            let sender = match self.conversations.get(&key) {
                Some(slot) if !slot.tx.is_closed() => slot.tx.clone(),
                existing => {
                    // A previous worker may still be draining; the new one waits for it so
                    // messages in this conversation stay in order.
                    let previous = existing.map(|slot| slot.done.clone());
                    let (tx, rx) = mpsc::channel(self.conversation_queue_size);
                    let done = CancellationToken::new();
                    self.workers.spawn(worker(
                        Arc::clone(&self.shared),
                        Arc::clone(&channel),
                        key.clone(),
                        rx,
                        self.worker_idle,
                        previous,
                        done.clone(),
                    ));
                    self.conversations.insert(
                        key.clone(),
                        Slot {
                            tx: tx.clone(),
                            done,
                        },
                    );
                    tx
                }
            };
            match sender.send(env).await {
                Ok(()) => return,
                Err(mpsc::error::SendError(back)) => env = back,
            }
        }
        tracing::warn!(msg_id = %env.id, "conversation worker unavailable; message dropped");
    }

    /// Forget a finished worker's sender unless a new worker already replaced it.
    fn reap(&mut self, done: Result<ConversationKey, tokio::task::JoinError>) {
        match done {
            Ok(key) => {
                if self
                    .conversations
                    .get(&key)
                    .is_some_and(|slot| slot.tx.is_closed() && slot.done.is_cancelled())
                {
                    self.conversations.remove(&key);
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "conversation worker panicked");
                self.conversations
                    .retain(|_, slot| !slot.done.is_cancelled());
            }
        }
    }
}

/// Built-in inbound filters. Returns why a message is rejected, or `None` to accept it.
fn rejection(
    env: &Envelope,
    identity: &AgentIdentity,
    cfg: &PipelineConfig,
) -> Option<&'static str> {
    if identity.user_ids.contains(&env.sender.id) {
        return Some("own_message");
    }
    if cfg.ignore_edits && env.kind == MessageKind::Edit {
        return Some("edit");
    }
    if cfg.ignore_bots && env.sender.is_bot && !cfg.bot_allowlist.contains(&env.sender.id) {
        return Some("bot");
    }
    None
}

/// Processes one conversation's messages in order. Exits when its queue closes or after
/// `idle` without messages (the dispatcher starts a new worker on demand).
async fn worker(
    shared: Arc<Shared>,
    channel: Arc<dyn ChannelAdapter>,
    key: ConversationKey,
    mut rx: mpsc::Receiver<Envelope>,
    idle: Duration,
    previous: Option<CancellationToken>,
    done: CancellationToken,
) -> ConversationKey {
    let _done = done.drop_guard(); // cancelled on exit, even on panic
    if let Some(previous) = previous {
        previous.cancelled().await;
    }
    loop {
        match tokio::time::timeout(idle, rx.recv()).await {
            Ok(Some(env)) => process(&shared, &channel, &key, env).await,
            Ok(None) => break,
            Err(_) => {
                // Idle: refuse new messages, finish anything that raced in, then exit.
                rx.close();
                while let Ok(env) = rx.try_recv() {
                    process(&shared, &channel, &key, env).await;
                }
                break;
            }
        }
    }
    key
}

async fn process(
    shared: &Shared,
    channel: &Arc<dyn ChannelAdapter>,
    key: &ConversationKey,
    env: Envelope,
) {
    // Metadata only — never log message content (AGENTS.md hard rule 3).
    let span = tracing::info_span!(
        "message",
        msg_id = %env.id,
        channel = %env.channel,
        conversation = %env.conversation,
        sender = %env.sender.id,
    );
    async {
        let Ok(_permit) = shared.permits.acquire().await else {
            return; // semaphore closed: shutting down
        };
        let started = Instant::now();

        let history = shared.context.recent(key);
        shared.context.push(key, HistoryEntry::inbound(&env));

        let mut ctx = TurnContext::new(Arc::clone(&shared.identity), Arc::clone(channel))
            .with_history(history);
        let outcome = match shared.stack.run(&mut ctx, &env, &shared.router).await {
            Ok(Reply::None) => "no_reply",
            Ok(Reply::Message(content)) => {
                let out = Outgoing::reply_to(&env, content);
                match channel.send(out.clone()).await {
                    Ok(id) => {
                        shared
                            .context
                            .push(key, HistoryEntry::outbound(&shared.identity, id, &out));
                        "replied"
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to send reply");
                        "send_failed"
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "handler failed");
                "handler_failed"
            }
        };
        tracing::debug!(
            outcome,
            command = ctx.command.as_ref().map(|c| c.name.as_str()),
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "message handled"
        );
    }
    .instrument(span)
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{Content, Sender};

    fn identity() -> AgentIdentity {
        AgentIdentity {
            id: "a".into(),
            name: "A".into(),
            user_ids: vec!["@me:x".into()],
        }
    }

    fn from(id: &str, is_bot: bool) -> Envelope {
        let sender = Sender {
            id: id.into(),
            display_name: None,
            is_bot,
        };
        Envelope::new("1", "mem", "c", sender, Content::text("hi"))
    }

    #[test]
    fn filters() {
        let cfg = PipelineConfig {
            bot_allowlist: vec!["@peer:x".into()],
            ..PipelineConfig::default()
        };
        let me = identity();
        assert_eq!(
            rejection(&from("@me:x", false), &me, &cfg),
            Some("own_message")
        );
        assert_eq!(rejection(&from("@bot:x", true), &me, &cfg), Some("bot"));
        assert_eq!(rejection(&from("@peer:x", true), &me, &cfg), None);
        assert_eq!(rejection(&from("@alice:x", false), &me, &cfg), None);
        let edit = from("@alice:x", false).with_kind(MessageKind::Edit);
        assert_eq!(rejection(&edit, &me, &cfg), Some("edit"));

        let open = PipelineConfig {
            ignore_bots: false,
            ignore_edits: false,
            ..PipelineConfig::default()
        };
        assert_eq!(rejection(&from("@bot:x", true), &me, &open), None);
        assert_eq!(rejection(&edit, &me, &open), None);
        // Own messages are always dropped.
        assert_eq!(
            rejection(&from("@me:x", false), &me, &open),
            Some("own_message")
        );
    }
}
