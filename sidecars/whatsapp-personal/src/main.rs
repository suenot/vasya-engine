//! vasya-whatsapp-personal: optional sidecar for vasya-server.
//!
//! Links a personal WhatsApp number as a Web device with an UNOFFICIAL client
//! library. That breaks WhatsApp's terms of service and the number can be
//! banned. Run it only on purpose. It listens on loopback, answers only
//! requests carrying the shared bearer token, and pushes received messages to
//! vasya-server.
//!
//! Environment:
//!   VASYA_WA_PERSONAL_TOKEN  shared bearer token, at least 24 characters (required)
//!   VASYA_WA_PERSONAL_DIR    where session key files live (default ./wa-personal)
//!   VASYA_WA_PERSONAL_PORT   loopback port (default 8788)
//!   VASYA_SERVER_URL         vasya-server base URL (default http://127.0.0.1:8787)

mod lid;
mod ogg;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use whatsapp_rust::prelude::*;
use whatsapp_rust::{RevokeType, EditOptions, ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType, UploadOptions};
use whatsapp_rust::media::{AudioOptions, DocumentOptions, ImageOptions, VideoOptions};
use wacore::download::MediaType;
use wacore::download::Downloadable;
use wacore::proto_helpers::MessageExt;

#[derive(Clone, Serialize)]
struct Pairing {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    qr: Option<String>,
    /// The linked number itself ("+<digits>"), filled in only while connected.
    #[serde(skip_serializing_if = "Option::is_none")]
    phone: Option<String>,
}

struct Live {
    state: Arc<Mutex<Pairing>>,
    client: Arc<Client>,
    handle: tokio::sync::Mutex<Option<BotHandle>>,
}

struct App {
    token: String,
    dir: PathBuf,
    server: String,
    http: reqwest::Client,
    live: tokio::sync::Mutex<HashMap<String, Arc<Live>>>,
    /// Picture lookups go one at a time: WhatsApp answers bursts with 429.
    avatar_gate: tokio::sync::Mutex<()>,
}

type Shared = Arc<App>;
type ApiResult<T> = Result<T, (StatusCode, Json<Value>)>;

fn fail<T>(code: StatusCode, msg: impl ToString) -> ApiResult<T> {
    Err((code, Json(json!({ "error": msg.to_string() }))))
}

fn valid_owner(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
fn valid_account(s: &str) -> bool {
    s.len() == 36 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}
fn key_of(owner: &str, account: &str) -> ApiResult<String> {
    if valid_owner(owner) && valid_account(account) {
        Ok(format!("{owner}/{account}"))
    } else {
        fail(StatusCode::NOT_FOUND, "unknown session")
    }
}

async fn auth(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let got = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let ok = got.len() == app.token.len()
        && got.bytes().zip(app.token.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    if !ok {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response();
    }
    next.run(req).await
}

fn chat_id_of(jid: &str) -> String {
    jid.strip_suffix("@s.whatsapp.net").unwrap_or(jid).to_string()
}

#[derive(Serialize)]
struct Ingest {
    id: String,
    chat: String,
    title: Option<String>,
    sender: Option<String>,
    outgoing: bool,
    text: String,
    ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    media: Option<IngestMedia>,
    /// Only set the chat title (group subjects come from the group list, not from messages).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    rename: bool,
    /// The author's JID in groups, where `sender` is a push name.
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_id: Option<String>,
}

#[derive(Serialize, Clone)]
struct IngestMedia {
    kind: &'static str,
    mime: Option<String>,
    name: Option<String>,
    size: Option<u64>,
}

/// Largest attachment kept (declared size); bigger ones stay on WhatsApp's servers.
const MAX_MEDIA_BYTES: u64 = 40 * 1024 * 1024;

struct Picked<'a> {
    meta: IngestMedia,
    source: &'a dyn Downloadable,
}

/// The downloadable attachment of a message, if any (wrappers such as view-once are unwrapped).
fn pick_media(message: &waproto::whatsapp::Message) -> Option<Picked<'_>> {
    let b = message.get_base_message();
    if let Some(x) = b.image_message.as_option() {
        return Some(Picked { meta: IngestMedia { kind: "image", mime: x.mimetype.clone(), name: None, size: x.file_length }, source: x });
    }
    if let Some(x) = b.video_message.as_option() {
        return Some(Picked { meta: IngestMedia { kind: "video", mime: x.mimetype.clone(), name: None, size: x.file_length }, source: x });
    }
    if let Some(x) = b.ptv_message.as_option() {
        return Some(Picked { meta: IngestMedia { kind: "video", mime: x.mimetype.clone(), name: None, size: x.file_length }, source: x });
    }
    if let Some(x) = b.audio_message.as_option() {
        let kind = if x.ptt.unwrap_or(false) { "voice" } else { "audio" };
        return Some(Picked { meta: IngestMedia { kind, mime: x.mimetype.clone(), name: None, size: x.file_length }, source: x });
    }
    if let Some(x) = b.document_message.as_option() {
        return Some(Picked { meta: IngestMedia { kind: "document", mime: x.mimetype.clone(), name: x.file_name.clone(), size: x.file_length }, source: x });
    }
    if let Some(x) = b.sticker_message.as_option() {
        return Some(Picked { meta: IngestMedia { kind: "sticker", mime: x.mimetype.clone(), name: None, size: x.file_length }, source: x });
    }
    None
}

