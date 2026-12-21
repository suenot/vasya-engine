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
use crate::dto::{buttons_dto, Chat, MediaInfo, Message};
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

/// The same chat may ask for another listing after this long (the first
/// listing may not have shown it yet, or it failed).
const REASK: Duration = Duration::from_secs(10 * 60);

/// How often an idle change stream re-checks that its reader may still see
/// its accounts.
const ALIVE_CHECK: Duration = Duration::from_secs(30);

/// Hints "account X got a message in chat Y the cache does not know".
pub type RefreshTx = tokio::sync::mpsc::UnboundedSender<(String, i64)>;
pub type RefreshRx = tokio::sync::mpsc::UnboundedReceiver<(String, i64)>;

/// Open (or create) `data_dir/store.db`. A key or schema change wipes the
/// file. Page ranges are forgotten: updates may have been missed while the
/// server was down, so each page is fetched and reconciled once more.
pub fn open(data_dir: &Path, master_key: &[u8; 32]) -> anyhow::Result<Arc<Store>> {
    let store = Store::open(data_dir.join("store.db"), master_key)?;
    store.forget_ranges()?;
    store.compact(vasya_store::TOMBSTONE_KEEP)?;
    Ok(Arc::new(store))
}

/// Remove stored data of accounts nobody owns any more: a logout whose
/// purge failed, or a crash between the logout and its purge.
pub fn purge_orphans(store: &Store, owned: impl Fn(&str) -> bool) {
    let accounts = match store.accounts() {
        Ok(accounts) => accounts,
        Err(e) => {
            tracing::warn!(error = %e, "store: listing stored accounts failed");
            return;
        }
    };
    for account in accounts.into_iter().filter(|a| !owned(a)) {
        match store.purge_account(&account) {
            Ok(()) => tracing::info!(account_id = %account, "store: purged an account nobody owns"),
            Err(e) => {
                tracing::warn!(account_id = %account, error = %e, "store: purging an orphan failed")
            }
        }
    }
}

