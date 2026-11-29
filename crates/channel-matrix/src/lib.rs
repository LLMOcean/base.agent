//! Matrix channel adapter.
//!
//! - **E2EE** via `matrix-sdk`, with an encrypted SQLite store that holds **only crypto state**
//!   (keys, device identity). Room state, timeline and media caches stay in memory, so no
//!   message content is ever written to disk (AGENTS.md hard rules 1 and 2).
//! - The device belongs to the crypto store: its ID is saved next to it and reused on every
//!   login, so the crypto identity survives restarts. A new store gets a new device (device
//!   keys can never change) and the agent's old devices are deleted.
//! - On start, one initial sync rebuilds room state. Only messages sent after the agent started
//!   are handled: no replay of old messages, even from a cached sync. Messages sent while the
//!   agent was offline are skipped.
//! - Invites are accepted from `invite_allowlist`, others are rejected.

mod config;
mod convert;

pub use config::{MatrixConfig, MsgType};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use agent_core::{
    AgentCard, Capabilities, ChannelAdapter, ChannelId, ConversationId, Envelope, Error, MessageId,
    Outgoing, PeerAgent, Result,
};
use async_trait::async_trait;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::{StoreConfig, SyncSettings};
use matrix_sdk::cross_process_lock::CrossProcessLockConfig;
use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState;
use matrix_sdk::event_handler::RawEvent;
use matrix_sdk::ruma::api::client::keys::get_keys;
use matrix_sdk::ruma::api::client::uiaa;
use matrix_sdk::ruma::events::reaction::OriginalSyncReactionEvent;
use matrix_sdk::ruma::events::room::encrypted::OriginalSyncRoomEncryptedEvent;
use matrix_sdk::ruma::events::room::member::{MembershipState, StrippedRoomMemberEvent};
use matrix_sdk::ruma::events::room::message::{
    OriginalSyncRoomMessageEvent, ReplacementMetadata, RoomMessageEventContent,
};
use matrix_sdk::ruma::events::{Mentions, StateEventType};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{
    EventId, MilliSecondsSinceUnixEpoch, OwnedRoomId, OwnedUserId, RoomId, RoomOrAliasId, UserId,
};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{Client, Room, SessionMeta, SessionTokens};
use matrix_sdk_sqlite::SqliteCryptoStore;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Channel ID of the Matrix adapter.
pub const MATRIX_CHANNEL: &str = "matrix";

/// Content field carrying structured agent-to-agent payloads.
pub const PAYLOAD_KEY: &str = agent_core::a2a::PAYLOAD_FIELD;
/// Content field marking messages sent by a base-agent agent (loop protection).
pub const AGENT_MARKER: &str = agent_core::a2a::AGENT_MARKER;
/// State event type of agent cards in the registry room; the state key is the agent's user ID.
pub const CARD_EVENT: &str = "io.baseagent.agent.card";

/// File in `store_path` holding the device ID that belongs to the crypto store (not secret).
const DEVICE_FILE: &str = "device_id";

fn err(e: impl std::fmt::Display) -> Error {
    Error::channel(MATRIX_CHANNEL, e)
}

/// The Matrix channel. Call [`ChannelAdapter::connect`] before `run`.
pub struct MatrixChannel {
    config: Arc<MatrixConfig>,
    client: OnceLock<Client>,
    /// True while syncing works (after the initial sync, until a sync fails).
    synced: AtomicBool,
    /// The registry room, once joined.
    registry: OnceLock<OwnedRoomId>,
    /// Serializes DM creation so concurrent tasks to one peer share a room.
    dm_lock: tokio::sync::Mutex<()>,
}

