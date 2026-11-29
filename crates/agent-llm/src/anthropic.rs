//! Claude over the Messages API (raw HTTP: there is no official Rust SDK), on the Claude API,
//! Amazon Bedrock or Google Cloud Vertex AI (see [`crate::cloud`]).

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::cloud::{Bedrock, Vertex};

use crate::model::{Message, ModelRequest, Part, ProviderCapabilities, Role};
use crate::sse::{ANTHROPIC, Accumulator};
use crate::{EventStream, LlmConfig, LlmError, LlmProvider, http};

const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Where requests go and how they're authenticated.
enum Platform {
    Direct {
        url: String,
        api_key: String,
    },
    Bedrock {
        url: String,
        host: String,
        path: String,
        bedrock: Bedrock,
    },
    Vertex {
        base: String,
        vertex: Vertex,
    },
}

/// Claude client.
pub struct AnthropicClient {
    http: reqwest::Client,
    platform: Platform,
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
            platform: Platform::Direct {
                url: format!("{}/v1/messages", base.trim_end_matches('/')),
                api_key,
            },
            cfg: cfg.clone(),
        })
    }

    /// Claude on Amazon Bedrock (`llm.provider: bedrock`).
    pub fn bedrock(cfg: &LlmConfig) -> Result<Self, LlmError> {
        let bedrock = Bedrock::from_env(&cfg.bedrock, cfg.api_key.as_deref())?;
        let base = cfg
            .base_url
            .clone()
            .unwrap_or_else(|| format!("https://{}", bedrock.host));
        let url = format!("{}/anthropic/v1/messages", base.trim_end_matches('/'));
        let parsed = reqwest::Url::parse(&url)
            .map_err(|e| LlmError::Config(format!("bedrock: bad base_url: {e}")))?;
        let host = match (parsed.host_str(), parsed.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            (None, _) => return Err(LlmError::Config("bedrock: base_url has no host".into())),
        };
        Ok(Self {
            http: http::client(cfg.read_timeout_secs)?,
            platform: Platform::Bedrock {
                path: parsed.path().to_owned(),
                url,
                host,
                bedrock,
            },
            cfg: cfg.clone(),
        })
    }

    /// Claude on Google Cloud Vertex AI (`llm.provider: vertex`).
    pub fn vertex(cfg: &LlmConfig) -> Result<Self, LlmError> {
        let http = http::client(cfg.read_timeout_secs)?;
        let vertex = Vertex::from_env(&cfg.vertex, http.clone())?;
        let base = cfg.base_url.clone().unwrap_or_else(|| vertex.base_url());
        Ok(Self {
            http,
            platform: Platform::Vertex { base, vertex },
            cfg: cfg.clone(),
        })
    }

    /// Server-side refusal fallbacks: Claude API only.
    fn fallbacks(&self) -> bool {
        self.cfg.fallbacks && matches!(self.platform, Platform::Direct { .. })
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
        if !req.tools.is_empty() || !req.server_tools.is_empty() {
            let mut tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.input_schema,
                        // Inputs stream unvalidated; the tool loop validates them.
                        "eager_input_streaming": self.cfg.eager_input_streaming,
                    })
                })
                .collect();
            tools.extend(req.server_tools.iter().cloned());
            body["tools"] = Value::Array(tools);
        }
        if self.fallbacks() {
            body["fallbacks"] = json!("default");
        }
        match &self.platform {
            Platform::Direct { .. } => {}
            Platform::Bedrock { .. } => {
                let model = body["model"].as_str().unwrap_or_default().to_owned();
                body["model"] = json!(Bedrock::model_id(&model));
            }
            Platform::Vertex { .. } => {
                // The URL names the model; the body names the API version.
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("model");
                    obj.insert("anthropic_version".into(), json!(API_VERSION));
                }
            }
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
            Part::Image { media_type, data } => Some(json!({
                "type": "image",
                "source": { "type": "base64", "media_type": media_type, "data": data },
            })),
            Part::Document {
                media_type,
                data,
                name,
            } => Some(json!({
                "type": "document",
                "source": { "type": "base64", "media_type": media_type, "data": data },
                "title": name,
            })),
            Part::Opaque { provider, block } if provider == ANTHROPIC => Some(block.clone()),
            Part::Opaque { .. } => None,
        })
        .collect();
    json!({ "role": role, "content": content })
}

