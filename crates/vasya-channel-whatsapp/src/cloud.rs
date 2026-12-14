//! WhatsApp Business Cloud API: Graph API client and webhook decoding.
use crate::model::CloudConfig;
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

#[async_trait]
pub trait CloudApi: Send + Sync {
    /// Check that the token can read the phone number.
    async fn verify(&self, c: &CloudConfig) -> Result<(), String>;
    /// Send a free-form text message; returns the WhatsApp message id.
    async fn send_text(&self, c: &CloudConfig, to: &str, text: &str) -> Result<String, String>;
}

pub struct GraphApi {
    base: String,
    http: reqwest::Client,
}
impl GraphApi {
    pub fn new() -> Self {
        Self::with_base("https://graph.facebook.com")
    }
    pub fn with_base(base: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client");
        Self {
            base: base.trim_end_matches('/').to_string(),
            http,
        }
    }
}
impl Default for GraphApi {
    fn default() -> Self {
        Self::new()
    }
}

fn graph_error(status: reqwest::StatusCode, body: &Value) -> String {
    let msg = body["error"]["message"].as_str().unwrap_or("request failed");
    let msg: String = msg.chars().filter(|c| !c.is_control()).take(200).collect();
    format!("WhatsApp Cloud API error {}: {msg}", status.as_u16())
}

#[async_trait]
impl CloudApi for GraphApi {
    async fn verify(&self, c: &CloudConfig) -> Result<(), String> {
        let url = format!("{}/{}/{}", self.base, c.api_version, c.phone_number_id);
        let resp = self
            .http
            .get(url)
            .query(&[("fields", "display_phone_number")])
            .bearer_auth(&c.access_token)
            .send()
            .await
            .map_err(|e| format!("WhatsApp Cloud API unreachable: {}", e.without_url()))?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(())
        } else {
            Err(graph_error(status, &body))
        }
    }

    async fn send_text(&self, c: &CloudConfig, to: &str, text: &str) -> Result<String, String> {
        let url = format!("{}/{}/{}/messages", self.base, c.api_version, c.phone_number_id);
        let resp = self
            .http
            .post(url)
            .bearer_auth(&c.access_token)
            .json(&json!({
                "messaging_product": "whatsapp",
                "recipient_type": "individual",
                "to": to,
                "type": "text",
                "text": { "preview_url": false, "body": text },
            }))
            .send()
            .await
            .map_err(|e| format!("WhatsApp Cloud API unreachable: {}", e.without_url()))?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(graph_error(status, &body));
        }
        body["messages"][0]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "WhatsApp Cloud API returned no message id".into())
    }
}

/// True when `header` ("sha256=<hex>") is the HMAC-SHA256 of `body` under `secret`.
pub fn verify_signature(secret: &str, header: &str, body: &[u8]) -> bool {
    let Some(hex) = header.strip_prefix("sha256=") else {
        return false;
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let mut want = [0u8; 32];
    for (i, b) in want.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&want).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbound {
    pub wa_id: String,
    pub name: Option<String>,
    pub id: String,
    pub ts: i64,
    pub text: String,
}

/// Incoming messages of one phone number in a webhook body. Status updates
/// and other numbers are ignored. Non-text messages become a short marker
/// such as "[image] caption" so they show up in the chat.
pub fn parse_webhook(body: &[u8], phone_number_id: &str) -> Result<Vec<Inbound>, String> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "invalid webhook body".to_string())?;
    if v["object"] != "whatsapp_business_account" {
        return Err("not a WhatsApp webhook".into());
    }
    let mut out = Vec::new();
    for entry in v["entry"].as_array().into_iter().flatten() {
        for change in entry["changes"].as_array().into_iter().flatten() {
            let value = &change["value"];
            if value["metadata"]["phone_number_id"].as_str() != Some(phone_number_id) {
                continue;
            }
            let names: std::collections::HashMap<&str, &str> = value["contacts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| Some((c["wa_id"].as_str()?, c["profile"]["name"].as_str()?)))
                .collect();
            for m in value["messages"].as_array().into_iter().flatten() {
                let (Some(from), Some(id)) = (m["from"].as_str(), m["id"].as_str()) else {
                    continue;
                };
                let kind = m["type"].as_str().unwrap_or("unknown");
                let text = match kind {
                    "text" => m["text"]["body"].as_str().unwrap_or("").to_string(),
                    other => {
                        let caption = m[other]["caption"].as_str().unwrap_or("");
                        if caption.is_empty() {
                            format!("[{other}]")
                        } else {
                            format!("[{other}] {caption}")
                        }
                    }
                };
                let ts = m["timestamp"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .or_else(|| m["timestamp"].as_i64())
                    .unwrap_or(0);
                out.push(Inbound {
                    wa_id: from.to_string(),
                    name: names.get(from).map(|s| s.to_string()),
                    id: id.to_string(),
                    ts,
                    text,
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let bytes = mac.finalize().into_bytes();
        format!("sha256={}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
    }

    #[test]
    fn signature_accepts_only_the_right_secret_and_body() {
        let body = br#"{"a":1}"#;
        let good = sign("s3cret", body);
        assert!(verify_signature("s3cret", &good, body));
        assert!(!verify_signature("other", &good, body));
        assert!(!verify_signature("s3cret", &good, br#"{"a":2}"#));
        assert!(!verify_signature("s3cret", "sha256=zz", body));
        assert!(!verify_signature("s3cret", "md5=00", body));
    }

    #[test]
    fn webhook_text_media_and_foreign_numbers() {
        let body = br#"{"object":"whatsapp_business_account","entry":[{"id":"1","changes":[
          {"field":"messages","value":{"metadata":{"phone_number_id":"555"},
            "contacts":[{"wa_id":"79001112233","profile":{"name":"Ivan"}}],
            "messages":[
              {"from":"79001112233","id":"wamid.A","timestamp":"1700000000","type":"text","text":{"body":"hi"}},
              {"from":"79001112233","id":"wamid.B","timestamp":"1700000005","type":"image","image":{"caption":"look"}}],
            "statuses":[{"id":"x"}]}},
          {"field":"messages","value":{"metadata":{"phone_number_id":"other"},
            "messages":[{"from":"1","id":"wamid.C","timestamp":"1","type":"text","text":{"body":"no"}}]}}]}]}"#;
        let got = parse_webhook(body, "555").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].text, "hi");
        assert_eq!(got[0].name.as_deref(), Some("Ivan"));
        assert_eq!(got[1].text, "[image] look");
        assert!(parse_webhook(b"{}", "555").is_err());
    }
}
