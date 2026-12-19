//! Stored shape of a WhatsApp account and where it is kept.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn default_version() -> String {
    "v21.0".into()
}

/// Credentials of one WhatsApp Business Cloud API number.
#[derive(Clone, Serialize, Deserialize)]
pub struct CloudConfig {
    pub phone_number_id: String,
    pub access_token: String,
    /// Meta app secret: signs every webhook call (X-Hub-Signature-256).
    pub app_secret: String,
    /// Shared string Meta echoes back while you subscribe the webhook.
    pub verify_token: String,
    #[serde(default = "default_version")]
    pub api_version: String,
}
impl std::fmt::Debug for CloudConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudConfig")
            .field("phone_number_id", &self.phone_number_id)
            .field("api_version", &self.api_version)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccountKind {
    /// Chats imported from "Export chat" files. Read only.
    Import,
    /// Official Cloud API number: webhook in, Graph API out.
    Cloud(CloudConfig),
    /// A personal account linked as a WhatsApp Web device (unofficial client;
    /// breaks WhatsApp's terms and can get the number banned). Needs the
    /// `personal` build feature. The session keys live in their own file.
    Personal,
}
impl AccountKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Cloud(_) => "cloud",
            Self::Personal => "personal",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredMessage {
    pub id: String,
    pub ts: i64,
    pub sender: Option<String>,
    pub outgoing: bool,
    pub text: Option<String>,
    /// Attachment description; the bytes stay with the sidecar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<vasya_channel::MediaRef>,
    /// The author's JID when `sender` is a push name (group messages).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoredChat {
    pub title: String,
    /// Oldest first.
    pub messages: Vec<StoredMessage>,
    /// Incoming messages not read yet: counted from live messages, cleared when the chat is read
    /// here or on the phone, or when we answer.
    #[serde(default)]
    pub unread: u32,
    /// The number behind a chat keyed by a hidden id ("+<digits>"), as the sidecar last reported it.
    /// Kept whatever the title is: a named contact still has a number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaAccount {
    pub label: String,
    /// Sender name that is the account owner, so imported lines can be marked outgoing.
    #[serde(default)]
    pub me: Option<String>,
    pub kind: AccountKind,
    #[serde(default)]
    pub chats: BTreeMap<String, StoredChat>,
}

/// Where accounts are kept. `owner` is an opaque key made by [`crate::owner_key`].
/// The server supplies an encrypted store; tests use [`MemoryStore`].
pub trait AccountStore: Send + Sync {
    fn save(&self, owner: &str, id: &str, a: &WaAccount) -> Result<(), String>;
    fn load(&self, owner: &str, id: &str) -> Result<Option<WaAccount>, String>;
    fn list(&self, owner: &str) -> Result<Vec<String>, String>;
    fn delete(&self, owner: &str, id: &str) -> Result<bool, String>;
    /// Every owner key that has accounts (used to restart linked sessions at boot).
    fn owners(&self) -> Result<Vec<String>, String> {
        Ok(vec![])
    }
}

#[derive(Default)]
pub struct MemoryStore(std::sync::Mutex<BTreeMap<(String, String), WaAccount>>);
impl AccountStore for MemoryStore {
    fn save(&self, owner: &str, id: &str, a: &WaAccount) -> Result<(), String> {
        self.0.lock().unwrap().insert((owner.into(), id.into()), a.clone());
        Ok(())
    }
    fn load(&self, owner: &str, id: &str) -> Result<Option<WaAccount>, String> {
        Ok(self.0.lock().unwrap().get(&(owner.to_string(), id.to_string())).cloned())
    }
    fn list(&self, owner: &str) -> Result<Vec<String>, String> {
        Ok(self.0.lock().unwrap().keys().filter(|(o, _)| o == owner).map(|(_, i)| i.clone()).collect())
    }
    fn delete(&self, owner: &str, id: &str) -> Result<bool, String> {
        Ok(self.0.lock().unwrap().remove(&(owner.to_string(), id.to_string())).is_some())
    }
    fn owners(&self) -> Result<Vec<String>, String> {
        let mut v: Vec<String> = self.0.lock().unwrap().keys().map(|(o, _)| o.clone()).collect();
        v.sort();
        v.dedup();
        Ok(v)
    }
}
