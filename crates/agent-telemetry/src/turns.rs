//! Turn recorder for the dev playground: per handled message, a timeline of model calls and tool
//! calls (model, tokens, finish reason, tool name, durations). Built from tracing spans, keeps
//! only an allow-list of metadata fields (never message content), the last 50 turns, in memory,
//! and only after [`enable`] (the dev channel turns it on).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

const KEEP: usize = 50;

/// Span fields that may be recorded (metadata only).
const ALLOWED: &[&str] = &[
    "msg_id",
    "channel",
    "sender",
    "gen_ai.provider.name",
    "gen_ai.request.model",
    "gen_ai.response.model",
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "gen_ai.response.finish_reasons",
    "gen_ai.tool.name",
    "error.type",
];

static ENABLED: AtomicBool = AtomicBool::new(false);
static TURNS: Mutex<VecDeque<Turn>> = Mutex::new(VecDeque::new());

/// Start recording turns.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// The most recent turns, newest last.
pub fn recent() -> Vec<Turn> {
    TURNS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}

/// One handled message.
#[derive(Debug, Clone, Serialize)]
pub struct Turn {
    pub msg_id: String,
    pub channel: String,
    pub sender: String,
    /// Unix time (ms) the message was handled.
    pub at_ms: u64,
    pub duration_ms: u64,
    pub steps: Vec<Step>,
}

/// A model call (`kind: "model"`) or a tool call (`kind: "tool"`).
#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub kind: &'static str,
    /// Model, or tool name.
    pub name: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The tracing layer (installed by [`crate::init`], idle until [`enable`]).
pub struct TurnLayer;

impl TurnLayer {
    /// Only the spans the recorder reads.
    pub fn wanted(meta: &Metadata<'_>) -> bool {
        meta.is_span()
            && matches!(
                meta.name(),
                "message" | "gen_ai.chat" | "gen_ai.execute_tool"
            )
    }
}

struct SpanData {
    fields: BTreeMap<&'static str, String>,
    start: Instant,
    steps: Vec<Step>,
}

#[derive(Default)]
struct Fields(BTreeMap<&'static str, String>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if ALLOWED.contains(&field.name()) {
            self.0.insert(
                field.name(),
                format!("{value:?}").trim_matches('"').to_owned(),
            );
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if ALLOWED.contains(&field.name()) {
            self.0.insert(field.name(), value.to_owned());
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if ALLOWED.contains(&field.name()) {
            self.0.insert(field.name(), value.to_string());
        }
    }
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl<S> Layer<S> for TurnLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if !ENABLED.load(Ordering::Relaxed) {
            return;
        }
        if let Some(span) = ctx.span(id) {
            let mut fields = Fields::default();
            attrs.record(&mut fields);
            span.extensions_mut().insert(SpanData {
                fields: fields.0,
                start: Instant::now(),
                steps: Vec::new(),
            });
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(data) = span.extensions_mut().get_mut::<SpanData>()
        {
            let mut fields = Fields::default();
            values.record(&mut fields);
            data.fields.extend(fields.0);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let Some(data) = span.extensions_mut().remove::<SpanData>() else {
            return;
        };
        let get = |k: &str| data.fields.get(k).cloned();
        let tokens = |k: &str| data.fields.get(k).and_then(|v| v.parse().ok());
        let step = match span.name() {
            "message" => {
                let at_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                    .unwrap_or_default()
                    .saturating_sub(ms(data.start));
                let turn = Turn {
                    msg_id: get("msg_id").unwrap_or_default(),
                    channel: get("channel").unwrap_or_default(),
                    sender: get("sender").unwrap_or_default(),
                    at_ms,
                    duration_ms: ms(data.start),
                    steps: data.steps,
                };
                let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
                turns.push_back(turn);
                while turns.len() > KEEP {
                    turns.pop_front();
                }
                return;
            }
            "gen_ai.chat" => Step {
                kind: "model",
                name: get("gen_ai.response.model")
                    .or_else(|| get("gen_ai.request.model"))
                    .unwrap_or_default(),
                duration_ms: ms(data.start),
                input_tokens: tokens("gen_ai.usage.input_tokens"),
                output_tokens: tokens("gen_ai.usage.output_tokens"),
                finish: get("gen_ai.response.finish_reasons"),
                error: get("error.type"),
            },
            "gen_ai.execute_tool" => Step {
                kind: "tool",
                name: get("gen_ai.tool.name").unwrap_or_default(),
                duration_ms: ms(data.start),
                input_tokens: None,
                output_tokens: None,
                finish: None,
                error: get("error.type"),
            },
            _ => return,
        };
        // Attach to the message being handled (sub-agent calls nest inside tool spans).
        if let Some(parent) = span.scope().skip(1).find(|s| s.name() == "message")
            && let Some(turn) = parent.extensions_mut().get_mut::<SpanData>()
        {
            turn.steps.push(step);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn records_model_and_tool_steps_without_content() {
        enable();
        let subscriber = tracing_subscriber::registry()
            .with(TurnLayer.with_filter(tracing_subscriber::filter::filter_fn(TurnLayer::wanted)));
        tracing::subscriber::with_default(subscriber, || {
            let msg =
                tracing::info_span!("message", msg_id = "m-1", channel = "dev", sender = "@a:x");
            let _g = msg.enter();
            {
                let chat = tracing::info_span!(
                    "gen_ai.chat",
                    "gen_ai.request.model" = "claude-opus-5-5",
                    "gen_ai.usage.input_tokens" = tracing::field::Empty,
                    "prompt" = "secret prompt text", // not on the allow-list
                );
                chat.record("gen_ai.usage.input_tokens", 120u64);
            }
            {
                let _tool =
                    tracing::info_span!("gen_ai.execute_tool", "gen_ai.tool.name" = "lookup");
            }
        });
        let turn = recent().into_iter().find(|t| t.msg_id == "m-1").unwrap();
        assert_eq!(turn.sender, "@a:x");
        assert_eq!(turn.steps.len(), 2);
        assert_eq!(turn.steps[0].name, "claude-opus-5-5");
        assert_eq!(turn.steps[0].input_tokens, Some(120));
        assert_eq!(turn.steps[1].kind, "tool");
        let json = serde_json::to_string(&turn).unwrap();
        assert!(!json.contains("secret prompt"), "{json}");
    }
}
