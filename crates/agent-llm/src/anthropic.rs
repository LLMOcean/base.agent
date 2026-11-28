//! Claude over the Messages API (raw HTTP: there is no official Rust SDK).

use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};

use crate::sse::{Accumulator, StreamEvent};
use crate::{LlmConfig, LlmError, LlmProvider, LlmRequest};

const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Stream of [`StreamEvent`]s; ends after `Done`.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>;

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
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(cfg.read_timeout_secs.max(1)))
            .build()
            .map_err(|e| LlmError::Config(format!("http client: {e}")))?;
        Ok(Self {
            http,
            url: format!("{}/v1/messages", base.trim_end_matches('/')),
            api_key,
            cfg: cfg.clone(),
        })
    }

    /// The request body (exposed for tests).
    pub fn body(&self, req: &LlmRequest) -> Value {
        let mut body = json!({
            "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens,
            "stream": true,
            "system": [{ "type": "text", "text": req.system }],
            "messages": req.messages,
            // Automatic prompt caching: system prompt, tools and history are a stable prefix.
            "cache_control": { "type": "ephemeral" },
        });
        // Thinking is adaptive by default on current models: no `thinking` field.
        if let Some(effort) = &self.cfg.effort {
            body["output_config"] = json!({ "effort": effort });
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools.clone());
        }
        if self.cfg.fallbacks {
            body["fallbacks"] = json!("default");
        }
        body
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response, LlmError> {
        let mut attempt = 0;
        loop {
            let mut request = self
                .http
                .post(&self.url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", API_VERSION)
                .json(body);
            if self.cfg.fallbacks {
                request = request.header("anthropic-beta", FALLBACK_BETA);
            }
            let result = request.send().await;
            let retry_after = match &result {
                Ok(r) if r.status().is_success() => return result.map_err(LlmError::from),
                Ok(r) if retryable(r.status().as_u16()) => r
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok()),
                Ok(_) => return Err(api_error(result?).await),
                Err(e) if e.is_connect() || e.is_timeout() => None,
                Err(_) => return result.map_err(LlmError::from),
            };
            if attempt >= self.cfg.max_retries {
                return match result {
                    Ok(r) => Err(api_error(r).await),
                    Err(e) => Err(e.into()),
                };
            }
            let delay = retry_after
                .map(Duration::from_secs)
                .unwrap_or_else(|| Duration::from_millis(500 << attempt))
                .min(Duration::from_secs(30));
            tracing::warn!(attempt, ?delay, "Claude API busy or unreachable; retrying");
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }
}

fn retryable(status: u16) -> bool {
    matches!(status, 408 | 409 | 429 | 500..=599)
}

async fn api_error(response: reqwest::Response) -> LlmError {
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
    LlmError::Api {
        status,
        kind: parsed["error"]["type"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned(),
        message: parsed["error"]["message"]
            .as_str()
            .unwrap_or(&text)
            .chars()
            .take(500)
            .collect(),
    }
}

#[async_trait]
impl LlmProvider for AnthropicClient {
    async fn stream(&self, req: &LlmRequest) -> Result<EventStream, LlmError> {
        let response = self.send(&self.body(req)).await?;
        let bytes = response.bytes_stream();
        let state = (bytes, Accumulator::new(), Vec::<StreamEvent>::new(), false);
        let stream = futures_util::stream::unfold(
            state,
            |(mut bytes, mut acc, mut queue, ended)| async move {
                loop {
                    if !queue.is_empty() {
                        let ev = queue.remove(0);
                        return Some((Ok(ev), (bytes, acc, queue, ended)));
                    }
                    if ended {
                        return None;
                    }
                    match bytes.next().await {
                        Some(Ok(chunk)) => match acc.feed(&chunk) {
                            Ok(events) => queue = events,
                            Err(e) => return Some((Err(e), (bytes, acc, queue, true))),
                        },
                        Some(Err(e)) => return Some((Err(e.into()), (bytes, acc, queue, true))),
                        None if acc.is_done() => return None,
                        None => {
                            let e = LlmError::Stream("stream ended before message_stop".into());
                            return Some((Err(e), (bytes, acc, queue, true)));
                        }
                    }
                }
            },
        );
        Ok(Box::pin(stream))
    }
}
