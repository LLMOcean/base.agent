//! Client-side tools the model can call (in-process functions, or MCP tools via `agent-mcp`).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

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

/// A tool. Names must match `^[a-zA-Z0-9_-]{1,64}$`.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema of the input (an object schema).
    fn input_schema(&self) -> Value;
    /// Run the tool. Errors the model should see go into `ToolOutput::error`.
    async fn call(&self, input: Value) -> ToolOutput;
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

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name)
    }

    /// API tool definitions, sorted by name (a stable `tools` array keeps the prompt cache
    /// warm). Streaming requests set `eager_input_streaming`; inputs are then validated here.
    pub fn definitions(&self) -> Vec<Value> {
        let mut defs: Vec<Value> = self
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name(),
                    "description": t.description(),
                    "input_schema": t.input_schema(),
                    "eager_input_streaming": true,
                })
            })
            .collect();
        defs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        defs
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
