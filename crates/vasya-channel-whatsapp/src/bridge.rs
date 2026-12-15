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
    async fn remove(&self, session: &str) -> Result<(), String> {
        self.call(reqwest::Method::DELETE, &format!("/sessions/{session}"), None).await.map(|_| ())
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
}

/// Chat id used in our store: the phone number for direct chats, the full JID otherwise.
pub fn chat_id_of(jid: &str) -> String {
    jid.strip_suffix("@s.whatsapp.net").unwrap_or(jid).to_string()
}
pub fn jid_of(chat: &str) -> String {
    if chat.contains('@') { chat.to_string() } else { format!("{chat}@s.whatsapp.net") }
}
