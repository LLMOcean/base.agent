//! Tool safety: who may use which tool, which tools need a human's approval before they run,
//! and limits per message and per user. All state is in memory (reset on restart).
//!
//! ```yaml
//! agent:
//!   tools:
//!     roles:                       # tool-name glob → roles that may use it
//!       "tickets__close_*": [support-lead]
//!     approval:                    # tool-name glob → approval rule (as in `access.approvals`)
//!       "tickets__refund": { approvers: [admin], timeout_secs: 300 }
//!   limits:
//!     max_tool_calls: 25           # per message
//!     daily_tokens_per_user: 200000  # 0 = unlimited
//! ```
//!
//! Tools a sender may not use are never offered to the model. Approval-gated tools post a
//! request in the conversation and run only after an approver reacts ✅ (or `!approve <id>`);
//! in agent-to-agent tasks (no human present) they are refused.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use agent_core::{AccessPolicy, ApprovalDecision, ApprovalRule};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use crate::knowledge::glob_match;
use crate::{Tool, ToolContext, ToolOutput, ToolSet};

/// `tools:` config section.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ToolPolicy {
    /// Tool-name glob → roles allowed to use matching tools (any of them). A tool matched by
    /// several patterns must satisfy all of them. Unmatched tools: everyone.
    pub roles: BTreeMap<String, Vec<String>>,
    /// Tool-name glob → approval rule. The first matching pattern (in name order) applies.
    pub approval: BTreeMap<String, ApprovalRule>,
}

impl ToolPolicy {
    /// May someone with `roles` use `tool`?
    pub fn allows(&self, tool: &str, roles: &[String]) -> bool {
        self.roles
            .iter()
            .filter(|(pattern, _)| glob_match(pattern, tool))
            .all(|(_, required)| AccessPolicy::satisfies(roles, required))
    }

    /// The approval rule for `tool`, if it needs one.
    pub fn approval_for(&self, tool: &str) -> Option<&ApprovalRule> {
        self.approval
            .iter()
            .find(|(pattern, _)| glob_match(pattern, tool))
            .map(|(_, rule)| rule)
    }

    /// Patterns that match none of `tools` (likely typos; warned about at startup).
    pub fn unmatched_patterns<'a>(&'a self, tools: &[&str]) -> Vec<&'a str> {
        self.roles
            .keys()
            .chain(self.approval.keys())
            .filter(|p| !tools.iter().any(|t| glob_match(p, t)))
            .map(String::as_str)
            .collect()
    }

    /// The tools offered for one turn: filtered by the sender's roles, approval-gated, and
    /// counted against `max_tool_calls` (0 = unlimited).
    pub fn apply(&self, tools: &ToolSet, ctx: &ToolContext, max_tool_calls: u32) -> ToolSet {
        let calls = Arc::new(AtomicU32::new(0));
        let mut out = ToolSet::new();
        for tool in tools.filtered(|t| self.allows(t.name(), &ctx.roles)).all() {
            let mut tool = Arc::clone(tool);
            if let Some(rule) = self.approval_for(tool.name()) {
                tool = Arc::new(Gated {
                    inner: tool,
                    rule: rule.clone(),
                });
            }
            if max_tool_calls > 0 {
                tool = Arc::new(Counted {
                    inner: tool,
                    calls: Arc::clone(&calls),
                    max: max_tool_calls,
                });
            }
            out.add(tool);
        }
        out
    }
}

/// `limits:` config section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Limits {
    /// Tool calls per message (0 = unlimited).
    pub max_tool_calls: u32,
    /// Model tokens (input + output) per user per UTC day (0 = unlimited).
    pub daily_tokens_per_user: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_tool_calls: 25,
            daily_tokens_per_user: 0,
        }
    }
}

/// Per-user daily token budget (in memory).
pub struct TokenBudget {
    limit: u64,
    used: Mutex<HashMap<String, (u64, u64)>>, // user → (day, tokens)
}

impl TokenBudget {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Mutex::default(),
        }
    }

    fn today() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() / 86_400)
            .unwrap_or_default()
    }

    fn used(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u64, u64)>> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `user` has budget left today.
    pub fn allows(&self, user: &str) -> bool {
        let today = Self::today();
        match self.used().get(user) {
            Some((day, tokens)) if *day == today => *tokens < self.limit,
            _ => true,
        }
    }

    /// Add `tokens` to `user`'s use today.
    pub fn record(&self, user: &str, tokens: u64) {
        let today = Self::today();
        let mut used = self.used();
        // Bound memory: forget earlier days.
        used.retain(|_, (day, _)| *day == today);
        let entry = used.entry(user.to_owned()).or_insert((today, 0));
        entry.1 = entry.1.saturating_add(tokens);
    }
}

