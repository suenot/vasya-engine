//! Telegram Client Manager
//!
//! Manages multiple Telegram client sessions with real-time update streams.

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use grammers_client::{Client, UpdatesConfiguration};
use grammers_mtsender::{ConnectionParams, SenderPool};
use grammers_session::defs::{PeerAuth, PeerInfo, UpdateState, UpdatesState};
use grammers_session::storages::SqliteSession;
use grammers_session::updates::UpdatesLike;
use grammers_session::{Session, SessionData};
use grammers_tl_types as tl;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio::task::JoinHandle;

use super::auth::{QrLoginCode, QrLoginStatus, UserInfo};
use super::encrypted_session::EncryptedSession;
use super::master_key::{KeychainKeyProvider, MasterKeyProvider};
use super::updates;

/// Telegram client wrapper with metadata
pub struct TelegramClientWrapper {
    pub client: Client,
    pub account_id: String,
    pub phone: String,
    pub user_info: Option<UserInfo>,
    pub peers: Arc<RwLock<HashMap<i64, grammers_client::types::Peer>>>,
}

/// Per-account handles for background tasks
struct AccountTasks {
    /// Handle for the updates listener
    updates_handle: Option<JoinHandle<()>>,
    /// Shutdown signal sender
    shutdown_tx: Option<updates::ShutdownTx>,
}

const QR_LOGIN_LIFETIME: Duration = Duration::from_secs(5 * 60);
const QR_RPC_TIMEOUT: Duration = Duration::from_secs(30);

struct QrLoginAttempt {
    api_id: i32,
    api_hash: String,
    code: QrLoginCode,
    deadline: Instant,
    updates: Option<mpsc::UnboundedReceiver<UpdatesLike>>,
    phase: QrLoginPhase,
}

enum QrLoginPhase {
    Pending,
    PasswordRequired,
    Authorized,
    Finalized(UserInfo),
    Cancelled,
}

/// Manager for multiple Telegram clients
pub struct TelegramClientManager {
    clients: Arc<RwLock<HashMap<String, Arc<TelegramClientWrapper>>>>,
    tasks: Arc<RwLock<HashMap<String, AccountTasks>>>,
    /// Stored updates receivers, to be consumed when starting updates handler
    updates_receivers: Arc<RwLock<HashMap<String, mpsc::UnboundedReceiver<UpdatesLike>>>>,
    /// Session handles retained so pending changes can be flushed to disk
    /// (the other clone lives inside the SenderPool runner).
    sessions: Arc<RwLock<HashMap<String, Arc<EncryptedSession>>>>,
    qr_logins: RwLock<HashMap<String, Arc<Mutex<QrLoginAttempt>>>>,
    pub sessions_dir: PathBuf,
    /// API credentials behind a std RwLock for in-place updates without replacing the manager
    credentials: StdRwLock<(i32, String)>,
    /// Where the session encryption master key comes from (keychain on
    /// desktop, env/file on servers).
    key_provider: Arc<dyn MasterKeyProvider>,
    /// Optional SOCKS5 proxy for all Telegram (MTProto) connections, used when
    /// the host's IP has Telegram blocked. `None` = connect directly (default,
    /// unchanged). Set via the `TELEGRAM_PROXY_URL` env var (the feature flag):
    /// e.g. `socks5://user:pass@127.0.0.1:1080`.
    proxy_url: Option<String>,
}

/// Strip credentials from a proxy URL so it is safe to log.
/// `socks5://user:pass@host:port` -> `socks5://host:port`.
fn proxy_url_for_log(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let hostpart = rest.rsplit('@').next().unwrap_or(rest);
            format!("{scheme}://{hostpart}")
        }
        None => "***".to_string(),
    }
}

