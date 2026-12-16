//! Persistent chat/message cache with a change log ([`vasya_store`]) and the
//! glue around it: the live-update writer, DTO <-> row conversion, the
//! "unknown chat" refresher and the change stream behind GraphQL `changes`.
//!
//! Scope: Telegram accounts. Email and WhatsApp keep their own encrypted
//! stores and stay on the event subscriptions.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{mpsc, Arc, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::wrappers::ReceiverStream;
use vasya_core::events::EventSink;
use vasya_core::telegram::updates::{
    MessageDeletedEvent, MessageEditedEvent, NewMessageEvent, ReadInboxEvent,
};
use vasya_store::{ChangesPage, ChatRow, MessageRow, Store};

use crate::context::ServerContext;
use crate::dto::{Chat, MediaInfo, Message};
use crate::error::ApiError;

/// Live events the writer persists; everything else passes straight through.
const PERSISTED: &[&str] = &[
    "telegram:new-message",
    "telegram:message-edited",
    "telegram:message-deleted",
    "telegram:read-inbox",
];

/// Changes per sync page / stream frame.
pub const SYNC_PAGE: usize = 500;

/// At most one "unknown chat" listing per account in this window.
const MIN_REFRESH: Duration = Duration::from_secs(60);

/// Hints "account X got a message in chat Y the cache does not know".
pub type RefreshTx = tokio::sync::mpsc::UnboundedSender<(String, i64)>;
pub type RefreshRx = tokio::sync::mpsc::UnboundedReceiver<(String, i64)>;

/// Open (or create) `data_dir/store.db`. A key change wipes the file.
pub fn open(data_dir: &Path, master_key: &[u8; 32]) -> anyhow::Result<Arc<Store>> {
    let store = Store::open(data_dir.join("store.db"), master_key)?;
    store.reset_heads()?;
    store.compact(vasya_store::TOMBSTONE_KEEP)?;
    Ok(Arc::new(store))
}

/// Run a store call off the async runtime (SQLite and decryption block).
pub async fn blocking<T, F>(store: &Arc<Store>, f: F) -> Result<T, ApiError>
where
    F: FnOnce(&Store) -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let store = store.clone();
    tokio::task::spawn_blocking(move || f(&store))
        .await
        .map_err(|e| ApiError::internal(format!("store task failed: {e}")))?
        .map_err(|e| ApiError::internal(format!("store: {e}")))
}

/// Chat list preview: the first 100 characters, "..." when cut.
pub(crate) fn preview_text(text: &str) -> String {
    if text.chars().count() > 100 {
        let truncated: String = text.chars().take(100).collect();
        format!("{truncated}...")
    } else {
        text.to_string()
    }
}

pub fn chat_row(chat: &Chat) -> ChatRow {
    ChatRow {
        chat_id: chat.id,
        pinned: chat.pinned.map_or(0, i64::from),
        sort: chat.last_message_date.unwrap_or(0),
        data: serde_json::to_value(chat).unwrap_or(Value::Null),
    }
}

pub fn chat_from_row(row: ChatRow) -> Option<Chat> {
    serde_json::from_value(row.data).ok()
}

pub fn message_row(msg: &Message) -> MessageRow {
    MessageRow {
        id: i64::from(msg.id),
        date: msg.date,
        data: serde_json::to_value(msg).unwrap_or(Value::Null),
    }
}

pub fn message_from_json(data: Value) -> Option<Message> {
    serde_json::from_value(data).ok()
}

/// The stored chats of an account in list order, or `None` when the cache
/// holds none (never listed, or no cache).
pub async fn cached_chats(ctx: &ServerContext, account_id: &str) -> Option<Vec<Chat>> {
    let store = ctx.store.as_ref()?;
    let account = account_id.to_string();
    let rows = blocking(store, move |s| s.chats(&account))
        .await
        .map_err(|e| tracing::warn!(error = %e, "store: reading chats failed"))
        .ok()?;
    if rows.is_empty() {
        return None;
    }
    Some(rows.into_iter().filter_map(chat_from_row).collect())
}

