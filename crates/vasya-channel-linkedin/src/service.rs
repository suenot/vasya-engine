//! HTTP client of the linkedin-automation service.

use reqwest::{Method, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use vasya_channel::ProviderError;

/// A request may first load LinkedIn in the browser.
const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// Loading, typing and waiting for LinkedIn's confirmation.
const SEND_TIMEOUT: Duration = Duration::from_secs(240);
const EVENTS_WAIT: u64 = 25;
const NOT_CONFIRMED: &str =
    "LinkedIn did not confirm this message. It may have been sent: check the conversation before you send it again";

/// An account as the service knows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    #[serde(rename(deserialize = "account"))]
    pub account_id: String,
    /// Empty until the first sign-in has finished.
    #[serde(default)]
    pub name: String,
    /// The last part of the profile address.
    #[serde(default)]
    pub handle: String,
    /// "signing_in", "starting", "ready", "signed_out" or "error".
    pub status: String,
    #[serde(default)]
    pub error: Option<ServiceError>,
}

impl AccountInfo {
    /// False for an account whose first sign-in is not finished: it has no chats yet.
    pub fn signed_in_once(&self) -> bool {
        !(self.name.is_empty() && self.handle.is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Person {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Attachment {
    pub kind: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ServiceMessage {
    pub id: String,
    pub sender: Person,
    #[serde(default)]
    pub outgoing: bool,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Conversation {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub group: bool,
    #[serde(default)]
    pub participants: Vec<Person>,
    #[serde(default)]
    pub unread: u32,
    #[serde(default)]
    pub last_message: Option<ServiceMessage>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Event {
    pub account: String,
    pub conversation: String,
    pub message: ServiceMessage,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Events {
    pub events: Vec<Event>,
    pub cursor: String,
}

#[derive(Clone)]
pub struct HttpService {
    base: Url,
    token: String,
    http: reqwest::Client,
}

impl HttpService {
    /// `base` is the address of the service, such as `http://127.0.0.1:8793`. Only loopback is
    /// accepted: the messages and the token travel unencrypted.
    pub fn new(base: &str, token: &str) -> Result<Self, String> {
        let base = Url::parse(base).map_err(|e| format!("invalid address: {e}"))?;
        if base.scheme() != "http"
            || !matches!(base.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        {
            return Err("the address must be http on this computer (127.0.0.1)".into());
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            base,
            token: token.to_string(),
            http,
        })
    }

    /// The segments are percent-encoded. Dot segments would change the path, so they are refused.
    fn url(&self, segments: &[&str]) -> Result<Url, ProviderError> {
        if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(ProviderError::InvalidInput("invalid id".into()));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| ProviderError::Upstream("invalid service address".into()))?
            .clear()
            .extend(segments);
        Ok(url)
    }

    async fn call(
        &self,
        method: Method,
        url: Url,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(StatusCode, Value), reqwest::Error> {
        let mut request = self
            .http
            .request(method, url)
            .bearer_auth(&self.token)
            .timeout(timeout);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await?;
        let status = response.status();
        // An answer that is not JSON (another program on this port) is reported by the caller.
        Ok((status, response.json().await.unwrap_or(Value::Null)))
    }

    async fn ask<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        field: &str,
    ) -> Result<T, ProviderError> {
        let (status, mut value) = self
            .call(method, url, None, READ_TIMEOUT)
            .await
            .map_err(unreachable)?;
        if !status.is_success() {
            return Err(refused(status, &value["error"]));
        }
        let value = if field.is_empty() {
            value
        } else {
            value[field].take()
        };
        serde_json::from_value(value).map_err(|_| {
            ProviderError::Upstream("unexpected answer from linkedin-automation".into())
        })
    }

    pub(crate) async fn accounts(&self) -> Result<Vec<AccountInfo>, ProviderError> {
        self.ask(Method::GET, self.url(&["accounts"])?, "accounts")
            .await
    }

    pub(crate) async fn sign_in(&self, account: Option<&str>) -> Result<String, ProviderError> {
        let url = match account {
            Some(a) => self.url(&["accounts", a, "login"])?,
            None => self.url(&["accounts"])?,
        };
        self.ask(Method::POST, url, "account").await
    }

    pub(crate) async fn remove(&self, account: &str) -> Result<(), ProviderError> {
        let url = self.url(&["accounts", account])?;
        self.ask::<Value>(Method::DELETE, url, "").await.map(|_| ())
    }

    pub(crate) async fn conversations(
        &self,
        account: &str,
        limit: usize,
    ) -> Result<Vec<Conversation>, ProviderError> {
        let mut url = self.url(&["accounts", account, "conversations"])?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        self.ask(Method::GET, url, "conversations").await
    }

    pub(crate) async fn messages(
        &self,
        account: &str,
        conversation: &str,
        limit: usize,
        before: Option<&str>,
    ) -> Result<Vec<ServiceMessage>, ProviderError> {
        let mut url = self.url(&[
            "accounts",
            account,
            "conversations",
            conversation,
            "messages",
        ])?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        if let Some(before) = before {
            url.query_pairs_mut().append_pair("before", before);
        }
        self.ask(Method::GET, url, "messages").await
    }

    /// Send once and return the message id. Never repeated here: a lost answer does not mean that
    /// LinkedIn did not get the message.
    pub(crate) async fn send(
        &self,
        account: &str,
        conversation: &str,
        text: &str,
    ) -> Result<String, ProviderError> {
        let url = self.url(&[
            "accounts",
            account,
            "conversations",
            conversation,
            "messages",
        ])?;
        let body = json!({ "text": text, "request_id": uuid::Uuid::new_v4().to_string() });
        let (status, value) = self
            .call(Method::POST, url, Some(body), SEND_TIMEOUT)
            .await
            .map_err(|e| {
                if e.is_connect() {
                    unreachable(e)
                } else {
                    ProviderError::Upstream(NOT_CONFIRMED.into())
                }
            })?;
        if value["status"] == "uncertain" {
            return Err(ProviderError::Upstream(NOT_CONFIRMED.into()));
        }
        if !status.is_success() {
            return Err(refused(status, &value["error"]));
        }
        value["message"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| ProviderError::Upstream(NOT_CONFIRMED.into()))
    }

    /// Wait for new messages after `cursor` (empty at first).
    pub(crate) async fn events(&self, cursor: &str) -> Result<Events, ProviderError> {
        let mut url = self.url(&["events"])?;
        url.query_pairs_mut()
            .append_pair("after", cursor)
            .append_pair("wait", &EVENTS_WAIT.to_string());
        self.ask(Method::GET, url, "").await
    }
}

fn unreachable(e: reqwest::Error) -> ProviderError {
    ProviderError::Upstream(if e.is_timeout() {
        "linkedin-automation did not answer in time".into()
    } else {
        "linkedin-automation is not running".into()
    })
}

fn refused(status: StatusCode, error: &Value) -> ProviderError {
    let message: String = error["message"]
        .as_str()
        .unwrap_or("linkedin-automation refused the request")
        .chars()
        .take(300)
        .collect();
    match status {
        StatusCode::NOT_FOUND => ProviderError::NotFound(message),
        // Our own token, not the caller's: never a 401 or 403 for the client.
        StatusCode::UNAUTHORIZED => {
            ProviderError::Upstream("linkedin-automation rejected the token".into())
        }
        s if s.is_client_error() => ProviderError::InvalidInput(message),
        _ => ProviderError::Upstream(message),
    }
}
