//! Access control: roles, who may chat, run commands, call skills, and approve.
//!
//! ```yaml
//! access:
//!   roles:                         # role -> user patterns
//!     admin: ["@harun:example.org", "mattermost/8xk3…", "nats/ops-bot"]
//!     team: ["*:example.org"]
//!     agents: ["@weather-agent:example.org"]
//!   default_roles: [user]          # roles everyone has (empty: only listed users have roles)
//!   chat: []                       # roles allowed to chat (mentions/DMs); empty: anyone
//!   commands: { deploy: [admin, team] }
//!   skills: { reverse: [agents] }  # which callers may use a task skill
//!   approvals:
//!     deploy: { approvers: [admin], timeout_secs: 600 }
//! ```
//!
//! **Patterns:** a user ID (`@alice:example.org`), `*:server` (everyone on a Matrix server), or
//! `*`. Prefix with `channel/` to limit to one channel (`nats/alice`, `mattermost/<user id>`).
//! **Requirement lists** (`chat`, `commands`, `skills`, `approvers`) name roles; `*` = anyone.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

/// `access:` config section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct AccessConfig {
    pub roles: BTreeMap<String, Vec<String>>,
    pub default_roles: Vec<String>,
    pub chat: Vec<String>,
    pub commands: BTreeMap<String, Vec<String>>,
    pub skills: BTreeMap<String, Vec<String>>,
    pub approvals: BTreeMap<String, ApprovalRule>,
    /// Reply when a command is refused.
    pub deny_message: String,
}

impl Default for AccessConfig {
    fn default() -> Self {
        Self {
            roles: BTreeMap::new(),
            default_roles: vec!["user".into()],
            chat: Vec::new(),
            commands: BTreeMap::new(),
            skills: BTreeMap::new(),
            approvals: BTreeMap::new(),
            deny_message: "Sorry, you're not allowed to do that.".into(),
        }
    }
}

/// Approval requirement for a command.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ApprovalRule {
    /// Roles that may approve.
    pub approvers: Vec<String>,
    /// Requests expire after this many seconds.
    pub timeout_secs: u64,
    /// Whether the requester may approve their own request.
    pub allow_self: bool,
}

impl Default for ApprovalRule {
    fn default() -> Self {
        Self {
            approvers: vec!["admin".into()],
            timeout_secs: 600,
            allow_self: false,
        }
    }
}

impl ApprovalRule {
    pub fn approvers<I, S>(approvers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            approvers: approvers.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }
}

/// Does `pattern` match `user` on `channel`?
pub fn matches(pattern: &str, channel: &str, user: &str) -> bool {
    let pattern = match pattern.split_once('/') {
        Some((ch, rest)) => {
            if ch != channel {
                return false;
            }
            rest
        }
        None => pattern,
    };
    pattern == "*"
        || pattern == user
        || pattern
            .strip_prefix('*')
            .is_some_and(|suffix| suffix.starts_with(':') && user.ends_with(suffix))
}

/// Evaluates an [`AccessConfig`].
#[derive(Debug, Clone, Default)]
pub struct AccessPolicy {
    config: AccessConfig,
}

impl AccessPolicy {
    pub fn new(config: AccessConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &AccessConfig {
        &self.config
    }

    /// All roles of `user` on `channel` (default roles included), sorted.
    pub fn roles_of(&self, channel: &str, user: &str) -> Vec<String> {
        let mut roles: BTreeSet<String> = self.config.default_roles.iter().cloned().collect();
        for (role, patterns) in &self.config.roles {
            if patterns.iter().any(|p| matches(p, channel, user)) {
                roles.insert(role.clone());
            }
        }
        roles.into_iter().collect()
    }

    /// Whether someone with `roles` satisfies `required` (empty or `*`: anyone).
    pub fn satisfies(roles: &[String], required: &[String]) -> bool {
        required.is_empty() || required.iter().any(|r| r == "*" || roles.contains(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert!(matches("@a:x.org", "matrix", "@a:x.org"));
        assert!(!matches("@a:x.org", "matrix", "@b:x.org"));
        assert!(matches("*:x.org", "matrix", "@b:x.org"));
        assert!(!matches("*:x.org", "matrix", "@b:evilx.org"));
        assert!(matches("*", "nats", "anyone"));
        assert!(matches("nats/alice", "nats", "alice"));
        assert!(
            !matches("nats/alice", "mattermost", "alice"),
            "channel prefix limits"
        );
        assert!(matches("matrix/*:x.org", "matrix", "@c:x.org"));
    }

    #[test]
    fn roles_and_requirements() {
        let policy = AccessPolicy::new(AccessConfig {
            roles: BTreeMap::from([
                ("admin".into(), vec!["@root:x".into()]),
                ("team".into(), vec!["*:x".into()]),
            ]),
            ..AccessConfig::default()
        });
        assert_eq!(
            policy.roles_of("matrix", "@root:x"),
            ["admin", "team", "user"]
        );
        assert_eq!(policy.roles_of("matrix", "@bob:y"), ["user"]);
        let admin = policy.roles_of("matrix", "@root:x");
        let stranger = policy.roles_of("matrix", "@bob:y");
        assert!(AccessPolicy::satisfies(&stranger, &[]));
        assert!(AccessPolicy::satisfies(&stranger, &["*".into()]));
        assert!(!AccessPolicy::satisfies(&stranger, &["admin".into()]));
        assert!(AccessPolicy::satisfies(
            &admin,
            &["admin".into(), "ops".into()]
        ));

        let closed = AccessPolicy::new(AccessConfig {
            default_roles: vec![],
            ..AccessConfig::default()
        });
        assert!(closed.roles_of("cli", "local-user").is_empty());
    }
}