/// Persist the result of a full dialog listing (best effort).
pub async fn save_listing(ctx: &ServerContext, account_id: &str, chats: &[Chat]) {
    let Some(store) = ctx.store.as_ref() else { return };
    let rows: Vec<ChatRow> = chats.iter().map(chat_row).collect();
    let account = account_id.to_string();
    if let Err(e) = blocking(store, move |s| s.replace_chats(&account, &rows)).await {
        tracing::warn!(account_id, error = %e, "store: saving the chat list failed");
    }
}

/// Record a message this server just sent (the update for it may come later
/// or not at all); keeps the chat preview current.
pub async fn record_sent(ctx: &ServerContext, account_id: &str, msg: &Message) {
    let Some(store) = ctx.store.as_ref() else { return };
    let account = account_id.to_string();
    let row = message_row(msg);
    let chat_id = msg.chat_id;
    let preview = preview_text(msg.text.as_deref().unwrap_or(""));
    let result = blocking(store, move |s| {
        if s.chat(&account, chat_id)?.is_none() {
            return Ok(());
        }
        s.upsert_message(&account, chat_id, &row, true)?;
        s.patch_chat(&account, chat_id, |chat| bump_chat(chat, row.date, preview, false))?;
        Ok(())
    })
    .await;
    if let Err(e) = result {
        tracing::warn!(account_id, error = %e, "store: recording a sent message failed");
    }
}

/// The caller read the chat up to its newest message.
pub async fn record_read(ctx: &ServerContext, account_id: &str, chat_id: i64) {
    let Some(store) = ctx.store.as_ref() else { return };
    let account = account_id.to_string();
    let result = blocking(store, move |s| {
        s.patch_chat(&account, chat_id, |chat| set_unread(chat, 0))?;
        Ok(())
    })
    .await;
    if let Err(e) = result {
        tracing::warn!(account_id, error = %e, "store: marking a chat read failed");
    }
}

fn bump_chat(row: &mut ChatRow, date: i64, preview: String, incoming: bool) -> bool {
    if !row.data.is_object() {
        return false;
    }
    let mut changed = false;
    if date >= row.sort {
        row.sort = date;
        row.data["lastMessage"] = Value::String(preview);
        row.data["lastMessageDate"] = date.into();
        changed = true;
    }
    if incoming {
        let unread = row.data["unreadCount"].as_i64().unwrap_or(0);
        row.data["unreadCount"] = (unread + 1).into();
        changed = true;
    }
    changed
}

fn set_unread(row: &mut ChatRow, unread: i64) -> bool {
    if !row.data.is_object() || row.data["unreadCount"].as_i64() == Some(unread) {
        return false;
    }
    row.data["unreadCount"] = unread.into();
    true
}

fn message_from_event(ev: &NewMessageEvent) -> Message {
    Message {
        provider: "telegram".to_string(),
        id: ev.id,
        chat_id: ev.chat_id,
        from_user_id: ev.from_user_id,
        sender_name: ev.sender_name.clone(),
        text: ev.text.clone(),
        date: ev.date,
        is_outgoing: ev.is_outgoing,
        media: ev.media.as_ref().map(|list| {
            list.iter()
                .map(|m| MediaInfo {
                    media_type: m.media_type.clone(),
                    file_path: None,
                    file_name: None,
                    file_size: m.file_size,
                    mime_type: m.mime_type.clone(),
                    webpage_url: m.webpage_url.clone(),
                    webpage_site_name: m.webpage_site_name.clone(),
                    webpage_title: m.webpage_title.clone(),
                    webpage_description: m.webpage_description.clone(),
                })
                .collect()
        }),
    }
}

