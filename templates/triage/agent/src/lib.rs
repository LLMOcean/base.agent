//! A triage workflow in Rust: `!triage <text>` classifies a request with the model (one cheap
//! call), turns bugs into a structured ticket (a second call) and replies with a fixed
//! template — predictable output instead of free-form chat. Chat still works as usual.

use agent_core::prelude::*;
use agent_llm::{Llm, LlmAgentBuilder, LlmExtension, LlmHandler};
use schemars::JsonSchema;
use serde::Deserialize;

/// The agent: the framework's LLM agent plus this crate's extension.
pub type MyAgent = agent_llm::LlmAgent<Extension>;

/// Extension settings (keys in the `agent:` section).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ExtensionConfig {
    /// Model for the triage steps (a cheaper one is enough).
    pub triage_model: String,
}

impl Default for ExtensionConfig {
    fn default() -> Self {
        Self {
            triage_model: "claude-haiku-5-5".into(),
        }
    }
}

pub struct Extension {
    llm: Llm,
}

#[async_trait]
impl LlmExtension for Extension {
    type Config = ExtensionConfig;

    fn config_schema() -> Option<serde_json::Value> {
        Some(agent_llm::schema::of::<ExtensionConfig>())
    }

    async fn init(config: &ExtensionConfig, agent: &mut LlmAgentBuilder) -> Result<Self> {
        Ok(Self {
            llm: agent.llm().with_model(config.triage_model.clone()),
        })
    }

    fn routes(&self, r: &mut Router, _chat: &LlmHandler) {
        r.command(
            "triage",
            Triage {
                llm: self.llm.clone(),
            },
        );
    }
}

/// A bug report as structured data.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Ticket {
    /// A short title (max ~8 words).
    pub title: String,
    /// 1 (urgent) to 4 (low).
    pub priority: u8,
    /// Affected area, e.g. "checkout", "login".
    pub component: String,
}

struct Triage {
    llm: Llm,
}

#[async_trait]
impl Handler for Triage {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let text = ctx
            .command
            .as_ref()
            .map(|c| c.args.clone())
            .unwrap_or_default();
        if text.trim().is_empty() {
            return Ok(Reply::text("Usage: !triage <the request>"));
        }
        let fail = |e: agent_llm::LlmError| Error::handler(format!("triage: {e}"));
        let label = self
            .llm
            .classify(
                "Classify a support request. bug = something is broken; billing = payments, \
                 invoices, refunds; other = anything else.",
                &text,
                &["bug", "billing", "other"],
            )
            .await
            .map_err(fail)?;
        let reply = match label.as_str() {
            "bug" => {
                let t: Ticket = self
                    .llm
                    .extract("Turn this bug report into a ticket.", &text)
                    .await
                    .map_err(fail)?;
                format!(
                    "🐞 Bug — P{} · {} · {}\nFiled for the {} team.",
                    t.priority.clamp(1, 4),
                    t.component,
                    t.title,
                    t.component
                )
            }
            "billing" => {
                "💳 Billing — forwarded to the billing team (reply within 1 business day).".into()
            }
            _ => "📨 Other — a teammate will pick this up.".into(),
        };
        Ok(Reply::text(reply))
    }
}
