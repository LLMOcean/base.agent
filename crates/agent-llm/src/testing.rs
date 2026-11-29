//! Test kit (feature `testing`). Never call a real model API from `cargo test`.
//!
//! - [`MockProvider`]: an in-process [`LlmProvider`] answering from a script (or a function of
//!   the request); records every [`ModelRequest`]. Use it for handler, agent and eval tests.
//! - [`MockServer`] with [`anthropic`] and [`openai`] builders: HTTP mocks of the Claude
//!   Messages and OpenAI Chat Completions APIs, for wire-format tests of the real clients.
//! - [`TestAgent`]: a whole [`LlmAgent`](crate::LlmAgent) (your extension included) on an
//!   in-memory channel with a mock model, in a few lines.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers: failing loudly is the point

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use crate::model::{
    Message, ModelRequest, Part, ProviderCapabilities, Response, Role, StopReason, StreamEvent,
    Usage,
};
use crate::{EventStream, LlmError, LlmProvider};

/// One scripted model response.
#[derive(Debug, Clone, PartialEq)]
pub struct MockReply {
    pub parts: Vec<Part>,
    pub stop: StopReason,
    pub usage: Usage,
    /// Fail the request with this error message instead of answering.
    pub error: Option<String>,
}

impl MockReply {
    /// A text answer (streamed in word-sized deltas).
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            parts: vec![Part::Text(text.into())],
            stop: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Usage::default()
            },
            error: None,
        }
    }

    /// A response that only calls `name` with `input`.
    pub fn tool(name: &str, input: Value) -> Self {
        Self {
            parts: Vec::new(),
            ..Self::text("")
        }
        .with_tool(name, input)
    }

    /// Add a tool call (ids are assigned in order: `call_0`, `call_1`, ...).
    pub fn with_tool(mut self, name: &str, input: Value) -> Self {
        self.parts
            .retain(|p| !matches!(p, Part::Text(t) if t.is_empty()));
        self.parts.push(Part::ToolCall {
            id: String::new(),
            name: name.into(),
            input,
        });
        self.stop = StopReason::ToolUse;
        self
    }

    /// Structured output: the JSON text of `value`.
    pub fn json(value: Value) -> Self {
        Self::text(value.to_string())
    }

    /// The model declines.
    pub fn refusal() -> Self {
        Self {
            stop: StopReason::Refusal,
            ..Self::text("")
        }
    }

    /// Mark the response as cut off by `max_tokens`.
    pub fn truncated(mut self) -> Self {
        self.stop = StopReason::MaxTokens;
        self
    }

    /// The request fails (like an API error after retries).
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::text("")
        }
    }
}

type Responder = dyn Fn(&ModelRequest) -> MockReply + Send + Sync;

/// In-process scripted provider.
pub struct MockProvider {
    script: Mutex<VecDeque<MockReply>>,
    responder: Option<Box<Responder>>,
    requests: Mutex<Vec<ModelRequest>>,
    responses: Mutex<Vec<Response>>,
    capabilities: ProviderCapabilities,
    next_call: AtomicU64,
}

impl MockProvider {
    /// Answer requests with `replies`, in order; further requests fail.
    pub fn new(replies: impl IntoIterator<Item = MockReply>) -> Self {
        Self {
            script: Mutex::new(replies.into_iter().collect()),
            responder: None,
            requests: Mutex::default(),
            responses: Mutex::default(),
            // Like the Claude API (structured output, server-side web tools).
            capabilities: ProviderCapabilities {
                structured_output: true,
                server_web_search: Some("web_search_20260209"),
                server_web_fetch: Some("web_fetch_20260209"),
                ..ProviderCapabilities::default()
            },
            next_call: AtomicU64::new(0),
        }
    }

    /// Answer every request with `f(request)` (after any scripted replies run out).
    pub fn responding(f: impl Fn(&ModelRequest) -> MockReply + Send + Sync + 'static) -> Self {
        Self {
            responder: Some(Box::new(f)),
            ..Self::new([])
        }
    }