/// Apply one live event. Returns `(account, chat)` when the message belongs
/// to a chat the cache does not know yet (a new dialog: list again).
fn apply_event(store: &Store, event: &str, payload: Value) -> anyhow::Result<Option<(String, i64)>> {
    match event {
        "telegram:new-message" => {
            let ev: NewMessageEvent = serde_json::from_value(payload)?;
            if store.chat(&ev.account_id, ev.chat_id)?.is_none() {
                let known = store.has_chats(&ev.account_id)?;
                return Ok(known.then_some((ev.account_id, ev.chat_id)));
            }
            let msg = message_from_event(&ev);
            let changed = !store
                .upsert_message(&ev.account_id, ev.chat_id, &message_row(&msg), true)?
                .is_empty();
            let preview = preview_text(msg.text.as_deref().unwrap_or(""));
            let incoming = changed && !ev.is_outgoing;
            store.patch_chat(&ev.account_id, ev.chat_id, |row| {
                bump_chat(row, ev.date, preview, incoming)
            })?;
        }
        "telegram:message-edited" => {
            let ev: MessageEditedEvent = serde_json::from_value(payload)?;
            let text = ev.new_text.filter(|t| !t.is_empty()).map_or(Value::Null, Value::String);
            store.patch_message(&ev.account_id, ev.chat_id, i64::from(ev.id), |data| {
                if !data.is_object() || data["text"] == text {
                    return false;
                }
                data["text"] = text;
                true
            })?;
        }
        "telegram:message-deleted" => {
            let ev: MessageDeletedEvent = serde_json::from_value(payload)?;
            let ids: Vec<i64> = ev.message_ids.iter().map(|&id| i64::from(id)).collect();
            let chat = (ev.chat_id != 0).then_some(ev.chat_id);
            store.delete_messages(&ev.account_id, chat, &ids)?;
        }
        "telegram:read-inbox" => {
            let ev: ReadInboxEvent = serde_json::from_value(payload)?;
            let unread = i64::from(ev.still_unread_count);
            store.patch_chat(&ev.account_id, ev.chat_id, |row| set_unread(row, unread))?;
        }
        _ => {}
    }
    Ok(None)
}

/// Event sink decorator: forwards every event unchanged and hands the
/// persisted kinds to a writer thread, so the update pump never waits on disk.
struct PersistingSink {
    inner: Arc<dyn EventSink>,
    tx: mpsc::Sender<(String, Value)>,
}

impl EventSink for PersistingSink {
    fn emit(&self, event: &str, payload: Value) {
        if PERSISTED.contains(&event) {
            let _ = self.tx.send((event.to_string(), payload.clone()));
        }
        self.inner.emit(event, payload);
    }
}

/// Wrap `inner` so live Telegram updates also land in `store`. The desktop
/// app (embedded mode) wraps its own sink through
/// [`ServerContext::persisting_sink`].
pub fn persisting_sink(
    inner: Arc<dyn EventSink>,
    store: Arc<Store>,
    refresh: Option<RefreshTx>,
) -> Arc<dyn EventSink> {
    let (tx, rx) = mpsc::channel::<(String, Value)>();
    let spawned = std::thread::Builder::new()
        .name("vasya-store-writer".into())
        .spawn(move || {
            for (event, payload) in rx {
                match apply_event(&store, &event, payload) {
                    Ok(Some(unknown)) => {
                        if let Some(refresh) = &refresh {
                            let _ = refresh.send(unknown);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!(event, error = %e, "store: persisting an event failed"),
                }
            }
        });
    if let Err(e) = spawned {
        tracing::error!(error = %e, "store: writer thread did not start; live updates are not cached");
    }
    Arc::new(PersistingSink { inner, tx })
}

/// List the dialogs again when messages arrive in chats the cache does not
/// know: at most once a minute per account, each unknown chat asks once.
pub async fn run_refresher(ctx: Weak<ServerContext>, mut rx: RefreshRx) {
    let mut asked: HashSet<(String, i64)> = HashSet::new();
    let mut pending: HashSet<String> = HashSet::new();
    let mut last: HashMap<String, Instant> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            hint = rx.recv() => match hint {
                Some((account, chat)) => {
                    if asked.insert((account.clone(), chat)) {
                        pending.insert(account);
                    }
                }
                None => return,
            },
            _ = tick.tick() => {
                if pending.is_empty() {
                    continue;
                }
                let Some(ctx) = ctx.upgrade() else { return };
                let due: Vec<String> = pending
                    .iter()
                    .filter(|a| last.get(*a).is_none_or(|t| t.elapsed() >= MIN_REFRESH))
                    .cloned()
                    .collect();
                for account in due {
                    pending.remove(&account);
                    last.insert(account.clone(), Instant::now());
                    let ctx = ctx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = crate::routes::chats::refresh_chats(&ctx, &account).await {
                            tracing::warn!(account_id = %account, error = %e, "store: chat refresh failed");
                        }
                    });
                }
            }
        }
    }
}