/// What to show for a message with no text and no downloadable attachment. `None`: show nothing
/// (edits, deletions, reactions and the parent of a photo album carry no content of their own).
fn placeholder(message: &waproto::whatsapp::Message) -> Option<String> {
    let b = message.get_base_message();
    if b.protocol_message.as_option().is_some()
        || b.reaction_message.as_option().is_some()
        || b.enc_reaction_message.as_option().is_some()
        || b.album_message.as_option().is_some()
        || b.sender_key_distribution_message.as_option().is_some()
    {
        return None;
    }
    if b.contact_message.as_option().is_some() || b.contacts_array_message.as_option().is_some() {
        return Some("[contact]".into());
    }
    if b.location_message.as_option().is_some() || b.live_location_message.as_option().is_some() {
        return Some("[location]".into());
    }
    if b.poll_creation_message.as_option().is_some() || b.poll_creation_message_v2.as_option().is_some() || b.poll_creation_message_v3.as_option().is_some() {
        return Some("[poll]".into());
    }
    if b.event_message.as_option().is_some() {
        return Some("[event]".into());
    }
    // Keep the set fields in the local log so the next kind can be taught.
    let set: Vec<String> = format!("{b:?}").split(", ").filter(|p| !p.ends_with("None") && !p.contains(": None")).map(|p| p.chars().take(60).collect()).take(8).collect();
    log::info!("unsupported WhatsApp message kind: {}", set.join(", "));
    Some("[unsupported message]".into())
}

/// Message ids become file names: accept only plain ones.
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn media_path(app: &App, owner: &str, account: &str, id: &str) -> PathBuf {
    app.dir.join("media").join(owner).join(account).join(id)
}

