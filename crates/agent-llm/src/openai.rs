//! OpenAI Chat Completions, and the many servers that speak it: Ollama, vLLM, LM Studio,
//! llama.cpp, OpenRouter, LiteLLM, ...

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::config::DEFAULT_MODEL;
use crate::http::StreamParser;
use crate::model::{
    Message, ModelRequest, Part, ProviderCapabilities, Response, Role, StopReason, StreamEvent,
    Usage,
};
use crate::sse::SseLines;
use crate::{EventStream, LlmConfig, LlmError, LlmProvider, http, schema};

const OPENAI: &str = "openai";
const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// Client for OpenAI-compatible Chat Completions APIs.
pub struct OpenAiClient {
    http: reqwest::Client,
    url: String,
    api_key: Option<String>,
    cfg: LlmConfig,
}

impl OpenAiClient {
    /// Build a client. The API key (from config or `OPENAI_API_KEY`) is optional: local servers
    /// such as Ollama don't need one. The base URL comes from config or `OPENAI_BASE_URL`.
    pub fn new(cfg: &LlmConfig) -> Result<Self, LlmError> {
        if cfg.model.is_empty() || cfg.model == DEFAULT_MODEL {
            return Err(LlmError::Config(
                "set llm.model for the openai provider (the model name your server expects)".into(),
            ));
        }
        let api_key = cfg
            .api_key
            .clone()
            .or_else(|| std::env::var("OPENAI_API_KEY").ok())
            .filter(|k| !k.is_empty());
        let base = cfg
            .base_url
            .clone()
            .or_else(|| std::env::var("OPENAI_BASE_URL").ok())
            .unwrap_or_else(|| DEFAULT_BASE_URL.into());
        Ok(Self {
            http: http::client(cfg.read_timeout_secs)?,
            url: format!("{}/chat/completions", base.trim_end_matches('/')),
            api_key,
            cfg: cfg.clone(),
        })
    }

    /// The request body (exposed for tests).
    pub fn body(&self, req: &ModelRequest) -> Value {
        let mut messages = Vec::with_capacity(req.messages.len() + 1);
        if !req.system.is_empty() {
            messages.push(json!({ "role": "system", "content": req.system }));
        }
        for m in &req.messages {
            wire_messages(m, &mut messages);
        }
        let mut body = json!({
            "model": req.model.as_deref().unwrap_or(&self.cfg.model),
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        body[self.cfg.openai.max_tokens_field.as_str()] =
            json!(req.max_tokens.unwrap_or(self.cfg.max_tokens));
        if let Some(effort) = &self.cfg.openai.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        if !req.tools.is_empty() {
            body["tools"] = req
                .tools
                .iter()
                .map(|t| {
                    let mut function = json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    });
                    // Strict mode only for schemas that already meet its rules.
                    if schema::is_strict(&t.input_schema) {
                        function["strict"] = json!(true);
                    }
                    json!({ "type": "function", "function": function })
                })
                .collect();
        }
        if let Some(output) = &req.output_schema {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": { "name": "output", "schema": output, "strict": true },
            });
        }
        body
    }
}

