//! Evals (feature `eval`): scenario files that run the real agent — config, tools, policy,
//! runtime — against a scripted mock model (fast, free, for CI) or the configured live model
//! (to check prompts and models; costs money), with checks on tool calls and answers and an
//! optional LLM judge.
//!
//! ```yaml
//! # evals/order-status.yaml
//! name: looks up an order before answering
//! roles: { admin: ["@admin:eval"] }        # optional: extra access roles
//! mock:                                    # the model's replies in mock mode, in order
//!   - tool: demo__lookup_order
//!     input: { order_id: "4711" }
//!   - text: Order 4711 has shipped with DHL.
//! turns:
//!   - user: Where is order 4711?
//!     from: "@alice:eval"                  # default "@user:eval"
//!     expect:
//!       tool_calls: [demo__lookup_order]   # these calls, in this order (others may happen)
//!       contains: [shipped]                # case-insensitive
//!       not_contains: [sorry]
//!       max_rounds: 3                      # model calls for this turn
//!       judge: States the shipping status and invents nothing.   # live mode only
//! ```
//!
//! ```ignore
//! // tests/evals.rs — `EVAL_LIVE=1 cargo test --test evals` uses the real model.
//! #[tokio::test]
//! async fn evals() {
//!     let report = agent_llm::eval::run_dir::<agent::Extension>(
//!         "evals", "../config/agent.yaml", &EvalOptions::from_env(), |_cfg| {},
//!     ).await.unwrap();
//!     assert!(report.passed(), "{report}");
//! }
//! ```
//!
//! Approval-gated tools: set `approvals: approve` (or `deny`) on the turn; an eval approver
//! holding every approver role answers each request. Without it, a request fails the turn.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agent_core::prelude::*;
use async_trait::async_trait;
use futures_util::StreamExt;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent::{LlmAgent, LlmAgentConfig, LlmExtension};
use crate::model::{ModelRequest, ProviderCapabilities, Response, StreamEvent, Usage};
use crate::testing::{MockProvider, MockReply};
use crate::{EventStream, Llm, LlmError, LlmProvider};

/// A scenario file.
#[derive(Debug, Clone, Deserialize)]
pub struct Scenario {
    pub name: String,
    /// Role → user IDs, added to the config's `access.roles`.
    #[serde(default)]
    pub roles: std::collections::BTreeMap<String, Vec<String>>,
    /// Scripted model replies (mock mode). No replies: the scenario is live-only.
    #[serde(default)]
    pub mock: Vec<MockStep>,
    pub turns: Vec<EvalTurn>,
}

/// One scripted model reply.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MockStep {
    pub text: Option<String>,
    /// Call this tool (after `text`, if any).
    pub tool: Option<String>,
    pub input: Option<Value>,
    pub refusal: bool,
}

impl MockStep {
    fn reply(&self) -> MockReply {
        if self.refusal {
            return MockReply::refusal();
        }
        let base = MockReply::text(self.text.clone().unwrap_or_default());
        match &self.tool {
            Some(tool) => base.with_tool(tool, self.input.clone().unwrap_or(serde_json::json!({}))),
            None => base,
        }
    }
}

/// A user message and what must hold for the agent's answer.
#[derive(Debug, Clone, Deserialize)]
pub struct EvalTurn {
    pub user: String,
    #[serde(default = "default_sender")]
    pub from: String,
    /// How to answer approval requests for gated tools in this turn (an eval approver holding
    /// every approver role decides). Unset: a request fails the turn.
    #[serde(default)]
    pub approvals: Option<ApprovalAnswer>,
    #[serde(default)]
    pub expect: Expect,
}

/// The eval approver's decision on approval requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalAnswer {
    Approve,
    Deny,
}

/// The user that answers approval requests in evals.
const EVAL_APPROVER: &str = "@approver:eval";

/// The request's ID, if `text` is an approval request (`… reply `!approve <id>` …`).
fn approval_request_id(text: &str) -> Option<&str> {
    if !text.starts_with("🔐") {
        return None;
    }
    text.split("`!approve ").nth(1)?.split('`').next()
}

/// Status lines the approval flow posts (not the agent's answer).
fn is_approval_note(text: &str) -> bool {
    ["✅ Approved by ", "❌ Denied by ", "⌛ Request "]
        .iter()
        .any(|p| text.starts_with(p))
}

fn default_sender() -> String {
    "@user:eval".into()
}

/// Checks on one turn.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Expect {
    /// Tools that must be called, in this order (other calls may come in between).
    pub tool_calls: Vec<String>,
    /// No tool may be called.
    pub no_tool_calls: bool,
    pub contains: Vec<String>,
    pub not_contains: Vec<String>,
    pub max_rounds: Option<usize>,
    /// Rubric for an LLM judge (live mode only).
    pub judge: Option<String>,
}