/// Download one attachment and keep it (with its mime type) for the server to fetch later.
async fn save_media(app: &Shared, client: &Client, owner: &str, account: &str, id: &str, picked: &Picked<'_>) {
    if !safe_id(id) || picked.meta.size.unwrap_or(0) > MAX_MEDIA_BYTES {
        return;
    }
    let path = media_path(app, owner, account, id);
    if path.exists() {
        return;
    }
    match client.download(picked.source, Default::default()).await {
        Ok(bytes) => {
            if let Some(dir) = path.parent() {
                if std::fs::create_dir_all(dir).is_err() {
                    return;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
            let mime = picked.meta.mime.clone().unwrap_or_else(|| "application/octet-stream".into());
            let _ = std::fs::write(path.with_extension("mime"), mime);
            if std::fs::write(&path, bytes).is_err() {
                log::warn!("could not store media {id}");
            }
        }
        Err(e) => log::debug!("media {id} not downloaded: {e}"),
    }
}

/// Group subjects: history sync names few groups, so ask WhatsApp for the group list.
async fn push_group_titles(app: &Shared, owner: &str, account: &str, client: &Client) {
    match client.groups().list_participating().await {
        Ok(groups) => {
            let (mut named, mut hinted, mut pairs) = (0, 0, 0);
            for g in groups {
                // A two-person group: the other member is the author of every named message in it.
                if g.participant_count == Some(2) {
                    pairs += 1;
                    if let Ok(meta) = client.groups().fetch_metadata(&g.id).await {
                        let own = [client.pn(), client.lid()].into_iter().flatten().map(|j| j.user.to_string()).collect::<Vec<_>>();
                        let others: Vec<String> = meta
                            .participants
                            .iter()
                            .filter(|p| !own.contains(&p.jid.user.to_string()) && !p.phone_number.as_ref().is_some_and(|n| own.contains(&n.user.to_string())))
                            .map(|p| chat_id_of(&p.jid.to_non_ad().to_string()))
                            .collect();
                        if let [other] = others.as_slice() {
                            let hint = Ingest { id: "hint".into(), chat: g.id.to_string(), title: None, sender: None, outgoing: false, text: String::new(), ts: 0, media: None, rename: true, sender_id: Some(other.clone()) };
                            post_ingest(app, owner, account, &hint).await;
                            hinted += 1;
                        }
                    }
                }
                let Some(subject) = g.subject.filter(|s| !s.is_empty()) else { continue };
                let body = Ingest { id: "rename".into(), chat: g.id.to_string(), title: Some(subject), sender: None, outgoing: false, text: String::new(), ts: 0, media: None, rename: true, sender_id: None };
                post_ingest(app, owner, account, &body).await;
                named += 1;
            }
            log::info!("group titles pushed: {named}; two-person groups: {pairs}, authors hinted: {hinted}");
            // The chat with ourselves: name it like WhatsApp does instead of showing a raw id.
            if let (Some(lid), Some(pn)) = (client.lid(), client.pn()) {
                let body = Ingest { id: "rename".into(), chat: chat_id_of(&lid.to_non_ad().to_string()), title: Some(format!("+{} (You)", pn.user)), sender: None, outgoing: false, text: String::new(), ts: 0, media: None, rename: true, sender_id: None };
                post_ingest(app, owner, account, &body).await;
            }
        }
        Err(e) => log::warn!("could not list groups: {e}"),
    }
}

async fn post_ingest(app: &Shared, owner: &str, account: &str, body: &(impl Serialize + ?Sized)) {
    let url = format!("{}/api/v1/whatsapp/personal/ingest/{owner}/{account}", app.server);
    if let Err(e) = app.http.post(url).bearer_auth(&app.token).json(body).send().await {
        log::warn!("could not push a message to vasya-server: {}", e.without_url());
    }
}

/// Tell the server the phone numbers of chats keyed by a hidden id (chat id to "+<digits>").
/// The server applies a number only while the chat has no name, so a push can be repeated.
async fn push_phones(app: &Shared, owner: &str, account: &str, titles: BTreeMap<String, String>) -> usize {
    let n = titles.len();
    for part in lid::chunked(titles, lid::PHONES_PER_PUSH) {
        let body = json!({ "id": "phones", "chat": "", "outgoing": false, "text": "", "rename": true, "phones": part });
        post_ingest(app, owner, account, &body).await;
    }
    n
}

/// Our own LID user, left out of phone titles (that chat is "+<number> (You)").
fn own_lid(client: &Client) -> Option<String> {
    client.lid().map(|j| j.user.to_string())
}

/// The phone number behind a LID from the library's local LID-to-phone store (no network call).
async fn stored_phone(client: &Client, lid_user: &str) -> Option<String> {
    let jid: Jid = lid::lid_chat(lid_user).parse().ok()?;
    match client.get_lid_pn_entry(&jid).await {
        Ok(entry) => entry.map(|e| e.phone_number.to_string()),
        Err(e) => {
            log::debug!("LID lookup failed: {e:?}");
            None
        }
    }
}

/// Every LID-to-phone pair the local store knows, pushed once per session start, so chats
/// stored earlier under a hidden id get their numbers. The server skips chats it does not have.
async fn push_stored_phones(app: &Shared, owner: &str, account: &str, client: &Client) {
    match client.persistence_manager().backend().get_all_lid_mappings().await {
        Ok(all) => {
            let own = own_lid(client);
            let titles = lid::phone_titles(all.iter().map(|m| (m.lid.as_str(), m.phone_number.as_str())), own.as_deref());
            let n = push_phones(app, owner, account, titles).await;
            log::info!("phone numbers of hidden-id chats pushed: {n}");
        }
        Err(e) => log::warn!("could not read the LID-to-phone store: {e:?}"),
    }
}

/// After a send to a phone number: WhatsApp keeps the chat under the contact's LID, so that
/// chat gets the number we sent to. Runs apart from the send (the server may be busy with it).
fn push_sent_phone(app: &Shared, owner: &str, account: &str, client: &Arc<Client>, to: &Jid) {
    let Some(pn) = lid::pn_user(&to.to_string()).map(str::to_string) else { return };
    let (app, owner, account, client, to) = (app.clone(), owner.to_string(), account.to_string(), client.clone(), to.clone());
    tokio::spawn(async move {
        let entry = match client.get_lid_pn_entry(&to).await {
            Ok(Some(e)) => e,
            Ok(None) => return,
            Err(e) => {
                log::debug!("LID lookup after a send failed: {e:?}");
                return;
            }
        };
        let own = own_lid(&client);
        let titles = lid::phone_titles([(entry.lid.as_ref(), pn.as_str())], own.as_deref());
        push_phones(&app, &owner, &account, titles).await;
    });
}

/// Newest messages kept per chat from a history sync; older ones stay on the phone.
const HISTORY_PER_CHAT: usize = 50;

async fn ingest_history(app: &Shared, owner: &str, account: &str, client: &Client, sync: &waproto::whatsapp::HistorySync) {
    let names: HashMap<String, String> = sync
        .pushnames
        .iter()
        .filter_map(|p| Some((p.id.clone()?, p.pushname.clone()?)))
        .filter(|(_, n)| !n.is_empty())
        .collect();
    let mut sent = 0usize;
    for conv in &sync.conversations {
        let chat = chat_id_of(&conv.id);
        let group = conv.id.ends_with("@g.us");
        let title = conv
            .name
            .clone()
            .or_else(|| conv.display_name.clone())
            .or_else(|| names.get(&conv.id).cloned())
            .filter(|t| !t.is_empty());
        let mut rows: Vec<Ingest> = Vec::new();
        let mut attachments: HashMap<String, &waproto::whatsapp::Message> = HashMap::new();
        for hm in &conv.messages {
            let Some(m) = hm.message.as_option() else { continue };
            let Some(content) = m.message.as_option() else { continue };
            let (Some(id), outgoing) = (m.key.id.clone(), m.key.from_me.unwrap_or(false)) else { continue };
            let picked = pick_media(content);
            let text = match content.text_content().or_else(|| content.get_caption()).map(str::to_string) {
                Some(t) => t,
                None if picked.is_some() => String::new(),
                None => match placeholder(content) {
                    Some(p) => p,
                    None => continue,
                },
            };
            let media = picked.as_ref().map(|p| p.meta.clone());
            if picked.is_some() {
                attachments.insert(id.clone(), content);
            }
            let sender = if outgoing {
                None
            } else if group {
                m.participant.clone().or_else(|| m.key.participant.clone()).map(|p| chat_id_of(&p))
            } else {
                title.clone().or_else(|| Some(chat.clone()))
            };
            let ts = m.message_timestamp.unwrap_or(0) as i64;
            let sender_id = if group { sender.clone() } else { None };
            rows.push(Ingest { id, chat: chat.clone(), title: title.clone(), sender, outgoing, text, ts, media, rename: false, sender_id });
        }
        rows.sort_by_key(|r| r.ts);
        let skip = rows.len().saturating_sub(HISTORY_PER_CHAT);
        for row in rows.iter().skip(skip) {
            post_ingest(app, owner, account, row).await;
            sent += 1;
        }
        // Attachments after the text, so chats show up at once and pictures fill in as they arrive.
        for row in rows.iter().skip(skip).rev() {
            if let Some(content) = attachments.get(&row.id) {
                if let Some(picked) = pick_media(content) {
                    save_media(app, client, owner, account, &row.id, &picked).await;
                }
            }
        }
    }
    log::info!("history sync: pushed {sent} messages from {} chats", sync.conversations.len());
    // Hidden-id chats of this sync get their phone numbers (the sync lists the pairs).
    let pairs = lid::history_pairs(
        sync.phone_number_to_lid_mappings.iter().map(|m| (m.lid_jid.as_deref(), m.pn_jid.as_deref())),
        sync.conversations.iter().map(|c| (c.id.as_str(), c.pn_jid.as_deref())),
    );
    let own = own_lid(client);
    let numbered = push_phones(app, owner, account, lid::phone_titles(pairs, own.as_deref())).await;
    if numbered > 0 {
        log::info!("history sync: phone numbers of {numbered} hidden-id chats pushed");
    }
    push_group_titles(app, owner, account, client).await;
}

async fn start_session(app: &Shared, owner: &str, account: &str) -> Result<(), String> {
    let key = format!("{owner}/{account}");
    let mut live = app.live.lock().await;
    if live.contains_key(&key) {
        return Ok(());
    }
    let dir = app.dir.join(owner);
    std::fs::create_dir_all(&dir).map_err(|e| format!("storage: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("{account}.db"));
    #[cfg(unix)]
    if !path.exists() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::File::create(&path).and_then(|f| f.set_permissions(std::fs::Permissions::from_mode(0o600)));
    }
    let store = SqliteStore::open(path.to_str().ok_or("bad path")?)
        .await
        .map_err(|e| format!("session storage failed: {e}"))?;
    let state = Arc::new(Mutex::new(Pairing { state: "starting", qr: None, phone: None }));
    let (s_qr, s_ok, s_out) = (state.clone(), state.clone(), state.clone());
    let (a2, owner2, account2) = (app.clone(), owner.to_string(), account.to_string());
    let (a3, owner3, account3) = (app.clone(), owner.to_string(), account.to_string());
    let (a5, owner5, account5) = (app.clone(), owner.to_string(), account.to_string());
    let (a4, owner4, account4) = (app.clone(), owner.to_string(), account.to_string());
    let (a6, owner6, account6) = (app.clone(), owner.to_string(), account.to_string());
    // LID chats already given a phone number (or found to have none) in this run: one lookup per chat.
    let numbered: Arc<Mutex<HashSet<String>>> = Default::default();
    // The local LID-to-phone store is pushed once per start, not on every reconnect.
    let backfilled = Arc::new(AtomicBool::new(false));
    let bot = Bot::builder()
        .with_backend(store)
        // How the device is listed under Linked devices on the phone. The library default is
        // "rust" / unknown device; a browser-style entry is what WhatsApp Web shows and what the
        // owner expects to see. Only applied at the first pairing of an account.
        .with_device_props(
            wacore::store::DevicePropsOverride::new()
                .with_os("Mac OS")
                .with_platform_type(waproto::whatsapp::device_props::PlatformType::FIREFOX),
        )
        .on_qr_code(move |code, _t| {
            let s = s_qr.clone();
            async move {
                *s.lock().unwrap() = Pairing { state: "waiting_qr", qr: Some(code), phone: None };
            }
        })
        .on_connected(move |c| {
            let s = s_ok.clone();
            let (app, owner, account) = (a4.clone(), owner4.clone(), account4.clone());
            let first = !backfilled.swap(true, Ordering::SeqCst);
            async move {
                *s.lock().unwrap() = Pairing { state: "connected", qr: None, phone: None };
                // Name the groups already known to the server (earlier history had no subjects).
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    push_group_titles(&app, &owner, &account, &c).await;
                    if first {
                        push_stored_phones(&app, &owner, &account, &c).await;
                    }
                });
            }
        })
        .on_logged_out(move |_i| {
            let s = s_out.clone();
            async move {
                *s.lock().unwrap() = Pairing { state: "logged_out", qr: None, phone: None };
            }
        })
        .on_message(move |ctx| {
            let (app, owner, account) = (a2.clone(), owner2.clone(), account2.clone());
            let numbered = numbered.clone();
            async move {
                let info = &ctx.info;
                if info.is_status_stanza {
                    return;
                }
                let picked = pick_media(&ctx.message);
                let text = match ctx.message.text_content().or_else(|| ctx.message.get_caption()).map(str::to_string) {
                    Some(t) => t,
                    None if picked.is_some() => String::new(),
                    None => match placeholder(&ctx.message) {
                        Some(p) => p,
                        None => {
                            log::info!("skipped a message with nothing to show: id {}, chat {}, from me: {}", info.id, info.source.chat, info.source.is_from_me);
                            return;
                        }
                    },
                };
                let media = picked.as_ref().map(|p| p.meta.clone());
                let chat = chat_id_of(&info.source.chat.to_string());
                let outgoing = info.source.is_from_me;
                let push = info.push_name.to_string();
                let sender = if outgoing {
                    None
                } else if !push.is_empty() {
                    Some(push.clone())
                } else {
                    Some(chat_id_of(&info.source.sender.to_string()))
                };
                let sender_id = (!outgoing && info.source.is_group).then(|| chat_id_of(&info.source.sender.to_string()));
                let title = (!outgoing && !info.source.is_group && !push.is_empty()).then_some(push);
                let body = Ingest { id: info.id.to_string(), chat, title, sender, outgoing, text, ts: 0, media, rename: false, sender_id };
                post_ingest(&app, &owner, &account, &body).await;
                // A chat keyed by a hidden id: give it the contact's number once per run (the
                // message states it, else the local store knows it).
                let chat_jid = info.source.chat.to_string();
                if let Some(lid_user) = lid::lid_user(&chat_jid) {
                    if numbered.lock().unwrap().insert(lid_user.to_string()) {
                        let (sender_alt, recipient_alt) = (info.source.sender_alt.as_ref().map(|j| j.to_string()), info.source.recipient_alt.as_ref().map(|j| j.to_string()));
                        let pn = match lid::live_phone(&chat_jid, info.source.is_from_me, sender_alt.as_deref(), recipient_alt.as_deref()) {
                            Some(pn) => Some(pn.to_string()),
                            None => stored_phone(&ctx.client, lid_user).await,
                        };
                        if let Some(pn) = pn {
                            let own = own_lid(&ctx.client);
                            push_phones(&app, &owner, &account, lid::phone_titles([(lid_user, pn.as_str())], own.as_deref())).await;
                        }
                    }
                }
                if let Some(picked) = &picked {
                    save_media(&app, &ctx.client, &owner, &account, &body.id, picked).await;
                }
            }
        })
        .on_event_for(&[EventKind::MarkChatAsReadUpdate], move |event, _client| {
            let (app, owner, account) = (a5.clone(), owner5.clone(), account5.clone());
            async move {
                if let Event::MarkChatAsReadUpdate(u) = &*event {
                    // Read or marked unread on the phone: the counter here follows.
                    let unread = if u.action.read.unwrap_or(true) { 0 } else { 1 };
                    let mark = json!({ "id": "read", "chat": chat_id_of(&u.jid.to_non_ad().to_string()), "outgoing": false, "text": "", "rename": true, "unread": unread });
                    post_ingest(&app, &owner, &account, &mark).await;
                }
            }
        })
        .on_event_for(&[EventKind::ContactNumberChanged], move |event, client| {
            let (app, owner, account) = (a6.clone(), owner6.clone(), account6.clone());
            async move {
                if let Event::ContactNumberChanged(c) = &*event {
                    // The new number goes to the chats under the old and the new LID.
                    let Some(pn) = lid::pn_user(&c.new_jid.to_string()).map(str::to_string) else { return };
                    let lids: Vec<String> = [c.old_lid.as_ref(), c.new_lid.as_ref()].into_iter().flatten().filter_map(|j| lid::lid_user(&j.to_string()).map(str::to_string)).collect();
                    let own = own_lid(&client);
                    let titles = lid::phone_titles(lids.iter().map(|l| (l.as_str(), pn.as_str())), own.as_deref());
                    push_phones(&app, &owner, &account, titles).await;
                }
            }
        })
        .on_event_for(&[EventKind::HistorySync], move |event, client| {
            let (app, owner, account) = (a3.clone(), owner3.clone(), account3.clone());
            async move {
                if let Event::HistorySync(h) = &*event {
                    if let Some(sync) = h.get() {
                        ingest_history(&app, &owner, &account, &client, sync).await;
                    }
                }
            }
        })
        .build()
        .await
        .map_err(|e| format!("could not start WhatsApp session: {e}"))?;
    let client = bot.client();
    let handle = bot.spawn();
    live.insert(key, Arc::new(Live { state, client, handle: tokio::sync::Mutex::new(Some(handle)) }));
    Ok(())
}

async fn start(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    key_of(&owner, &account)?;
    start_session(&app, &owner, &account).await.or_else(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({ "ok": true })))
}