    #[must_use]
    pub fn with_capabilities(mut self, capabilities: ProviderCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Requests received so far.
    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// Responses served so far (to see which tools the model called).
    pub fn responses(&self) -> Vec<Response> {
        self.responses.lock().unwrap().clone()
    }

    /// The text of the last user message of request `i`.
    pub fn user_text(&self, i: usize) -> String {
        self.requests()[i]
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(Message::text)
            .unwrap_or_default()
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn model(&self) -> &str {
        "mock-model"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities
    }

    async fn stream(&self, request: &ModelRequest) -> Result<EventStream, LlmError> {
        self.requests.lock().unwrap().push(request.clone());
        let next = self.script.lock().unwrap().pop_front();
        let reply = match (next, &self.responder) {
            (Some(r), _) => r,
            (None, Some(f)) => f(request),
            (None, None) => return Err(LlmError::Stream("mock script exhausted".into())),
        };
        if let Some(e) = reply.error {
            return Err(LlmError::Api {
                status: 500,
                kind: "mock_error".into(),
                message: e,
            });
        }
        let mut events = Vec::new();
        let mut parts = Vec::new();
        for part in reply.parts {
            match part {
                Part::Text(t) => {
                    // Refusals discard partial output, so don't stream it.
                    if reply.stop != StopReason::Refusal {
                        for word in t.split_inclusive(' ') {
                            events.push(Ok(StreamEvent::TextDelta(word.to_owned())));
                        }
                    }
                    parts.push(Part::Text(t));
                }
                Part::ToolCall { name, input, .. } => {
                    let n = self.next_call.fetch_add(1, Ordering::Relaxed);
                    parts.push(Part::ToolCall {
                        id: format!("call_{n}"),
                        name,
                        input,
                    });
                }
                other => parts.push(other),
            }
        }
        let response = Response {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            stop: reply.stop,
            usage: reply.usage,
            model: "mock-model".into(),
            invalid_tool_inputs: Default::default(),
        };
        self.responses.lock().unwrap().push(response.clone());
        events.push(Ok(StreamEvent::Done(response)));
        Ok(Box::pin(futures_util::stream::iter(events)))
    }
}

// ---- HTTP mocks --------------------------------------------------------------------------------

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;

/// A request the HTTP mock received.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub headers: HeaderMap,
    pub body: Value,
}

/// A scripted HTTP response.
pub enum Scripted {
    /// Claude SSE events (each sent as `event: <type>` + `data: <json>`).
    Sse(Vec<Value>),
    /// OpenAI chunks (each sent as `data: <json>`, then `data: [DONE]`).
    Chunks(Vec<Value>),
    /// An HTTP error with a JSON body.
    Error(u16, Value),
}

#[derive(Clone, Default)]
struct MockState {
    script: Arc<Mutex<VecDeque<Scripted>>>,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

/// HTTP mock of a model API: answers each POST with the next scripted response.
pub struct MockServer {
    /// Base URL for the client config (`llm.base_url`).
    pub base_url: String,
    state: MockState,
}

impl MockServer {
    /// Mock of the Claude Messages API (`POST /v1/messages`).
    pub async fn anthropic(script: Vec<Scripted>) -> Self {
        Self::start("/v1/messages", "", script).await
    }

    /// Mock of OpenAI Chat Completions (`POST /v1/chat/completions`; base URL ends in `/v1`).
    pub async fn openai(script: Vec<Scripted>) -> Self {
        Self::start("/v1/chat/completions", "/v1", script).await
    }

    /// Mock answering POSTs to `path` (e.g. Claude on Bedrock: `/anthropic/v1/messages`); the
    /// base URL is the server root.
    pub async fn at(path: &str, script: Vec<Scripted>) -> Self {
        Self::start(path, "", script).await
    }

    async fn start(path: &str, base_suffix: &str, script: Vec<Scripted>) -> Self {
        let state = MockState {
            script: Arc::new(Mutex::new(script.into())),
            requests: Arc::default(),
        };
        let app = axum::Router::new()
            .route(path, post(handle))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base_url: format!("http://{addr}{base_suffix}"),
            state,
        }
    }

    /// Requests received so far.
    pub fn requests(&self) -> Vec<Recorded> {
        self.state.requests.lock().unwrap().clone()
    }
}

async fn handle(
    State(state): State<MockState>,
    headers: HeaderMap,
    body: String,
) -> axum::response::Response {
    let body: Value = serde_json::from_str(&body).unwrap();
    state
        .requests
        .lock()
        .unwrap()
        .push(Recorded { headers, body });
    let next = state.script.lock().unwrap().pop_front();
    let sse = |text: String| {
        axum::response::Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(text))
            .unwrap()
    };
    match next {
        Some(Scripted::Sse(events)) => sse(events
            .iter()
            .map(|e| {
                format!(
                    "event: {}\ndata: {e}\n\n",
                    e["type"].as_str().unwrap_or("x")
                )
            })
            .collect()),
        Some(Scripted::Chunks(chunks)) => {
            let mut text: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
            text.push_str("data: [DONE]\n\n");
            sse(text)
        }
        Some(Scripted::Error(status, body)) => axum::response::Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => axum::response::Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("mock script exhausted"))
            .unwrap(),
    }
}

