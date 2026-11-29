//! Client-side tools the model can call (in-process functions, or MCP tools via `agent-mcp`).

use std::fmt::Display;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use agent_core::prelude::*;
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::model::ToolSpec;

/// Result of a tool call, sent back to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

/// Values a tool function can return.
pub trait IntoToolOutput {
    fn into_tool_output(self) -> ToolOutput;
}

impl IntoToolOutput for ToolOutput {
    fn into_tool_output(self) -> ToolOutput {
        self
    }
}

impl IntoToolOutput for String {
    fn into_tool_output(self) -> ToolOutput {
        ToolOutput::ok(self)
    }
}

impl IntoToolOutput for &str {
    fn into_tool_output(self) -> ToolOutput {
        ToolOutput::ok(self)
    }
}

/// JSON values are sent as compact JSON text.
impl IntoToolOutput for Value {
    fn into_tool_output(self) -> ToolOutput {
        ToolOutput::ok(self.to_string())
    }
}

/// `Err` becomes an error result the model sees (and can recover from).
impl<T: IntoToolOutput, E: Display> IntoToolOutput for std::result::Result<T, E> {
    fn into_tool_output(self) -> ToolOutput {
        match self {
            Ok(v) => v.into_tool_output(),
            Err(e) => ToolOutput::error(e.to_string()),
        }
    }
}

/// Who and where a tool call is for: the message that started the turn.
#[derive(Clone)]
pub struct ToolContext {
    /// The person (or agent) whose message the model is answering.
    pub sender: Sender,
    /// Their roles from the `access:` policy.
    pub roles: Vec<String>,
    pub channel: ChannelId,
    pub conversation: ConversationId,
    pub direct: bool,
    /// Peer discovery and agent-to-agent tasks on this channel; `None` outside a chat turn.
    pub peers: Option<PeerClient>,
    /// Human approval in this conversation; `None` where nobody can approve (agent tasks,
    /// tests, background jobs).
    pub approvals: Option<ApprovalHandle>,
}

impl ToolContext {
    /// Context of a turn handling `msg`.
    pub fn from_turn(ctx: &TurnContext, msg: &Envelope) -> Self {
        Self {
            sender: msg.sender.clone(),
            roles: ctx.roles().to_vec(),
            channel: msg.channel.clone(),
            conversation: msg.conversation.clone(),
            direct: msg.direct,
            peers: Some(ctx.peer_client()),
            approvals: ctx.approval_handle(msg),
        }
    }

    /// A context not tied to a chat message (tests, evals, background jobs).
    pub fn detached() -> Self {
        Self {
            sender: Sender {
                id: "local".into(),
                display_name: None,
                is_bot: false,
            },
            roles: Vec::new(),
            channel: "local".into(),
            conversation: "local".into(),
            direct: true,
            peers: None,
            approvals: None,
        }
    }

    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }
}

/// A tool. Names must match `^[a-zA-Z0-9_-]{1,64}$`.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema of the input (an object schema).
    fn input_schema(&self) -> Value;
    /// Run the tool. Errors the model should see go into `ToolOutput::error`.
    async fn call(&self, input: Value, ctx: &ToolContext) -> ToolOutput;
}

/// A tool from an async function with typed arguments. The input schema comes from
/// `#[derive(JsonSchema)]` (doc comments become descriptions); input is parsed with serde, and a
/// parse failure goes back to the model as an error result.
///
/// ```ignore
/// #[derive(Deserialize, JsonSchema)]
/// struct Lookup {
///     /// The order number, e.g. "4711".
///     order_id: String,
/// }
///
/// let lookup = agent_llm::tool("lookup_order", "Look up an order's status.",
///     |args: Lookup, _ctx| async move { orders.status(&args.order_id).await });
/// ```
pub fn tool<A, F, Fut, R>(
    name: impl Into<String>,
    description: impl Into<String>,
    f: F,
) -> Arc<dyn Tool>
where
    A: JsonSchema + DeserializeOwned + Send + 'static,
    F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
    R: IntoToolOutput + 'static,
{
    Arc::new(FnTool {
        name: name.into(),
        description: description.into(),
        schema: crate::schema::of::<A>(),
        f,
        _args: PhantomData,
    })
}

struct FnTool<A, F> {
    name: String,
    description: String,
    schema: Value,
    f: F,
    _args: PhantomData<fn() -> A>,
}

