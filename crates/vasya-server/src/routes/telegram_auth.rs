//! Server-side Telegram login flow (parity with commands/auth.rs and
//! commands/settings.rs credential commands).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};
use grammers_client::SignInError;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vasya_core::telegram::auth::QrLoginStatus;

use crate::agent_keys::AgentIdentity;
use crate::auth::UserId;
use crate::context::ServerContext;
use crate::dto::UserInfo;
use crate::error::ApiError;

/// Mask a phone number for logging — keep only the last 4 digits.
fn mask_phone(phone: &str) -> String {
    let digits: Vec<char> = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() <= 4 {
        return "***".to_string();
    }
    let last4: String = digits[digits.len() - 4..].iter().collect();
    format!("***{}", last4)
}

// Credential management lives in `routes::telegram_creds` (per-user + admin).

#[derive(Deserialize)]
pub struct LoginCodeRequest {
    pub phone: String,
}

#[derive(Serialize, async_graphql::SimpleObject)]
#[serde(rename_all = "camelCase")]
pub struct LoginCodeResponse {
    pub account_id: String,
    pub phone: String,
}

pub(crate) async fn request_login_code_op(
    ctx: &ServerContext,
    user: &UserId,
    phone: String,
) -> Result<LoginCodeResponse, ApiError> {
    // Use the caller's own Telegram credentials if they set any, else the
    // server's global default (see routes::telegram_creds).
    let (api_id, api_hash) = crate::routes::telegram_creds::resolve_credentials(ctx, &user.0)
        .await?
        .ok_or_else(|| ApiError::BadRequest("Telegram API credentials not configured".into()))?;

    tracing::info!(phone = %mask_phone(&phone), api_id, "Requesting login code");

    ctx.rate.check_mutation(&phone)?;

    let account_id = Uuid::new_v4().to_string();
    // The creator owns the account from the start.
    ctx.accounts.ensure_access(&user.0, &account_id)?;

    let wrapper = ctx
        .manager
        .create_client_with_api_id(account_id.clone(), phone.clone(), api_id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to create client: {e}")))?;

    let token = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        wrapper.client.request_login_code(&phone, &api_hash),
    )
    .await
    .map_err(|_| ApiError::Telegram("Request timed out".into()))?
    .map_err(|e| ApiError::telegram(format!("Failed to request login code: {e}")))?;

    ctx.pending_logins
        .lock()
        .await
        .insert(account_id.clone(), token);

    tracing::info!(account_id = %account_id, "Login code requested");
    Ok(LoginCodeResponse { account_id, phone })
}

pub async fn request_login_code(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
    Json(req): Json<LoginCodeRequest>,
) -> Result<Json<LoginCodeResponse>, ApiError> {
    crate::providers::ensure_enabled(&ctx, crate::channel_telegram::TELEGRAM)?;
    Ok(Json(request_login_code_op(&ctx, &user.0, req.phone).await?))
}