/// Read the Telegram proxy URL from the environment (the feature flag).
/// Absent or empty -> `None` (direct connection, unchanged behavior).
fn proxy_from_env() -> Option<String> {
    std::env::var("TELEGRAM_PROXY_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_login_token_update(update: UpdatesLike) -> bool {
    let UpdatesLike::Updates(update) = update else {
        return false;
    };
    match update {
        tl::enums::Updates::UpdateShort(update) => {
            matches!(update.update, tl::enums::Update::LoginToken)
        }
        tl::enums::Updates::Combined(update) => update
            .updates
            .into_iter()
            .any(|update| matches!(update, tl::enums::Update::LoginToken)),
        tl::enums::Updates::Updates(update) => update
            .updates
            .into_iter()
            .any(|update| matches!(update, tl::enums::Update::LoginToken)),
        _ => false,
    }
}

impl TelegramClientManager {
    /// Desktop constructor: master key in the OS keychain with a key-file
    /// fallback (unchanged historical behavior).
    pub fn new(sessions_dir: PathBuf, api_id: i32, api_hash: String) -> Self {
        let key_provider = Arc::new(KeychainKeyProvider::desktop_default(sessions_dir.clone()));
        Self::with_key_provider(sessions_dir, api_id, api_hash, key_provider)
    }

    /// Server constructor: bring your own key provider
    /// (e.g. `EnvKeyProvider::default_var()` reading `SESSION_MASTER_KEY`).
    pub fn with_key_provider(
        sessions_dir: PathBuf,
        api_id: i32,
        api_hash: String,
        key_provider: Arc<dyn MasterKeyProvider>,
    ) -> Self {
        let proxy_url = proxy_from_env();
        if let Some(url) = &proxy_url {
            tracing::info!(
                proxy = %proxy_url_for_log(url),
                "Telegram connections will be routed through a SOCKS5 proxy (TELEGRAM_PROXY_URL)"
            );
        }
        Self {
            clients: Arc::new(RwLock::new(HashMap::new())),
            tasks: Arc::new(RwLock::new(HashMap::new())),
            updates_receivers: Arc::new(RwLock::new(HashMap::new())),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            qr_logins: RwLock::new(HashMap::new()),
            sessions_dir,
            credentials: StdRwLock::new((api_id, api_hash)),
            key_provider,
            proxy_url,
        }
    }

    /// Build a `SenderPool` for a session, honoring the optional SOCKS5 proxy.
    /// `proxy_url == None` reproduces the historical `SenderPool::new` path.
    fn build_pool(&self, session: Arc<EncryptedSession>) -> SenderPool {
        self.build_pool_with_api_id(session, self.api_id())
    }

    /// Like [`build_pool`] but with an explicit `api_id` so a login can use
    /// per-user Telegram credentials instead of the manager's global default.
    fn build_pool_with_api_id(&self, session: Arc<EncryptedSession>, api_id: i32) -> SenderPool {
        match &self.proxy_url {
            Some(url) => SenderPool::with_configuration(
                session,
                api_id,
                ConnectionParams {
                    proxy_url: Some(url.clone()),
                    ..Default::default()
                },
            ),
            None => SenderPool::new(session, api_id),
        }
    }

    /// Opens the encrypted session for an account, transparently migrating a
    /// legacy plaintext SQLite session if one is found. The plaintext file is
    /// deleted only after the encrypted snapshot is safely on disk.
    fn open_session(&self, account_id: &str) -> Result<Arc<EncryptedSession>> {
        let key = self
            .key_provider
            .get_or_create()
            .context("Failed to obtain session encryption key")?;
        let enc_path = self
            .sessions_dir
            .join(format!("{}.session.enc", account_id));
        let legacy_path = self.sessions_dir.join(format!("{}.session", account_id));

        if enc_path.exists() {
            return Ok(Arc::new(
                EncryptedSession::load(&enc_path, &key)
                    .context("Failed to load encrypted session")?,
            ));
        }

        if legacy_path.exists() {
            tracing::info!(account_id = %account_id, "Migrating plaintext session to encrypted storage");
            let sqlite = SqliteSession::open(legacy_path.to_str().unwrap())
                .context("Failed to open legacy session for migration")?;
            // Keeps auth keys, the self peer and the updates state; the peer
            // cache is rebuilt from the dialog list on the next sync.
            let data = SessionData::from(sqlite);
            let session = EncryptedSession::create(&enc_path, &key, data)
                .context("Failed to write migrated encrypted session")?;
            std::fs::remove_file(&legacy_path)
                .context("Failed to remove plaintext session after migration")?;
            return Ok(Arc::new(session));
        }

        Ok(Arc::new(
            EncryptedSession::create(&enc_path, &key, SessionData::default())
                .context("Failed to create session file")?,
        ))
    }

    /// Get the current API ID
    /// Share the per-profile encryption key with write-only secret settings stores.
    pub fn master_key_provider(&self) -> Arc<dyn MasterKeyProvider> {
        self.key_provider.clone()
    }

    pub fn api_id(&self) -> i32 {
        self.credentials.read().unwrap().0
    }

    /// Get the current API Hash
    pub fn api_hash(&self) -> String {
        self.credentials.read().unwrap().1.clone()
    }

    /// Update API credentials in place (no manager replacement needed)
    pub fn update_credentials(&self, api_id: i32, api_hash: String) {
        *self.credentials.write().unwrap() = (api_id, api_hash);
    }

    /// Create a new client and SenderPool, store wrapper, return it.
    /// Does NOT start the updates handler yet (call `start_updates` after auth).
    pub async fn create_client(
        &self,
        account_id: String,
        phone: String,
    ) -> Result<Arc<TelegramClientWrapper>> {
        let api_id = self.api_id();
        self.create_client_with_api_id(account_id, phone, api_id)
            .await
    }

    /// Like [`create_client`] but with an explicit `api_id` for the SenderPool,
    /// so a login can use the caller's per-user Telegram credentials. The
    /// matching `api_hash` is passed separately to `request_login_code`.
    pub async fn create_client_with_api_id(
        &self,
        account_id: String,
        phone: String,
        api_id: i32,
    ) -> Result<Arc<TelegramClientWrapper>> {
        let session = self.open_session(&account_id)?;
        self.sessions
            .write()
            .await
            .insert(account_id.clone(), session.clone());

        let pool = self.build_pool_with_api_id(session, api_id);
        let client = Client::new(&pool);

        // Destructure pool — runner drives the network, save updates receiver
        let SenderPool {
            runner,
            updates,
            handle: _,
        } = pool;

        tokio::spawn(runner.run());
        tracing::info!(account_id = %account_id, "SenderPool runner started");

        // Store updates receiver for later use by start_updates
        self.updates_receivers
            .write()
            .await
            .insert(account_id.clone(), updates);

        let wrapper = Arc::new(TelegramClientWrapper {
            client,
            account_id: account_id.clone(),
            phone,
            user_info: None,
            peers: Arc::new(RwLock::new(HashMap::new())),
        });

        self.clients
            .write()
            .await
            .insert(account_id.clone(), wrapper.clone());
        Ok(wrapper)
    }

    /// Issue a Telegram login token without asking for a phone number.
    pub async fn start_qr_login(
        self: &Arc<Self>,
        account_id: String,
        api_id: i32,
        api_hash: String,
    ) -> Result<QrLoginCode> {
        anyhow::ensure!(
            api_id > 0 && !api_hash.is_empty(),
            "Telegram API credentials not configured"
        );
        anyhow::ensure!(
            !account_id.is_empty()
                && account_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "Invalid account ID"
        );
        anyhow::ensure!(
            self.get_client(&account_id).await.is_none(),
            "Account already exists"
        );

        std::fs::create_dir_all(&self.sessions_dir)?;
        let pending_marker = self.sessions_dir.join(format!("{account_id}.qr-pending"));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending_marker)
            .context("QR login session already exists")?;

        let wrapper = match self
            .create_client_with_api_id(account_id.clone(), String::new(), api_id)
            .await
        {
            Ok(wrapper) => wrapper,
            Err(error) => {
                let _ = self.remove_client(&account_id).await;
                return Err(error);
            }
        };
        let code = match self
            .export_qr_token(&account_id, &wrapper.client, api_id, &api_hash)
            .await
        {
            Ok(QrLoginStatus::Pending(code)) => code,
            Ok(_) => {
                self.remove_client(&account_id).await?;
                bail!("Unexpected Telegram QR login response");
            }
            Err(error) => {
                self.remove_client(&account_id).await?;
                return Err(error);
            }
        };

        let updates = self.updates_receivers.write().await.remove(&account_id);
        let updates = match updates {
            Some(updates) => updates,
            None => {
                self.remove_client(&account_id).await?;
                bail!("QR login updates receiver missing");
            }
        };
        let attempt = Arc::new(Mutex::new(QrLoginAttempt {
            api_id,
            api_hash,
            code: code.clone(),
            deadline: Instant::now() + QR_LOGIN_LIFETIME,
            updates: Some(updates),
            phase: QrLoginPhase::Pending,
        }));
        self.qr_logins
            .write()
            .await
            .insert(account_id.clone(), attempt);

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(QR_LOGIN_LIFETIME).await;
            if let Err(error) = manager.expire_qr_login(&account_id).await {
                tracing::warn!(account_id = %account_id, error = %error, "Failed to expire QR login");
            }
        });
        Ok(code)
    }

    async fn export_qr_token(
        &self,
        account_id: &str,
        client: &Client,
        api_id: i32,
        api_hash: &str,
    ) -> Result<QrLoginStatus> {
        let request = tl::functions::auth::ExportLoginToken {
            api_id,
            api_hash: api_hash.to_string(),
            except_ids: Vec::new(),
        };
        let response = tokio::time::timeout(QR_RPC_TIMEOUT, client.invoke(&request))
            .await
            .context("Telegram QR login request timed out")?;
        let response = match response {
            Ok(response) => response,
            Err(error) if error.is("SESSION_PASSWORD_NEEDED") => {
                return Ok(QrLoginStatus::PasswordRequired)
            }
            Err(error) => return Err(error.into()),
        };
        match response {
            tl::enums::auth::LoginToken::Token(token) => Ok(QrLoginStatus::Pending(QrLoginCode {
                url: format!("tg://login?token={}", URL_SAFE_NO_PAD.encode(token.token)),
                expires_at: token.expires,
            })),
            tl::enums::auth::LoginToken::MigrateTo(migration) => {
                let imported = tokio::time::timeout(
                    QR_RPC_TIMEOUT,
                    client.invoke_in_dc(
                        migration.dc_id,
                        &tl::functions::auth::ImportLoginToken {
                            token: migration.token,
                        },
                    ),
                )
                .await
                .context("Telegram QR login migration timed out")?;
                let session = self
                    .sessions
                    .read()
                    .await
                    .get(account_id)
                    .cloned()
                    .context("QR login session missing")?;
                let imported = match imported {
                    Ok(imported) => imported,
                    Err(error) if error.is("SESSION_PASSWORD_NEEDED") => {
                        session.set_home_dc_id(migration.dc_id);
                        return Ok(QrLoginStatus::PasswordRequired);
                    }
                    Err(error) => return Err(error.into()),
                };
                session.set_home_dc_id(migration.dc_id);
                match imported {
                    tl::enums::auth::LoginToken::Success(success) => {
                        self.complete_qr_authorization(account_id, client, success.authorization)
                            .await?;
                        Ok(QrLoginStatus::Authorized)
                    }
                    tl::enums::auth::LoginToken::Token(token) => {
                        Ok(QrLoginStatus::Pending(QrLoginCode {
                            url: format!(
                                "tg://login?token={}",
                                URL_SAFE_NO_PAD.encode(token.token)
                            ),
                            expires_at: token.expires,
                        }))
                    }
                    tl::enums::auth::LoginToken::MigrateTo(_) => {
                        bail!("Telegram QR login migrated twice")
                    }
                }
            }
            tl::enums::auth::LoginToken::Success(success) => {
                self.complete_qr_authorization(account_id, client, success.authorization)
                    .await?;
                Ok(QrLoginStatus::Authorized)
            }
        }
    }

    async fn complete_qr_authorization(
        &self,
        account_id: &str,
        client: &Client,
        authorization: tl::enums::auth::Authorization,
    ) -> Result<()> {
        let tl::enums::auth::Authorization::Authorization(authorization) = authorization else {
            bail!("Telegram account sign-up is required");
        };
        let user = grammers_client::types::User::from_raw(authorization.user);
        let auth = match &user.raw {
            tl::enums::User::User(user) => user.access_hash.map(PeerAuth::from_hash),
            tl::enums::User::Empty(_) => None,
        };
        let session = self
            .sessions
            .read()
            .await
            .get(account_id)
            .cloned()
            .context("QR login session missing")?;
        session.cache_peer(&PeerInfo::User {
            id: user.bare_id(),
            auth,
            bot: Some(false),
            is_self: Some(true),
        });
        // The QR lease marker still fences recovery until finalization. Flush
        // the accepted identity first so a crash can never persist a partial account.
        session.flush()?;
        if let Ok(Ok(tl::enums::updates::State::State(state))) = tokio::time::timeout(
            QR_RPC_TIMEOUT,
            client.invoke(&tl::functions::updates::GetState {}),
        )
        .await
        {
            session.set_update_state(UpdateState::All(UpdatesState {
                pts: state.pts,
                qts: state.qts,
                date: state.date,
                seq: state.seq,
                channels: Vec::new(),
            }));
        }
        Ok(())
    }

    pub async fn poll_qr_login(&self, account_id: &str) -> Result<QrLoginStatus> {
        let attempt = self.qr_attempt(account_id).await?;
        let mut attempt = attempt.lock().await;
        if attempt.deadline <= Instant::now() {
            drop(attempt);
            self.cancel_qr_login(account_id).await?;
            bail!("QR login expired");
        }
        match &attempt.phase {
            QrLoginPhase::Cancelled => bail!("QR login cancelled"),
            QrLoginPhase::PasswordRequired => return Ok(QrLoginStatus::PasswordRequired),
            QrLoginPhase::Authorized => return Ok(QrLoginStatus::Authorized),
            QrLoginPhase::Finalized(_) => {
                anyhow::ensure!(
                    self.get_client(account_id).await.is_some(),
                    "Account was removed"
                );
                return Ok(QrLoginStatus::Authorized);
            }
            QrLoginPhase::Pending => {}
        }

        let accepted = attempt.updates.as_mut().is_some_and(|updates| {
            let mut accepted = false;
            while let Ok(update) = updates.try_recv() {
                accepted |= is_login_token_update(update);
            }
            accepted
        });
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        if !accepted && i64::from(attempt.code.expires_at) > now + 1 {
            return Ok(QrLoginStatus::Pending(attempt.code.clone()));
        }

        let wrapper = self
            .get_client(account_id)
            .await
            .context("QR login client missing")?;
        let next = self
            .export_qr_token(
                account_id,
                &wrapper.client,
                attempt.api_id,
                &attempt.api_hash,
            )
            .await?;
        match &next {
            QrLoginStatus::Pending(code) => attempt.code = code.clone(),
            QrLoginStatus::Authorized => attempt.phase = QrLoginPhase::Authorized,
            QrLoginStatus::PasswordRequired => attempt.phase = QrLoginPhase::PasswordRequired,
        }
        Ok(next)
    }

    /// Returns false for an incorrect password so the same QR attempt can be retried.
    pub async fn check_qr_password(&self, account_id: &str, password: &[u8]) -> Result<bool> {
        let attempt = self.qr_attempt(account_id).await?;
        let mut attempt = attempt.lock().await;
        anyhow::ensure!(attempt.deadline > Instant::now(), "QR login expired");
        let wrapper = self
            .get_client(account_id)
            .await
            .context("QR login client missing")?;
        match &attempt.phase {
            QrLoginPhase::Authorized | QrLoginPhase::Finalized(_) => return Ok(true),
            QrLoginPhase::PasswordRequired => (),
            _ => bail!("QR login does not require a password"),
        }
        let parameters = tokio::time::timeout(
            QR_RPC_TIMEOUT,
            wrapper
                .client
                .invoke(&tl::functions::account::GetPassword {}),
        )
        .await
        .context("Telegram password request timed out")??;
        let token = grammers_client::types::PasswordToken::new(parameters.into());
        match tokio::time::timeout(
            QR_RPC_TIMEOUT,
            wrapper.client.check_password(token, password),
        )
        .await
        .context("Telegram password check timed out")?
        {
            Ok(_) => {
                attempt.phase = QrLoginPhase::Authorized;
                Ok(true)
            }
            Err(grammers_client::SignInError::InvalidPassword) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Persist and activate the accepted account exactly once, including across retries.
    pub async fn finish_qr_login(
        &self,
        account_id: &str,
        updates_ctx: updates::UpdatesContext,
    ) -> Result<UserInfo> {
        let attempt = self.qr_attempt(account_id).await?;
        let mut attempt = attempt.lock().await;
        anyhow::ensure!(attempt.deadline > Instant::now(), "QR login expired");
        if let QrLoginPhase::Finalized(user) = &attempt.phase {
            anyhow::ensure!(
                self.get_client(account_id).await.is_some(),
                "Account was removed"
            );
            return Ok(user.clone());
        }
        anyhow::ensure!(
            matches!(attempt.phase, QrLoginPhase::Authorized),
            "QR login is pending"
        );

        let wrapper = self
            .get_client(account_id)
            .await
            .context("QR login client missing")?;
        let me = tokio::time::timeout(QR_RPC_TIMEOUT, wrapper.client.get_me())
            .await
            .context("Telegram user info request timed out")??;
        let user = UserInfo {
            id: me.raw.id(),
            first_name: me.first_name().unwrap_or("").to_string(),
            last_name: me.last_name().map(str::to_string),
            username: me.username().map(str::to_string),
            phone: me
                .phone()
                .filter(|phone| !phone.is_empty())
                .map(|phone| format!("+{}", phone.trim_start_matches('+')))
                .unwrap_or_default(),
        };
        self.save_session(account_id).await?;
        self.clients.write().await.insert(
            account_id.to_string(),
            Arc::new(TelegramClientWrapper {
                client: wrapper.client.clone(),
                account_id: account_id.to_string(),
                phone: user.phone.clone(),
                user_info: Some(user.clone()),
                peers: wrapper.peers.clone(),
            }),
        );
        std::fs::remove_file(self.sessions_dir.join(format!("{account_id}.qr-pending")))
            .context("Failed to finalize QR login session")?;
        if let Some(receiver) = attempt.updates.take() {
            self.updates_receivers
                .write()
                .await
                .insert(account_id.to_string(), receiver);
            if let Err(error) = self.start_updates(account_id, updates_ctx).await {
                tracing::error!(account_id = %account_id, error = %error, "Failed to start updates handler");
            }
        }
        attempt.phase = QrLoginPhase::Finalized(user.clone());
        Ok(user)
    }

    pub async fn cancel_qr_login(&self, account_id: &str) -> Result<bool> {
        let attempt = match self.qr_logins.read().await.get(account_id).cloned() {
            Some(attempt) => attempt,
            None => return Ok(false),
        };
        let mut attempt = attempt.lock().await;
        if matches!(attempt.phase, QrLoginPhase::Finalized(_)) {
            return Ok(false);
        }
        if matches!(attempt.phase, QrLoginPhase::Authorized) {
            if let Some(wrapper) = self.get_client(account_id).await {
                let _ =
                    tokio::time::timeout(Duration::from_secs(5), wrapper.client.sign_out()).await;
            }
        }
        attempt.phase = QrLoginPhase::Cancelled;
        self.remove_client(account_id).await?;
        Ok(true)
    }

    async fn expire_qr_login(&self, account_id: &str) -> Result<()> {
        self.cancel_qr_login(account_id).await?;
        self.qr_logins.write().await.remove(account_id);
        Ok(())
    }

    async fn qr_attempt(&self, account_id: &str) -> Result<Arc<Mutex<QrLoginAttempt>>> {
        self.qr_logins
            .read()
            .await
            .get(account_id)
            .cloned()
            .context("QR login session expired or invalid")
    }

    /// Start the real-time updates handler for an account.
    /// Should be called after successful authentication.
    pub async fn start_updates(
        &self,
        account_id: &str,
        ctx: updates::UpdatesContext,
    ) -> Result<()> {
        let wrapper = self
            .get_client(account_id)
            .await
            .context("Client not found")?;

        // Take the updates receiver (can only be consumed once)
        let updates_rx = self
            .updates_receivers
            .write()
            .await
            .remove(account_id)
            .context("Updates receiver not found (already consumed or never created)")?;

        // Create the UpdateStream from client + receiver
        let update_stream = wrapper
            .client
            .stream_updates(updates_rx, UpdatesConfiguration::default());

        // Create shutdown channel
        let (shutdown_tx, shutdown_rx) = updates::shutdown_channel();

        // Spawn updates handler with the UpdateStream
        let handle = updates::spawn_updates_handler(
            update_stream,
            account_id.to_string(),
            wrapper.clone(),
            ctx,
            shutdown_rx,
        );

        // Store task handles
        self.tasks.write().await.insert(
            account_id.to_string(),
            AccountTasks {
                updates_handle: Some(handle),
                shutdown_tx: Some(shutdown_tx),
            },
        );

        tracing::info!(account_id = %account_id, "Updates handler started");
        Ok(())
    }

    /// Stop the updates handler for an account gracefully.
    /// Sends shutdown signal and waits for the task to finish (up to 5s).
    async fn stop_updates(&self, account_id: &str) {
        let task = self.tasks.write().await.remove(account_id);
        if let Some(account_tasks) = task {
            // Send shutdown signal first
            if let Some(tx) = account_tasks.shutdown_tx {
                let _ = tx.send(());
            }
            // Wait for graceful shutdown (avoids panic in UpdateStream::drop)
            if let Some(handle) = account_tasks.updates_handle {
                match tokio::time::timeout(std::time::Duration::from_secs(5), handle).await {
                    Ok(Ok(())) => {
                        tracing::info!(account_id = %account_id, "Updates handler stopped gracefully");
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(account_id = %account_id, error = %e, "Updates handler panicked during shutdown");
                    }
                    Err(_) => {
                        tracing::warn!(account_id = %account_id, "Updates handler did not stop within timeout, detaching");
                    }
                }
            }
        }
    }

    pub async fn get_client(&self, account_id: &str) -> Option<Arc<TelegramClientWrapper>> {
        self.clients.read().await.get(account_id).cloned()
    }

    pub async fn remove_client(&self, account_id: &str) -> Result<()> {
        anyhow::ensure!(
            !account_id.is_empty()
                && account_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "Invalid account ID"
        );
        // Fence all persistence before shutdown: retained SenderPool/session Arcs
        // can otherwise flush a dirty snapshot after the session file is deleted.
        if let Some(session) = self.sessions.write().await.remove(account_id) {
            session.disable_persistence();
        }
        self.stop_updates(account_id).await;
        self.updates_receivers.write().await.remove(account_id);
        if let Some(wrapper) = self.clients.write().await.remove(account_id) {
            wrapper.client.disconnect();
        }
        for name in [
            format!("{}.session", account_id),
            format!("{}.session.enc", account_id),
            format!("{}.qr-pending", account_id),
        ] {
            match std::fs::remove_file(self.sessions_dir.join(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("Failed to remove session file"),
            }
        }
        self.qr_logins.write().await.remove(account_id);
        Ok(())
    }

    pub async fn save_session(&self, account_id: &str) -> Result<()> {
        if let Some(session) = self.sessions.read().await.get(account_id) {
            session.flush()?;
        }
        Ok(())
    }

    /// Flush every session's pending changes to disk (call on app shutdown).
    pub async fn flush_all_sessions(&self) {
        for (account_id, session) in self.sessions.read().await.iter() {
            if let Err(e) = session.flush() {
                tracing::error!(account_id = %account_id, error = %e, "Failed to flush session");
            }
        }
    }

    pub async fn list_clients(&self) -> Vec<String> {
        self.clients.read().await.keys().cloned().collect()
    }

    /// Load existing sessions from disk.
    /// Updates handlers are NOT started here — call `start_updates` per account after setup.
    pub async fn load_existing_sessions(&self) -> Result<Vec<String>> {
        let mut loaded = Vec::new();

        if !self.sessions_dir.exists() {
            tracing::warn!(path = ?self.sessions_dir, "Sessions directory does not exist");
            return Ok(loaded);
        }

        let entries =
            std::fs::read_dir(&self.sessions_dir).context("Failed to read sessions directory")?;

        // Collect unique account ids from both storage formats: encrypted
        // (`<id>.session.enc`) and legacy plaintext (`<id>.session`, migrated
        // on open). The key file (`.session.key`) matches neither suffix.
        let mut account_ids: Vec<String> = Vec::new();
        for entry in entries {
            let entry = entry.context("Failed to read directory entry")?;
            let Some(name) = entry.file_name().to_str().map(String::from) else {
                continue;
            };
            let account_id = name
                .strip_suffix(".session.enc")
                .or_else(|| name.strip_suffix(".session"))
                .or_else(|| name.strip_suffix(".qr-pending"))
                .unwrap_or_default();
            if account_id.is_empty() || account_ids.iter().any(|a| a == account_id) {
                continue;
            }
            account_ids.push(account_id.to_string());
        }

        for account_id in account_ids {
            tracing::info!(account_id = %account_id, "Loading session from disk");

            // An interrupted QR login has not been attached to a user yet.
            // Do not expose its encrypted auth key as a restored account.
            let pending_marker = self.sessions_dir.join(format!("{account_id}.qr-pending"));
            if pending_marker.exists() {
                let mut cleaned = true;
                for suffix in [".session.enc", ".session"] {
                    match std::fs::remove_file(
                        self.sessions_dir.join(format!("{account_id}{suffix}")),
                    ) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            cleaned = false;
                            tracing::warn!(account_id = %account_id, error = %error, "Could not remove interrupted QR session");
                        }
                    }
                }
                if cleaned {
                    let _ = std::fs::remove_file(pending_marker);
                }
                continue;
            }

            let session = match self.open_session(&account_id) {
                Ok(session) => session,
                Err(e) => {
                    // Don't take the whole app down over one bad session file;
                    // the user can re-login that account.
                    tracing::error!(account_id = %account_id, error = %e, "Failed to open session, skipping account");
                    continue;
                }
            };
            self.sessions
                .write()
                .await
                .insert(account_id.clone(), session.clone());

            let pool = self.build_pool(session);
            let client = Client::new(&pool);

            let SenderPool {
                runner,
                updates,
                handle: _,
            } = pool;

            tokio::spawn(runner.run());

            // Store updates receiver for later use
            self.updates_receivers
                .write()
                .await
                .insert(account_id.clone(), updates);

            let wrapper = Arc::new(TelegramClientWrapper {
                client,
                account_id: account_id.clone(),
                phone: String::new(),
                user_info: None,
                peers: Arc::new(RwLock::new(HashMap::new())),
            });

            self.clients
                .write()
                .await
                .insert(account_id.clone(), wrapper);
            loaded.push(account_id);
        }

        tracing::info!(count = loaded.len(), "Sessions loaded from disk");
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::{is_login_token_update, proxy_url_for_log, TelegramClientManager};
    use crate::telegram::master_key::FileKeyProvider;
    use grammers_session::updates::UpdatesLike;
    use grammers_tl_types as tl;
    use std::sync::Arc;

    #[test]
    fn proxy_url_for_log_strips_credentials() {
        // Password must never reach the logs.
        assert_eq!(
            proxy_url_for_log("socks5://vasya:s3cr3t@127.0.0.1:1080"),
            "socks5://127.0.0.1:1080"
        );
        // No credentials -> unchanged.
        assert_eq!(
            proxy_url_for_log("socks5://127.0.0.1:1080"),
            "socks5://127.0.0.1:1080"
        );
        // Malformed -> fully redacted, never echoed back.
        assert_eq!(proxy_url_for_log("not-a-url"), "***");
    }

    #[test]
    fn detects_raw_qr_acceptance_update() {
        let update =
            UpdatesLike::Updates(tl::enums::Updates::UpdateShort(tl::types::UpdateShort {
                update: tl::enums::Update::LoginToken,
                date: 0,
            }));
        assert!(is_login_token_update(update));
    }

    #[tokio::test]
    async fn startup_cleans_interrupted_qr_session() {
        let dir = tempfile::tempdir().unwrap();
        let account = "pending-qr-account";
        let session = dir.path().join(format!("{account}.session.enc"));
        let marker = dir.path().join(format!("{account}.qr-pending"));
        std::fs::write(&session, b"interrupted session").unwrap();
        std::fs::write(&marker, b"").unwrap();

        let manager = TelegramClientManager::with_key_provider(
            dir.path().to_path_buf(),
            1,
            String::new(),
            Arc::new(FileKeyProvider::new(dir.path().join("key"))),
        );
        assert!(manager.load_existing_sessions().await.unwrap().is_empty());
        assert!(!session.exists());
        assert!(!marker.exists());
    }
}
