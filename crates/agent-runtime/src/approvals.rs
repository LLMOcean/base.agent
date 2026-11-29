//! Approvals a handler is waiting for (e.g. an LLM tool call). The dispatcher hands decisions
//! (reactions on the request, `!approve <id>` / `!deny <id>`) straight to the waiting handler:
//! that conversation's worker is busy running it, so queueing them there would deadlock.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use agent_core::approval::approval_timeout;
use agent_core::{
    AccessPolicy, ApprovalClient, ApprovalDecision, ApprovalWait, ChannelAdapter, ChannelId,
    Content, Envelope, MessageKind, Outgoing, Result,
};
use async_trait::async_trait;
use tokio::sync::oneshot;

enum Outcome {
    /// Not about a pending approval: route it as usual.
    NotOurs,
    Consumed,
    /// An explicit `!approve`/`!deny` from someone who may not decide.
    Refused,
}

struct Waiter {
    wait: ApprovalWait,
    tx: oneshot::Sender<ApprovalDecision>,
}

pub(crate) struct ApprovalBroker {
    policy: AccessPolicy,
    channels: HashMap<ChannelId, Arc<dyn ChannelAdapter>>,
    pending: Mutex<HashMap<String, Waiter>>,
}

impl ApprovalBroker {
    pub fn new(
        policy: AccessPolicy,
        channels: HashMap<ChannelId, Arc<dyn ChannelAdapter>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            policy,
            channels,
            pending: Mutex::default(),
        })
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<String, Waiter>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// If `env` decides a pending approval, deliver it and return `true` (the message is
    /// consumed). Messages about nothing pending return `false` and are routed as usual.
    pub async fn deliver(&self, env: &Envelope) -> bool {
        match self.decide(env) {
            Outcome::NotOurs => false,
            Outcome::Consumed => true,
            Outcome::Refused => {
                self.reply(env, "You can't approve or deny this request.")
                    .await;
                true
            }
        }
    }

    /// The locked part of [`deliver`](Self::deliver) (synchronous: no lock across an await).
    fn decide(&self, env: &Envelope) -> Outcome {
        let mut pending = self.pending();
        let (id, approve, explicit) = match (&env.kind, &env.reaction) {
            (MessageKind::Reaction, Some(reaction)) => {
                let Some(id) = pending
                    .values()
                    .find(|w| w.wait.channel == env.channel && w.wait.prompt == reaction.to)
                    .map(|w| w.wait.id.clone())
                else {
                    return Outcome::NotOurs;
                };
                match agent_core::approval::approval_key(&reaction.key) {
                    Some(approve) => (id, approve, false),
                    None => return Outcome::Consumed, // other reactions on a request mean nothing
                }
            }
            _ => match parse_command(&env.content.text) {
                Some((id, approve)) if pending.contains_key(id) => (id.to_owned(), approve, true),
                _ => return Outcome::NotOurs,
            },
        };
        let Some(w) = pending.get(&id) else {
            return Outcome::Consumed;
        };
        let roles = self.policy.roles_of(env.channel.as_str(), &env.sender.id);
        let is_requester = w.wait.requester == env.sender.id && w.wait.channel == env.channel;
        if w.wait.channel != env.channel
            || !AccessPolicy::satisfies(&roles, &w.wait.rule.approvers)
            || (is_requester && !w.wait.rule.allow_self)
        {
            tracing::info!(target: "audit", event = "approval_refused", what = %id,
                channel = %env.channel, sender = %env.sender.id, "access");
            return if explicit {
                Outcome::Refused
            } else {
                Outcome::Consumed
            };
        }
        if let Some(w) = pending.remove(&id) {
            let by = env
                .sender
                .display_name
                .clone()
                .unwrap_or_else(|| env.sender.id.clone());
            let decision = if approve {
                ApprovalDecision::Approved(by)
            } else {
                ApprovalDecision::Denied(by)
            };
            let _ = w.tx.send(decision);
        }
        Outcome::Consumed
    }

    async fn reply(&self, env: &Envelope, text: &str) {
        if let Some(channel) = self.channels.get(&env.channel)
            && let Err(e) = channel
                .send(Outgoing::reply_to(env, Content::text(text)))
                .await
        {
            tracing::warn!(error = %e, "approval reply failed");
        }
    }
}

/// `!approve <id>` / `!deny <id>` (also with `/`).
fn parse_command(text: &str) -> Option<(&str, bool)> {
    let text = text.trim();
    let rest = text.strip_prefix('!').or_else(|| text.strip_prefix('/'))?;
    let (cmd, id) = rest.split_once(char::is_whitespace)?;
    let approve = match cmd {
        "approve" => true,
        "deny" => false,
        _ => return None,
    };
    let id = id.trim();
    (!id.is_empty() && !id.contains(char::is_whitespace)).then_some((id, approve))
}

/// Removes the waiter if the handler stops waiting (timeout, cancellation).
struct WaitGuard<'a> {
    broker: &'a ApprovalBroker,
    id: String,
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.broker.pending().remove(&self.id);
    }
}

#[async_trait]
impl ApprovalClient for ApprovalBroker {
    async fn wait(&self, wait: ApprovalWait) -> Result<ApprovalDecision> {
        let (tx, rx) = oneshot::channel();
        let id = wait.id.clone();
        let timeout = approval_timeout(&wait.rule);
        self.pending().insert(id.clone(), Waiter { wait, tx });
        let _guard = WaitGuard { broker: self, id };
        Ok(match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(decision)) => decision,
            Ok(Err(_)) | Err(_) => ApprovalDecision::Expired,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_approve_and_deny_commands() {
        assert_eq!(parse_command("!approve ab12cd"), Some(("ab12cd", true)));
        assert_eq!(parse_command(" /deny ab12cd "), Some(("ab12cd", false)));
        assert_eq!(parse_command("!approve"), None);
        assert_eq!(parse_command("!approve a b"), None);
        assert_eq!(parse_command("approve ab"), None);
        assert_eq!(parse_command("!ask ab"), None);
    }
}