async fn state(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>) -> ApiResult<Json<Pairing>> {
    let key = key_of(&owner, &account)?;
    let live = app.live.lock().await.get(&key).cloned();
    match live {
        Some(l) => {
            let mut p = l.state.lock().unwrap().clone();
            // The app draws a wa.me QR code from it (the "My QR code" screen).
            if p.state == "connected" {
                p.phone = l.client.pn().map(|j| format!("+{}", j.user));
            }
            Ok(Json(p))
        }
        None => fail(StatusCode::NOT_FOUND, "session not started"),
    }
}

#[derive(Deserialize)]
struct SendBody {
    to: String,
    text: String,
}

async fn send(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>, Json(b): Json<SendBody>) -> ApiResult<Json<Value>> {
    let key = key_of(&owner, &account)?;
    let live = app.live.lock().await.get(&key).cloned();
    let Some(live) = live else { return fail(StatusCode::NOT_FOUND, "session not started") };
    if live.state.lock().unwrap().state != "connected" {
        return fail(StatusCode::CONFLICT, "session is not connected; scan the QR code first");
    }
    if b.text.is_empty() || b.text.len() > 4096 || b.to.len() > 128 {
        return fail(StatusCode::BAD_REQUEST, "invalid message");
    }
    let jid: Jid = b.to.parse().or_else(|_| fail(StatusCode::BAD_REQUEST, "invalid recipient"))?;
    let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
    ensure_registered(&live.client, &jid).await?;
    let sent = match live.client.send_text(jid.clone(), b.text.clone()).await {
        Ok(s) => s,
        // A rejected or never-sent message was not delivered, so one repeat cannot duplicate it
        // (covers a dropped link and a transient 400 right after a contact's session reset).
        Err(e) if retryable_send_error(&e.to_string()) => {
            log::warn!("text send to {jid} failed, retrying: {e}");
            let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            live.client.send_text(jid.clone(), b.text).await.or_else(|e| {
                log::error!("text send to {jid} failed again: {e} ({e:?})");
                fail(StatusCode::BAD_GATEWAY, format!("send failed: {e}"))
            })?
        }
        Err(e) => {
            log::error!("text send to {jid} failed: {e} ({e:?})");
            return fail(StatusCode::BAD_GATEWAY, format!("send failed: {e}"));
        }
    };
    push_sent_phone(&app, &owner, &account, &live.client, &jid);
    Ok(Json(json!({ "message_id": sent.message_id.to_string() })))
}

