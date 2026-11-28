use std::sync::Arc;

use async_trait::async_trait;

use crate::{Envelope, Handler, Reply, Result, TurnContext};

/// Wraps message handling: inspect or modify the context, short-circuit with a reply,
/// or call `next.run(..)` to continue the chain.
#[async_trait]
pub trait Middleware: Send + Sync {
    async fn process(&self, ctx: &mut TurnContext, msg: &Envelope, next: Next<'_>)
    -> Result<Reply>;
}

/// The rest of the middleware chain, ending in the router.
pub struct Next<'a> {
    rest: &'a [Arc<dyn Middleware>],
    endpoint: &'a dyn Handler,
}

impl Next<'_> {
    /// Run the remaining middleware and then the endpoint handler.
    pub async fn run(self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        match self.rest.split_first() {
            Some((first, rest)) => {
                let next = Next {
                    rest,
                    endpoint: self.endpoint,
                };
                first.process(ctx, msg, next).await
            }
            None => self.endpoint.handle(ctx, msg).await,
        }
    }
}

/// Ordered middleware list. The framework installs its own middleware first; agents add theirs
/// through [`Agent::middleware`](crate::Agent::middleware).
#[derive(Default, Clone)]
pub struct MiddlewareStack {
    layers: Vec<Arc<dyn Middleware>>,
}

impl MiddlewareStack {
    /// Empty stack.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a middleware; it runs after those already added.
    pub fn push(&mut self, m: impl Middleware + 'static) -> &mut Self {
        self.layers.push(Arc::new(m));
        self
    }

    /// Number of layers.
    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// Whether the stack is empty.
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Run `msg` through all layers and then `endpoint`.
    pub async fn run(
        &self,
        ctx: &mut TurnContext,
        msg: &Envelope,
        endpoint: &dyn Handler,
    ) -> Result<Reply> {
        Next {
            rest: &self.layers,
            endpoint,
        }
        .run(ctx, msg)
        .await
    }
}
