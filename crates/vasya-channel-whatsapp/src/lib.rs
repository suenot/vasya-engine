//! WhatsApp behind the provider-neutral `ChannelProvider` trait.
//!
//! Two kinds of account exist today:
//! * **import**: chats loaded from WhatsApp's "Export chat" files, read only;
//! * **cloud**: one official Cloud API number. Incoming messages arrive on a
//!   signed webhook, outgoing text goes through the Graph API. WhatsApp only
//!   allows free-form text within 24 hours of the contact's last message;
//!   outside that window `send` refuses with an explanation.
//!
//! A chat is one contact (imports: one export file). Accounts, with their
//! secrets and messages, live in an [`AccountStore`] the server encrypts.

mod cloud;
mod model;
mod parse;
pub mod bridge;

pub use bridge::{HttpBridge, IngestMessage, Pairing, PersonalBridge};
pub use cloud::{parse_webhook, verify_signature, CloudApi, GraphApi, Inbound};
pub use model::{
    AccountKind, AccountStore, CloudConfig, MemoryStore, StoredChat, StoredMessage, WaAccount,
};
pub use parse::{parse_export, title_from_filename, DateOrder, ParsedChat, ParsedMessage};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::sync::{Arc, RwLock};
use vasya_channel::{
    AccountId, Caller, Capabilities, ChannelEvent, ChannelProvider, Chat, ChatId, Message,
    MessageId, Outgoing, Page, ProviderError, ProviderId,
};

pub const MAX_IMPORT_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHATS: usize = 5000;
const MAX_MESSAGES_PER_CHAT: usize = 200_000;
pub(crate) const MAX_TEXT: usize = 64 * 1024;
/// Free-form messages are allowed this long after the contact's last message.
pub const WINDOW_SECS: i64 = 24 * 3600;

/// Opaque storage key of a user: the real user id never reaches the disk layout.
pub fn owner_key(user: &str) -> String {
    hex(&Sha256::digest(user.as_bytes())[..16])
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn stable_id(chat: &str, m: &ParsedMessage, occurrence: usize) -> String {
    let mut h = Sha256::new();
    for part in [chat, &m.ts.to_string(), m.sender.as_deref().unwrap_or(""), &m.text] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    h.update(occurrence.to_string().as_bytes());
    format!("wa-{}", hex(&h.finalize()[..12]))
}
fn chat_key(title: &str) -> String {
    let slug: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug.chars().take(40).collect();
    format!("{}-{}", if slug.is_empty() { "chat" } else { &slug }, hex(&Sha256::digest(title.to_lowercase().as_bytes())[..4]))
}
fn invalid(msg: &str) -> ProviderError {
    ProviderError::InvalidInput(msg.into())
}
fn store_err(_: String) -> ProviderError {
    ProviderError::Other("WhatsApp account storage failed".into())
}
fn clip(s: &str) -> String {
    s.chars().take(MAX_TEXT).collect()
}

/// Store one received (or own-device) message and tell the notifier. Returns true when it was new.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_incoming(
    store: &Arc<dyn AccountStore>,
    lock: &Arc<tokio::sync::Mutex<()>>,
    notifier: &Arc<RwLock<Option<Notifier>>>,
    owner: &str,
    account: &str,
    chat_id: &str,
    title: Option<&str>,
    msg: StoredMessage,
) -> bool {
    let _g = lock.lock().await;
    let Ok(Some(mut acct)) = store.load(owner, account) else {
        return false;
    };
    if !acct.chats.contains_key(chat_id) && acct.chats.len() >= MAX_CHATS {
        return false;
    }
    let chat = acct.chats.entry(chat_id.to_string()).or_default();
    if let Some(t) = title {
        chat.title = t.to_string();
    } else if chat.title.is_empty() {
        chat.title = chat_id.to_string();
    }
    if chat.messages.iter().any(|x| x.id == msg.id) || chat.messages.len() >= MAX_MESSAGES_PER_CHAT {
        return false;
    }
    if let (Some(name), Some(id)) = (&msg.sender, &msg.sender_id) {
        // Earlier messages of the same author (stored before their id was known) learn it now.
        for old in chat.messages.iter_mut().filter(|x| x.sender_id.is_none() && x.sender.as_ref() == Some(name)) {
            old.sender_id = Some(id.clone());
        }
    }
    chat.messages.push(msg.clone());
    chat.messages.sort_by_key(|x| x.ts);
    if store.save(owner, account, &acct).is_err() {
        return false;
    }
    drop(_g);
    // Our own messages are announced too (sent from the phone or from here): the chat list moves them to the top.
    if let Some(n) = notifier.read().unwrap().as_ref() {
        n(ChannelEvent {
            account_id: AccountId(account.to_string()),
            chat_id: Some(ChatId(chat_id.to_string())),
            kind: "message".into(),
            payload: serde_json::json!({ "id": msg.id, "text": msg.text, "timestamp": msg.ts, "sender": msg.sender, "sender_id": msg.sender_id, "media": msg.media, "outgoing": msg.outgoing }),
        });
    }
    true
}

/// An account as shown to its owner (never a secret).
#[derive(Clone, Debug, serde::Serialize)]
pub struct AccountInfo {
    pub account_id: String,
    pub label: String,
    pub kind: &'static str,
    pub chats: usize,
    /// Path (after `/api/v1/`) to give Meta as the webhook callback, cloud accounts only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_path: Option<String>,
}
#[derive(Clone, Debug, serde::Serialize)]
pub struct ImportReport {
    pub chat_id: String,
    pub title: String,
    pub parsed: usize,
    pub added: usize,
    pub skipped_lines: usize,
}
pub struct ImportRequest {
    pub text: String,
    pub title: String,
    pub order: DateOrder,
    pub utc_offset_minutes: i32,
}

pub type Notifier = Arc<dyn Fn(ChannelEvent) + Send + Sync>;
type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct WhatsAppProvider {
    store: Arc<dyn AccountStore>,
    cloud: Arc<dyn CloudApi>,
    /// Serializes read-modify-write of account files (webhook vs. sends vs. imports).
    write_lock: Arc<tokio::sync::Mutex<()>>,
    notifier: Arc<RwLock<Option<Notifier>>>,
    clock: Clock,
    bridge: RwLock<Option<Arc<dyn PersonalBridge>>>,
}

