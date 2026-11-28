use std::sync::atomic::AtomicI64;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;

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

        Self {
            registry,
            received,
            dropped,
            handled,
            duration,
            in_flight,
            conversations,
        }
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
}
