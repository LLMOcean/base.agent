//! Multi-agent: other agents' skills as tools, and sub-agents the model can delegate to.
//!
//! ```yaml
//! agent:
//!   peers:                        # discovered agents' skills become tools ask_<agent>__<skill>
//!     enabled: true
//!     allow: [billing-agent]      # agent names or user IDs; empty = every discovered agent
//!     timeout_secs: 120
//!   subagents:                    # delegate_<name> tools (orchestrator-workers)
//!     - name: researcher
//!       description: Researches a question in the knowledge base and summarizes the findings.
//!       model: claude-haiku-5-5   # optional: cheaper model for the worker
//!       instructions: You research questions thoroughly and answer with cited findings.
//!       tools: [search_knowledge] # globs over the tools the current user may use
//! ```
//!
//! Peer tools run as agent-to-agent tasks (`TurnContext::request`); a `failed` status goes back
//! to the model as a tool error. Sub-agents run their own tool loop with the same provider,
//! never see the conversation (only the task text), can't delegate further, and their tokens
//! count towards the user's budget.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use agent_core::{ChannelId, PeerAgent, TaskState};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::chat::{ChatStop, NullSink, run_chat};
use crate::knowledge::glob_match;
use crate::model::{Message, ModelRequest, Usage};
use crate::{LlmProvider, Tool, ToolContext, ToolOutput, ToolSet};

/// `peers:` config section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PeerToolsConfig {
    pub enabled: bool,
    /// Agent names (card name, case-insensitive) or user IDs; empty = all discovered agents.
    pub allow: Vec<String>,
    pub timeout_secs: u64,
    /// Also offer peer tools while answering another agent's task (off: avoids loops).
    pub in_tasks: bool,
    /// How long a discovered peer list is reused (keeps the tool list, and so the prompt
    /// cache, stable).
    pub cache_secs: u64,
}

impl Default for PeerToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow: Vec::new(),
            timeout_secs: 120,
            in_tasks: false,
            cache_secs: 60,
        }
    }
}

/// A sub-agent (`subagents:` entry).
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SubagentConfig {
    /// Tool name becomes `delegate_<name>`.
    pub name: String,
    /// What it's good for (shown to the orchestrating model).
    pub description: String,
    pub instructions: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Tool-name globs, over the tools the current user may use. Empty: no tools.
    pub tools: Vec<String>,
    /// Model calls per delegation (default 8).
    pub max_rounds: Option<u32>,
}

/// Discovers peers (cached) and turns their skills into tools.
pub struct PeerTools {
    config: PeerToolsConfig,
    cache: Mutex<Option<(ChannelId, Instant, Vec<PeerAgent>)>>,
}

impl PeerTools {
    pub fn new(config: PeerToolsConfig) -> Self {
        Self {
            config,
            cache: Mutex::default(),
        }
    }

    pub fn config(&self) -> &PeerToolsConfig {
        &self.config
    }

    fn allowed(&self, peer: &PeerAgent) -> bool {
        self.config.allow.is_empty()
            || self.config.allow.iter().any(|a| {
                a == &peer.user_id
                    || a.eq_ignore_ascii_case(&peer.card.name)
                    || a.eq_ignore_ascii_case(localpart(&peer.user_id))
            })
    }

    /// Tools for the peers visible from `ctx` (excluding the agent itself, `own_ids`).
    pub async fn tools(&self, ctx: &ToolContext, own_ids: &[String]) -> Vec<Arc<dyn Tool>> {
        let Some(client) = &ctx.peers else {
            return Vec::new();
        };
        let ttl = Duration::from_secs(self.config.cache_secs);
        let cached = {
            let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            cache
                .as_ref()
                .filter(|(ch, at, _)| *ch == ctx.channel && at.elapsed() < ttl)
                .map(|(_, _, peers)| peers.clone())
        };
        let peers = match cached {
            Some(p) => p,
            None => match client.peers().await {
                Ok(p) => {
                    *self.cache.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((ctx.channel.clone(), Instant::now(), p.clone()));
                    p
                }
                Err(e) => {
                    tracing::warn!(error = %e, "peer discovery failed; no peer tools this turn");
                    return Vec::new();
                }
            },
        };
        let timeout = Duration::from_secs(self.config.timeout_secs.max(1));
        let mut names = std::collections::HashSet::new();
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for peer in peers
            .iter()
            .filter(|p| !own_ids.contains(&p.user_id) && self.allowed(p))
        {
            let agent = tool_safe(&peer.card.name);
            for skill in &peer.card.skills {
                let name: String = format!("ask_{agent}__{}", tool_safe(&skill.id))
                    .chars()
                    .take(64)
                    .collect();
                if !names.insert(name.clone()) {
                    continue; // two peers with the same name: the first one wins
                }
                let schema = skill.input_schema.clone().unwrap_or_else(|| {
                    json!({
                        "type": "object",
                        "properties": { "text": { "type": "string", "description": "The request." } },
                        "required": ["text"],
                    })
                });
                tools.push(Arc::new(PeerTool {
                    name,
                    description: format!(
                        "Ask the agent \"{}\" ({}) to run its skill \"{}\": {}",
                        peer.card.name, peer.card.description, skill.name, skill.description
                    ),
                    schema,
                    peer: peer.user_id.clone(),
                    skill: skill.id.clone(),
                    timeout,
                }));
            }
        }
        tools
    }
}

fn localpart(user_id: &str) -> &str {
    let id = user_id.strip_prefix('@').unwrap_or(user_id);
    id.split(':').next().unwrap_or(id)
}

