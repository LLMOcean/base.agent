//! Metrics for model calls and tools, recorded through the runtime's
//! [`Recorder`](agent_core::Recorder) (Prometheus `/metrics`): requests by outcome, latency,
//! tokens by kind, estimated cost, tool calls. Metadata only.
//!
//! Cost is estimated only for models with prices in `llm.pricing` (USD per million tokens);
//! nothing is built in, because prices change:
//!
//! ```yaml
//! agent:
//!   llm:
//!     pricing:
//!       claude-opus-5-5: { input: 5.0, output: 25.0, cache_read: 0.5, cache_write: 6.25 }
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use agent_core::Recorder;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::Value;

use crate::model::{ModelRequest, ProviderCapabilities, StopReason, StreamEvent, Usage};
use crate::{EventStream, LlmError, LlmProvider, Tool, ToolContext, ToolOutput, ToolSet};

/// Price of a model in USD per million tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl ModelPrice {
    /// Cost of `usage` in USD.
    pub fn cost(&self, usage: &Usage) -> f64 {
        // u64 → f64 is exact for any realistic token count.
        #[allow(clippy::cast_precision_loss)]
        let t = |n: u64| n as f64 / 1_000_000.0;
        t(usage.input_tokens) * self.input
            + t(usage.output_tokens) * self.output
            + t(usage.cache_read_tokens) * self.cache_read
            + t(usage.cache_write_tokens) * self.cache_write
    }
}

/// A provider that records every request.
pub struct MeteredProvider {
    inner: Arc<dyn LlmProvider>,
    recorder: Arc<dyn Recorder>,
    pricing: Arc<BTreeMap<String, ModelPrice>>,
}

impl MeteredProvider {
    pub fn new(
        inner: Arc<dyn LlmProvider>,
        recorder: Arc<dyn Recorder>,
        pricing: BTreeMap<String, ModelPrice>,
    ) -> Self {
        Self {
            inner,
            recorder,
            pricing: Arc::new(pricing),
        }
    }
}

#[async_trait]
impl LlmProvider for MeteredProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn stream(&self, request: &ModelRequest) -> Result<EventStream, LlmError> {
        let started = Instant::now();
        let provider = self.inner.name().to_owned();
        let requested = request
            .model
            .clone()
            .unwrap_or_else(|| self.inner.model().to_owned());
        let stream = match self.inner.stream(request).await {
            Ok(s) => s,
            Err(e) => {
                self.recorder.llm_request(
                    &provider,
                    &requested,
                    "error",
                    started.elapsed().as_secs_f64(),
                );
                return Err(e);
            }
        };
        let recorder = Arc::clone(&self.recorder);
        let pricing = Arc::clone(&self.pricing);
        Ok(Box::pin(stream.inspect(move |event| match event {
            Ok(StreamEvent::Done(r)) => {
                let model = if r.model.is_empty() {
                    &requested
                } else {
                    &r.model
                };
                let outcome = match r.stop {
                    StopReason::Refusal => "refusal",
                    StopReason::MaxTokens => "max_tokens",
                    _ => "ok",
                };
                recorder.llm_request(&provider, model, outcome, started.elapsed().as_secs_f64());
                let u = &r.usage;
                for (kind, n) in [
                    ("input", u.input_tokens),
                    ("output", u.output_tokens),
                    ("cache_read", u.cache_read_tokens),
                    ("cache_write", u.cache_write_tokens),
                ] {
                    if n > 0 {
                        recorder.llm_tokens(model, kind, n);
                    }
                }
                if let Some(price) = pricing.get(model).or_else(|| pricing.get(&requested)) {
                    recorder.llm_cost(model, price.cost(u));
                }
            }
            Err(_) => {
                recorder.llm_request(
                    &provider,
                    &requested,
                    "error",
                    started.elapsed().as_secs_f64(),
                );
            }
            Ok(_) => {}
        })))
    }
}

/// Wrap every tool in `tools` so its calls are recorded.
pub fn metered_tools(tools: &ToolSet, recorder: &Arc<dyn Recorder>) -> ToolSet {
    let mut out = ToolSet::new();
    for t in tools.all() {
        out.add(metered_tool(Arc::clone(t), recorder));
    }
    out
}

pub(crate) fn metered_tool(tool: Arc<dyn Tool>, recorder: &Arc<dyn Recorder>) -> Arc<dyn Tool> {
    Arc::new(MeteredTool {
        inner: tool,
        recorder: Arc::clone(recorder),
    })
}

struct MeteredTool {
    inner: Arc<dyn Tool>,
    recorder: Arc<dyn Recorder>,
}

#[async_trait]
impl Tool for MeteredTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let started = Instant::now();
        let out = self.inner.call(input, ctx).await;
        let outcome = if out.is_error { "error" } else { "ok" };
        self.recorder
            .tool_call(self.name(), outcome, started.elapsed().as_secs_f64());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{NullSink, run_chat};
    use crate::model::Message;
    use crate::testing::{MockProvider, MockReply};
    use crate::tool;
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Rec(Mutex<Vec<String>>);

    impl Recorder for Rec {
        fn llm_request(&self, provider: &str, model: &str, outcome: &str, _: f64) {
            self.0
                .lock()
                .unwrap()
                .push(format!("req {provider} {model} {outcome}"));
        }
        fn llm_tokens(&self, model: &str, kind: &str, n: u64) {
            self.0
                .lock()
                .unwrap()
                .push(format!("tok {model} {kind} {n}"));
        }
        fn llm_cost(&self, model: &str, usd: f64) {
            self.0
                .lock()
                .unwrap()
                .push(format!("cost {model} {usd:.6}"));
        }
        fn tool_call(&self, tool: &str, outcome: &str, _: f64) {
            self.0
                .lock()
                .unwrap()
                .push(format!("tool {tool} {outcome}"));
        }
    }

    #[derive(Deserialize, schemars::JsonSchema)]
    struct Empty {}

    #[tokio::test]
    async fn records_requests_tokens_cost_and_tools() {
        let rec = Arc::new(Rec::default());
        let recorder: Arc<dyn Recorder> = rec.clone();
        let mock = Arc::new(MockProvider::new([
            MockReply::tool("t", json!({})),
            MockReply::refusal(),
        ]));
        let pricing = BTreeMap::from([(
            "mock-model".to_owned(),
            ModelPrice {
                input: 1.0,
                output: 10.0,
                ..ModelPrice::default()
            },
        )]);
        let provider = MeteredProvider::new(mock, Arc::clone(&recorder), pricing);
        let mut tools = ToolSet::new();
        tools.add(tool("t", "t", |_: Empty, _| async { "ok" }));
        let tools = metered_tools(&tools, &recorder);
        let request = ModelRequest {
            messages: vec![Message::user("hi")],
            ..ModelRequest::default()
        };
        run_chat(
            &provider,
            &tools,
            &ToolContext::detached(),
            request,
            5,
            &mut NullSink,
        )
        .await
        .unwrap();
        let log = rec.0.lock().unwrap().clone();
        assert_eq!(
            log,
            [
                "req mock mock-model ok",
                "tok mock-model input 100",
                "tok mock-model output 10",
                "cost mock-model 0.000200", // 100 in × $1/M + 10 out × $10/M
                "tool t ok",
                "req mock mock-model refusal",
                "tok mock-model input 100",
                "tok mock-model output 10",
                "cost mock-model 0.000200",
            ]
        );
    }
}