/// One neutral message becomes one or more Chat Completions messages: tool results are
/// separate `tool` messages (sent first, right after the assistant's `tool_calls`).
fn wire_messages(m: &Message, out: &mut Vec<Value>) {
    match m.role {
        Role::User => {
            let mut text = String::new();
            let mut images = Vec::new();
            for p in &m.parts {
                match p {
                    Part::ToolResult {
                        id,
                        content,
                        is_error,
                    } => {
                        let content = if *is_error {
                            format!("Error: {content}")
                        } else {
                            content.clone()
                        };
                        out.push(json!({ "role": "tool", "tool_call_id": id, "content": content }));
                    }
                    Part::Text(t) => text.push_str(t),
                    Part::Image { media_type, data } => images.push(json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{media_type};base64,{data}") },
                    })),
                    Part::Document { name, .. } => {
                        text.push_str(&format!(
                            "\n[document {name}: not supported by this provider]"
                        ));
                    }
                    _ => {}
                }
            }
            if images.is_empty() {
                if !text.is_empty() {
                    out.push(json!({ "role": "user", "content": text }));
                }
            } else {
                let mut content = vec![json!({ "type": "text", "text": text })];
                content.extend(images);
                out.push(json!({ "role": "user", "content": content }));
            }
        }
        Role::Assistant => {
            let text = m.text();
            let calls: Vec<Value> = m
                .parts
                .iter()
                .filter_map(|p| match p {
                    Part::ToolCall { id, name, input } => Some(json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": input.to_string() },
                    })),
                    _ => None,
                })
                .collect();
            let mut msg = json!({ "role": "assistant", "content": text });
            if !calls.is_empty() {
                if text.is_empty() {
                    msg["content"] = Value::Null;
                }
                msg["tool_calls"] = Value::Array(calls);
            }
            out.push(msg);
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiClient {
    fn name(&self) -> &str {
        OPENAI
    }

    fn model(&self) -> &str {
        &self.cfg.model
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            fallbacks: false,
            prompt_caching: false,
            eager_input_streaming: true,
            structured_output: self.cfg.openai.structured_output,
            server_web_search: None,
            server_web_fetch: None,
        }
    }

    async fn check(&self) -> Result<Option<String>, LlmError> {
        let url = self.url.trim_end_matches("/chat/completions").to_owned() + "/models";
        let mut request = self.http.get(&url);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await?;
        match response.status().as_u16() {
            200 => {
                let body: Value = response.json().await.unwrap_or_default();
                let listed = body["data"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|m| m["id"] == self.cfg.model.as_str()));
                if listed {
                    Ok(Some(format!(
                        "server reachable, model {} available",
                        self.cfg.model
                    )))
                } else {
                    Err(LlmError::Config(format!(
                        "the server doesn't list model `{}`",
                        self.cfg.model
                    )))
                }
            }
            401 | 403 => Err(LlmError::Config("the API key was rejected".into())),
            s => Err(LlmError::Config(format!("model list failed: HTTP {s}"))),
        }
    }

    async fn stream(&self, req: &ModelRequest) -> Result<EventStream, LlmError> {
        let body = self.body(req);
        let response = http::send_with_retries(OPENAI, self.cfg.max_retries, || {
            let request = self.http.post(&self.url).json(&body);
            match &self.api_key {
                Some(key) => request.bearer_auth(key),
                None => request,
            }
        })
        .await?;
        Ok(http::event_stream(response, ChunkParser::default()))
    }
}

#[derive(Default)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

/// Accumulates `chat.completion.chunk` events into a [`Response`].
#[derive(Default)]
pub(crate) struct ChunkParser {
    lines: SseLines,
    model: String,
    text: String,
    refusal: bool,
    calls: BTreeMap<u64, PendingCall>,
    finish: Option<String>,
    usage: Usage,
    done: bool,
}

impl ChunkParser {
    fn chunk(&mut self, data: &str, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        if data.trim() == "[DONE]" {
            self.finish_response(events);
            return Ok(());
        }
        let chunk: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Stream(format!("invalid chunk JSON: {e}")))?;
        if let Some(error) = chunk.get("error") {
            let kind = error["type"]
                .as_str()
                .or_else(|| error["code"].as_str())
                .unwrap_or("error");
            let msg = error["message"].as_str().unwrap_or_default();
            return Err(LlmError::Stream(format!("{kind}: {msg}")));
        }
        if let Some(m) = chunk["model"].as_str()
            && self.model.is_empty()
        {
            self.model = m.to_owned();
        }
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            let prompt = u["prompt_tokens"].as_u64().unwrap_or_default();
            let cached = u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or_default();
            self.usage = Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: u["completion_tokens"].as_u64().unwrap_or_default(),
                cache_read_tokens: cached,
                cache_write_tokens: 0,
            };
        }
        let Some(choice) = chunk["choices"].get(0) else {
            return Ok(());
        };
        let delta = &choice["delta"];
        if let Some(t) = delta["content"].as_str()
            && !t.is_empty()
        {
            self.text.push_str(t);
            events.push(StreamEvent::TextDelta(t.to_owned()));
        }
        if delta["refusal"].as_str().is_some_and(|r| !r.is_empty()) {
            self.refusal = true;
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = call["index"].as_u64().unwrap_or_default();
            let pending = self.calls.entry(index).or_default();
            if let Some(id) = call["id"].as_str()
                && pending.id.is_empty()
            {
                pending.id = id.to_owned();
            }
            if let Some(name) = call["function"]["name"].as_str()
                && pending.name.is_empty()
            {
                pending.name = name.to_owned();
            }
            if let Some(args) = call["function"]["arguments"].as_str() {
                pending.arguments.push_str(args);
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.to_owned());
        }
        Ok(())
    }

    fn finish_response(&mut self, events: &mut Vec<StreamEvent>) {
        if self.done {
            return;
        }
        self.done = true;
        let mut parts = Vec::new();
        if !self.text.is_empty() {
            parts.push(Part::Text(std::mem::take(&mut self.text)));
        }
        let mut invalid = HashMap::new();
        for (index, call) in std::mem::take(&mut self.calls) {
            let id = if call.id.is_empty() {
                format!("call_{index}")
            } else {
                call.id
            };
            // Strict parse: tool inputs are validated before anything runs.
            let input = match serde_json::from_str::<Value>(&call.arguments) {
                Ok(v) if v.is_object() => v,
                _ if call.arguments.trim().is_empty() => Value::Object(Map::new()),
                _ => {
                    invalid.insert(id.clone(), call.arguments);
                    Value::Object(Map::new())
                }
            };
            parts.push(Part::ToolCall {
                id,
                name: call.name,
                input,
            });
        }
        let has_calls = parts.iter().any(|p| matches!(p, Part::ToolCall { .. }));
        let stop = match self.finish.as_deref() {
            _ if self.refusal => StopReason::Refusal,
            Some("content_filter") => StopReason::Refusal,
            Some("length") => StopReason::MaxTokens,
            // Some servers report `stop` even when the turn ends in tool calls.
            _ if has_calls => StopReason::ToolUse,
            Some("stop") | None => StopReason::EndTurn,
            Some(other) => StopReason::Other(other.to_owned()),
        };
        events.push(StreamEvent::Done(Response {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            stop,
            usage: self.usage,
            model: self.model.clone(),
            invalid_tool_inputs: invalid,
        }));
    }
}