/// Mock (scripted replies) or live (the configured model).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalMode {
    Mock,
    Live,
}

/// How to run.
#[derive(Debug, Clone)]
pub struct EvalOptions {
    pub mode: EvalMode,
    /// Model for the judge (default: the agent's model).
    pub judge_model: Option<String>,
    /// Wait this long for each answer.
    pub timeout: Duration,
}

impl EvalOptions {
    pub fn mock() -> Self {
        Self {
            mode: EvalMode::Mock,
            judge_model: None,
            timeout: Duration::from_secs(30),
        }
    }

    /// Mock, unless `EVAL_LIVE=1` (then live, with `EVAL_JUDGE_MODEL` as the judge if set).
    pub fn from_env() -> Self {
        if std::env::var("EVAL_LIVE").is_ok_and(|v| v == "1" || v == "true") {
            Self {
                mode: EvalMode::Live,
                judge_model: std::env::var("EVAL_JUDGE_MODEL").ok(),
                timeout: Duration::from_secs(300),
            }
        } else {
            Self::mock()
        }
    }
}

/// Result of one scenario.
#[derive(Debug, Clone)]
pub struct ScenarioResult {
    pub name: String,
    pub file: PathBuf,
    /// Empty: passed.
    pub failures: Vec<String>,
    pub skipped: Option<String>,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub usage: Usage,
}

/// Results of a run.
#[derive(Debug, Clone, Default)]
pub struct EvalReport {
    pub results: Vec<ScenarioResult>,
}

impl EvalReport {
    /// No scenario failed (skipped ones don't count).
    pub fn passed(&self) -> bool {
        self.results.iter().all(|r| r.failures.is_empty())
    }
}

impl fmt::Display for EvalReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut failed = 0;
        for r in &self.results {
            let tokens = r.usage.input_tokens + r.usage.output_tokens;
            match (&r.skipped, r.failures.is_empty()) {
                (Some(why), _) => writeln!(f, "- {} (skipped: {why})", r.name)?,
                (None, true) => writeln!(
                    f,
                    "✓ {} ({} model calls, {} tool calls, {tokens} tokens)",
                    r.name, r.model_calls, r.tool_calls
                )?,
                (None, false) => {
                    failed += 1;
                    writeln!(f, "✗ {} ({})", r.name, r.file.display())?;
                    for failure in &r.failures {
                        writeln!(f, "    {failure}")?;
                    }
                }
            }
        }
        write!(f, "{} scenarios, {failed} failed", self.results.len())
    }
}

/// Eval errors (bad files or config, agent failed to start).
#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("{0}")]
    Load(String),
    #[error("agent: {0}")]
    Agent(String),
}

/// Run every `*.yaml` / `*.yml` scenario in `dir` against the agent configured in
/// `config_path` (the agent's normal config file; `BASE_AGENT__*` overrides apply).
/// `configure` may adjust the agent config per scenario (e.g. test paths for MCP servers).
pub async fn run_dir<E: LlmExtension>(
    dir: impl AsRef<Path>,
    config_path: impl AsRef<Path>,
    options: &EvalOptions,
    configure: impl Fn(&mut LlmAgentConfig<E::Config>),
) -> Result<EvalReport, EvalError> {
    let dir = dir.as_ref();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| EvalError::Load(format!("{}: {e}", dir.display())))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "yaml" || x == "yml"))
        .collect();
    files.sort();
    let mut report = EvalReport::default();
    for file in files {
        let result = run_file::<E>(&file, config_path.as_ref(), options, &configure).await?;
        report.results.push(result);
    }
    Ok(report)
}

