//! [`LlmHandler`]: answer messages (and tasks) with the model, streaming into the chat.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_core::Recorder;
use agent_core::prelude::*;
use async_trait::async_trait;

use crate::Tool;
use crate::chat::{ChatOutcome, ChatSink, NullSink, run_chat};
use crate::metrics::{metered_tool, metered_tools};
use crate::model::Usage;
use crate::model::{Message, ModelRequest, Role};
use crate::multi::{PeerTools, PeerToolsConfig, SubagentConfig, SubagentTool, subagent_tool_name};
use crate::safety::{Limits, TokenBudget, ToolPolicy};
use crate::{LlmConfig, LlmProvider, ToolContext, ToolSet};

const ERROR_TEXT: &str = "Sorry, I couldn't answer that right now.";

/// Answers with the model. Register it as the mention/DM route, a command (`!ask …` answers
/// the arguments), or a task skill (answers `input.text`).
#[derive(Clone)]
pub struct LlmHandler {
    provider: Arc<dyn LlmProvider>,
    tools: ToolSet,
    system_prompt: String,
    template: Option<String>,
    policy: Arc<ToolPolicy>,
    limits: Limits,
    budget: Option<Arc<TokenBudget>>,
    peers: Option<Arc<PeerTools>>,
    subagents: Arc<Vec<SubagentConfig>>,
    recorder: Option<Arc<dyn Recorder>>,
    server_tools: Arc<Vec<serde_json::Value>>,
    files: crate::files::FilesConfig,
    max_tool_rounds: u32,
    edit_interval: Duration,
}

impl LlmHandler {
    pub fn new(provider: Arc<dyn LlmProvider>, tools: ToolSet, config: &LlmConfig) -> Self {
        Self {
            provider,
            tools,
            system_prompt: config.system_prompt.clone(),
            template: None,
            policy: Arc::default(),
            limits: Limits::default(),
            budget: None,
            peers: None,
            subagents: Arc::default(),
            recorder: None,
            server_tools: Arc::default(),
            files: crate::files::FilesConfig::default(),
            max_tool_rounds: config.max_tool_rounds,
            edit_interval: Duration::from_millis(config.stream_edit_interval_ms),
        }
    }

    /// Use `prompt` as the system prompt (`{name}`, `{agent_id}` are filled in).
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    /// Turn the input into a prompt: `{args}` (command arguments), `{text}` (message or task
    /// text) and `{input}` (a task's JSON input) are replaced. Commands keep the chat history,
    /// so e.g. `Summarize the recent conversation.` works.
    #[must_use]
    pub fn with_template(mut self, template: impl Into<String>) -> Self {
        self.template = Some(template.into());
        self
    }

    /// Who may use which tool, and which tools need approval (see [`crate::safety`]).
    #[must_use]
    pub fn with_tool_policy(mut self, policy: ToolPolicy) -> Self {
        self.policy = Arc::new(policy);
        self
    }

    /// Per-message and per-user limits. Clones share the daily budget.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.budget = (limits.daily_tokens_per_user > 0)
            .then(|| Arc::new(TokenBudget::new(limits.daily_tokens_per_user)));
        self.limits = limits;
        self
    }

    /// Offer discovered agents' skills as tools (see [`crate::multi`]).
    #[must_use]
    pub fn with_peer_tools(mut self, config: PeerToolsConfig) -> Self {
        self.peers = config.enabled.then(|| Arc::new(PeerTools::new(config)));
        self
    }

    /// Record tool calls (see [`crate::metrics`]). Model calls are recorded by wrapping the
    /// provider in a [`MeteredProvider`](crate::metrics::MeteredProvider).
    #[must_use]
    pub fn with_recorder(mut self, recorder: Option<Arc<dyn Recorder>>) -> Self {
        self.recorder = recorder;
        self
    }

    /// Provider-run tools to offer (e.g. Claude's `web_search`), filtered by the tool policy's
    /// roles like client tools.
    #[must_use]
    pub fn with_server_tools(mut self, tools: Vec<serde_json::Value>) -> Self {
        self.server_tools = Arc::new(tools);
        self
    }

    /// How files and images sent with a message reach the model (see [`crate::files`]).
    #[must_use]
    pub fn with_files(mut self, files: crate::files::FilesConfig) -> Self {
        self.files = files;
        self
    }

    /// Offer `delegate_<name>` tools for these sub-agents.
    #[must_use]
    pub fn with_subagents(mut self, subagents: Vec<SubagentConfig>) -> Self {
        self.subagents = Arc::new(subagents);
        self
    }

    fn record(&self, user: &str, outcome: &ChatOutcome, sub: &std::sync::Mutex<Usage>) {
        if let Some(budget) = &self.budget {
            let mut usage = outcome.usage;
            usage += *sub
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            budget.record(user, usage.input_tokens + usage.output_tokens);
        }
    }

    /// The tools this handler offers.
    pub fn tools(&self) -> &ToolSet {
        &self.tools
    }

    fn system(&self, ctx: &TurnContext) -> String {
        self.system_prompt
            .replace("{name}", &ctx.agent().name)
            .replace("{agent_id}", &ctx.agent().id)
    }

    fn render(&self, text: &str, task_input: Option<&serde_json::Value>) -> String {
        match &self.template {
            None => text.to_owned(),
            Some(t) => t.replace("{args}", text).replace("{text}", text).replace(
                "{input}",
                &task_input.map(ToString::to_string).unwrap_or_default(),
            ),
        }
    }

    /// The prompt for a system event: the template with `{payload}` (the event's JSON), or the
    /// payload itself without a template.
    fn render_event(&self, event: &agent_core::EventInfo) -> String {
        let payload = event.payload.to_string();
        match &self.template {
            None => payload,
            Some(t) => t
                .replace("{payload}", &payload)
                .replace("{event}", &event.name),
        }
    }
}

