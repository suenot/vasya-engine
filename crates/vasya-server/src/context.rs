//! Shared server state: the vasya-core engine handle plus everything the
//! HTTP handlers need around it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{Mutex, RwLock};
use vasya_core::events::{BroadcastEventSink, EventSink};
use vasya_core::telegram::call_state::ActiveCalls;
use vasya_core::telegram::group_call_state::ActiveGroupCalls;
use vasya_core::telegram::updates::UpdatesContext;
use vasya_core::TelegramClientManager;

use crate::accounts::AccountStore;
use crate::agent_keys::AgentKeyStore;
use crate::audit::AuditLog;
use crate::auth::{AdminPolicy, AuthMode};
use crate::dto::Chat;
use crate::idempotency::IdempotencyStore;
use crate::rate_limit::RateLimiter;

pub struct ServerContext {
    pub manager: Arc<TelegramClientManager>,
    pub providers: Arc<vasya_channel::ProviderRegistry>,
    /// Concrete Discord provider (bot accounts, needs-reply list); also registered in `providers`.
    #[cfg(feature = "discord")]
    pub discord: Option<Arc<vasya_channel_discord::DiscordProvider>>,
    /// Concrete email provider (account management); also registered in `providers`.
    #[cfg(feature = "email")]
    pub email: Option<Arc<vasya_channel_email::EmailProvider>>,
    /// Concrete providers of LinkedIn, X and the like (accounts, sign-in), one for each configured
    /// automation service; also registered in `providers`.
    #[cfg(feature = "automation")]
    pub automation: Vec<Arc<vasya_channel_automation::AutomationProvider>>,
    /// Concrete WhatsApp provider (accounts, imports, webhook); also registered in `providers`.
    #[cfg(feature = "whatsapp")]
    pub whatsapp: Option<Arc<vasya_channel_whatsapp::WhatsAppProvider>>,
    /// Bearer token the personal-account sidecar must present when it pushes messages.
    #[cfg(feature = "whatsapp")]
    pub whatsapp_personal_token: Option<String>,
    /// Event bus: every update pump publishes here. GraphQL subscriptions
    /// (task #5) and the /events SSE endpoint fan out from it.
    pub events: Arc<BroadcastEventSink>,
    pub auth: AuthMode,
    /// Who may manage server-global settings (global Telegram credentials).
    /// Config-sourced only; never settable via the API.
    pub admins: AdminPolicy,
    pub accounts: AccountStore,
    pub rate: RateLimiter,
    /// Scoped agent API keys + their stricter per-key mutation quota.
    pub agent_keys: AgentKeyStore,
    pub agent_rate: RateLimiter,
    /// Who/what/when log of every mutating call.
    pub audit: AuditLog,
    /// Idempotency-Key replay cache for mutating routes.
    pub idempotency: IdempotencyStore,
    /// In-memory chat cache per account (server-side analogue of the app's
    /// local chat DB). Replaced wholesale by chat-loading operations.
    pub chat_cache: RwLock<HashMap<String, Vec<Chat>>>,
    /// When each account's chat cache was last filled from Telegram.
    pub chat_cache_at: RwLock<HashMap<String, std::time::Instant>>,
    /// One dialog listing per account at a time. A full listing is ~17 Telegram requests for 1600
    /// chats; several at once (or one per account switch) trip FLOOD_WAIT and stall for minutes.
    pub chat_load_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Who each connected Telegram account is; asked once, kept until sign-out.
    pub profiles: Mutex<HashMap<String, crate::routes::accounts::Profile>>,
    /// One writer of rail layouts at a time, so a revision is never reused.
    pub rail_lock: Mutex<()>,
    /// Pending Telegram login flows (account_id -> token), same lifecycle
    /// as the Tauri AppState fields.
    pub pending_logins: Mutex<HashMap<String, grammers_client::types::LoginToken>>,
    pub pending_passwords: Mutex<HashMap<String, grammers_client::types::PasswordToken>>,
    /// Serializes poll, password and cancellation for each QR attempt.
    pub qr_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Call registries shared by the update pump and the call API
    /// (`routes::calls`): the same state the desktop app keeps in AppState.
    pub active_calls: Arc<RwLock<ActiveCalls>>,
    pub active_group_calls: Arc<RwLock<ActiveGroupCalls>>,
    /// Server-side media/avatar cache directory.
    pub media_dir: PathBuf,
    /// Per-user folder/tab JSON stores live under this directory.
    pub data_dir: PathBuf,
    /// Serve the GraphQL playground page (dev only).
    pub graphql_playground: bool,
    /// Persistent chat/message cache with the change log behind GraphQL
    /// `sync`/`changes`. `None` when the master key is unavailable.
    pub store: Option<Arc<vasya_store::Store>>,
    /// Accounts whose last listing could not be stored: their readers get
    /// the memory copy until a listing is saved.
    pub store_unsaved: std::sync::Mutex<std::collections::HashSet<String>>,
    /// "Message in an unknown chat" hints for the store refresher.
    pub store_refresh: Option<crate::sync_store::RefreshTx>,
    /// What update pumps emit into: the bus, wrapped by the store writer.
    pub updates_sink: Arc<dyn EventSink>,
}

impl ServerContext {
    /// Whether the given user id is a server admin (config-sourced).
    pub fn is_admin(&self, user_id: &str) -> bool {
        self.admins.is_admin(user_id)
    }

    /// Wrap a sink so live Telegram updates also land in the store (the
    /// desktop app wraps its own AppHandle sink with this). Without a store
    /// the sink is returned as is.
    pub fn persisting_sink(&self, inner: Arc<dyn EventSink>) -> Arc<dyn EventSink> {
        match &self.store {
            Some(store) => {
                crate::sync_store::persisting_sink(inner, store.clone(), self.store_refresh.clone())
            }
            None => inner,
        }
    }

    /// The updates context wiring an account's update pump to the bus.
    pub fn updates_context(&self) -> UpdatesContext {
        UpdatesContext {
            sink: self.updates_sink.clone(),
            active_calls: self.active_calls.clone(),
            active_group_calls: self.active_group_calls.clone(),
        }
    }
}