impl StreamParser for ChunkParser {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
        for data in self.lines.feed(bytes) {
            self.chunk(&data, &mut events)?;
        }
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
        if let Some(data) = self.lines.flush() {
            self.chunk(&data, &mut events)?;
        }
        if !self.done {
            // Tolerate servers that close without `[DONE]` once the turn has finished.
            if self.finish.is_none() {
                return Err(LlmError::Stream(
                    "stream ended before the response finished".into(),
                ));
            }
            self.finish_response(&mut events);
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolSpec;

    fn cfg() -> LlmConfig {
        LlmConfig {
            provider: crate::ProviderKind::Openai,
            model: "gpt-test".into(),
            api_key: Some("k".into()),
            ..LlmConfig::default()
        }
    }

    fn parse(data: &[Value], chunk: usize) -> (Vec<StreamEvent>, Response) {
        let mut body: String = data.iter().map(|d| format!("data: {d}\n\n")).collect();
        body.push_str("data: [DONE]\n\n");
        let mut p = ChunkParser::default();
        let mut events = Vec::new();
        for piece in body.as_bytes().chunks(chunk) {
            events.extend(p.feed(piece).unwrap());
        }
        events.extend(p.finish().unwrap());
        let Some(StreamEvent::Done(r)) = events.last().cloned() else {
            panic!("no Done")
        };
        (events, r)
    }

    fn delta(d: Value, finish: Option<&str>) -> Value {
        json!({"object": "chat.completion.chunk", "model": "gpt-test-2026",
               "choices": [{"index": 0, "delta": d, "finish_reason": finish}]})
    }

    #[test]
    fn rejects_the_claude_default_model() {
        let err = OpenAiClient::new(&LlmConfig {
            provider: crate::ProviderKind::Openai,
            ..LlmConfig::default()
        })
        .err()
        .unwrap();
        assert!(err.to_string().contains("llm.model"));
    }

    #[test]
    fn body_translates_conversation_tools_and_schema() {
        let client = OpenAiClient::new(&cfg()).unwrap();
        let strict = json!({"type": "object", "properties": {"a": {"type": "string"}},
                            "required": ["a"], "additionalProperties": false});
        let req = ModelRequest {
            system: "sys".into(),
            messages: vec![
                Message::user("hi"),
                Message {
                    role: Role::Assistant,
                    parts: vec![
                        Part::Opaque {
                            provider: "anthropic".into(),
                            block: json!({"type": "thinking"}),
                        },
                        Part::ToolCall {
                            id: "c1".into(),
                            name: "lookup".into(),
                            input: json!({"a": "x"}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: "c1".into(),
                        content: "nope".into(),
                        is_error: true,
                    }],
                },
            ],
            tools: vec![
                ToolSpec {
                    name: "lookup".into(),
                    description: "d".into(),
                    input_schema: strict.clone(),
                },
                ToolSpec {
                    name: "loose".into(),
                    description: "d".into(),
                    input_schema: json!({"type": "object", "properties": {"b": {"type": "string"}}}),
                },
            ],
            output_schema: Some(strict.clone()),
            ..ModelRequest::default()
        };
        let body = client.body(&req);
        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "lookup", "arguments": "{\"a\":\"x\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "Error: nope"},
            ])
        );
        assert_eq!(body["max_completion_tokens"], 64_000);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["tools"][0]["function"]["strict"], true);
        assert!(body["tools"][1]["function"].get("strict").is_none());
        assert_eq!(body["response_format"]["json_schema"]["schema"], strict);
        assert!(body.get("reasoning_effort").is_none() && body.get("temperature").is_none());
    }

    #[test]
    fn parses_text_tool_calls_and_usage_across_chunk_boundaries() {
        for chunk in [1, 5, 4096] {
            let (events, r) = parse(
                &[
                    delta(json!({"role": "assistant", "content": ""}), None),
                    delta(json!({"content": "Let me "}), None),
                    delta(json!({"content": "check."}), None),
                    delta(
                        json!({"tool_calls": [{"index": 0, "id": "call_a", "type": "function",
                                               "function": {"name": "lookup", "arguments": ""}}]}),
                        None,
                    ),
                    delta(
                        json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"order"}}]}),
                        None,
                    ),
                    delta(
                        json!({"tool_calls": [{"index": 0, "function": {"arguments": "_id\": \"4711\"}"}}]}),
                        None,
                    ),
                    delta(
                        json!({"tool_calls": [{"index": 1, "id": "call_b",
                                               "function": {"name": "roll", "arguments": "{oops"}}]}),
                        Some("tool_calls"),
                    ),
                    json!({"choices": [], "usage": {"prompt_tokens": 120, "completion_tokens": 30,
                                                     "prompt_tokens_details": {"cached_tokens": 100}}}),
                ],
                chunk,
            );
            let text: String = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::TextDelta(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(text, "Let me check.");
            assert_eq!(r.text(), "Let me check.");
            assert_eq!(r.stop, StopReason::ToolUse);
            assert_eq!(r.model, "gpt-test-2026");
            assert_eq!(
                r.tool_calls(),
                vec![
                    ("call_a", "lookup", &json!({"order_id": "4711"})),
                    ("call_b", "roll", &json!({})),
                ]
            );
            assert_eq!(r.invalid_tool_inputs["call_b"], "{oops");
            assert_eq!(
                r.usage,
                Usage {
                    input_tokens: 20,
                    output_tokens: 30,
                    cache_read_tokens: 100,
                    cache_write_tokens: 0
                }
            );
        }
    }

    #[test]
    fn finish_reasons_map_to_stop_reasons() {
        let stop = |d: Value, f: &str| parse(&[delta(d, Some(f))], 4096).1.stop;
        assert_eq!(stop(json!({"content": "x"}), "stop"), StopReason::EndTurn);
        assert_eq!(
            stop(json!({"content": "x"}), "length"),
            StopReason::MaxTokens
        );
        assert_eq!(
            stop(json!({"content": ""}), "content_filter"),
            StopReason::Refusal
        );
        assert_eq!(stop(json!({"refusal": "no"}), "stop"), StopReason::Refusal);
        // Ollama-style: tool calls with finish_reason "stop".
        let calls = json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "t", "arguments": "{}"}}]});
        assert_eq!(stop(calls, "stop"), StopReason::ToolUse);
    }

    #[test]
    fn errors_and_truncated_streams_fail() {
        let mut p = ChunkParser::default();
        let err = p
            .feed(b"data: {\"error\": {\"message\": \"bad\", \"type\": \"server_error\"}}\n\n")
            .unwrap_err();
        assert!(err.to_string().contains("server_error"));
        let mut p = ChunkParser::default();
        p.feed(format!("data: {}\n\n", delta(json!({"content": "x"}), None)).as_bytes())
            .unwrap();
        assert!(p.finish().is_err(), "no finish_reason and no [DONE]");
    }
}