#[async_trait]
impl Handler for LlmHandler {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let ctx: &TurnContext = ctx;
        let event = msg
            .event
            .as_ref()
            .filter(|_| msg.kind == MessageKind::Event);
        let (input, is_task) = match (&ctx.task, &ctx.command) {
            _ if event.is_some() => (
                event.map(|e| self.render_event(e)).unwrap_or_default(),
                true,
            ),
            (Some(task), _) => (
                self.render(
                    task.input["text"].as_str().unwrap_or_default(),
                    Some(&task.input),
                ),
                true,
            ),
            (None, Some(cmd)) => (self.render(&cmd.args, None), false),
            (None, None) => (self.render(&msg.content.text, None), false),
        };
        if input.trim().is_empty() {
            return Ok(Reply::text("What would you like to know?"));
        }
        let mut messages = if is_task {
            // Tasks are self-contained: no chat history.
            vec![Message::user(input)]
        } else {
            build_messages(ctx.history(), msg, &input)
        };
        if !is_task && self.files.enabled && !msg.content.attachments.is_empty() {
            let parts = crate::files::attachment_parts(ctx, msg, &self.files).await;
            if let Some(last) = messages.last_mut() {
                last.parts.extend(parts);
            }
        }
        let request = ModelRequest {
            system: self.system(ctx),
            messages,
            server_tools: Vec::new(),
            ..ModelRequest::default()
        };
        let user = format!("{}/{}", msg.channel, msg.sender.id);
        if self.budget.as_ref().is_some_and(|b| !b.allows(&user)) {
            tracing::info!(target: "audit", event = "llm_budget_exhausted", sender = %msg.sender.id,
                channel = %msg.channel, "limit");
            let text =
                "You've reached today's usage limit for this assistant. Please try again tomorrow.";
            return if is_task {
                Err(Error::handler("daily token budget exhausted"))
            } else {
                Ok(Reply::text(text))
            };
        }
        let mut tool_ctx = ToolContext::from_turn(ctx, msg);
        if is_task {
            tool_ctx.approvals = None; // no human in an agent-to-agent task
        }
        // This turn's tools: own + peers', filtered and wrapped by the policy; sub-agents get a
        // subset of those (so delegation never widens what the user may do).
        let mut base = self.tools.clone();
        if let Some(peers) = &self.peers
            && (!is_task || peers.config().in_tasks)
        {
            base.extend(peers.tools(&tool_ctx, &ctx.agent().user_ids).await);
        }
        let mut tools = self
            .policy
            .apply(&base, &tool_ctx, self.limits.max_tool_calls);
        if let Some(r) = &self.recorder {
            tools = metered_tools(&tools, r);
        }
        let sub_usage = Arc::new(std::sync::Mutex::new(Usage::default()));
        let subs: Vec<Arc<dyn Tool>> = self
            .subagents
            .iter()
            .filter(|s| {
                self.policy
                    .allows(&subagent_tool_name(&s.name), &tool_ctx.roles)
            })
            .map(|s| {
                let sub: Arc<dyn Tool> = Arc::new(SubagentTool::new(
                    s,
                    Arc::clone(&self.provider),
                    &tools,
                    Arc::clone(&sub_usage),
                ));
                match &self.recorder {
                    Some(r) => metered_tool(sub, r),
                    None => sub,
                }
            })
            .collect();
        tools.extend(subs);
        // Reminders (when the runtime has them on), for chats only.
        if !is_task
            && let Some(reminders) = ctx.reminders().cloned()
            && self.policy.allows("set_reminder", &tool_ctx.roles)
        {
            tools.add(reminder_tool(
                reminders,
                ctx.conversation_handle(msg),
                msg.sender.id.clone(),
            ));
        }
        let mut request = request;
        request.server_tools = self
            .server_tools
            .iter()
            .filter(|t| {
                t["name"]
                    .as_str()
                    .is_some_and(|name| self.policy.allows(name, &tool_ctx.roles))
            })
            .cloned()
            .collect();

