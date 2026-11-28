use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use crate::{Command, Envelope, Handler, Reply, Result, TurnContext};

/// Routes a message to a handler.
///
/// Order of evaluation:
/// 1. **Command**: text starts with a prefix (default `!` or `/`) followed by a registered name.
/// 2. **Mention**: the message is direct, or mentions one of the agent's user IDs.
/// 3. **Fallback**: everything else.
///
/// The router itself is a [`Handler`], so it sits at the end of the middleware chain.
pub struct Router {
    prefixes: Vec<String>,
    commands: HashMap<String, Arc<dyn Handler>>,
    tasks: HashMap<String, Arc<dyn Handler>>,
    mention: Option<Arc<dyn Handler>>,
    fallback: Option<Arc<dyn Handler>>,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

impl Router {
    /// Router with the default command prefixes `!` and `/`.
    pub fn new() -> Self {
        Self {
            prefixes: vec!["!".into(), "/".into()],
            commands: HashMap::new(),
            tasks: HashMap::new(),
            mention: None,
            fallback: None,
        }
    }

    /// Replace the command prefixes.
    pub fn prefixes<I, S>(&mut self, prefixes: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.prefixes = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// Register a command handler. Names are matched case-insensitively.
    pub fn command(&mut self, name: &str, handler: impl Handler + 'static) -> &mut Self {
        self.commands.insert(name.to_lowercase(), Arc::new(handler));
        self
    }

    /// Handler for tasks from other agents asking for `skill` (an ID from the agent card).
    /// The handler reads [`TurnContext::task`]; its reply becomes the task's output.
    pub fn task(&mut self, skill: &str, handler: impl Handler + 'static) -> &mut Self {
        self.tasks.insert(skill.to_owned(), Arc::new(handler));
        self
    }

    /// Skills with a task handler, sorted.
    pub fn task_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.tasks.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Handler for direct messages and messages mentioning the agent.
    pub fn mention(&mut self, handler: impl Handler + 'static) -> &mut Self {
        self.mention = Some(Arc::new(handler));
        self
    }

    /// Handler for messages no other route matched.
    pub fn fallback(&mut self, handler: impl Handler + 'static) -> &mut Self {
        self.fallback = Some(Arc::new(handler));
        self
    }

    /// Registered command names, sorted.
    pub fn command_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.commands.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    fn parse_command(&self, text: &str) -> Option<Command> {
        let text = text.trim_start();
        let rest = self
            .prefixes
            .iter()
            .find_map(|p| text.strip_prefix(p.as_str()))?;
        let (name, args) = match rest.split_once(char::is_whitespace) {
            Some((name, args)) => (name, args.trim()),
            None => (rest, ""),
        };
        let name = name.to_lowercase();
        self.commands.contains_key(&name).then(|| Command {
            name,
            args: args.to_owned(),
        })
    }

    fn is_addressed(ctx: &TurnContext, msg: &Envelope) -> bool {
        msg.direct
            || msg
                .mentions
                .iter()
                .any(|m| ctx.agent().user_ids.iter().any(|id| id == m))
    }
}

#[async_trait]
impl Handler for Router {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        // Tasks only go to task routes, never to chat handlers.
        if let Some(task) = &ctx.task {
            let skill = task.skill.clone();
            return match self.tasks.get(&skill).cloned() {
                Some(h) => h.handle(ctx, msg).await,
                None => Err(crate::Error::handler(format!("unknown skill `{skill}`"))),
            };
        }
        if let Some(cmd) = self.parse_command(&msg.content.text) {
            let handler = self.commands.get(&cmd.name).cloned();
            ctx.command = Some(cmd);
            if let Some(h) = handler {
                return h.handle(ctx, msg).await;
            }
        }
        if let Some(h) = &self.mention
            && Self::is_addressed(ctx, msg)
        {
            return h.handle(ctx, msg).await;
        }
        match &self.fallback {
            Some(h) => h.handle(ctx, msg).await,
            None => Ok(Reply::None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentIdentity, Capabilities, ChannelAdapter, ChannelId, Content, MessageId, Outgoing,
        Sender,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    struct NullChannel;

    #[async_trait]
    impl ChannelAdapter for NullChannel {
        fn id(&self) -> ChannelId {
            "null".into()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::plain()
        }
        async fn run(&self, _tx: mpsc::Sender<Envelope>, _s: CancellationToken) -> Result<()> {
            Ok(())
        }
        async fn send(&self, _out: Outgoing) -> Result<MessageId> {
            Ok("m".into())
        }
    }

    struct Tag(&'static str);

    #[async_trait]
    impl Handler for Tag {
        async fn handle(&self, ctx: &mut TurnContext, _msg: &Envelope) -> Result<Reply> {
            let args = ctx
                .command
                .as_ref()
                .map(|c| c.args.clone())
                .unwrap_or_default();
            Ok(Reply::text(format!("{}:{}", self.0, args)))
        }
    }

    fn ctx() -> TurnContext {
        let agent = AgentIdentity {
            id: "test".into(),
            name: "Test".into(),
            user_ids: vec!["@bot:example.org".into()],
        };
        TurnContext::new(Arc::new(agent), Arc::new(NullChannel))
    }

    fn msg(text: &str) -> Envelope {
        let sender = Sender {
            id: "@alice:example.org".into(),
            display_name: None,
            is_bot: false,
        };
        Envelope::new("1", "null", "room", sender, Content::text(text))
    }

    fn router() -> Router {
        let mut r = Router::new();
        r.command("echo", Tag("echo"))
            .mention(Tag("mention"))
            .fallback(Tag("fallback"));
        r
    }

    async fn route(r: &Router, m: Envelope) -> Reply {
        r.handle(&mut ctx(), &m).await.unwrap_or(Reply::None)
    }

    #[tokio::test]
    async fn routes_commands_with_args_and_either_prefix() {
        let r = router();
        assert_eq!(
            route(&r, msg("!echo hello world")).await,
            Reply::text("echo:hello world")
        );
        assert_eq!(route(&r, msg("/ECHO")).await, Reply::text("echo:"));
    }

    #[tokio::test]
    async fn unknown_command_falls_through() {
        let r = router();
        assert_eq!(route(&r, msg("!nope")).await, Reply::text("fallback:"));
    }

    #[tokio::test]
    async fn direct_and_mentions_go_to_mention_handler() {
        let r = router();
        assert_eq!(
            route(&r, msg("hi").direct(true)).await,
            Reply::text("mention:")
        );
        let m = msg("hi bot").with_mentions(vec!["@bot:example.org".into()]);
        assert_eq!(route(&r, m).await, Reply::text("mention:"));
        let other = msg("hi").with_mentions(vec!["@carol:example.org".into()]);
        assert_eq!(route(&r, other).await, Reply::text("fallback:"));
    }

    #[tokio::test]
    async fn tasks_route_by_skill_and_never_reach_chat_handlers() {
        let mut r = router();
        r.task("reverse", Tag("reverse"));
        let mut c = ctx();
        c.task = Some(crate::TaskRequest {
            task_id: "t".into(),
            skill: "reverse".into(),
            input: serde_json::Value::Null,
        });
        let m = msg("!echo looks like a command").direct(true);
        assert_eq!(r.handle(&mut c, &m).await.unwrap(), Reply::text("reverse:"));

        let mut c = ctx();
        c.task = Some(crate::TaskRequest {
            task_id: "t".into(),
            skill: "nope".into(),
            input: serde_json::Value::Null,
        });
        let err = r.handle(&mut c, &m).await.unwrap_err();
        assert!(err.to_string().contains("unknown skill `nope`"));
    }

    #[tokio::test]
    async fn no_fallback_means_no_reply() {
        let mut r = Router::new();
        r.command("echo", Tag("echo"));
        assert_eq!(route(&r, msg("hello")).await, Reply::None);
    }
}