#[async_trait]
impl LlmProvider for AnthropicClient {
    /// `anthropic`, `aws.bedrock` or `gcp.vertex_ai` (OpenTelemetry GenAI provider names).
    fn name(&self) -> &str {
        match self.platform {
            Platform::Direct { .. } => ANTHROPIC,
            Platform::Bedrock { .. } => "aws.bedrock",
            Platform::Vertex { .. } => "gcp.vertex_ai",
        }
    }

    fn model(&self) -> &str {
        &self.cfg.model
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            fallbacks: self.fallbacks(),
            prompt_caching: true,
            eager_input_streaming: self.cfg.eager_input_streaming,
            structured_output: true,
            server_web_search: match self.platform {
                Platform::Direct { .. } => Some("web_search_20260209"),
                Platform::Vertex { .. } => Some("web_search_20250305"),
                Platform::Bedrock { .. } => None,
            },
            server_web_fetch: match self.platform {
                Platform::Direct { .. } => Some("web_fetch_20260209"),
                _ => None,
            },
        }
    }

    async fn check(&self) -> Result<Option<String>, LlmError> {
        let Platform::Direct { url, api_key } = &self.platform else {
            return Ok(None); // Bedrock / Vertex: no free model lookup
        };
        let models = format!(
            "{}/models/{}",
            url.trim_end_matches("/messages"),
            self.cfg.model
        );
        let response = self
            .http
            .get(&models)
            .header("x-api-key", api_key)
            .header("anthropic-version", API_VERSION)
            .send()
            .await?;
        match response.status().as_u16() {
            200 => Ok(Some(format!(
                "API key valid, model {} available",
                self.cfg.model
            ))),
            401 | 403 => Err(LlmError::Config("the API key was rejected".into())),
            404 => Err(LlmError::Config(format!(
                "unknown model `{}`",
                self.cfg.model
            ))),
            s => Err(LlmError::Config(format!("model lookup failed: HTTP {s}"))),
        }
    }

    async fn stream(&self, req: &ModelRequest) -> Result<EventStream, LlmError> {
        let body = self.body(req);
        let name = self.name().to_owned();
        let response = match &self.platform {
            Platform::Direct { url, api_key } => {
                http::send_with_retries(&name, self.cfg.max_retries, || {
                    let mut request = self
                        .http
                        .post(url)
                        .header("x-api-key", api_key)
                        .header("anthropic-version", API_VERSION)
                        .json(&body);
                    if self.fallbacks() {
                        request = request.header("anthropic-beta", FALLBACK_BETA);
                    }
                    request
                })
                .await?
            }
            Platform::Bedrock {
                url,
                host,
                path,
                bedrock,
            } => {
                // Sign exactly the bytes that are sent; re-signed on every retry (fresh date).
                let bytes = serde_json::to_vec(&body)
                    .map_err(|e| LlmError::Stream(format!("encoding request: {e}")))?;
                http::send_with_retries(&name, self.cfg.max_retries, || {
                    let mut request = self
                        .http
                        .post(url)
                        .header("content-type", "application/json")
                        .header("anthropic-version", API_VERSION)
                        .body(bytes.clone());
                    for (k, v) in bedrock.auth_headers(host, path, &bytes) {
                        request = request.header(k, v);
                    }
                    request
                })
                .await?
            }
            Platform::Vertex { base, vertex } => {
                let model = req.model.as_deref().unwrap_or(&self.cfg.model);
                let url = vertex.url(base, model);
                let token = vertex.token().await?;
                let result = http::send_with_retries(&name, self.cfg.max_retries, || {
                    self.http.post(&url).bearer_auth(&token).json(&body)
                })
                .await;
                if let Err(LlmError::Api { status: 401, .. }) = &result {
                    vertex.invalidate(); // expired or revoked: fetch a new one next time
                }
                result?
            }
        };
        Ok(http::event_stream(response, Accumulator::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::{AwsCredentials, BedrockAuth, VertexOptions};
    use crate::model::ToolSpec;
    use crate::testing::{MockServer, anthropic};
    use futures_util::StreamExt;

    async fn answer_text(client: &AnthropicClient) -> String {
        let req = ModelRequest {
            system: "sys".into(),
            messages: vec![Message::user("hi")],
            ..ModelRequest::default()
        };
        let mut stream = client.stream(&req).await.unwrap();
        while let Some(ev) = stream.next().await {
            if let crate::StreamEvent::Done(r) = ev.unwrap() {
                return r.text();
            }
        }
        panic!("no response")
    }

    #[tokio::test]
    async fn bedrock_bearer_and_sigv4_requests() {
        let mock = MockServer::at(
            "/anthropic/v1/messages",
            vec![anthropic::answer(&["one"]), anthropic::answer(&["two"])],
        )
        .await;
        let cfg = LlmConfig {
            api_key: Some("bedrock-api-key".into()),
            base_url: Some(mock.base_url.clone()),
            bedrock: crate::cloud::BedrockOptions {
                region: Some("eu-west-1".into()),
            },
            ..LlmConfig::default()
        };
        let mut client = AnthropicClient::bedrock(&cfg).unwrap();
        assert_eq!(client.name(), "aws.bedrock");
        assert!(!client.capabilities().fallbacks);
        assert_eq!(answer_text(&client).await, "one");
        // Same client, SigV4 credentials instead of the API key.
        if let Platform::Bedrock { bedrock, .. } = &mut client.platform {
            bedrock.auth = BedrockAuth::SigV4(AwsCredentials {
                access_key_id: "AKIDTEST".into(),
                secret_access_key: "secret".into(),
                session_token: Some("session".into()),
            });
        }
        assert_eq!(answer_text(&client).await, "two");

        let reqs = mock.requests();
        let (bearer, signed) = (&reqs[0], &reqs[1]);
        assert_eq!(bearer.headers["authorization"], "Bearer bedrock-api-key");
        assert_eq!(bearer.headers["anthropic-version"], "2026-10-21");
        assert!(
            bearer.headers.get("anthropic-beta").is_none(),
            "no fallback beta"
        );
        assert_eq!(bearer.body["model"], "anthropic.claude-opus-5-5");
        assert!(bearer.body.get("fallbacks").is_none());
        assert_eq!(bearer.body["cache_control"], json!({"type": "ephemeral"}));
        let auth = signed.headers["authorization"].to_str().unwrap();
        assert!(
            auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDTEST/")
                && auth.contains("/eu-west-1/bedrock-mantle/aws4_request")
                && auth.contains("SignedHeaders=content-type;host;x-amz-date;x-amz-security-token"),
            "{auth}"
        );
        assert_eq!(signed.headers["x-amz-security-token"], "session");
        assert!(signed.headers.contains_key("x-amz-date"));
    }

    #[tokio::test]
    async fn vertex_request_shape_and_token_command() {
        let path = "/v1/projects/my-proj/locations/global/publishers/anthropic/models/claude-opus-5-5:streamRawPredict";
        let mock = MockServer::at(path, vec![anthropic::answer(&["hello"])]).await;
        let cfg = LlmConfig {
            provider: crate::ProviderKind::Vertex,
            base_url: Some(mock.base_url.clone()),
            vertex: VertexOptions {
                project: Some("my-proj".into()),
                token_command: vec!["echo".into(), "test-token".into()],
                metadata_server: false,
                ..VertexOptions::default()
            },
            ..LlmConfig::default()
        };
        let client = AnthropicClient::vertex(&cfg).unwrap();
        assert_eq!(client.name(), "gcp.vertex_ai");
        assert_eq!(answer_text(&client).await, "hello");
        let req = &mock.requests()[0];
        assert_eq!(req.headers["authorization"], "Bearer test-token");
        assert!(req.body.get("model").is_none(), "the URL names the model");
        assert_eq!(req.body["anthropic_version"], "2026-10-21");
        assert!(req.body.get("fallbacks").is_none());
        assert!(req.headers.get("x-api-key").is_none());
    }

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
            server_tools: vec![json!({"type": "web_search_20260209", "name": "web_search"})],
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
        assert_eq!(
            body["tools"][1],
            json!({"type": "web_search_20260209", "name": "web_search"}),
            "server tools follow client tools"
        );
        assert_eq!(body["fallbacks"], "default");
        assert!(body.get("thinking").is_none() && body.get("temperature").is_none());
    }
}
