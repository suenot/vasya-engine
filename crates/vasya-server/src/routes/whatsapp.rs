//! WhatsApp account management (human session only, see policy.rs), export
//! import, and the public Cloud API webhook. Reading chats and sending go
//! through the generic `/providers/whatsapp/...` routes.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use serde::Deserialize;
use vasya_channel_whatsapp::{
    title_from_filename, AccountInfo, CloudConfig, DateOrder, ImportReport, ImportRequest,
    MAX_IMPORT_BYTES,
};

use crate::auth::UserId;
use crate::context::ServerContext;
use crate::error::ApiError;
use crate::providers::{ensure_enabled, provider_error};
use crate::whatsapp::valid_owner;

const ID: &str = "whatsapp";

/// Import bodies carry whole export files inside JSON.
pub const IMPORT_BODY_LIMIT: usize = MAX_IMPORT_BYTES + 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AddAccount {
    /// Chats loaded from "Export chat" files. `me` is your own name in those files.
    Import { label: String, me: Option<String> },
    /// A personal number linked as a WhatsApp Web device through the sidecar.
    /// Breaks WhatsApp's terms; `accept_tos_risk` must be true.
    Personal { label: String, accept_tos_risk: Option<bool> },
    /// One official Cloud API number.
    Cloud {
        label: String,
        phone_number_id: String,
        access_token: String,
        app_secret: String,
        verify_token: String,
        api_version: Option<String>,
    },
}

fn provider(ctx: &ServerContext) -> Result<&Arc<vasya_channel_whatsapp::WhatsAppProvider>, ApiError> {
    ensure_enabled(ctx, ID)?;
    ctx.whatsapp
        .as_ref()
        .ok_or_else(|| ApiError::NotImplemented("WhatsApp provider is not available".into()))
}

pub async fn add_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Json(req): Json<AddAccount>,
) -> Result<Json<AccountInfo>, ApiError> {
    let p = provider(&ctx)?;
    match req {
        AddAccount::Import { label, me } => p.add_import_account(&user.0, &label, me).await,
        AddAccount::Personal { label, accept_tos_risk } => {
            p.add_personal_account(&user.0, &label, accept_tos_risk.unwrap_or(false)).await
        }
        AddAccount::Cloud {
            label,
            phone_number_id,
            access_token,
            app_secret,
            verify_token,
            api_version,
        } => {
            let cfg = CloudConfig {
                phone_number_id: phone_number_id.trim().to_string(),
                access_token,
                app_secret,
                verify_token,
                api_version: api_version.unwrap_or_else(|| "v21.0".into()),
            };
            p.add_cloud_account(&user.0, &label, cfg).await
        }
    }
    .map(Json)
    .map_err(provider_error)
}

pub async fn list_accounts(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
) -> Result<Json<Vec<AccountInfo>>, ApiError> {
    provider(&ctx)?.accounts(&user.0).map(Json).map_err(provider_error)
}

pub async fn delete_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    provider(&ctx)?.remove(&user.0, &acc).await.map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct ImportBody {
    /// Whole text of the exported .txt file.
    pub text: String,
    /// Chat title. When absent it is taken from `filename`.
    pub title: Option<String>,
    pub filename: Option<String>,
    /// "auto" (default), "day_first" or "month_first".
    pub date_order: Option<String>,
    /// UTC offset of the phone that made the export, minutes east of UTC.
    pub utc_offset_minutes: Option<i32>,
}

pub async fn import_export(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
    Json(body): Json<ImportBody>,
) -> Result<Json<ImportReport>, ApiError> {
    let title = match (body.title, body.filename) {
        (Some(t), _) if !t.trim().is_empty() => t,
        (_, Some(f)) if !f.trim().is_empty() => title_from_filename(&f),
        _ => return Err(ApiError::BadRequest("give a title or the export file name".into())),
    };
    let order = match body.date_order.as_deref() {
        None | Some("auto") => DateOrder::Auto,
        Some("day_first") => DateOrder::DayFirst,
        Some("month_first") => DateOrder::MonthFirst,
        Some(_) => return Err(ApiError::BadRequest("date_order must be auto, day_first or month_first".into())),
    };
    provider(&ctx)?
        .import_export(
            &user.0,
            &acc,
            ImportRequest {
                text: body.text,
                title,
                order,
                utc_offset_minutes: body.utc_offset_minutes.unwrap_or(0),
            },
        )
        .await
        .map(Json)
        .map_err(provider_error)
}

#[derive(Deserialize)]
pub struct VerifyQuery {
    #[serde(rename = "hub.mode")]
    mode: Option<String>,
    #[serde(rename = "hub.verify_token")]
    token: Option<String>,
    #[serde(rename = "hub.challenge")]
    challenge: Option<String>,
}