#[async_trait]
impl<A, F, Fut, R> Tool for FnTool<A, F>
where
    A: JsonSchema + DeserializeOwned + Send + 'static,
    F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
    R: IntoToolOutput + 'static,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        match serde_json::from_value::<A>(input) {
            Ok(args) => (self.f)(args, ctx.clone()).await.into_tool_output(),
            Err(e) => ToolOutput::error(format!("invalid input: {e}")),
        }
    }
}

/// The tools offered to the model.
#[derive(Clone, Default)]
pub struct ToolSet {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, tool: Arc<dyn Tool>) -> &mut Self {
        self.tools.push(tool);
        self
    }

    pub fn extend(&mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> &mut Self {
        self.tools.extend(tools);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    /// All tools, in the order added.
    pub fn all(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name)
    }

    /// Tool specs for a request, sorted by name (a stable `tools` array keeps the prompt cache
    /// warm).
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name().to_owned(),
                description: t.description().to_owned(),
                input_schema: t.input_schema(),
            })
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// A copy with only the tools `keep` accepts.
    pub fn filtered(&self, keep: impl Fn(&dyn Tool) -> bool) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter(|t| keep(t.as_ref()))
                .cloned()
                .collect(),
        }
    }
}

/// Check `input` against the essentials of an object schema: an object, `required` keys
/// present, top-level property types right. Returns a message for the model on failure.
pub fn validate(schema: &Value, input: &Value) -> Result<(), String> {
    let Some(obj) = input.as_object() else {
        return Err("input must be a JSON object".into());
    };
    if let Some(required) = schema["required"].as_array() {
        for key in required.iter().filter_map(Value::as_str) {
            if !obj.contains_key(key) {
                return Err(format!("missing required field `{key}`"));
            }
        }
    }
    if let Some(props) = schema["properties"].as_object() {
        for (key, value) in obj {
            let Some(expected) = props.get(key).and_then(|p| p["type"].as_str()) else {
                continue;
            };
            let ok = match expected {
                "string" => value.is_string(),
                "integer" => value.is_i64() || value.is_u64(),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                "array" => value.is_array(),
                "object" => value.is_object(),
                "null" => value.is_null(),
                _ => true,
            };
            if !ok {
                return Err(format!("field `{key}` must be of type {expected}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, JsonSchema)]
    struct Add {
        /// First number.
        a: i64,
        b: i64,
    }

    #[tokio::test]
    async fn typed_tool_has_schema_parses_input_and_sees_context() {
        let add = tool(
            "add",
            "Add two numbers.",
            |args: Add, ctx: ToolContext| async move {
                if ctx.has_role("banned") {
                    return Err("not allowed".to_owned());
                }
                Ok(format!("{}", args.a + args.b))
            },
        );
        assert_eq!(
            add.input_schema()["properties"]["a"]["description"],
            "First number."
        );
        assert_eq!(add.input_schema()["required"], json!(["a", "b"]));
        let ctx = ToolContext::detached();
        assert_eq!(
            add.call(json!({"a": 2, "b": 3}), &ctx).await,
            ToolOutput::ok("5")
        );
        let bad = add.call(json!({"a": "x", "b": 3}), &ctx).await;
        assert!(
            bad.is_error && bad.text.starts_with("invalid input"),
            "{bad:?}"
        );
        let mut banned = ctx.clone();
        banned.roles = vec!["banned".into()];
        assert_eq!(
            add.call(json!({"a": 1, "b": 1}), &banned).await,
            ToolOutput::error("not allowed")
        );
    }

    #[test]
    fn specs_are_sorted_and_filterable() {
        let mut set = ToolSet::new();
        set.add(tool("zeta", "z", |_: Add, _| async { "z" }))
            .add(tool("alpha", "a", |_: Add, _| async { "a" }));
        let names: Vec<_> = set.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["alpha", "zeta"]);
        assert_eq!(set.filtered(|t| t.name() != "zeta").names(), ["alpha"]);
    }

    #[test]
    fn validates_required_and_types() {
        let schema = json!({
            "type": "object",
            "properties": {"id": {"type": "string"}, "n": {"type": "integer"}},
            "required": ["id"]
        });
        assert!(validate(&schema, &json!({"id": "a", "n": 2})).is_ok());
        assert!(
            validate(&schema, &json!({"n": 2}))
                .unwrap_err()
                .contains("`id`")
        );
        assert!(
            validate(&schema, &json!({"id": 1}))
                .unwrap_err()
                .contains("string")
        );
        assert!(validate(&schema, &json!({"id": "a", "n": 1.5})).is_err());
        assert!(validate(&schema, &json!("x")).is_err());
        assert!(validate(&schema, &json!({"id": "a", "extra": true})).is_ok());
    }
}
