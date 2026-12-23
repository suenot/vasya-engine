//! The left rail of the app: the order of accounts and agent pages, and the
//! folders they are grouped into.
//!
//! One layout per user, so every browser and device of that user shows the same
//! rail. It is app UI state: the engine checks its shape and size, never what the
//! ids point at. Human sessions only (`policy.rs`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::State;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use vasya_core::events::EventSink;

use crate::auth::UserId;
use crate::context::ServerContext;
use crate::error::ApiError;

/// Sent to the user's open apps after a save. The bus payload names the user;
/// `routes::events` delivers it to that user only and leaves the name out.
pub const EVENT: &str = "rail:changed";

/// Largest accepted request body.
pub const MAX_BODY: usize = 128 * 1024;
const MAX_ITEMS: usize = 1_000;
const MAX_ID: usize = 256;
const MAX_NAME: usize = 256;
const MAX_COLOR: usize = 32;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RailEntry {
    /// An account, or an agent page as `page:<id>`.
    Account { id: String },
    Folder {
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        color: String,
        #[serde(default)]
        open: bool,
        accounts: Vec<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RailUpdate {
    pub layout: Vec<RailEntry>,
    /// The group each agent page was last placed by.
    #[serde(default)]
    pub page_hints: BTreeMap<String, String>,
}

/// `revision` grows by one with every save; 0 means nothing was saved yet.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RailState {
    pub revision: u64,
    pub layout: Vec<RailEntry>,
    pub page_hints: BTreeMap<String, String>,
}

fn validate(update: &RailUpdate) -> Result<(), ApiError> {
    let bad = |what: &str| Err(ApiError::BadRequest(format!("rail layout: {what}")));
    let bad_id = |id: &String| id.is_empty() || id.len() > MAX_ID;
    let mut items = update.page_hints.len();
    for entry in &update.layout {
        items += 1;
        match entry {
            RailEntry::Account { id } if bad_id(id) => return bad("invalid id"),
            RailEntry::Account { .. } => {}
            RailEntry::Folder {
                id,
                name,
                color,
                accounts,
                ..
            } => {
                items += accounts.len();
                if bad_id(id) || accounts.iter().any(bad_id) {
                    return bad("invalid id");
                }
                if name.chars().count() > MAX_NAME || color.len() > MAX_COLOR {
                    return bad("folder name or color too long");
                }
            }
        }
    }
    if items > MAX_ITEMS {
        return bad("too many items");
    }
    if update
        .page_hints
        .iter()
        .any(|(page, group)| bad_id(page) || group.chars().count() > MAX_NAME)
    {
        return bad("invalid page hint");
    }
    Ok(())
}

fn store_path(ctx: &ServerContext, user: &UserId) -> PathBuf {
    // User ids are uuids or "local", as in `routes::folders`.
    ctx.data_dir
        .join("ui-state")
        .join(&user.0)
        .join("rail.json")
}

async fn read(path: &Path) -> Result<RailState, ApiError> {
    match tokio::fs::read(path).await {
        Ok(raw) => serde_json::from_slice(&raw).map_err(ApiError::internal),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RailState::default()),
        Err(e) => Err(ApiError::internal(e)),
    }
}

/// Writes next to the file and renames, so a crash cannot leave half a layout.
async fn write(path: &Path, state: &RailState) -> Result<(), ApiError> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(ApiError::internal)?;
    }
    let raw = serde_json::to_vec_pretty(state).map_err(ApiError::internal)?;
    let part = path.with_extension("json.part");
    tokio::fs::write(&part, raw)
        .await
        .map_err(ApiError::internal)?;
    tokio::fs::rename(&part, path)
        .await
        .map_err(ApiError::internal)
}

pub async fn get_rail(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
) -> Result<Json<RailState>, ApiError> {
    Ok(Json(read(&store_path(&ctx, &user.0)).await?))
}

pub async fn put_rail(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
    Json(update): Json<RailUpdate>,
) -> Result<Json<RailState>, ApiError> {
    validate(&update)?;
    let path = store_path(&ctx, &user.0);
    let _one_writer = ctx.rail_lock.lock().await;
    let old = read(&path).await?;
    if old.revision > 0 && old.layout == update.layout && old.page_hints == update.page_hints {
        return Ok(Json(old));
    }
    let state = RailState {
        revision: old.revision + 1,
        layout: update.layout,
        page_hints: update.page_hints,
    };
    write(&path, &state).await?;
    ctx.events.emit(
        EVENT,
        serde_json::json!({ "userId": user.0 .0, "revision": state.revision }),
    );
    Ok(Json(state))
}
