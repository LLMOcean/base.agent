use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::access::{AccessConfig, AccessPolicy, ApprovalRule};
use crate::{
    Command, Content, Envelope, Error, Handler, MessageId, MessageKind, Reply, Result, TurnContext,
};

/// Reaction keys (emoji, or platform emoji names) that approve / deny a request.
const APPROVE_KEYS: &[&str] = &[
    "✅",
    "✔️",
    "✔",
    "👍",
    "white_check_mark",
    "heavy_check_mark",
    "+1",
    "thumbsup",
];
const DENY_KEYS: &[&str] = &["❌", "✖️", "👎", "x", "-1", "thumbsdown", "no_entry"];

/// Routes a message to a handler, enforcing the `access:` policy.
///
/// Order of evaluation:
/// 1. **Reaction**: may approve/deny a pending request; otherwise ignored.
/// 2. **Task** from another agent: the task route for its skill (if the caller may use it).
/// 3. **Command**: text starts with a prefix (default `!` or `/`) and a registered name. Checked
///    against the command's roles; commands that need approval post an approval request.
///    `!approve <id>` / `!deny <id>` are built in when any command needs approval.
/// 4. **Mention**: direct messages and messages mentioning the agent.
/// 5. **Fallback**: everything else.
///
/// The router itself is a [`Handler`], so it sits at the end of the middleware chain.
pub struct Router {
    prefixes: Vec<String>,
    commands: HashMap<String, Arc<dyn Handler>>,
    tasks: HashMap<String, Arc<dyn Handler>>,
    mention: Option<Arc<dyn Handler>>,
    fallback: Option<Arc<dyn Handler>>,
    policy: AccessPolicy,
    command_roles: HashMap<String, Vec<String>>,
    skill_roles: HashMap<String, Vec<String>>,
    approval_rules: HashMap<String, ApprovalRule>,
    pending: Mutex<HashMap<String, Pending>>,
}

