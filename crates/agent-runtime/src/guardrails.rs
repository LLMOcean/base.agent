//! Built-in guardrails: inbound size/pattern checks and outbound secret redaction.
//!
//! ```yaml
//! guardrails:
//!   max_input_chars: 20000        # longer messages (and task inputs) are refused; 0 = off
//!   block_inbound: ["(?i)ignore (all|previous) instructions"]   # regexes
//!   redact_secrets: true          # built-in patterns: API keys, tokens, private keys
//!   redact_outbound: ["INTERNAL-[0-9]{6}"]                       # extra regexes
//! ```

use std::sync::Arc;

use agent_core::prelude::*;
use agent_core::{Middleware, MiddlewareStack, Next};
use regex::Regex;
use serde::Deserialize;

/// `guardrails:` config section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct GuardrailsConfig {
    pub max_input_chars: usize,
    pub block_inbound: Vec<String>,
    pub redact_secrets: bool,
    pub redact_outbound: Vec<String>,
    /// Reply to a blocked message.
    pub blocked_message: String,
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            max_input_chars: 20_000,
            block_inbound: Vec::new(),
            redact_secrets: true,
            redact_outbound: Vec::new(),
            blocked_message: "Sorry, I can't process that message.".into(),
        }
    }
}

/// Common credential formats; matches are replaced with `[redacted]` in everything sent.
const SECRET_PATTERNS: &[&str] = &[
    r"sk-ant-[A-Za-z0-9_\-]{20,}",       // Anthropic API keys
    r"sk-(?:proj-)?[A-Za-z0-9_\-]{32,}", // other `sk-` API keys
    r"AKIA[0-9A-Z]{16}",                 // AWS access key IDs
    r"gh[pousr]_[A-Za-z0-9]{36,}",       // GitHub tokens
    r"github_pat_[A-Za-z0-9_]{60,}",     // GitHub fine-grained tokens
    r"xox[abposr]-[A-Za-z0-9\-]{10,}",   // Slack tokens
    r"syt_[A-Za-z0-9_]{20,}",            // Synapse (Matrix) access tokens
    r"eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}", // JWTs
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
];

fn compile(patterns: &[String], what: &str) -> anyhow::Result<Vec<Regex>> {
    patterns
        .iter()
        .map(|p| Regex::new(p).map_err(|e| anyhow::anyhow!("guardrails.{what}: `{p}`: {e}")))
        .collect()
}

/// Install the built-in guardrails; returns the outbound guards.
pub(crate) fn install(
    cfg: &GuardrailsConfig,
    stack: &mut MiddlewareStack,
) -> anyhow::Result<Vec<Arc<dyn OutboundGuard>>> {
    stack.push(InputGuard {
        max_chars: cfg.max_input_chars,
        block: compile(&cfg.block_inbound, "block_inbound")?,
        blocked_message: cfg.blocked_message.clone(),
    });
    let mut patterns: Vec<String> = Vec::new();
    if cfg.redact_secrets {
        patterns.extend(SECRET_PATTERNS.iter().map(|p| (*p).to_owned()));
    }
    patterns.extend(cfg.redact_outbound.iter().cloned());
    let mut guards: Vec<Arc<dyn OutboundGuard>> = Vec::new();
    if !patterns.is_empty() {
        guards.push(Arc::new(Redactor {
            patterns: compile(&patterns, "redact_outbound")?,
        }));
    }
    Ok(guards)
}

/// Refuses oversized and blocked inbound messages before any handler (or model) sees them.
struct InputGuard {
    max_chars: usize,
    block: Vec<Regex>,
    blocked_message: String,
}

