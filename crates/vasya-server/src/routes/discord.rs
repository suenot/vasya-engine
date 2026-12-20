//! Discord bot account management (human session only, see policy.rs). Reading and sending goes
//! through the generic `/providers/discord/...` routes. The needs-reply list is readable by an
//! agent key with the `messages:read` scope.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::{Extension, Json};
use serde::Deserialize;
use vasya_channel_discord::inbox::NeedsReply;
use vasya_channel_discord::AccountInfo;

use crate::auth::UserId;
use crate::context::ServerContext;
use crate::error::ApiError;
use crate::providers::{ensure_enabled, provider_error};

const ID: &str = "discord";

#[derive(Deserialize)]
pub struct AddAccount {
    pub token: String,
}

impl std::fmt::Debug for AddAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddAccount").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
pub struct SetWatch {
    pub channels: Vec<String>,
}

#[derive(Deserialize)]
pub struct InboxQuery {
    limit: Option<usize>,
}

fn provider(
    ctx: &ServerContext,
) -> Result<&Arc<vasya_channel_discord::DiscordProvider>, ApiError> {
    ensure_enabled(ctx, ID)?;
    ctx.discord
        .as_ref()
        .ok_or_else(|| ApiError::NotImplemented("discord provider is not available".into()))
}

pub async fn add_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Json(req): Json<AddAccount>,
) -> Result<Json<AccountInfo>, ApiError> {
    provider(&ctx)?
        .add(&user.0, req.token)
        .await
        .map(Json)
        .map_err(provider_error)
}

pub async fn list_accounts(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
) -> Result<Json<Vec<AccountInfo>>, ApiError> {
    provider(&ctx)?
        .accounts(&user.0)
        .map(Json)
        .map_err(provider_error)
}

pub async fn delete_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    provider(&ctx)?
        .remove(&user.0, &acc)
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn set_watch(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
    Json(req): Json<SetWatch>,
) -> Result<Json<AccountInfo>, ApiError> {
    provider(&ctx)?
        .set_watch(&user.0, &acc, req.channels)
        .map(Json)
        .map_err(provider_error)
}

/// Messages that still wait for an answer from the bot, newest first.
pub async fn inbox(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
    Query(q): Query<InboxQuery>,
) -> Result<Json<Vec<NeedsReply>>, ApiError> {
    provider(&ctx)?
        .needs_reply(&user.0, &acc, q.limit.unwrap_or(50))
        .map(Json)
        .map_err(provider_error)
}
