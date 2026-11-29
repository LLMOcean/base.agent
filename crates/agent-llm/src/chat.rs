//! The tool loop: stream a response, run requested tools, repeat until the model is done.
//!
//! History handling follows the API's rules for thinking models: within one loop the message
//! list is append-only and assistant content is echoed back unchanged (opaque provider blocks
//! included); earlier conversation turns are plain text.

use std::time::Instant;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future::join_all;
use serde_json::json;
use tracing::Instrument;

use crate::model::{Message, ModelRequest, Part, Response, Role, StopReason, StreamEvent, Usage};
use crate::tools::{ToolContext, ToolOutput, ToolSet, validate};
use crate::{LlmError, LlmProvider};

/// How a chat ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatStop {
    Completed,
    /// The model (or a safety classifier) declined; partial output was discarded.
    Refused,
    /// Hit `max_tokens`.
    Truncated,
    /// Hit `max_tool_rounds`.
    ToolLimit,
}

/// Result of [`run_chat`].
#[derive(Debug, Clone, PartialEq)]
pub struct ChatOutcome {
    /// The full answer to show (all rounds' text).
    pub text: String,
    pub stop: ChatStop,
    pub rounds: u32,
    /// Summed over all rounds.
    pub usage: Usage,
    /// Model of the last response.
    pub model: String,
    /// Names of the tools called, in order.
    pub tool_calls: Vec<String>,
}

/// Receives progress while the model works. Default methods ignore it.
#[async_trait]
pub trait ChatSink: Send {
    /// The answer so far (all text, complete or not).
    async fn update(&mut self, _text: &str) {}
    /// A status line, e.g. while tools run; `None` clears it.
    async fn status(&mut self, _text: &str, _status: Option<&str>) {}
}

/// A sink that ignores progress.
pub struct NullSink;
impl ChatSink for NullSink {}

pub const REFUSAL_TEXT: &str = "Sorry, I can't help with that request.";

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_owned(),
        (_, true) => a.to_owned(),
        _ => format!("{a}\n\n{b}"),
    }
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Run `request` (its last message from the user) with `tools`, for up to `max_rounds` model
/// calls. `request.tools` is replaced by the tool set's specs.
pub async fn run_chat(
    provider: &dyn LlmProvider,
    tools: &ToolSet,
    ctx: &ToolContext,
    mut request: ModelRequest,
    max_rounds: u32,
    sink: &mut dyn ChatSink,
) -> Result<ChatOutcome, LlmError> {
    request.tools = tools.specs();
    let mut outcome = ChatOutcome {
        text: String::new(), // text of finished rounds
        stop: ChatStop::Completed,
        rounds: 0,
        usage: Usage::default(),
        model: String::new(),
        tool_calls: Vec::new(),
    };
    for round in 1..=max_rounds.max(1) {
        outcome.rounds = round;
        let response = stream_round(provider, &request, &outcome.text, sink).await?;
        outcome.usage += response.usage;
        outcome.model.clone_from(&response.model);
        let shown = &outcome.text;

        match response.stop {
            StopReason::Refusal => {
                // A refusal can cut output (and tool inputs) off: discard it, run nothing.
                outcome.text = REFUSAL_TEXT.into();
                outcome.stop = ChatStop::Refused;
                return Ok(outcome);
            }
            StopReason::MaxTokens => {
                // Truncated tool inputs often still parse: never run this turn's tools.
                outcome.text = join(&join(shown, &response.text()), "_(response truncated)_");
                outcome.stop = ChatStop::Truncated;
                return Ok(outcome);
            }
            StopReason::PauseTurn if round < max_rounds.max(1) => {
                // A server-side tool loop (e.g. web search) paused: send the conversation with
                // the paused response again, without a new user message; the API resumes.
                outcome.text = join(shown, &response.text());
                request.messages.push(response.message);
            }
            StopReason::ToolUse if !response.tool_calls().is_empty() => {
                outcome.text = join(shown, &response.text());
                let names: Vec<String> = response
                    .tool_calls()
                    .iter()
                    .map(|(_, name, _)| (*name).to_owned())
                    .collect();
                sink.status(
                    &outcome.text,
                    Some(&format!("🔧 using {}…", names.join(", "))),
                )
                .await;
                outcome.tool_calls.extend(names);
                // Run in parallel; all results go back in one user message.
                let results = join_all(
                    response
                        .tool_calls()
                        .into_iter()
                        .map(|(id, name, input)| run_tool(tools, ctx, &response, id, name, input)),
                )
                .await;
                request.messages.push(response.message);
                request.messages.push(Message {
                    role: Role::User,
                    parts: results,
                });
                sink.status(&outcome.text, None).await;
            }
            _ => {
                outcome.text = join(shown, &response.text());
                return Ok(outcome);
            }
        }
    }
    outcome.text = join(
        &outcome.text,
        &format!("_(stopped after {max_rounds} tool rounds)_"),
    );
    outcome.stop = ChatStop::ToolLimit;
    Ok(outcome)
}

