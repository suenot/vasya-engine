//! Link to the optional personal-account sidecar.
//!
//! Linking a personal WhatsApp number needs an unofficial client library. It
//! breaks WhatsApp's terms and the number can be banned, so it never lives in
//! this process: it runs as a separate program (`sidecars/whatsapp-personal`)
//! that the operator starts on purpose. The server talks to it over loopback
//! HTTP with a shared bearer token; the sidecar posts received messages back to
//! `/api/v1/whatsapp/personal/ingest/{owner}/{account}`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Pairing state of a personal account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pairing {
    /// "starting", "waiting_qr", "connected" or "logged_out".
    pub state: String,
    /// While waiting: the text to draw as a QR code and scan in WhatsApp > Linked devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr: Option<String>,
    /// While connected: the linked number itself, "+<digits>" (older sidecars leave it out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
}

#[async_trait]
pub trait PersonalBridge: Send + Sync {
    /// Start (or keep) the session `session`; idempotent.
    async fn start(&self, session: &str) -> Result<(), String>;
    async fn state(&self, session: &str) -> Result<Pairing, String>;
    /// Send text to a JID; returns the WhatsApp message id.
    async fn send(&self, session: &str, to: &str, text: &str) -> Result<String, String>;
    /// Stop the session and delete its keys.
    async fn remove(&self, session: &str) -> Result<(), String>;
    /// An attachment the sidecar saved: its bytes and mime type.
    async fn media(&self, _session: &str, _message_id: &str) -> Result<(Vec<u8>, String), String> {
        Err("this sidecar does not keep attachments".into())
    }
    /// A profile picture (contact or group) the sidecar fetched: its bytes and mime type.
    async fn avatar(&self, _session: &str, _jid: &str) -> Result<(Vec<u8>, String), String> {
        Err("this sidecar does not serve pictures".into())
    }
    /// Send a file to a JID; returns the WhatsApp message id and what kind of attachment it became.
    async fn send_media(&self, _session: &str, _to: &str, _bytes: Vec<u8>, _mime: &str, _name: Option<&str>, _caption: Option<&str>) -> Result<(String, String), String> {
        Err("this sidecar cannot send files".into())
    }
    /// Replace the text of one of our own messages.
    async fn edit(&self, _session: &str, _to: &str, _message_id: &str, _text: &str) -> Result<(), String> {
        Err("this sidecar cannot edit messages".into())
    }
    /// Delete one of our own messages for everyone in the chat.
    async fn revoke(&self, _session: &str, _to: &str, _message_id: &str) -> Result<(), String> {
        Err("this sidecar cannot delete messages".into())
    }
}

pub struct HttpBridge {
    base: String,
    token: String,
    http: reqwest::Client,
}
impl HttpBridge {
    pub fn new(base: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client");
        Self { base: base.trim_end_matches('/').to_string(), token: token.to_string(), http }
    }
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value, String> {
        let mut req = self.http.request(method, format!("{}{}", self.base, path)).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("personal WhatsApp sidecar unreachable: {}", e.without_url()))?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(v)
        } else {
            let m = v["error"].as_str().unwrap_or("request failed");
            Err(format!("personal WhatsApp sidecar error {}: {}", status.as_u16(), m.chars().take(200).collect::<String>()))
        }
    }
}
#[async_trait]
impl PersonalBridge for HttpBridge {
    async fn start(&self, session: &str) -> Result<(), String> {
        self.call(reqwest::Method::POST, &format!("/sessions/{session}/start"), None).await.map(|_| ())
    }
    async fn state(&self, session: &str) -> Result<Pairing, String> {
        let v = self.call(reqwest::Method::GET, &format!("/sessions/{session}"), None).await?;
        serde_json::from_value(v).map_err(|_| "bad sidecar response".into())
    }
    async fn send(&self, session: &str, to: &str, text: &str) -> Result<String, String> {
        let v = self
            .call(reqwest::Method::POST, &format!("/sessions/{session}/send"), Some(json!({ "to": to, "text": text })))
            .await?;
        v["message_id"].as_str().map(str::to_string).ok_or_else(|| "sidecar returned no message id".into())
    }
    async fn edit(&self, session: &str, to: &str, message_id: &str, text: &str) -> Result<(), String> {
        self.call(reqwest::Method::POST, &format!("/sessions/{session}/edit"), Some(json!({ "to": to, "message_id": message_id, "text": text }))).await.map(|_| ())
    }
    async fn revoke(&self, session: &str, to: &str, message_id: &str) -> Result<(), String> {
        self.call(reqwest::Method::POST, &format!("/sessions/{session}/revoke"), Some(json!({ "to": to, "message_id": message_id }))).await.map(|_| ())
    }
    async fn remove(&self, session: &str) -> Result<(), String> {
        self.call(reqwest::Method::DELETE, &format!("/sessions/{session}"), None).await.map(|_| ())
    }
    async fn send_media(&self, session: &str, to: &str, bytes: Vec<u8>, mime: &str, name: Option<&str>, caption: Option<&str>) -> Result<(String, String), String> {
        let mut query = vec![("to", to), ("mime", mime)];
        if let Some(n) = name {
            query.push(("name", n));
        }
        if let Some(c) = caption {
            query.push(("caption", c));
        }
        let resp = self
            .http
            .post(format!("{}/sessions/{session}/send-media", self.base))
            .bearer_auth(&self.token)
            .query(&query)
            .body(bytes)
            .send()
            .await
            .map_err(|e| format!("personal WhatsApp sidecar unreachable: {}", e.without_url()))?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let m = v["error"].as_str().unwrap_or("request failed");
            return Err(format!("sending the file failed ({}): {}", status.as_u16(), m.chars().take(200).collect::<String>()));
        }
        match (v["message_id"].as_str(), v["kind"].as_str()) {
            (Some(id), Some(kind)) => Ok((id.to_string(), kind.to_string())),
            _ => Err("sidecar returned no message id".into()),
        }
    }
    async fn avatar(&self, session: &str, jid: &str) -> Result<(Vec<u8>, String), String> {
        self.fetch_bytes(&format!("/sessions/{session}/avatar/{jid}"), "picture").await
    }
    async fn media(&self, session: &str, message_id: &str) -> Result<(Vec<u8>, String), String> {
        self.fetch_bytes(&format!("/sessions/{session}/media/{message_id}"), "attachment").await
    }
}