        // Tasks and channels without edits: one reply at the end.
        if is_task || !ctx.capabilities().edits {
            let _ = ctx.typing(msg, true).await;
            let result = run_chat(
                self.provider.as_ref(),
                &tools,
                &tool_ctx,
                request,
                self.max_tool_rounds,
                &mut NullSink,
            )
            .await;
            let _ = ctx.typing(msg, false).await;
            return match result {
                Ok(outcome) => {
                    self.record(&user, &outcome, &sub_usage);
                    Ok(Reply::Message(Content::markdown(
                        outcome.text.clone(),
                        outcome.text,
                    )))
                }
                Err(e) if is_task => Err(Error::handler(format!("llm: {e}"))),
                Err(e) => {
                    tracing::warn!(error = %e, "llm request failed");
                    Ok(Reply::text(ERROR_TEXT))
                }
            };
        }

        // Streaming: one message, edited as the answer grows.
        let _ = ctx.typing(msg, true).await;
        let mut sink = StreamingSink {
            ctx,
            msg,
            interval: self.edit_interval,
            message: None,
            last_edit: Instant::now(),
            last_shown: String::new(),
        };
        let result = run_chat(
            self.provider.as_ref(),
            &tools,
            &tool_ctx,
            request,
            self.max_tool_rounds,
            &mut sink,
        )
        .await;
        let _ = ctx.typing(msg, false).await;
        let text = match result {
            Ok(outcome) => {
                self.record(&user, &outcome, &sub_usage);
                outcome.text
            }
            Err(e) => {
                tracing::warn!(error = %e, "llm request failed");
                match sink.last_answer() {
                    Some(partial) => format!("{partial}\n\n_{ERROR_TEXT}_"),
                    None => ERROR_TEXT.to_owned(),
                }
            }
        };
        sink.finish(&text).await?;
        Ok(Reply::None)
    }
}

/// Streams the answer into one chat message: send on first text, then edit at most once per
/// `interval`, and a final edit with the complete text.
struct StreamingSink<'a> {
    ctx: &'a TurnContext,
    msg: &'a Envelope,
    interval: Duration,
    message: Option<MessageId>,
    last_edit: Instant,
    /// What the chat currently shows.
    last_shown: String,
}

impl StreamingSink<'_> {
    fn last_answer(&self) -> Option<&str> {
        (!self.last_shown.is_empty()).then_some(self.last_shown.as_str())
    }

    async fn show(&mut self, text: &str, force: bool) -> Result<()> {
        if text == self.last_shown || text.trim().is_empty() {
            return Ok(());
        }
        let content = Content::markdown(text, text);
        match &self.message {
            None => {
                let id = self.ctx.send_reply(self.msg, content).await?;
                self.message = Some(id);
            }
            Some(id) => {
                if !force && self.last_edit.elapsed() < self.interval {
                    return Ok(());
                }
                let id = id.clone();
                self.ctx
                    .edit(&id, Outgoing::reply_to(self.msg, content))
                    .await?;
            }
        }
        self.last_edit = Instant::now();
        self.last_shown = text.to_owned();
        Ok(())
    }

    async fn finish(&mut self, text: &str) -> Result<()> {
        self.show(text, true).await
    }
}

#[async_trait]
impl ChatSink for StreamingSink<'_> {
    async fn update(&mut self, text: &str) {
        if let Err(e) = self.show(text, false).await {
            tracing::warn!(error = %e, "streaming update failed");
        }
    }

    async fn status(&mut self, text: &str, status: Option<&str>) {
        let shown = match status {
            Some(s) if text.is_empty() => format!("_{s}_"),
            Some(s) => format!("{text}\n\n_{s}_"),
            None => text.to_owned(),
        };
        if let Err(e) = self.show(&shown, true).await {
            tracing::warn!(error = %e, "streaming status failed");
        }
    }
}