/// Lowercase ASCII letters, digits and `_`.
fn tool_safe(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let out = out.trim_matches('_').to_owned();
    if out.is_empty() { "agent".into() } else { out }
}

struct PeerTool {
    name: String,
    description: String,
    schema: Value,
    peer: String,
    skill: String,
    timeout: Duration,
}

#[async_trait]
impl Tool for PeerTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(client) = &ctx.peers else {
            return ToolOutput::error("Other agents aren't reachable here.");
        };
        match client
            .request(&self.peer, &self.skill, input, self.timeout)
            .await
        {
            Ok(status) if status.state == TaskState::Completed => ToolOutput::ok(
                status
                    .text()
                    .map(str::to_owned)
                    .or_else(|| status.output.as_ref().map(ToString::to_string))
                    .unwrap_or_default(),
            ),
            Ok(status) => ToolOutput::error(format!(
                "The agent could not do it: {}",
                status.error.as_deref().unwrap_or("no reason given")
            )),
            Err(e) => ToolOutput::error(format!("The agent didn't answer: {e}")),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct DelegateArgs {
    /// The complete, self-contained task: the sub-agent doesn't see this conversation.
    task: String,
}

/// A `delegate_<name>` tool for one turn.
pub(crate) struct SubagentTool {
    name: String,
    description: String,
    config: SubagentConfig,
    provider: Arc<dyn LlmProvider>,
    tools: ToolSet,
    usage: Arc<Mutex<Usage>>,
}

impl SubagentTool {
    /// Build the tool for one turn: `available` are the tools the user may use this turn.
    pub(crate) fn new(
        config: &SubagentConfig,
        provider: Arc<dyn LlmProvider>,
        available: &ToolSet,
        usage: Arc<Mutex<Usage>>,
    ) -> Self {
        let tools = available.filtered(|t| config.tools.iter().any(|p| glob_match(p, t.name())));
        Self {
            name: subagent_tool_name(&config.name),
            description: format!(
                "Delegate a task to the sub-agent \"{}\": {}",
                config.name, config.description
            ),
            config: config.clone(),
            provider,
            tools,
            usage,
        }
    }
}

pub(crate) fn subagent_tool_name(name: &str) -> String {
    format!("delegate_{}", tool_safe(name))
        .chars()
        .take(64)
        .collect()
}

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        crate::schema::of::<DelegateArgs>()
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let args: DelegateArgs = match serde_json::from_value(input) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(format!("invalid input: {e}")),
        };
        let request = ModelRequest {
            system: self.config.instructions.clone(),
            messages: vec![Message::user(args.task)],
            model: self.config.model.clone(),
            effort: self.config.effort.clone(),
            ..ModelRequest::default()
        };
        let started = Instant::now();
        let result = run_chat(
            self.provider.as_ref(),
            &self.tools,
            ctx,
            request,
            self.config.max_rounds.unwrap_or(8),
            &mut NullSink,
        )
        .await;
        match result {
            Ok(outcome) => {
                *self.usage.lock().unwrap_or_else(PoisonError::into_inner) += outcome.usage;
                tracing::info!(
                    subagent = %self.config.name,
                    rounds = outcome.rounds,
                    tools = outcome.tool_calls.len(),
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "sub-agent finished"
                );
                match outcome.stop {
                    ChatStop::Refused => ToolOutput::error("The sub-agent declined the task."),
                    _ => ToolOutput::ok(outcome.text),
                }
            }
            Err(e) => {
                tracing::warn!(subagent = %self.config.name, error = %e, "sub-agent failed");
                ToolOutput::error("The sub-agent failed; try another way.")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockProvider, MockReply};
    use crate::tool;

    #[test]
    fn names_are_tool_safe() {
        assert_eq!(tool_safe("Billing Agent!"), "billing_agent");
        assert_eq!(tool_safe("---"), "agent");
        assert_eq!(localpart("@billing:example.org"), "billing");
        assert_eq!(subagent_tool_name("Research Bot"), "delegate_research_bot");
    }

    #[derive(Deserialize, JsonSchema)]
    struct Q {
        q: String,
    }

    #[tokio::test]
    async fn subagent_runs_its_own_loop_with_a_tool_subset_and_counts_usage() {
        let mock = Arc::new(MockProvider::new([
            MockReply::tool("search", json!({"q": "returns"})),
            MockReply::text("Returns are free."),
        ]));
        let mut available = ToolSet::new();
        available
            .add(tool("search", "s", |a: Q, _| async move {
                format!("found {}", a.q)
            }))
            .add(tool("delete_all", "d", |_: Q, _| async { "deleted" }));
        let usage = Arc::new(Mutex::new(Usage::default()));
        let sub = SubagentTool::new(
            &SubagentConfig {
                name: "researcher".into(),
                description: "Researches.".into(),
                instructions: "Research carefully.".into(),
                model: Some("claude-haiku-5-5".into()),
                tools: vec!["search".into()],
                ..SubagentConfig::default()
            },
            mock.clone(),
            &available,
            Arc::clone(&usage),
        );
        assert_eq!(sub.name(), "delegate_researcher");
        let out = sub
            .call(
                json!({"task": "How do returns work?"}),
                &ToolContext::detached(),
            )
            .await;
        assert_eq!(out, ToolOutput::ok("Returns are free."));
        let reqs = mock.requests();
        assert_eq!(reqs[0].system, "Research carefully.");
        assert_eq!(reqs[0].model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(
            reqs[0].messages,
            vec![Message::user("How do returns work?")]
        );
        let offered: Vec<_> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(offered, ["search"], "only its tool subset");
        assert_eq!(usage.lock().unwrap().output_tokens, 20);
    }
}