/// A command waiting for approval (in memory only).
struct Pending {
    id: String,
    command: Command,
    handler: Arc<dyn Handler>,
    envelope: Envelope,
    rule: ApprovalRule,
    /// The approval request message (reactions on it approve/deny).
    prompt: Option<MessageId>,
    expires: Instant,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

impl Router {
    /// Router with the default command prefixes `!` and `/` and an open access policy.
    pub fn new() -> Self {
        Self {
            prefixes: vec!["!".into(), "/".into()],
            commands: HashMap::new(),
            tasks: HashMap::new(),
            mention: None,
            fallback: None,
            policy: AccessPolicy::default(),
            command_roles: HashMap::new(),
            skill_roles: HashMap::new(),
            approval_rules: HashMap::new(),
            pending: Mutex::default(),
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

    /// Only senders with one of `roles` may run `command` (config `access.commands` overrides).
    pub fn restrict(&mut self, command: &str, roles: &[&str]) -> &mut Self {
        self.command_roles.insert(
            command.to_lowercase(),
            roles.iter().map(|r| (*r).to_owned()).collect(),
        );
        self
    }

    /// Only callers with one of `roles` may use task `skill` (config `access.skills` overrides).
    pub fn restrict_skill(&mut self, skill: &str, roles: &[&str]) -> &mut Self {
        self.skill_roles.insert(
            skill.to_owned(),
            roles.iter().map(|r| (*r).to_owned()).collect(),
        );
        self
    }

    /// `command` runs only after an approver approves it (config `access.approvals` overrides).
    pub fn require_approval(&mut self, command: &str, rule: ApprovalRule) -> &mut Self {
        self.approval_rules.insert(command.to_lowercase(), rule);
        self
    }

    /// Apply the `access:` config (called by the runtime after `Agent::routes`).
    pub fn set_access(&mut self, config: AccessConfig) {
        for (cmd, roles) in &config.commands {
            self.command_roles.insert(cmd.to_lowercase(), roles.clone());
        }
        for (skill, roles) in &config.skills {
            self.skill_roles.insert(skill.clone(), roles.clone());
        }
        for (cmd, rule) in &config.approvals {
            self.approval_rules.insert(cmd.to_lowercase(), rule.clone());
        }
        self.policy = AccessPolicy::new(config);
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

    fn approvals_enabled(&self) -> bool {
        !self.approval_rules.is_empty()
    }

    /// Built-in `approve`/`deny` commands, unless the agent registered its own.
    fn is_builtin(&self, name: &str) -> bool {
        self.approvals_enabled()
            && (name == "approve" || name == "deny")
            && !self.commands.contains_key(name)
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
        (self.commands.contains_key(&name) || self.is_builtin(&name)).then(|| Command {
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

    fn pending_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn denied(&self, msg: &Envelope, what: &str) -> Reply {
        audit(msg, "access_denied", what);
        Reply::text(self.policy.config().deny_message.clone())
    }

    /// Post an approval request for `cmd` and remember it.
    async fn request_approval(
        &self,
        ctx: &TurnContext,
        msg: &Envelope,
        cmd: Command,
        handler: Arc<dyn Handler>,
        rule: ApprovalRule,
    ) -> Result<Reply> {
        let id = short_id();
        let who = display(msg);
        let minutes = rule.timeout_secs.div_ceil(60);
        let text = format!(
            "🔐 `!{} {}` requested by {who} needs approval ({}). React ✅ to approve or ❌ to \
             deny, or reply `!approve {id}` / `!deny {id}`. Expires in {minutes} min.",
            cmd.name,
            cmd.args,
            rule.approvers.join(", "),
        )
        .replace(" ` ", "` ");
        let prompt = ctx
            .send_reply(msg, Content::markdown(text.clone(), text))
            .await?;
        audit(msg, "approval_requested", &format!("{} ({id})", cmd.name));
        let now = Instant::now();
        let mut pending = self.pending_lock();
        pending.retain(|_, p| p.expires > now);
        pending.insert(
            id.clone(),
            Pending {
                id,
                command: cmd,
                handler,
                envelope: msg.clone(),
                expires: now + Duration::from_secs(rule.timeout_secs.max(1)),
                rule,
                prompt: Some(prompt),
            },
        );
        Ok(Reply::None)
    }

    /// An approver's decision (reaction or `!approve`/`!deny`) on a pending request.
    async fn decide(
        &self,
        ctx: &mut TurnContext,
        msg: &Envelope,
        find: impl Fn(&Pending) -> bool,
        approve: bool,
        explicit: bool,
    ) -> Result<Reply> {
        let roles = self.policy.roles_of(msg.channel.as_str(), &msg.sender.id);
        // Take the request out under the lock; act on it after (sending is async).
        let (p, expired) = {
            let mut pending = self.pending_lock();
            let key = pending
                .iter()
                .find(|(_, p)| find(p))
                .map(|(k, _)| k.clone());
            let Some(key) = key else {
                return Ok(if explicit {
                    Reply::text("No such pending request.")
                } else {
                    Reply::None
                });
            };
            let p = &pending[&key];
            let is_requester =
                p.envelope.sender.id == msg.sender.id && p.envelope.channel == msg.channel;
            let expired = Instant::now() > p.expires;
            if !expired
                && (!AccessPolicy::satisfies(&roles, &p.rule.approvers)
                    || (is_requester && !p.rule.allow_self))
            {
                audit(msg, "approval_refused", &p.id);
                return Ok(if explicit {
                    Reply::text("You can't approve or deny this request.")
                } else {
                    Reply::None
                });
            }
            match pending.remove(&key) {
                Some(p) => (p, expired),
                None => return Ok(Reply::None),
            }
        };
        if expired {
            audit(msg, "approval_expired", &p.id);
            ctx.send_reply(
                &p.envelope,
                Content::text(format!("⌛ Request {} expired.", p.id)),
            )
            .await?;
            return Ok(Reply::None);
        }
        let by = display(msg);
        if !approve {
            audit(msg, "approval_denied", &p.id);
            ctx.send_reply(
                &p.envelope,
                Content::text(format!("❌ `!{}` denied by {by}.", p.command.name)),
            )
            .await?;
            return Ok(Reply::None);
        }
        audit(msg, "approval_granted", &p.id);
        ctx.send_reply(
            &p.envelope,
            Content::text(format!(
                "✅ Approved by {by}: running `!{}`.",
                p.command.name
            )),
        )
        .await?;
        // Run the original command as the requester asked for it.
        ctx.command = Some(p.command.clone());
        ctx.set_roles(
            self.policy
                .roles_of(p.envelope.channel.as_str(), &p.envelope.sender.id),
        );
        match p.handler.handle(ctx, &p.envelope).await {
            Ok(Reply::Message(content)) => {
                ctx.send_reply(&p.envelope, content).await?;
            }
            Ok(Reply::None) => {}
            Err(e) => {
                tracing::warn!(error = %e, command = %p.command.name, "approved command failed");
                ctx.send_reply(
                    &p.envelope,
                    Content::text(format!("❌ `!{}` failed.", p.command.name)),
                )
                .await?;
            }
        }
        Ok(Reply::None)
    }
}

fn display(msg: &Envelope) -> String {
    msg.sender
        .display_name
        .clone()
        .unwrap_or_else(|| msg.sender.id.clone())
}

fn short_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    let n = (u64::from(nanos) << 8) ^ COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:06x}", n & 0xff_ffff)
}

/// Metadata-only audit event (target `audit`).
fn audit(msg: &Envelope, event: &str, what: &str) {
    tracing::info!(
        target: "audit",
        event,
        what,
        channel = %msg.channel,
        sender = %msg.sender.id,
        conversation = %msg.conversation,
        "access"
    );
}

#[async_trait]
impl Handler for Router {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let roles = self.policy.roles_of(msg.channel.as_str(), &msg.sender.id);
        ctx.set_roles(roles.clone());

        // Reactions only ever decide approvals.
        if msg.kind == MessageKind::Reaction {
            let Some(reaction) = msg.reaction.clone() else {
                return Ok(Reply::None);
            };
            let approve = APPROVE_KEYS.contains(&reaction.key.as_str());
            if !approve && !DENY_KEYS.contains(&reaction.key.as_str()) {
                return Ok(Reply::None);
            }
            let channel = msg.channel.clone();
            return self
                .decide(
                    ctx,
                    msg,
                    |p| p.prompt.as_ref() == Some(&reaction.to) && p.envelope.channel == channel,
                    approve,
                    false,
                )
                .await;
        }

        // Tasks only go to task routes, never to chat handlers.
        if let Some(task) = &ctx.task {
            let skill = task.skill.clone();
            let required = self.skill_roles.get(&skill).cloned().unwrap_or_default();
            if !AccessPolicy::satisfies(&roles, &required) {
                audit(msg, "access_denied", &format!("skill {skill}"));
                return Err(Error::handler(format!(
                    "not allowed to use skill `{skill}`"
                )));
            }
            return match self.tasks.get(&skill).cloned() {
                Some(h) => h.handle(ctx, msg).await,
                None => Err(Error::handler(format!("unknown skill `{skill}`"))),
            };
        }

        if let Some(cmd) = self.parse_command(&msg.content.text) {
            if self.is_builtin(&cmd.name) {
                let id = cmd
                    .args
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let approve = cmd.name == "approve";
                return self.decide(ctx, msg, |p| p.id == id, approve, true).await;
            }
            let required = self
                .command_roles
                .get(&cmd.name)
                .cloned()
                .unwrap_or_default();
            if !AccessPolicy::satisfies(&roles, &required) {
                return Ok(self.denied(msg, &format!("command {}", cmd.name)));
            }
            let Some(handler) = self.commands.get(&cmd.name).cloned() else {
                return Ok(Reply::None);
            };
            if let Some(rule) = self.approval_rules.get(&cmd.name).cloned() {
                return self.request_approval(ctx, msg, cmd, handler, rule).await;
            }
            ctx.command = Some(cmd);
            return handler.handle(ctx, msg).await;
        }

        let chat = &self.policy.config().chat;
        let handler = match &self.mention {
            Some(h) if Self::is_addressed(ctx, msg) => Some(h),
            _ => self.fallback.as_ref(),
        };
        let Some(handler) = handler else {
            return Ok(Reply::None);
        };
        if !AccessPolicy::satisfies(&roles, chat) {
            audit(msg, "access_denied", "chat");
            return Ok(Reply::None); // strangers are ignored, not answered
        }
        handler.handle(ctx, msg).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentIdentity, Capabilities, ChannelAdapter, ChannelId, Content, MessageId, Outgoing,
        Sender,
    };
    use std::collections::BTreeMap;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    /// Records sent messages; returns ids "m1", "m2", ...
    #[derive(Default)]
    struct RecordingChannel {
        sent: Mutex<Vec<Outgoing>>,
    }

    #[async_trait]
    impl ChannelAdapter for RecordingChannel {
        fn id(&self) -> ChannelId {
            "null".into()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::plain()
        }
        async fn run(&self, _tx: mpsc::Sender<Envelope>, _s: CancellationToken) -> Result<()> {
            Ok(())
        }
        async fn send(&self, out: Outgoing) -> Result<MessageId> {
            let mut sent = self.sent.lock().unwrap();
            sent.push(out);
            Ok(format!("m{}", sent.len()).into())
        }
    }

    impl RecordingChannel {
        fn texts(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|o| o.content.text.clone())
                .collect()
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

    fn ctx_on(channel: Arc<RecordingChannel>) -> TurnContext {
        let agent = AgentIdentity {
            id: "test".into(),
            name: "Test".into(),
            user_ids: vec!["@bot:example.org".into()],
        };
        TurnContext::new(Arc::new(agent), channel)
    }

    fn ctx() -> TurnContext {
        ctx_on(Arc::default())
    }

    fn msg_from(user: &str, text: &str) -> Envelope {
        let sender = Sender {
            id: user.into(),
            display_name: None,
            is_bot: false,
        };
        Envelope::new("1", "null", "room", sender, Content::text(text))
    }

    fn msg(text: &str) -> Envelope {
        msg_from("@alice:example.org", text)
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

    fn task(skill: &str) -> crate::TaskRequest {
        crate::TaskRequest {
            task_id: "t".into(),
            skill: skill.into(),
            input: serde_json::Value::Null,
        }
    }

    #[tokio::test]
    async fn tasks_route_by_skill_and_never_reach_chat_handlers() {
        let mut r = router();
        r.task("reverse", Tag("reverse"));
        let mut c = ctx();
        c.task = Some(task("reverse"));
        let m = msg("!echo looks like a command").direct(true);
        assert_eq!(r.handle(&mut c, &m).await.unwrap(), Reply::text("reverse:"));

        let mut c = ctx();
        c.task = Some(task("nope"));
        let err = r.handle(&mut c, &m).await.unwrap_err();
        assert!(err.to_string().contains("unknown skill `nope`"));
    }

    #[tokio::test]
    async fn no_fallback_means_no_reply() {
        let mut r = Router::new();
        r.command("echo", Tag("echo"));
        assert_eq!(route(&r, msg("hello")).await, Reply::None);
    }

    fn access() -> AccessConfig {
        AccessConfig {
            roles: BTreeMap::from([
                ("admin".into(), vec!["@root:example.org".into()]),
                ("agents".into(), vec!["@peer:example.org".into()]),
            ]),
            commands: BTreeMap::from([("echo".into(), vec!["admin".into()])]),
            skills: BTreeMap::from([("reverse".into(), vec!["agents".into()])]),
            ..AccessConfig::default()
        }
    }

    #[tokio::test]
    async fn restricted_commands_skills_and_chat() {
        let mut r = router();
        r.task("reverse", Tag("reverse"));
        r.set_access(access());
        assert_eq!(
            route(&r, msg("!echo x")).await,
            Reply::text("Sorry, you're not allowed to do that.")
        );
        assert_eq!(
            route(&r, msg_from("@root:example.org", "!echo x")).await,
            Reply::text("echo:x")
        );

        let mut c = ctx();
        c.task = Some(task("reverse"));
        assert!(
            r.handle(&mut c, &msg("x"))
                .await
                .unwrap_err()
                .to_string()
                .contains("not allowed")
        );
        let mut c = ctx();
        c.task = Some(task("reverse"));
        assert_eq!(
            r.handle(&mut c, &msg_from("@peer:example.org", "x"))
                .await
                .unwrap(),
            Reply::text("reverse:")
        );

        // Closed chat: only members get answers; strangers are ignored silently.
        let mut closed = router();
        closed.set_access(AccessConfig {
            roles: BTreeMap::from([("member".into(), vec!["*:example.org".into()])]),
            default_roles: vec![],
            chat: vec!["member".into()],
            ..AccessConfig::default()
        });
        assert_eq!(
            route(&closed, msg("hi").direct(true)).await,
            Reply::text("mention:")
        );
        assert_eq!(
            route(&closed, msg_from("@x:elsewhere.org", "hi").direct(true)).await,
            Reply::None
        );
        // Code-level restriction, overridden by config when both exist.
        let mut code = router();
        code.restrict("echo", &["admin"]);
        assert_eq!(
            route(&code, msg("!echo x")).await,
            Reply::text("Sorry, you're not allowed to do that.")
        );
    }

    fn approval_router() -> Router {
        let mut r = router();
        r.command("deploy", Tag("deployed"));
        r.set_access(AccessConfig {
            roles: BTreeMap::from([("admin".into(), vec!["@root:example.org".into()])]),
            approvals: BTreeMap::from([("deploy".into(), ApprovalRule::approvers(["admin"]))]),
            ..AccessConfig::default()
        });
        r
    }

    fn reaction(user: &str, to: &str, key: &str) -> Envelope {
        msg_from(user, key).with_reaction(to, key)
    }

    #[tokio::test]
    async fn sensitive_command_runs_only_after_an_approvers_reaction() {
        let r = approval_router();
        let channel = Arc::new(RecordingChannel::default());
        let mut c = ctx_on(channel.clone());

        // Request: nothing runs, an approval prompt is posted (message "m1").
        let reply = r.handle(&mut c, &msg("!deploy prod")).await.unwrap();
        assert_eq!(reply, Reply::None);
        let prompt = &channel.texts()[0];
        assert!(
            prompt
                .contains("`!deploy prod` requested by @alice:example.org needs approval (admin)"),
            "{prompt}"
        );

        // Non-approvers and the requester can't approve; other emoji do nothing.
        for (who, key) in [
            ("@bob:example.org", "✅"),
            ("@alice:example.org", "✅"),
            ("@root:example.org", "🎉"),
        ] {
            let mut c = ctx_on(channel.clone());
            assert_eq!(
                r.handle(&mut c, &reaction(who, "m1", key)).await.unwrap(),
                Reply::None
            );
        }
        assert_eq!(channel.texts().len(), 1, "still waiting");

        // The approver's ✅: the original command runs, with its arguments, as the requester's.
        let mut c = ctx_on(channel.clone());
        r.handle(
            &mut c,
            &reaction("@root:example.org", "m1", "white_check_mark"),
        )
        .await
        .unwrap();
        let texts = channel.texts();
        assert_eq!(
            texts[1],
            "✅ Approved by @root:example.org: running `!deploy`."
        );
        assert_eq!(texts[2], "deployed:prod");

        // Approved once: a second reaction does nothing.
        let mut c = ctx_on(channel.clone());
        r.handle(&mut c, &reaction("@root:example.org", "m1", "✅"))
            .await
            .unwrap();
        assert_eq!(channel.texts().len(), 3);
    }

    #[tokio::test]
    async fn approve_and_deny_commands_and_expiry() {
        let r = approval_router();
        let channel = Arc::new(RecordingChannel::default());
        r.handle(&mut ctx_on(channel.clone()), &msg("!deploy a"))
            .await
            .unwrap();
        let id = r.pending_lock().keys().next().unwrap().clone();
        assert!(channel.texts()[0].contains(&format!("!approve {id}")));

        // Built-in commands answer non-approvers explicitly.
        let refused = r
            .handle(
                &mut ctx_on(channel.clone()),
                &msg_from("@bob:example.org", &format!("!approve {id}")),
            )
            .await
            .unwrap();
        assert_eq!(
            refused,
            Reply::text("You can't approve or deny this request.")
        );
        r.handle(
            &mut ctx_on(channel.clone()),
            &msg_from("@root:example.org", &format!("!deny {id}")),
        )
        .await
        .unwrap();
        assert_eq!(
            channel.texts().last().unwrap(),
            "❌ `!deploy` denied by @root:example.org."
        );
        let gone = r
            .handle(
                &mut ctx_on(channel.clone()),
                &msg_from("@root:example.org", &format!("!approve {id}")),
            )
            .await
            .unwrap();
        assert_eq!(gone, Reply::text("No such pending request."));

        // Expired requests can't be approved.
        r.handle(&mut ctx_on(channel.clone()), &msg("!deploy b"))
            .await
            .unwrap();
        for p in r.pending_lock().values_mut() {
            p.expires = Instant::now() - Duration::from_secs(1);
        }
        let id = r.pending_lock().keys().next().unwrap().clone();
        r.handle(
            &mut ctx_on(channel.clone()),
            &msg_from("@root:example.org", &format!("!approve {id}")),
        )
        .await
        .unwrap();
        assert!(
            channel.texts().last().unwrap().contains("expired"),
            "{:?}",
            channel.texts()
        );
        assert!(!channel.texts().iter().any(|t| t == "deployed:b"));
    }
}
