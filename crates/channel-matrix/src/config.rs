use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;

/// Message type used for the agent's messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MsgType {
    /// `m.text`: regular messages.
    #[default]
    Text,
    /// `m.notice`: bot-style messages; by convention other bots don't respond to them.
    Notice,
}

/// `channels.matrix:` config section.
///
/// Secrets (`password`, `access_token`, `store_passphrase`) come from environment variables,
/// e.g. `BASE_AGENT__CHANNELS__MATRIX__PASSWORD`. `Debug` output redacts them.
#[derive(Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MatrixConfig {
    pub enabled: bool,
    /// Homeserver base URL, e.g. `https://matrix.example.org`.
    pub homeserver: String,
    /// The agent's Matrix user: full ID (`@echo-agent:example.org`) or localpart.
    pub user: String,
    /// Password login (recommended). The device created on first login is saved with the
    /// crypto store and reused, so no access token is stored on disk.
    pub password: Option<String>,
    /// Alternative to `password`: an existing access token, together with `device_id`.
    pub access_token: Option<String>,
    /// Device ID of `access_token`. Not used with password login (the store owns the device).
    pub device_id: Option<String>,
    /// Device display name. Also identifies the agent's own old devices for cleanup.
    pub device_name: String,
    /// Directory of the SQLite **crypto-only** store (keys and device identity, no messages).
    pub store_path: PathBuf,
    /// Passphrase encrypting the crypto store. Required.
    pub store_passphrase: Option<String>,
    /// Who may invite the agent into rooms: full user IDs (`@alice:example.org`), whole
    /// servers (`*:example.org`), or `*` for anyone. Empty: invites are rejected.
    pub invite_allowlist: Vec<String>,
    /// Set up cross-signing for the agent's own device (needs `password`). Clients that only
    /// share keys with cross-signed devices (e.g. Element X) require this.
    pub cross_signing: bool,
    /// `text` or `notice`.
    pub msgtype: MsgType,
    /// Room where agents publish their cards and discover each other: an alias
    /// (`#agents:example.org`) or room ID. Unset: no discovery.
    pub registry_room: Option<String>,
    /// Create the registry room if the alias doesn't exist yet (handy in dev; in production
    /// create it once by hand and leave this off).
    pub create_registry_room: bool,
    /// Long-poll timeout for `/sync`.
    pub sync_timeout_secs: u64,
}

impl Default for MatrixConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            homeserver: String::new(),
            user: String::new(),
            password: None,
            access_token: None,
            device_id: None,
            device_name: "base-agent".into(),
            store_path: PathBuf::from("data/matrix"),
            store_passphrase: None,
            invite_allowlist: Vec::new(),
            cross_signing: true,
            msgtype: MsgType::Text,
            registry_room: None,
            create_registry_room: false,
            sync_timeout_secs: 30,
        }
    }
}

impl fmt::Debug for MatrixConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |s: &Option<String>| s.as_ref().map(|_| "<redacted>");
        f.debug_struct("MatrixConfig")
            .field("enabled", &self.enabled)
            .field("homeserver", &self.homeserver)
            .field("user", &self.user)
            .field("password", &redact(&self.password))
            .field("access_token", &redact(&self.access_token))
            .field("device_id", &self.device_id)
            .field("store_path", &self.store_path)
            .field("store_passphrase", &redact(&self.store_passphrase))
            .field("invite_allowlist", &self.invite_allowlist)
            .field("cross_signing", &self.cross_signing)
            .field("msgtype", &self.msgtype)
            .finish_non_exhaustive()
    }
}

impl MatrixConfig {
    /// Whether `inviter` may invite the agent.
    pub fn invite_allowed(&self, inviter: &str) -> bool {
        self.invite_allowlist.iter().any(|rule| {
            rule == "*"
                || rule == inviter
                || rule
                    .strip_prefix('*')
                    .is_some_and(|server| server.starts_with(':') && inviter.ends_with(server))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_allowlist_rules() {
        let cfg = MatrixConfig {
            invite_allowlist: vec!["@alice:a.org".into(), "*:b.org".into()],
            ..MatrixConfig::default()
        };
        assert!(cfg.invite_allowed("@alice:a.org"));
        assert!(!cfg.invite_allowed("@bob:a.org"));
        assert!(cfg.invite_allowed("@bob:b.org"));
        assert!(!cfg.invite_allowed("@bob:evilb.org"));
        assert!(!MatrixConfig::default().invite_allowed("@alice:a.org"));
        let any = MatrixConfig {
            invite_allowlist: vec!["*".into()],
            ..MatrixConfig::default()
        };
        assert!(any.invite_allowed("@x:y"));
    }

    #[test]
    fn debug_redacts_secrets() {
        let cfg = MatrixConfig {
            password: Some("hunter2".into()),
            access_token: Some("syt_secret".into()),
            store_passphrase: Some("pass".into()),
            ..MatrixConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("hunter2") && !dbg.contains("syt_secret") && !dbg.contains("pass\""));
        assert!(dbg.contains("<redacted>"));
    }
}
