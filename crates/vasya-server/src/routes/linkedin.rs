//! LinkedIn account management (human session only, see policy.rs). Reading and sending goes
//! through the generic `/providers/linkedin/...` routes. The accounts and their sessions live in
//! the linkedin-automation service; the owner signs in in a browser window it opens.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::Json;
use vasya_channel_linkedin::{AccountInfo, LinkedInProvider};

use crate::context::ServerContext;
use crate::error::ApiError;
use crate::providers::{ensure_enabled, provider_error};

fn provider(ctx: &ServerContext) -> Result<&Arc<LinkedInProvider>, ApiError> {
    ensure_enabled(ctx, "linkedin")?;
    ctx.linkedin
        .as_ref()
        .ok_or_else(|| ApiError::NotImplemented("linkedin provider is not available".into()))
}

pub async fn list_accounts(
    State(ctx): State<Arc<ServerContext>>,
) -> Result<Json<Vec<AccountInfo>>, ApiError> {
    provider(&ctx)?
        .accounts()
        .await
        .map(Json)
        .map_err(provider_error)
}

async fn open_window(
    ctx: &ServerContext,
    account: Option<&str>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let account = provider(ctx)?
        .sign_in(account)
        .await
        .map_err(provider_error)?;
    Ok(Json(
        serde_json::json!({ "account_id": account, "status": "signing_in" }),
    ))
}

pub async fn add_account(
    State(ctx): State<Arc<ServerContext>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    open_window(&ctx, None).await
}

pub async fn sign_in(
    State(ctx): State<Arc<ServerContext>>,
    Path(acc): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    open_window(&ctx, Some(&acc)).await
}

pub async fn delete_account(
    State(ctx): State<Arc<ServerContext>>,
    Path(acc): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    provider(&ctx)?.remove(&acc).await.map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}
