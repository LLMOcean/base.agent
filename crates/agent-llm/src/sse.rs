//! Server-sent events: a generic line parser ([`SseLines`]) and the Claude Messages API
//! accumulator ([`Accumulator`]), which builds a complete [`Turn`] and converts it to a neutral
//! [`Response`].
//!
//! Claude blocks are kept as raw JSON so everything the API sends (thinking + signature,
//! fallback markers, unknown future types) can be echoed back verbatim in the tool loop; in the
//! neutral message they become [`Part::Opaque`].

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

use crate::LlmError;
use crate::http::StreamParser;
use crate::model::{Message, Part, Response, Role, StopReason, StreamEvent, Usage};

/// Provider tag of Claude opaque parts.
pub(crate) const ANTHROPIC: &str = "anthropic";

/// Splits an SSE byte stream into event data payloads (`data:` lines joined per event).
#[derive(Default)]
pub(crate) struct SseLines {
    line: Vec<u8>,
    data: String,
}

impl SseLines {
    /// Feed bytes; returns the data of every event they complete.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for &b in bytes {
            if b != b'\n' {
                self.line.push(b);
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let line = String::from_utf8_lossy(&line);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.is_empty() {
                let data = std::mem::take(&mut self.data);
                if !data.is_empty() {
                    out.push(data);
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
            // `event:` lines are redundant with the JSON payload; `:` lines are comments.
        }
        out
    }

    /// Data of an event the body ended in without a blank line.
    pub(crate) fn flush(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.line);
        let rest = String::from_utf8_lossy(&rest);
        if let Some(d) = rest.trim_end().strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(d.trim_start());
        }
        let data = std::mem::take(&mut self.data);
        (!data.is_empty()).then_some(data)
    }
}

/// One complete assistant response.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Turn {
    /// Content blocks in order, as the API sent them.
    pub content: Vec<Value>,
    pub stop_reason: Option<String>,
    pub stop_details: Option<Value>,
    /// Model that produced the message (a fallback model if one took over).
    pub model: String,
    /// Final usage (`message_start` merged with `message_delta`).
    pub usage: Value,
    /// `tool_use` blocks whose streamed input wasn't valid JSON: id → the raw input text.
    pub invalid_tool_inputs: HashMap<String, String>,
}

impl Turn {
    /// Index of the last `fallback` block: content before it belongs to a declined attempt.
    fn boundary(&self) -> usize {
        self.content
            .iter()
            .rposition(|b| b["type"] == "fallback")
            .map_or(0, |i| i + 1)
    }

    #[cfg(test)]
    /// Text of the response. After a mid-output fallback the fallback model continues from
    /// the partial text, so text on both sides of the boundary belongs to the answer.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect()
    }

    #[cfg(test)]
    /// Tool calls to run: `tool_use` blocks after the last fallback boundary.
    pub fn tool_calls(&self) -> Vec<&Value> {
        self.content[self.boundary()..]
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .collect()
    }

    /// Content to append as the assistant message for the next request. Everything is echoed
    /// unchanged, except that before the last `fallback` block only `text` blocks (and the
    /// `fallback` blocks themselves, in place) are kept — the documented echo rule for a
    /// mid-output fallback.
    pub fn echo_content(&self) -> Vec<Value> {
        let boundary = self.boundary();
        self.content
            .iter()
            .enumerate()
            .filter(|(i, b)| *i >= boundary || b["type"] == "text" || b["type"] == "fallback")
            .map(|(_, b)| b.clone())
            .collect()
    }

    /// The neutral response: echo content as parts (plain text and `tool_use` become
    /// [`Part::Text`] / [`Part::ToolCall`], everything else stays opaque).
    pub fn to_response(&self) -> Response {
        let parts = self
            .echo_content()
            .into_iter()
            .map(|block| match block["type"].as_str() {
                Some("text") => Part::Text(block["text"].as_str().unwrap_or_default().to_owned()),
                Some("tool_use") => Part::ToolCall {
                    id: block["id"].as_str().unwrap_or_default().to_owned(),
                    name: block["name"].as_str().unwrap_or_default().to_owned(),
                    input: block["input"].clone(),
                },
                _ => Part::Opaque {
                    provider: ANTHROPIC.into(),
                    block,
                },
            })
            .collect();
        let stop = match self.stop_reason.as_deref() {
            Some("end_turn" | "stop_sequence") | None => StopReason::EndTurn,
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens") => StopReason::MaxTokens,
            Some("refusal") => StopReason::Refusal,
            Some("pause_turn") => StopReason::PauseTurn,
            Some(other) => StopReason::Other(other.to_owned()),
        };
        let n = |k: &str| self.usage[k].as_u64().unwrap_or_default();
        Response {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            stop,
            usage: Usage {
                input_tokens: n("input_tokens"),
                output_tokens: n("output_tokens"),
                cache_read_tokens: n("cache_read_input_tokens"),
                cache_write_tokens: n("cache_creation_input_tokens"),
            },
            model: self.model.clone(),
            invalid_tool_inputs: self.invalid_tool_inputs.clone(),
        }
    }
}