/// A login token is a short-lived credential. The response containing its URL
/// must not be cached or written to logs by this handler.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QrLoginResponse {
    pub account_id: String,
    pub url: String,
    pub expires_at: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrAccountRequest {
    pub account_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrPasswordRequest {
    pub account_id: String,
    pub password: String,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QrLoginOutcome {
    Pending {
        url: String,
        #[serde(rename = "expiresAt")]
        expires_at: i32,
    },
    PasswordRequired,
    Authorized {
        user: UserInfo,
    },
}

fn no_store<T>(value: T) -> ([(&'static str, &'static str); 1], Json<T>) {
    ([("cache-control", "no-store")], Json(value))
}

fn check_qr_agent_start(agent: Option<&AgentIdentity>) -> Result<(), ApiError> {
    if agent.is_some_and(|agent| {
        agent
            .account_ids
            .as_ref()
            .is_some_and(|ids| !ids.is_empty())
    }) {
        return Err(ApiError::Forbidden(
            "An account-restricted agent key cannot create a new account".into(),
        ));
    }
    Ok(())
}

fn check_qr_access(
    ctx: &ServerContext,
    user: &UserId,
    agent: Option<&AgentIdentity>,
    account_id: &str,
) -> Result<(), ApiError> {
    if !ctx.accounts.is_pending_owner(&user.0, account_id)
        && !ctx.accounts.is_owner(&user.0, account_id)
    {
        return Err(ApiError::NotFound("QR login session not found".into()));
    }
    if agent.is_some_and(|agent| !agent.allows_account(account_id)) {
        return Err(ApiError::Forbidden("account not in key allowlist".into()));
    }
    Ok(())
}

async fn qr_lock(
    ctx: &ServerContext,
    account_id: &str,
) -> Result<Arc<tokio::sync::Mutex<()>>, ApiError> {
    ctx.qr_locks
        .lock()
        .await
        .get(account_id)
        .cloned()
        .ok_or_else(|| ApiError::NotFound("QR login session not found".into()))
}

pub async fn start_qr_login(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    agent: Option<Extension<AgentIdentity>>,
) -> Result<([(&'static str, &'static str); 1], Json<QrLoginResponse>), ApiError> {
    crate::providers::ensure_enabled(&ctx, crate::channel_telegram::TELEGRAM)?;
    check_qr_agent_start(agent.as_ref().map(|a| &a.0))?;
    ctx.rate.check_mutation(&user.0)?;
    let (api_id, api_hash) = crate::routes::telegram_creds::resolve_credentials(&ctx, &user.0)
        .await?
        .ok_or_else(|| ApiError::BadRequest("Telegram API credentials not configured".into()))?;

    let account_id = Uuid::new_v4().to_string();
    let result = ctx
        .manager
        .start_qr_login(account_id.clone(), api_id, api_hash)
        .await;
    match result {
        Ok(code) => {
            if let Err(error) = ctx.accounts.reserve_pending(&user.0, &account_id) {
                ctx.manager
                    .cancel_qr_login(&account_id)
                    .await
                    .map_err(ApiError::internal)?;
                return Err(error);
            }
            ctx.qr_locks
                .lock()
                .await
                .insert(account_id.clone(), Arc::new(tokio::sync::Mutex::new(())));
            let expiry_ctx = ctx.clone();
            let expiry_account_id = account_id.clone();
            let expiry_owner = user.0;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(360)).await;
                if let Err(error) = expiry_ctx.manager.cancel_qr_login(&expiry_account_id).await {
                    tracing::warn!(account_id = %expiry_account_id, error = %error, "Failed to expire QR login");
                }
                if expiry_ctx
                    .manager
                    .get_client(&expiry_account_id)
                    .await
                    .is_none()
                    && expiry_ctx
                        .accounts
                        .is_owner(&expiry_owner, &expiry_account_id)
                {
                    if let Err(error) = expiry_ctx.accounts.release(&expiry_account_id) {
                        tracing::warn!(account_id = %expiry_account_id, error = %error, "Failed to release expired QR account");
                    }
                }
                expiry_ctx.accounts.release_pending(&expiry_account_id);
                expiry_ctx.qr_locks.lock().await.remove(&expiry_account_id);
            });
            Ok(no_store(QrLoginResponse {
                account_id,
                url: code.url,
                expires_at: code.expires_at,
            }))
        }
        Err(error) => {
            if let Err(cleanup_error) = ctx.manager.cancel_qr_login(&account_id).await {
                tracing::warn!(account_id = %account_id, error = %cleanup_error, "Failed to clean up QR login");
            }
            Err(ApiError::telegram(format!(
                "Failed to start QR login: {error}"
            )))
        }
    }
}

