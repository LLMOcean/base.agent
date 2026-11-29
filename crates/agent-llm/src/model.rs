//! Provider-neutral conversation types. Providers translate these to and from their wire format.

use std::collections::HashMap;

use serde_json::Value;

/// Who said it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One piece of a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    /// The model asks to run a tool.
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    /// A tool's result, sent back to the model (in a user message).
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// An image (base64 `data`), sent by the user.
    Image {
        media_type: String,
        data: String,
    },
    /// A document (base64 `data`, e.g. a PDF), sent by the user.
    Document {
        media_type: String,
        data: String,
        name: String,
    },
    /// A provider-specific block that must be echoed back unchanged to the same provider (e.g.
    /// Claude thinking blocks with signatures, refusal-fallback markers). Other providers drop it.
    Opaque {
        provider: String,
        block: Value,
    },
}

/// A message in the conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            parts: vec![Part::Text(text.into())],
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            parts: vec![Part::Text(text.into())],
        }
    }

    /// Concatenated text parts.
    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    /// If this message is a single text part, that text.
    pub fn as_plain_text(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [Part::Text(t)] => Some(t),
            _ => None,
        }
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema (object) of the input.
    pub input_schema: Value,
}

/// A request to the model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// Ask for JSON matching this schema (structured output) instead of free text.
    pub output_schema: Option<Value>,
    /// Per-request overrides of the provider's configured defaults.
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub effort: Option<String>,
    /// Provider-run tools (e.g. Claude's `web_search`), sent as given; providers without them
    /// ignore the list.
    pub server_tools: Vec<Value>,
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    /// A server-side tool loop paused; send the conversation again (with this response) to
    /// let it continue.
    PauseTurn,
    /// The model or a safety system declined; partial output must be discarded.
    Refusal,
    Other(String),
}

/// Token usage of one response (or a sum of several).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, o: Self) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cache_read_tokens += o.cache_read_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
    }
}

/// A complete model response.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    /// The assistant message, ready to append to the conversation for the next request.
    pub message: Message,
    pub stop: StopReason,
    pub usage: Usage,
    /// Model that answered (may differ from the request, e.g. after a refusal fallback).
    pub model: String,
    /// Tool calls whose input wasn't valid JSON: call id → the raw text.
    pub invalid_tool_inputs: HashMap<String, String>,
}

impl Response {
    /// The visible text.
    pub fn text(&self) -> String {
        self.message.text()
    }

    /// Tool calls to run: (id, name, input).
    pub fn tool_calls(&self) -> Vec<(&str, &str, &Value)> {
        self.message
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall { id, name, input } => Some((id.as_str(), name.as_str(), input)),
                _ => None,
            })
            .collect()
    }
}

/// Events while a response streams.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// New visible text.
    TextDelta(String),
    /// Informational (e.g. a refusal fallback took over); nothing to show.
    Notice(&'static str),
    /// The response is complete.
    Done(Response),
}

/// What a provider supports; the loop and helpers adapt to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderCapabilities {
    /// Server-side refusal fallbacks.
    pub fallbacks: bool,
    pub prompt_caching: bool,
    /// Tool inputs stream unvalidated (`eager_input_streaming`); inputs are validated locally.
    pub eager_input_streaming: bool,
    /// Native structured output (`output_schema`).
    pub structured_output: bool,
    /// Server-side web search tool version, if the provider runs one (Claude).
    pub server_web_search: Option<&'static str>,
    /// Server-side web fetch tool version, if the provider runs one (Claude API).
    pub server_web_fetch: Option<&'static str>,
}