/// Claude SSE parser + block accumulator.
#[derive(Default)]
pub struct Accumulator {
    lines: SseLines,
    message: Map<String, Value>,
    blocks: BTreeMap<u64, Value>,
    partial_json: HashMap<u64, String>,
    stop_reason: Option<String>,
    stop_details: Option<Value>,
    usage: Map<String, Value>,
    invalid: HashMap<String, String>,
    done: bool,
}

impl Accumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes; returns the events they complete.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
        for data in self.lines.feed(bytes) {
            self.event(&data, &mut events)?;
        }
        Ok(events)
    }

    /// The complete turn so far (exposed for tests).
    pub fn turn(&self) -> Turn {
        Turn {
            content: self.blocks.values().cloned().collect(),
            stop_reason: self.stop_reason.clone(),
            stop_details: self.stop_details.clone(),
            model: self
                .message
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            usage: Value::Object(self.usage.clone()),
            invalid_tool_inputs: self.invalid.clone(),
        }
    }

    fn event(&mut self, data: &str, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let ev: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Stream(format!("invalid event JSON: {e}")))?;
        match ev["type"].as_str().unwrap_or_default() {
            "message_start" => {
                if let Some(m) = ev["message"].as_object() {
                    self.message = m.clone();
                    if let Some(u) = m.get("usage").and_then(Value::as_object) {
                        self.usage = u.clone();
                    }
                }
            }
            "content_block_start" => {
                let index = ev["index"].as_u64().unwrap_or_default();
                let block = ev["content_block"].clone();
                if block["type"] == "fallback" {
                    // Text shown so far stays: the fallback model continues from it.
                    events.push(StreamEvent::Notice("refusal fallback took over"));
                }
                if block["type"] == "text"
                    && let Some(t) = block["text"].as_str()
                    && !t.is_empty()
                {
                    events.push(StreamEvent::TextDelta(t.to_owned()));
                }
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let index = ev["index"].as_u64().unwrap_or_default();
                let delta = &ev["delta"];
                let Some(block) = self.blocks.get_mut(&index) else {
                    return Ok(());
                };
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        let t = delta["text"].as_str().unwrap_or_default();
                        append(block, "text", t);
                        events.push(StreamEvent::TextDelta(t.to_owned()));
                    }
                    "input_json_delta" => {
                        let p = delta["partial_json"].as_str().unwrap_or_default();
                        self.partial_json.entry(index).or_default().push_str(p);
                    }
                    "thinking_delta" => {
                        append(
                            block,
                            "thinking",
                            delta["thinking"].as_str().unwrap_or_default(),
                        );
                    }
                    "signature_delta" => {
                        block["signature"] = delta["signature"].clone();
                    }
                    "citations_delta" => {
                        if !block["citations"].is_array() {
                            block["citations"] = Value::Array(Vec::new());
                        }
                        if let Some(list) = block["citations"].as_array_mut() {
                            list.push(delta["citation"].clone());
                        }
                    }
                    other => tracing::debug!(delta = other, "ignoring unknown delta type"),
                }
            }
            "content_block_stop" => {
                let index = ev["index"].as_u64().unwrap_or_default();
                if let (Some(block), Some(raw)) = (
                    self.blocks.get_mut(&index),
                    self.partial_json.remove(&index),
                ) {
                    // Strict parse; eager input streaming means the API didn't validate it.
                    match serde_json::from_str::<Value>(&raw) {
                        Ok(input) if input.is_object() => block["input"] = input,
                        _ if raw.trim().is_empty() => block["input"] = Value::Object(Map::new()),
                        _ => {
                            let id = block["id"].as_str().unwrap_or_default().to_owned();
                            block["input"] = Value::Object(Map::new());
                            self.invalid.insert(id, raw);
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(r) = ev["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(r.to_owned());
                }
                if !ev["delta"]["stop_details"].is_null() {
                    self.stop_details = Some(ev["delta"]["stop_details"].clone());
                }
                if let Some(u) = ev["usage"].as_object() {
                    self.usage.extend(u.clone());
                }
            }
            "message_stop" => {
                self.done = true;
                events.push(StreamEvent::Done(self.turn().to_response()));
            }
            "error" => {
                let kind = ev["error"]["type"].as_str().unwrap_or("error");
                let msg = ev["error"]["message"].as_str().unwrap_or_default();
                return Err(LlmError::Stream(format!("{kind}: {msg}")));
            }
            _ => {} // ping and future event types
        }
        Ok(())
    }
}

impl StreamParser for Accumulator {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<StreamEvent>, LlmError> {
        Accumulator::feed(self, bytes)
    }

    fn finish(&mut self) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
        if let Some(data) = self.lines.flush() {
            self.event(&data, &mut events)?;
        }
        if self.done {
            Ok(events)
        } else {
            Err(LlmError::Stream("stream ended before message_stop".into()))
        }
    }
}