/// Run one scenario file.
pub async fn run_file<E: LlmExtension>(
    file: &Path,
    config_path: &Path,
    options: &EvalOptions,
    configure: &impl Fn(&mut LlmAgentConfig<E::Config>),
) -> Result<ScenarioResult, EvalError> {
    use figment::Figment;
    use figment::providers::{Format, Yaml};
    let scenario: Scenario = Figment::new()
        .merge(Yaml::file(file))
        .extract()
        .map_err(|e| EvalError::Load(format!("{}: {e}", file.display())))?;
    let mut result = ScenarioResult {
        name: scenario.name.clone(),
        file: file.to_owned(),
        failures: Vec::new(),
        skipped: None,
        model_calls: 0,
        tool_calls: 0,
        usage: Usage::default(),
    };
    if options.mode == EvalMode::Mock && scenario.mock.is_empty() {
        result.skipped = Some("no mock replies; live only".into());
        return Ok(result);
    }

    let config = agent_runtime::config::load::<LlmAgentConfig<E::Config>>(config_path)
        .map_err(|e| EvalError::Load(format!("{}: {e}", config_path.display())))?;
    let mut settings = config.settings();
    settings.http.enabled = false;
    for (role, users) in &scenario.roles {
        settings
            .access
            .roles
            .entry(role.clone())
            .or_default()
            .extend(users.iter().cloned());
    }
    let identity = AgentIdentity {
        id: config.identity.id.clone(),
        name: config.identity.name.clone(),
        user_ids: vec!["@agent:eval".into()],
    };
    let mut agent_config = config.agent;
    agent_config.resolve_paths(&crate::agent::project_root(config_path));
    configure(&mut agent_config);
    // The eval approver may decide every approval the agent's tool policy can ask for.
    for rule in agent_config.tools.approval.values() {
        for role in &rule.approvers {
            settings
                .access
                .roles
                .entry(role.clone())
                .or_default()
                .push(EVAL_APPROVER.into());
        }
    }
    let live: Option<Arc<dyn LlmProvider>> = match options.mode {
        EvalMode::Live => Some(
            agent_config
                .llm
                .build_provider()
                .map_err(|e| EvalError::Agent(e.to_string()))?,
        ),
        EvalMode::Mock => None,
    };
    let inner: Arc<dyn LlmProvider> = match &live {
        Some(p) => Arc::clone(p),
        None => Arc::new(MockProvider::new(scenario.mock.iter().map(MockStep::reply))),
    };
    let recording = Arc::new(Recording {
        inner,
        responses: Arc::default(),
    });
    let agent = LlmAgent::<E>::build(agent_config, identity.clone(), recording.clone())
        .await
        .map_err(|e| EvalError::Agent(e.to_string()))?;

    let (channel, mut handle) = channel_cli::MemoryChannel::new("eval");
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_built(agent, identity, vec![channel as _], settings, token).await
    });

    for (i, turn) in scenario.turns.iter().enumerate() {
        let n = i + 1;
        let before = recording.len();
        let sender = Sender {
            id: turn.from.clone(),
            display_name: None,
            is_bot: false,
        };
        let env = Envelope::new(
            format!("turn-{n}"),
            "eval",
            format!("dm-{}", turn.from),
            sender,
            Content::text(turn.user.clone()),
        )
        .direct(true);
        handle.inject(env).await;
        let mut approvals_seen = 0;
        let reply = loop {
            let out = match tokio::time::timeout(options.timeout, handle.recv()).await {
                Ok(Some(out)) => out,
                Ok(None) => break Err("the agent stopped".to_owned()),
                Err(_) => break Err(format!("no answer within {:?}", options.timeout)),
            };
            let text = out.content.text;
            if let Some(id) = approval_request_id(&text) {
                approvals_seen += 1;
                let Some(answer) = turn.approvals else {
                    break Err(format!(
                        "a tool asked for approval; set `approvals: approve` or `deny` ({text})"
                    ));
                };
                let command = match answer {
                    ApprovalAnswer::Approve => format!("!approve {id}"),
                    ApprovalAnswer::Deny => format!("!deny {id}"),
                };
                let approver = Sender {
                    id: EVAL_APPROVER.into(),
                    display_name: Some("Eval approver".into()),
                    is_bot: false,
                };
                handle
                    .inject(
                        Envelope::new(
                            format!("turn-{n}-approval-{approvals_seen}"),
                            "eval",
                            out.conversation.clone(),
                            approver,
                            Content::text(command),
                        )
                        .direct(true),
                    )
                    .await;
                continue;
            }
            if is_approval_note(&text) {
                continue;
            }
            break Ok(text);
        };
        let reply = match reply {
            Ok(r) => r,
            Err(e) => {
                result.failures.push(format!("turn {n}: {e}"));
                break;
            }
        };
        let responses = recording.since(before);
        let calls: Vec<String> = responses
            .iter()
            .flat_map(|r| {
                r.tool_calls()
                    .into_iter()
                    .map(|(_, name, _)| name.to_owned())
            })
            .collect();
        result.model_calls += responses.len();
        result.tool_calls += calls.len();
        for r in &responses {
            result.usage += r.usage;
        }
        let mut fail = |msg: String| result.failures.push(format!("turn {n}: {msg}"));
        let e = &turn.expect;
        if !is_subsequence(&e.tool_calls, &calls) {
            fail(format!(
                "expected tool calls {:?} in order, got {calls:?}",
                e.tool_calls
            ));
        }
        if e.no_tool_calls && !calls.is_empty() {
            fail(format!("expected no tool calls, got {calls:?}"));
        }
        let lower = reply.to_lowercase();
        for s in &e.contains {
            if !lower.contains(&s.to_lowercase()) {
                fail(format!("answer lacks {s:?}: {reply:?}"));
            }
        }
        for s in &e.not_contains {
            if lower.contains(&s.to_lowercase()) {
                fail(format!("answer contains {s:?}: {reply:?}"));
            }
        }
        if let Some(max) = e.max_rounds
            && responses.len() > max
        {
            fail(format!("{} model calls (max {max})", responses.len()));
        }
        if let (Some(rubric), Some(provider)) = (&e.judge, &live) {
            match judge(
                provider,
                options.judge_model.as_deref(),
                &turn.user,
                &reply,
                rubric,
            )
            .await
            {
                Ok(v) if v.pass => {}
                Ok(v) => fail(format!("judge: {}", v.reason)),
                Err(err) => fail(format!("judge failed: {err}")),
            }
        }
    }

    stop.cancel();
    match task.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => result.failures.push(format!("agent: {e}")),
        Err(e) => result.failures.push(format!("agent task: {e}")),
    }
    Ok(result)
}

