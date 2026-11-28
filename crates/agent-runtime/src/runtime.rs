use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use agent_core::{
    Agent, AgentIdentity, ChannelAdapter, ChannelId, Envelope, InitContext, MiddlewareStack,
    Outgoing, Reply, Router, TurnContext,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::config::RuntimeConfig;

/// Run an agent on the given channels until `shutdown` is cancelled or all channels finish.
///
/// This is what [`run`](crate::run) calls after loading config; tests call it directly with
/// in-memory channels.
pub async fn run_with<A: Agent>(
    identity: AgentIdentity,
    agent_config: A::Config,
    channels: Vec<Arc<dyn ChannelAdapter>>,
    settings: RuntimeConfig,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let identity = Arc::new(identity);
    let agent = A::init(agent_config, &InitContext::new((*identity).clone())).await?;
    let card = agent.card();

    let mut router = Router::new();
    agent.routes(&mut router);
    let mut stack = MiddlewareStack::new();
    agent.middleware(&mut stack);

    let registry: HashMap<ChannelId, Arc<dyn ChannelAdapter>> =
        channels.iter().map(|c| (c.id(), Arc::clone(c))).collect();

    let (tx, mut rx) = mpsc::channel::<Envelope>(settings.queue_size.max(1));
    let mut adapters = JoinSet::new();
    for channel in channels {
        let tx = tx.clone();
        let token = shutdown.child_token();
        adapters.spawn(async move {
            let id = channel.id();
            if let Err(e) = channel.run(tx, token).await {
                tracing::error!(channel = %id, error = %e, "channel stopped with error");
            } else {
                tracing::info!(channel = %id, "channel stopped");
            }
        });
    }
    drop(tx); // the loop ends once every channel has dropped its sender

    tracing::info!(
        agent = %identity.id,
        name = %card.name,
        version = %card.version,
        channels = ?registry.keys().map(ChannelId::as_str).collect::<Vec<_>>(),
        commands = ?router.command_names(),
        "agent started"
    );

    // M0: messages are processed sequentially. Per-conversation queues come with the pipeline.
    loop {
        let env = tokio::select! {
            () = shutdown.cancelled() => break,
            env = rx.recv() => env,
        };
        let Some(env) = env else { break };
        let Some(channel) = registry.get(&env.channel).cloned() else {
            tracing::warn!(channel = %env.channel, "message from unregistered channel dropped");
            continue;
        };
        // Metadata only — never log message content (AGENTS.md hard rule 3).
        let span = tracing::info_span!(
            "message",
            msg_id = %env.id,
            channel = %env.channel,
            conversation = %env.conversation,
            sender = %env.sender.id,
        );
        handle_one(&identity, &stack, &router, channel, env)
            .instrument(span)
            .await;
    }

    shutdown.cancel();
    let timeout = Duration::from_secs(settings.shutdown_timeout_secs);
    if tokio::time::timeout(timeout, async {
        while adapters.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tracing::warn!("channels did not stop within {timeout:?}; aborting");
        adapters.abort_all();
    }
    tracing::info!("agent stopped");
    Ok(())
}

async fn handle_one(
    identity: &Arc<AgentIdentity>,
    stack: &MiddlewareStack,
    router: &Router,
    channel: Arc<dyn ChannelAdapter>,
    env: Envelope,
) {
    // Loop protection: never react to our own messages. (Moves into built-in middleware in M1.)
    if identity.user_ids.contains(&env.sender.id) {
        tracing::debug!("own message ignored");
        return;
    }

    let started = std::time::Instant::now();
    let mut ctx = TurnContext::new(Arc::clone(identity), Arc::clone(&channel));
    let reply = stack.run(&mut ctx, &env, router).await;
    let outcome = match reply {
        Ok(Reply::None) => "no_reply",
        Ok(Reply::Message(content)) => {
            match channel.send(Outgoing::reply_to(&env, content)).await {
                Ok(_) => "replied",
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
        elapsed_ms = started.elapsed().as_millis() as u64,
        "message handled"
    );
}