impl MatrixChannel {
    /// Validate config and create the adapter (no network access yet).
    pub fn new(config: MatrixConfig) -> Result<Self> {
        if config.homeserver.is_empty() {
            return Err(Error::Config(
                "channels.matrix.homeserver is required".into(),
            ));
        }
        if config.user.is_empty() {
            return Err(Error::Config("channels.matrix.user is required".into()));
        }
        if config.password.is_none() && config.access_token.is_none() {
            return Err(Error::Config(
                "channels.matrix: set password or access_token (via environment)".into(),
            ));
        }
        if config.store_passphrase.as_deref().is_none_or(str::is_empty) {
            return Err(Error::Config(
                "channels.matrix.store_passphrase is required (via environment)".into(),
            ));
        }
        Ok(Self {
            config: Arc::new(config),
            client: OnceLock::new(),
            synced: AtomicBool::new(false),
            registry: OnceLock::new(),
            dm_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn client(&self) -> Result<&Client> {
        self.client
            .get()
            .ok_or_else(|| err("not connected; call connect() first"))
    }

    fn room(&self, conversation: &ConversationId) -> Result<Room> {
        let room_id = RoomId::parse(conversation.as_str()).map_err(err)?;
        self.client()?
            .get_room(&room_id)
            .ok_or_else(|| err(format!("unknown room {room_id}")))
    }

    fn content_for(&self, out: &Outgoing) -> RoomMessageEventContent {
        let c = &out.content;
        match (self.config.msgtype, &c.markdown) {
            (MsgType::Text, Some(md)) => RoomMessageEventContent::text_markdown(md),
            (MsgType::Text, None) => RoomMessageEventContent::text_plain(&c.text),
            (MsgType::Notice, Some(md)) => RoomMessageEventContent::notice_markdown(md),
            (MsgType::Notice, None) => RoomMessageEventContent::notice_plain(&c.text),
        }
    }

    /// Log in. Password mode reuses the device saved with the crypto store, or lets the server
    /// create a new device for a new store (a device's keys can never change, so a new store
    /// must never reuse an old device ID). Returns whether a new device was created.
    async fn login(
        &self,
        client: &Client,
        user: &UserId,
        saved_device: Option<&str>,
    ) -> Result<bool> {
        let cfg = &self.config;
        if let Some(token) = &cfg.access_token {
            let device_id = cfg.device_id.as_deref().ok_or_else(|| {
                Error::Config("channels.matrix.device_id is required with access_token".into())
            })?;
            let session = MatrixSession {
                meta: SessionMeta {
                    user_id: user.to_owned(),
                    device_id: device_id.into(),
                },
                tokens: SessionTokens {
                    access_token: token.clone(),
                    refresh_token: None,
                },
            };
            client
                .matrix_auth()
                .restore_session(session, RoomLoadSettings::default())
                .await
                .map_err(err)?;
            return Ok(false);
        }
        let Some(password) = &cfg.password else {
            return Err(Error::Config(
                "channels.matrix: password or access_token required".into(),
            ));
        };
        let mut login = client
            .matrix_auth()
            .login_username(user, password)
            .initial_device_display_name(&cfg.device_name);
        if let Some(device) = saved_device {
            login = login.device_id(device);
        }
        let response = login.send().await.map_err(err)?;
        if saved_device.is_none() {
            let path = cfg.store_path.join(DEVICE_FILE);
            std::fs::write(&path, response.device_id.as_str()).map_err(err)?;
            tracing::info!(device = %response.device_id, "created new matrix device");
        }
        Ok(saved_device.is_none())
    }

    /// Open the store, log in and set up encryption. `None` means the store is stale: its
    /// device's keys are gone from the server (device deleted), so it can never decrypt again.
    async fn try_connect(&self, user: &UserId) -> Result<Option<Client>> {
        let cfg = &self.config;
        // The device belongs to the crypto store: reuse it, or start a new one with a new store.
        let saved_device = if store_is_new(&cfg.store_path) {
            None
        } else {
            match std::fs::read_to_string(cfg.store_path.join(DEVICE_FILE)) {
                Ok(id) => Some(id.trim().to_owned()),
                Err(_) if cfg.access_token.is_some() => None,
                Err(_) => {
                    // The device file is written right after the first successful login, so a
                    // store without one never got a device or keys (e.g. that login failed):
                    // nothing to keep. Start over instead of refusing to start.
                    tracing::warn!(
                        store = %cfg.store_path.display(),
                        "crypto store from an unfinished first login (no {DEVICE_FILE}); starting fresh"
                    );
                    std::fs::remove_dir_all(&cfg.store_path).map_err(err)?;
                    None
                }
            }
        };

        // Crypto-only persistence: everything else uses the in-memory defaults.
        let crypto_store =
            SqliteCryptoStore::open(&cfg.store_path, cfg.store_passphrase.as_deref())
                .await
                .map_err(err)?;
        restrict_permissions(&cfg.store_path);
        let stores =
            StoreConfig::new(CrossProcessLockConfig::SingleProcess).crypto_store(crypto_store);

        let client = Client::builder()
            .homeserver_url(&cfg.homeserver)
            // The configured URL wins: a login response's well-known hint may point at a public
            // URL the agent can't reach (e.g. inside a container network).
            .respect_login_well_known(false)
            .store_config(stores)
            .build()
            .await
            .map_err(err)?;

        let new_device = self.login(&client, user, saved_device.as_deref()).await?;
        if let Some(device) = &saved_device
            && !device_keys_on_server(&client, user, device).await?
        {
            tracing::warn!(
                device,
                "the server has no keys for this agent's device (was it deleted?); \
                 the crypto store is stale and will be replaced"
            );
            return Ok(None);
        }
        if new_device {
            self.remove_old_devices(&client, user).await;
        }
        if cfg.cross_signing {
            self.setup_cross_signing(&client, user).await;
        }
        tracing::info!(
            user = %user,
            device = ?client.device_id(),
            homeserver = %cfg.homeserver,
            "matrix connected"
        );
        Ok(Some(client))
    }

    /// Join the registry room (create it first if allowed and missing).
    async fn join_registry(&self, client: &Client, alias: &str) -> Result<Room> {
        if let Some(id) = self.registry.get()
            && let Some(room) = client.get_room(id)
        {
            return Ok(room);
        }
        let target = RoomOrAliasId::parse(alias).map_err(err)?;
        let room = match client.join_room_by_id_or_alias(&target, &[]).await {
            Ok(room) => room,
            Err(e) if self.config.create_registry_room && target.is_room_alias_id() => {
                tracing::info!(alias, error = %e, "registry room not joinable; creating it");
                match create_registry(client, alias).await {
                    Ok(room) => room,
                    // Another agent created it first: join that one.
                    Err(_) => client
                        .join_room_by_id_or_alias(&target, &[])
                        .await
                        .map_err(err)?,
                }
            }
            Err(e) => return Err(err(format!("joining registry room {alias}: {e}"))),
        };
        let _ = self.registry.set(room.room_id().to_owned());
        Ok(room)
    }

    /// Keep a stale store for inspection instead of deleting key material.
    fn move_stale_store(&self) -> Result<()> {
        let path = &self.config.store_path;
        let stamp = MilliSecondsSinceUnixEpoch::now().get();
        let mut target = path.clone().into_os_string();
        target.push(format!(".stale-{stamp}"));
        std::fs::rename(path, &target).map_err(err)?;
        tracing::warn!(from = %path.display(), to = ?target, "moved stale crypto store aside");
        Ok(())
    }

    /// After a new device was created, delete the agent's previous devices (same display
    /// name). Their keys are gone with the old store; leaving them makes clients encrypt for
    /// devices that will never read. Needs the password for user-interactive auth.
    async fn remove_old_devices(&self, client: &Client, user: &UserId) {
        let cfg = &self.config;
        let (Some(password), Some(own)) = (&cfg.password, client.device_id()) else {
            return;
        };
        let devices = match client.devices().await {
            Ok(r) => r.devices,
            Err(e) => {
                tracing::warn!(error = %e, "could not list devices");
                return;
            }
        };
        let old: Vec<_> = devices
            .into_iter()
            .filter(|d| d.device_id != own && d.display_name.as_deref() == Some(&cfg.device_name))
            .collect();
        // A recently active "old" device usually means a second process on this account.
        let now = MilliSecondsSinceUnixEpoch::now().get();
        for d in &old {
            if let Some(seen) = d.last_seen_ts
                && now.saturating_sub(seen.get()) < matrix_sdk::ruma::UInt::from(600_000_u32)
            {
                tracing::warn!(
                    device = %d.device_id,
                    "deleting a device that was active in the last 10 minutes: is another \
                     instance running on this account? Each agent process needs its own account"
                );
            }
        }
        let old: Vec<_> = old.into_iter().map(|d| d.device_id).collect();
        if old.is_empty() {
            return;
        }
        let result = match client.delete_devices(&old, None).await {
            Err(e) => match e.as_uiaa_response() {
                Some(info) => {
                    let auth = password_auth(user, password, info.session.clone());
                    client.delete_devices(&old, Some(auth)).await.map(|_| ())
                }
                None => Err(e),
            },
            Ok(_) => Ok(()),
        };
        match result {
            Ok(()) => tracing::info!(count = old.len(), ?old, "deleted old agent devices"),
            Err(e) => tracing::warn!(error = %e, "failed to delete old agent devices"),
        }
    }

    /// Make sure the agent's device is signed by its own cross-signing identity.
    ///
    /// If we hold all private cross-signing keys locally, nothing to do. Otherwise (first run,
    /// or the crypto store was lost) a new identity is created, replacing any old one on the
    /// server. That needs the account password for user-interactive auth.
    async fn setup_cross_signing(&self, client: &Client, user: &UserId) {
        let enc = client.encryption();
        enc.wait_for_e2ee_initialization_tasks().await;
        if enc
            .cross_signing_status()
            .await
            .is_some_and(|s| s.is_complete())
        {
            tracing::debug!("cross-signing ready");
            return;
        }
        let Err(e) = enc.bootstrap_cross_signing(None).await else {
            tracing::info!("cross-signing set up for the agent's device");
            return;
        };
        let (Some(uiaa_info), Some(password)) = (e.as_uiaa_response(), &self.config.password)
        else {
            tracing::warn!(error = %e, "cross-signing not set up (needs password); \
                clients that require cross-signed devices may not share keys with the agent");
            return;
        };
        let auth = password_auth(user, password, uiaa_info.session.clone());
        match enc.bootstrap_cross_signing(Some(auth)).await {
            Ok(()) => tracing::info!("cross-signing set up for the agent's device"),
            Err(e) => tracing::warn!(error = %e, "cross-signing setup failed"),
        }
    }
}

fn password_auth(user: &UserId, password: &str, session: Option<String>) -> uiaa::AuthData {
    let mut auth = uiaa::Password::new(
        uiaa::UserIdentifier::Matrix(uiaa::MatrixUserIdentifier::new(user.to_string())),
        password.to_owned(),
    );
    auth.session = session;
    uiaa::AuthData::Password(auth)
}

/// Raw shape of a card state event.
#[derive(serde::Deserialize)]
struct CardEvent {
    state_key: String,
    sender: String,
    #[serde(default)]
    content: serde_json::Value,
}

/// Create the registry room: joinable by alias, anyone joined may publish their own card.
async fn create_registry(client: &Client, alias: &str) -> Result<Room> {
    use matrix_sdk::ruma::api::client::room::create_room::v3::{Request, RoomPreset};
    let localpart = alias
        .strip_prefix('#')
        .and_then(|a| a.split(':').next())
        .ok_or_else(|| err(format!("registry_room {alias} is not an alias")))?;
    let mut request = Request::new();
    request.room_alias_name = Some(localpart.to_owned());
    request.name = Some("Agent registry".into());
    request.topic =
        Some("base-agent discovery: agents publish io.baseagent.agent.card state".into());
    request.preset = Some(RoomPreset::PublicChat);
    let power_levels = serde_json::json!({ "events": { CARD_EVENT: 0 } });
    request.power_level_content_override =
        Some(Raw::from_json_string(power_levels.to_string()).map_err(err)?);
    let room = client.create_room(request).await.map_err(err)?;
    tracing::info!(alias, room = %room.room_id(), "created registry room");
    Ok(room)
}

/// Errors that retrying can't fix: the session was revoked.
fn is_fatal(e: &matrix_sdk::Error) -> bool {
    matches!(
        e.client_api_error_kind(),
        Some(matrix_sdk::ruma::api::error::ErrorKind::UnknownToken(_))
    )
}

/// Whether the homeserver still has device keys for `device` (it loses them when the device
/// is deleted, even if a login with the same ID recreates the device).
async fn device_keys_on_server(client: &Client, user: &UserId, device: &str) -> Result<bool> {
    let mut request = get_keys::v3::Request::new();
    request.device_keys.insert(user.to_owned(), Vec::new());
    let response = client.send(request).await.map_err(err)?;
    Ok(response
        .device_keys
        .get(user)
        .is_some_and(|devices| devices.keys().any(|d| d.as_str() == device)))
}

/// Make the store directory private to the agent's user (it holds key material).
fn restrict_permissions(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)) {
            tracing::warn!(path = %path.display(), error = %e, "could not restrict store permissions");
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// True if the store directory doesn't exist yet or is empty.
fn store_is_new(path: &std::path::Path) -> bool {
    std::fs::read_dir(path).map_or(true, |mut entries| entries.next().is_none())
}

fn parse_user(user: &str, homeserver: &str) -> Result<OwnedUserId> {
    if user.starts_with('@') {
        return UserId::parse(user).map_err(err);
    }
    // Localpart only: derive the server name from the homeserver URL host.
    let host = homeserver
        .split("://")
        .nth(1)
        .unwrap_or(homeserver)
        .split(['/', ':'])
        .next()
        .unwrap_or_default();
    UserId::parse(format!("@{user}:{host}")).map_err(err)
}

#[async_trait]
impl ChannelAdapter for MatrixChannel {
    fn id(&self) -> ChannelId {
        MATRIX_CHANNEL.into()
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::plain();
        caps.threads = true;
        caps.edits = true;
        caps.reactions = true;
        caps.markdown = true;
        caps.typing = true;
        caps.max_len = Some(30_000);
        caps
    }

    fn user_id(&self) -> Option<String> {
        self.client.get()?.user_id().map(ToString::to_string)
    }

    fn is_ready(&self) -> bool {
        self.synced.load(Ordering::Acquire)
    }

    async fn connect(&self) -> Result<()> {
        if self.client.get().is_some() {
            return Ok(());
        }
        let user = parse_user(&self.config.user, &self.config.homeserver)?;
        // At most one recovery: a stale store is moved aside and we start over once.
        for attempt in 0..2 {
            match self.try_connect(&user).await? {
                Some(client) => {
                    self.client
                        .set(client)
                        .map_err(|_| err("connect() called concurrently"))?;
                    return Ok(());
                }
                None if attempt == 0 => self.move_stale_store()?,
                None => break,
            }
        }
        Err(err("could not set up a usable matrix device"))
    }

    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()> {
        let client = self.client()?.clone();
        let cfg = Arc::clone(&self.config);
        let settings =
            SyncSettings::default().timeout(Duration::from_secs(cfg.sync_timeout_secs.max(1)));

        // Invites are handled from the very first sync, so pending invites get answered.
        let invite_cfg = Arc::clone(&cfg);
        client.add_event_handler(move |ev: StrippedRoomMemberEvent, room: Room| {
            let cfg = Arc::clone(&invite_cfg);
            async move { on_invite(ev, room, &cfg).await }
        });

        // Messages sent before this point are never handled, even if a sync delivers them
        // again (e.g. Synapse serving a cached initial sync after a quick restart).
        let started = MilliSecondsSinceUnixEpoch::now();

        // Initial sync: rebuild room state in memory. Its timeline is deliberately not handled.
        // Retried with backoff: the homeserver may be briefly unavailable at startup.
        let mut backoff = Duration::from_secs(1);
        loop {
            let result = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                r = client.sync_once(settings.clone()) => r,
            };
            match result {
                Ok(_) => break,
                Err(e) if is_fatal(&e) => return Err(err(format!("initial sync: {e}"))),
                Err(e) => {
                    tracing::warn!(error = %e, retry_in = ?backoff, "matrix initial sync failed");
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
        tracing::info!(
            rooms = client.joined_rooms().len(),
            "matrix initial sync done"
        );
        self.synced.store(true, Ordering::Release);

        let msg_tx = tx.clone();
        client.add_event_handler(
            move |ev: OriginalSyncRoomMessageEvent, room: Room, raw: RawEvent| {
                let tx = msg_tx.clone();
                async move {
                    if ev.sender == room.own_user_id() {
                        return;
                    }
                    if ev.origin_server_ts < started {
                        tracing::debug!(event = %ev.event_id, "skipping message from before start");
                        return;
                    }
                    let extras = convert::Extras::from_raw(&raw);
                    let Some(env) = convert::envelope(&ev, extras, &room).await else {
                        return;
                    };
                    if tx.send(env).await.is_err() {
                        tracing::debug!("runtime gone; dropping matrix message");
                    }
                }
            },
        );
        // Reactions (used to approve requests).
        let reaction_tx = tx.clone();
        client.add_event_handler(move |ev: OriginalSyncReactionEvent, room: Room| {
            let tx = reaction_tx.clone();
            async move {
                if ev.sender == room.own_user_id() || ev.origin_server_ts < started {
                    return;
                }
                let display_name = match room.get_member_no_sync(&ev.sender).await {
                    Ok(Some(member)) => member.display_name().map(ToOwned::to_owned),
                    _ => None,
                };
                let sender = agent_core::Sender {
                    id: ev.sender.to_string(),
                    display_name,
                    is_bot: false,
                };
                let annotation = &ev.content.relates_to;
                let env = Envelope::new(
                    ev.event_id.to_string(),
                    MATRIX_CHANNEL,
                    room.room_id().to_string(),
                    sender,
                    agent_core::Content::text(annotation.key.clone()),
                )
                .direct(convert::is_direct(&room).await)
                .with_reaction(annotation.event_id.to_string(), annotation.key.clone());
                let _ = tx.send(env).await;
            }
        });
        client.add_event_handler(
            |ev: OriginalSyncRoomEncryptedEvent, room: Room| async move {
                // Only reached when decryption failed (decrypted events arrive as messages).
                tracing::warn!(
                    room = %room.room_id(),
                    event = %ev.event_id,
                    sender = %ev.sender,
                    "unable to decrypt message; the sender has not shared keys with this device"
                );
            },
        );

        // Sync loop with backoff on errors.
        let mut backoff = Duration::from_secs(1);
        loop {
            let result = tokio::select! {
                () = shutdown.cancelled() => break,
                r = client.sync_once(settings.clone()) => r,
            };
            match result {
                Ok(_) => {
                    backoff = Duration::from_secs(1);
                    self.synced.store(true, Ordering::Release);
                }
                Err(e) => {
                    self.synced.store(false, Ordering::Release);
                    if is_fatal(&e) {
                        return Err(err(format!("sync: {e}")));
                    }
                    tracing::warn!(error = %e, retry_in = ?backoff, "matrix sync failed");
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
        self.synced.store(false, Ordering::Release);
        Ok(())
    }

    async fn send(&self, out: Outgoing) -> Result<MessageId> {
        let room = self.room(&out.conversation)?;
        let direct = convert::is_direct(&room).await;
        let mut content = self.content_for(&out);
        content.relates_to = convert::relation_for(&out, direct)?;
        if !out.mentions.is_empty() {
            let users = out
                .mentions
                .iter()
                .map(|u| UserId::parse(u).map_err(err))
                .collect::<Result<Vec<_>>>()?;
            content.mentions = Some(Mentions::with_user_ids(users));
        }
        let json = convert::content_json(&content, out.content.payload.as_ref())?;
        let response = room.send_raw("m.room.message", json).await.map_err(err)?;
        Ok(MessageId(response.response.event_id.to_string()))
    }

    async fn edit(&self, id: &MessageId, out: Outgoing) -> Result<()> {
        let room = self.room(&out.conversation)?;
        let event_id = EventId::parse(id.as_str()).map_err(err)?;
        let content = self
            .content_for(&out)
            .make_replacement(ReplacementMetadata::new(event_id, None));
        let json = convert::content_json(&content, None)?;
        room.send_raw("m.room.message", json).await.map_err(err)?;
        Ok(())
    }

    async fn fetch_attachment(
        &self,
        attachment: &agent_core::Attachment,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
        use matrix_sdk::ruma::events::room::MediaSource;
        if attachment.size.is_some_and(|s| s > max_bytes) {
            return Err(err("attachment too large"));
        }
        let source: MediaSource = serde_json::from_value(attachment.source.clone()).map_err(err)?;
        // Encrypted media is decrypted by the SDK; no cache (nothing is kept).
        let data = self
            .client()?
            .media()
            .get_media_content(
                &MediaRequestParameters {
                    source,
                    format: MediaFormat::File,
                },
                false,
            )
            .await
            .map_err(err)?;
        if data.len() as u64 > max_bytes {
            return Err(err("attachment too large"));
        }
        Ok(data)
    }

    async fn publish_card(&self, card: &serde_json::Value) -> Result<()> {
        let Some(alias) = self.config.registry_room.clone() else {
            return Ok(());
        };
        let client = self.client()?;
        let room = self.join_registry(client, &alias).await?;
        let own = client
            .user_id()
            .ok_or_else(|| err("not logged in"))?
            .to_string();
        let mut card = card.clone();
        if let Some(obj) = card.as_object_mut() {
            obj.insert("user_id".into(), own.clone().into());
        }
        room.send_state_event_raw(CARD_EVENT, &own, card)
            .await
            .map_err(err)?;
        tracing::info!(room = %room.room_id(), "agent card published");
        Ok(())
    }

    async fn peers(&self) -> Result<Vec<PeerAgent>> {
        let Some(room_id) = self.registry.get() else {
            return Ok(Vec::new());
        };
        let client = self.client()?;
        let Some(room) = client.get_room(room_id) else {
            return Ok(Vec::new());
        };
        let own = room.own_user_id().to_owned();
        let events = room
            .get_state_events(StateEventType::from(CARD_EVENT))
            .await
            .map_err(err)?;
        let mut peers = Vec::new();
        for raw in events {
            let RawAnySyncOrStrippedState::Sync(raw) = raw else {
                continue;
            };
            let Ok(event) = raw.deserialize_as_unchecked::<CardEvent>() else {
                continue;
            };
            // The state key is the owner (Matrix only lets users set `@user` keys of their own).
            if event.state_key != event.sender || event.sender == own {
                continue;
            }
            let Ok(user) = UserId::parse(&event.sender) else {
                continue;
            };
            let joined = matches!(
                room.get_member_no_sync(&user).await,
                Ok(Some(m)) if *m.membership() == MembershipState::Join
            );
            let Ok(card) = serde_json::from_value::<AgentCard>(event.content) else {
                continue; // empty content = card withdrawn
            };
            if joined {
                peers.push(PeerAgent {
                    channel: MATRIX_CHANNEL.into(),
                    user_id: event.sender,
                    card,
                });
            }
        }
        Ok(peers)
    }

    async fn direct_conversation(&self, user_id: &str) -> Result<ConversationId> {
        let client = self.client()?;
        let user = UserId::parse(user_id).map_err(err)?;
        let _guard = self.dm_lock.lock().await;
        if let Some(room) = client
            .get_dm_rooms(&user)
            .find(|r| r.state() == matrix_sdk::RoomState::Joined)
        {
            return Ok(room.room_id().to_string().into());
        }
        let room = client.create_dm(&user).await.map_err(err)?;
        tracing::info!(room = %room.room_id(), peer = %user, "created DM with peer agent");
        // Encrypted messages only reach members whose devices we know: wait for the join.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(Some(m)) = room.get_member(&user).await
                && *m.membership() == MembershipState::Join
            {
                break;
            }
            if tokio::time::Instant::now() > deadline {
                return Err(err(format!(
                    "{user} did not join the DM (invite_allowlist?)"
                )));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(room.room_id().to_string().into())
    }

    async fn typing(&self, conversation: &ConversationId, on: bool) -> Result<()> {
        self.room(conversation)?
            .typing_notice(on)
            .await
            .map_err(err)
    }
}

async fn on_invite(ev: StrippedRoomMemberEvent, room: Room, cfg: &MatrixConfig) {
    if ev.state_key != room.own_user_id() || ev.content.membership != MembershipState::Invite {
        return;
    }
    let inviter = ev.sender.to_string();
    let room_id = room.room_id().to_owned();
    if !cfg.invite_allowed(&inviter) {
        tracing::info!(room = %room_id, inviter, "invite rejected (not in invite_allowlist)");
        if let Err(e) = room.leave().await {
            tracing::warn!(room = %room_id, error = %e, "failed to reject invite");
        }
        return;
    }
    // Joining right after an invite can race the homeserver; retry with backoff.
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(1);
        for attempt in 1..=6 {
            match room.join().await {
                Ok(()) => {
                    tracing::info!(room = %room_id, inviter, "joined room");
                    return;
                }
                Err(e) => {
                    tracing::warn!(room = %room_id, attempt, error = %e, "join failed; retrying");
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
            }
        }
        tracing::error!(room = %room_id, "giving up joining room");
    });
}
