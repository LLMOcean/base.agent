//! [`Llm`]: single model calls for workflows written as ordinary handlers — routing
//! (`classify`), extraction (`extract`), chaining and evaluator-optimizer loops (`ask`).

use std::sync::Arc;

use futures_util::StreamExt;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::model::{Message, ModelRequest, Response, StopReason, StreamEvent};
use crate::{LlmError, LlmProvider, schema};

/// A cheap, cloneable handle to a provider for one-shot calls.
#[derive(Clone)]
pub struct Llm {
    provider: Arc<dyn LlmProvider>,
    model: Option<String>,
    effort: Option<String>,
}

impl Llm {
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            provider,
            model: None,
            effort: None,
        }
    }

    /// Use another model for this handle's calls (e.g. a cheaper one for routing).
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    #[must_use]
    pub fn with_effort(mut self, effort: impl Into<String>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    pub fn provider(&self) -> &Arc<dyn LlmProvider> {
        &self.provider
    }

    /// Send `request` (with this handle's overrides) and wait for the complete response.
    pub async fn generate(&self, mut request: ModelRequest) -> Result<Response, LlmError> {
        if request.model.is_none() {
            request.model.clone_from(&self.model);
        }
        if request.effort.is_none() {
            request.effort.clone_from(&self.effort);
        }
        let mut stream = self.provider.stream(&request).await?;
        while let Some(event) = stream.next().await {
            if let StreamEvent::Done(response) = event? {
                return Ok(response);
            }
        }
        Err(LlmError::Stream("no response".into()))
    }

    /// Text answer to `input` under `system`. Refusals and truncation are errors.
    pub async fn ask(&self, system: &str, input: &str) -> Result<String, LlmError> {
        let response = self
            .generate(simple(system, vec![Message::user(input)]))
            .await?;
        usable(&response)?;
        Ok(response.text())
    }

    /// Extract a `T` from `input`. Uses the provider's native structured output when it has it;
    /// otherwise asks for JSON in the prompt. The answer is parsed (and so validated) with serde;
    /// one retry tells the model what was wrong.
    pub async fn extract<T: JsonSchema + DeserializeOwned>(
        &self,
        system: &str,
        input: &str,
    ) -> Result<T, LlmError> {
        self.extract_value(system, input, schema::structured(schema::of::<T>()))
            .await
            .and_then(|v| serde_json::from_value(v).map_err(|e| LlmError::Output(e.to_string())))
    }

    /// Pick one of `labels` for `input` (routing). `instructions` say what the labels mean.
    pub async fn classify(
        &self,
        instructions: &str,
        input: &str,
        labels: &[&str],
    ) -> Result<String, LlmError> {
        let schema = json!({
            "type": "object",
            "properties": { "label": { "type": "string", "enum": labels } },
            "required": ["label"],
            "additionalProperties": false,
        });
        let system = format!(
            "{instructions}\n\nClassify the input. Answer with one label: {}.",
            labels.join(", ")
        );
        let value = self.extract_value(&system, input, schema).await?;
        let label = value["label"].as_str().unwrap_or_default();
        labels
            .iter()
            .find(|l| **l == label)
            .map(|l| (*l).to_owned())
            .ok_or_else(|| LlmError::Output("label not in the allowed set".into()))
    }

    async fn extract_value(
        &self,
        system: &str,
        input: &str,
        schema: Value,
    ) -> Result<Value, LlmError> {
        let native = self.provider.capabilities().structured_output;
        let system = if native {
            system.to_owned()
        } else {
            format!(
                "{system}\n\nReply with only a JSON value (no prose, no code fences) matching \
                 this JSON Schema:\n{schema}"
            )
        };
        let mut request = simple(&system, vec![Message::user(input)]);
        if native {
            request.output_schema = Some(schema);
        }
        let mut last_error = String::new();
        for attempt in 0..2 {
            let response = self.generate(request.clone()).await?;
            usable(&response)?;
            let text = response.text();
            match parse_json(&text) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    tracing::debug!(attempt, "structured output did not parse; retrying");
                    last_error = e;
                    request.messages.push(response.message);
                    request.messages.push(Message::user(format!(
                        "That was not valid JSON for the schema ({last_error}). Reply with only \
                         the JSON."
                    )));
                }
            }
        }
        Err(LlmError::Output(last_error))
    }
}