#[derive(Deserialize)]
struct EditBody {
    to: String,
    message_id: String,
    text: String,
}

/// Replace the text of one of our own messages (WhatsApp allows it for 15 minutes after sending).
async fn edit(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>, Json(b): Json<EditBody>) -> ApiResult<Json<Value>> {
    let key = key_of(&owner, &account)?;
    let live = app.live.lock().await.get(&key).cloned();
    let Some(live) = live else { return fail(StatusCode::NOT_FOUND, "session not started") };
    if live.state.lock().unwrap().state != "connected" {
        return fail(StatusCode::CONFLICT, "session is not connected; scan the QR code first");
    }
    if b.text.is_empty() || b.text.len() > 4096 || b.to.len() > 128 || b.message_id.is_empty() || b.message_id.len() > 128 {
        return fail(StatusCode::BAD_REQUEST, "invalid message");
    }
    let jid: Jid = b.to.parse().or_else(|_| fail(StatusCode::BAD_REQUEST, "invalid recipient"))?;
    let content = || {
        let mut m = whatsapp_rust::waproto::whatsapp::Message::default();
        m.conversation = Some(b.text.clone());
        m
    };
    let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
    match live.client.edit_message_raw(jid.clone(), b.message_id.clone(), content(), EditOptions::default()).await {
        Ok(_) => {}
        Err(e) if retryable_send_error(&e.to_string()) => {
            log::warn!("edit in {jid} failed, retrying: {e}");
            let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            live.client.edit_message_raw(jid.clone(), b.message_id.clone(), content(), EditOptions::default()).await.or_else(|e| {
                log::error!("edit in {jid} failed again: {e}");
                fail(StatusCode::BAD_GATEWAY, format!("edit failed: {e}"))
            })?;
        }
        Err(e) => {
            log::error!("edit in {jid} failed: {e}");
            return fail(StatusCode::BAD_GATEWAY, format!("edit failed: {e}"));
        }
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct RevokeBody {
    to: String,
    message_id: String,
}

/// Delete one of our own messages for everyone in the chat.
async fn revoke(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>, Json(b): Json<RevokeBody>) -> ApiResult<Json<Value>> {
    let key = key_of(&owner, &account)?;
    let live = app.live.lock().await.get(&key).cloned();
    let Some(live) = live else { return fail(StatusCode::NOT_FOUND, "session not started") };
    if live.state.lock().unwrap().state != "connected" {
        return fail(StatusCode::CONFLICT, "session is not connected; scan the QR code first");
    }
    if b.to.len() > 128 || b.message_id.is_empty() || b.message_id.len() > 128 {
        return fail(StatusCode::BAD_REQUEST, "invalid message");
    }
    let jid: Jid = b.to.parse().or_else(|_| fail(StatusCode::BAD_REQUEST, "invalid recipient"))?;
    let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
    match live.client.revoke_message_raw(jid.clone(), b.message_id.clone(), RevokeType::Sender).await {
        Ok(_) => {}
        Err(e) if retryable_send_error(&e.to_string()) => {
            log::warn!("delete in {jid} failed, retrying: {e}");
            let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            live.client.revoke_message_raw(jid.clone(), b.message_id.clone(), RevokeType::Sender).await.or_else(|e| {
                log::error!("delete in {jid} failed again: {e}");
                fail(StatusCode::BAD_GATEWAY, format!("delete failed: {e}"))
            })?;
        }
        Err(e) => {
            log::error!("delete in {jid} failed: {e}");
            return fail(StatusCode::BAD_GATEWAY, format!("delete failed: {e}"));
        }
    }
    Ok(Json(json!({ "ok": true })))
}

/// A phone number that is not on WhatsApp has no devices, and the server answers the send's
/// device or key query with a bare "400 bad-request". Ask first, so the caller gets a plain
/// "not on WhatsApp" instead of a retried 502. Groups, LIDs and "me" skip the check.
async fn ensure_registered(client: &Client, jid: &Jid) -> ApiResult<()> {
    if !jid.is_pn() || client.pn().map(|own| own.user == jid.user).unwrap_or(false) {
        return Ok(());
    }
    match client.contacts().is_on_whatsapp(std::slice::from_ref(jid)).await {
        Ok(found) if found.iter().any(|r| r.is_registered) => Ok(()),
        Ok(_) => {
            log::warn!("send to {jid} refused: the number is not on WhatsApp");
            fail(StatusCode::NOT_FOUND, format!("{} is not on WhatsApp", jid.user))
        }
        // The check is only a courtesy: if it fails, let the send itself try and report.
        Err(e) => {
            log::warn!("registration check for {jid} failed, sending anyway: {e:?}");
            Ok(())
        }
    }
}

fn retryable_send_error(e: &str) -> bool {
    e.contains("not connected") || e.contains("server error response")
}

/// Send a file: the bytes are the request body, the rest (to, mime, name, caption) is in the query.
async fn send_media(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>, Query(q): Query<HashMap<String, String>>, body: axum::body::Bytes) -> ApiResult<Json<Value>> {
    let key = key_of(&owner, &account)?;
    let live = app.live.lock().await.get(&key).cloned();
    let Some(live) = live else { return fail(StatusCode::NOT_FOUND, "session not started") };
    if live.state.lock().unwrap().state != "connected" {
        return fail(StatusCode::CONFLICT, "session is not connected; scan the QR code first");
    }
    let to = q.get("to").cloned().unwrap_or_default();
    if body.is_empty() || body.len() as u64 > MAX_MEDIA_BYTES || to.is_empty() || to.len() > 128 {
        return fail(StatusCode::BAD_REQUEST, "invalid file or recipient");
    }
    let jid: Jid = to.parse().or_else(|_| fail(StatusCode::BAD_REQUEST, "invalid recipient"))?;
    let mime = q.get("mime").cloned().filter(|m| !m.is_empty() && m.len() <= 100).unwrap_or_else(|| "application/octet-stream".into());
    let name = q.get("name").cloned().filter(|n| !n.is_empty() && n.len() <= 200);
    let caption = q.get("caption").cloned().filter(|c| !c.is_empty());
    let voice = q.get("voice").is_some_and(|v| v == "1") || (mime.starts_with("audio/ogg") && name.as_deref().is_some_and(|n| n.starts_with("voice_")));
    // WhatsApp plays a voice note only when it really is Ogg Opus; anything else goes as a plain audio file.
    let voice_info = if voice { ogg::inspect(&body) } else { None };
    let voice = voice_info.is_some();
    let (kind, media_type) = if mime.starts_with("image/") {
        ("image", MediaType::Image)
    } else if mime.starts_with("video/") {
        ("video", MediaType::Video)
    } else if mime.starts_with("audio/") {
        (if voice { "voice" } else { "audio" }, MediaType::Audio)
    } else {
        ("document", MediaType::Document)
    };
    let bytes = body.to_vec();
    let started = std::time::Instant::now();
    // The link to WhatsApp drops now and then (keepalive timeout, 503) and a send during the
    // reconnect used to fail with "client is not connected": wait for the session and retry.
    let mut upload = None;
    let mut last_err = String::new();
    for attempt in 0..3 {
        let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
        match live.client.upload(bytes.clone(), media_type, UploadOptions::default()).await {
            Ok(u) => { upload = Some(u); break; }
            Err(e) => {
                last_err = e.to_string();
                log::warn!("file upload attempt {} failed: {last_err}", attempt + 1);
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }
    let Some(upload) = upload else { return fail(StatusCode::BAD_GATEWAY, format!("upload failed: {last_err}")) };
    let message = match kind {
        "image" => {
            let mut o = ImageOptions::default().with_mimetype(mime.clone());
            if let Some(c) = &caption { o = o.with_caption(c.clone()); }
            whatsapp_rust::media::image_message(upload, o)
        }
        "video" => {
            let mut o = VideoOptions::default().with_mimetype(mime.clone());
            if let Some(c) = &caption { o = o.with_caption(c.clone()); }
            whatsapp_rust::media::video_message(upload, o)
        }
        "audio" | "voice" => {
            let mut o = AudioOptions::default().with_mimetype(mime.clone());
            if let Some(info) = &voice_info {
                o = o
                    .with_mimetype("audio/ogg; codecs=opus")
                    .with_ptt(true)
                    .with_duration_seconds(info.seconds)
                    .with_waveform(info.waveform.clone());
            }
            whatsapp_rust::media::audio_message(upload, o)
        }
        _ => {
            let mut o = DocumentOptions::default().with_mimetype(mime.clone());
            if let Some(n) = &name { o = o.with_file_name(n.clone()); }
            if let Some(c) = &caption { o = o.with_caption(c.clone()); }
            whatsapp_rust::media::document_message(upload, o)
        }
    };
    let uploaded = started.elapsed();
    let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
    ensure_registered(&live.client, &jid).await?;
    let sent = match live.client.send_message(jid.clone(), message.clone()).await {
        Ok(s) => s,
        // Only a send that never left (link down) is repeated, so nothing is delivered twice.
        Err(e) if retryable_send_error(&e.to_string()) => {
            log::warn!("file send to {jid} failed, retrying: {e}");
            let _ = live.client.wait_for_session_ready(std::time::Duration::from_secs(40)).await;
            live.client.send_message(jid.clone(), message).await.or_else(|e| fail(StatusCode::BAD_GATEWAY, format!("send failed: {e}")))?
        }
        Err(e) => return fail(StatusCode::BAD_GATEWAY, format!("send failed: {e}")),
    };
    push_sent_phone(&app, &owner, &account, &live.client, &jid);
    let id = sent.message_id.to_string();
    log::info!("file sent: {kind}, {} bytes, upload {:.1}s, send {:.1}s", bytes.len(), uploaded.as_secs_f32(), (started.elapsed() - uploaded).as_secs_f32());
    // Keep our own copy so the sent file shows in the conversation like a received one.
    if safe_id(&id) {
        let path = media_path(&app, &owner, &account, &id);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path.with_extension("mime"), &mime);
        let _ = std::fs::write(&path, &bytes);
    }
    Ok(Json(json!({ "message_id": id, "kind": kind })))
}

/// An attachment saved earlier, for the server to pass on.
async fn media(State(app): State<Shared>, Path((owner, account, id)): Path<(String, String, String)>) -> Response {
    if key_of(&owner, &account).is_err() || !safe_id(&id) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid media id" }))).into_response();
    }
    let path = media_path(&app, &owner, &account, &id);
    let Ok(bytes) = std::fs::read(&path) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "media not available" }))).into_response();
    };
    let mime = std::fs::read_to_string(path.with_extension("mime")).unwrap_or_else(|_| "application/octet-stream".into());
    ([(header::CONTENT_TYPE, mime)], bytes).into_response()
}