pub async fn poll_qr_login(
    State(ctx): State<Arc<ServerContext>>,
    Extension(owner): Extension<UserId>,
    agent: Option<Extension<AgentIdentity>>,
    Json(req): Json<QrAccountRequest>,
) -> Result<([(&'static str, &'static str); 1], Json<QrLoginOutcome>), ApiError> {
    crate::providers::ensure_enabled(&ctx, crate::channel_telegram::TELEGRAM)?;
    let lock = qr_lock(&ctx, &req.account_id).await?;
    let _guard = lock.lock().await;
    check_qr_access(&ctx, &owner, agent.as_ref().map(|a| &a.0), &req.account_id)?;
    let status = ctx
        .manager
        .poll_qr_login(&req.account_id)
        .await
        .map_err(|e| ApiError::telegram(format!("Failed to check QR login: {e}")))?;
    let outcome = match status {
        QrLoginStatus::Pending(code) => QrLoginOutcome::Pending {
            url: code.url,
            expires_at: code.expires_at,
        },
        QrLoginStatus::PasswordRequired => QrLoginOutcome::PasswordRequired,
        QrLoginStatus::Authorized => {
            ctx.accounts.promote_pending(&owner.0, &req.account_id)?;
            let user = ctx
                .manager
                .finish_qr_login(&req.account_id, ctx.updates_context())
                .await
                .map_err(ApiError::internal)?;
            QrLoginOutcome::Authorized { user }
        }
    };
    Ok(no_store(outcome))
}

pub async fn check_qr_password(
    State(ctx): State<Arc<ServerContext>>,
    Extension(owner): Extension<UserId>,
    agent: Option<Extension<AgentIdentity>>,
    Json(req): Json<QrPasswordRequest>,
) -> Result<([(&'static str, &'static str); 1], Json<QrLoginOutcome>), ApiError> {
    crate::providers::ensure_enabled(&ctx, crate::channel_telegram::TELEGRAM)?;
    let lock = qr_lock(&ctx, &req.account_id).await?;
    let _guard = lock.lock().await;
    check_qr_access(&ctx, &owner, agent.as_ref().map(|a| &a.0), &req.account_id)?;
    let authorized = ctx
        .manager
        .check_qr_password(&req.account_id, req.password.as_bytes())
        .await
        .map_err(|e| ApiError::telegram(format!("Failed to check 2FA password: {e}")))?;
    if !authorized {
        return Err(ApiError::BadRequest("Incorrect 2FA password".into()));
    }
    ctx.accounts.promote_pending(&owner.0, &req.account_id)?;
    let user = ctx
        .manager
        .finish_qr_login(&req.account_id, ctx.updates_context())
        .await
        .map_err(ApiError::internal)?;
    Ok(no_store(QrLoginOutcome::Authorized { user }))
}

