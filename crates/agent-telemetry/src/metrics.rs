use std::sync::atomic::{AtomicI64, AtomicU64};

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct LlmRequestLabels {
    provider: String,
    model: String,
    outcome: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TokenLabels {
    model: String,
    kind: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ModelLabel {
    model: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ToolLabels {
    tool: String,
    outcome: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ChannelLabel {
    channel: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct DroppedLabels {
    channel: String,
    reason: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HandledLabels {
    channel: String,
    outcome: String,
}

/// How handling a message ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Replied,
    NoReply,
    HandlerFailed,
    SendFailed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Replied => "replied",
            Outcome::NoReply => "no_reply",
            Outcome::HandlerFailed => "handler_failed",
            Outcome::SendFailed => "send_failed",
        }
    }
}

/// The agent's Prometheus metrics. Cheap to share behind an `Arc`.
pub struct Metrics {
    registry: Registry,
    received: Family<ChannelLabel, Counter>,
    dropped: Family<DroppedLabels, Counter>,
    handled: Family<HandledLabels, Counter>,
    duration: Family<ChannelLabel, Histogram>,
    in_flight: Gauge<i64, AtomicI64>,
    conversations: Gauge<i64, AtomicI64>,
    llm_requests: Family<LlmRequestLabels, Counter>,
    llm_seconds: Family<ModelLabel, Histogram>,
    llm_tokens: Family<TokenLabels, Counter>,
    llm_cost: Family<ModelLabel, Counter<f64, AtomicU64>>,
    tool_calls: Family<ToolLabels, Counter>,
    tool_seconds: Family<ToolLabels, Histogram>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        let mut registry = Registry::with_prefix("agent");
        let received = Family::<ChannelLabel, Counter>::default();
        let dropped = Family::<DroppedLabels, Counter>::default();
        let handled = Family::<HandledLabels, Counter>::default();
        let duration = Family::<ChannelLabel, Histogram>::new_with_constructor(|| {
            // 5 ms … ~80 s: covers rule handlers and slow LLM calls.
            Histogram::new(prometheus_client::metrics::histogram::exponential_buckets(
                0.005, 2.0, 15,
            ))
        });
        let in_flight = Gauge::<i64, AtomicI64>::default();
        let conversations = Gauge::<i64, AtomicI64>::default();

        registry.register(
            "messages_received",
            "Messages received from channels",
            received.clone(),
        );
        registry.register(
            "messages_dropped",
            "Messages dropped before handling (duplicate, own, bot, edit, ...)",
            dropped.clone(),
        );
        registry.register(
            "messages_handled",
            "Messages handled, by outcome",
            handled.clone(),
        );
        registry.register(
            "message_handling_seconds",
            "Time to handle a message, including sending the reply",
            duration.clone(),
        );
        registry.register(
            "messages_in_flight",
            "Messages currently being handled",
            in_flight.clone(),
        );
        registry.register(
            "active_conversations",
            "Conversations with a running worker",
            conversations.clone(),
        );

        let buckets = || {
            Histogram::new(prometheus_client::metrics::histogram::exponential_buckets(
                0.005, 2.0, 15,
            ))
        };
        let llm_requests = Family::<LlmRequestLabels, Counter>::default();
        let llm_seconds = Family::<ModelLabel, Histogram>::new_with_constructor(buckets);
        let llm_tokens = Family::<TokenLabels, Counter>::default();
        let llm_cost = Family::<ModelLabel, Counter<f64, AtomicU64>>::default();
        let tool_calls = Family::<ToolLabels, Counter>::default();
        let tool_seconds = Family::<ToolLabels, Histogram>::new_with_constructor(buckets);
        registry.register(
            "llm_requests",
            "Model requests, by provider, model and outcome",
            llm_requests.clone(),
        );
        registry.register(
            "llm_request_seconds",
            "Model request duration (streamed to the end)",
            llm_seconds.clone(),
        );
        registry.register(
            "llm_tokens",
            "Model tokens, by model and kind",
            llm_tokens.clone(),
        );
        registry.register(
            "llm_cost_usd",
            "Estimated model cost in USD (only with configured prices)",
            llm_cost.clone(),
        );
        registry.register(
            "tool_calls",
            "LLM tool calls, by tool and outcome",
            tool_calls.clone(),
        );
        registry.register(
            "tool_call_seconds",
            "LLM tool call duration",
            tool_seconds.clone(),
        );
        Self {
            registry,
            llm_requests,
            llm_seconds,
            llm_tokens,
            llm_cost,
            tool_calls,
            tool_seconds,
            received,
            dropped,
            handled,
            duration,
            in_flight,
            conversations,
        }
    }

    /// A model request finished (see `agent_core::Recorder`).
    pub fn llm_request(&self, provider: &str, model: &str, outcome: &str, seconds: f64) {
        self.llm_requests
            .get_or_create(&LlmRequestLabels {
                provider: provider.to_owned(),
                model: model.to_owned(),
                outcome: outcome.to_owned(),
            })
            .inc();
        self.llm_seconds
            .get_or_create(&ModelLabel {
                model: model.to_owned(),
            })
            .observe(seconds);
    }

    pub fn llm_tokens(&self, model: &str, kind: &str, tokens: u64) {
        self.llm_tokens
            .get_or_create(&TokenLabels {
                model: model.to_owned(),
                kind: kind.to_owned(),
            })
            .inc_by(tokens);
    }

    pub fn llm_cost(&self, model: &str, usd: f64) {
        self.llm_cost
            .get_or_create(&ModelLabel {
                model: model.to_owned(),
            })
            .inc_by(usd);
    }

    pub fn tool_call(&self, tool: &str, outcome: &str, seconds: f64) {
        let labels = ToolLabels {
            tool: tool.to_owned(),
            outcome: outcome.to_owned(),
        };
        self.tool_calls.get_or_create(&labels).inc();
        self.tool_seconds.get_or_create(&labels).observe(seconds);
    }

    pub fn received(&self, channel: &str) {
        self.received
            .get_or_create(&ChannelLabel {
                channel: channel.to_owned(),
            })
            .inc();
    }

    pub fn dropped(&self, channel: &str, reason: &str) {
        self.dropped
            .get_or_create(&DroppedLabels {
                channel: channel.to_owned(),
                reason: reason.to_owned(),
            })
            .inc();
    }

    pub fn handled(&self, channel: &str, outcome: Outcome, seconds: f64) {
        self.handled
            .get_or_create(&HandledLabels {
                channel: channel.to_owned(),
                outcome: outcome.as_str().to_owned(),
            })
            .inc();
        self.duration
            .get_or_create(&ChannelLabel {
                channel: channel.to_owned(),
            })
            .observe(seconds);
    }

    /// Track one message being handled until the returned guard is dropped.
    pub fn in_flight(&self) -> GaugeGuard<'_> {
        self.in_flight.inc();
        GaugeGuard(&self.in_flight)
    }

    /// Track one active conversation worker until the returned guard is dropped.
    pub fn conversation(&self) -> GaugeGuard<'_> {
        self.conversations.inc();
        GaugeGuard(&self.conversations)
    }

    /// Prometheus text exposition format.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        // Writing into a String cannot fail.
        let _ = encode(&mut out, &self.registry);
        out
    }
}

