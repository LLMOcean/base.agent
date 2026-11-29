//! Accumulates a Messages API SSE stream into a complete [`Turn`].
//!
//! Blocks are kept as raw JSON so everything the API sends (thinking + signature, fallback
//! markers, citations, unknown future types) can be echoed back verbatim in the tool loop.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

use crate::LlmError;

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

    /// Text of the response. After a mid-output fallback the fallback model continues from
    /// the partial text, so text on both sides of the boundary belongs to the answer.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect()
    }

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
}

/// Event produced while streaming.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// New text for the visible answer.
    TextDelta(String),
    /// A new content block started after a fallback boundary: text shown so far for this
    /// response belonged to a declined attempt.
    FallbackBoundary,
    /// The response is complete.
    Done(Turn),
}

/// Line-oriented SSE parser + block accumulator.
#[derive(Default)]
pub struct Accumulator {
    line: Vec<u8>,
    data: String,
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

    /// Whether `message_stop` was received.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Feed raw bytes; returns the events they complete.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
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
                    self.event(&data, &mut events)?;
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
            // `event:` lines are redundant with the JSON `type`; `:` lines are comments.
        }
        Ok(events)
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
                    events.push(StreamEvent::FallbackBoundary);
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
                events.push(StreamEvent::Done(self.turn()));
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

    fn turn(&self) -> Turn {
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
        let Some(StreamEvent::Done(turn)) = events.last().cloned() else {
            panic!("no Done event")
        };
        (events, turn)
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
        assert!(events.contains(&StreamEvent::FallbackBoundary));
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