pub async fn cancel_qr_login(
    State(ctx): State<Arc<ServerContext>>,
    Extension(owner): Extension<UserId>,
    agent: Option<Extension<AgentIdentity>>,
    Json(req): Json<QrAccountRequest>,
) -> Result<StatusCode, ApiError> {
    crate::providers::ensure_enabled(&ctx, crate::channel_telegram::TELEGRAM)?;
    let lock = qr_lock(&ctx, &req.account_id).await?;
    let _guard = lock.lock().await;
    check_qr_access(&ctx, &owner, agent.as_ref().map(|a| &a.0), &req.account_id)?;
    if !ctx.accounts.is_pending_owner(&owner.0, &req.account_id) {
        return Err(ApiError::BadRequest("QR login already completed".into()));
    }
    let cancelled = ctx
        .manager
        .cancel_qr_login(&req.account_id)
        .await
        .map_err(ApiError::internal)?;
    if !cancelled {
        ctx.accounts.release_pending(&req.account_id);
        return Err(ApiError::NotFound("QR login session not found".into()));
    }
    ctx.accounts.release_pending(&req.account_id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyCodeRequest {
    pub account_id: String,
    pub code: String,
}

/// Transport-neutral login step result; REST and GraphQL map it to their
/// own response shapes.
pub(crate) enum LoginResult {
    Authorized(UserInfo),
    PasswordRequired,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase", untagged)]
pub enum LoginOutcome {
    Authorized {
        status: &'static str,
        user: UserInfo,
    },
    PasswordRequired {
        status: &'static str,
    },
}

impl From<LoginResult> for LoginOutcome {
    fn from(result: LoginResult) -> Self {
        match result {
            LoginResult::Authorized(user) => Self::Authorized {
                status: "authorized",
                user,
            },
            LoginResult::PasswordRequired => Self::PasswordRequired {
                status: "password_required",
            },
        }
    }
}

pub(crate) async fn verify_code_op(
    ctx: &ServerContext,
    user: &UserId,
    account_id: String,
    code: String,
) -> Result<LoginResult, ApiError> {
    tracing::info!(account_id = %account_id, "Verifying code");

    ctx.accounts.ensure_access(&user.0, &account_id)?;

    let login_token = ctx
        .pending_logins
        .lock()
        .await
        .remove(&account_id)
        .ok_or_else(|| ApiError::BadRequest("Login session expired or invalid".into()))?;

    let wrapper = ctx
        .manager
        .get_client(&account_id)
        .await
        .ok_or_else(|| ApiError::NotFound("Client not found".into()))?;

    match wrapper.client.sign_in(&login_token, &code).await {
        Ok(_user) => {
            finish_login(ctx, &account_id).await?;
            let user_info = current_user_info(&wrapper).await?;
            tracing::info!(account_id = %account_id, "User signed in successfully");
            Ok(LoginResult::Authorized(user_info))
        }
        Err(SignInError::PasswordRequired(password_token)) => {
            ctx.pending_passwords
                .lock()
                .await
                .insert(account_id.clone(), password_token);
            Ok(LoginResult::PasswordRequired)
        }
        Err(e) => Err(ApiError::telegram(format!("Sign in failed: {e}"))),
    }
}

pub async fn verify_code(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
    Json(req): Json<VerifyCodeRequest>,
) -> Result<Json<LoginOutcome>, ApiError> {
    crate::providers::ensure_enabled(&ctx, crate::channel_telegram::TELEGRAM)?;
    let result = verify_code_op(&ctx, &user.0, req.account_id, req.code).await?;
    Ok(Json(result.into()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckPasswordRequest {
    pub account_id: String,
    pub password: String,
}

pub(crate) async fn check_password_op(
    ctx: &ServerContext,
    user: &UserId,
    account_id: String,
    password: String,
) -> Result<UserInfo, ApiError> {
    tracing::info!(account_id = %account_id, "Checking 2FA password");

    ctx.accounts.ensure_access(&user.0, &account_id)?;

    let password_token = ctx
        .pending_passwords
        .lock()
        .await
        .remove(&account_id)
        .ok_or_else(|| ApiError::BadRequest("2FA session expired or invalid".into()))?;

    let wrapper = ctx
        .manager
        .get_client(&account_id)
        .await
        .ok_or_else(|| ApiError::NotFound("Client not found".into()))?;

    wrapper
        .client
        .check_password(password_token, password.as_bytes())
        .await
        .map_err(|e| ApiError::telegram(format!("Password check failed: {e}")))?;

    finish_login(ctx, &account_id).await?;
    let user_info = current_user_info(&wrapper).await?;
    tracing::info!(account_id = %account_id, "User signed in with 2FA");
    Ok(user_info)
}

pub async fn check_password(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
    Json(req): Json<CheckPasswordRequest>,
) -> Result<Json<LoginOutcome>, ApiError> {
    crate::providers::ensure_enabled(&ctx, crate::channel_telegram::TELEGRAM)?;
    let user_info = check_password_op(&ctx, &user.0, req.account_id, req.password).await?;
    Ok(Json(LoginOutcome::Authorized {
        status: "authorized",
        user: user_info,
    }))
}

/// Persist the session and start the update pump (events → bus).
async fn finish_login(ctx: &ServerContext, account_id: &str) -> Result<(), ApiError> {
    ctx.manager
        .save_session(account_id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to save session: {e}")))?;

    if let Err(e) = ctx
        .manager
        .start_updates(account_id, ctx.updates_context())
        .await
    {
        tracing::error!(error = %e, "Failed to start updates handler");
    }
    Ok(())
}

pub(crate) async fn current_user_info(
    wrapper: &vasya_core::telegram::client_manager::TelegramClientWrapper,
) -> Result<UserInfo, ApiError> {
    let me = wrapper
        .client
        .get_me()
        .await
        .map_err(|e| ApiError::telegram(format!("Failed to get user info: {e}")))?;
    Ok(UserInfo {
        id: me.raw.id(),
        first_name: me.first_name().unwrap_or("").to_string(),
        last_name: me.last_name().map(|s| s.to_string()),
        username: me.username().map(|s| s.to_string()),
        phone: me.phone().unwrap_or(&wrapper.phone).to_string(),
    })
}
