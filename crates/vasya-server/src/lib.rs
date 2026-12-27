// The hand-built OpenAPI document is one deep serde_json::json! literal.
#![recursion_limit = "512"]

//! vasya-server — Telegram session host as a library.
//!
//! Structural requirement (plan §1 №6): this is a *library* exposing a
//! router builder over a vasya-core engine handle, plus a thin standalone
//! binary (src/main.rs). The Tauri desktop app can mount the same router
//! on 127.0.0.1 in-process over the sessions its UI already uses
//! (embedded-local AuthMode, no Postgres), so local AI agents/MCP control
//! the running app; the standalone server runs the same code with JWT
//! auth and env-injected session master key.

pub mod accounts;
pub mod agent_keys;
pub mod audit;
pub mod auth;
pub mod channel_telegram;
pub mod context;
pub mod dto;
#[cfg(feature = "discord")]
pub mod discord;
#[cfg(feature = "email")]
pub mod email;
pub mod error;
pub mod flood;
pub mod graphql;
pub mod idempotency;
pub mod openapi;
pub mod peer;
pub mod policy;
pub mod providers;
pub mod rate_limit;
pub mod routes;
pub mod sync_store;
#[cfg(feature = "whatsapp")]
pub mod whatsapp;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use vasya_core::events::BroadcastEventSink;
use vasya_core::TelegramClientManager;

pub use auth::AuthMode;
pub use context::ServerContext;
pub use rate_limit::RateLimitConfig;

/// Options for assembling a server context around an existing engine.
pub struct ServerOptions {
    pub auth: AuthMode,
    /// Who may manage global server settings. Defaults from the auth mode in
    /// `new()` (embedded → the local owner; JWT → none). The standalone binary
    /// overrides this from `VASYA_ADMIN_USERS`.
    pub admins: auth::AdminPolicy,
    /// Directory for accounts.json, folder/tab stores and the media cache.
    pub data_dir: PathBuf,
    pub rate_limit: RateLimitConfig,
    /// Stricter per-key mutation quota for agent keys (plan §12).
    pub agent_rate_limit: RateLimitConfig,
    /// How long Idempotency-Key responses are replayable.
    pub idempotency_ttl: std::time::Duration,
    /// Broadcast bus capacity (events buffered per lagging subscriber).
    pub events_capacity: usize,
    /// Serve the GraphQL playground page (dev only).
    pub graphql_playground: bool,
    /// Discord REST override (tests); `None` uses the real API.
    #[cfg(feature = "discord")]
    pub discord_api: Option<Arc<dyn vasya_channel_discord::api::DiscordApi>>,
    /// Discord gateway override (tests); `None` connects to Discord.
    #[cfg(feature = "discord")]
    pub discord_gateway: Option<Arc<dyn vasya_channel_discord::gateway::Gateway>>,
    /// The automation services (LinkedIn, X and the like), one for each network. Used in embedded
    /// mode only: a service holds one person's accounts.
    #[cfg(feature = "automation")]
    pub automation: Vec<vasya_channel_automation::service::HttpService>,
    /// Mail transport override (tests); `None` uses real IMAP/SMTP over TLS.
    #[cfg(feature = "email")]
    pub mail_backend: Option<Arc<dyn vasya_channel_email::MailBackend>>,
    /// macOS Mail override (tests); `None` uses Mail of this Mac. Embedded mode only.
    #[cfg(feature = "email")]
    pub mail_app: Option<vasya_channel_email::MailAppBackend>,
    /// OAuth client for "Sign in with Google"; `None` turns it off. Embedded mode only: the
    /// browser comes back to a loopback address.
    #[cfg(feature = "email")]
    pub google: Option<Arc<vasya_channel_email::GoogleOAuth>>,
    /// WhatsApp Cloud API transport override (tests); `None` uses graph.facebook.com.
    #[cfg(feature = "whatsapp")]
    pub whatsapp_cloud: Option<Arc<dyn vasya_channel_whatsapp::CloudApi>>,
    /// Optional personal-account sidecar: (bridge, bearer token it also uses to push messages back).
    #[cfg(feature = "whatsapp")]
    pub whatsapp_personal: Option<(Arc<dyn vasya_channel_whatsapp::PersonalBridge>, String)>,
}

impl ServerOptions {
    pub fn new(auth: AuthMode, data_dir: PathBuf) -> Self {
        // Default admin policy follows the auth mode: the embedded desktop owner
        // is the admin; a standalone JWT server has no admins until configured
        // (see main.rs / VASYA_ADMIN_USERS).
        let admins = match &auth {
            AuthMode::EmbeddedLocal { .. } => auth::AdminPolicy::embedded_local(),
            AuthMode::Jwt { .. } => auth::AdminPolicy::default(),
        };
        Self {
            auth,
            admins,
            data_dir,
            rate_limit: RateLimitConfig::default(),
            agent_rate_limit: RateLimitConfig {
                capacity: 5,
                refill_every: std::time::Duration::from_secs(5),
            },
            idempotency_ttl: std::time::Duration::from_secs(24 * 60 * 60),
            events_capacity: 1024,
            graphql_playground: false,
            #[cfg(feature = "discord")]
            discord_api: None,
            #[cfg(feature = "discord")]
            discord_gateway: None,
            #[cfg(feature = "automation")]
            automation: Vec::new(),
            #[cfg(feature = "email")]
            mail_backend: None,
            #[cfg(feature = "email")]
            mail_app: None,
            #[cfg(feature = "email")]
            google: None,
            #[cfg(feature = "whatsapp")]
            whatsapp_cloud: None,
            #[cfg(feature = "whatsapp")]
            whatsapp_personal: None,
        }
    }
}

/// Build the shared server state around an existing `TelegramClientManager`.
///
/// The desktop app passes its own manager here (embedded mode); the
/// standalone binary creates one first. Update pumps are NOT started here —
/// call [`start_existing_sessions`] (standalone) or wire the pumps yourself
/// (the desktop app already runs them with its own sink).
pub fn build_context(
    manager: Arc<TelegramClientManager>,
    options: ServerOptions,
) -> Result<Arc<ServerContext>> {
    std::fs::create_dir_all(&options.data_dir).context("failed to create data dir")?;
    let media_dir = options.data_dir.join("media");
    std::fs::create_dir_all(&media_dir).context("failed to create media dir")?;

    let accounts = accounts::AccountStore::open(options.data_dir.join("accounts.json"))?;
    let agent_keys = agent_keys::AgentKeyStore::open(options.data_dir.join("agent-keys.json"))?;
    let audit = audit::AuditLog::open(options.data_dir.join("audit.log"))?;

    let disabled_providers = providers::load_disabled(&options.data_dir)?;

    #[cfg(feature = "email")]
    let email = {
        // Private/loopback mail hosts are only reachable in the desktop app.
        let allow_local = matches!(options.auth, AuthMode::EmbeddedLocal { .. });
        // Mail of this Mac and the loopback Google sign-in belong to one person, not to the
        // users of a shared server.
        let mail_app = options
            .mail_app
            .clone()
            .or_else(vasya_channel_email::MailAppBackend::system)
            .filter(|_| allow_local);
        if options.google.is_some() && !allow_local {
            tracing::error!("Sign in with Google works only with AUTH_MODE=embedded; it stays off");
        }
        let google = options.google.clone().filter(|_| allow_local);
        let backend = options.mail_backend.clone().unwrap_or_else(|| {
            Arc::new(
                vasya_channel_email::ImapSmtpBackend::new(allow_local).with_google(google.clone()),
            )
        });
        let store = email::EncryptedStore::new(
            options.data_dir.join("email"),
            manager.master_key_provider(),
        );
        Arc::new(
            vasya_channel_email::EmailProvider::new(backend, Arc::new(store))
                .with_mail_app(mail_app)
                .with_google(google),
        )
    };

    let events = Arc::new(BroadcastEventSink::new(options.events_capacity));

    #[cfg(feature = "discord")]
    let discord = {
        let api = options
            .discord_api
            .clone()
            .unwrap_or_else(|| Arc::new(vasya_channel_discord::api::TwilightApi::new()));
        let gateway = options
            .discord_gateway
            .clone()
            .unwrap_or_else(|| Arc::new(vasya_channel_discord::gateway::TwilightGateway));
        let store = discord::EncryptedStore::new(
            options.data_dir.join("discord"),
            manager.master_key_provider(),
        );
        let provider = Arc::new(vasya_channel_discord::DiscordProvider::new(
            api,
            Arc::new(store),
            gateway,
        ));
        let bus = events.clone();
        provider.set_notifier(Arc::new(move |e: vasya_channel::ChannelEvent| {
            use vasya_core::events::EventSink;
            bus.emit(
                "discord:new-message",
                serde_json::json!({
                    "provider": "discord",
                    "accountId": e.account_id.0,
                    "chatId": e.chat_id.map(|c| c.0),
                    "message": e.payload,
                }),
            );
        }));
        provider
    };

    // A service does not know users, so on a server with several of them everyone would see
    // the same accounts.
    #[cfg(feature = "automation")]
    let automation: Vec<Arc<vasya_channel_automation::AutomationProvider>> = {
        let single = matches!(options.auth, AuthMode::EmbeddedLocal { .. });
        if !single {
            for service in &options.automation {
                tracing::error!("{} works only with AUTH_MODE=embedded; it stays off", service.network().title);
            }
        }
        options
            .automation
            .iter()
            .filter(|_| single)
            .map(|service| {
                let provider = Arc::new(vasya_channel_automation::AutomationProvider::new(service.clone()));
                let (bus, id) = (events.clone(), service.network().id);
                provider.set_notifier(Arc::new(move |e: vasya_channel::ChannelEvent| {
                    use vasya_core::events::EventSink;
                    bus.emit(
                        &format!("{id}:new-message"),
                        serde_json::json!({
                            "provider": id,
                            "accountId": e.account_id.0,
                            "chatId": e.chat_id.map(|c| c.0),
                            "message": e.payload,
                        }),
                    );
                }));
                provider
            })
            .collect()
    };

    // The chat/message cache shares the master key with the other stores.
    // Without the key the server still runs, just without cache and sync.
    let store = match manager.master_key_provider().get_or_create() {
        Ok(key) => match sync_store::open(&options.data_dir, &key) {
            Ok(store) => Some(store),
            Err(e) => {
                tracing::warn!(error = %e, "chat cache unavailable; sync disabled");
                None
            }
        },
        Err(e) => {
            tracing::warn!(error = %e, "master key unavailable; chat cache and sync disabled");
            None
        }
    };
    // Cached data belongs to the account instance that wrote it: data of
    // ids nobody owns (a logout whose purge failed) goes now, and a claim
    // of a free id first clears whatever is still stored under it.
    if let Some(store) = &store {
        sync_store::purge_orphans(store, |account| accounts.is_claimed(account));
        let store = store.clone();
        accounts.on_claim(move |account| store.purge_account(account));
    }
    let (store_refresh, refresh_rx) = match &store {
        Some(_) => {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        }
        None => (None, None),
    };
    let updates_sink: Arc<dyn vasya_core::events::EventSink> = match &store {
        Some(store) => sync_store::persisting_sink(events.clone(), store.clone(), store_refresh.clone()),
        None => events.clone(),
    };

    #[cfg(feature = "whatsapp")]
    let whatsapp = {
        let cloud = options
            .whatsapp_cloud
            .clone()
            .unwrap_or_else(|| Arc::new(vasya_channel_whatsapp::GraphApi::new()));
        let store = whatsapp::EncryptedStore::new(
            options.data_dir.join("whatsapp"),
            manager.master_key_provider(),
        );
        let provider = Arc::new(vasya_channel_whatsapp::WhatsAppProvider::new(
            Arc::new(store),
            cloud,
        ));
        if let Some((bridge, _)) = &options.whatsapp_personal {
            provider.set_personal_bridge(bridge.clone());
        }
        let bus = events.clone();
        provider.set_notifier(Arc::new(move |e: vasya_channel::ChannelEvent| {
            use vasya_core::events::EventSink;
            bus.emit(
                "whatsapp:new-message",
                serde_json::json!({
                    "provider": "whatsapp",
                    "accountId": e.account_id.0,
                    "chatId": e.chat_id.map(|c| c.0),
                    "message": e.payload,
                }),
            );
        }));
        provider
    };

    // Cyclic: provider adapters call back into the context through a Weak.
    let ctx = Arc::new_cyclic(|weak| ServerContext {
        manager,
        providers: {
            let registry = Arc::new(vasya_channel::ProviderRegistry::new());
            registry.register(
                Arc::new(channel_telegram::TelegramProvider::new(weak.clone())),
                true,
            );
            #[cfg(feature = "discord")]
            registry.register(discord.clone(), true);
            #[cfg(feature = "email")]
            registry.register(email.clone(), true);
            #[cfg(feature = "automation")]
            for provider in &automation {
                registry.register(provider.clone(), true);
            }
            #[cfg(feature = "whatsapp")]
            registry.register(whatsapp.clone(), true);
            for id in &disabled_providers {
                // Unknown ids (a provider compiled out of this build) are kept
                // in the file but have nothing to switch off here.
                let _ = registry.disable(id);
            }
            registry
        },
        #[cfg(feature = "discord")]
        discord: Some(discord),
        #[cfg(feature = "email")]
        email: Some(email),
        #[cfg(feature = "automation")]
        automation,
        #[cfg(feature = "whatsapp")]
        whatsapp: Some(whatsapp),
        #[cfg(feature = "whatsapp")]
        whatsapp_personal_token: options.whatsapp_personal.as_ref().map(|(_, t)| t.clone()),
        events,
        auth: options.auth,
        admins: options.admins,
        accounts,
        rate: rate_limit::RateLimiter::new(options.rate_limit),
        agent_keys,
        agent_rate: rate_limit::RateLimiter::new(options.agent_rate_limit),
        audit,
        idempotency: idempotency::IdempotencyStore::new(options.idempotency_ttl),
        chat_cache: tokio::sync::RwLock::new(Default::default()),
        chat_cache_at: tokio::sync::RwLock::new(Default::default()),
        chat_load_locks: tokio::sync::Mutex::new(Default::default()),
        profiles: tokio::sync::Mutex::new(Default::default()),
        rail_lock: tokio::sync::Mutex::new(()),
        pending_logins: tokio::sync::Mutex::new(Default::default()),
        pending_passwords: tokio::sync::Mutex::new(Default::default()),
        qr_locks: tokio::sync::Mutex::new(Default::default()),
        active_calls: Arc::new(tokio::sync::RwLock::new(Default::default())),
        active_group_calls: Arc::new(tokio::sync::RwLock::new(Default::default())),
        media_dir,
        data_dir: options.data_dir,
        graphql_playground: options.graphql_playground,
        store,
        store_refresh,
        store_unsaved: Default::default(),
        updates_sink,
    });
    // The refresher needs a runtime; outside one (a sync caller) new chats
    // simply wait for the next listing.
    if let (Some(rx), Ok(handle)) = (refresh_rx, tokio::runtime::Handle::try_current()) {
        handle.spawn(sync_store::run_refresher(Arc::downgrade(&ctx), rx));
    }
    Ok(ctx)
}