/// Public. Meta's subscription handshake: echoes the challenge when the verify token matches.
pub async fn webhook_verify(
    State(ctx): State<Arc<ServerContext>>,
    Path((owner, acc)): Path<(String, String)>,
    Query(q): Query<VerifyQuery>,
) -> Result<impl IntoResponse, ApiError> {
    if !valid_owner(&owner) {
        return Err(ApiError::NotFound("not found".into()));
    }
    let challenge = provider(&ctx)?
        .webhook_verify(
            &owner,
            &acc,
            q.mode.as_deref().unwrap_or(""),
            q.token.as_deref().unwrap_or(""),
            q.challenge.as_deref().unwrap_or(""),
        )
        .map_err(provider_error)?;
    // Plain text, never HTML: the challenge is attacker-influenced.
    Ok((
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        challenge,
    ))
}

/// Public. Signed delivery of incoming messages; the signature is the only credential.
pub async fn webhook_receive(
    State(ctx): State<Arc<ServerContext>>,
    Path((owner, acc)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !valid_owner(&owner) {
        return Err(ApiError::NotFound("not found".into()));
    }
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let stored = provider(&ctx)?
        .webhook_receive(&owner, &acc, signature, &body)
        .await
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "stored": stored })))
}

/// The saved attachment of a message of a personal account (human session only).
pub async fn media(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path((acc, message)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let (bytes, mime) = provider(&ctx)?.personal_media(&user.0, &acc, &message).await.map_err(provider_error)?;
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, mime),
            (axum::http::header::CACHE_CONTROL, "private, max-age=86400".to_string()),
        ],
        bytes,
    ))
}

/// Unread counters of the chats of a personal account (human session only).
pub async fn unread(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
) -> Result<Json<std::collections::BTreeMap<String, u32>>, ApiError> {
    provider(&ctx)?.personal_unread(&user.0, &acc).await.map(Json).map_err(provider_error)
}

/// The owner opened a chat: reset its unread counter (human session only).
pub async fn mark_read(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path((acc, chat)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    provider(&ctx)?.personal_mark_read(&user.0, &acc, &chat).await.map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Send a file from a personal account: raw body, metadata in headers (x-file-name and x-caption are
/// percent-encoded), the same contract as Telegram's media route.
pub async fn send_media(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path((acc, chat)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<vasya_channel::Message>, ApiError> {
    use percent_encoding::percent_decode_str;
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let decoded = |value: String| -> Result<String, ApiError> {
        percent_decode_str(&value).decode_utf8().map(|s| s.to_string()).map_err(|_| ApiError::BadRequest("Invalid percent-encoding in header".into()))
    };
    let name = header("x-file-name").map(decoded).transpose()?;
    let caption = header("x-caption").map(decoded).transpose()?;
    let mime = header("x-mime-type").unwrap_or_else(|| "application/octet-stream".into());
    provider(&ctx)?
        .personal_send_media(&user.0, &acc, &chat, body.to_vec(), &mime, name.as_deref(), caption.as_deref())
        .await
        .map(Json)
        .map_err(provider_error)
}

#[derive(serde::Deserialize)]
pub struct EditBody {
    text: String,
}

/// Replace the text of one of our own messages of a personal account (human session only).
pub async fn edit_message(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path((acc, chat, message)): Path<(String, String, String)>,
    Json(body): Json<EditBody>,
) -> Result<Json<vasya_channel::Message>, ApiError> {
    provider(&ctx)?
        .personal_edit(&user.0, &acc, &chat, &message, &body.text)
        .await
        .map(Json)
        .map_err(provider_error)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteBody {
    message_ids: Vec<String>,
}

/// Delete messages of a personal account: our own for everyone, others' only from this history (human session only).
pub async fn delete_messages(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path((acc, chat)): Path<(String, String)>,
    Json(body): Json<DeleteBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let deleted = provider(&ctx)?
        .personal_delete(&user.0, &acc, &chat, &body.message_ids)
        .await
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

/// The profile picture of a chat or sender of a personal account (human session only).
pub async fn avatar(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path((acc, jid)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let (bytes, mime) = provider(&ctx)?.personal_avatar(&user.0, &acc, &jid).await.map_err(provider_error)?;
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, mime),
            (axum::http::header::CACHE_CONTROL, "private, max-age=3600".to_string()),
        ],
        bytes,
    ))
}

pub async fn pairing(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
) -> Result<Json<vasya_channel_whatsapp::Pairing>, ApiError> {
    provider(&ctx)?.pairing(&user.0, &acc).await.map(Json).map_err(provider_error)
}

/// Sidecar-only: pushes one message of a linked personal account. Authenticated
/// by the shared bearer token (constant-time compare), never by a user session.
pub async fn personal_ingest(
    State(ctx): State<Arc<ServerContext>>,
    Path((owner, acc)): Path<(String, String)>,
    headers: HeaderMap,
    Json(m): Json<vasya_channel_whatsapp::IngestMessage>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !valid_owner(&owner) {
        return Err(ApiError::NotFound("not found".into()));
    }
    let want = ctx.whatsapp_personal_token.as_deref().unwrap_or("");
    let got = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let same = !want.is_empty()
        && got.len() == want.len()
        && got.bytes().zip(want.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    if !same {
        return Err(ApiError::Unauthorized);
    }
    provider(&ctx)?.personal_ingest(&owner, &acc, m).await.map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}