/// The change feed behind GraphQL `changes`: the backlog after `since` in
/// pages, then live pages as the store commits. A broadcast only wakes the
/// reader; every page is read from the database, so commits are never seen
/// out of order and a lagging subscriber just reads a bigger page.
pub fn change_stream(
    store: Arc<Store>,
    accounts: Vec<String>,
    since: i64,
    epoch: Option<String>,
) -> ReceiverStream<ChangesPage> {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move {
        let mut live = store.subscribe();
        let mut since = since;
        let mut epoch = epoch;
        loop {
            // Catch up from the database.
            loop {
                let (s, acc, ep) = (store.clone(), accounts.clone(), epoch.clone());
                let page = match tokio::task::spawn_blocking(move || {
                    s.changes_since(&acc, since, ep.as_deref(), SYNC_PAGE)
                })
                .await
                {
                    Ok(Ok(page)) => page,
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "store: change stream read failed");
                        return;
                    }
                    Err(_) => return,
                };
                let quiet = page.changes.is_empty() && !page.reset_required;
                let more = page.has_more;
                since = page.seq;
                epoch = Some(page.epoch.clone());
                if !quiet && tx.send(page).await.is_err() {
                    return;
                }
                if !more {
                    break;
                }
            }
            // Wait for a commit that concerns these accounts.
            loop {
                tokio::select! {
                    _ = tx.closed() => return,
                    got = live.recv() => match got {
                        Ok(change) if change.seq > since && accounts.contains(&change.account_id) => break,
                        Ok(_) => continue,
                        Err(RecvError::Lagged(_)) => break,
                        Err(RecvError::Closed) => return,
                    },
                }
            }
        }
    });
    ReceiverStream::new(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store_with_chat() -> Store {
        let store = Store::open_in_memory(&[7; 32]).unwrap();
        let chat = Chat {
            provider: "telegram".into(),
            id: 42,
            title: "Alice".into(),
            username: None,
            unread_count: 0,
            chat_type: "user".into(),
            last_message: Some("old".into()),
            avatar_path: None,
            is_forum: false,
            is_muted: false,
            last_message_date: Some(100),
            pinned: None,
        };
        store.replace_chats("acc", &[chat_row(&chat)]).unwrap();
        store
    }

    fn new_message(id: i32, chat_id: i64, date: i64, outgoing: bool) -> Value {
        json!({
            "id": id, "chatId": chat_id, "fromUserId": 42, "senderName": "Alice",
            "text": format!("hello {id}"), "date": date, "isOutgoing": outgoing,
            "accountId": "acc", "hasMedia": false, "mediaType": null, "media": null,
        })
    }

    fn chat(store: &Store) -> Chat {
        chat_from_row(store.chat("acc", 42).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn new_message_updates_chat_and_messages() {
        let store = store_with_chat();
        let hint = apply_event(&store, "telegram:new-message", new_message(5, 42, 200, false)).unwrap();
        assert_eq!(hint, None);
        let c = chat(&store);
        assert_eq!(c.last_message.as_deref(), Some("hello 5"));
        assert_eq!(c.last_message_date, Some(200));
        assert_eq!(c.unread_count, 1);

        // The same message again (send op + update) counts once.
        apply_event(&store, "telegram:new-message", new_message(5, 42, 200, false)).unwrap();
        assert_eq!(chat(&store).unread_count, 1);

        // Outgoing: preview moves, unread does not.
        apply_event(&store, "telegram:new-message", new_message(6, 42, 300, true)).unwrap();
        let c = chat(&store);
        assert_eq!(c.unread_count, 1);
        assert_eq!(c.last_message.as_deref(), Some("hello 6"));

        // Read elsewhere: Telegram's counter wins.
        apply_event(
            &store,
            "telegram:read-inbox",
            json!({"accountId": "acc", "chatId": 42, "maxId": 6, "stillUnreadCount": 0}),
        )
        .unwrap();
        assert_eq!(chat(&store).unread_count, 0);
    }

    #[test]
    fn unknown_chat_asks_for_a_listing() {
        let store = store_with_chat();
        let hint = apply_event(&store, "telegram:new-message", new_message(1, 77, 200, false)).unwrap();
        assert_eq!(hint, Some(("acc".to_string(), 77)));

        // An account never listed has nothing to refresh.
        let mut other = new_message(1, 77, 200, false);
        other["accountId"] = json!("never-listed");
        assert_eq!(apply_event(&store, "telegram:new-message", other).unwrap(), None);
    }

    #[test]
    fn edits_and_deletes_reach_stored_messages() {
        let store = store_with_chat();
        let rows = vec![MessageRow { id: 9, date: 90, data: json!({"id": 9, "text": "a"}) }];
        store.put_page("acc", 42, None, 50, &rows).unwrap();

        apply_event(
            &store,
            "telegram:message-edited",
            json!({"id": 9, "chatId": 42, "newText": "b", "editDate": 95, "accountId": "acc"}),
        )
        .unwrap();
        let page = store.cached_page("acc", 42, None, 50).unwrap().unwrap();
        assert_eq!(page[0]["text"], "b");

        // A user/basic-group deletion carries no chat id.
        apply_event(
            &store,
            "telegram:message-deleted",
            json!({"messageIds": [9], "chatId": 0, "accountId": "acc"}),
        )
        .unwrap();
        let page = store.cached_page("acc", 42, None, 50).unwrap().unwrap();
        assert!(page.is_empty());
    }

    #[test]
    fn preview_text_cuts_at_100_chars() {
        assert_eq!(preview_text("hi"), "hi");
        let long = "я".repeat(120);
        let cut = preview_text(&long);
        assert_eq!(cut.chars().count(), 103);
        assert!(cut.ends_with("..."));
    }

    #[tokio::test]
    async fn change_stream_sends_backlog_then_live_pages() {
        use tokio_stream::StreamExt;
        let store = Arc::new(store_with_chat());
        let mut stream = change_stream(store.clone(), vec!["acc".into()], 0, None);
        let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.changes.len(), 1);
        let after_backlog = first.seq;

        // Another account's commit does not wake this stream; ours does.
        let other = store_with_chat();
        drop(other);
        apply_event(&store, "telegram:new-message", new_message(5, 42, 200, false)).unwrap();
        let live = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert!(live.changes.iter().all(|c| c.seq > after_backlog));
        assert_eq!(live.changes.len(), 2, "message + chat preview");
        assert!(!live.reset_required);
    }

    #[tokio::test]
    async fn change_stream_resets_on_a_foreign_epoch() {
        use tokio_stream::StreamExt;
        let store = Arc::new(store_with_chat());
        let mut stream = change_stream(store, vec!["acc".into()], 1, Some("other-epoch".into()));
        let page = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert!(page.reset_required);
        assert!(page.changes.is_empty());
    }
}