/// Decrements a gauge on drop.
pub struct GaugeGuard<'a>(&'a Gauge<i64, AtomicI64>);

impl Drop for GaugeGuard<'_> {
    fn drop(&mut self) {
        self.0.dec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_encodes() {
        let m = Metrics::new();
        m.received("matrix");
        m.received("matrix");
        m.dropped("matrix", "duplicate");
        m.handled("matrix", Outcome::Replied, 0.02);
        {
            let _g = m.in_flight();
            assert!(m.encode().contains("agent_messages_in_flight 1"));
        }
        let text = m.encode();
        assert!(
            text.contains(r#"agent_messages_received_total{channel="matrix"} 2"#),
            "{text}"
        );
        assert!(
            text.contains(r#"agent_messages_dropped_total{channel="matrix",reason="duplicate"} 1"#)
        );
        assert!(
            text.contains(r#"agent_messages_handled_total{channel="matrix",outcome="replied"} 1"#)
        );
        assert!(text.contains("agent_message_handling_seconds_count"));
        assert!(text.contains("agent_messages_in_flight 0"));
    }

    #[test]
    fn llm_and_tool_metrics() {
        let m = Metrics::new();
        m.llm_request("anthropic", "claude-opus-5-5", "ok", 1.5);
        m.llm_tokens("claude-opus-5-5", "output", 42);
        m.llm_cost("claude-opus-5-5", 0.25);
        m.tool_call("search", "error", 0.1);
        let text = m.encode();
        assert!(text.contains(r#"agent_llm_requests_total{provider="anthropic",model="claude-opus-5-5",outcome="ok"} 1"#), "{text}");
        assert!(
            text.contains(r#"agent_llm_tokens_total{model="claude-opus-5-5",kind="output"} 42"#)
        );
        assert!(text.contains(r#"agent_llm_cost_usd_total{model="claude-opus-5-5"} 0.25"#));
        assert!(text.contains(r#"agent_tool_calls_total{tool="search",outcome="error"} 1"#));
    }
}
