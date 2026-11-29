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

use std::sync::atomic::Ordering;

use agent_context::{ContextStore, ConversationKey, Dedupe};
use agent_core::{
    Agent, AgentIdentity, AgentMessage, ChannelAdapter, ChannelId, Envelope, HistoryEntry,
    InitContext, MessageKind, MiddlewareStack, Outgoing, Reply, Router, TaskStatus, TurnContext,
};
use agent_telemetry::{Metrics, Outcome};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::approvals::ApprovalBroker;
use crate::config::{PipelineConfig, Settings};
use crate::http::{self, Status};
use crate::tasks::TaskBroker;

/// State shared by all conversation workers.
struct Shared {
    identity: Arc<AgentIdentity>,
    stack: MiddlewareStack,
    router: Router,
    context: ContextStore,
    permits: Semaphore,
    metrics: Arc<Metrics>,
    tasks: Arc<TaskBroker>,
    approvals: Arc<ApprovalBroker>,
    guards: Vec<Arc<dyn agent_core::OutboundGuard>>,
    channels: Arc<HashMap<ChannelId, Arc<dyn ChannelAdapter>>>,
    reminders: Option<Arc<agent_core::Reminders>>,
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
    run_inner(
        identity,
        channels,
        settings,
        shutdown,
        |identity, recorder| async move {
            A::init(
                agent_config,
                &InitContext::new(identity).with_recorder(recorder),
            )
            .await
        },
    )
    .await
}

/// Like [`run_with`], for an agent that is already built (tests and evals that construct the
/// agent themselves, e.g. with a mock model). `Agent::init` is not called.
pub async fn run_built<A: Agent>(
    agent: A,
    identity: AgentIdentity,
    channels: Vec<Arc<dyn ChannelAdapter>>,
    settings: Settings,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    run_inner(identity, channels, settings, shutdown, |_, _| async move {
        Ok(agent)
    })
    .await
}

