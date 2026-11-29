use agent_core::prelude::*;

/// Echoes the message (or the command arguments for `!echo ...`).
#[derive(Debug, Clone)]
pub struct Echo {
    prefix: String,
}

impl Echo {
    pub fn new(prefix: String) -> Self {
        Self { prefix }
    }
}

#[async_trait]
impl Handler for Echo {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let text = match &ctx.command {
            Some(cmd) => cmd.args.as_str(),
            None => msg.content.text.as_str(),
        };
        if text.is_empty() {
            return Ok(Reply::text("Nothing to echo. Try `!echo hello`."));
        }
        Ok(Reply::text(format!("{}{}", self.prefix, text)))
    }
}

/// The `echo` skill as a task from another agent: `{"text": "..."}` → the same text.
#[derive(Debug, Clone)]
pub struct EchoTask {
    prefix: String,
}

impl EchoTask {
    pub fn new(prefix: String) -> Self {
        Self { prefix }
    }
}

#[async_trait]
impl Handler for EchoTask {
    async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        let input = ctx.task.as_ref().map(|t| &t.input);
        let text = input
            .and_then(|i| i.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| Error::handler("input must be {\"text\": \"...\"}"))?;
        Ok(Reply::text(format!("{}{}", self.prefix, text)))
    }
}

/// `!whoami`: your user ID and roles (handy when configuring `access:`).
pub struct WhoAmI;

#[async_trait]
impl Handler for WhoAmI {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let roles = if ctx.roles().is_empty() {
            "none".to_owned()
        } else {
            ctx.roles().join(", ")
        };
        Ok(Reply::text(format!(
            "You are {} on {} (roles: {roles}).",
            msg.sender.id, msg.channel
        )))
    }
}

/// Lists the agent's skills from its card.
pub struct Help {
    text: String,
}

impl Help {
    pub fn new(card: AgentCard) -> Self {
        let mut text = format!("{} — {}\n", card.name, card.description);
        for skill in &card.skills {
            text.push_str(&format!("• {}: {}", skill.name, skill.description));
            if !skill.examples.is_empty() {
                text.push_str(&format!(" (e.g. {})", skill.examples.join(", ")));
            }
            text.push('\n');
        }
        Self {
            text: text.trim_end().to_owned(),
        }
    }
}

#[async_trait]
impl Handler for Help {
    async fn handle(&self, _ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
        Ok(Reply::text(self.text.clone()))
    }
}