/// Builders for Claude Messages API SSE responses.
pub mod anthropic {
    use serde_json::{Value, json};

    use super::Scripted;

    pub fn start() -> Value {
        json!({"type":"message_start","message":{"id":"msg_mock","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":100,"output_tokens":1}}})
    }

    /// An (empty-text) thinking block with a signature, as Claude Opus 5.5 sends by default.
    pub fn thinking(index: u64) -> Vec<Value> {
        vec![
            json!({"type":"content_block_start","index":index,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":index,"delta":{"type":"signature_delta","signature":format!("sig-{index}")}}),
            json!({"type":"content_block_stop","index":index}),
        ]
    }

    /// A text block streamed in several deltas.
    pub fn text(index: u64, chunks: &[&str]) -> Vec<Value> {
        let mut v = vec![
            json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
        ];
        for c in chunks {
            v.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":c}}));
        }
        v.push(json!({"type":"content_block_stop","index":index}));
        v
    }

    /// A tool_use block whose input arrives in JSON fragments.
    pub fn tool_use(index: u64, id: &str, name: &str, json_chunks: &[&str]) -> Vec<Value> {
        let mut v = vec![
            json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),
        ];
        for c in json_chunks {
            v.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":c}}));
        }
        v.push(json!({"type":"content_block_stop","index":index}));
        v
    }

    pub fn end(stop_reason: &str) -> Vec<Value> {
        vec![
            json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens":20}}),
            json!({"type":"message_stop"}),
        ]
    }

    pub fn response(parts: Vec<Vec<Value>>, stop_reason: &str) -> Scripted {
        let mut events = vec![start()];
        for p in parts {
            events.extend(p);
        }
        events.extend(end(stop_reason));
        Scripted::Sse(events)
    }

    /// Text answer: thinking + text.
    pub fn answer(chunks: &[&str]) -> Scripted {
        response(vec![thinking(0), text(1, chunks)], "end_turn")
    }
}

/// Builders for OpenAI Chat Completions streaming responses.
pub mod openai {
    use serde_json::{Value, json};

    use super::Scripted;

