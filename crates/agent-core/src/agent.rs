use async_trait::async_trait;
use serde::de::DeserializeOwned;

use std::sync::Arc;

use crate::{AgentCard, AgentIdentity, MiddlewareStack, OutboundGuard, Result, Router};

/// What the runtime hands an agent during [`Agent::init`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InitContext {
    /// The agent's identity, from the `identity:` config section.
    pub identity: AgentIdentity,
}

impl InitContext {
    /// Create an init context.
    pub fn new(identity: AgentIdentity) -> Self {
        Self { identity }
    }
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
}