/// A JID the picture lookup may ask about: digits and the usual JID characters only.
fn safe_jid(jid: &str) -> bool {
    !jid.is_empty() && jid.len() <= 128 && jid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'-' | b'_' | b':'))
}

const AVATAR_TTL: u64 = 24 * 3600;
const NO_AVATAR_TTL: u64 = 3 * 3600;

fn fresh(path: &std::path::Path, ttl: u64) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < ttl)
}

/// A profile picture (contact or group), kept on disk: a day for pictures, a few hours for "none".
async fn avatar(State(app): State<Shared>, Path((owner, account, jid)): Path<(String, String, String)>) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, Json(json!({ "error": "no picture" }))).into_response();
    if key_of(&owner, &account).is_err() || !safe_jid(&jid) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid jid" }))).into_response();
    }
    let jid = if jid == "me" || jid.contains('@') { jid } else { format!("{jid}@s.whatsapp.net") };
    let name: String = jid.chars().map(|c| if c == '@' || c == ':' { '_' } else { c }).collect();
    let path = app.dir.join("avatars").join(&owner).join(&account).join(name);
    let with = |suffix: &str| {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        PathBuf::from(p)
    };
    let (none_marker, mime_path) = (with(".none"), with(".mime"));
    if fresh(&path, AVATAR_TTL) {
        if let Ok(bytes) = std::fs::read(&path) {
            let mime = std::fs::read_to_string(&mime_path).unwrap_or_else(|_| "image/jpeg".into());
            return ([(header::CONTENT_TYPE, mime)], bytes).into_response();
        }
    }
    if fresh(&none_marker, NO_AVATAR_TTL) {
        return not_found();
    }
    let live = app.live.lock().await.get(&key_of(&owner, &account).unwrap_or_default()).cloned();
    let Some(live) = live else { return not_found() };
    if live.state.lock().unwrap().state != "connected" {
        return not_found();
    }
    // "me" is the linked number itself (the account's own picture).
    let jid = if jid == "me" {
        match live.client.pn() {
            Some(own) => own.to_non_ad().to_string(),
            None => return not_found(),
        }
    } else {
        jid
    };
    let Ok(target): Result<Jid, _> = jid.parse() else { return not_found() };
    let _one_at_a_time = app.avatar_gate.lock().await;
    let request = if jid.ends_with("@g.us") {
        ProfilePictureRequest::new(ProfilePictureTarget::Group(&target), ProfilePictureType::Preview)
    } else {
        ProfilePictureRequest::new(ProfilePictureTarget::Contact(&target), ProfilePictureType::Preview)
    };
    let found = match live.client.pictures().lookup(request).await {
        Ok(outcome) => outcome.into_found(),
        Err(e) => {
            // A rate limit or a network error: answer "none" now, try again on the next request.
            log::debug!("picture lookup for {jid} failed: {e}");
            return not_found();
        }
    };
    let mut saved: Option<(Vec<u8>, String)> = None;
    if let Some(pic) = found {
        if let Ok(resp) = app.http.get(&pic.url).send().await {
            if resp.status().is_success() {
                let mime = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("image/jpeg").to_string();
                if let Ok(bytes) = resp.bytes().await {
                    if !bytes.is_empty() && bytes.len() <= 2 * 1024 * 1024 {
                        saved = Some((bytes.to_vec(), mime));
                    }
                }
            }
        }
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    match saved {
        Some((bytes, mime)) => {
            let _ = std::fs::write(&mime_path, &mime);
            let _ = std::fs::write(&path, &bytes);
            let _ = std::fs::remove_file(&none_marker);
            ([(header::CONTENT_TYPE, mime)], bytes).into_response()
        }
        None => {
            let _ = std::fs::write(&none_marker, b"");
            not_found()
        }
    }
}