impl HttpBridge {
    /// GET bytes from the sidecar: the body and its content type.
    async fn fetch_bytes(&self, path: &str, what: &str) -> Result<(Vec<u8>, String), String> {
        let resp = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| format!("personal WhatsApp sidecar unreachable: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("{what} not available ({})", resp.status().as_u16()));
        }
        let mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let bytes = resp.bytes().await.map_err(|e| format!("{what} download failed: {}", e.without_url()))?;
        Ok((bytes.to_vec(), mime))
    }
}

/// One message the sidecar pushes to the server.
#[derive(Clone, Debug, Deserialize)]
pub struct IngestMessage {
    pub id: String,
    pub chat: String,
    pub title: Option<String>,
    pub sender: Option<String>,
    pub outgoing: bool,
    pub text: String,
    /// Unix seconds; the server clock is used when 0.
    #[serde(default)]
    pub ts: i64,
    #[serde(default)]
    pub media: Option<vasya_channel::MediaRef>,
    /// Only set the chat's title; `id` and `text` are ignored.
    #[serde(default)]
    pub rename: bool,
    /// The author's JID, when `sender` is a push name.
    #[serde(default)]
    pub sender_id: Option<String>,
    /// With `rename`: a read mark instead of a title. 0 = the chat was read, n > 0 = marked unread.
    #[serde(default)]
    pub unread: Option<u32>,
    /// With `rename`: phone numbers of chats keyed by a hidden id ("<lid>@lid" -> "+<digits>").
    /// Each is kept as the chat's `phone`, and becomes its title only while the chat has no name
    /// (see `is_placeholder_title`).
    #[serde(default)]
    pub phones: Option<std::collections::BTreeMap<String, String>>,
}

/// Most phone titles one push may carry.
pub const MAX_PHONES_PER_PUSH: usize = 5000;

/// A title made from a phone number: "+" and 5 to 15 digits.
pub fn is_phone_title(title: &str) -> bool {
    title.strip_prefix('+').is_some_and(|d| (5..=15).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()))
}

/// A raw WhatsApp id such as "154628184350723@lid" or "79001112233:4@s.whatsapp.net".
fn is_raw_jid(title: &str) -> bool {
    let Some((user, server)) = title.split_once('@') else { return false };
    let user = user.split_once(':').map_or(user, |(u, _)| u);
    !user.is_empty() && user.bytes().all(|b| b.is_ascii_digit()) && matches!(server, "lid" | "hosted.lid" | "s.whatsapp.net" | "c.us")
}

/// A chat title that is no name: empty, the chat id itself, a raw WhatsApp id, or a phone title
/// set earlier (a contact's number can change). Contact names and push names are real names.
pub fn is_placeholder_title(title: &str, chat: &str) -> bool {
    let t = title.trim();
    t.is_empty() || t == chat || is_raw_jid(t) || is_phone_title(t)
}

/// Chat id used in our store: the phone number for direct chats, the full JID otherwise.
pub fn chat_id_of(jid: &str) -> String {
    jid.strip_suffix("@s.whatsapp.net").unwrap_or(jid).to_string()
}
pub fn jid_of(chat: &str) -> String {
    if chat.contains('@') { chat.to_string() } else { format!("{chat}@s.whatsapp.net") }
}