async fn run_inner<A, F, Fut>(
    identity: AgentIdentity,
    channels: Vec<Arc<dyn ChannelAdapter>>,
    settings: Settings,
    shutdown: CancellationToken,
    make_agent: F,
) -> anyhow::Result<()>
where
    A: Agent,
    F: FnOnce(AgentIdentity, Arc<dyn agent_core::Recorder>) -> Fut,
    Fut: std::future::Future<Output = agent_core::Result<A>>,
{
    let Settings {
        runtime,
        pipeline,
        context,
        http: http_cfg,
        access,
        guardrails,
        schedules,
        reminders,
    } = settings;

    // HTTP first, so liveness and metrics are available while channels connect.
    let metrics = Arc::new(Metrics::new());
    let status = Status::new(channels.clone(), Arc::clone(&metrics));
    let http_stop = CancellationToken::new();
    let http_task = if http_cfg.enabled {
        Some(
            http::serve(&http_cfg, Arc::clone(&status), http_stop.clone())
                .await?
                .1,
        )
    } else {
        None
    };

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
    let recorder: Arc<dyn agent_core::Recorder> = Arc::new(MetricsRecorder(Arc::clone(&metrics)));
    let agent = make_agent((*identity).clone(), recorder).await?;
    let card = agent.card();

    let mut router = Router::new();
    agent.routes(&mut router);
    // Built-in reminder commands, unless the agent has its own.
    let reminder_store = reminders.store();
    if reminder_store.is_some() {
        if !router.command_names().contains(&"remind") {
            router.command("remind", crate::schedule::RemindCommand);
        }
        if !router.command_names().contains(&"reminders") {
            router.command("reminders", crate::schedule::RemindersCommand);
        }
    }
    let access_policy = agent_core::AccessPolicy::new(access.clone());
    router.set_access(access);
    // Built-in guardrails first, then the agent's own middleware and guards.
    let mut stack = MiddlewareStack::new();
    let mut guards = crate::guardrails::install(&guardrails, &mut stack)?;
    agent.middleware(&mut stack);
    guards.extend(agent.outbound_guards());

    let registry: HashMap<ChannelId, Arc<dyn ChannelAdapter>> =
        channels.iter().map(|c| (c.id(), Arc::clone(c))).collect();
    let schedules =
        crate::schedule::parse(&schedules, &registry.keys().cloned().collect::<Vec<_>>())?;

    let card_value = card_json(&card, &identity, &channels);
    // Make the agent discoverable (Matrix: registry room). Not fatal: the agent still works.
    for channel in &channels {
        if let Err(e) = channel.publish_card(&card_value).await {
            tracing::warn!(channel = %channel.id(), error = %e, "publishing agent card failed");
        }
    }
    let _ = status.card.set(card_value);

    tracing::info!(
        agent = %identity.id,
        name = %card.name,
        version = %card.version,
        channels = ?registry.keys().map(ChannelId::as_str).collect::<Vec<_>>(),
        commands = ?router.command_names(),
        skills = ?router.task_names(),
        "agent started"
    );

    let shared = Arc::new(Shared {
        identity,
        stack,
        router,
        context: ContextStore::new(&context),
        permits: Semaphore::new(runtime.max_concurrency.max(1)),
        metrics,
        tasks: TaskBroker::new(registry.clone()),
        approvals: ApprovalBroker::new(access_policy, registry.clone()),
        guards,
        channels: Arc::new(registry.clone()),
        reminders: reminder_store,
    });

    // Channels → inbound queue.
    let (tx, rx) = mpsc::channel::<Envelope>(runtime.queue_size.max(1));
    // A channel failing for good stops the whole agent with an error, so a supervisor
    // (systemd, Docker, Kubernetes) restarts it instead of seeing a clean exit.
    let failure: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
    let mut adapters = JoinSet::new();
    for channel in channels {
        let tx = tx.clone();
        let token = shutdown.child_token();
        let stop_all = shutdown.clone();
        let failure = Arc::clone(&failure);
        adapters.spawn(async move {
            let id = channel.id();
            match channel.run(tx, token).await {
                Ok(()) => tracing::info!(channel = %id, "channel stopped"),
                Err(e) => {
                    tracing::error!(channel = %id, error = %e, "channel failed; stopping agent");
                    failure
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_or_insert(format!("channel `{id}` failed: {e}"));
                    stop_all.cancel();
                }
            }
        });
    }
    // Schedules feed the same queue (they stop with the agent).
    for schedule in schedules {
        tokio::spawn(schedule.run(tx.clone(), shutdown.child_token()));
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
    status.ready.store(true, Ordering::Release);
    let mut workers = dispatcher.run(rx, shutdown.clone()).await;

    // Shutdown: stop channels, let workers finish queued and in-flight messages.
    status.ready.store(false, Ordering::Release);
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
    http_stop.cancel();
    if let Some(task) = http_task {
        let _ = task.await;
    }
    let failure = failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(failure) = failure {
        tracing::error!(%failure, "agent stopped after a channel failure");
        anyhow::bail!(failure);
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
        let metrics = &self.shared.metrics;
        metrics.received(env.channel.as_str());
        if !self.dedupe.first_seen(&env.channel, &env.id) {
            tracing::debug!(msg_id = %env.id, channel = %env.channel, "duplicate dropped");
            metrics.dropped(env.channel.as_str(), "duplicate");
            return;
        }
        // Agent protocol messages skip the bot filter (agents are bots), but nothing else.
        let protocol = AgentMessage::from_content(&env.content);
        let rejected = if protocol.is_some() {
            protocol_rejection(&env, &self.shared.identity)
        } else {
            rejection(&env, &self.shared.identity, &self.filters)
        };
        if let Some(reason) = rejected {
            tracing::debug!(msg_id = %env.id, channel = %env.channel, reason, "message filtered");
            metrics.dropped(env.channel.as_str(), reason);
            return;
        }
        if let Some(AgentMessage::TaskStatus(status)) = protocol {
            let task_id = status.task_id.clone();
            if !self.shared.tasks.deliver(&env.sender.id, status) {
                tracing::debug!(task_id, sender = %env.sender.id, "unsolicited task status dropped");
                metrics.dropped(env.channel.as_str(), "unsolicited_status");
            }
            return;
        }
        // Decisions on approvals a handler is waiting for bypass the (busy) conversation worker.
        if self.shared.approvals.deliver(&env).await {
            return;
        }
        let Some(channel) = self.registry.get(&env.channel).cloned() else {
            tracing::warn!(channel = %env.channel, "message from unregistered channel dropped");
            metrics.dropped(env.channel.as_str(), "unknown_channel");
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
        self.shared
            .metrics
            .dropped(env.channel.as_str(), "worker_unavailable");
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

/// Filters for agent protocol messages (tasks, statuses): own and edited ones are dropped.
fn protocol_rejection(env: &Envelope, identity: &AgentIdentity) -> Option<&'static str> {
    if identity.user_ids.contains(&env.sender.id) {
        return Some("own_message");
    }
    if env.kind == MessageKind::Edit {
        return Some("edit");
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
    let _active = shared.metrics.conversation();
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
        let _in_flight = shared.metrics.in_flight();
        let started = Instant::now();

        let history = shared.context.recent(key);
        // Reactions and system events aren't conversation.
        if !matches!(env.kind, MessageKind::Reaction | MessageKind::Event) {
            shared.context.push(key, HistoryEntry::inbound(&env));
        }

        let tasks: Arc<dyn agent_core::TaskClient> = Arc::clone(&shared.tasks) as _;
        let mut ctx = TurnContext::new(Arc::clone(&shared.identity), Arc::clone(channel))
            .with_history(history)
            .with_tasks(tasks)
            .with_approvals(Arc::clone(&shared.approvals) as _)
            .with_channels(Arc::clone(&shared.channels))
            .with_guards(shared.guards.clone());
        if let Some(r) = &shared.reminders {
            ctx = ctx.with_reminders(Arc::clone(r));
        }
        let task = match AgentMessage::from_content(&env.content) {
            Some(AgentMessage::Task(task)) => Some(task),
            _ => None,
        };
        ctx.task = task.clone();
        let reply = shared
            .stack
            .run(&mut ctx, &env, &shared.router)
            .instrument(tracing::info_span!("handle"))
            .await;
        // A task always gets a status back: the handler's result becomes its output.
        let reply = match &task {
            Some(task) => Ok(Reply::Message(
                AgentMessage::TaskStatus(task_status(task, reply)).to_content(),
            )),
            None => reply,
        };
        let outcome = match reply {
            Ok(Reply::None) => Outcome::NoReply,
            Ok(Reply::Message(content)) => {
                let mut out = Outgoing::reply_to(&env, content);
                if task.is_some() {
                    out = out.with_mentions(vec![env.sender.id.clone()]);
                }
                // Through the context: outbound guards apply, and it's recorded as sent.
                match ctx.send(out).instrument(tracing::info_span!("send")).await {
                    Ok(_) => Outcome::Replied,
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to send reply");
                        Outcome::SendFailed
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "handler failed");
                Outcome::HandlerFailed
            }
        };
        // Everything sent for this message (streamed replies, approvals, the reply) goes into
        // the conversation history, with edits applied.
        for (id, out) in ctx.sent_messages() {
            shared
                .context
                .push(key, HistoryEntry::outbound(&shared.identity, id, &out));
        }
        let elapsed = started.elapsed();
        shared
            .metrics
            .handled(env.channel.as_str(), outcome, elapsed.as_secs_f64());
        tracing::debug!(
            outcome = outcome.as_str(),
            command = ctx.command.as_ref().map(|c| c.name.as_str()),
            elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            "message handled"
        );
    }
    .instrument(span)
    .await;
}

/// Turn a task handler's result into the status sent back to the requester.
fn task_status(task: &agent_core::TaskRequest, reply: agent_core::Result<Reply>) -> TaskStatus {
    match reply {
        Ok(Reply::Message(content)) => {
            let output = content
                .payload
                .unwrap_or_else(|| serde_json::json!({ "text": content.text }));
            TaskStatus::completed(&task.task_id, output)
        }
        Ok(Reply::None) => TaskStatus::completed(&task.task_id, serde_json::Value::Null),
        Err(e) => {
            tracing::warn!(task_id = %task.task_id, error = %e, "task failed");
            TaskStatus::failed(&task.task_id, e.to_string())
        }
    }
}

/// The agent card as served at `/.well-known/agent-card.json`: the agent's own card plus its
/// identity and channels (A2A-card-shaped; extended in M5).
fn card_json(
    card: &agent_core::AgentCard,
    identity: &AgentIdentity,
    channels: &[Arc<dyn ChannelAdapter>],
) -> serde_json::Value {
    let mut value = serde_json::to_value(card).unwrap_or_default();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("agent_id".into(), identity.id.clone().into());
        obj.insert(
            "channels".into(),
            channels
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "id": c.id(),
                        "user_id": c.user_id(),
                        "capabilities": c.capabilities(),
                    })
                })
                .collect(),
        );
    }
    value
}

/// Prometheus-backed [`agent_core::Recorder`] for optional subsystems (LLM calls, tools).
struct MetricsRecorder(Arc<Metrics>);

impl agent_core::Recorder for MetricsRecorder {
    fn llm_request(&self, provider: &str, model: &str, outcome: &str, seconds: f64) {
        self.0.llm_request(provider, model, outcome, seconds);
    }

    fn llm_tokens(&self, model: &str, kind: &str, tokens: u64) {
        self.0.llm_tokens(model, kind, tokens);
    }

    fn llm_cost(&self, model: &str, usd: f64) {
        self.0.llm_cost(model, usd);
    }

    fn tool_call(&self, tool: &str, outcome: &str, seconds: f64) {
        self.0.tool_call(tool, outcome, seconds);
    }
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