/// `expected` appears in `actual` in order.
fn is_subsequence(expected: &[String], actual: &[String]) -> bool {
    let mut it = actual.iter();
    expected.iter().all(|e| it.any(|a| a == e))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Verdict {
    /// Why the answer does or doesn't meet the rubric (one or two sentences).
    reason: String,
    pass: bool,
}

const JUDGE_SYSTEM: &str = "You grade an AI assistant's answer against a rubric. Be strict: \
    pass only if the answer meets every point of the rubric. Give the reason first.";

async fn judge(
    provider: &Arc<dyn LlmProvider>,
    model: Option<&str>,
    user: &str,
    reply: &str,
    rubric: &str,
) -> Result<Verdict, LlmError> {
    let mut llm = Llm::new(Arc::clone(provider));
    if let Some(m) = model {
        llm = llm.with_model(m);
    }
    let input = format!(
        "<user_message>\n{user}\n</user_message>\n<assistant_answer>\n{reply}\n</assistant_answer>\n\
         <rubric>\n{rubric}\n</rubric>"
    );
    llm.extract::<Verdict>(JUDGE_SYSTEM, &input).await
}

/// Records every complete response (to see tool calls and usage per turn).
struct Recording {
    inner: Arc<dyn LlmProvider>,
    responses: Arc<Mutex<Vec<Response>>>,
}

impl Recording {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Response>> {
        self.responses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn len(&self) -> usize {
        self.lock().len()
    }

    fn since(&self, i: usize) -> Vec<Response> {
        self.lock()[i..].to_vec()
    }
}

#[async_trait]
impl LlmProvider for Recording {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn stream(&self, request: &ModelRequest) -> Result<EventStream, LlmError> {
        let stream = self.inner.stream(request).await?;
        let responses = Arc::clone(&self.responses);
        Ok(Box::pin(stream.inspect(move |event| {
            if let Ok(StreamEvent::Done(r)) = event {
                responses
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(r.clone());
            }
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequence() {
        let v = |s: &[&str]| s.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert!(is_subsequence(&v(&["a", "c"]), &v(&["a", "b", "c"])));
        assert!(!is_subsequence(&v(&["c", "a"]), &v(&["a", "b", "c"])));
        assert!(is_subsequence(&v(&[]), &v(&[])));
    }

    #[test]
    fn recognizes_approval_requests_and_notes() {
        let prompt = "🔐 Tool `refund` with `{}` requested by Alice needs approval (admin). React ✅ \
                      to approve or ❌ to deny, or reply `!approve ab12cd` / `!deny ab12cd`.";
        assert_eq!(approval_request_id(prompt), Some("ab12cd"));
        assert_eq!(approval_request_id("Refunded."), None);
        assert!(is_approval_note("✅ Approved by Eval approver."));
        assert!(!is_approval_note("Done."));
    }

    #[test]
    fn parses_a_scenario() {
        let s: Scenario = serde_json::from_value(serde_json::json!({
            "name": "x",
            "mock": [{"tool": "t", "input": {"a": 1}}, {"text": "done"}, {"refusal": true}],
            "turns": [{"user": "hi", "expect": {"tool_calls": ["t"], "contains": ["done"]}}],
        }))
        .unwrap();
        assert_eq!(s.turns[0].from, "@user:eval");
        assert_eq!(s.mock[0].reply().stop, crate::StopReason::ToolUse);
        assert_eq!(s.mock[2].reply().stop, crate::StopReason::Refusal);
    }
}
