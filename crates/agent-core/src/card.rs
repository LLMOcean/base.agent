use serde::{Deserialize, Serialize};

/// Self-description of an agent, shaped after the A2A agent card. Published as a Matrix state
/// event and at `/.well-known/agent-card.json` (later milestones).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCard {
    pub name: String,
    pub description: String,
    pub version: String,
    #[serde(default)]
    pub skills: Vec<Skill>,
}

/// One thing the agent can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Example inputs, e.g. `!echo hello`.
    #[serde(default)]
    pub examples: Vec<String>,
    /// JSON Schema of the task input. Unset means `{"text": "..."}`. LLM agents use it to
    /// call this skill as a tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
}

impl Skill {
    /// A skill with no examples.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            examples: Vec::new(),
            input_schema: None,
        }
    }

    /// Declare the task input's JSON Schema.
    #[must_use]
    pub fn input_schema(mut self, schema: serde_json::Value) -> Self {
        self.input_schema = Some(schema);
        self
    }

    /// Add an example input.
    #[must_use]
    pub fn example(mut self, example: impl Into<String>) -> Self {
        self.examples.push(example.into());
        self
    }
}