fn append(block: &mut Value, field: &str, text: &str) {
    let current = block[field].as_str().unwrap_or_default().to_owned();
    block[field] = Value::String(current + text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sse(events: &[Value]) -> String {
        events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect()
    }

    fn run(stream: &str, chunk: usize) -> (Vec<StreamEvent>, Turn) {
        let mut acc = Accumulator::new();
        let mut events = Vec::new();
        for piece in stream.as_bytes().chunks(chunk) {
            events.extend(acc.feed(piece).unwrap());
        }
        assert!(
            matches!(events.last(), Some(StreamEvent::Done(_))),
            "no Done event"
        );
        (events, acc.turn())
    }

    fn tool_stream(partial: &[&str]) -> String {
        let mut evs = vec![
            json!({"type":"message_start","message":{"id":"msg_1","model":"claude-opus-5-5","usage":{"input_tokens":10}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig=="}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Let me "}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"check."}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}}),
        ];
        for p in partial {
            evs.push(json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":p}}));
        }
        evs.extend([
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"ping"}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}),
            json!({"type":"message_stop"}),
        ]);
        sse(&evs)
    }

    #[test]
    fn accumulates_text_thinking_and_tool_input_across_chunk_boundaries() {
        for chunk in [1, 7, 4096] {
            let (events, turn) = run(&tool_stream(&["{\"order_", "id\": \"47", "11\"}"]), chunk);
            let deltas: String = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::TextDelta(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(deltas, "Let me check.");
            assert_eq!(turn.text(), "Let me check.");
            assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
            assert_eq!(turn.model, "claude-opus-5-5");
            assert_eq!(turn.usage["input_tokens"], 10);
            assert_eq!(turn.usage["output_tokens"], 42);
            assert_eq!(turn.content[0]["signature"], "sig==");
            let calls = turn.tool_calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["input"], json!({"order_id": "4711"}));
            assert!(turn.invalid_tool_inputs.is_empty());
            // Echo keeps every block, thinking included, unchanged.
            assert_eq!(turn.echo_content(), turn.content);
            // Neutral form: thinking opaque, then text, then the tool call.
            let Some(StreamEvent::Done(response)) = events.last() else {
                unreachable!()
            };
            assert!(matches!(
                &response.message.parts[0],
                Part::Opaque { provider, block } if provider == "anthropic" && block["signature"] == "sig=="
            ));
            assert_eq!(
                response.message.parts[1],
                Part::Text("Let me check.".into())
            );
            assert_eq!(
                response.tool_calls(),
                vec![("toolu_1", "lookup", &json!({"order_id": "4711"}))]
            );
            assert_eq!(response.stop, StopReason::ToolUse);
            assert_eq!(response.usage.input_tokens, 10);
            assert_eq!(response.usage.output_tokens, 42);
        }
    }

    #[test]
    fn invalid_tool_json_is_recorded_not_guessed() {
        let (_, turn) = run(&tool_stream(&["{\"order_id\": \"47\"11\"}"]), 64);
        assert_eq!(turn.tool_calls()[0]["input"], json!({}));
        assert_eq!(
            turn.invalid_tool_inputs.get("toolu_1").map(String::as_str),
            Some("{\"order_id\": \"47\"11\"}")
        );
    }

    #[test]
    fn mid_output_fallback_echo_rule() {
        let stream = sse(&[
            json!({"type":"message_start","message":{"model":"claude-opus-4-8"}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"partial "}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_declined","name":"x","input":{}}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"content_block_start","index":3,"content_block":{"type":"fallback","from":{"model":"a"},"to":{"model":"b"}}}),
            json!({"type":"content_block_stop","index":3}),
            json!({"type":"content_block_start","index":4,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":4,"delta":{"type":"text_delta","text":"final"}}),
            json!({"type":"content_block_stop","index":4}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ]);
        let (events, turn) = run(&stream, 4096);
        assert!(events.contains(&StreamEvent::Notice("refusal fallback took over")));
        assert_eq!(turn.text(), "partial final");
        assert!(
            turn.tool_calls().is_empty(),
            "declined attempt's tools never run"
        );
        let types: Vec<_> = turn
            .echo_content()
            .iter()
            .map(|b| b["type"].clone())
            .collect();
        assert_eq!(types, vec![json!("text"), json!("fallback"), json!("text")]);
        let response = turn.to_response();
        assert!(response.tool_calls().is_empty());
        assert_eq!(response.text(), "partial final");
        assert_eq!(response.model, "claude-opus-4-8");
    }

    #[test]
    fn body_ending_without_message_stop_is_an_error() {
        let mut acc = Accumulator::new();
        acc.feed(sse(&[json!({"type":"message_start","message":{"model":"m"}})]).as_bytes())
            .unwrap();
        assert!(StreamParser::finish(&mut acc).is_err());
    }

    #[test]
    fn error_events_fail_the_stream() {
        let mut acc = Accumulator::new();
        let err = acc
            .feed(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n")
            .unwrap_err();
        assert!(err.to_string().contains("overloaded_error"));
    }
}
