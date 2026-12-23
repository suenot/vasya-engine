//! Account listing, logout and own avatar (parity with commands/auth.rs
//! logout/get_my_avatar).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Serialize;
use vasya_core::telegram::auth::UserInfo;
use vasya_core::telegram::client_manager::TelegramClientWrapper;

use crate::auth::UserId;
use crate::context::ServerContext;
use crate::error::ApiError;
use crate::flood::with_flood_wait_retry;
use crate::routes::account_client;
use crate::routes::telegram_auth::current_user_info;

#[derive(Serialize, async_graphql::SimpleObject)]
#[serde(rename_all = "camelCase")]
pub struct AccountSummary {
    pub account_id: String,
    pub phone: String,
    pub connected: bool,
    /// Who the account is. Known only while it is connected to Telegram.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

/// What Telegram said about an account, or when it last failed to say.
pub enum Profile {
    Known(UserInfo),
    Failed(Instant),
}

/// A listing never waits longer than this for Telegram.
const PROFILE_TIMEOUT: Duration = Duration::from_secs(5);
/// After a failure the next question waits this long, so listings stay quick.
const PROFILE_RETRY: Duration = Duration::from_secs(30);

impl AccountSummary {
    fn new(account_id: String, phone: Option<String>, user: Option<UserInfo>) -> Self {
        let connected = phone.is_some();
        let user = user.filter(|_| connected);
        let (user_id, first_name, last_name, username, own_phone) = match user {
            Some(u) => (
                Some(u.id),
                Some(u.first_name),
                u.last_name,
                u.username,
                u.phone,
            ),
            None => Default::default(),
        };
        Self {
            account_id,
            phone: phone.filter(|p| !p.is_empty()).unwrap_or(own_phone),
            connected,
            user_id,
            first_name,
            last_name,
            username,
        }
    }
}

/// Asks Telegram who the connected accounts are, all at once, skipping the
/// known ones and those that failed a moment ago.
async fn load_profiles(ctx: &ServerContext, clients: &[Arc<TelegramClientWrapper>]) {
    let mut asked = tokio::task::JoinSet::new();
    {
        let profiles = ctx.profiles.lock().await;
        for wrapper in clients {
            let ask = match profiles.get(&wrapper.account_id) {
                Some(Profile::Known(_)) => false,
                Some(Profile::Failed(at)) => at.elapsed() > PROFILE_RETRY,
                None => true,
            };
            if ask {
                let wrapper = wrapper.clone();
                asked.spawn(async move {
                    let user = tokio::time::timeout(PROFILE_TIMEOUT, current_user_info(&wrapper));
                    (wrapper.account_id.clone(), user.await)
                });
            }
        }
    }
    while let Some(answer) = asked.join_next().await {
        let Ok((account_id, user)) = answer else {
            continue;
        };
        // Signed out while Telegram was answering.
        if ctx.manager.get_client(&account_id).await.is_none() {
            continue;
        }
        let profile = match user {
            Ok(Ok(user)) => Profile::Known(user),
            _ => Profile::Failed(Instant::now()),
        };
        ctx.profiles.lock().await.insert(account_id, profile);
    }
}

pub(crate) async fn list_accounts_op(ctx: &ServerContext, user: &UserId) -> Vec<AccountSummary> {
    let mut accounts = Vec::new();
    for account_id in ctx.accounts.list_for(&user.0) {
        let wrapper = ctx.manager.get_client(&account_id).await;
        accounts.push((account_id, wrapper));
    }
    let clients: Vec<_> = accounts.iter().filter_map(|(_, w)| w.clone()).collect();
    load_profiles(ctx, &clients).await;

    let profiles = ctx.profiles.lock().await;
    accounts
        .into_iter()
        .map(|(account_id, wrapper)| {
            let user = match profiles.get(&account_id) {
                Some(Profile::Known(user)) => Some(user.clone()),
                _ => None,
            };
            AccountSummary::new(account_id, wrapper.map(|w| w.phone.clone()), user)
        })
        .collect()
}

pub async fn list_accounts(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
) -> Json<Vec<AccountSummary>> {
    Json(list_accounts_op(&ctx, &user.0).await)
}

pub(crate) async fn logout_op(
    ctx: &ServerContext,
    user: &UserId,
    account_id: &str,
) -> Result<(), ApiError> {
    tracing::info!(account_id = %account_id, "Logging out");
    ctx.accounts.ensure_access(&user.0, account_id)?;

    // A QR account may have been claimed just before session finalization.
    // Cancel that attempt before removing the account.
    if !ctx
        .manager
        .cancel_qr_login(account_id)
        .await
        .map_err(ApiError::internal)?
    {
        ctx.manager
            .remove_client(account_id)
            .await
            .map_err(|e| ApiError::internal(format!("Failed to logout: {e}")))?;
    }
    ctx.accounts.release(account_id)?;
    ctx.profiles.lock().await.remove(account_id);
    ctx.chat_cache.write().await.remove(account_id);
    ctx.chat_cache_at.write().await.remove(account_id);
    ctx.store_unsaved.lock().unwrap().remove(account_id);
    if let Some(store) = &ctx.store {
        let account = account_id.to_string();
        if let Err(e) = crate::sync_store::blocking(store, move |s| s.purge_account(&account)).await
        {
            tracing::warn!(account_id, error = %e, "store: purging the account failed");
        }
    }
    ctx.pending_logins.lock().await.remove(account_id);
    ctx.pending_passwords.lock().await.remove(account_id);
    Ok(())
}

pub async fn logout(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
    Path(account_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    logout_op(&ctx, &user.0, &account_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Own avatar as image bytes (the desktop command returns a local file path;
/// over HTTP the bytes themselves are the useful representation).
pub async fn my_avatar(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
    Path(account_id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    let wrapper = account_client(&ctx, &user.0, &account_id).await?;

    let avatars_dir = ctx.media_dir.join("avatars");
    tokio::fs::create_dir_all(&avatars_dir)
        .await
        .map_err(ApiError::internal)?;
    let file_path = avatars_dir.join(format!("me_{}.jpg", account_id));

    if !file_path.exists() {
        let me = wrapper
            .client
            .get_me()
            .await
            .map_err(|e| ApiError::telegram(format!("Failed to get user info: {e}")))?;
        let me_peer = grammers_client::types::Peer::User(me);

        let photo = with_flood_wait_retry(|| async {
            let mut photos = wrapper.client.iter_profile_photos(&me_peer);
            photos.next().await
        })
        .await
        .map_err(|e| ApiError::telegram(format!("Error getting own photos: {e}")))?;

        let Some(photo) = photo else {
            return Err(ApiError::NotFound("No profile photo".into()));
        };

        with_flood_wait_retry(|| async { wrapper.client.download_media(&photo, &file_path).await })
            .await
            .map_err(|e| ApiError::telegram(format!("Failed to download own avatar: {e}")))?;
    }

    crate::routes::media::serve_file(&file_path, "image/jpeg", "inline").await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ann() -> UserInfo {
        UserInfo {
            id: 7,
            first_name: "Ann".into(),
            last_name: None,
            username: Some("ann".into()),
            phone: "15550100".into(),
        }
    }

    #[test]
    fn a_connected_account_says_who_it_is() {
        let json = |a: AccountSummary| serde_json::to_value(a).unwrap();
        assert_eq!(
            json(AccountSummary::new(
                "a".into(),
                Some(String::new()),
                Some(ann())
            )),
            serde_json::json!({"accountId": "a", "phone": "15550100", "connected": true,
                "userId": 7, "firstName": "Ann", "username": "ann"})
        );
        // Not connected, or Telegram did not answer: the fields older clients know.
        assert_eq!(
            json(AccountSummary::new("a".into(), None, Some(ann()))),
            serde_json::json!({"accountId": "a", "phone": "", "connected": false})
        );
        assert_eq!(
            json(AccountSummary::new("a".into(), Some("1".into()), None)),
            serde_json::json!({"accountId": "a", "phone": "1", "connected": true})
        );
    }
}