impl WhatsAppProvider {
    pub fn new(store: Arc<dyn AccountStore>, cloud: Arc<dyn CloudApi>) -> Self {
        Self {
            store,
            cloud,
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
            notifier: Arc::new(RwLock::new(None)),
            bridge: RwLock::new(None),
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
            }),
        }
    }
    /// Connect the optional personal-account sidecar. Without it personal accounts are refused.
    pub fn set_personal_bridge(&self, bridge: Arc<dyn PersonalBridge>) {
        *self.bridge.write().unwrap() = Some(bridge);
    }
    fn bridge(&self) -> Result<Arc<dyn PersonalBridge>, ProviderError> {
        self.bridge.read().unwrap().clone().ok_or_else(|| {
            ProviderError::Unsupported("personal WhatsApp accounts need the whatsapp-personal sidecar; it is not configured on this server".into())
        })
    }
    fn session(owner: &str, account: &str) -> String {
        format!("{owner}/{account}")
    }
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }
    /// Called with every message that arrives on a webhook.
    pub fn set_notifier(&self, n: Notifier) {
        *self.notifier.write().unwrap() = Some(n);
    }
    fn now(&self) -> i64 {
        (self.clock)()
    }
    fn notify(&self, e: ChannelEvent) {
        if let Some(n) = self.notifier.read().unwrap().as_ref() {
            n(e);
        }
    }
    fn load(&self, owner: &str, id: &str) -> Result<WaAccount, ProviderError> {
        uuid::Uuid::parse_str(id).map_err(|_| ProviderError::NotFound("WhatsApp account not found".into()))?;
        self.store
            .load(owner, id)
            .map_err(store_err)?
            .ok_or_else(|| ProviderError::NotFound("WhatsApp account not found".into()))
    }
    fn info(&self, id: &str, owner: &str, a: &WaAccount) -> AccountInfo {
        AccountInfo {
            account_id: id.to_string(),
            label: a.label.clone(),
            kind: a.kind.name(),
            chats: a.chats.len(),
            webhook_path: matches!(a.kind, AccountKind::Cloud(_))
                .then(|| format!("whatsapp/webhook/{owner}/{id}")),
        }
    }

    pub async fn add_import_account(
        &self,
        user: &str,
        label: &str,
        me: Option<String>,
    ) -> Result<AccountInfo, ProviderError> {
        let label = label.trim();
        if label.is_empty() || label.len() > 100 || label.chars().any(char::is_control) {
            return Err(invalid("invalid account label"));
        }
        let owner = owner_key(user);
        let id = uuid::Uuid::new_v4().to_string();
        let acct = WaAccount {
            label: label.into(),
            me: me.map(|m| m.trim().to_string()).filter(|m| !m.is_empty()),
            kind: AccountKind::Import,
            chats: Default::default(),
        };
        let _g = self.write_lock.lock().await;
        self.store.save(&owner, &id, &acct).map_err(store_err)?;
        Ok(self.info(&id, &owner, &acct))
    }

    pub async fn add_cloud_account(
        &self,
        user: &str,
        label: &str,
        cfg: CloudConfig,
    ) -> Result<AccountInfo, ProviderError> {
        let label = label.trim();
        let ok = |s: &str, max: usize| !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control);
        if !ok(label, 100)
            || !ok(&cfg.phone_number_id, 40)
            || !cfg.phone_number_id.bytes().all(|b| b.is_ascii_digit())
            || !ok(&cfg.access_token, 1024)
            || !ok(&cfg.app_secret, 256)
            || !ok(&cfg.verify_token, 256)
            || !ok(&cfg.api_version, 16)
            || !cfg.api_version.starts_with('v')
            || !cfg.api_version[1..].bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return Err(invalid("invalid Cloud API settings"));
        }
        self.cloud.verify(&cfg).await.map_err(ProviderError::InvalidInput)?;
        let owner = owner_key(user);
        let id = uuid::Uuid::new_v4().to_string();
        let acct = WaAccount {
            label: label.into(),
            me: None,
            kind: AccountKind::Cloud(cfg),
            chats: Default::default(),
        };
        let _g = self.write_lock.lock().await;
        self.store.save(&owner, &id, &acct).map_err(store_err)?;
        Ok(self.info(&id, &owner, &acct))
    }

    pub fn accounts(&self, user: &str) -> Result<Vec<AccountInfo>, ProviderError> {
        let owner = owner_key(user);
        let mut out = Vec::new();
        for id in self.store.list(&owner).map_err(store_err)? {
            if let Some(a) = self.store.load(&owner, &id).map_err(store_err)? {
                out.push(self.info(&id, &owner, &a));
            }
        }
        out.sort_by(|a, b| a.label.cmp(&b.label).then(a.account_id.cmp(&b.account_id)));
        Ok(out)
    }

    pub async fn remove(&self, user: &str, id: &str) -> Result<(), ProviderError> {
        uuid::Uuid::parse_str(id).map_err(|_| ProviderError::NotFound("WhatsApp account not found".into()))?;
        let owner = owner_key(user);
        if matches!(self.store.load(&owner, id).map_err(store_err)?, Some(WaAccount { kind: AccountKind::Personal, .. })) {
            if let Ok(bridge) = self.bridge() {
                let _ = bridge.remove(&Self::session(&owner, id)).await;
            }
        }
        let _g = self.write_lock.lock().await;
        match self.store.delete(&owner, id).map_err(store_err)? {
            true => Ok(()),
            false => Err(ProviderError::NotFound("WhatsApp account not found".into())),
        }
    }

    /// Link a personal account through the sidecar. `accept_tos_risk` must be true: the
    /// unofficial client breaks WhatsApp's terms and the number can be banned.
    pub async fn add_personal_account(
        &self,
        user: &str,
        label: &str,
        accept_tos_risk: bool,
    ) -> Result<AccountInfo, ProviderError> {
        if !accept_tos_risk {
            return Err(invalid("linking a personal account breaks WhatsApp's terms of service and the number can be banned; set accept_tos_risk to true to continue"));
        }
        let bridge = self.bridge()?;
        let label = label.trim();
        if label.is_empty() || label.len() > 100 || label.chars().any(char::is_control) {
            return Err(invalid("invalid account label"));
        }
        let owner = owner_key(user);
        let id = uuid::Uuid::new_v4().to_string();
        let acct = WaAccount { label: label.into(), me: None, kind: AccountKind::Personal, chats: Default::default() };
        let _g = self.write_lock.lock().await;
        self.store.save(&owner, &id, &acct).map_err(store_err)?;
        if let Err(e) = bridge.start(&Self::session(&owner, &id)).await {
            let _ = self.store.delete(&owner, &id);
            return Err(ProviderError::Other(e));
        }
        Ok(self.info(&id, &owner, &acct))
    }

    /// Pairing state (and the QR text while waiting) of a personal account.
    pub async fn pairing(&self, user: &str, account: &str) -> Result<Pairing, ProviderError> {
        let owner = owner_key(user);
        let a = self.load(&owner, account)?;
        if !matches!(a.kind, AccountKind::Personal) {
            return Err(invalid("only personal accounts pair with a QR code"));
        }
        let bridge = self.bridge()?;
        let session = Self::session(&owner, account);
        bridge.start(&session).await.map_err(ProviderError::Other)?;
        bridge.state(&session).await.map_err(ProviderError::Other)
    }

    /// Restart the sidecar session of every personal account (call once at boot; best effort).
    pub async fn start_personal_sessions(&self) {
        let Ok(bridge) = self.bridge() else { return };
        let Ok(owners) = self.store.owners() else { return };
        for owner in owners {
            let Ok(ids) = self.store.list(&owner) else { continue };
            for id in ids {
                if matches!(self.store.load(&owner, &id), Ok(Some(WaAccount { kind: AccountKind::Personal, .. }))) {
                    let _ = bridge.start(&Self::session(&owner, &id)).await;
                }
            }
        }
    }

    /// The saved attachment of one message of a personal account (bytes and mime type).
    pub async fn personal_media(&self, user: &str, account: &str, message_id: &str) -> Result<(Vec<u8>, String), ProviderError> {
        let owner = owner_key(user);
        let a = self.load(&owner, account)?;
        if !matches!(a.kind, AccountKind::Personal) {
            return Err(ProviderError::NotFound("WhatsApp account not found".into()));
        }
        // Only ids this account really has an attachment for reach the sidecar.
        let known = a.chats.values().flat_map(|c| c.messages.iter()).any(|m| m.id == message_id && m.media.is_some());
        if !known {
            return Err(ProviderError::NotFound("attachment not found".into()));
        }
        let bridge = self.bridge()?;
        bridge
            .media(&Self::session(&owner, account), message_id)
            .await
            .map_err(ProviderError::NotFound)
    }

    /// Send a file to a chat of a personal account (the sidecar uploads it to WhatsApp).
    pub async fn personal_send_media(&self, user: &str, account: &str, chat: &str, bytes: Vec<u8>, mime: &str, name: Option<&str>, caption: Option<&str>) -> Result<Message, ProviderError> {
        const MAX_SEND_BYTES: usize = 40 * 1024 * 1024;
        if bytes.is_empty() || bytes.len() > MAX_SEND_BYTES {
            return Err(invalid("a file must be 1 byte to 40 MB"));
        }
        let owner = owner_key(user);
        let a = self.load(&owner, account)?;
        if !matches!(a.kind, AccountKind::Personal) {
            return Err(ProviderError::Unsupported("files can only be sent from a linked personal WhatsApp number".into()));
        }
        let to = bridge::jid_of(chat);
        if to.len() > 128 || to.chars().any(char::is_control) {
            return Err(invalid("invalid chat id"));
        }
        let caption = caption.map(str::trim).filter(|c| !c.is_empty()).map(clip);
        let size = bytes.len() as u64;
        let bridge = self.bridge()?;
        let (id, kind) = bridge
            .send_media(&Self::session(&owner, account), &to, bytes, mime, name, caption.as_deref())
            .await
            .map_err(ProviderError::Other)?;
        let media = vasya_channel::MediaRef { kind, mime: Some(mime.to_string()), name: name.map(str::to_string), size: Some(size) };
        let msg = StoredMessage { id, ts: self.now(), sender: None, outgoing: true, text: Some(caption.unwrap_or_default()), media: Some(media), sender_id: None };
        let out = to_message(chat, &msg);
        record_incoming(&self.store, &self.write_lock, &self.notifier, &owner, account, chat, None, msg).await;
        Ok(out)
    }

    /// Replace the text of one of our own messages of a personal account (WhatsApp allows it for 15 minutes).
    pub async fn personal_edit(&self, user: &str, account: &str, chat: &str, message_id: &str, text: &str) -> Result<Message, ProviderError> {
        const EDIT_WINDOW_SECS: i64 = 15 * 60;
        let text = text.trim();
        if text.is_empty() || text.len() > 4096 {
            return Err(invalid("a message must be 1 to 4096 characters"));
        }
        let owner = owner_key(user);
        let a = self.load(&owner, account)?;
        if !matches!(a.kind, AccountKind::Personal) {
            return Err(ProviderError::Unsupported("messages can only be edited from a linked personal WhatsApp number".into()));
        }
        let old = a
            .chats
            .get(chat)
            .and_then(|c| c.messages.iter().find(|m| m.id == message_id))
            .ok_or_else(|| ProviderError::NotFound("message not found".into()))?;
        if !old.outgoing {
            return Err(ProviderError::Unsupported("only your own messages can be edited".into()));
        }
        if old.media.is_some() {
            return Err(invalid("a sent file cannot be edited"));
        }
        if self.now() - old.ts > EDIT_WINDOW_SECS {
            return Err(invalid("WhatsApp lets you edit a message only within 15 minutes of sending it"));
        }
        let to = bridge::jid_of(chat);
        if to.len() > 128 || to.chars().any(char::is_control) {
            return Err(invalid("invalid chat id"));
        }
        let bridge = self.bridge()?;
        bridge
            .edit(&Self::session(&owner, account), &to, message_id, text)
            .await
            .map_err(ProviderError::Other)?;
        let text = clip(text);
        let _g = self.write_lock.lock().await;
        let mut acct = self.load(&owner, account)?;
        let stored = acct
            .chats
            .get_mut(chat)
            .and_then(|c| c.messages.iter_mut().find(|m| m.id == message_id))
            .ok_or_else(|| ProviderError::NotFound("message not found".into()))?;
        stored.text = Some(text);
        let out = to_message(chat, stored);
        self.store.save(&owner, account, &acct).map_err(|e| ProviderError::Other(e.to_string()))?;
        Ok(out)
    }

    /// Delete messages of a personal account. Our own messages are revoked for everyone in the chat;
    /// a message from someone else cannot be revoked by us, so it is only removed from this account's
    /// history here (the phone keeps it). Returns how many messages are gone.
    pub async fn personal_delete(&self, user: &str, account: &str, chat: &str, message_ids: &[String]) -> Result<usize, ProviderError> {
        if message_ids.is_empty() || message_ids.len() > 100 {
            return Err(invalid("provide between 1 and 100 message ids"));
        }
        let owner = owner_key(user);
        let a = self.load(&owner, account)?;
        if !matches!(a.kind, AccountKind::Personal) {
            return Err(ProviderError::Unsupported("messages can only be deleted from a linked personal WhatsApp number".into()));
        }
        let to = bridge::jid_of(chat);
        if to.len() > 128 || to.chars().any(char::is_control) {
            return Err(invalid("invalid chat id"));
        }
        let stored = a.chats.get(chat).ok_or_else(|| ProviderError::NotFound("chat not found".into()))?;
        let mut targets: Vec<(&str, bool)> = Vec::new();
        for id in message_ids {
            let m = stored.messages.iter().find(|m| &m.id == id).ok_or_else(|| ProviderError::NotFound("message not found".into()))?;
            targets.push((m.id.as_str(), m.outgoing));
        }
        let mut done: Vec<String> = Vec::new();
        let mut failure = None;
        for (id, outgoing) in targets {
            if outgoing {
                if let Err(e) = self.bridge()?.revoke(&Self::session(&owner, account), &to, id).await {
                    failure = Some(ProviderError::Other(e));
                    break;
                }
            }
            done.push(id.to_string());
        }
        // Forget what really went through, even when a later one failed.
        if !done.is_empty() {
            let _g = self.write_lock.lock().await;
            let mut acct = self.load(&owner, account)?;
            if let Some(c) = acct.chats.get_mut(chat) {
                c.messages.retain(|m| !done.contains(&m.id));
            }
            self.store.save(&owner, account, &acct).map_err(|e| ProviderError::Other(e.to_string()))?;
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(done.len()),
        }
    }

    /// The profile picture of a chat or of a sender in one of this account's chats.
    pub async fn personal_avatar(&self, user: &str, account: &str, jid: &str) -> Result<(Vec<u8>, String), ProviderError> {
        let owner = owner_key(user);
        let a = self.load(&owner, account)?;
        if !matches!(a.kind, AccountKind::Personal) {
            return Err(ProviderError::NotFound("WhatsApp account not found".into()));
        }
        // Only JIDs this account already knows (a chat, or a sender inside one) reach the sidecar.
        let known = jid == "me"
            || a.chats.contains_key(jid)
            || a.chats.values().flat_map(|c| c.messages.iter()).any(|m| m.sender.as_deref() == Some(jid) || m.sender_id.as_deref() == Some(jid));
        if !known {
            return Err(ProviderError::NotFound("picture not found".into()));
        }
        let bridge = self.bridge()?;
        bridge
            .avatar(&Self::session(&owner, account), jid)
            .await
            .map_err(ProviderError::NotFound)
    }

    /// A message pushed by the sidecar (the server checks its bearer token first).
    pub async fn personal_ingest(&self, owner: &str, account: &str, m: IngestMessage) -> Result<(), ProviderError> {
        let a = self.load(owner, account)?;
        if !matches!(a.kind, AccountKind::Personal) {
            return Err(ProviderError::NotFound("WhatsApp account not found".into()));
        }
        if let (true, Some(phones)) = (m.rename, &m.phones) {
            return self.apply_phone_titles(owner, account, phones).await;
        }
        if m.id.is_empty() || m.id.len() > 128 || m.chat.is_empty() || m.chat.len() > 128 || m.chat.chars().any(char::is_control) {
            return Err(invalid("invalid message"));
        }
        if let (true, Some(n)) = (m.rename, m.unread) {
            self.adjust_unread(owner, account, &m.chat, |u| *u = if n == 0 { 0 } else { (*u).max(n) }).await?;
            return Ok(());
        }
        if m.rename && m.title.is_none() && m.sender_id.is_some() {
            // "The only other member of this two-person group is this JID": messages stored with just a
            // name learn the id when exactly one such name is in the chat.
            let _g = self.write_lock.lock().await;
            let mut acct = self.load(owner, account)?;
            if let Some(chat) = acct.chats.get_mut(&m.chat) {
                let names: std::collections::HashSet<&String> = chat.messages.iter().filter(|x| !x.outgoing && x.sender_id.is_none()).filter_map(|x| x.sender.as_ref()).collect();
                if names.len() == 1 {
                    let id = m.sender_id.clone().unwrap_or_default();
                    for x in chat.messages.iter_mut().filter(|x| !x.outgoing && x.sender_id.is_none() && x.sender.is_some()) {
                        x.sender_id = Some(id.clone());
                    }
                    self.store.save(owner, account, &acct).map_err(store_err)?;
                }
            }
            return Ok(());
        }
        if m.rename {
            // A title with no message (group subjects). Unknown chats are left alone: no empty chats are made.
            let Some(title) = m.title.as_deref().map(str::trim).filter(|t| !t.is_empty() && t.chars().count() <= 120 && !t.chars().any(char::is_control)) else {
                return Err(invalid("invalid chat title"));
            };
            let _g = self.write_lock.lock().await;
            let mut acct = self.load(owner, account)?;
            if let Some(chat) = acct.chats.get_mut(&m.chat) {
                if chat.title != title {
                    chat.title = title.to_string();
                    self.store.save(owner, account, &acct).map_err(store_err)?;
                }
            }
            return Ok(());
        }
        let msg = StoredMessage {
            id: m.id,
            ts: if m.ts > 0 { m.ts } else { self.now() },
            sender: m.sender,
            outgoing: m.outgoing,
            text: Some(clip(&m.text)),
            media: m.media,
            sender_id: m.sender_id,
        };
        let (live, outgoing, chat) = (m.ts <= 0, m.outgoing, m.chat.clone());
        let stored = record_incoming(&self.store, &self.write_lock, &self.notifier, owner, account, &m.chat, m.title.as_deref(), msg).await;
        if stored && live {
            // Live only: history rows must not bring back what was read long ago. Answering reads the chat.
            self.adjust_unread(owner, account, &chat, |u| if outgoing { *u = 0 } else { *u = u.saturating_add(1) }).await?;
        }
        Ok(())
    }

    /// Phone numbers of chats keyed by a hidden id: a chat whose title is still no name gets "+<digits>".
    /// Unknown chats are left alone (no empty chats are made); the account is written once, only on a change.
    async fn apply_phone_titles(&self, owner: &str, account: &str, phones: &std::collections::BTreeMap<String, String>) -> Result<(), ProviderError> {
        if phones.len() > bridge::MAX_PHONES_PER_PUSH {
            return Err(invalid("too many phone titles"));
        }
        let _g = self.write_lock.lock().await;
        let mut acct = self.load(owner, account)?;
        let mut changed = 0usize;
        for (chat_id, title) in phones {
            if !bridge::is_phone_title(title) {
                continue;
            }
            if let Some(chat) = acct.chats.get_mut(chat_id) {
                if chat.phone.as_deref() != Some(title.as_str()) {
                    chat.phone = Some(title.clone());
                    changed += 1;
                }
                if chat.title != *title && bridge::is_placeholder_title(&chat.title, chat_id) {
                    chat.title = title.clone();
                    changed += 1;
                }
            }
        }
        if changed > 0 {
            self.store.save(owner, account, &acct).map_err(store_err)?;
        }
        Ok(())
    }

    async fn adjust_unread(&self, owner: &str, account: &str, chat: &str, f: impl FnOnce(&mut u32)) -> Result<(), ProviderError> {
        let _g = self.write_lock.lock().await;
        let mut acct = self.load(owner, account)?;
        if let Some(c) = acct.chats.get_mut(chat) {
            let before = c.unread;
            f(&mut c.unread);
            if c.unread != before {
                self.store.save(owner, account, &acct).map_err(store_err)?;
            }
        }
        Ok(())
    }

    /// Unread incoming messages per chat of a personal account (chats with none are left out).
    pub async fn personal_unread(&self, user: &str, account: &str) -> Result<std::collections::BTreeMap<String, u32>, ProviderError> {
        let a = self.load(&owner_key(user), account)?;
        Ok(a.chats.iter().filter(|(_, c)| c.unread > 0).map(|(k, c)| (k.clone(), c.unread)).collect())
    }

    /// The owner opened the chat: its unread counter goes to zero (no read receipt is sent to WhatsApp).
    pub async fn personal_mark_read(&self, user: &str, account: &str, chat: &str) -> Result<(), ProviderError> {
        self.adjust_unread(&owner_key(user), account, chat, |u| *u = 0).await
    }

    /// Merge an exported chat into the account. Re-importing the same file
    /// (or an overlapping, newer export) adds only the missing messages.
    pub async fn import_export(
        &self,
        user: &str,
        account: &str,
        req: ImportRequest,
    ) -> Result<ImportReport, ProviderError> {
        if req.text.len() > MAX_IMPORT_BYTES {
            return Err(invalid("export file is too large"));
        }
        let title = req.title.trim().to_string();
        if title.is_empty() || title.chars().count() > 120 || title.chars().any(char::is_control) {
            return Err(invalid("invalid chat title"));
        }
        if !(-14 * 60..=14 * 60).contains(&req.utc_offset_minutes) {
            return Err(invalid("invalid UTC offset"));
        }
        let parsed = parse_export(&req.text, req.order, req.utc_offset_minutes);
        if parsed.messages.is_empty() {
            return Err(invalid("no WhatsApp messages found in this file"));
        }
        let owner = owner_key(user);
        let _g = self.write_lock.lock().await;
        let mut acct = self.load(&owner, account)?;
        let key = chat_key(&title);
        if !acct.chats.contains_key(&key) && acct.chats.len() >= MAX_CHATS {
            return Err(invalid("too many chats in this account"));
        }
        let me = acct.me.clone();
        let chat = acct.chats.entry(key.clone()).or_default();
        if chat.title.is_empty() {
            chat.title = title.clone();
        }
        let known: std::collections::HashSet<String> = chat.messages.iter().map(|m| m.id.clone()).collect();
        let mut seen: std::collections::HashMap<(i64, Option<String>, String), usize> = Default::default();
        let mut added = 0;
        for m in &parsed.messages {
            let occ = seen.entry((m.ts, m.sender.clone(), m.text.clone())).or_insert(0);
            let id = stable_id(&key, m, *occ);
            *occ += 1;
            if known.contains(&id) {
                continue;
            }
            if chat.messages.len() >= MAX_MESSAGES_PER_CHAT {
                return Err(invalid("too many messages in this chat"));
            }
            chat.messages.push(StoredMessage {
                id,
                ts: m.ts,
                sender: m.sender.clone(),
                outgoing: m.sender.is_some() && m.sender == me,
                text: Some(clip(&m.text)),
                media: None,
                sender_id: None,
            });
            added += 1;
        }
        chat.messages.sort_by_key(|m| m.ts);
        self.store.save(&owner, account, &acct).map_err(store_err)?;
        Ok(ImportReport {
            chat_id: key,
            title,
            parsed: parsed.messages.len(),
            added,
            skipped_lines: parsed.skipped_lines,
        })
    }

    /// Meta's subscription handshake (GET): returns the challenge to echo.
    pub fn webhook_verify(
        &self,
        owner: &str,
        account: &str,
        mode: &str,
        token: &str,
        challenge: &str,
    ) -> Result<String, ProviderError> {
        let acct = self.load(owner, account)?;
        let AccountKind::Cloud(cfg) = &acct.kind else {
            return Err(ProviderError::NotFound("WhatsApp account not found".into()));
        };
        // Constant-time-ish compare is unnecessary for a one-shot handshake token,
        // but avoid short-circuit on length leaks anyway.
        let same = token.len() == cfg.verify_token.len()
            && token.bytes().zip(cfg.verify_token.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
        if mode != "subscribe" || !same {
            return Err(ProviderError::Forbidden("webhook verification failed".into()));
        }
        Ok(challenge.to_string())
    }

    /// A signed webhook call (POST). Returns how many new messages were stored.
    pub async fn webhook_receive(
        &self,
        owner: &str,
        account: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<usize, ProviderError> {
        let _g = self.write_lock.lock().await;
        let mut acct = self.load(owner, account)?;
        let AccountKind::Cloud(cfg) = acct.kind.clone() else {
            return Err(ProviderError::NotFound("WhatsApp account not found".into()));
        };
        if !verify_signature(&cfg.app_secret, signature, body) {
            return Err(ProviderError::Forbidden("bad webhook signature".into()));
        }
        let inbound = parse_webhook(body, &cfg.phone_number_id).map_err(ProviderError::InvalidInput)?;
        let mut stored = Vec::new();
        for m in inbound {
            if !m.wa_id.bytes().all(|b| b.is_ascii_digit()) || m.wa_id.is_empty() || m.wa_id.len() > 20 {
                continue;
            }
            if !acct.chats.contains_key(&m.wa_id) && acct.chats.len() >= MAX_CHATS {
                continue;
            }
            let chat = acct.chats.entry(m.wa_id.clone()).or_default();
            if let Some(name) = &m.name {
                chat.title = name.clone();
            } else if chat.title.is_empty() {
                chat.title = m.wa_id.clone();
            }
            if chat.messages.iter().any(|x| x.id == m.id) || chat.messages.len() >= MAX_MESSAGES_PER_CHAT {
                continue;
            }
            let msg = StoredMessage {
                id: m.id.clone(),
                ts: if m.ts > 0 { m.ts } else { self.now() },
                sender: Some(m.name.clone().unwrap_or_else(|| m.wa_id.clone())),
                outgoing: false,
                text: Some(clip(&m.text)),
                media: None,
                sender_id: None,
            };
            chat.messages.push(msg.clone());
            chat.messages.sort_by_key(|x| x.ts);
            stored.push((m.wa_id.clone(), msg));
        }
        if !stored.is_empty() {
            self.store.save(owner, account, &acct).map_err(store_err)?;
        }
        let count = stored.len();
        drop(_g);
        for (chat, msg) in stored {
            self.notify(ChannelEvent {
                account_id: AccountId(account.to_string()),
                chat_id: Some(ChatId(chat)),
                kind: "message".into(),
                payload: serde_json::json!({ "id": msg.id, "text": msg.text, "timestamp": msg.ts, "sender": msg.sender, "sender_id": msg.sender_id, "media": msg.media }),
            });
        }
        Ok(count)
    }
}

fn to_message(chat: &str, m: &StoredMessage) -> Message {
    Message {
        id: MessageId(m.id.clone()),
        chat_id: ChatId(chat.to_string()),
        text: m.text.clone(),
        timestamp: m.ts,
        sender: m.sender.clone(),
        outgoing: m.outgoing,
        media: m.media.clone(),
        sender_id: m.sender_id.clone(),
    }
}

#[async_trait]
impl ChannelProvider for WhatsAppProvider {
    fn id(&self) -> ProviderId {
        "whatsapp".into()
    }
    fn capabilities(&self) -> Capabilities {
        // Import accounts are read only; send and live updates need a cloud account.
        Capabilities::HISTORY | Capabilities::SEND | Capabilities::LIVE_UPDATES
    }
    async fn list_accounts(&self, c: &Caller) -> Result<Vec<AccountId>, ProviderError> {
        Ok(self.accounts(&c.user_id)?.into_iter().map(|a| AccountId(a.account_id)).collect())
    }
    async fn list_chats(&self, caller: &Caller, acct: &AccountId, page: Page) -> Result<Vec<Chat>, ProviderError> {
        let a = self.load(&owner_key(&caller.user_id), &acct.0)?;
        let mut chats: Vec<(&String, &StoredChat)> = a.chats.iter().collect();
        // Most recent conversation first.
        chats.sort_by_key(|(_, c)| std::cmp::Reverse(c.messages.last().map_or(0, |m| m.ts)));
        let start = page
            .offset_id
            .as_deref()
            .and_then(|o| chats.iter().position(|(k, _)| k.as_str() == o))
            .map_or(0, |i| i + 1);
        Ok(chats
            .into_iter()
            .skip(start)
            .take(page.limit)
            .map(|(k, c)| Chat {
                id: ChatId(k.clone()),
                title: if c.title.is_empty() { k.clone() } else { c.title.clone() },
                username: None,
                phone: c.phone.clone(),
                unread: None,
                last_message: None,
            })
            .collect())
    }
    async fn history(&self, caller: &Caller, acct: &AccountId, chat: &ChatId, page: Page) -> Result<Vec<Message>, ProviderError> {
        let a = self.load(&owner_key(&caller.user_id), &acct.0)?;
        let c = a.chats.get(&chat.0).ok_or_else(|| ProviderError::NotFound("chat not found".into()))?;
        // Newest first; the offset is the id of the last message of the previous page.
        let start = page
            .offset_id
            .as_deref()
            .and_then(|o| c.messages.iter().rposition(|m| m.id == o))
            .unwrap_or(c.messages.len());
        Ok(c.messages[..start].iter().rev().take(page.limit).map(|m| to_message(&chat.0, m)).collect())
    }
    async fn send(&self, caller: &Caller, acct: &AccountId, chat: &ChatId, outgoing: Outgoing) -> Result<Message, ProviderError> {
        let Outgoing::Text { text } = outgoing;
        if text.trim().is_empty() || text.len() > 4096 {
            return Err(invalid("message must be 1 to 4096 bytes of text"));
        }
        let owner = owner_key(&caller.user_id);
        let _g = self.write_lock.lock().await;
        let mut a = self.load(&owner, &acct.0)?;
        if matches!(a.kind, AccountKind::Personal) {
            drop(_g);
            let bridge = self.bridge()?;
            let to = bridge::jid_of(&chat.0);
            if to.len() > 128 || to.chars().any(char::is_control) {
                return Err(invalid("invalid chat id"));
            }
            let wamid = bridge.send(&Self::session(&owner, &acct.0), &to, &text).await.map_err(ProviderError::Other)?;
            let msg = StoredMessage { id: wamid, ts: self.now(), sender: None, outgoing: true, text: Some(text), media: None, sender_id: None };
            let out = to_message(&chat.0, &msg);
            record_incoming(&self.store, &self.write_lock, &self.notifier, &owner, &acct.0, &chat.0, None, msg).await;
            return Ok(out);
        }
        let AccountKind::Cloud(cfg) = a.kind.clone() else {
            return Err(ProviderError::Unsupported("this WhatsApp account is import-only; add a Cloud API number to send".into()));
        };
        if chat.0.is_empty() || chat.0.len() > 20 || !chat.0.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid("chat id must be the contact's phone number in international form, digits only"));
        }
        let now = self.now();
        let last_in = a
            .chats
            .get(&chat.0)
            .and_then(|c| c.messages.iter().rev().find(|m| !m.outgoing).map(|m| m.ts));
        if !matches!(last_in, Some(t) if now - t <= WINDOW_SECS) {
            return Err(invalid(
                "outside WhatsApp's 24-hour window: the contact has not written in the last 24 hours, so only an approved template message can be sent",
            ));
        }
        let wamid = self.cloud.send_text(&cfg, &chat.0, &text).await.map_err(ProviderError::Other)?;
        let msg = StoredMessage {
            id: wamid,
            ts: now,
            sender: None,
            outgoing: true,
            text: Some(text),
            media: None,
            sender_id: None,
        };
        let out = to_message(&chat.0, &msg);
        let c = a.chats.entry(chat.0.clone()).or_default();
        c.messages.push(msg);
        self.store.save(&owner, &acct.0, &a).map_err(store_err)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeCloud {
        sent: Mutex<Vec<(String, String)>>,
    }
    #[async_trait]
    impl CloudApi for FakeCloud {
        async fn verify(&self, c: &CloudConfig) -> Result<(), String> {
            if c.access_token == "bad" { Err("WhatsApp Cloud API error 401: invalid token".into()) } else { Ok(()) }
        }
        async fn send_text(&self, _: &CloudConfig, to: &str, text: &str) -> Result<String, String> {
            self.sent.lock().unwrap().push((to.into(), text.into()));
            Ok("wamid.SENT".into())
        }
    }
    fn cfg() -> CloudConfig {
        CloudConfig {
            phone_number_id: "555".into(),
            access_token: "tok".into(),
            app_secret: "sec".into(),
            verify_token: "vt".into(),
            api_version: "v21.0".into(),
        }
    }
    fn provider(now: i64) -> (WhatsAppProvider, Arc<FakeCloud>) {
        let cloud = Arc::new(FakeCloud::default());
        (WhatsAppProvider::new(Arc::new(MemoryStore::default()), cloud.clone()).with_clock(move || now), cloud)
    }
    fn page() -> Page {
        Page { limit: 100, offset_id: None }
    }
    const EXPORT: &str = "12/03/2024, 14:05 - Ivan: hello
12/03/2024, 14:06 - Me: hi
12/03/2024, 14:06 - Me: hi
";

    #[tokio::test]
    async fn import_is_idempotent_marks_outgoing_and_keeps_duplicates() {
        let (p, _) = provider(0);
        let a = p.add_import_account("u1", "Phone", Some("Me".into())).await.unwrap();
        let req = || ImportRequest { text: EXPORT.into(), title: "Ivan".into(), order: DateOrder::Auto, utc_offset_minutes: 0 };
        let r1 = p.import_export("u1", &a.account_id, req()).await.unwrap();
        assert_eq!((r1.parsed, r1.added), (3, 3));
        let r2 = p.import_export("u1", &a.account_id, req()).await.unwrap();
        assert_eq!((r2.parsed, r2.added), (3, 0));
        let c = Caller::new("u1");
        let acct = AccountId(a.account_id.clone());
        let chats = p.list_chats(&c, &acct, page()).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].title, "Ivan");
        let hist = p.history(&c, &acct, &chats[0].id, page()).await.unwrap();
        assert_eq!(hist.len(), 3);
        assert!(hist[0].outgoing && hist[1].outgoing && !hist[2].outgoing);
        assert_eq!(hist[2].sender.as_deref(), Some("Ivan"));
        // paging by offset
        let first = p.history(&c, &acct, &chats[0].id, Page { limit: 2, offset_id: None }).await.unwrap();
        let rest = p.history(&c, &acct, &chats[0].id, Page { limit: 2, offset_id: Some(first[1].id.0.clone()) }).await.unwrap();
        assert_eq!((first.len(), rest.len()), (2, 1));
    }

    #[tokio::test]
    async fn another_user_cannot_read_an_account() {
        let (p, _) = provider(0);
        let a = p.add_import_account("u1", "Phone", None).await.unwrap();
        let err = p.list_chats(&Caller::new("u2"), &AccountId(a.account_id), page()).await.unwrap_err();
        assert!(matches!(err, ProviderError::NotFound(_)));
        assert!(p.accounts("u2").unwrap().is_empty());
    }

    #[tokio::test]
    async fn import_only_account_cannot_send() {
        let (p, _) = provider(0);
        let a = p.add_import_account("u1", "Phone", None).await.unwrap();
        let err = p.send(&Caller::new("u1"), &AccountId(a.account_id), &ChatId("7900".into()), Outgoing::Text { text: "x".into() }).await.unwrap_err();
        assert!(matches!(err, ProviderError::Unsupported(_)));
    }

    #[tokio::test]
    async fn cloud_account_rejects_bad_token_and_bad_input() {
        let (p, _) = provider(0);
        let mut bad = cfg();
        bad.access_token = "bad".into();
        assert!(matches!(p.add_cloud_account("u1", "Biz", bad).await, Err(ProviderError::InvalidInput(_))));
        let mut worse = cfg();
        worse.phone_number_id = "5 5".into();
        assert!(p.add_cloud_account("u1", "Biz", worse).await.is_err());
        let ok = p.add_cloud_account("u1", "Biz", cfg()).await.unwrap();
        assert!(ok.webhook_path.unwrap().starts_with("whatsapp/webhook/"));
    }

    fn signed(body: &str) -> String {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"sec").unwrap();
        mac.update(body.as_bytes());
        format!("sha256={}", hex(&mac.finalize().into_bytes()))
    }
    const HOOK: &str = r#"{"object":"whatsapp_business_account","entry":[{"changes":[{"value":{"metadata":{"phone_number_id":"555"},"contacts":[{"wa_id":"79001112233","profile":{"name":"Ivan"}}],"messages":[{"from":"79001112233","id":"wamid.IN","timestamp":"1000","type":"text","text":{"body":"ping"}}]}}]}]}"#;

    #[tokio::test]
    async fn webhook_stores_once_notifies_and_enforces_signature() {
        let (p, cloud) = provider(1000 + 3600);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        p.set_notifier(Arc::new(move |e| sink.lock().unwrap().push(e)));
        let a = p.add_cloud_account("u1", "Biz", cfg()).await.unwrap();
        let owner = owner_key("u1");
        // handshake
        assert_eq!(p.webhook_verify(&owner, &a.account_id, "subscribe", "vt", "CH").unwrap(), "CH");
        assert!(p.webhook_verify(&owner, &a.account_id, "subscribe", "nope", "CH").is_err());
        // bad signature stores nothing
        assert!(matches!(p.webhook_receive(&owner, &a.account_id, "sha256=00", HOOK.as_bytes()).await, Err(ProviderError::Forbidden(_))));
        assert_eq!(p.webhook_receive(&owner, &a.account_id, &signed(HOOK), HOOK.as_bytes()).await.unwrap(), 1);
        // replay of the same delivery is a no-op
        assert_eq!(p.webhook_receive(&owner, &a.account_id, &signed(HOOK), HOOK.as_bytes()).await.unwrap(), 0);
        assert_eq!(events.lock().unwrap().len(), 1);
        // reply inside the 24h window goes out and is stored
        let c = Caller::new("u1");
        let acct = AccountId(a.account_id.clone());
        let sent = p.send(&c, &acct, &ChatId("79001112233".into()), Outgoing::Text { text: "pong".into() }).await.unwrap();
        assert!(sent.outgoing);
        assert_eq!(cloud.sent.lock().unwrap().len(), 1);
        let hist = p.history(&c, &acct, &ChatId("79001112233".into()), page()).await.unwrap();
        assert_eq!(hist.len(), 2);
        assert_eq!(p.list_chats(&c, &acct, page()).await.unwrap()[0].title, "Ivan");
    }

    #[derive(Default)]
    struct FakeBridge {
        started: Mutex<Vec<String>>,
        removed: Mutex<Vec<String>>,
        revoked: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl PersonalBridge for FakeBridge {
        async fn start(&self, s: &str) -> Result<(), String> {
            self.started.lock().unwrap().push(s.into());
            Ok(())
        }
        async fn state(&self, _: &str) -> Result<Pairing, String> {
            Ok(Pairing { state: "waiting_qr".into(), qr: Some("2@abc".into()), phone: None })
        }
        async fn send(&self, _: &str, to: &str, _: &str) -> Result<String, String> {
            assert!(to.ends_with("@s.whatsapp.net"));
            Ok("wamid.P".into())
        }
        async fn remove(&self, s: &str) -> Result<(), String> {
            self.removed.lock().unwrap().push(s.into());
            Ok(())
        }
        async fn revoke(&self, _: &str, to: &str, id: &str) -> Result<(), String> {
            assert!(to.ends_with("@s.whatsapp.net"));
            if id == "boom" {
                return Err("revoke refused".into());
            }
            self.revoked.lock().unwrap().push(id.into());
            Ok(())
        }
    }

    #[tokio::test]
    async fn phone_titles_name_only_unnamed_chats() {
        let (p, _) = provider(1000);
        p.set_personal_bridge(Arc::new(FakeBridge::default()));
        let a = p.add_personal_account("u1", "Mine", true).await.unwrap();
        let owner = owner_key("u1");
        let msg = |id: &str, chat: &str, title: Option<&str>| IngestMessage { id: id.into(), chat: chat.into(), title: title.map(Into::into), sender: None, outgoing: false, text: "hi".into(), ts: 0, media: None, rename: false, sender_id: None, unread: None, phones: None };
        // A chat keyed by a hidden id with no name, one with a push name, one renamed to its raw jid.
        p.personal_ingest(&owner, &a.account_id, msg("L1", "100000000000001@lid", None)).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, msg("L2", "100000000000002@lid", Some("Ann"))).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, msg("L3", "100000000000003@lid", Some("100000000000003@lid"))).await.unwrap();
        let phones = |pairs: &[(&str, &str)]| IngestMessage {
            id: "phones".into(), chat: String::new(), title: None, sender: None, outgoing: false, text: String::new(), ts: 0, media: None, rename: true, sender_id: None, unread: None,
            phones: Some(pairs.iter().map(|(c, t)| (c.to_string(), t.to_string())).collect()),
        };
        let push = phones(&[
            ("100000000000001@lid", "+15550000001"),
            ("100000000000002@lid", "+15550000002"),
            ("100000000000003@lid", "+15550000003"),
            ("100000000000009@lid", "+15550000009"),
            ("100000000000001@lid ", "not a phone"),
        ]);
        p.personal_ingest(&owner, &a.account_id, push).await.unwrap();
        let titles = || async {
            let c = p.list_chats(&Caller::new("u1"), &AccountId(a.account_id.clone()), page()).await.unwrap();
            c.into_iter().map(|c| (c.id.0, c.title)).collect::<std::collections::BTreeMap<_, _>>()
        };
        let t = titles().await;
        assert_eq!(t.len(), 3, "a phone title never creates a chat");
        assert_eq!(t["100000000000001@lid"], "+15550000001");
        assert_eq!(t["100000000000002@lid"], "Ann", "a push name is never overwritten");
        assert_eq!(t["100000000000003@lid"], "+15550000003");
        // The number is kept for a named chat too, and the list returns it.
        let numbers = || async {
            let c = p.list_chats(&Caller::new("u1"), &AccountId(a.account_id.clone()), page()).await.unwrap();
            c.into_iter().map(|c| (c.id.0, c.phone)).collect::<std::collections::BTreeMap<_, _>>()
        };
        let n = numbers().await;
        assert_eq!(n["100000000000002@lid"].as_deref(), Some("+15550000002"), "a named chat keeps its number");
        assert_eq!(n["100000000000001@lid"].as_deref(), Some("+15550000001"));
        // A changed number replaces the earlier phone title; a bad title is ignored.
        p.personal_ingest(&owner, &a.account_id, phones(&[("100000000000001@lid", "+15550000011"), ("100000000000003@lid", "+1 555")])).await.unwrap();
        let t = titles().await;
        assert_eq!(t["100000000000001@lid"], "+15550000011");
        assert_eq!(t["100000000000003@lid"], "+15550000003");
        // A name that arrives later wins over the number.
        p.personal_ingest(&owner, &a.account_id, msg("L4", "100000000000001@lid", Some("Bob"))).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, phones(&[("100000000000001@lid", "+15550000001")])).await.unwrap();
        assert_eq!(titles().await["100000000000001@lid"], "Bob");
        assert_eq!(numbers().await["100000000000001@lid"].as_deref(), Some("+15550000001"), "the number follows the latest push");
        // Too many in one push is refused.
        let many: Vec<(String, String)> = (0..=bridge::MAX_PHONES_PER_PUSH).map(|i| (format!("{i}@lid"), "+15550000001".to_string())).collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        assert!(p.personal_ingest(&owner, &a.account_id, phones(&refs)).await.is_err());
    }

    #[test]
    fn placeholder_titles() {
        use bridge::{is_phone_title, is_placeholder_title};
        assert!(is_phone_title("+15550000001"));
        assert!(!is_phone_title("15550000001") && !is_phone_title("+1 555 000") && !is_phone_title("+1234") && !is_phone_title("+1234567890123456"));
        for t in ["", "  ", "100000000000001@lid", "100000000000001:3@lid", "15550000001@s.whatsapp.net", "1@hosted.lid", "+15550000001", "15550000001"] {
            assert!(is_placeholder_title(t, "15550000001"), "{t:?} is no name");
        }
        for t in ["Ann", "+1 555 Office", "120363@g.us", "abc@lid", "Contact 1234"] {
            assert!(!is_placeholder_title(t, "100000000000001@lid"), "{t:?} is a name");
        }
    }

    #[tokio::test]
    async fn personal_account_needs_risk_ack_and_bridge_then_ingests_sends_and_removes() {
        let (p, _) = provider(1000);
        // no sidecar configured
        assert!(matches!(p.add_personal_account("u1", "Mine", true).await, Err(ProviderError::Unsupported(_))));
        let bridge = Arc::new(FakeBridge::default());
        p.set_personal_bridge(bridge.clone());
        // no acknowledgement of the ToS risk
        let err = p.add_personal_account("u1", "Mine", false).await.unwrap_err();
        assert!(matches!(err, ProviderError::InvalidInput(m) if m.contains("terms of service")));
        let a = p.add_personal_account("u1", "Mine", true).await.unwrap();
        assert_eq!(a.kind, "personal");
        let owner = owner_key("u1");
        assert_eq!(bridge.started.lock().unwrap()[0], format!("{owner}/{}", a.account_id));
        let pairing = p.pairing("u1", &a.account_id).await.unwrap();
        assert_eq!((pairing.state.as_str(), pairing.qr.as_deref()), ("waiting_qr", Some("2@abc")));
        // pairing only for personal accounts
        let imp = p.add_import_account("u1", "Imp", None).await.unwrap();
        assert!(p.pairing("u1", &imp.account_id).await.is_err());

        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        p.set_notifier(Arc::new(move |e| sink.lock().unwrap().push(e)));
        let m = |id: &str, out: bool| IngestMessage { id: id.into(), chat: "79001112233".into(), title: Some("Ivan".into()), sender: Some("Ivan".into()), outgoing: out, text: "yo".into(), ts: 0, media: None, rename: false, sender_id: None, unread: None, phones: None };
        p.personal_ingest(&owner, &a.account_id, m("A", false)).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, m("A", false)).await.unwrap(); // duplicate
        p.personal_ingest(&owner, &a.account_id, m("B", true)).await.unwrap();
        let seen = events.lock().unwrap();
        assert_eq!(seen.len(), 2, "every new message notifies once (duplicates do not)");
        assert_eq!(seen[0].payload["outgoing"], false);
        assert_eq!(seen[1].payload["outgoing"], true);
        drop(seen);
        // ingest into someone else's or a non-personal account is refused
        assert!(p.personal_ingest(&owner, &imp.account_id, m("C", false)).await.is_err());
        assert!(p.personal_ingest(&owner_key("u2"), &a.account_id, m("C", false)).await.is_err());

        // A title-only push renames an existing chat and never creates an empty one.
        let rename = |chat: &str, title: &str| IngestMessage { id: "rename".into(), chat: chat.into(), title: Some(title.into()), sender: None, outgoing: false, text: String::new(), ts: 0, media: None, rename: true, sender_id: None, unread: None, phones: None };
        p.personal_ingest(&owner, &a.account_id, rename("79001112233", "Ivan Petrov")).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, rename("120363@g.us", "Group")).await.unwrap();
        let chats = p.list_chats(&Caller::new("u1"), &AccountId(a.account_id.clone()), page()).await.unwrap();
        assert_eq!(chats.len(), 1, "a rename does not create chats");
        assert_eq!(chats[0].title, "Ivan Petrov");
        // An attachment is described on the message and only known ones reach the sidecar.
        let photo = IngestMessage { id: "P1".into(), chat: "79001112233".into(), title: None, sender: Some("Ivan".into()), outgoing: false, text: String::new(), ts: 0, media: Some(vasya_channel::MediaRef { kind: "image".into(), mime: Some("image/jpeg".into()), name: None, size: Some(3) }), rename: false, sender_id: None, unread: None, phones: None };
        p.personal_ingest(&owner, &a.account_id, photo).await.unwrap();
        let with_media = p.history(&Caller::new("u1"), &AccountId(a.account_id.clone()), &ChatId("79001112233".into()), page()).await.unwrap();
        assert_eq!(with_media.iter().filter(|m| m.media.as_ref().is_some_and(|x| x.kind == "image")).count(), 1);
        assert!(matches!(p.personal_media("u1", &a.account_id, "A").await, Err(ProviderError::NotFound(_))), "text message has no attachment");
        // Pictures: only JIDs the account knows (a chat, or the id of a group sender) go to the sidecar.
        let member = IngestMessage { id: "G1".into(), chat: "120363@g.us".into(), title: Some("Team".into()), sender: Some("Ann".into()), outgoing: false, text: "hi".into(), ts: 0, media: None, rename: false, sender_id: Some("5550001".into()), unread: None, phones: None };
        let earlier = IngestMessage { id: "G0".into(), chat: "120363@g.us".into(), title: None, sender: Some("Ann".into()), outgoing: false, text: "before".into(), ts: 0, media: None, rename: false, sender_id: None, unread: None, phones: None };
        p.personal_ingest(&owner, &a.account_id, earlier).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, member).await.unwrap();
        let team = p.history(&Caller::new("u1"), &AccountId(a.account_id.clone()), &ChatId("120363@g.us".into()), page()).await.unwrap();
        assert!(team.iter().all(|m| m.sender_id.as_deref() == Some("5550001")), "the author's earlier message learns the id");
        // Files: only personal numbers send them, and the sidecar must support it.
        assert!(matches!(p.personal_send_media("u1", &imp.account_id, "79001112233", vec![1], "image/png", None, None).await, Err(ProviderError::Unsupported(_))));
        assert!(matches!(p.personal_send_media("u1", &a.account_id, "79001112233", vec![], "image/png", None, None).await, Err(ProviderError::InvalidInput(_))));
        assert!(matches!(p.personal_send_media("u1", &a.account_id, "79001112233", vec![1], "image/png", None, None).await, Err(ProviderError::Other(m)) if m.contains("cannot send files")));
        // Unread: live incoming messages count, history does not, reading or answering clears.
        let live = |id: &str, out: bool, ts: i64| IngestMessage { id: id.into(), chat: "5550009".into(), title: None, sender: None, outgoing: out, text: "x".into(), ts, media: None, rename: false, sender_id: None, unread: None, phones: None };
        let before = p.personal_unread("u1", &a.account_id).await.unwrap().get("5550009").copied().unwrap_or(0);
        p.personal_ingest(&owner, &a.account_id, live("U1", false, 0)).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, live("U2", false, 0)).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, live("U0", false, 5)).await.unwrap();
        assert_eq!(p.personal_unread("u1", &a.account_id).await.unwrap()["5550009"], before + 2);
        p.personal_mark_read("u1", &a.account_id, "5550009").await.unwrap();
        assert!(!p.personal_unread("u1", &a.account_id).await.unwrap().contains_key("5550009"));
        p.personal_ingest(&owner, &a.account_id, live("U3", false, 0)).await.unwrap();
        p.personal_ingest(&owner, &a.account_id, live("U4", true, 0)).await.unwrap();
        assert!(!p.personal_unread("u1", &a.account_id).await.unwrap().contains_key("5550009"), "answering reads the chat");
        let mark = IngestMessage { id: "read".into(), chat: "5550009".into(), title: None, sender: None, outgoing: false, text: String::new(), ts: 0, media: None, rename: true, sender_id: None, unread: Some(1), phones: None };
        p.personal_ingest(&owner, &a.account_id, mark).await.unwrap();
        assert_eq!(p.personal_unread("u1", &a.account_id).await.unwrap()["5550009"], 1, "marked unread on the phone");
        // Edits: only personal numbers, only existing own text messages, and the sidecar must support it.
        assert!(matches!(p.personal_edit("u1", &imp.account_id, "79001112233", "x", "hi").await, Err(ProviderError::Unsupported(_))));
        assert!(matches!(p.personal_edit("u1", &a.account_id, "79001112233", "x", "  ").await, Err(ProviderError::InvalidInput(_))));
        assert!(matches!(p.personal_edit("u1", &a.account_id, "79001112233", "no-such-id", "hi").await, Err(ProviderError::NotFound(_))));
        // Deletes: our own messages are revoked for everyone, others' are only dropped from the history here.
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let d = |id: &str, out: bool| IngestMessage { id: id.into(), chat: "4440123".into(), title: Some("Del".into()), sender: Some("Del".into()), outgoing: out, text: "x".into(), ts: 0, media: None, rename: false, sender_id: None, unread: None, phones: None };
        for (id, out) in [("DA", false), ("DB", true), ("boom", true), ("DC", true)] {
            p.personal_ingest(&owner, &a.account_id, d(id, out)).await.unwrap();
        }
        let left = || async { p.history(&Caller::new("u1"), &AccountId(a.account_id.clone()), &ChatId("4440123".into()), page()).await.unwrap().into_iter().map(|m| m.id.0).collect::<Vec<_>>() };
        assert!(matches!(p.personal_delete("u1", &imp.account_id, "4440123", &ids(&["DB"])).await, Err(ProviderError::Unsupported(_))));
        assert!(matches!(p.personal_delete("u1", &a.account_id, "4440123", &[]).await, Err(ProviderError::InvalidInput(_))));
        assert!(matches!(p.personal_delete("u1", &a.account_id, "4440123", &ids(&["no-such-id"])).await, Err(ProviderError::NotFound(_))));
        assert_eq!(p.personal_delete("u1", &a.account_id, "4440123", &ids(&["DB", "DA"])).await.unwrap(), 2);
        assert_eq!(*bridge.revoked.lock().unwrap(), vec!["DB".to_string()], "only the outgoing one goes to WhatsApp");
        assert_eq!(left().await, ids(&["DC", "boom"]));
        assert!(matches!(p.personal_delete("u1", &a.account_id, "4440123", &ids(&["DC", "boom"])).await, Err(ProviderError::Other(m)) if m.contains("revoke refused")));
        assert_eq!(left().await, ids(&["boom"]), "what went through is gone, the refused one stays");
        // A two-person group names its only other member: stored names learn the id from the hint.
        let bob = IngestMessage { id: "B1".into(), chat: "777@g.us".into(), title: Some("Duo".into()), sender: Some("Bob".into()), outgoing: false, text: "hey".into(), ts: 0, media: None, rename: false, sender_id: None, unread: None, phones: None };
        p.personal_ingest(&owner, &a.account_id, bob).await.unwrap();
        let hint = IngestMessage { id: "hint".into(), chat: "777@g.us".into(), title: None, sender: None, outgoing: false, text: String::new(), ts: 0, media: None, rename: true, sender_id: Some("6660002".into()), unread: None, phones: None };
        p.personal_ingest(&owner, &a.account_id, hint).await.unwrap();
        let duo = p.history(&Caller::new("u1"), &AccountId(a.account_id.clone()), &ChatId("777@g.us".into()), page()).await.unwrap();
        assert_eq!(duo[0].sender_id.as_deref(), Some("6660002"));
        assert!(!matches!(p.personal_avatar("u1", &a.account_id, "me").await, Err(ProviderError::NotFound(m)) if m == "picture not found"), "own picture is always asked for");
        let unknown = p.personal_avatar("u1", &a.account_id, "999").await.unwrap_err();
        assert!(matches!(unknown, ProviderError::NotFound(m) if m == "picture not found"));
        for known in ["79001112233", "120363@g.us", "5550001"] {
            let e = p.personal_avatar("u1", &a.account_id, known).await.unwrap_err();
            assert!(matches!(e, ProviderError::NotFound(m) if m != "picture not found"), "{known} reaches the sidecar");
        }

        let c = Caller::new("u1");
        let acct = AccountId(a.account_id.clone());
        let hist = p.history(&c, &acct, &ChatId("79001112233".into()), page()).await.unwrap();
        assert_eq!(hist.len(), 3);
        let sent = p.send(&c, &acct, &ChatId("79001112233".into()), Outgoing::Text { text: "hello".into() }).await.unwrap();
        assert_eq!(sent.id.0, "wamid.P");
        assert_eq!(p.history(&c, &acct, &ChatId("79001112233".into()), page()).await.unwrap().len(), 4);

        p.remove("u1", &a.account_id).await.unwrap();
        assert_eq!(bridge.removed.lock().unwrap()[0], format!("{owner}/{}", a.account_id));
    }

    #[tokio::test]
    async fn send_outside_24h_window_is_refused() {
        let (p, cloud) = provider(1000 + WINDOW_SECS + 1);
        let a = p.add_cloud_account("u1", "Biz", cfg()).await.unwrap();
        let owner = owner_key("u1");
        p.webhook_receive(&owner, &a.account_id, &signed(HOOK), HOOK.as_bytes()).await.unwrap();
        let err = p.send(&Caller::new("u1"), &AccountId(a.account_id), &ChatId("79001112233".into()), Outgoing::Text { text: "late".into() }).await.unwrap_err();
        assert!(matches!(err, ProviderError::InvalidInput(m) if m.contains("24-hour")));
        assert!(cloud.sent.lock().unwrap().is_empty());
    }
}