/// Conversation for the model: recent history (same thread) as alternating user/assistant
/// text, then the current message. In group conversations user turns are prefixed with the
/// sender's name so the model can tell people apart.
pub fn build_messages(history: &[HistoryEntry], msg: &Envelope, input: &str) -> Vec<Message> {
    let group = !msg.direct;
    let name = |sender: &Sender| {
        sender
            .display_name
            .clone()
            .unwrap_or_else(|| sender.id.clone())
    };
    let in_thread = |e: &HistoryEntry| match &msg.thread {
        Some(root) => e.thread.as_ref() == Some(root) || e.id.as_str() == root.as_str(),
        None => e.thread.is_none(),
    };

    let mut turns: Vec<(Role, String)> = Vec::new();
    let mut push = |role: Role, text: String| match turns.last_mut() {
        Some((last, prev)) if *last == role => {
            prev.push_str("\n\n");
            prev.push_str(&text);
        }
        _ => turns.push((role, text)),
    };
    for e in history.iter().filter(|e| in_thread(e)) {
        if e.text.trim().is_empty() {
            continue;
        }
        if e.from_agent {
            push(Role::Assistant, e.text.clone());
        } else if group {
            push(Role::User, format!("{}: {}", name(&e.sender), e.text));
        } else {
            push(Role::User, e.text.clone());
        }
    }
    let current = if group {
        format!("{}: {input}", name(&msg.sender))
    } else {
        input.to_owned()
    };
    push(Role::User, current);

    // The conversation must start with a user turn.
    let start = turns
        .iter()
        .position(|(r, _)| *r == Role::User)
        .unwrap_or(0);
    turns
        .drain(start..)
        .map(|(role, text)| match role {
            Role::User => Message::user(text),
            Role::Assistant => Message::assistant(text),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sender(id: &str, name: Option<&str>) -> Sender {
        Sender {
            id: id.into(),
            display_name: name.map(Into::into),
            is_bot: false,
        }
    }

    fn user(id: &str, who: &str, text: &str) -> HistoryEntry {
        HistoryEntry::inbound(&Envelope::new(
            id,
            "mem",
            "c",
            sender(who, None),
            Content::text(text),
        ))
    }

    fn agent(id: &str, text: &str) -> HistoryEntry {
        let me = AgentIdentity {
            id: "a".into(),
            name: "A".into(),
            user_ids: vec!["@a:x".into()],
        };
        HistoryEntry::outbound(&me, id.into(), &Outgoing::new("c", Content::text(text)))
    }

    fn current(text: &str, direct: bool) -> Envelope {
        Envelope::new(
            "now",
            "mem",
            "c",
            sender("@bob:x", Some("Bob")),
            Content::text(text),
        )
        .direct(direct)
    }

    #[test]
    fn direct_history_alternates_without_names() {
        let history = vec![
            agent("0", "stale greeting"),
            user("1", "@bob:x", "hi"),
            agent("2", "hello!"),
        ];
        let msgs = build_messages(&history, &current("how are you?", true), "how are you?");
        assert_eq!(
            msgs,
            vec![
                Message::user("hi"),
                Message::assistant("hello!"),
                Message::user("how are you?"),
            ],
            "leading assistant turns are dropped"
        );
    }

    #[test]
    fn group_history_names_speakers_and_merges_turns() {
        let history = vec![
            user("1", "@alice:x", "lunch?"),
            user("2", "@carol:x", "sure"),
        ];
        let msgs = build_messages(&history, &current("@a what's good?", false), "what's good?");
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].text(),
            "@alice:x: lunch?\n\n@carol:x: sure\n\nBob: what's good?"
        );
    }

    #[test]
    fn threads_only_see_their_own_messages() {
        let mut in_thread = user("2", "@alice:x", "in thread");
        in_thread.thread = Some("root".into());
        let history = vec![
            user("root", "@alice:x", "root msg"),
            user("1", "@alice:x", "elsewhere"),
            in_thread,
        ];
        let msg = current("reply", true).in_thread("root");
        let text = build_messages(&history, &msg, "reply")[0].text();
        assert_eq!(text, "root msg\n\nin thread\n\nreply");
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReminderArgs {
    /// When, from now: e.g. "10m", "2h", "1h30m", "3d".
    #[serde(rename = "in")]
    delay: String,
    /// What to remind the user of, in their words.
    text: String,
}

/// `set_reminder`: remind the person the model is talking to, in this conversation.
fn reminder_tool(
    reminders: Arc<agent_core::Reminders>,
    handle: agent_core::ConversationHandle,
    user: String,
) -> Arc<dyn crate::Tool> {
    crate::tool(
        "set_reminder",
        "Set a reminder for the user in this conversation (kept until the agent restarts).",
        move |args: ReminderArgs, _ctx| {
            let (reminders, handle, user) = (Arc::clone(&reminders), handle.clone(), user.clone());
            async move {
                let delay = agent_core::notify::parse_delay(&args.delay).ok_or_else(|| {
                    format!("can't read the time `{}`; use e.g. 10m, 2h", args.delay)
                })?;
                reminders.add(handle, &user, delay, args.text).map(|r| {
                    format!(
                        "Reminder {} set for {} UTC.",
                        r.id,
                        r.due.format("%Y-%m-%d %H:%M")
                    )
                })
            }
        },
    )
}