/// One model call, streaming text to the sink.
/// One model call, in an OpenTelemetry GenAI `chat {model}` span (metadata only: no prompt
/// or completion content).
async fn stream_round(
    provider: &dyn LlmProvider,
    request: &ModelRequest,
    shown: &str,
    sink: &mut dyn ChatSink,
) -> Result<Response, LlmError> {
    let model = request.model.as_deref().unwrap_or(provider.model());
    let span = tracing::info_span!(
        "gen_ai.chat",
        "otel.name" = format!("chat {model}"),
        "otel.kind" = "client",
        "gen_ai.operation.name" = "chat",
        "gen_ai.provider.name" = provider.name(),
        "gen_ai.request.model" = model,
        "gen_ai.response.model" = tracing::field::Empty,
        "gen_ai.response.finish_reasons" = tracing::field::Empty,
        "gen_ai.usage.input_tokens" = tracing::field::Empty,
        "gen_ai.usage.output_tokens" = tracing::field::Empty,
        "error.type" = tracing::field::Empty,
    );
    let result = stream_round_inner(provider, request, shown, sink)
        .instrument(span.clone())
        .await;
    match &result {
        Ok(r) => {
            span.record("gen_ai.response.model", r.model.as_str());
            span.record("gen_ai.response.finish_reasons", finish_reason(&r.stop));
            span.record("gen_ai.usage.input_tokens", r.usage.input_tokens);
            span.record("gen_ai.usage.output_tokens", r.usage.output_tokens);
        }
        Err(e) => {
            span.record("error.type", error_type(e));
        }
    }
    result
}

fn finish_reason(stop: &StopReason) -> &str {
    match stop {
        StopReason::EndTurn => "end_turn",
        StopReason::ToolUse => "tool_use",
        StopReason::MaxTokens => "max_tokens",
        StopReason::PauseTurn => "pause_turn",
        StopReason::Refusal => "refusal",
        StopReason::Other(o) => o,
    }
}

fn error_type(e: &LlmError) -> &'static str {
    match e {
        LlmError::Config(_) => "config",
        LlmError::Api { .. } => "api",
        LlmError::Http(_) => "http",
        LlmError::Stream(_) => "stream",
        LlmError::Refused => "refused",
        LlmError::Output(_) => "output",
    }
}

async fn stream_round_inner(
    provider: &dyn LlmProvider,
    request: &ModelRequest,
    shown: &str,
    sink: &mut dyn ChatSink,
) -> Result<Response, LlmError> {
    let started = Instant::now();
    let mut stream = provider.stream(request).await?;
    let mut current = String::new();
    let mut done = None;
    while let Some(event) = stream.next().await {
        match event? {
            StreamEvent::TextDelta(t) => {
                current.push_str(&t);
                sink.update(&join(shown, &current)).await;
            }
            StreamEvent::Notice(notice) => tracing::info!(provider = provider.name(), notice),
            StreamEvent::Done(r) => done = Some(r),
        }
    }
    let response = done.ok_or_else(|| LlmError::Stream("no response".into()))?;
    tracing::info!(
        provider = provider.name(),
        model = %response.model,
        stop_reason = ?response.stop,
        input_tokens = response.usage.input_tokens,
        output_tokens = response.usage.output_tokens,
        cache_read = response.usage.cache_read_tokens,
        elapsed_ms = ms(started),
        "llm response"
    );
    Ok(response)
}

async fn run_tool(
    tools: &ToolSet,
    ctx: &ToolContext,
    response: &Response,
    id: &str,
    name: &str,
    input: &serde_json::Value,
) -> Part {
    let span = tracing::info_span!(
        "gen_ai.execute_tool",
        "otel.name" = format!("execute_tool {name}"),
        "gen_ai.operation.name" = "execute_tool",
        "gen_ai.tool.name" = name,
        "gen_ai.tool.call.id" = id,
        "error.type" = tracing::field::Empty,
    );
    let part = run_tool_inner(tools, ctx, response, id, name, input)
        .instrument(span.clone())
        .await;
    if matches!(part, Part::ToolResult { is_error: true, .. }) {
        span.record("error.type", "tool_error");
    }
    part
}