    fn chunk(delta: Value, finish: Option<&str>) -> Value {
        json!({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "mock-gpt",
               "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    /// Text deltas.
    pub fn text(chunks: &[&str]) -> Vec<Value> {
        let mut v = vec![chunk(json!({"role": "assistant", "content": ""}), None)];
        v.extend(chunks.iter().map(|c| chunk(json!({"content": c}), None)));
        v
    }

    /// A tool call (`index`-th of the response) whose arguments arrive in fragments.
    pub fn tool_call(index: u64, id: &str, name: &str, args: &[&str]) -> Vec<Value> {
        let mut v = vec![chunk(
            json!({"tool_calls": [{"index": index, "id": id, "type": "function",
                                   "function": {"name": name, "arguments": ""}}]}),
            None,
        )];
        v.extend(args.iter().map(|a| {
            chunk(
                json!({"tool_calls": [{"index": index, "function": {"arguments": a}}]}),
                None,
            )
        }));
        v
    }

    /// Finish chunk plus a usage chunk.
    pub fn end(finish_reason: &str) -> Vec<Value> {
        vec![
            chunk(json!({}), Some(finish_reason)),
            json!({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "mock-gpt",
                   "choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 20}}),
        ]
    }

    pub fn response(parts: Vec<Vec<Value>>, finish_reason: &str) -> Scripted {
        let mut chunks: Vec<Value> = parts.into_iter().flatten().collect();
        chunks.extend(end(finish_reason));
        Scripted::Chunks(chunks)
    }

    /// Text answer.
    pub fn answer(chunks: &[&str]) -> Scripted {
        response(vec![text(chunks)], "stop")
    }
}

// ---- TestAgent ---------------------------------------------------------------------------------

use std::time::Duration;

use agent_core::prelude::*;
use tokio_util::sync::CancellationToken;

use crate::agent::{LlmAgent, LlmAgentConfig, LlmExtension, NoExtension};

/// A test harness for an [`LlmAgent`](crate::LlmAgent): the real agent (config, tools, policy,
/// runtime) on an in-memory channel, answered by a scripted [`MockProvider`].
///
/// ```ignore
/// let mut t = TestAgent::<agent::Extension>::new(LlmAgentConfig::default())
///     .mock([MockReply::tool("word_count", json!({"text": "a b"})), MockReply::text("2 words.")])
///     .start()
///     .await;
/// t.say("How many words in 'a b'?").await
///     .expect_tool("word_count")
///     .expect_reply_contains("2 words");
/// ```
pub struct TestAgent<E: LlmExtension = NoExtension> {
    config: LlmAgentConfig<E::Config>,
    replies: Vec<MockReply>,
    roles: std::collections::BTreeMap<String, Vec<String>>,
    reminders: bool,
}

impl<E: LlmExtension> TestAgent<E> {
    pub fn new(config: LlmAgentConfig<E::Config>) -> Self {
        Self {
            config,
            replies: Vec::new(),
            roles: Default::default(),
            reminders: false,
        }
    }

    /// The `agent:` section of a config file (e.g. the fork's `config/agent.yaml`); relative
    /// paths in it resolve against the project root (the parent of `config/`).
    pub fn from_config_file(path: impl AsRef<std::path::Path>) -> Self {
        let config = agent_runtime::config::load::<LlmAgentConfig<E::Config>>(path.as_ref())
            .unwrap_or_else(|e| panic!("loading {}: {e:#}", path.as_ref().display()));
        let mut agent = config.agent;
        agent.resolve_paths(&crate::agent::project_root(path.as_ref()));
        Self::new(agent)
    }

    /// The model's replies, in order.
    #[must_use]
    pub fn mock(mut self, replies: impl IntoIterator<Item = MockReply>) -> Self {
        self.replies.extend(replies);
        self
    }

    /// Give `user` a role (as `access.roles` would).
    #[must_use]
    pub fn role(mut self, user: &str, role: &str) -> Self {
        self.roles.entry(role.into()).or_default().push(user.into());
        self
    }

    /// Turn reminders on (as `reminders.enabled: true` would): `!remind` and `set_reminder`.
    #[must_use]
    pub fn reminders(mut self) -> Self {
        self.reminders = true;
        self
    }

    /// Start the agent.
    pub async fn start(self) -> RunningTestAgent {
        let mock = Arc::new(MockProvider::new(self.replies));
        let identity = AgentIdentity {
            id: "test-agent".into(),
            name: "Test Agent".into(),
            user_ids: vec!["@agent:test".into()],
        };
        let agent = LlmAgent::<E>::build(self.config, identity.clone(), mock.clone())
            .await
            .unwrap_or_else(|e| panic!("building the agent: {e}"));
        let mut settings = agent_runtime::Settings::default();
        settings.access.roles = self.roles;
        settings.reminders.enabled = self.reminders;
        let (channel, handle) = channel_cli::MemoryChannel::new("test");
        let stop = CancellationToken::new();
        let token = stop.clone();
        let task = tokio::spawn(async move {
            if let Err(e) =
                agent_runtime::run_built(agent, identity, vec![channel as _], settings, token).await
            {
                panic!("test agent failed: {e:#}");
            }
        });
        RunningTestAgent {
            mock,
            handle,
            stop,
            task,
            user: "@user:test".into(),
            next_id: 0,
            last_approval: None,
        }
    }
}

/// A started [`TestAgent`].
pub struct RunningTestAgent {
    mock: Arc<MockProvider>,
    handle: channel_cli::MemoryHandle,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    user: String,
    next_id: u64,
    last_approval: Option<String>,
}

/// What happened in one turn.
#[derive(Debug, Clone)]
pub struct TestTurn {
    /// The agent's answer (approval requests and their notes excluded).
    pub reply: String,
    /// Tools the model called, in order.
    pub tool_calls: Vec<String>,
    /// Requests the model got in this turn.
    pub requests: Vec<ModelRequest>,
}

impl TestTurn {
    #[track_caller]
    pub fn expect_tool(&self, name: &str) -> &Self {
        assert!(
            self.tool_calls.iter().any(|t| t == name),
            "expected a call to `{name}`, got {:?}",
            self.tool_calls
        );
        self
    }

    #[track_caller]
    pub fn expect_no_tools(&self) -> &Self {
        assert!(
            self.tool_calls.is_empty(),
            "expected no tool calls, got {:?}",
            self.tool_calls
        );
        self
    }

    #[track_caller]
    pub fn expect_reply_contains(&self, text: &str) -> &Self {
        assert!(
            self.reply.contains(text),
            "expected {text:?} in the reply {:?}",
            self.reply
        );
        self
    }
}

impl RunningTestAgent {
    /// Send the next messages as `user` (default `@user:test`).
    pub fn as_user(&mut self, user: &str) -> &mut Self {
        self.user = user.into();
        self
    }

    fn envelope(&mut self, content: Content) -> Envelope {
        self.next_id += 1;
        let sender = Sender {
            id: self.user.clone(),
            display_name: None,
            is_bot: false,
        };
        Envelope::new(
            format!("test-{}", self.next_id),
            "test",
            format!("dm-{}", self.user),
            sender,
            content,
        )
        .direct(true)
    }

    /// The next message the agent sends (e.g. a reminder firing later).
    pub async fn next_message(&mut self) -> String {
        tokio::time::timeout(Duration::from_secs(15), self.handle.recv())
            .await
            .expect("no message from the agent within 15 s")
            .expect("the agent stopped")
            .content
            .text
    }

    /// Send `text` in a direct conversation; wait for the answer. An approval request is
    /// remembered (see [`approve`](Self::approve)) and returned as the reply.
    pub async fn say(&mut self, text: &str) -> TestTurn {
        self.send(Content::text(text)).await
    }

    /// Fire the system event `name` (as a schedule or webhook would) in the current user's
    /// conversation; wait for the answer.
    pub async fn event(&mut self, name: &str, payload: serde_json::Value) -> TestTurn {
        let (requests_before, responses_before) =
            (self.mock.requests().len(), self.mock.responses().len());
        let env = self
            .envelope(Content::text(format!("[event {name}]")))
            .with_event(name, payload);
        self.handle.inject(env).await;
        let reply = self.read_reply().await;
        self.turn(reply, requests_before, responses_before)
    }

    /// Send any content (e.g. with attachments); wait for the answer.
    pub async fn send(&mut self, content: Content) -> TestTurn {
        let (requests_before, responses_before) =
            (self.mock.requests().len(), self.mock.responses().len());
        let env = self.envelope(content);
        self.handle.inject(env).await;
        let reply = self.read_reply().await;
        self.turn(reply, requests_before, responses_before)
    }

    async fn read_reply(&mut self) -> String {
        loop {
            let text = self.next_message().await;
            if text.starts_with("🔐") {
                self.last_approval = text
                    .split("`!approve ")
                    .nth(1)
                    .and_then(|r| r.split('`').next())
                    .map(str::to_owned);
                return text;
            }
            if ["✅ Approved by ", "❌ Denied by ", "⌛ Request "]
                .iter()
                .any(|p| text.starts_with(p))
            {
                continue;
            }
            return text;
        }
    }

    fn turn(&self, reply: String, requests_before: usize, responses_before: usize) -> TestTurn {
        TestTurn {
            reply,
            tool_calls: self.mock.responses()[responses_before..]
                .iter()
                .flat_map(|r| r.tool_calls().into_iter().map(|(_, n, _)| n.to_owned()))
                .collect(),
            requests: self.mock.requests()[requests_before..].to_vec(),
        }
    }

    /// Approve the last approval request as `approver` (who needs an approver role, see
    /// [`TestAgent::role`]); returns the turn's answer.
    pub async fn approve(&mut self, approver: &str) -> TestTurn {
        self.decide(approver, true).await
    }

    /// Deny the last approval request as `approver`.
    pub async fn deny(&mut self, approver: &str) -> TestTurn {
        self.decide(approver, false).await
    }

    async fn decide(&mut self, approver: &str, approve: bool) -> TestTurn {
        let id = self
            .last_approval
            .take()
            .expect("no pending approval request");
        let (requests_before, responses_before) =
            (self.mock.requests().len(), self.mock.responses().len());
        let user = std::mem::replace(&mut self.user, approver.into());
        let command = if approve { "approve" } else { "deny" };
        let mut env = self.envelope(Content::text(format!("!{command} {id}")));
        env.conversation = format!("dm-{user}").into();
        self.user = user;
        self.handle.inject(env).await;
        let reply = self.read_reply().await;
        self.turn(reply, requests_before, responses_before)
    }

    /// The mock model (all requests and responses so far).
    pub fn model(&self) -> &MockProvider {
        &self.mock
    }

    pub async fn stop(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}
