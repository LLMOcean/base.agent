use std::sync::Arc;

use async_trait::async_trait;

use crate::{Envelope, Reply, Result, TurnContext};

/// Handles a message and produces a [`Reply`]. Rule, command, state-machine and LLM handlers
/// all implement this trait.
#[async_trait]
pub trait Handler: Send + Sync {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply>;
}

#[async_trait]
impl<H: Handler + ?Sized> Handler for Arc<H> {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        (**self).handle(ctx, msg).await
    }
}

/// A handler that never replies.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ignore;

#[async_trait]
impl Handler for Ignore {
    async fn handle(&self, _ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        Ok(Reply::None)
    }
}