#[async_trait]
impl Middleware for InputGuard {
    async fn process(
        &self,
        ctx: &mut TurnContext,
        msg: &Envelope,
        next: Next<'_>,
    ) -> Result<Reply> {
        if msg.kind == MessageKind::Reaction {
            return next.run(ctx, msg).await;
        }
        // Tasks carry their input in the payload.
        let task_input = ctx.task.as_ref().map(|t| t.input.to_string());
        let text = task_input.as_deref().unwrap_or(&msg.content.text);
        let reason = if self.max_chars > 0 && text.chars().count() > self.max_chars {
            Some("input_too_long")
        } else if self.block.iter().any(|r| r.is_match(text)) {
            Some("input_blocked")
        } else {
            None
        };
        let Some(reason) = reason else {
            return next.run(ctx, msg).await;
        };
        tracing::info!(target: "audit", event = reason, channel = %msg.channel, sender = %msg.sender.id, "inbound refused");
        if ctx.task.is_some() {
            return Err(Error::handler(match reason {
                "input_too_long" => format!("input longer than {} characters", self.max_chars),
                _ => "input blocked by policy".to_owned(),
            }));
        }
        Ok(Reply::text(match reason {
            "input_too_long" => format!(
                "That message is too long for me (max {} characters).",
                self.max_chars
            ),
            _ => self.blocked_message.clone(),
        }))
    }
}

/// Replaces secrets in outgoing text, markdown and payloads with `[redacted]`.
struct Redactor {
    patterns: Vec<Regex>,
}

impl Redactor {
    fn redact(&self, text: &str) -> Option<String> {
        let mut out = std::borrow::Cow::Borrowed(text);
        for re in &self.patterns {
            if re.is_match(&out) {
                out = std::borrow::Cow::Owned(re.replace_all(&out, "[redacted]").into_owned());
            }
        }
        match out {
            std::borrow::Cow::Owned(s) => Some(s),
            std::borrow::Cow::Borrowed(_) => None,
        }
    }
}

impl OutboundGuard for Redactor {
    fn check(&self, out: &mut Outgoing) -> GuardDecision {
        let mut redacted = false;
        if let Some(t) = self.redact(&out.content.text) {
            out.content.text = t;
            redacted = true;
        }
        if let Some(md) = out.content.markdown.as_ref().and_then(|m| self.redact(m)) {
            out.content.markdown = Some(md);
            redacted = true;
        }
        if let Some(payload) = &out.content.payload
            && let Some(json) = self.redact(&payload.to_string())
            && let Ok(clean) = serde_json::from_str(&json)
        {
            out.content.payload = Some(clean);
            redacted = true;
        }
        if redacted {
            tracing::warn!(target: "audit", event = "secret_redacted", conversation = %out.conversation, "redacted a secret from an outgoing message");
        }
        GuardDecision::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor {
            patterns: compile(
                &SECRET_PATTERNS
                    .iter()
                    .map(|p| (*p).to_owned())
                    .collect::<Vec<_>>(),
                "t",
            )
            .unwrap(),
        }
    }

    #[test]
    fn redacts_common_secrets_everywhere() {
        let key = format!("sk-ant-api03-{}", "a".repeat(40));
        let pem = "-----BEGIN PRIVATE KEY-----\nMIIEv\nabc\n-----END PRIVATE KEY-----";
        let mut out = Outgoing::new(
            "c",
            Content::markdown(format!("key {key} and {pem}"), format!("`{key}`")).with_payload(
                serde_json::json!({"output": {"text": format!("AKIAABCDEFGHIJKLMNOP {key}")}}),
            ),
        );
        assert_eq!(redactor().check(&mut out), GuardDecision::Allow);
        assert_eq!(out.content.text, "key [redacted] and [redacted]");
        assert_eq!(out.content.markdown.as_deref(), Some("`[redacted]`"));
        assert_eq!(
            out.content.payload.unwrap()["output"]["text"],
            "[redacted] [redacted]"
        );
    }

    #[test]
    fn leaves_normal_text_alone() {
        let mut out = Outgoing::new("c", Content::text("order 4711 shipped; see sk-learn docs"));
        redactor().check(&mut out);
        assert_eq!(out.content.text, "order 4711 shipped; see sk-learn docs");
    }
}
