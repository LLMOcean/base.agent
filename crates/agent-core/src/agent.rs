use async_trait::async_trait;
use serde::de::DeserializeOwned;

use std::sync::Arc;

use crate::{AgentCard, AgentIdentity, MiddlewareStack, OutboundGuard, Result, Router};

/// What the runtime hands an agent during [`Agent::init`].
#[derive(Clone)]
#[non_exhaustive]
pub struct InitContext {
    /// The agent's identity, from the `identity:` config section.
    pub identity: AgentIdentity,
    /// Metrics for optional subsystems (LLM calls, tools), set by the runtime.
    pub recorder: Option<Arc<dyn Recorder>>,
}

impl std::fmt::Debug for InitContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitContext")
            .field("identity", &self.identity)
            .field("recorder", &self.recorder.is_some())
            .finish()
    }
}

impl InitContext {
    /// Create an init context.
    pub fn new(identity: AgentIdentity) -> Self {
        Self {
            identity,
            recorder: None,
        }
    }

    /// Attach a metrics recorder.
    #[must_use]
    pub fn with_recorder(mut self, recorder: Arc<dyn Recorder>) -> Self {
        self.recorder = Some(recorder);
        self
    }
}

/// Records metrics of optional subsystems (implemented by the runtime with Prometheus). Values
/// are metadata only: provider/model/tool names and outcomes, never content.
pub trait Recorder: Send + Sync {
    /// One model request finished: `outcome` is `ok`, `refusal`, `max_tokens` or `error`.
    fn llm_request(&self, provider: &str, model: &str, outcome: &str, seconds: f64);
    /// Tokens used; `kind`: `input`, `output`, `cache_read`, `cache_write`.
    fn llm_tokens(&self, model: &str, kind: &str, tokens: u64);
    /// Estimated cost in USD (only with configured prices).
    fn llm_cost(&self, model: &str, usd: f64);
    /// One tool call finished: `outcome` is `ok` or `error`.
    fn tool_call(&self, tool: &str, outcome: &str, seconds: f64);
}

/// The trait a fork implements. One process runs exactly one `Agent`.
///
/// ```ignore
/// #[async_trait]
/// impl Agent for MyAgent {
///     type Config = MyConfig;
///     async fn init(cfg: MyConfig, _ctx: &InitContext) -> Result<Self> { Ok(MyAgent { cfg }) }
///     fn card(&self) -> AgentCard { /* ... */ }
///     fn routes(&self, r: &mut Router) { r.command("hello", Hello); }
/// }
/// ```
#[async_trait]
pub trait Agent: Sized + Send + Sync + 'static {
    /// Agent-specific configuration, read from the `agent:` section of the config file.
    type Config: DeserializeOwned + Default + Send;

    /// Build the agent from its configuration.
    async fn init(config: Self::Config, ctx: &InitContext) -> Result<Self>;

    /// Describe the agent (name, skills).
    fn card(&self) -> AgentCard;

    /// Register handlers.
    fn routes(&self, router: &mut Router);

    /// Add agent-specific middleware. Runs after the framework's built-in middleware.
    fn middleware(&self, _stack: &mut MiddlewareStack) {}

    /// Extra checks on everything the agent sends (after the built-in secret redaction).
    fn outbound_guards(&self) -> Vec<Arc<dyn OutboundGuard>> {
        Vec::new()
    }

    /// JSON Schema of [`Self::Config`] (the `agent:` section), for `agent check`, `agent
    /// schema` and editor autocomplete. `None`: the section isn't checked for unknown keys.
    fn config_schema() -> Option<serde_json::Value> {
        None
    }

    /// Agent-specific setup checks for `agent check` (`live: false`: no network) and `agent
    /// doctor` (`live: true`: may call services, e.g. validate an API key). Default: none.
    async fn doctor(_config: Self::Config, _live: bool) -> Vec<crate::Check> {
        Vec::new()
    }
}