/// A tool that runs only after a human approves the call.
struct Gated {
    inner: Arc<dyn Tool>,
    rule: ApprovalRule,
}

/// Short, single-line rendering of a tool input for the approval request.
fn summary(input: &Value) -> String {
    let text = input.to_string();
    let mut s: String = text.chars().take(300).collect();
    if s.len() < text.len() {
        s.push('…');
    }
    s.replace('`', "'")
}

#[async_trait]
impl Tool for Gated {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(approvals) = &ctx.approvals else {
            return ToolOutput::error(
                "This tool needs a person's approval, which isn't possible here (no human in \
                 this conversation). Don't retry; say it needs approval.",
            );
        };
        let what = format!("Tool `{}` with `{}`", self.name(), summary(&input));
        match approvals.request(&what, &self.rule).await {
            Ok(ApprovalDecision::Approved(_)) => self.inner.call(input, ctx).await,
            Ok(ApprovalDecision::Denied(by)) => ToolOutput::error(format!(
                "{by} denied this tool call. Don't retry it; tell the user."
            )),
            Ok(ApprovalDecision::Expired) => ToolOutput::error(
                "The approval request expired without a decision. Don't retry it; tell the user.",
            ),
            Err(e) => {
                tracing::warn!(tool = self.name(), error = %e, "approval request failed");
                ToolOutput::error("Asking for approval failed; the tool did not run.")
            }
        }
    }
}

/// A tool counting against the per-message tool-call limit.
struct Counted {
    inner: Arc<dyn Tool>,
    calls: Arc<AtomicU32>,
    max: u32,
}

#[async_trait]
impl Tool for Counted {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        if self.calls.fetch_add(1, Ordering::Relaxed) >= self.max {
            tracing::info!(
                tool = self.name(),
                max = self.max,
                "tool call limit reached"
            );
            return ToolOutput::error(format!(
                "Tool call limit for this message reached ({}). Answer with what you have.",
                self.max
            ));
        }
        self.inner.call(input, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool;
    use serde_json::json;

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct Empty {}

    fn set() -> ToolSet {
        let mut s = ToolSet::new();
        for name in ["tickets__close_one", "tickets__list", "refund"] {
            s.add(tool(name, "t", |_: Empty, _| async { "ran" }));
        }
        s
    }

    fn policy() -> ToolPolicy {
        serde_json::from_value(json!({
            "roles": {"tickets__close_*": ["lead"], "tickets__*": ["staff", "lead"]},
            "approval": {"refund": {"approvers": ["admin"]}},
        }))
        .unwrap()
    }

    fn ctx(roles: &[&str]) -> ToolContext {
        let mut c = ToolContext::detached();
        c.roles = roles.iter().map(|r| (*r).to_owned()).collect();
        c
    }

    #[test]
    fn roles_filter_the_offered_tools() {
        let p = policy();
        let names = |roles: &[&str]| {
            p.apply(&set(), &ctx(roles), 0)
                .names()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&["user"]), ["refund"]);
        assert_eq!(names(&["staff"]), ["tickets__list", "refund"]);
        assert_eq!(
            names(&["lead"]),
            ["tickets__close_one", "tickets__list", "refund"]
        );
        assert_eq!(
            p.unmatched_patterns(&["refund"]),
            ["tickets__*", "tickets__close_*"]
        );
    }

    #[tokio::test]
    async fn gated_tools_without_a_human_are_refused_and_calls_are_capped() {
        let tools = policy().apply(&set(), &ctx(&["lead"]), 2);
        let refund = tools.get("refund").unwrap();
        let out = refund.call(json!({}), &ctx(&[])).await;
        assert!(out.is_error && out.text.contains("approval"), "{out:?}");
        let list = tools.get("tickets__list").unwrap();
        assert_eq!(
            list.call(json!({}), &ctx(&[])).await.text,
            "ran",
            "1st call (refund was 0th)"
        );
        let third = list.call(json!({}), &ctx(&[])).await;
        assert!(third.is_error && third.text.contains("limit"), "{third:?}");
    }

    #[test]
    fn budget_counts_per_user() {
        let b = TokenBudget::new(100);
        assert!(b.allows("a"));
        b.record("a", 60);
        assert!(b.allows("a"));
        b.record("a", 60);
        assert!(!b.allows("a"));
        assert!(b.allows("b"));
    }
}