/// The complete axum application (all /api/v1 routes + auth middleware).
pub fn build_router(ctx: Arc<ServerContext>) -> axum::Router {
    routes::api_router(ctx)
}

/// CORS for the one browser origin of the web client (`VASYA_CORS_ORIGIN`).
/// Request headers are mirrored from the preflight instead of `*`: browsers
/// do not let a `*` wildcard cover `Authorization` (Firefox warns on every
/// call and will block them), and a fixed list would go stale whenever a
/// route reads a new header (x-file-name, x-caption, x-csrf-token, ...).
/// `Retry-After` is exposed so the page can wait as long as a 429 asks.
pub fn cors_layer(origin: axum::http::HeaderValue) -> tower_http::cors::CorsLayer {
    tower_http::cors::CorsLayer::new()
        .allow_origin(origin)
        .allow_methods(tower_http::cors::Any)
        .allow_headers(tower_http::cors::AllowHeaders::mirror_request())
        .expose_headers([axum::http::header::RETRY_AFTER])
}

/// Load sessions from disk and start an update pump (events → bus) for each.
/// Standalone-server boot path; returns the loaded account ids.
pub async fn start_existing_sessions(ctx: &ServerContext) -> Result<Vec<String>> {
    // Core discards marked, unfinished QR sessions on startup. If ownership
    // was persisted just before a crash, release it after core's cleanup.
    let mut unfinished_qr_accounts = Vec::new();
    match std::fs::read_dir(&ctx.manager.sessions_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.context("failed to inspect QR login session")?;
                let name = entry.file_name();
                if let Some(account_id) = name
                    .to_str()
                    .and_then(|name| name.strip_suffix(".qr-pending"))
                {
                    unfinished_qr_accounts.push(account_id.to_string());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("failed to inspect QR login sessions"),
    }
    let loaded = ctx
        .manager
        .load_existing_sessions()
        .await
        .context("failed to load sessions")?;

    for account_id in unfinished_qr_accounts {
        if !loaded.contains(&account_id) {
            ctx.accounts.release(&account_id)?;
        }
    }

    for account_id in &loaded {
        if let Err(e) = ctx
            .manager
            .start_updates(account_id, ctx.updates_context())
            .await
        {
            tracing::warn!(account_id = %account_id, error = %e, "Failed to start updates for loaded session");
        }
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_app(token: &str) -> (tempfile::TempDir, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(TelegramClientManager::with_key_provider(
            dir.path().join("sessions"),
            1,
            "hash".into(),
            Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                dir.path().join("master.key"),
            )),
        ));
        let ctx = build_context(
            manager,
            ServerOptions::new(
                AuthMode::EmbeddedLocal {
                    token: token.into(),
                },
                dir.path().join("data"),
            ),
        )
        .unwrap();
        (dir, build_router(ctx))
    }

    #[tokio::test]
    async fn tab_records_take_the_account_from_the_path_and_placeholders_are_refused() {
        let (_dir, app) = test_app("tok");
        let call = |method: &'static str, path: &'static str, body: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("authorization", "Bearer tok")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        // Records may omit account_id: the path names the account.
        let saved = call(
            "PUT",
            "/api/v1/accounts/acc-1/tabs",
            r#"[{"id":"all","visible":true,"sort_order":0}]"#,
        )
        .await;
        assert_eq!(saved.status(), StatusCode::NO_CONTENT);
        let tabs = body_json(call("GET", "/api/v1/accounts/acc-1/tabs", "").await).await;
        assert_eq!(tabs[0]["account_id"], "acc-1");
        // A placeholder id is refused and never becomes an account.
        let none = call("GET", "/api/v1/accounts/None/folders", "").await;
        assert_eq!(none.status(), StatusCode::BAD_REQUEST);
        let accounts = body_json(call("GET", "/api/v1/accounts", "").await).await;
        assert!(!accounts.to_string().contains("None"));
    }

    async fn body_json(response: axum::response::Response) -> serde_json::Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn provider_routes_list_enable_disable_and_report_disabled() {
        let (_dir, app) = test_app("tok");
        let request = |method: &str, path: &str| {
            Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", "Bearer tok")
                .body(Body::empty())
                .unwrap()
        };
        let res = app
            .clone()
            .oneshot(request("GET", "/api/v1/providers"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        let telegram = body
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "telegram")
            .expect("telegram is listed");
        assert_eq!(telegram["enabled"], true);
        assert!(telegram["capabilities"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("history")));

        let res = app
            .clone()
            .oneshot(request("POST", "/api/v1/providers/telegram/disable"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .clone()
            .oneshot(request("GET", "/api/v1/providers/telegram/accounts"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await["code"], "provider_disabled");
        // Existing Telegram routes are gated too, before any account lookup.
        let res = app
            .clone()
            .oneshot(request("GET", "/api/v1/accounts/acc1/chats"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await["code"], "provider_disabled");
        let saved = std::fs::read_to_string(_dir.path().join("data/providers.json")).unwrap();
        assert!(
            saved.contains("telegram"),
            "disabled state must be saved: {saved}"
        );

        let res = app
            .clone()
            .oneshot(request("POST", "/api/v1/providers/telegram/enable"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(request("POST", "/api/v1/providers/nope/disable"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await["code"], "provider_unknown");
    }

    #[tokio::test]
    async fn disabled_provider_survives_restart_and_keeps_listing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        std::fs::write(
            dir.path().join("data/providers.json"),
            r#"{"disabled":["telegram","not-compiled-in"]}"#,
        )
        .unwrap();
        let manager = Arc::new(TelegramClientManager::with_key_provider(
            dir.path().join("sessions"),
            1,
            "hash".into(),
            Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                dir.path().join("master.key"),
            )),
        ));
        let ctx = build_context(
            manager,
            ServerOptions::new(
                AuthMode::EmbeddedLocal {
                    token: "tok".into(),
                },
                dir.path().join("data"),
            ),
        )
        .unwrap();
        let list = ctx.providers.list();
        let telegram = list.iter().find(|p| p.id == "telegram").unwrap();
        assert!(!telegram.enabled, "disabled flag must be restored");
        assert!(
            list.iter()
                .filter(|p| p.id != "telegram")
                .all(|p| p.enabled),
            "other providers stay enabled"
        );
    }

    #[tokio::test]
    async fn telegram_adapter_lists_only_the_callers_accounts() {
        let (_dir, app_ctx) = {
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"),
                1,
                "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                    dir.path().join("master.key"),
                )),
            ));
            let ctx = build_context(
                manager,
                ServerOptions::new(
                    AuthMode::EmbeddedLocal {
                        token: "tok".into(),
                    },
                    dir.path().join("data"),
                ),
            )
            .unwrap();
            (dir, ctx)
        };
        let provider = app_ctx.providers.get("telegram").unwrap();
        let accounts = provider
            .list_accounts(&vasya_channel::Caller::new("nobody"))
            .await
            .unwrap();
        assert!(accounts.is_empty());
        let err = provider
            .history(
                &vasya_channel::Caller::new("nobody"),
                &"acc1".into(),
                &"42".into(),
                vasya_channel::Page {
                    limit: 10,
                    offset_id: None,
                },
            )
            .await
            .unwrap_err();
        // Someone else's (or a missing) account is refused, never served.
        assert!(
            matches!(
                err,
                vasya_channel::ProviderError::Forbidden(_)
                    | vasya_channel::ProviderError::NotFound(_)
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn translation_profiles_over_http_keep_keys_private_and_are_human_only() {
        let (_d, app) = test_app("tok");
        let create = |name: &str, kind: &str, url: &str, key: &str| {
            Request::post("/api/v1/translation/profiles")
                .header("Authorization", "Bearer tok")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({"name":name,"kind":kind,"base_url":url,"model":"m","api_key":key}).to_string()))
                .unwrap()
        };
        let res = app.clone().oneshot(create("OR", "openai", "https://openrouter.ai/api/v1", "or-private-key")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app.clone().oneshot(create("AN", "anthropic", "https://api.anthropic.com", "an-private-key")).await.unwrap();
        let body = body_json(res).await;
        assert_eq!(body["profiles"].as_array().unwrap().len(), 2);
        assert_eq!(body["kind"], "openai");
        assert!(!body.to_string().contains("private-key"));
        let second = body["profiles"][1]["id"].as_str().unwrap().to_string();
        let res = app.clone().oneshot(Request::post(format!("/api/v1/translation/profiles/{second}/activate")).header("Authorization", "Bearer tok").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(body_json(res).await["kind"], "anthropic");
        let res = app.clone().oneshot(Request::get("/api/v1/translation/presets").header("Authorization", "Bearer tok").body(Body::empty()).unwrap()).await.unwrap();
        let presets = body_json(res).await;
        assert!(presets.as_array().unwrap().iter().any(|p| p["id"] == "openrouter"));
        let res = app.clone().oneshot(Request::delete(format!("/api/v1/translation/profiles/{second}")).header("Authorization", "Bearer tok").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(body_json(res).await["profiles"].as_array().unwrap().len(), 1);
        let res = app.clone().oneshot(Request::delete("/api/v1/translation/profiles/nope").header("Authorization", "Bearer tok").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_rail_layout_is_kept_per_user_and_announced_to_open_apps() {
        let (_dir, app) = test_app("tok");
        let call = |method: &'static str, token: String, body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/api/v1/ui/rail")
                        .header("authorization", format!("Bearer {token}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        let tok = || "tok".to_string();

        let empty = call("GET", tok(), String::new()).await;
        assert_eq!(empty.status(), StatusCode::OK);
        assert_eq!(
            body_json(empty).await,
            serde_json::json!({"revision": 0, "layout": [], "pageHints": {}})
        );

        let events = app
            .clone()
            .oneshot(
                Request::get("/api/v1/events")
                    .header("authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut events = events.into_body();

        let (_, agent) = create_agent_key(&app, &["accounts:read", "events:read"]).await;
        let agent_events = app
            .clone()
            .oneshot(
                Request::get("/api/v1/events")
                    .header("authorization", format!("Bearer {agent}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(agent_events.status(), StatusCode::OK);
        let mut agent_events = agent_events.into_body();

        let rail = serde_json::json!({
            "layout": [
                {"kind": "folder", "id": "f1", "name": "Work", "color": "green", "open": true, "accounts": ["a", "page:p"]},
                {"kind": "account", "id": "b"}
            ],
            "pageHints": {"page:p": "a"}
        });
        let mut saved = rail.clone();
        saved["revision"] = 1.into();
        // The same layout again is not a new revision.
        for _ in 0..2 {
            let res = call("PUT", tok(), rail.to_string()).await;
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(body_json(res).await, saved);
        }
        assert_eq!(
            body_json(call("GET", tok(), String::new()).await).await,
            saved
        );

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), events.frame())
            .await
            .expect("an open app hears about the save")
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        let frame = String::from_utf8(frame.to_vec()).unwrap();
        assert!(frame.contains("event: rail:changed"), "{frame}");
        assert!(frame.contains(r#"{"revision":1}"#), "{frame}");

        let many: Vec<_> = (0..1001)
            .map(|i| serde_json::json!({"kind": "account", "id": i.to_string()}))
            .collect();
        for bad in [
            serde_json::json!({"layout": [{"kind": "account", "id": ""}]}),
            serde_json::json!({"layout": [{"kind": "account", "id": "x".repeat(257)}]}),
            serde_json::json!({"layout": many}),
        ] {
            let res = call("PUT", tok(), bad.to_string()).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        let huge = serde_json::json!({"layout": [], "pageHints": {"p": "x".repeat(200_000)}});
        assert_eq!(
            call("PUT", tok(), huge.to_string()).await.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        for method in ["GET", "PUT"] {
            let res = call(method, agent.clone(), rail.to_string()).await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        let heard =
            tokio::time::timeout(std::time::Duration::from_millis(200), agent_events.frame()).await;
        assert!(heard.is_err(), "an agent key must not hear about the rail");
        assert_eq!(
            body_json(call("GET", tok(), String::new()).await).await,
            saved
        );
    }

    #[tokio::test]
    async fn translation_is_human_only_bounded_and_never_exposes_key() {
        let (_dir, app) = test_app("tok");
        let unauth = app
            .clone()
            .oneshot(
                Request::get("/api/v1/translation/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        let settings = serde_json::json!({"base_url":"https://provider.example/v1", "model":"translator", "api_key":"private-translation-token"});
        let saved = app
            .clone()
            .oneshot(
                Request::put("/api/v1/translation/settings")
                    .header("authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(settings.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let public = body_json(saved).await;
        assert_eq!(public["api_key_set"], true);
        assert!(public.get("api_key").is_none());
        assert!(!public.to_string().contains("private-translation-token"));
        let loaded = app
            .clone()
            .oneshot(
                Request::get("/api/v1/translation/settings")
                    .header("authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(body_json(loaded).await, public);
        let (_, agent) = create_agent_key(&app, &["stt:use", "accounts:read"]).await;
        for (method, path, body) in [
            ("GET", "/api/v1/translation/settings", "{}"),
            ("PUT", "/api/v1/translation/settings", "{}"),
            (
                "POST",
                "/api/v1/translation/translate",
                r#"{"text":"Hello","targetLanguage":"French"}"#,
            ),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("authorization", format!("Bearer {agent}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method} {path}");
        }
        for (text, expected) in [
            (String::new(), StatusCode::BAD_REQUEST),
            ("x".repeat(32 * 1024 + 1), StatusCode::BAD_REQUEST),
            ("x".repeat(256 * 1024), StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::post("/api/v1/translation/translate")
                        .header("authorization", "Bearer tok")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({"text":text,"targetLanguage":"French"}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), expected);
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            assert!(!String::from_utf8_lossy(&bytes).contains("private-translation-token"));
        }
    }

    #[tokio::test]
    async fn cors_preflight_names_authorization() {
        let origin = "http://127.0.0.1:8791";
        let (_dir, app) = test_app("tok");
        let app = app.layer(cors_layer(axum::http::HeaderValue::from_static(origin)));
        let res = app
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/api/v1/accounts")
                    .header("origin", origin)
                    .header("access-control-request-method", "GET")
                    .header(
                        "access-control-request-headers",
                        "authorization,x-file-name",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let h = res.headers();
        assert_eq!(h["access-control-allow-origin"], origin);
        let allowed = h["access-control-allow-headers"]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(allowed.contains("authorization"), "{allowed}");
        assert!(allowed.contains("x-file-name"), "{allowed}");
    }

    #[tokio::test]
    async fn cors_exposes_retry_after() {
        let origin = "http://127.0.0.1:8791";
        let (_dir, app) = test_app("tok");
        let app = app.layer(cors_layer(axum::http::HeaderValue::from_static(origin)));
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/accounts")
                    .header("origin", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let exposed = res.headers()["access-control-expose-headers"]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(exposed.contains("retry-after"), "{exposed}");
    }

    #[tokio::test]
    async fn health_is_public() {
        let (_dir, app) = test_app("tok");
        let res = app
            .oneshot(Request::get("/api/v1/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        assert_eq!(body["status"], "ok");
        assert_eq!(body["service"], "vasya-server");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn openapi_is_public_and_lists_paths() {
        let (_dir, app) = test_app("tok");
        let res = app
            .oneshot(
                Request::get("/api/v1/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let doc = body_json(res).await;
        assert_eq!(doc["openapi"], "3.0.3");
        assert!(doc["paths"]["/api/v1/accounts/{acc}/chats"].is_object());
    }

    #[tokio::test]
    async fn protected_routes_require_token() {
        let (_dir, app) = test_app("tok");

        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/accounts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/accounts")
                    .header("Authorization", "Bearer wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = app
            .oneshot(
                Request::get("/api/v1/accounts")
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await, serde_json::json!([]));
    }

    /// storage-mode is no longer a 501 stub: GET reports the server's fixed
    /// storage mode (200), PUT rejects changes with a 400 — the local/remote
    /// toggle is desktop-only. (Mirrors the STT "structured, not 501" pattern.)
    #[tokio::test]
    async fn storage_mode_reports_fixed_not_501() {
        let (_dir, app) = test_app("tok");

        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/storage-mode")
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        assert_eq!(body["mode"], serde_json::json!("server"));
        assert_eq!(body["configurable"], serde_json::json!(false));

        // PUT can't change the fixed server storage mode → 400, never 501.
        let res = app
            .oneshot(
                Request::put("/api/v1/storage-mode")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"mode":"local"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    /// STT is implemented on the server (cloud Deepgram). The local-Whisper
    /// model catalog is reported as unavailable via a structured 200, NOT a 501.
    #[tokio::test]
    async fn stt_models_report_unavailable_not_501() {
        let (_dir, app) = test_app("tok");
        let res = app
            .oneshot(
                Request::get("/api/v1/stt/models")
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        assert_eq!(body["available"], serde_json::json!(false));
    }

    /// 1:1 call audio (mute/volume) is client-side only → documented 501 with
    /// an explanation, even though call *signaling* is implemented.
    #[tokio::test]
    async fn call_audio_endpoints_document_501() {
        let (_dir, app) = test_app("tok");
        for path in [
            "/api/v1/accounts/a1/calls/mute",
            "/api/v1/accounts/a1/calls/volume",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::post(path)
                        .header("Authorization", "Bearer tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_IMPLEMENTED, "{path}");
            let body = body_json(res).await;
            assert!(
                body["error"].as_str().unwrap().contains("client-side"),
                "expected client-side audio explanation, got {body}"
            );
        }
    }

    /// Call *signaling* routes are implemented (no longer 501): with a valid
    /// body but no live client for the account they resolve to 404, proving
    /// the request reached the handler instead of a stub.
    #[tokio::test]
    async fn call_signaling_routes_are_implemented() {
        let (_dir, app) = test_app("tok");
        let cases = [
            (
                "/api/v1/accounts/a1/calls/request",
                r#"{"userId":42,"isVideo":false}"#,
            ),
            ("/api/v1/accounts/a1/group-calls", r#"{"chatId":42}"#),
        ];
        for (path, json) in cases {
            let res = app
                .clone()
                .oneshot(
                    Request::post(path)
                        .header("Authorization", "Bearer tok")
                        .header("content-type", "application/json")
                        .body(Body::from(json))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
            assert_ne!(res.status(), StatusCode::NOT_IMPLEMENTED, "{path}");
        }
    }

    /// The audit/policy layer maps every /calls/* and /group-calls/* path to
    /// the `calls:use` scope (see policy.rs) — here we assert OpenAPI advertises
    /// the call surface as live (op-style) rather than as 501 stubs.
    #[tokio::test]
    async fn openapi_advertises_call_signaling() {
        let (_dir, app) = test_app("tok");
        let res = app
            .oneshot(
                Request::get("/api/v1/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let doc = body_json(res).await;
        let request = &doc["paths"]["/api/v1/accounts/{acc}/calls/request"]["post"];
        assert!(
            request["responses"]["200"].is_object(),
            "calls/request should be 200/live"
        );
        assert!(request["responses"]["501"].is_null());
        // Audio-only endpoints stay documented 501.
        let mute = &doc["paths"]["/api/v1/accounts/{acc}/calls/mute"]["post"];
        assert!(mute["responses"]["501"].is_object(), "calls/mute stays 501");
    }

    #[tokio::test]
    async fn unknown_account_is_404_after_claim() {
        let (_dir, app) = test_app("tok");
        // Account gets claimed on first touch, but no client exists -> 404.
        let res = app
            .oneshot(
                Request::get("/api/v1/accounts/nope/chats")
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn graphql_post_requires_auth_and_executes() {
        let (_dir, app) = test_app("tok");

        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/graphql")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"query":"{ accounts { accountId } }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = app
            .oneshot(
                Request::post("/api/v1/graphql")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"query":"{ accounts { accountId } }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body_json(res).await,
            serde_json::json!({ "data": { "accounts": [] } })
        );
    }

    #[tokio::test]
    async fn graphql_sdl_is_public() {
        let (_dir, app) = test_app("tok");
        let res = app
            .oneshot(
                Request::get("/api/v1/graphql/sdl")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let sdl = String::from_utf8(body.to_vec()).unwrap();
        assert!(sdl.contains("messageReceived"));
    }

    #[tokio::test]
    async fn playground_is_gated_by_option() {
        let (_dir, app) = test_app("tok");
        let res = app
            .oneshot(
                Request::get("/api/v1/graphql/playground")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        // With the dev flag on, the page is served.
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(TelegramClientManager::with_key_provider(
            dir.path().join("sessions"),
            1,
            "hash".into(),
            Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                dir.path().join("master.key"),
            )),
        ));
        let mut options = ServerOptions::new(
            AuthMode::EmbeddedLocal {
                token: "tok".into(),
            },
            dir.path().join("data"),
        );
        options.graphql_playground = true;
        let ctx = build_context(manager, options).unwrap();
        let app = build_router(ctx);
        let res = app
            .oneshot(
                Request::get("/api/v1/graphql/playground")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    async fn create_agent_key(app: &axum::Router, scopes: &[&str]) -> (String, String) {
        let body = serde_json::json!({ "name": "test-bot", "scopes": scopes }).to_string();
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/agent-keys")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let json = body_json(res).await;
        (
            json["id"].as_str().unwrap().to_string(),
            json["secret"].as_str().unwrap().to_string(),
        )
    }

    #[tokio::test]
    async fn agent_key_scopes_enforced_end_to_end() {
        let (_dir, app) = test_app("tok");
        let (_id, secret) = create_agent_key(&app, &["accounts:read", "chats:read"]).await;

        // In-scope read works (empty account list).
        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/accounts")
                    .header("Authorization", format!("Bearer {secret}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Out-of-scope mutation is rejected with the missing scope named.
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/accounts/a1/chats/5/messages")
                    .header("Authorization", format!("Bearer {secret}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"text":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(body_json(res).await["error"]
            .as_str()
            .unwrap()
            .contains("messages:send"));

        // Agents still cannot manage keys or read the audit log. (GraphQL is
        // now allowed with per-resolver scope enforcement — see
        // `graphql_respects_agent_scopes`.)
        for (method, path) in [("GET", "/api/v1/agent-keys"), ("GET", "/api/v1/audit")] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("Authorization", format!("Bearer {secret}"))
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method} {path}");
        }
    }

    /// POST a GraphQL query with the given bearer; returns the JSON body.
    /// GraphQL always answers 200 (errors live in the `errors` array).
    async fn graphql_query(app: &axum::Router, bearer: &str, query: &str) -> serde_json::Value {
        let body = serde_json::json!({ "query": query }).to_string();
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/graphql")
                    .header("Authorization", format!("Bearer {bearer}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        body_json(res).await
    }

    #[tokio::test]
    async fn graphql_respects_agent_scopes() {
        let (_dir, app) = test_app("tok");
        let (_id, reader) = create_agent_key(&app, &["accounts:read"]).await;

        // In-scope query runs: the accounts list resolves (empty here).
        let json = graphql_query(&app, &reader, "{ accounts { accountId } }").await;
        assert!(json.get("errors").is_none(), "unexpected errors: {json}");
        assert_eq!(json["data"]["accounts"], serde_json::json!([]));

        // A query the key lacks the scope for is rejected, naming the scope.
        let json = graphql_query(&app, &reader, r#"{ chats(accountId: "a1") { id } }"#).await;
        let msg = json["errors"][0]["message"].as_str().unwrap();
        assert!(
            msg.contains("chats:read"),
            "expected scope error, got: {msg}"
        );

        // A mutation the key lacks the scope for is rejected too.
        let json = graphql_query(
            &app,
            &reader,
            r#"mutation { sendMessage(accountId: "a1", chatId: 5, text: "hi") { id } }"#,
        )
        .await;
        let msg = json["errors"][0]["message"].as_str().unwrap();
        assert!(
            msg.contains("messages:send"),
            "expected scope error, got: {msg}"
        );
    }

    #[tokio::test]
    async fn graphql_respects_agent_account_allowlist() {
        let (_dir, app) = test_app("tok");

        // A key restricted to acc-allowed holding chats:read.
        let body = serde_json::json!({
            "name": "scoped-bot",
            "scopes": ["chats:read"],
            "accountIds": ["acc-allowed"],
        })
        .to_string();
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/agent-keys")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let secret = body_json(res).await["secret"].as_str().unwrap().to_string();

        // Targeting a non-listed account via GraphQL hits the allowlist gate.
        let json =
            graphql_query(&app, &secret, r#"{ chats(accountId: "acc-other") { id } }"#).await;
        let msg = json["errors"][0]["message"].as_str().unwrap();
        assert!(
            msg.contains("allowlist"),
            "expected allowlist error, got: {msg}"
        );

        // The listed account clears the scope + allowlist gates (it then fails
        // later for the missing client, never with a scope/allowlist error).
        let json = graphql_query(
            &app,
            &secret,
            r#"{ chats(accountId: "acc-allowed") { id } }"#,
        )
        .await;
        if let Some(err) = json.get("errors") {
            let msg = err[0]["message"].as_str().unwrap();
            assert!(
                !msg.contains("scope") && !msg.contains("allowlist"),
                "listed account blocked by gate: {msg}"
            );
        }
    }

    /// STT transcribe-by-reference targets an account via the JSON body, not
    /// the URL path, so the path-based allowlist gate in `policy.rs` can't see
    /// it — the `/stt/transcribe` handler enforces the allowlist itself. A key
    /// scoped to one account must not transcribe another account's voice
    /// message, even with `stt:use`.
    #[tokio::test]
    async fn stt_transcribe_respects_agent_account_allowlist() {
        let (_dir, app) = test_app("tok");

        // A key allowed only on acc-allowed, holding stt:use.
        let body = serde_json::json!({
            "name": "stt-bot",
            "scopes": ["stt:use"],
            "accountIds": ["acc-allowed"],
        })
        .to_string();
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/agent-keys")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let secret = body_json(res).await["secret"].as_str().unwrap().to_string();

        // Transcribing a voice message in a NON-listed account is blocked by
        // the allowlist gate before any Telegram work happens.
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/stt/transcribe")
                    .header("Authorization", format!("Bearer {secret}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"accountId":"acc-other","chatId":5,"messageId":9}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(body_json(res).await["error"]
            .as_str()
            .unwrap()
            .contains("allowlist"));
    }

    /// SSE `/events` is not under `/accounts/{acc}/…`, so the path-based
    /// allowlist gate can't see it — the handler enforces the agent allowlist
    /// itself. A key scoped to one account must not stream another's events.
    #[tokio::test]
    async fn sse_events_respects_agent_account_allowlist() {
        let (_dir, app) = test_app("tok");

        // A key allowed only on acc-allowed, holding events:read.
        let body = serde_json::json!({
            "name": "sse-bot",
            "scopes": ["events:read"],
            "accountIds": ["acc-allowed"],
        })
        .to_string();
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/agent-keys")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let secret = body_json(res).await["secret"].as_str().unwrap().to_string();

        // A non-listed account is rejected up-front (not a silent empty stream).
        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/events?account=acc-other")
                    .header("Authorization", format!("Bearer {secret}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // The listed account opens the stream.
        let res = app
            .oneshot(
                Request::get("/api/v1/events?account=acc-allowed")
                    .header("Authorization", format!("Bearer {secret}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    /// Credential management is human-session-only and the global default is
    /// admin-only. Critically, an agent key whose owner (`local`) is an admin
    /// must NOT inherit admin/credential rights — admin privileges never leak
    /// to agent keys.
    #[tokio::test]
    async fn telegram_credentials_human_only_and_admin_gated() {
        let (_dir, app) = test_app("tok");
        let creds = r#"{"apiId":111,"apiHash":"abcdef0123456789"}"#;

        // Human local session (admin in embedded mode) sets the global default.
        let res = app
            .clone()
            .oneshot(
                Request::put("/api/v1/admin/telegram/credentials")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(creds))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Human sets their OWN per-user creds; GET reflects source=user.
        let res = app
            .clone()
            .oneshot(
                Request::put("/api/v1/telegram/credentials")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"apiId":222,"apiHash":"fedcba9876543210"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/telegram/credentials")
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(res).await;
        assert_eq!(body["source"], serde_json::json!("user"));
        assert_eq!(body["apiId"], serde_json::json!(222));
        assert_eq!(body["isAdmin"], serde_json::json!(true));

        // An agent key (owner = local, an admin) is BLOCKED from both the admin
        // route and credential management — admin/cred rights don't leak to keys.
        let (_id, secret) = create_agent_key(&app, &["telegram:login"]).await;
        for path in [
            "/api/v1/admin/telegram/credentials",
            "/api/v1/telegram/credentials",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::put(path)
                        .header("Authorization", format!("Bearer {secret}"))
                        .header("content-type", "application/json")
                        .body(Body::from(creds))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}");
        }
    }

    /// The web build authenticates via an HttpOnly session cookie. Safe methods
    /// need no CSRF token; state-changing methods require a matching
    /// double-submit CSRF token (the cookie is auto-sent cross-site, the header
    /// is not — so requiring the header defeats CSRF).
    #[tokio::test]
    async fn cookie_session_auth_with_csrf() {
        let (_dir, app) = test_app("tok");

        // GET with the session cookie authenticates (safe method, no CSRF).
        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/accounts")
                    .header("cookie", "vasya_token=tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let creds = r#"{"apiId":1,"apiHash":"abcdef0123456789"}"#;

        // Cookie-authed mutation WITHOUT a CSRF token is rejected.
        let res = app
            .clone()
            .oneshot(
                Request::put("/api/v1/telegram/credentials")
                    .header("cookie", "vasya_token=tok")
                    .header("content-type", "application/json")
                    .body(Body::from(creds))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Matching double-submit CSRF token → passes.
        let res = app
            .clone()
            .oneshot(
                Request::put("/api/v1/telegram/credentials")
                    .header("cookie", "vasya_token=tok; vasya_csrf=csrf-abc")
                    .header("x-csrf-token", "csrf-abc")
                    .header("content-type", "application/json")
                    .body(Body::from(creds))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Wrong CSRF token → rejected.
        let res = app
            .oneshot(
                Request::put("/api/v1/telegram/credentials")
                    .header("cookie", "vasya_token=tok; vasya_csrf=csrf-abc")
                    .header("x-csrf-token", "WRONG")
                    .header("content-type", "application/json")
                    .body(Body::from(creds))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn split_destructive_scopes_enforced() {
        let (_dir, app) = test_app("tok");

        // A key with login + chat-create but NOT the new destructive scopes
        // can no longer log out an account or delete a chat.
        let (_id, secret) = create_agent_key(&app, &["telegram:login", "chats:write"]).await;

        let forbidden = |method: &'static str, path: &'static str, want_scope: &'static str| {
            let app = app.clone();
            let secret = secret.clone();
            async move {
                let res = app
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(path)
                            .header("Authorization", format!("Bearer {secret}"))
                            .header("content-type", "application/json")
                            .body(Body::from("{}"))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method} {path}");
                assert!(
                    body_json(res).await["error"]
                        .as_str()
                        .unwrap()
                        .contains(want_scope),
                    "{method} {path} should name {want_scope}"
                );
            }
        };

        // DELETE account now needs accounts:delete, not telegram:login.
        forbidden("DELETE", "/api/v1/accounts/a1", "accounts:delete").await;
        // DELETE chat now needs chats:delete, not chats:write.
        forbidden("DELETE", "/api/v1/accounts/a1/chats/5", "chats:delete").await;
        // Forward now needs messages:forward, not messages:send.
        let (_id, send_only) = create_agent_key(&app, &["messages:send"]).await;
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/accounts/a1/messages/forward")
                    .header("Authorization", format!("Bearer {send_only}"))
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(body_json(res).await["error"]
            .as_str()
            .unwrap()
            .contains("messages:forward"));

        // A key that DOES hold the destructive scope clears the scope gate
        // (it then fails later for the missing account, never with a scope error).
        let (_id, deleter) = create_agent_key(&app, &["accounts:delete"]).await;
        let res = app
            .oneshot(
                Request::delete("/api/v1/accounts/a1")
                    .header("Authorization", format!("Bearer {deleter}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        if status == StatusCode::FORBIDDEN {
            let err = body_json(res).await["error"].as_str().unwrap().to_string();
            assert!(!err.contains("scope"), "scope gate should pass, got: {err}");
        }
    }

    #[tokio::test]
    async fn per_account_allowlist_enforced() {
        let (_dir, app) = test_app("tok");

        // Create a key restricted to a single account via the allowlist.
        let body = serde_json::json!({
            "name": "scoped-bot",
            "scopes": ["chats:read"],
            "accountIds": ["acc-allowed"],
        })
        .to_string();
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/agent-keys")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let json = body_json(res).await;
        assert_eq!(
            json["accountIds"].as_array().unwrap()[0].as_str().unwrap(),
            "acc-allowed"
        );
        let secret = json["secret"].as_str().unwrap().to_string();

        // A non-listed account is rejected with the allowlist error.
        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/accounts/acc-other/chats")
                    .header("Authorization", format!("Bearer {secret}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(body_json(res).await["error"]
            .as_str()
            .unwrap()
            .contains("allowlist"));

        // The listed account clears the allowlist gate (no allowlist error).
        let res = app
            .oneshot(
                Request::get("/api/v1/accounts/acc-allowed/chats")
                    .header("Authorization", format!("Bearer {secret}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if res.status() == StatusCode::FORBIDDEN {
            let err = body_json(res).await["error"].as_str().unwrap().to_string();
            assert!(!err.contains("allowlist"), "listed account blocked: {err}");
        }
    }

    #[tokio::test]
    async fn message_actions_have_own_scopes_and_validate_input() {
        let (_dir, app) = test_app("tok");
        let (_id, plain) = create_agent_key(&app, &["messages:send"]).await;
        let call = |method: &str, path: &str, key: &str, body: &str| {
            Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        // messages:send alone covers none of the new actions
        for (m, p, b, scope) in [
            ("PUT", "/api/v1/accounts/a/chats/1/messages/5", "{\"text\":\"x\"}", "messages:edit"),
            ("POST", "/api/v1/accounts/a/chats/1/messages/5/pin", "{}", "messages:edit"),
            ("DELETE", "/api/v1/accounts/a/chats/1/messages/5/pin", "", "messages:edit"),
            ("POST", "/api/v1/accounts/a/chats/1/messages/delete", "{\"messageIds\":[5]}", "messages:delete"),
        ] {
            let res = app.clone().oneshot(call(m, p, &plain, b)).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{m} {p}");
            assert!(body_json(res).await["error"].as_str().unwrap().contains(scope), "{m} {p}");
        }
        // with the scopes, bad input is a 400 before any Telegram call
        let (_id, full) = create_agent_key(&app, &["messages:edit", "messages:delete"]).await;
        for (m, p, b) in [
            ("PUT", "/api/v1/accounts/a/chats/1/messages/5", "{\"text\":\"  \"}"),
            ("POST", "/api/v1/accounts/a/chats/1/messages/delete", "{\"messageIds\":[]}"),
            ("POST", "/api/v1/accounts/a/chats/1/messages/delete", "{\"messageIds\":[0]}"),
        ] {
            let res = app.clone().oneshot(call(m, p, &full, b)).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{m} {p}");
        }
        let many = format!("{{\"messageIds\":{:?}}}", (1..=101).collect::<Vec<i32>>());
        let res = app.clone().oneshot(call("POST", "/api/v1/accounts/a/chats/1/messages/delete", &full, &many)).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn revoked_agent_key_is_unauthorized() {
        let (_dir, app) = test_app("tok");
        let (id, secret) = create_agent_key(&app, &["accounts:read"]).await;

        let res = app
            .clone()
            .oneshot(
                Request::delete(format!("/api/v1/agent-keys/{id}"))
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        let res = app
            .oneshot(
                Request::get("/api/v1/accounts")
                    .header("Authorization", format!("Bearer {secret}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn audit_records_mutations_with_agent_identity() {
        let (_dir, app) = test_app("tok");
        let (id, secret) = create_agent_key(&app, &["folders:write", "folders:read"]).await;

        // Agent performs a mutation (folder save claims acc + writes file).
        let folder = serde_json::json!({
            "id": "f1", "account_id": "acc-a", "name": "Work", "icon": null,
            "included_chat_types": [], "excluded_chat_types": [],
            "included_chat_ids": [], "excluded_chat_ids": [], "sort_order": 1
        });
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/accounts/acc-a/folders")
                    .header("Authorization", format!("Bearer {secret}"))
                    .header("content-type", "application/json")
                    .body(Body::from(folder.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        // The audit log has the row, attributed to the agent key.
        let res = app
            .oneshot(
                Request::get("/api/v1/audit?limit=10")
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let entries = body_json(res).await;
        let entry = entries
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "/api/v1/accounts/acc-a/folders")
            .expect("audit row for the mutation");
        assert_eq!(entry["method"], "POST");
        assert_eq!(entry["status"], 204);
        assert_eq!(entry["agentKeyId"], id.as_str());
        assert_eq!(entry["userId"], "local");
    }

    #[tokio::test]
    async fn idempotency_key_replays_response() {
        let (_dir, app) = test_app("tok");
        let folder = serde_json::json!({
            "id": "f1", "account_id": "acc-b", "name": "Inbox", "icon": null,
            "included_chat_types": [], "excluded_chat_types": [],
            "included_chat_ids": [], "excluded_chat_ids": [], "sort_order": 1
        })
        .to_string();

        let request = |app: &axum::Router| {
            app.clone().oneshot(
                Request::post("/api/v1/accounts/acc-b/folders")
                    .header("Authorization", "Bearer tok")
                    .header("content-type", "application/json")
                    .header("Idempotency-Key", "same-key-123")
                    .body(Body::from(folder.clone()))
                    .unwrap(),
            )
        };

        let first = request(&app).await.unwrap();
        assert_eq!(first.status(), StatusCode::NO_CONTENT);
        assert!(first.headers().get("idempotency-replayed").is_none());

        let second = request(&app).await.unwrap();
        assert_eq!(second.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            second
                .headers()
                .get("idempotency-replayed")
                .map(|v| v.to_str().unwrap()),
            Some("true")
        );
    }

    #[tokio::test]
    async fn agent_mutation_quota_is_stricter() {
        // Tight agent quota: a single mutation, then 429 — while the human
        // limiter (default burst 10) would still allow more.
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(TelegramClientManager::with_key_provider(
            dir.path().join("sessions"),
            1,
            "hash".into(),
            Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                dir.path().join("master.key"),
            )),
        ));
        let mut options = ServerOptions::new(
            AuthMode::EmbeddedLocal {
                token: "tok".into(),
            },
            dir.path().join("data"),
        );
        options.agent_rate_limit = rate_limit::RateLimitConfig {
            capacity: 1,
            refill_every: std::time::Duration::from_secs(60),
        };
        let app = build_router(build_context(manager, options).unwrap());
        let (_id, secret) = create_agent_key(&app, &["folders:write"]).await;

        let folder = |id: &str| {
            serde_json::json!({
                "id": id, "account_id": "acc-c", "name": "x", "icon": null,
                "included_chat_types": [], "excluded_chat_types": [],
                "included_chat_ids": [], "excluded_chat_ids": [], "sort_order": 1
            })
            .to_string()
        };

        let send = |app: &axum::Router, body: String| {
            app.clone().oneshot(
                Request::post("/api/v1/accounts/acc-c/folders")
                    .header("Authorization", format!("Bearer {secret}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        assert_eq!(
            send(&app, folder("f1")).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let res = send(&app, folder("f2")).await.unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(res.headers().get("retry-after").is_some());
    }

    #[tokio::test]
    async fn media_topic_and_voice_headers_are_validated_before_telegram() {
        let (_dir, app) = test_app("tok");
        for (topic, voice, mime, expected) in [
            ("-1", "false", "image/png", StatusCode::BAD_REQUEST),
            (
                "42",
                "true",
                "application/octet-stream",
                StatusCode::BAD_REQUEST,
            ),
            ("42", "true", "audio/ogg", StatusCode::NOT_FOUND),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post("/api/v1/accounts/missing/chats/123/media")
                        .header("Authorization", "Bearer tok")
                        .header("x-file-name", "voice.ogg")
                        .header("x-topic-id", topic)
                        .header("x-voice", voice)
                        .header("x-mime-type", mime)
                        .body(Body::from("audio"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn credentials_status_reflects_manager() {
        let (_dir, app) = test_app("tok");
        let res = app
            .oneshot(
                Request::get("/api/v1/telegram/credentials")
                    .header("Authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await["configured"], true);
    }

    #[cfg(feature = "automation")]
    mod automation_tests {
        use super::*;
        use axum::{routing::{get, post}, Json};
        use serde_json::json;

        use vasya_channel_automation::service::HttpService;

        const TOKEN: &str = "service-token-0123456789";

        /// A stand-in for the network's service with one signed-in account and one new message.
        async fn service(network: &str) -> HttpService {
            let network = vasya_channel_automation::network(network).unwrap();
            let (first, second) = (format!("{}-1", network.id), format!("{}-2", network.id));
            let account = json!({ "account": first, "name": "Me", "handle": "me", "status": "ready", "error": null });
            let event = json!({ "account": first, "conversation": "2-a",
                "message": { "id": "1700000000000.1", "sender": { "id": "7", "handle": "ada", "name": "Ada" }, "text": "Hi" } });
            let app = axum::Router::new()
                .route(
                    "/accounts",
                    get(move || async move { Json(json!({ "accounts": [account] })) })
                        .post(move || async move { (StatusCode::ACCEPTED, Json(json!({ "account": second, "status": "signing_in" }))) }),
                )
                .route(
                    "/accounts/{account}/conversations/2-a/messages",
                    post(|| async { (StatusCode::BAD_GATEWAY, Json(json!({ "status": "uncertain", "message": null }))) }),
                )
                .route("/publishing", get(|| async { Json(json!({ "publishing": { "max_text": 280 } })) }))
                .route(
                    "/accounts/{account}/posts",
                    get(|uri: axum::http::Uri| async move { Json(json!({ "posts": [uri.query()] })) })
                        // Answers with what it was sent, to show that the form came through whole.
                        .post(|headers: axum::http::HeaderMap, body: axum::body::Body| async move {
                            let size = body.collect().await.unwrap().to_bytes().len();
                            (StatusCode::ACCEPTED, Json(json!({ "status": "preparing", "type": headers["content-type"].to_str().unwrap(), "size": size })))
                        }),
                )
                .route("/accounts/{account}/posts/{request}", get(|| async { Json(json!({ "status": "published", "url": "https://example.com/1" })) }))
                .route(
                    "/events",
                    get(move |uri: axum::http::Uri| async move {
                        if !uri.query().unwrap_or_default().contains("after=&") {
                            std::future::pending::<()>().await;
                        }
                        Json(json!({ "events": [event], "cursor": "r-1", "reset": false }))
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            HttpService::new(network, &base, TOKEN).unwrap()
        }

        fn context(auth: AuthMode, services: Vec<HttpService>) -> (tempfile::TempDir, Arc<ServerContext>) {
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"),
                1,
                "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(dir.path().join("master.key"))),
            ));
            let mut options = ServerOptions::new(auth, dir.path().join("data"));
            options.automation = services;
            let ctx = build_context(manager, options).unwrap();
            (dir, ctx)
        }

        async fn every_service() -> Vec<HttpService> {
            let mut services = Vec::new();
            for network in vasya_channel_automation::NETWORKS {
                services.push(service(network.id).await);
            }
            services
        }

        fn embedded() -> AuthMode {
            AuthMode::EmbeddedLocal { token: "tok".into() }
        }

        async fn call(app: &axum::Router, token: &str, method: &str, path: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) })
                .unwrap();
            let res = app.clone().oneshot(request).await.unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        }

        #[tokio::test]
        async fn the_owner_manages_accounts_and_an_agent_key_does_not() {
            let (_dir, ctx) = context(embedded(), every_service().await);
            let app = build_router(ctx);
            let none = serde_json::Value::Null;
            for network in vasya_channel_automation::NETWORKS.iter().map(|n| n.id) {
                let (first, second) = (format!("{network}-1"), format!("{network}-2"));
                let path = format!("/api/v1/{network}/accounts");
                let (status, list) = call(&app, "tok", "GET", &path, none.clone()).await;
                assert_eq!((status, list[0]["account_id"].as_str(), list[0]["status"].as_str()), (StatusCode::OK, Some(first.as_str()), Some("ready")));
                let (status, added) = call(&app, "tok", "POST", &path, none.clone()).await;
                assert_eq!((status, added["account_id"].as_str()), (StatusCode::OK, Some(second.as_str())));
                let (status, own) = call(&app, "tok", "GET", &format!("/api/v1/providers/{network}/accounts"), none.clone()).await;
                assert_eq!(status, StatusCode::OK);
                assert!(own.to_string().contains(&first) && !own.to_string().contains(&second), "{own}");
            }

            let key = json!({ "name": "bot", "scopes": ["messages:read", "messages:send"] });
            let (_, key) = call(&app, "tok", "POST", "/api/v1/agent-keys", key).await;
            let agent = key["secret"].as_str().unwrap();
            for network in vasya_channel_automation::NETWORKS.iter().map(|n| n.id) {
                for (method, path) in [
                    ("GET", format!("/api/v1/{network}/accounts")),
                    ("POST", format!("/api/v1/{network}/accounts")),
                    ("POST", format!("/api/v1/{network}/accounts/{network}-1/login")),
                    ("DELETE", format!("/api/v1/{network}/accounts/{network}-1")),
                    ("GET", format!("/api/v1/{network}/publishing")),
                    ("GET", format!("/api/v1/{network}/accounts/{network}-1/posts")),
                    ("POST", format!("/api/v1/{network}/accounts/{network}-1/posts?public=true")),
                ] {
                    assert_eq!(call(&app, agent, method, &path, none.clone()).await.0, StatusCode::FORBIDDEN, "{method} {path}");
                }
            }
        }

        #[tokio::test]
        async fn an_unconfirmed_send_tells_the_person_to_check_first() {
            let (_dir, ctx) = context(embedded(), vec![service("x").await]);
            let path = "/api/v1/providers/x/accounts/x-1/chats/2-a/messages";
            let (status, body) = call(&build_router(ctx), "tok", "POST", path, json!({ "text": "Hi" })).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            let error = body["error"].as_str().unwrap();
            assert!(error.starts_with("X did not confirm") && error.contains("may have been sent"), "{body}");
        }

        #[tokio::test]
        async fn a_public_reply_goes_out_only_when_the_sender_says_it_is_public() {
            let (_dir, ctx) = context(embedded(), vec![service("youtube").await, service("x").await]);
            let app = build_router(ctx);
            let path = "/api/v1/providers/youtube/accounts/youtube-1/chats/2-a/messages";
            for body in [json!({ "text": "Hi" }), json!({ "text": "Hi", "public": false })] {
                let (status, body) = call(&app, "tok", "POST", path, body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert!(body["error"].as_str().unwrap().contains("published for everyone"), "{body}");
            }
            // The stand-in leaves every send unconfirmed, so this answer means that the text reached it.
            let (status, _) = call(&app, "tok", "POST", path, json!({ "text": "Hi", "public": true })).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            let (_, list) = call(&app, "tok", "GET", "/api/v1/providers", serde_json::Value::Null).await;
            let public = |id: &str| list.as_array().unwrap().iter().find(|p| p["id"] == id).unwrap()["capabilities"].to_string().contains("public");
            assert!(public("youtube") && !public("x"), "{list}");
        }

        #[tokio::test]
        async fn a_post_goes_out_whole_and_only_when_confirmed() {
            let (_dir, ctx) = context(embedded(), vec![service("x").await]);
            let app = build_router(ctx);
            let none = serde_json::Value::Null;
            let (_, found) = call(&app, "tok", "GET", "/api/v1/x/publishing", none.clone()).await;
            assert_eq!(found["publishing"]["max_text"], 280);

            // Larger than any body the server reads itself.
            let size = routes::MEDIA_BODY_LIMIT + 1;
            let publish = |query: &str, kind: &str, size: usize| {
                let request = Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/x/accounts/x-1/posts{query}"))
                    .header("Authorization", "Bearer tok")
                    .header("content-type", kind)
                    .body(Body::from(vec![b'a'; size]))
                    .unwrap();
                app.clone().oneshot(request)
            };
            let form = "multipart/form-data; boundary=b";
            for (query, kind) in [("", form), ("?public=false", form), ("?public=true", "application/json")] {
                assert_eq!(publish(query, kind, 1).await.unwrap().status(), StatusCode::BAD_REQUEST, "{query} {kind}");
            }
            let res = publish("?public=true", form, size).await.unwrap();
            assert_eq!(res.status(), StatusCode::ACCEPTED);
            let answer: serde_json::Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
            assert_eq!(answer, json!({ "status": "preparing", "type": form, "size": size }));

            let (_, list) = call(&app, "tok", "GET", "/api/v1/x/accounts/x-1/posts?limit=5", none.clone()).await;
            assert_eq!(list, json!({ "posts": ["limit=5"] }));
            let (_, post) = call(&app, "tok", "GET", "/api/v1/x/accounts/x-1/posts/r-1", none).await;
            assert_eq!(post["url"], "https://example.com/1");
        }

        #[tokio::test]
        async fn each_network_announces_messages_under_its_own_name() {
            let (_dir, ctx) = context(embedded(), every_service().await);
            let mut bus = ctx.events.subscribe();
            for provider in &ctx.automation {
                provider.start();
            }
            let mut seen = Vec::new();
            while seen.len() < vasya_channel_automation::NETWORKS.len() {
                let event = tokio::time::timeout(std::time::Duration::from_secs(5), bus.recv()).await.unwrap().unwrap();
                assert_eq!(event.payload["message"]["text"], "Hi");
                seen.push(format!("{} {} {}", event.name, event.payload["provider"].as_str().unwrap(), event.payload["accountId"].as_str().unwrap()));
            }
            let mut expected: Vec<_> = vasya_channel_automation::NETWORKS.iter().map(|n| format!("{0}:new-message {0} {0}-1", n.id)).collect();
            seen.sort();
            expected.sort();
            assert_eq!(seen, expected);
        }

        #[tokio::test]
        async fn the_api_description_lists_every_network() {
            let doc = openapi::openapi_json().await.0;
            for network in vasya_channel_automation::NETWORKS {
                assert!(doc["paths"][format!("/api/v1/{}/accounts/{{acc}}/login", network.id)]["post"].is_object(), "{}", network.id);
            }
        }

        #[tokio::test]
        async fn it_is_off_without_the_service_and_on_a_server_with_many_users() {
            let (_dir, ctx) = context(AuthMode::Jwt { secret: "s".repeat(32) }, vec![service("linkedin").await]);
            assert!(ctx.automation.is_empty());
            // One network is configured, the other one is not.
            let (_dir, ctx) = context(embedded(), vec![service("linkedin").await]);
            let (status, body) = call(&build_router(ctx), "tok", "GET", "/api/v1/x/accounts", serde_json::Value::Null).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
            assert!(body["error"].as_str().unwrap().contains("VASYA_X_URL"), "{body}");
        }
    }

    #[cfg(feature = "discord")]
    mod discord_tests {
        use super::*;
        use async_trait::async_trait;
        use std::sync::Mutex;
        use vasya_channel_discord::api::{BotInfo, ChannelInfo, DiscordApi};
        use vasya_channel_discord::gateway::{Gateway, GatewayEvent, Sink};
        use vasya_channel_discord::inbox::Msg;

        fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut out = vec![];
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(walk(&p));
                } else {
                    out.push(p);
                }
            }
            out
        }

        fn msg(id: u64, channel: u64, author: u64, text: &str) -> Msg {
            Msg {
                id,
                channel,
                guild: Some(9),
                author_id: author,
                author: format!("user{author}"),
                bot: author == 77,
                text: text.into(),
                ts: 1_700_000_000 + id as i64,
                mentions: vec![],
                reply_to_author: None,
                has_media: false,
            }
        }

        #[derive(Default)]
        struct FakeApi {
            posted: Mutex<Vec<(u64, String)>>,
        }
        #[async_trait]
        impl DiscordApi for FakeApi {
            async fn me(&self, token: &str) -> Result<BotInfo, String> {
                if token == "bot-secret-token" {
                    Ok(BotInfo { id: 77, name: "newsbot".into() })
                } else {
                    Err("Discord rejected the token".into())
                }
            }
            async fn channels(&self, _: &str) -> Result<Vec<ChannelInfo>, String> {
                Ok(vec![ChannelInfo { id: 500, guild_id: 9, guild_name: "Home".into(), name: "news".into() }])
            }
            async fn messages(&self, _: &str, channel: u64, _: Option<u64>, _: u16) -> Result<Vec<Msg>, String> {
                Ok(vec![msg(10, channel, 5, "hi")])
            }
            async fn post(&self, _: &str, channel: u64, text: &str, _: Option<u64>) -> Result<Msg, String> {
                self.posted.lock().unwrap().push((channel, text.to_string()));
                Ok(msg(900, channel, 77, text))
            }
        }

        #[derive(Default)]
        struct Manual(Mutex<Vec<Sink>>);
        impl Gateway for Manual {
            fn start(&self, _: String, sink: Sink) -> tokio::task::AbortHandle {
                self.0.lock().unwrap().push(sink);
                tokio::spawn(std::future::pending::<()>()).abort_handle()
            }
        }

        fn app() -> (tempfile::TempDir, axum::Router, Arc<FakeApi>, Arc<Manual>, Arc<ServerContext>) {
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"),
                1,
                "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                    dir.path().join("master.key"),
                )),
            ));
            let mut options = ServerOptions::new(
                AuthMode::EmbeddedLocal { token: "tok".into() },
                dir.path().join("data"),
            );
            let api = Arc::new(FakeApi::default());
            let gw = Arc::new(Manual::default());
            options.discord_api = Some(api.clone());
            options.discord_gateway = Some(gw.clone());
            let ctx = build_context(manager, options).unwrap();
            (dir, build_router(ctx.clone()), api, gw, ctx)
        }

        fn req(method: &str, path: &str, body: Option<serde_json::Value>) -> Request<Body> {
            Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", "Bearer tok")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap()
        }

        async fn add(app: &axum::Router) -> String {
            let res = app
                .clone()
                .oneshot(req("POST", "/api/v1/discord/accounts", Some(serde_json::json!({ "token": "bot-secret-token" }))))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let added = body_json(res).await;
            assert_eq!(added["bot_name"], "newsbot");
            assert!(!added.to_string().contains("bot-secret-token"));
            added["account_id"].as_str().unwrap().to_string()
        }

        #[tokio::test]
        async fn bot_lifecycle_chats_send_and_token_encrypted_at_rest() {
            let (dir, app, api, _, _) = app();
            let res = app
                .clone()
                .oneshot(req("POST", "/api/v1/discord/accounts", Some(serde_json::json!({ "token": "wrong" }))))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "a rejected token is refused");
            let id = add(&app).await;

            let res = app.clone().oneshot(req("GET", "/api/v1/discord/accounts", None)).await.unwrap();
            let listed = body_json(res).await;
            assert_eq!(listed.as_array().unwrap().len(), 1);
            assert!(!listed.to_string().contains("bot-secret-token"));

            let mut found = 0;
            for entry in walk(&dir.path().join("data/discord")) {
                let bytes = std::fs::read(&entry).unwrap();
                assert!(!String::from_utf8_lossy(&bytes).contains("bot-secret-token"));
                found += 1;
            }
            assert_eq!(found, 2, "the account file and the sealed user list");

            let base = format!("/api/v1/providers/discord/accounts/{id}");
            let res = app.clone().oneshot(req("GET", &format!("{base}/chats"), None)).await.unwrap();
            let chats = body_json(res).await;
            assert_eq!(chats[0]["title"], "Home · #news");
            let res = app
                .clone()
                .oneshot(req("GET", &format!("{base}/chats/500/messages"), None))
                .await
                .unwrap();
            assert_eq!(body_json(res).await[0]["id"], "10");
            let res = app
                .clone()
                .oneshot(req("POST", &format!("{base}/chats/500/messages"), Some(serde_json::json!({ "text": "News!" }))))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(api.posted.lock().unwrap()[0], (500, "News!".to_string()));

            let res = app.clone().oneshot(req("DELETE", &format!("/api/v1/discord/accounts/{id}"), None)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let res = app.clone().oneshot(req("DELETE", &format!("/api/v1/discord/accounts/{id}"), None)).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn live_messages_reach_the_inbox_and_the_event_bus() {
            let (_dir, app, _, gw, ctx) = app();
            let id = add(&app).await;
            let mut events = ctx.events.subscribe();
            let sink = gw.0.lock().unwrap()[0].clone();
            let mut m = msg(100, 500, 5, "@newsbot when?");
            m.mentions = vec![77];
            sink(GatewayEvent::Message(m));
            let ev = events.recv().await.unwrap();
            assert_eq!(ev.name, "discord:new-message");
            assert_eq!(ev.payload["provider"], "discord");
            assert_eq!(ev.payload["chatId"], "500");

            let path = format!("/api/v1/providers/discord/accounts/{id}/inbox");
            let res = app.clone().oneshot(req("GET", &path, None)).await.unwrap();
            let inbox = body_json(res).await;
            assert_eq!(inbox[0]["reason"], "mention");
            assert_eq!(inbox[0]["message_id"], "100");

            let res = app
                .clone()
                .oneshot(req("PUT", &format!("/api/v1/discord/accounts/{id}/watch"), Some(serde_json::json!({ "channels": ["501"] }))))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(body_json(res).await["watch"][0], "501");
        }

        async fn agent_secret(app: &axum::Router, scopes: &[&str]) -> String {
            let body = serde_json::json!({ "name": "bot", "scopes": scopes });
            let res = app.clone().oneshot(req("POST", "/api/v1/agent-keys", Some(body))).await.unwrap();
            body_json(res).await["secret"].as_str().unwrap().to_string()
        }

        #[tokio::test]
        async fn agent_keys_cannot_manage_bots_but_can_read_the_inbox_and_post_with_scopes() {
            let (_dir, app, api, _, _) = app();
            let id = add(&app).await;
            let secret = agent_secret(&app, &["messages:read", "messages:send"]).await;
            let as_agent = |m: &str, p: &str, b: Option<serde_json::Value>| {
                let mut r = req(m, p, b);
                r.headers_mut().insert("Authorization", format!("Bearer {secret}").parse().unwrap());
                r
            };
            for (m, p, b) in [
                ("GET", "/api/v1/discord/accounts".to_string(), None),
                ("POST", "/api/v1/discord/accounts".to_string(), Some(serde_json::json!({ "token": "bot-secret-token" }))),
                ("DELETE", format!("/api/v1/discord/accounts/{id}"), None),
                ("PUT", format!("/api/v1/discord/accounts/{id}/watch"), Some(serde_json::json!({ "channels": [] }))),
            ] {
                let res = app.clone().oneshot(as_agent(m, &p, b)).await.unwrap();
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{m} {p}");
            }
            let res = app
                .clone()
                .oneshot(as_agent("GET", &format!("/api/v1/providers/discord/accounts/{id}/inbox"), None))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let res = app
                .clone()
                .oneshot(as_agent(
                    "POST",
                    &format!("/api/v1/providers/discord/accounts/{id}/chats/500/messages"),
                    Some(serde_json::json!({ "text": "Release 1.0 is out" })),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(api.posted.lock().unwrap().len(), 1);

            // Without the read scope the inbox is closed.
            let weak = agent_secret(&app, &["chats:read"]).await;
            let mut r = req("GET", &format!("/api/v1/providers/discord/accounts/{id}/inbox"), None);
            r.headers_mut().insert("Authorization", format!("Bearer {weak}").parse().unwrap());
            assert_eq!(app.clone().oneshot(r).await.unwrap().status(), StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn disabled_discord_provider_answers_404_and_keeps_accounts() {
            let (_dir, app, _, _, _) = app();
            let id = add(&app).await;
            let res = app.clone().oneshot(req("POST", "/api/v1/providers/discord/disable", None)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            for (m, p) in [
                ("GET", "/api/v1/discord/accounts".to_string()),
                ("GET", format!("/api/v1/providers/discord/accounts/{id}/inbox")),
                ("GET", format!("/api/v1/providers/discord/accounts/{id}/chats")),
            ] {
                let res = app.clone().oneshot(req(m, &p, None)).await.unwrap();
                assert_eq!(res.status(), StatusCode::NOT_FOUND, "{m} {p}");
            }
            app.clone().oneshot(req("POST", "/api/v1/providers/discord/enable", None)).await.unwrap();
            let res = app.clone().oneshot(req("GET", "/api/v1/discord/accounts", None)).await.unwrap();
            assert_eq!(body_json(res).await.as_array().unwrap().len(), 1);
        }

        #[test]
        fn encrypted_store_isolates_users_lists_them_and_binds_ciphertext_to_owner() {
            use vasya_channel_discord::{ConfigStore, DiscordConfig};
            let dir = tempfile::tempdir().unwrap();
            let keys = Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                dir.path().join("master.key"),
            ));
            let store = crate::discord::EncryptedStore::new(dir.path().join("discord"), keys);
            let cfg = DiscordConfig { token: "tok".into(), bot_id: 1, bot_name: "b".into(), watch: vec![] };
            let id = uuid::Uuid::new_v4().to_string();
            store.save("alice", &id, &cfg).unwrap();
            store.save("alice", &uuid::Uuid::new_v4().to_string(), &cfg).unwrap();
            store.save("bob", &uuid::Uuid::new_v4().to_string(), &cfg).unwrap();
            assert_eq!(store.users().unwrap(), vec!["alice".to_string(), "bob".to_string()]);
            assert_eq!(store.list("alice").unwrap().len(), 2);
            assert!(store.load("alice", &id).unwrap().is_some());
            assert!(store.load("bob", &id).unwrap().is_none());
            assert!(store.load("alice", "../../etc/passwd").is_err());
            // Alice's file copied into another user's directory does not decrypt.
            let src = store.list("alice").unwrap();
            assert!(!src.is_empty());
            let alice_file = walk(&dir.path().join("discord"))
                .into_iter()
                .find(|p| p.file_name().unwrap().to_string_lossy() == format!("{id}.enc"))
                .unwrap();
            let bob_dir = dir.path().join("discord/bobdir");
            std::fs::create_dir_all(&bob_dir).unwrap();
            std::fs::copy(&alice_file, bob_dir.join(format!("{id}.enc"))).unwrap();
            assert!(!store.delete("bob", &id).unwrap());
        }
    }

    #[cfg(feature = "email")]
    mod email_tests {
        use super::*;
        use async_trait::async_trait;
        use vasya_channel_email::{Envelope, MailBackend, MailConfig, RawMail};

        struct Fake;
        #[async_trait]
        impl MailBackend for Fake {
            async fn verify(&self, c: &MailConfig) -> Result<(), String> {
                if c.password == "wrong" {
                    Err("IMAP login failed".into())
                } else {
                    Ok(())
                }
            }
            async fn envelopes(&self, _: &MailConfig, _: usize) -> Result<Vec<Envelope>, String> {
                Ok(vec![Envelope {
                    mailbox: "INBOX".into(),
                    uid: 7,
                    date: 100,
                    from: "Friend@Example.com".into(),
                    from_name: Some("Friend".into()),
                    to: vec!["me@example.com".into()],
                    to_names: vec![None],
                    subject: None,
                }])
            }
            async fn fetch(&self, _: &MailConfig, _: &str, _: u32) -> Result<RawMail, String> {
                Ok(RawMail {
                    bytes: b"Content-Type: text/plain\r\n\r\nhello".to_vec(),
                })
            }
            async fn send(&self, _: &MailConfig, _: &str, _: &str) -> Result<(), String> {
                Ok(())
            }
        }

        fn app() -> (tempfile::TempDir, axum::Router) {
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"),
                1,
                "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                    dir.path().join("master.key"),
                )),
            ));
            let mut options = ServerOptions::new(
                AuthMode::EmbeddedLocal {
                    token: "tok".into(),
                },
                dir.path().join("data"),
            );
            options.mail_backend = Some(Arc::new(Fake));
            (dir, build_router(build_context(manager, options).unwrap()))
        }

        fn req(method: &str, path: &str, body: Option<serde_json::Value>) -> Request<Body> {
            let builder = Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", "Bearer tok")
                .header("content-type", "application/json");
            builder
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap()
        }

        fn account(password: &str) -> serde_json::Value {
            serde_json::json!({
                "email": "Me@Example.com", "imap_host": "imap.example.com", "imap_port": 993,
                "smtp_host": "smtp.example.com", "smtp_port": 465,
                "username": "me", "password": password,
            })
        }

        #[tokio::test]
        async fn account_lifecycle_chats_send_and_encrypted_at_rest() {
            let (dir, app) = app();
            let res = app
                .clone()
                .oneshot(req(
                    "POST",
                    "/api/v1/email/accounts",
                    Some(account("wrong")),
                ))
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "failed login is rejected"
            );

            let res = app
                .clone()
                .oneshot(req(
                    "POST",
                    "/api/v1/email/accounts",
                    Some(account("s3cret-pass")),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let added = body_json(res).await;
            let id = added["account_id"].as_str().unwrap().to_string();
            assert_eq!(added["email"], "me@example.com");
            assert!(!added.to_string().contains("s3cret-pass"));

            let res = app
                .clone()
                .oneshot(req("GET", "/api/v1/email/accounts", None))
                .await
                .unwrap();
            let listed = body_json(res).await;
            assert_eq!(listed.as_array().unwrap().len(), 1);
            assert!(!listed.to_string().contains("s3cret-pass"));

            // Password is not readable on disk.
            let mut found = 0;
            for entry in walk(&dir.path().join("data/email")) {
                let bytes = std::fs::read(&entry).unwrap();
                assert!(!String::from_utf8_lossy(&bytes).contains("s3cret-pass"));
                found += 1;
            }
            assert_eq!(found, 1);

            let base = format!("/api/v1/providers/email/accounts/{id}");
            let res = app
                .clone()
                .oneshot(req("GET", &format!("{base}/chats"), None))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let chats = body_json(res).await;
            assert_eq!(chats[0]["id"], "friend@example.com");

            let res = app
                .clone()
                .oneshot(req(
                    "GET",
                    &format!("{base}/chats/friend%40example.com/messages"),
                    None,
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(body_json(res).await[0]["text"], "hello");

            let res = app
                .clone()
                .oneshot(req(
                    "POST",
                    &format!("{base}/chats/friend%40example.com/messages"),
                    Some(serde_json::json!({"text": "hi"})),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let res = app
                .clone()
                .oneshot(req(
                    "POST",
                    &format!("{base}/chats/not-an-address/messages"),
                    Some(serde_json::json!({"text": "hi"})),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);

            let res = app
                .clone()
                .oneshot(req("DELETE", &format!("/api/v1/email/accounts/{id}"), None))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let res = app
                .clone()
                .oneshot(req("DELETE", &format!("/api/v1/email/accounts/{id}"), None))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
            let res = app
                .oneshot(req("GET", &format!("{base}/chats"), None))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }

        fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut out = vec![];
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(walk(&p));
                } else {
                    out.push(p);
                }
            }
            out
        }

        #[tokio::test]
        async fn disabled_email_provider_answers_404_and_keeps_accounts() {
            let (_dir, app) = app();
            let res = app
                .clone()
                .oneshot(req("POST", "/api/v1/email/accounts", Some(account("pw"))))
                .await
                .unwrap();
            let id = body_json(res).await["account_id"]
                .as_str()
                .unwrap()
                .to_string();
            let res = app
                .clone()
                .oneshot(req("POST", "/api/v1/providers/email/disable", None))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            for (m, p) in [
                ("GET", "/api/v1/email/accounts".to_string()),
                (
                    "GET",
                    format!("/api/v1/providers/email/accounts/{id}/chats"),
                ),
            ] {
                let res = app.clone().oneshot(req(m, &p, None)).await.unwrap();
                assert_eq!(res.status(), StatusCode::NOT_FOUND);
                assert_eq!(body_json(res).await["code"], "provider_disabled");
            }
            app.clone()
                .oneshot(req("POST", "/api/v1/providers/email/enable", None))
                .await
                .unwrap();
            let res = app
                .oneshot(req("GET", "/api/v1/email/accounts", None))
                .await
                .unwrap();
            assert_eq!(
                body_json(res).await.as_array().unwrap().len(),
                1,
                "sessions kept"
            );
        }

        #[tokio::test]
        async fn agent_keys_cannot_manage_email_accounts() {
            let (_dir, app) = app();
            let body = serde_json::json!({ "name": "bot", "scopes": ["chats:read"] });
            let res = app
                .clone()
                .oneshot(req("POST", "/api/v1/agent-keys", Some(body)))
                .await
                .unwrap();
            let secret = body_json(res).await["secret"].as_str().unwrap().to_string();
            for (m, p, b) in [
                ("GET", "/api/v1/email/accounts", None),
                ("POST", "/api/v1/email/accounts", Some(account("pw"))),
                ("DELETE", "/api/v1/email/accounts/x", None),
                ("GET", "/api/v1/email/mail-app/accounts", None),
                ("POST", "/api/v1/email/google/sign-in", None),
            ] {
                let mut r = req(m, p, b);
                r.headers_mut()
                    .insert("Authorization", format!("Bearer {secret}").parse().unwrap());
                let res = app.clone().oneshot(r).await.unwrap();
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{m} {p}");
            }
        }

        /// Mail.app with one account.
        struct FakeMail;
        #[async_trait]
        impl vasya_channel_email::ScriptRunner for FakeMail {
            async fn run(&self, _: &str, input: String) -> Result<String, String> {
                let request: serde_json::Value = serde_json::from_str(&input).unwrap();
                assert_eq!(request["op"], "accounts");
                Ok(r#"[{"id":"A1","name":"Home","emails":["Me@Example.com"]}]"#.into())
            }
        }

        fn app_with(auth: AuthMode) -> (tempfile::TempDir, axum::Router) {
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"),
                1,
                "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                    dir.path().join("master.key"),
                )),
            ));
            let mut options = ServerOptions::new(auth, dir.path().join("data"));
            options.mail_backend = Some(Arc::new(Fake));
            options.mail_app = Some(vasya_channel_email::MailAppBackend::new(Arc::new(FakeMail)));
            options.google = Some(Arc::new(
                vasya_channel_email::GoogleOAuth::new("client", "client-secret").unwrap(),
            ));
            (dir, build_router(build_context(manager, options).unwrap()))
        }

        #[tokio::test]
        async fn mail_app_account_is_listed_and_added_once() {
            let (_dir, app) = app_with(AuthMode::EmbeddedLocal {
                token: "tok".into(),
            });
            let call = |method: &'static str, path: &'static str, body| {
                let app = app.clone();
                async move { app.oneshot(req(method, path, body)).await.unwrap() }
            };
            let path = "/api/v1/email/mail-app/accounts";
            let options = body_json(call("GET", "/api/v1/email/options", None).await).await;
            assert_eq!(options, serde_json::json!({ "mail_app": true, "google": true }));
            let listed = body_json(call("GET", path, None).await).await;
            assert_eq!(listed[0]["connected"], false);

            for _ in 0..2 {
                let res = call("POST", path, Some(serde_json::json!({ "id": "A1" }))).await;
                assert_eq!(res.status(), StatusCode::OK);
            }
            let accounts = body_json(call("GET", "/api/v1/email/accounts", None).await).await;
            assert_eq!(accounts.as_array().unwrap().len(), 1);
            assert_eq!(accounts[0]["via"], "mail_app");
            let listed = body_json(call("GET", path, None).await).await;
            assert_eq!(listed[0]["connected"], true);
            let res = call("POST", path, Some(serde_json::json!({ "id": "nope" }))).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn google_sign_in_needs_loopback_and_its_page_is_safe() {
            let (_dir, app) = app_with(AuthMode::EmbeddedLocal {
                token: "tok".into(),
            });
            let start = |host: &'static str| {
                let mut r = req("POST", "/api/v1/email/google/sign-in", None);
                r.headers_mut().insert("host", host.parse().unwrap());
                let app = app.clone();
                async move { app.oneshot(r).await.unwrap() }
            };
            for host in ["vasya.example.com", "vasya.example.com:443", "10.0.0.5:8787"] {
                assert_eq!(start(host).await.status(), StatusCode::BAD_REQUEST, "{host}");
            }
            let started = body_json(start("localhost:8790").await).await;
            let url = started["url"].as_str().unwrap();
            assert!(url.contains("127.0.0.1%3A8790%2Fapi%2Fv1%2Femail%2Fgoogle%2Fcallback"));
            let id = started["id"].as_str().unwrap();

            // The browser has no bearer token.
            let back = |query: String| {
                let app = app.clone();
                async move {
                    let uri = format!("/api/v1/email/google/callback?{query}");
                    let r = Request::builder().uri(uri).body(Body::empty()).unwrap();
                    let res = app.oneshot(r).await.unwrap();
                    assert_eq!(res.headers()["referrer-policy"], "no-referrer");
                    let bytes = axum::body::to_bytes(res.into_body(), 65536).await.unwrap();
                    String::from_utf8(bytes.to_vec()).unwrap()
                }
            };
            let page = back("state=%3Cscript%3E&code=x".into()).await;
            assert!(page.contains("This sign-in is over") && !page.contains("<script>"));
            let page = back(format!("state={id}&error=access_denied")).await;
            assert!(page.contains("Gmail is not connected"));
            let path = format!("/api/v1/email/google/sign-in/{id}");
            let res = app.clone().oneshot(req("GET", &path, None)).await.unwrap();
            assert_eq!(body_json(res).await["status"], "failed");
        }

        #[tokio::test]
        async fn a_shared_server_offers_neither_mail_app_nor_google() {
            let secret = "0123456789abcdef0123456789abcdef";
            let now = chrono::Utc::now().timestamp() as usize;
            let token = jsonwebtoken::encode(
                &jsonwebtoken::Header::default(),
                &crate::auth::Claims {
                    sub: "42".into(),
                    exp: now + 3600,
                    iat: now,
                },
                &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
            )
            .unwrap();
            let (_dir, app) = app_with(AuthMode::Jwt {
                secret: secret.into(),
            });
            let page = Request::builder()
                .uri("/api/v1/email/google/callback?state=x&code=y")
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(page).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "only says that the sign-in is over");
            let mut r = req("GET", "/api/v1/email/options", None);
            r.headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse().unwrap());
            let options = body_json(app.oneshot(r).await.unwrap()).await;
            assert_eq!(options, serde_json::json!({ "mail_app": false, "google": false }));
        }

        #[test]
        fn encrypted_store_isolates_users_and_binds_ciphertext_to_owner() {
            use vasya_channel_email::ConfigStore;
            let dir = tempfile::tempdir().unwrap();
            let keys = Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                dir.path().join("master.key"),
            ));
            let store = crate::email::EncryptedStore::new(dir.path().join("email"), keys);
            let cfg = MailConfig {
                email: "a@example.com".into(),
                imap_host: "h".into(),
                imap_port: 993,
                smtp_host: "h".into(),
                smtp_port: 465,
                username: "a".into(),
                password: "pw".into(),
                auth: Default::default(),
            };
            let id = uuid::Uuid::new_v4().to_string();
            store.save("alice", &id, &cfg).unwrap();
            assert!(store.load("alice", &id).unwrap().is_some());
            assert!(store.load("bob", &id).unwrap().is_none());
            assert!(store.list("bob").unwrap().is_empty());
            assert!(store.load("alice", "../../etc/passwd").is_err());
            // Copy alice's file into bob's directory: decrypt must fail (AAD).
            let src = walk(&dir.path().join("email")).pop().unwrap();
            let bob_dir = dir.path().join("email/bobdir");
            std::fs::create_dir_all(&bob_dir).unwrap();
            std::fs::copy(&src, bob_dir.join(format!("{id}.enc"))).unwrap();
            assert!(!store.delete("bob", &id).unwrap());
        }
    }
    #[cfg(feature = "whatsapp")]
    mod whatsapp_tests {
        use super::*;
        use async_trait::async_trait;
        use vasya_channel_whatsapp::{CloudApi, CloudConfig};

        struct FakeCloud;
        #[async_trait]
        impl CloudApi for FakeCloud {
            async fn verify(&self, c: &CloudConfig) -> Result<(), String> {
                if c.access_token == "bad" {
                    Err("WhatsApp Cloud API error 401: invalid token".into())
                } else {
                    Ok(())
                }
            }
            async fn send_text(&self, _: &CloudConfig, _: &str, _: &str) -> Result<String, String> {
                Ok("wamid.OUT".into())
            }
        }

        fn app() -> (tempfile::TempDir, axum::Router) {
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"),
                1,
                "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(
                    dir.path().join("master.key"),
                )),
            ));
            let mut options = ServerOptions::new(
                AuthMode::EmbeddedLocal { token: "tok".into() },
                dir.path().join("data"),
            );
            options.whatsapp_cloud = Some(Arc::new(FakeCloud));
            (dir, build_router(build_context(manager, options).unwrap()))
        }

        fn req(method: &str, path: &str, body: Option<serde_json::Value>) -> Request<Body> {
            Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", "Bearer tok")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap()
        }
        fn anon(method: &str, path: &str, sig: Option<&str>, body: &str) -> Request<Body> {
            let mut b = Request::builder().method(method).uri(path);
            if let Some(s) = sig {
                b = b.header("x-hub-signature-256", s);
            }
            b.body(Body::from(body.to_string())).unwrap()
        }
        fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut out = vec![];
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(walk(&p));
                } else {
                    out.push(p);
                }
            }
            out
        }
        async fn add(app: &axum::Router, body: serde_json::Value) -> serde_json::Value {
            let res = app.clone().oneshot(req("POST", "/api/v1/whatsapp/accounts", Some(body))).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            body_json(res).await
        }

        #[tokio::test]
        async fn agent_key_reads_and_sends_only_allowlisted_whatsapp_accounts_via_generic_routes() {
            let (_d, app) = app();
            let a = add(&app, serde_json::json!({"kind":"import","label":"A","me":"Me"})).await;
            let b = add(&app, serde_json::json!({"kind":"import","label":"B","me":"Me"})).await;
            let (a_id, b_id) = (a["account_id"].as_str().unwrap().to_string(), b["account_id"].as_str().unwrap().to_string());
            let res = app.clone().oneshot(req("POST", "/api/v1/agent-keys", Some(serde_json::json!({
                "name": "bot", "scopes": ["accounts:read", "chats:read", "messages:read"], "accountIds": [a_id]
            })))).await.unwrap();
            let secret = body_json(res).await["secret"].as_str().unwrap().to_string();
            let get = |path: String| Request::get(path).header("Authorization", format!("Bearer {secret}")).body(Body::empty()).unwrap();

            // discovery and the account list work, and the list shows only the allowlisted account
            let res = app.clone().oneshot(get("/api/v1/providers".into())).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let res = app.clone().oneshot(get("/api/v1/providers/whatsapp/accounts".into())).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let list = body_json(res).await;
            assert_eq!(list.as_array().unwrap().len(), 1, "got {list}");
            // the other account is refused on every provider route
            for tail in ["chats", "chats/x/messages"] {
                let res = app.clone().oneshot(get(format!("/api/v1/providers/whatsapp/accounts/{b_id}/{tail}"))).await.unwrap();
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{tail}");
            }
            let res = app.clone().oneshot(get(format!("/api/v1/providers/whatsapp/accounts/{}/chats", a["account_id"].as_str().unwrap()))).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            // no send scope: sending is refused
            let res = app.clone().oneshot(Request::post(format!("/api/v1/providers/whatsapp/accounts/{}/chats/x/messages", a["account_id"].as_str().unwrap()))
                .header("Authorization", format!("Bearer {secret}")).header("content-type", "application/json")
                .body(Body::from("{\"text\":\"hi\"}")).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn import_flow_reads_through_generic_routes_and_is_encrypted_at_rest() {
            let (dir, app) = app();
            let acc = add(&app, serde_json::json!({"kind": "import", "label": "Phone", "me": "Me"})).await;
            let id = acc["account_id"].as_str().unwrap().to_string();
            assert_eq!(acc["kind"], "import");
            let text = "12/03/2024, 14:05 - Ivan: secret-hello\n12/03/2024, 14:06 - Me: reply";
            let res = app
                .clone()
                .oneshot(req(
                    "POST",
                    &format!("/api/v1/whatsapp/accounts/{id}/import"),
                    Some(serde_json::json!({"text": text, "filename": "WhatsApp Chat with Ivan.txt"})),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let report = body_json(res).await;
            assert_eq!((report["added"].as_u64(), report["title"].as_str()), (Some(2), Some("Ivan")));
            let chat = report["chat_id"].as_str().unwrap().to_string();

            for entry in walk(&dir.path().join("data/whatsapp")) {
                let bytes = std::fs::read(&entry).unwrap();
                assert!(!String::from_utf8_lossy(&bytes).contains("secret-hello"));
            }

            let base = format!("/api/v1/providers/whatsapp/accounts/{id}");
            let res = app.clone().oneshot(req("GET", &format!("{base}/chats"), None)).await.unwrap();
            assert_eq!(body_json(res).await[0]["title"], "Ivan");
            let res = app.clone().oneshot(req("GET", &format!("{base}/chats/{chat}/messages"), None)).await.unwrap();
            let msgs = body_json(res).await;
            assert_eq!(msgs[0]["text"], "reply");
            assert_eq!(msgs[0]["outgoing"], true);
            assert_eq!(msgs[1]["sender"], "Ivan");

            let res = app
                .clone()
                .oneshot(req("POST", &format!("{base}/chats/{chat}/messages"), Some(serde_json::json!({"text": "x"}))))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_IMPLEMENTED, "import accounts are read only");

            let res = app.clone().oneshot(req("DELETE", &format!("/api/v1/whatsapp/accounts/{id}"), None)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let res = app.oneshot(req("GET", &format!("{base}/chats"), None)).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn cloud_webhook_is_public_but_signed_and_secrets_stay_hidden() {
            let (_dir, app) = app();
            let bad = serde_json::json!({"kind":"cloud","label":"Biz","phone_number_id":"555","access_token":"bad","app_secret":"sec","verify_token":"vt"});
            let res = app.clone().oneshot(req("POST", "/api/v1/whatsapp/accounts", Some(bad))).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            let ok = serde_json::json!({"kind":"cloud","label":"Biz","phone_number_id":"555","access_token":"tok-secret","app_secret":"sec","verify_token":"vt"});
            let acc = add(&app, ok).await;
            assert!(!acc.to_string().contains("tok-secret"));
            let hook = format!("/api/v1/{}", acc["webhook_path"].as_str().unwrap());

            // Meta's handshake: no bearer token, plain-text challenge.
            let res = app.clone().oneshot(anon("GET", &format!("{hook}?hub.mode=subscribe&hub.verify_token=vt&hub.challenge=12345"), None, "")).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(res.headers()["content-type"], "text/plain; charset=utf-8");
            let res = app.clone().oneshot(anon("GET", &format!("{hook}?hub.mode=subscribe&hub.verify_token=nope&hub.challenge=1"), None, "")).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);

            let body = r#"{"object":"whatsapp_business_account","entry":[{"changes":[{"value":{"metadata":{"phone_number_id":"555"},"messages":[{"from":"79001112233","id":"wamid.IN","timestamp":"1700000000","type":"text","text":{"body":"ping"}}]}}]}]}"#;
            let res = app.clone().oneshot(anon("POST", &hook, None, body)).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "unsigned delivery");
            let res = app.clone().oneshot(anon("POST", &hook, Some("sha256=00"), body)).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "wrong signature");
            // Unknown owner path is a 404, not a file lookup.
            let res = app.oneshot(anon("GET", "/api/v1/whatsapp/webhook/..%2F..%2Fx/abc?hub.mode=subscribe", None, "")).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn agent_keys_cannot_manage_whatsapp_accounts() {
            let (_dir, app) = app();
            let body = serde_json::json!({ "name": "bot", "scopes": ["chats:read"] });
            let res = app.clone().oneshot(req("POST", "/api/v1/agent-keys", Some(body))).await.unwrap();
            let secret = body_json(res).await["secret"].as_str().unwrap().to_string();
            for (m, p, b) in [
                ("GET", "/api/v1/whatsapp/accounts", None),
                ("POST", "/api/v1/whatsapp/accounts", Some(serde_json::json!({"kind":"import","label":"x"}))),
                ("POST", "/api/v1/whatsapp/accounts/x/import", Some(serde_json::json!({"text":"x"}))),
                ("DELETE", "/api/v1/whatsapp/accounts/x", None),
            ] {
                let mut r = req(m, p, b);
                r.headers_mut().insert("Authorization", format!("Bearer {secret}").parse().unwrap());
                let res = app.clone().oneshot(r).await.unwrap();
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{m} {p}");
            }
        }

        #[derive(Default)]
        struct FakeBridge;
        #[async_trait]
        impl vasya_channel_whatsapp::PersonalBridge for FakeBridge {
            async fn start(&self, _: &str) -> Result<(), String> { Ok(()) }
            async fn state(&self, _: &str) -> Result<vasya_channel_whatsapp::Pairing, String> {
                Ok(vasya_channel_whatsapp::Pairing { state: "waiting_qr".into(), qr: Some("2@qr".into()), phone: Some("+15550001111".into()) })
            }
            async fn send(&self, _: &str, _: &str, _: &str) -> Result<String, String> { Ok("wamid.P".into()) }
            async fn remove(&self, _: &str) -> Result<(), String> { Ok(()) }
        }

        #[tokio::test]
        async fn sse_delivers_whatsapp_events_with_provider_and_labels_telegram_ones() {
            use tokio_stream::StreamExt;
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"), 1, "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(dir.path().join("master.key"))),
            ));
            let mut options = ServerOptions::new(AuthMode::EmbeddedLocal { token: "tok".into() }, dir.path().join("data"));
            options.whatsapp_cloud = Some(Arc::new(FakeCloud));
            options.whatsapp_personal = Some((Arc::new(FakeBridge), "sidecar-token-0123456789abcdef".into()));
            let ctx = build_context(manager, options).unwrap();
            let events = ctx.events.clone();
            let app = build_router(ctx);

            let acc = add(&app, serde_json::json!({"kind":"personal","label":"Me","accept_tos_risk":true})).await;
            let id = acc["account_id"].as_str().unwrap().to_string();
            let cloud = add(&app, serde_json::json!({"kind":"cloud","label":"B","phone_number_id":"1","access_token":"t","app_secret":"s","verify_token":"v"})).await;
            let owner = cloud["webhook_path"].as_str().unwrap().split('/').nth(2).unwrap().to_string();

            let res = app.clone().oneshot(req("GET", "/api/v1/events", None)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let mut stream = res.into_body().into_data_stream();

            let push = Request::builder()
                .method("POST")
                .uri(format!("/api/v1/whatsapp/personal/ingest/{owner}/{id}"))
                .header("content-type", "application/json")
                .header("Authorization", "Bearer sidecar-token-0123456789abcdef")
                .body(Body::from(serde_json::json!({"id":"M1","chat":"79001112233","title":"Ivan","sender":"Ivan","outgoing":false,"text":"hello sse"}).to_string()))
                .unwrap();
            assert_eq!(app.clone().oneshot(push).await.unwrap().status(), StatusCode::OK);
            // A Telegram-style event (no provider field, has accountId) gets labelled.
            {
                use vasya_core::events::EventSink;
                events.emit("telegram:new-message", serde_json::json!({"accountId": "no-such-account", "chatId": 1}));
            }

            let mut seen = String::new();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            while !seen.contains("hello sse") && tokio::time::Instant::now() < deadline {
                if let Ok(Some(Ok(chunk))) = tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                }
            }
            assert!(seen.contains("whatsapp:new-message"), "got {seen}");
            assert!(seen.contains("\"provider\":\"whatsapp\""), "got {seen}");
            assert!(!seen.contains("no-such-account"), "an event for an account the user does not own leaked: {seen}");
        }

        #[tokio::test]
        async fn personal_account_is_refused_without_sidecar_and_works_with_one() {
            // no sidecar: refused even with the acknowledgement
            let (_d, app0) = app();
            let res = app0.oneshot(req("POST", "/api/v1/whatsapp/accounts", Some(serde_json::json!({"kind":"personal","label":"Me","accept_tos_risk":true})))).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_IMPLEMENTED);

            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(TelegramClientManager::with_key_provider(
                dir.path().join("sessions"), 1, "hash".into(),
                Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(dir.path().join("master.key"))),
            ));
            let mut options = ServerOptions::new(AuthMode::EmbeddedLocal { token: "tok".into() }, dir.path().join("data"));
            options.whatsapp_cloud = Some(Arc::new(FakeCloud));
            options.whatsapp_personal = Some((Arc::new(FakeBridge), "sidecar-token-0123456789abcdef".into()));
            let app = build_router(build_context(manager, options).unwrap());

            // the acknowledgement is mandatory
            let res = app.clone().oneshot(req("POST", "/api/v1/whatsapp/accounts", Some(serde_json::json!({"kind":"personal","label":"Me"})))).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            let acc = add(&app, serde_json::json!({"kind":"personal","label":"Me","accept_tos_risk":true})).await;
            let id = acc["account_id"].as_str().unwrap().to_string();
            let res = app.clone().oneshot(req("GET", &format!("/api/v1/whatsapp/accounts/{id}/pairing"), None)).await.unwrap();
            let pairing = body_json(res).await;
            assert_eq!(pairing["qr"], "2@qr");
            assert_eq!(pairing["phone"], "+15550001111");

            // the sidecar pushes a message: wrong token is refused, right token stores it
            let owner = vasya_channel_whatsapp::owner_key("local");
            let _ = owner;
            let list = body_json(app.clone().oneshot(req("GET", "/api/v1/whatsapp/accounts", None)).await.unwrap()).await;
            assert_eq!(list[0]["kind"], "personal");
            let hook = |token: &str, owner: &str| {
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/whatsapp/personal/ingest/{owner}/{id}"))
                    .header("content-type", "application/json")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::from(serde_json::json!({"id":"M1","chat":"79001112233","title":"Ivan","sender":"Ivan","outgoing":false,"text":"hi"}).to_string()))
                    .unwrap()
            };
            // find the owner key the server derived for the embedded user via the webhook path of a cloud account
            let cloud = add(&app, serde_json::json!({"kind":"cloud","label":"B","phone_number_id":"1","access_token":"t","app_secret":"s","verify_token":"v"})).await;
            let path = cloud["webhook_path"].as_str().unwrap();
            let owner = path.split('/').nth(2).unwrap().to_string();
            let res = app.clone().oneshot(hook("wrong-token", &owner)).await.unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
            let res = app.clone().oneshot(hook("sidecar-token-0123456789abcdef", &owner)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let res = app.clone().oneshot(req("GET", &format!("/api/v1/providers/whatsapp/accounts/{id}/chats/79001112233/messages"), None)).await.unwrap();
            assert_eq!(body_json(res).await[0]["text"], "hi");
        }

        #[test]
        fn store_isolates_owners_and_rejects_path_tricks() {
            use vasya_channel_whatsapp::{AccountKind, AccountStore, WaAccount};
            let dir = tempfile::tempdir().unwrap();
            let keys = Arc::new(vasya_core::telegram::master_key::FileKeyProvider::new(dir.path().join("master.key")));
            let store = crate::whatsapp::EncryptedStore::new(dir.path().join("whatsapp"), keys);
            let a = WaAccount { label: "L".into(), me: None, kind: AccountKind::Import, chats: Default::default() };
            let alice = vasya_channel_whatsapp::owner_key("alice");
            let bob = vasya_channel_whatsapp::owner_key("bob");
            let id = uuid::Uuid::new_v4().to_string();
            store.save(&alice, &id, &a).unwrap();
            assert!(store.load(&alice, &id).unwrap().is_some());
            assert!(store.load(&bob, &id).unwrap().is_none());
            assert!(store.load("../x", &id).is_err());
            assert!(store.load(&alice, "../../etc/passwd").is_err());
            let src = walk(&dir.path().join("whatsapp")).pop().unwrap();
            let bob_dir = dir.path().join("whatsapp").join(&bob);
            std::fs::create_dir_all(&bob_dir).unwrap();
            std::fs::copy(&src, bob_dir.join(format!("{id}.enc"))).unwrap();
            assert!(store.load(&bob, &id).is_err(), "ciphertext bound to its owner");
        }
    }
}
