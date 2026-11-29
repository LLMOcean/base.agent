//! Claude over the Messages API (raw HTTP: there is no official Rust SDK).

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::model::{Message, ModelRequest, Part, ProviderCapabilities, Role};
use crate::sse::{ANTHROPIC, Accumulator};
use crate::{EventStream, LlmConfig, LlmError, LlmProvider, http};

const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Claude client.
pub struct AnthropicClient {
    http: reqwest::Client,
    url: String,
    api_key: String,
    cfg: LlmConfig,
}

impl AnthropicClient {
    /// Build a client; the API key comes from config or `ANTHROPIC_API_KEY`.
    pub fn new(cfg: &LlmConfig) -> Result<Self, LlmError> {
        let api_key = cfg
            .api_key
            .clone()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                LlmError::Config("no API key: set ANTHROPIC_API_KEY or llm.api_key".into())
            })?;
        let base = cfg
            .base_url
            .clone()
            .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok())
            .unwrap_or_else(|| DEFAULT_BASE_URL.into());
        Ok(Self {
            http: http::client(cfg.read_timeout_secs)?,
            url: format!("{}/v1/messages", base.trim_end_matches('/')),
            api_key,
            cfg: cfg.clone(),
        })
    }

    /// The request body (exposed for tests).
    pub fn body(&self, req: &ModelRequest) -> Value {
        let mut body = json!({
            "model": req.model.as_deref().unwrap_or(&self.cfg.model),
            "max_tokens": req.max_tokens.unwrap_or(self.cfg.max_tokens),
            "stream": true,
            "system": [{ "type": "text", "text": req.system }],
            "messages": req.messages.iter().map(wire_message).collect::<Vec<_>>(),
            // Automatic prompt caching: system prompt, tools and history are a stable prefix.
            "cache_control": { "type": "ephemeral" },
        });
        // Thinking is adaptive by default on current models: no `thinking` field.
        let mut output_config = serde_json::Map::new();
        if let Some(effort) = req.effort.as_ref().or(self.cfg.effort.as_ref()) {
            output_config.insert("effort".into(), json!(effort));
        }
        if let Some(schema) = &req.output_schema {
            output_config.insert(
                "format".into(),
                json!({ "type": "json_schema", "schema": schema }),
            );
        }
        if !output_config.is_empty() {
            body["output_config"] = Value::Object(output_config);
        }
        if !req.tools.is_empty() {
            body["tools"] = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.input_schema,
                        // Inputs stream unvalidated; the tool loop validates them.
                        "eager_input_streaming": true,
                    })
                })
                .collect();
        }
        if self.cfg.fallbacks {
            body["fallbacks"] = json!("default");
        }
        body
    }
}

/// A neutral message in Messages API form. A single text part is sent as a plain string.
fn wire_message(m: &Message) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    if let Some(text) = m.as_plain_text() {
        return json!({ "role": role, "content": text });
    }
    let content: Vec<Value> = m
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Text(t) => Some(json!({ "type": "text", "text": t })),
            Part::ToolCall { id, name, input } => {
                Some(json!({ "type": "tool_use", "id": id, "name": name, "input": input }))
            }
            Part::ToolResult {
                id,
                content,
                is_error,
            } => Some(json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": content,
                "is_error": is_error,
            })),
            Part::Opaque { provider, block } if provider == ANTHROPIC => Some(block.clone()),
            Part::Opaque { .. } => None,
        })
        .collect();
    json!({ "role": role, "content": content })
}

#[async_trait]
impl LlmProvider for AnthropicClient {
    fn name(&self) -> &str {
        ANTHROPIC
    }

    fn model(&self) -> &str {
        &self.cfg.model
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            fallbacks: self.cfg.fallbacks,
            prompt_caching: true,
            eager_input_streaming: true,
            structured_output: true,
        }
    }

    async fn stream(&self, req: &ModelRequest) -> Result<EventStream, LlmError> {
        let body = self.body(req);
        let response = http::send_with_retries(ANTHROPIC, self.cfg.max_retries, || {
            let mut request = self
                .http
                .post(&self.url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", API_VERSION)
                .json(&body);
            if self.cfg.fallbacks {
                request = request.header("anthropic-beta", FALLBACK_BETA);
            }
            request
        })
        .await?;
        Ok(http::event_stream(response, Accumulator::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolSpec;

    fn client() -> AnthropicClient {
        AnthropicClient::new(&LlmConfig {
            api_key: Some("k".into()),
            ..LlmConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn translates_messages_tools_and_structured_output() {
        let thinking = json!({"type": "thinking", "thinking": "", "signature": "s"});
        let req = ModelRequest {
            system: "sys".into(),
            messages: vec![
                Message::user("hi"),
                Message {
                    role: Role::Assistant,
                    parts: vec![
                        Part::Opaque {
                            provider: "anthropic".into(),
                            block: thinking.clone(),
                        },
                        Part::Opaque {
                            provider: "openai".into(),
                            block: json!({"x": 1}),
                        },
                        Part::Text("checking".into()),
                        Part::ToolCall {
                            id: "t1".into(),
                            name: "lookup".into(),
                            input: json!({"id": 1}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: "t1".into(),
                        content: "ok".into(),
                        is_error: false,
                    }],
                },
            ],
            tools: vec![ToolSpec {
                name: "lookup".into(),
                description: "d".into(),
                input_schema: json!({"type": "object"}),
            }],
            output_schema: Some(json!({"type": "object"})),
            model: Some("claude-haiku-5-5".into()),
            max_tokens: Some(100),
            effort: Some("low".into()),
        };
        let body = client().body(&req);
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["max_tokens"], 100);
        assert_eq!(
            body["output_config"],
            json!({"effort": "low", "format": {"type": "json_schema", "schema": {"type": "object"}}})
        );
        assert_eq!(
            body["messages"][0],
            json!({"role": "user", "content": "hi"})
        );
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                thinking,
                {"type": "text", "text": "checking"},
                {"type": "tool_use", "id": "t1", "name": "lookup", "input": {"id": 1}},
            ]),
            "Claude blocks echoed verbatim, other providers' blocks dropped"
        );
        assert_eq!(
            body["messages"][2]["content"],
            json!([{"type": "tool_result", "tool_use_id": "t1", "content": "ok", "is_error": false}])
        );
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        assert_eq!(body["fallbacks"], "default");
        assert!(body.get("thinking").is_none() && body.get("temperature").is_none());
    }
}