fn simple(system: &str, messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        system: system.to_owned(),
        messages,
        ..ModelRequest::default()
    }
}

fn usable(response: &Response) -> Result<(), LlmError> {
    match response.stop {
        StopReason::Refusal => Err(LlmError::Refused),
        StopReason::MaxTokens => Err(LlmError::Output("response truncated".into())),
        _ => Ok(()),
    }
}

/// Parse JSON, tolerating a surrounding Markdown code fence.
fn parse_json(text: &str) -> Result<Value, String> {
    let t = text.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .and_then(|r| r.strip_suffix("```"))
        .unwrap_or(t);
    serde_json::from_str(t.trim()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderCapabilities;
    use crate::model::{Part, Role};
    use crate::testing::{MockProvider, MockReply};
    use serde::Deserialize;

    #[derive(Debug, Deserialize, JsonSchema, PartialEq)]
    struct Ticket {
        title: String,
        priority: u8,
        tags: Vec<String>,
    }

    #[tokio::test]
    async fn extract_uses_native_structured_output() {
        let mock = Arc::new(MockProvider::new([MockReply::json(
            json!({"title": "Login broken", "priority": 1, "tags": ["auth"]}),
        )]));
        let llm = Llm::new(mock.clone()).with_model("claude-haiku-5-5");
        let t: Ticket = llm
            .extract("Make a ticket.", "login is broken!!")
            .await
            .unwrap();
        assert_eq!(t.title, "Login broken");
        let req = &mock.requests()[0];
        assert_eq!(req.model.as_deref(), Some("claude-haiku-5-5"));
        let schema = req.output_schema.as_ref().unwrap();
        assert_eq!(schema["additionalProperties"], false);
        assert!(
            !req.system.contains("JSON Schema"),
            "native: schema not in the prompt"
        );
    }

    #[tokio::test]
    async fn extract_without_native_support_prompts_strips_fences_and_retries() {
        let mock = Arc::new(
            MockProvider::new([
                MockReply::text("Sure! Here it is: {title"),
                MockReply::text(
                    "```json\n{\"title\": \"T\", \"priority\": 300, \"tags\": []}\n```",
                ),
            ])
            .with_capabilities(ProviderCapabilities::default()),
        );
        let llm = Llm::new(mock.clone());
        // 300 doesn't fit a u8: serde rejects what the schema couldn't express.
        let err = llm
            .extract::<Ticket>("Make a ticket.", "x")
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Output(_)), "{err:?}");
        let reqs = mock.requests();
        assert!(reqs[0].system.contains("JSON Schema") && reqs[0].output_schema.is_none());
        assert_eq!(
            reqs[1].messages.len(),
            3,
            "retry carries the bad answer and feedback"
        );
        assert_eq!(reqs[1].messages[1].role, Role::Assistant);
    }

    #[tokio::test]
    async fn classify_returns_an_allowed_label() {
        let mock = Arc::new(MockProvider::new([
            MockReply::json(json!({"label": "billing"})),
            MockReply::json(json!({"label": "weather"})),
        ]));
        let llm = Llm::new(mock.clone());
        let labels = ["billing", "support"];
        assert_eq!(
            llm.classify("Route it.", "refund?", &labels).await.unwrap(),
            "billing"
        );
        assert!(llm.classify("Route it.", "rain?", &labels).await.is_err());
        let schema = mock.requests()[0].output_schema.clone().unwrap();
        assert_eq!(schema["properties"]["label"]["enum"], json!(labels));
    }

    #[tokio::test]
    async fn ask_maps_refusals_to_errors() {
        let mock = Arc::new(MockProvider::new([
            MockReply::text("hi"),
            MockReply::refusal(),
        ]));
        let llm = Llm::new(mock.clone());
        assert_eq!(llm.ask("s", "hello").await.unwrap(), "hi");
        assert!(matches!(llm.ask("s", "bad").await, Err(LlmError::Refused)));
        assert_eq!(
            mock.requests()[0].messages[0].parts,
            vec![Part::Text("hello".into())]
        );
    }
}
