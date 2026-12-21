//! Peer resolution, ported from the app's commands/peer_resolve.rs:
//! cache first (O(1)), dialog iteration fallback with progressive caching.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use grammers_session::defs::PeerRef;
use vasya_core::telegram::client_manager::TelegramClientWrapper;

use crate::error::ApiError;

/// Chat ids a full dialog listing did not find, per account. Asking again within this time answers
/// "not found" at once: each miss costs a listing of every dialog, and repeated ones trip FLOOD_WAIT.
const MISS_TTL: Duration = Duration::from_secs(600);
static MISSES: LazyLock<Mutex<HashMap<(String, i64), Instant>>> = LazyLock::new(Default::default);

fn recent_miss(account_id: &str, chat_id: i64) -> bool {
    let misses = MISSES.lock().unwrap_or_else(|e| e.into_inner());
    misses
        .get(&(account_id.to_string(), chat_id))
        .is_some_and(|at| at.elapsed() < MISS_TTL)
}

fn remember_miss(account_id: &str, chat_id: i64) {
    let mut misses = MISSES.lock().unwrap_or_else(|e| e.into_inner());
    misses.retain(|_, at| at.elapsed() < MISS_TTL);
    misses.insert((account_id.to_string(), chat_id), Instant::now());
}

/// A chat the server has already listed, without asking Telegram. For callers that may come
/// often and can wait, such as chat pictures: `resolve_peer` walks every dialog on a miss.
pub async fn cached_peer(wrapper: &TelegramClientWrapper, chat_id: i64) -> Option<grammers_client::types::Peer> {
    wrapper.peers.read().await.get(&chat_id).cloned()
}

pub async fn resolve_peer(
    wrapper: &TelegramClientWrapper,
    chat_id: i64,
) -> Result<grammers_client::types::Peer, ApiError> {
    {
        let peers = wrapper.peers.read().await;
        if let Some(peer) = peers.get(&chat_id) {
            return Ok(peer.clone());
        }
    }

    if recent_miss(&wrapper.account_id, chat_id) {
        return Err(ApiError::NotFound(format!("Chat {chat_id} not found")));
    }

    tracing::warn!(chat_id = chat_id, "Peer not in cache, iterating dialogs");
    let mut dialogs = wrapper.client.iter_dialogs();
    let mut found: Option<grammers_client::types::Peer> = None;
    let mut new_peers = Vec::new();

    while let Some(dialog) = dialogs
        .next()
        .await
        .map_err(|e| ApiError::telegram(format!("Failed to iterate dialogs: {e}")))?
    {
        let peer = &dialog.peer;
        let id = PeerRef::from(peer).id.bot_api_dialog_id();
        new_peers.push((id, peer.clone()));

        if id == chat_id {
            found = Some(peer.clone());
            break;
        }
    }

    if !new_peers.is_empty() {
        let mut peers = wrapper.peers.write().await;
        for (id, peer) in new_peers {
            peers.insert(id, peer);
        }
    }

    if found.is_none() {
        remember_miss(&wrapper.account_id, chat_id);
    }
    found.ok_or_else(|| ApiError::NotFound(format!("Chat {chat_id} not found")))
}