/// The store's change counter, read before asking the provider: rows
/// written after it are newer than what the provider returns.
pub async fn fence(ctx: &ServerContext) -> i64 {
    let Some(store) = ctx.store.as_ref() else {
        return 0;
    };
    blocking(store, |s| s.seq()).await.unwrap_or(0)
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
/// holds none (never listed, no cache, or the last listing could not be
/// saved, so the memory copy is newer).
pub async fn cached_chats(ctx: &ServerContext, account_id: &str) -> Option<Vec<Chat>> {
    let store = ctx.store.as_ref()?;
    if ctx.store_unsaved.lock().unwrap().contains(account_id) {
        return None;
    }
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

/// Persist the result of a full dialog listing that started at `fence`.
/// Returns whether it was saved; until a listing is, readers of the account
/// are served from memory instead of the older stored rows.
pub async fn save_listing(
    ctx: &ServerContext,
    account_id: &str,
    chats: &[Chat],
    fence: i64,
) -> bool {
    let Some(store) = ctx.store.as_ref() else {
        return false;
    };
    let rows: Vec<ChatRow> = chats.iter().map(chat_row).collect();
    let account = account_id.to_string();
    let saved = blocking(store, move |s| s.replace_chats(&account, &rows, fence)).await;
    let mut unsaved = ctx.store_unsaved.lock().unwrap();
    match saved {
        Ok(_) => {
            unsaved.remove(account_id);
            true
        }
        Err(e) => {
            tracing::warn!(account_id, error = %e, "store: saving the chat list failed");
            unsaved.insert(account_id.to_string());
            false
        }
    }
}

/// Record a message this server just sent (the update for it may come later
/// or not at all); keeps the chat preview current.
pub async fn record_sent(ctx: &ServerContext, account_id: &str, msg: &Message) {
    let Some(store) = ctx.store.as_ref() else {
        return;
    };
    let account = account_id.to_string();
    let row = message_row(msg);
    let chat_id = msg.chat_id;
    let preview = preview_text(msg.text.as_deref().unwrap_or(""));
    let result = blocking(store, move |s| {
        // A chat whose messages are cached but which is not listed yet still
        // gets the message.
        if s.chat(&account, chat_id)?.is_none() && s.range(&account, chat_id)?.is_none() {
            return Ok(());
        }
        s.upsert_message(&account, chat_id, &row, true)?;
        s.patch_chat(&account, chat_id, |chat| {
            bump_chat(chat, row.id, row.date, preview, false)
        })?;
        Ok(())
    })
    .await;
    if let Err(e) = result {
        tracing::warn!(account_id, error = %e, "store: recording a sent message failed");
        // The cached pages and the preview miss the sent message: fetch
        // them again instead of serving them.
        let account = account_id.to_string();
        if let Err(e) = blocking(store, move |s| s.forget_range(&account, Some(chat_id))).await {
            tracing::warn!(account_id, error = %e, "store: forgetting cached pages failed");
        }
        if let Some(refresh) = &ctx.store_refresh {
            let _ = refresh.send((account_id.to_string(), chat_id));
        }
    }
}

/// The caller read the chat up to `max_id` (0: everything). The counter
/// drops to zero only when that covers the newest message; a partial read
/// leaves it to Telegram's read-inbox update, which carries the exact count.
pub async fn record_read(ctx: &ServerContext, account_id: &str, chat_id: i64, max_id: i32) {
    let Some(store) = ctx.store.as_ref() else {
        return;
    };
    let account = account_id.to_string();
    let result = blocking(store, move |s| {
        s.patch_chat(&account, chat_id, |chat| mark_read(chat, max_id))?;
        Ok(())
    })
    .await;
    if let Err(e) = result {
        tracing::warn!(account_id, error = %e, "store: marking a chat read failed");
    }
}

/// Reading up to `max_id` (0: everything) clears the counter only when it
/// covers the newest message.
fn mark_read(row: &mut ChatRow, max_id: i32) -> bool {
    let last = row.data["lastMessageId"].as_i64();
    let covers = max_id <= 0 || last.is_none_or(|last| i64::from(max_id) >= last);
    covers && set_unread(row, 0)
}

/// A message reached the chat. It becomes the preview when it is newer than
/// the current last message (by id; by date when the id is unknown), and a
/// new `incoming` message that is newer also counts as unread.
fn bump_chat(row: &mut ChatRow, id: i64, date: i64, preview: String, incoming: bool) -> bool {
    if !row.data.is_object() {
        return false;
    }
    let newer = match row.data["lastMessageId"].as_i64() {
        Some(last) => id > last,
        None => date >= row.sort,
    };
    if !newer {
        return false;
    }
    row.sort = date;
    row.data["lastMessage"] = Value::String(preview);
    row.data["lastMessageDate"] = date.into();
    row.data["lastMessageId"] = id.into();
    if incoming {
        let unread = row.data["unreadCount"].as_i64().unwrap_or(0);
        row.data["unreadCount"] = (unread + 1).into();
    }
    true
}

/// The chat's last message is gone: show the newest one still stored, or
/// ask for a listing when none is. Only a cached newest page proves that
/// the stored message is the newest one left.
fn replace_last_message(store: &Store, account: &str, chat_id: i64) -> anyhow::Result<bool> {
    if !store.range(account, chat_id)?.is_some_and(|r| r.head) {
        return Ok(false);
    }
    let Some((id, data)) = store.latest_message(account, chat_id)? else {
        return Ok(false);
    };
    let preview = preview_text(data["text"].as_str().unwrap_or(""));
    let date = data["date"].as_i64().unwrap_or(0);
    store.patch_chat(account, chat_id, |row| {
        if !row.data.is_object() {
            return false;
        }
        row.sort = date;
        row.data["lastMessage"] = Value::String(preview);
        row.data["lastMessageDate"] = date.into();
        row.data["lastMessageId"] = id.into();
        true
    })?;
    Ok(true)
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
        buttons: buttons_dto(ev.buttons.clone()),
    }
}

/// Apply one live event. Returns `(account, chat)` hints for chats whose
/// cached row cannot follow from the store alone (a new dialog, or its last
/// message deleted with nothing older stored): list the dialogs again.
/// Chat 0 means "some chat of the account".
fn apply_event(store: &Store, event: &str, payload: Value) -> anyhow::Result<Vec<(String, i64)>> {
    let mut hints = Vec::new();
    match event {
        "telegram:new-message" => {
            let ev: NewMessageEvent = serde_json::from_value(payload)?;
            let listed = store.chat(&ev.account_id, ev.chat_id)?.is_some();
            if !listed && store.range(&ev.account_id, ev.chat_id)?.is_none() {
                if store.has_chats(&ev.account_id)? {
                    hints.push((ev.account_id, ev.chat_id));
                }
                return Ok(hints);
            }
            let msg = message_from_event(&ev);
            let id = i64::from(msg.id);
            let existed = store.message(&ev.account_id, ev.chat_id, id)?.is_some();
            store.upsert_message(&ev.account_id, ev.chat_id, &message_row(&msg), true)?;
            if !listed {
                if store.has_chats(&ev.account_id)? {
                    hints.push((ev.account_id, ev.chat_id));
                }
                return Ok(hints);
            }
            let preview = preview_text(msg.text.as_deref().unwrap_or(""));
            let incoming = !existed && !ev.is_outgoing;
            store.patch_chat(&ev.account_id, ev.chat_id, |row| {
                bump_chat(row, id, ev.date, preview, incoming)
            })?;
        }
        "telegram:message-edited" => {
            let ev: MessageEditedEvent = serde_json::from_value(payload)?;
            let text = ev
                .new_text
                .filter(|t| !t.is_empty())
                .map_or(Value::Null, Value::String);
            let preview = preview_text(text.as_str().unwrap_or(""));
            let buttons = serde_json::to_value(buttons_dto(ev.buttons))?;
            let id = i64::from(ev.id);
            store.patch_message(&ev.account_id, ev.chat_id, id, |data| {
                // A bot often changes only the buttons under its message.
                if !data.is_object() || (data["text"] == text && data["buttons"] == buttons) {
                    return false;
                }
                data["text"] = text;
                data["buttons"] = buttons;
                true
            })?;
            // The edited message may be the chat preview.
            store.patch_chat(&ev.account_id, ev.chat_id, |row| {
                if row.data["lastMessageId"].as_i64() != Some(id)
                    || row.data["lastMessage"].as_str() == Some(preview.as_str())
                {
                    return false;
                }
                row.data["lastMessage"] = Value::String(preview);
                true
            })?;
        }
        "telegram:message-deleted" => {
            let ev: MessageDeletedEvent = serde_json::from_value(payload)?;
            let ids: Vec<i64> = ev.message_ids.iter().map(|&id| i64::from(id)).collect();
            let chat = (ev.chat_id != 0).then_some(ev.chat_id);
            store.delete_messages(&ev.account_id, chat, &ids)?;
            // A deleted message may be a chat's preview. Without a chat id
            // (private chats and basic groups share one id space) any
            // non-channel chat may hold it.
            let rows: Vec<ChatRow> = match chat {
                Some(chat_id) => store.chat(&ev.account_id, chat_id)?.into_iter().collect(),
                // Supergroups (listed as groups) number their own messages too.
                None => store
                    .chats(&ev.account_id)?
                    .into_iter()
                    .filter(|row| row.chat_id > vasya_store::CHANNEL_ID_CEILING)
                    .collect(),
            };
            for row in rows {
                let was_last = row.data["lastMessageId"]
                    .as_i64()
                    .is_some_and(|last| ids.contains(&last));
                if was_last && !replace_last_message(store, &ev.account_id, row.chat_id)? {
                    hints.push((ev.account_id.clone(), row.chat_id));
                }
            }
        }
        "telegram:read-inbox" => {
            let ev: ReadInboxEvent = serde_json::from_value(payload)?;
            let unread = i64::from(ev.still_unread_count);
            store.patch_chat(&ev.account_id, ev.chat_id, |row| set_unread(row, unread))?;
        }
        _ => {}
    }
    Ok(hints)
}

/// A live update could not be stored: make the cache fetch what it covers
/// again instead of serving a state that misses it.
fn recover(store: &Store, refresh: Option<&RefreshTx>, payload: &Value) {
    let Some(account) = payload["accountId"].as_str() else {
        return;
    };
    let chat = payload["chatId"].as_i64().filter(|&c| c != 0);
    if let Err(e) = store.forget_range(account, chat) {
        tracing::warn!(account_id = account, error = %e, "store: forgetting cached pages failed");
    }
    if let Some(refresh) = refresh {
        let _ = refresh.send((account.to_string(), chat.unwrap_or(0)));
    }
}

/// Telegram pushes a plain private message without its sender. In a private
/// chat an incoming message can only come from the other side, so take the
/// sender from the stored chat, for the cache and for live clients alike.
fn fill_private_sender(store: &Store, event: &str, payload: &mut Value) -> anyhow::Result<()> {
    if event != "telegram:new-message"
        || payload["isOutgoing"] != Value::Bool(false)
        || !(payload["fromUserId"].is_null() || payload["senderName"].is_null())
    {
        return Ok(());
    }
    let (Some(account), Some(chat_id)) =
        (payload["accountId"].as_str(), payload["chatId"].as_i64())
    else {
        return Ok(());
    };
    let Some(chat) = store.chat(account, chat_id)? else {
        return Ok(());
    };
    if chat.data["chatType"] != "user" {
        return Ok(());
    }
    if payload["fromUserId"].is_null() {
        payload["fromUserId"] = chat_id.into();
    }
    if payload["senderName"].is_null() {
        payload["senderName"] = chat.data["title"].clone();
    }
    Ok(())
}

/// Event sink decorator. Persisted kinds go to a writer thread, which
/// commits them to the store and only then forwards them, so a client that
/// reacts to an event by reading the cache sees it; the update pump never
/// waits on disk. Other kinds are forwarded at once.
struct PersistingSink {
    inner: Arc<dyn EventSink>,
    tx: Option<mpsc::Sender<(String, Value)>>,
}

impl EventSink for PersistingSink {
    fn emit(&self, event: &str, payload: Value) {
        if PERSISTED.contains(&event) {
            if let Some(tx) = &self.tx {
                match tx.send((event.to_string(), payload)) {
                    Ok(()) => return,
                    // The writer is gone: publish without persisting.
                    Err(mpsc::SendError((event, payload))) => {
                        self.inner.emit(&event, payload);
                        return;
                    }
                }
            }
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
    let forward = inner.clone();
    let spawned = std::thread::Builder::new()
        .name("vasya-store-writer".into())
        .spawn(move || {
            for (event, mut payload) in rx {
                if let Err(e) = fill_private_sender(&store, &event, &mut payload) {
                    tracing::warn!(event, error = %e, "store: reading a message's chat failed");
                }
                match apply_event(&store, &event, payload.clone()) {
                    Ok(hints) => {
                        if let Some(refresh) = &refresh {
                            for hint in hints {
                                let _ = refresh.send(hint);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(event, error = %e, "store: persisting an event failed");
                        recover(&store, refresh.as_ref(), &payload);
                    }
                }
                forward.emit(&event, payload);
            }
        });
    let tx = match spawned {
        Ok(_) => Some(tx),
        Err(e) => {
            tracing::error!(error = %e, "store: writer thread did not start; live updates are not cached");
            None
        }
    };
    Arc::new(PersistingSink { inner, tx })
}

/// List the dialogs again when a chat's cached row cannot follow from live
/// updates alone: at most once a minute per account; the same chat asks
/// again only after [`REASK`]. A failed listing is retried (unless the
/// account has no client any more).
pub async fn run_refresher(ctx: Weak<ServerContext>, mut rx: RefreshRx) {
    let mut asked: HashMap<(String, i64), Instant> = HashMap::new();
    let mut pending: HashSet<String> = HashSet::new();
    let mut last: HashMap<String, Instant> = HashMap::new();
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<(String, bool)>();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            hint = rx.recv() => match hint {
                Some((account, chat)) => {
                    let key = (account, chat);
                    if asked.get(&key).is_none_or(|t| t.elapsed() >= REASK) {
                        asked.insert(key.clone(), Instant::now());
                        pending.insert(key.0);
                    }
                }
                None => return,
            },
            Some((account, retry)) = done_rx.recv() => {
                if retry {
                    asked.retain(|(a, _), _| *a != account);
                    pending.insert(account);
                }
            }
            _ = tick.tick() => {
                asked.retain(|_, t| t.elapsed() < REASK);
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
                    let (ctx, done) = (ctx.clone(), done_tx.clone());
                    tokio::spawn(async move {
                        let retry = match crate::routes::chats::refresh_chats(&ctx, &account).await {
                            Ok(_) => false,
                            // No Telegram client: a WhatsApp or email account, or one signed out.
                            Err(crate::error::ApiError::NotFound(e)) => {
                                tracing::debug!(account_id = %account, error = %e, "store: no chat list to refresh");
                                false
                            }
                            Err(e) => {
                                tracing::warn!(account_id = %account, error = %e, "store: chat refresh failed");
                                true
                            }
                        };
                        let _ = done.send((account, retry));
                    });
                }
            }
        }
    }
}

/// Accounts the store has never listed: a first start, a rebuilt cache or
/// an account added since. Nothing else may ask for their listing when the
/// reader only follows the feed.
pub fn unlisted(store: &Store, accounts: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for account in accounts {
        if !store.has_chats(account)? {
            out.push(account.clone());
        }
    }
    Ok(out)
}

/// Ask the refresher to list every account a feed reader follows that the
/// store has not listed yet; the changes then reach the reader as pages.
/// The refresher drops repeats, and an id without a Telegram client is
/// not retried.
pub async fn prime_listings(ctx: &ServerContext, accounts: &[String]) {
    let (Some(store), Some(refresh)) = (ctx.store.as_ref(), ctx.store_refresh.as_ref()) else {
        return;
    };
    let accounts = accounts.to_vec();
    match blocking(store, move |s| unlisted(s, &accounts)).await {
        Ok(list) => {
            for account in list {
                let _ = refresh.send((account, 0));
            }
        }
        Err(e) => tracing::warn!(error = %e, "store: checking for unlisted accounts failed"),
    }
}

/// Whether a change stream's reader may still see its accounts.
pub type Alive = Arc<dyn Fn() -> bool + Send + Sync>;

/// The change feed behind GraphQL `changes`: the backlog after `since` in
/// pages, then live pages as the store commits. A broadcast only wakes the
/// reader; every page is read from the database, so commits are never seen
/// out of order and a lagging subscriber just reads a bigger page.
///
/// `alive` is checked before every page and while idle: the stream ends
/// once the provider is disabled or the reader lost an account.
pub fn change_stream(
    store: Arc<Store>,
    accounts: Vec<String>,
    since: i64,
    epoch: Option<String>,
    alive: Alive,
) -> ReceiverStream<ChangesPage> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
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
                if !alive() {
                    return;
                }
                if !quiet && tx.send(page).await.is_err() {
                    return;
                }
                if !more {
                    break;
                }
            }
            // Wait for a commit that concerns these accounts.
            let mut check = tokio::time::interval(ALIVE_CHECK);
            check.tick().await;
            loop {
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = check.tick() => {
                        if !alive() {
                            return;
                        }
                    }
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
            last_message_id: Some(4),
        };
        store
            .replace_chats("acc", &[chat_row(&chat)], i64::MAX)
            .unwrap();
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
        let hint = apply_event(
            &store,
            "telegram:new-message",
            new_message(5, 42, 200, false),
        )
        .unwrap();
        assert!(hint.is_empty());
        let c = chat(&store);
        assert_eq!(c.last_message.as_deref(), Some("hello 5"));
        assert_eq!(c.last_message_date, Some(200));
        assert_eq!(c.unread_count, 1);

        // The same message again (send op + update) counts once.
        apply_event(
            &store,
            "telegram:new-message",
            new_message(5, 42, 200, false),
        )
        .unwrap();
        assert_eq!(chat(&store).unread_count, 1);

        // Outgoing: preview moves, unread does not.
        apply_event(
            &store,
            "telegram:new-message",
            new_message(6, 42, 300, true),
        )
        .unwrap();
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
        let hint = apply_event(
            &store,
            "telegram:new-message",
            new_message(1, 77, 200, false),
        )
        .unwrap();
        assert_eq!(hint, vec![("acc".to_string(), 77)]);

        // An account never listed has nothing to refresh.
        let mut other = new_message(1, 77, 200, false);
        other["accountId"] = json!("never-listed");
        assert!(apply_event(&store, "telegram:new-message", other)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn edits_and_deletes_reach_stored_messages() {
        let store = store_with_chat();
        let rows = vec![MessageRow {
            id: 9,
            date: 90,
            data: json!({"id": 9, "text": "a"}),
        }];
        store
            .put_page("acc", 42, None, 50, &rows, i64::MAX)
            .unwrap();

        apply_event(
            &store,
            "telegram:message-edited",
            json!({"id": 9, "chatId": 42, "newText": "b", "editDate": 95, "accountId": "acc"}),
        )
        .unwrap();
        let page = store.cached_page("acc", 42, None, 50).unwrap().unwrap();
        assert_eq!(page[0]["text"], "b");

        // The same text with new buttons, then without them.
        for buttons in [
            json!([[{"text": "Publish", "kind": "callback"}]]),
            Value::Null,
        ] {
            apply_event(
                &store,
                "telegram:message-edited",
                json!({"id": 9, "chatId": 42, "newText": "b", "editDate": 96, "accountId": "acc",
                    "buttons": buttons}),
            )
            .unwrap();
            let page = store.cached_page("acc", 42, None, 50).unwrap().unwrap();
            assert_eq!(page[0]["buttons"], buttons);
        }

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
        let mut stream = change_stream(
            store.clone(),
            vec!["acc".into()],
            0,
            None,
            Arc::new(|| true),
        );
        let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.changes.len(), 1);
        let after_backlog = first.seq;

        // Another account's commit does not wake this stream; ours does.
        let other = store_with_chat();
        drop(other);
        apply_event(
            &store,
            "telegram:new-message",
            new_message(5, 42, 200, false),
        )
        .unwrap();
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
        let mut stream = change_stream(
            store,
            vec!["acc".into()],
            1,
            Some("other-epoch".into()),
            Arc::new(|| true),
        );
        let page = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert!(page.reset_required);
        assert!(page.changes.is_empty());
    }

    fn rows(ids: &[i64]) -> Vec<MessageRow> {
        ids.iter()
            .rev()
            .map(|&id| MessageRow {
                id,
                date: id * 10,
                data: json!({"id": id, "text": format!("m{id}"), "date": id * 10}),
            })
            .collect()
    }

    #[test]
    fn an_older_message_moves_neither_preview_nor_counter() {
        let store = store_with_chat();
        // Id 3 is older than the listed last message 4, whatever its date.
        apply_event(
            &store,
            "telegram:new-message",
            new_message(3, 42, 500, false),
        )
        .unwrap();
        let c = chat(&store);
        assert_eq!(c.last_message.as_deref(), Some("old"));
        assert_eq!(c.unread_count, 0);
        assert_eq!(c.last_message_id, Some(4));
    }

    #[test]
    fn editing_the_last_message_updates_the_preview() {
        let store = store_with_chat();
        apply_event(
            &store,
            "telegram:new-message",
            new_message(5, 42, 200, false),
        )
        .unwrap();
        apply_event(
            &store,
            "telegram:message-edited",
            json!({"id": 5, "chatId": 42, "newText": "fixed", "editDate": 210, "accountId": "acc"}),
        )
        .unwrap();
        assert_eq!(chat(&store).last_message.as_deref(), Some("fixed"));

        // An edit of an older message leaves the preview alone.
        apply_event(
            &store,
            "telegram:message-edited",
            json!({"id": 4, "chatId": 42, "newText": "nope", "editDate": 220, "accountId": "acc"}),
        )
        .unwrap();
        assert_eq!(chat(&store).last_message.as_deref(), Some("fixed"));
    }

    #[test]
    fn deleting_the_last_message_shows_the_one_before() {
        let store = store_with_chat();
        store
            .put_page("acc", 42, None, 50, &rows(&[3, 4]), i64::MAX)
            .unwrap();
        let hints = apply_event(
            &store,
            "telegram:message-deleted",
            json!({"messageIds": [4], "chatId": 0, "accountId": "acc"}),
        )
        .unwrap();
        assert!(hints.is_empty());
        let c = chat(&store);
        assert_eq!(c.last_message.as_deref(), Some("m3"));
        assert_eq!(c.last_message_id, Some(3));
        assert_eq!(c.last_message_date, Some(30));

        // Nothing older stored: ask for a listing.
        let hints = apply_event(
            &store,
            "telegram:message-deleted",
            json!({"messageIds": [3], "chatId": 42, "accountId": "acc"}),
        )
        .unwrap();
        assert_eq!(hints, vec![("acc".to_string(), 42)]);
    }

    #[test]
    fn a_cached_chat_missing_from_the_listing_still_gets_messages() {
        let store = store_with_chat();
        store
            .put_page("acc", 77, None, 50, &rows(&[1]), i64::MAX)
            .unwrap();
        let hints = apply_event(
            &store,
            "telegram:new-message",
            new_message(2, 77, 300, false),
        )
        .unwrap();
        assert_eq!(hints, vec![("acc".to_string(), 77)]);
        let page = store.cached_page("acc", 77, None, 50).unwrap().unwrap();
        assert_eq!(page.len(), 2);
    }

    #[test]
    fn a_partial_read_keeps_the_counter() {
        let store = store_with_chat();
        apply_event(
            &store,
            "telegram:new-message",
            new_message(5, 42, 200, false),
        )
        .unwrap();
        apply_event(
            &store,
            "telegram:new-message",
            new_message(6, 42, 210, false),
        )
        .unwrap();
        store
            .patch_chat("acc", 42, |row| mark_read(row, 5))
            .unwrap();
        assert_eq!(chat(&store).unread_count, 2);
        store
            .patch_chat("acc", 42, |row| mark_read(row, 6))
            .unwrap();
        assert_eq!(chat(&store).unread_count, 0);
    }

    struct Probe {
        store: Arc<Store>,
        seen: std::sync::Mutex<Vec<(String, bool)>>,
    }

    impl EventSink for Probe {
        fn emit(&self, event: &str, _payload: Value) {
            let stored = self.store.message("acc", 42, 5).unwrap().is_some();
            self.seen.lock().unwrap().push((event.to_string(), stored));
        }
    }

    #[test]
    fn persisted_events_are_published_after_the_write() {
        let store = Arc::new(store_with_chat());
        let probe = Arc::new(Probe {
            store: store.clone(),
            seen: Default::default(),
        });
        let sink = persisting_sink(probe.clone(), store, None);
        sink.emit("telegram:new-message", new_message(5, 42, 200, false));
        sink.emit("telegram:typing", json!({}));
        for _ in 0..100 {
            if probe.seen.lock().unwrap().len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let seen = probe.seen.lock().unwrap().clone();
        assert!(
            seen.contains(&("telegram:new-message".to_string(), true)),
            "{seen:?}"
        );
        assert!(seen.iter().any(|(e, _)| e == "telegram:typing"));
    }

    struct Payloads(std::sync::Mutex<mpsc::Sender<Value>>);

    impl EventSink for Payloads {
        fn emit(&self, _event: &str, payload: Value) {
            let _ = self.0.lock().unwrap().send(payload);
        }
    }

    #[test]
    fn a_private_message_without_a_sender_gets_the_other_side() {
        let store = Arc::new(store_with_chat());
        let mut group = store.chat("acc", 42).unwrap().unwrap();
        group.chat_id = -7;
        group.data["id"] = (-7).into();
        group.data["chatType"] = "group".into();
        store.upsert_chats("acc", &[group]).unwrap();
        let (tx, rx) = mpsc::channel();
        let sink = persisting_sink(Arc::new(Payloads(tx.into())), store.clone(), None);
        let publish = |id: i32, chat_id: i64, outgoing: bool| {
            let mut payload = new_message(id, chat_id, 200, outgoing);
            payload["fromUserId"] = Value::Null;
            payload["senderName"] = Value::Null;
            sink.emit("telegram:new-message", payload);
            rx.recv_timeout(Duration::from_secs(5)).unwrap()
        };

        let live = publish(5, 42, false);
        assert_eq!(live["fromUserId"], 42);
        assert_eq!(live["senderName"], "Alice");
        let stored = store.message("acc", 42, 5).unwrap().unwrap();
        assert_eq!(stored["from_user_id"], 42);
        assert_eq!(stored["sender_name"], "Alice");

        // Your own message is not from the other side, and a group does not
        // tell who wrote.
        assert_eq!(publish(6, 42, true)["fromUserId"], Value::Null);
        assert_eq!(publish(7, -7, false)["senderName"], Value::Null);
    }

    #[tokio::test]
    async fn change_stream_ends_when_the_reader_loses_access() {
        use tokio_stream::StreamExt;
        let store = Arc::new(store_with_chat());
        let mut stream = change_stream(store, vec!["acc".into()], 0, None, Arc::new(|| false));
        let end = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap();
        assert!(end.is_none());
    }

    #[test]
    fn only_accounts_never_listed_need_a_listing() {
        let store = store_with_chat();
        let accounts = vec!["acc".to_string(), "fresh".to_string()];
        assert_eq!(
            unlisted(&store, &accounts).unwrap(),
            vec!["fresh".to_string()]
        );
        // An empty listing still counts: the account has no chats.
        store.replace_chats("fresh", &[], i64::MAX).unwrap();
        assert!(unlisted(&store, &accounts).unwrap().is_empty());
    }
}