async fn remove(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let key = key_of(&owner, &account)?;
    let live = app.live.lock().await.remove(&key);
    if let Some(l) = live {
        if let Some(h) = l.handle.lock().await.take() {
            let _ = h.shutdown().await;
        }
    }
    let _ = std::fs::remove_dir_all(app.dir.join("media").join(&owner).join(&account));
    let _ = std::fs::remove_dir_all(app.dir.join("avatars").join(&owner).join(&account));
    let path = app.dir.join(&owner).join(format!("{account}.db"));
    for suffix in ["", "-wal", "-shm"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
    Ok(Json(json!({ "ok": true })))
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let token = std::env::var("VASYA_WA_PERSONAL_TOKEN").unwrap_or_default();
    if token.len() < 24 {
        eprintln!("VASYA_WA_PERSONAL_TOKEN must be set to at least 24 characters");
        std::process::exit(2);
    }
    let port: u16 = std::env::var("VASYA_WA_PERSONAL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8788);
    let app: Shared = Arc::new(App {
        token,
        dir: PathBuf::from(std::env::var("VASYA_WA_PERSONAL_DIR").unwrap_or_else(|_| "wa-personal".into())),
        server: std::env::var("VASYA_SERVER_URL").unwrap_or_else(|_| "http://127.0.0.1:8787".into()).trim_end_matches('/').to_string(),
        http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build().expect("http client"),
        live: Default::default(),
        avatar_gate: Default::default(),
    });
    log::warn!("Personal WhatsApp links break WhatsApp's terms of service; the number can be banned.");
    let router = Router::new()
        .route("/sessions/{owner}/{account}/start", post(start))
        .route("/sessions/{owner}/{account}", get(state).delete(remove))
        .route("/sessions/{owner}/{account}/send", post(send))
        .route("/sessions/{owner}/{account}/edit", post(edit))
        .route("/sessions/{owner}/{account}/revoke", post(revoke))
        .route("/sessions/{owner}/{account}/media/{id}", get(media))
        .route("/sessions/{owner}/{account}/avatar/{jid}", get(avatar))
        .route("/sessions/{owner}/{account}/send-media", post(send_media).layer(DefaultBodyLimit::max(MAX_MEDIA_BYTES as usize + 1024 * 1024)))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind loopback port");
    log::info!("listening on http://{addr}");
    axum::serve(listener, router)
        .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
        .await
        .expect("serve");
}
