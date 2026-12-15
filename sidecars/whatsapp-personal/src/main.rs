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

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use whatsapp_rust::prelude::*;

#[derive(Clone, Serialize)]
struct Pairing {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    qr: Option<String>,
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
}

async fn post_ingest(app: &Shared, owner: &str, account: &str, body: &Ingest) {
    let url = format!("{}/api/v1/whatsapp/personal/ingest/{owner}/{account}", app.server);
    if let Err(e) = app.http.post(url).bearer_auth(&app.token).json(body).send().await {
        log::warn!("could not push a message to vasya-server: {}", e.without_url());
    }
}

/// Newest messages kept per chat from a history sync; older ones stay on the phone.
const HISTORY_PER_CHAT: usize = 50;

async fn ingest_history(app: &Shared, owner: &str, account: &str, sync: &waproto::whatsapp::HistorySync) {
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
        for hm in &conv.messages {
            let Some(m) = hm.message.as_option() else { continue };
            let Some(content) = m.message.as_option() else { continue };
            let (Some(id), outgoing) = (m.key.id.clone(), m.key.from_me.unwrap_or(false)) else { continue };
            let text = content.text_content().map(str::to_string).unwrap_or_else(|| "[media]".into());
            let sender = if outgoing {
                None
            } else if group {
                m.participant.clone().or_else(|| m.key.participant.clone()).map(|p| chat_id_of(&p))
            } else {
                title.clone().or_else(|| Some(chat.clone()))
            };
            let ts = m.message_timestamp.unwrap_or(0) as i64;
            rows.push(Ingest { id, chat: chat.clone(), title: title.clone(), sender, outgoing, text, ts });
        }
        rows.sort_by_key(|r| r.ts);
        let skip = rows.len().saturating_sub(HISTORY_PER_CHAT);
        for row in rows.iter().skip(skip) {
            post_ingest(app, owner, account, row).await;
            sent += 1;
        }
    }
    log::info!("history sync: pushed {sent} messages from {} chats", sync.conversations.len());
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
    let state = Arc::new(Mutex::new(Pairing { state: "starting", qr: None }));
    let (s_qr, s_ok, s_out) = (state.clone(), state.clone(), state.clone());
    let (a2, owner2, account2) = (app.clone(), owner.to_string(), account.to_string());
    let (a3, owner3, account3) = (app.clone(), owner.to_string(), account.to_string());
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
                *s.lock().unwrap() = Pairing { state: "waiting_qr", qr: Some(code) };
            }
        })
        .on_connected(move |_c| {
            let s = s_ok.clone();
            async move {
                *s.lock().unwrap() = Pairing { state: "connected", qr: None };
            }
        })
        .on_logged_out(move |_i| {
            let s = s_out.clone();
            async move {
                *s.lock().unwrap() = Pairing { state: "logged_out", qr: None };
            }
        })
        .on_message(move |ctx| {
            let (app, owner, account) = (a2.clone(), owner2.clone(), account2.clone());
            async move {
                let info = &ctx.info;
                if info.is_status_stanza {
                    return;
                }
                let text = ctx.message.text_content().map(str::to_string).unwrap_or_else(|| "[media]".into());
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
                let title = (!outgoing && !info.source.is_group && !push.is_empty()).then_some(push);
                let body = Ingest { id: info.id.to_string(), chat, title, sender, outgoing, text, ts: 0 };
                post_ingest(&app, &owner, &account, &body).await;
            }
        })
        .on_event_for(&[EventKind::HistorySync], move |event, _client| {
            let (app, owner, account) = (a3.clone(), owner3.clone(), account3.clone());
            async move {
                if let Event::HistorySync(h) = &*event {
                    if let Some(sync) = h.get() {
                        ingest_history(&app, &owner, &account, sync).await;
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
        Some(l) => Ok(Json(l.state.lock().unwrap().clone())),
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
    let sent = live
        .client
        .send_text(jid, b.text)
        .await
        .or_else(|e| fail(StatusCode::BAD_GATEWAY, format!("send failed: {e}")))?;
    Ok(Json(json!({ "message_id": sent.message_id.to_string() })))
}

async fn remove(State(app): State<Shared>, Path((owner, account)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let key = key_of(&owner, &account)?;
    let live = app.live.lock().await.remove(&key);
    if let Some(l) = live {
        if let Some(h) = l.handle.lock().await.take() {
            let _ = h.shutdown().await;
        }
    }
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
    });
    log::warn!("Personal WhatsApp links break WhatsApp's terms of service; the number can be banned.");
    let router = Router::new()
        .route("/sessions/{owner}/{account}/start", post(start))
        .route("/sessions/{owner}/{account}", get(state).delete(remove))
        .route("/sessions/{owner}/{account}/send", post(send))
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