async fn run_tool_inner(
    tools: &ToolSet,
    ctx: &ToolContext,
    response: &Response,
    id: &str,
    name: &str,
    input: &serde_json::Value,
) -> Part {
    let started = Instant::now();
    let output = if let Some(raw) = response.invalid_tool_inputs.get(id) {
        ToolOutput::error(json!({ "INVALID_JSON": raw }).to_string())
    } else if let Some(tool) = tools.get(name) {
        match validate(&tool.input_schema(), input) {
            Ok(()) => tool.call(input.clone(), ctx).await,
            Err(problem) => ToolOutput::error(format!("invalid input: {problem}")),
        }
    } else {
        ToolOutput::error(format!("unknown tool `{name}`"))
    };
    // Metadata only: tool inputs and outputs can contain message content.
    tracing::info!(
        tool = name,
        is_error = output.is_error,
        elapsed_ms = ms(started),
        "tool call"
    );
    Part::ToolResult {
        id: id.to_owned(),
        content: output.text,
        is_error: output.is_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockProvider, MockReply};
    use crate::tool;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, schemars::JsonSchema)]
    struct Echo {
        text: String,
    }

    fn tools() -> ToolSet {
        let mut set = ToolSet::new();
        set.add(tool("echo", "Echo text.", |a: Echo, ctx: ToolContext| async move {
            format!("{} (for {})", a.text, ctx.sender.id)
        }));
        set
    }

    fn request(text: &str) -> ModelRequest {
        ModelRequest {
            system: "sys".into(),
            messages: vec![Message::user(text)],
            ..ModelRequest::default()
        }
    }

    #[tokio::test]
    async fn runs_tools_and_feeds_results_back() {
        let mock = MockProvider::new([
            MockReply::text("Checking.").with_tool("echo", json!({"text": "hi"})),
            MockReply::text("Done."),
        ]);
        let out = run_chat(
            &mock,
            &tools(),
            &ToolContext::detached(),
            request("go"),
            5,
            &mut NullSink,
        )
        .await
        .unwrap();
        assert_eq!(out.text, "Checking.\n\nDone.");
        assert_eq!(out.stop, ChatStop::Completed);
        assert_eq!(out.rounds, 2);
        assert_eq!(out.tool_calls, ["echo"]);
        assert_eq!(out.usage.output_tokens, 20, "summed over rounds");
        let reqs = mock.requests();
        assert_eq!(reqs[0].tools[0].name, "echo");
        let second = &reqs[1].messages;
        assert_eq!(
            second.len(),
            3,
            "append-only: user, assistant echo, tool results"
        );
        assert_eq!(second[0], Message::user("go"));
        assert_eq!(
            second[2].parts,
            vec![Part::ToolResult {
                id: "call_0".into(),
                content: "hi (for local)".into(),
                is_error: false
            }]
        );
    }

    #[tokio::test]
    async fn pause_turn_resends_the_paused_response_without_a_new_user_message() {
        let paused = MockReply {
            stop: StopReason::PauseTurn,
            ..MockReply::text("Searching…")
        };
        let mock = MockProvider::new([paused, MockReply::text("Found it.")]);
        let out = run_chat(
            &mock,
            &tools(),
            &ToolContext::detached(),
            request("go"),
            5,
            &mut NullSink,
        )
        .await
        .unwrap();
        assert_eq!(out.text, "Searching…\n\nFound it.");
        let second = &mock.requests()[1].messages;
        assert_eq!(
            second.len(),
            2,
            "user + the paused assistant response, nothing added"
        );
        assert_eq!(second[1].role, Role::Assistant);
    }

    #[tokio::test]
    async fn refusal_and_truncation_never_run_tools() {
        for (reply, stop) in [
            (MockReply::refusal(), ChatStop::Refused),
            (
                MockReply::text("par")
                    .with_tool("echo", json!({"text": "x"}))
                    .truncated(),
                ChatStop::Truncated,
            ),
        ] {
            let mock = MockProvider::new([reply]);
            let out = run_chat(
                &mock,
                &tools(),
                &ToolContext::detached(),
                request("go"),
                5,
                &mut NullSink,
            )
            .await
            .unwrap();
            assert_eq!(out.stop, stop);
            assert!(out.tool_calls.is_empty());
            assert_eq!(mock.requests().len(), 1);
        }
    }

    #[tokio::test]
    async fn bad_input_unknown_tools_and_round_limit() {
        let mock = MockProvider::new([
            MockReply::tool("echo", json!({"text": 5})),
            MockReply::tool("nope", json!({})),
            MockReply::tool("echo", json!({"text": "x"})),
        ]);
        let out = run_chat(
            &mock,
            &tools(),
            &ToolContext::detached(),
            request("go"),
            3,
            &mut NullSink,
        )
        .await
        .unwrap();
        assert_eq!(out.stop, ChatStop::ToolLimit);
        let reqs = mock.requests();
        let result = |i: usize| reqs[i].messages.last().unwrap().parts[0].clone();
        assert!(
            matches!(result(1), Part::ToolResult { is_error: true, content, .. } if content.contains("must be of type string"))
        );
        assert!(
            matches!(result(2), Part::ToolResult { is_error: true, content, .. } if content.contains("unknown tool"))
        );
    }
}
