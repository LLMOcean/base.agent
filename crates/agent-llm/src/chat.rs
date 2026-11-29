//! The tool loop: stream a response, run requested tools, repeat until the model is done.
//!
//! History handling follows the API's rules for thinking models: within one loop the message
//! list is append-only and assistant content is echoed back unchanged (thinking blocks and
//! signatures included); earlier conversation turns are plain text.

use std::time::Instant;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future::join_all;
use serde_json::{Value, json};

use crate::sse::{StreamEvent, Turn};
use crate::tools::{ToolOutput, ToolSet, validate};
use crate::{LlmError, LlmProvider, LlmRequest};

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

/// Run the conversation `messages` (Anthropic message format, last one from the user).
pub async fn run_chat(
    provider: &dyn LlmProvider,
    tools: &ToolSet,
    system: &str,
    mut messages: Vec<Value>,
    max_rounds: u32,
    sink: &mut dyn ChatSink,
) -> Result<ChatOutcome, LlmError> {
    let definitions = tools.definitions();
    let mut shown = String::new(); // text of finished rounds
    for round in 1..=max_rounds.max(1) {
        let request = LlmRequest {
            system: system.to_owned(),
            messages: messages.clone(),
            tools: definitions.clone(),
        };
        let started = Instant::now();
        let mut stream = provider.stream(&request).await?;
        let mut current = String::new();
        let mut turn: Option<Turn> = None;
        while let Some(event) = stream.next().await {
            match event? {
                StreamEvent::TextDelta(t) => {
                    current.push_str(&t);
                    sink.update(&join(&shown, &current)).await;
                }
                StreamEvent::FallbackBoundary => tracing::info!("refusal fallback took over"),
                StreamEvent::Done(t) => turn = Some(t),
            }
        }
        let turn = turn.ok_or_else(|| LlmError::Stream("no response".into()))?;
        tracing::info!(
            round,
            model = %turn.model,
            stop_reason = turn.stop_reason.as_deref().unwrap_or("none"),
            input_tokens = turn.usage["input_tokens"].as_u64(),
            output_tokens = turn.usage["output_tokens"].as_u64(),
            cache_read = turn.usage["cache_read_input_tokens"].as_u64(),
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "llm response"
        );

        match turn.stop_reason.as_deref() {
            Some("refusal") => {
                // A refusal can cut output (and tool inputs) off: discard it, run nothing.
                return Ok(ChatOutcome {
                    text: REFUSAL_TEXT.into(),
                    stop: ChatStop::Refused,
                    rounds: round,
                });
            }
            Some("max_tokens") => {
                // Truncated tool inputs often still parse: never run this turn's tools.
                return Ok(ChatOutcome {
                    text: join(&join(&shown, &turn.text()), "_(response truncated)_"),
                    stop: ChatStop::Truncated,
                    rounds: round,
                });
            }
            Some("tool_use") if !turn.tool_calls().is_empty() => {
                shown = join(&shown, &turn.text());
                let names: Vec<&str> = turn
                    .tool_calls()
                    .iter()
                    .filter_map(|c| c["name"].as_str())
                    .collect();
                sink.status(&shown, Some(&format!("🔧 using {}…", names.join(", "))))
                    .await;
                messages.push(json!({ "role": "assistant", "content": turn.echo_content() }));
                // Run in parallel; all results go back in one user message.
                let results = join_all(
                    turn.tool_calls()
                        .into_iter()
                        .map(|call| run_tool(tools, call, &turn)),
                )
                .await;
                messages.push(json!({ "role": "user", "content": results }));
                sink.status(&shown, None).await;
            }
            _ => {
                return Ok(ChatOutcome {
                    text: join(&shown, &turn.text()),
                    stop: ChatStop::Completed,
                    rounds: round,
                });
            }
        }
    }
    Ok(ChatOutcome {
        text: join(
            &shown,
            &format!("_(stopped after {max_rounds} tool rounds)_"),
        ),
        stop: ChatStop::ToolLimit,
        rounds: max_rounds,
    })
}

async fn run_tool(tools: &ToolSet, call: &Value, turn: &Turn) -> Value {
    let id = call["id"].as_str().unwrap_or_default();
    let name = call["name"].as_str().unwrap_or_default();
    let started = Instant::now();
    let output = if let Some(raw) = turn.invalid_tool_inputs.get(id) {
        ToolOutput::error(json!({ "INVALID_JSON": raw }).to_string())
    } else if let Some(tool) = tools.get(name) {
        match validate(&tool.input_schema(), &call["input"]) {
            Ok(()) => tool.call(call["input"].clone()).await,
            Err(problem) => ToolOutput::error(format!("invalid input: {problem}")),
        }
    } else {
        ToolOutput::error(format!("unknown tool `{name}`"))
    };
    // Metadata only: tool inputs and outputs can contain message content.
    tracing::info!(
        tool = name,
        is_error = output.is_error,
        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "tool call"
    );
    json!({
        "type": "tool_result",
        "tool_use_id": id,
        "content": output.text,
        "is_error": output.is_error,
    })
}
