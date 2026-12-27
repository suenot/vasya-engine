//! Messages of social networks behind the provider-neutral `ChannelProvider` trait.
//!
//! These networks have no messaging API for personal accounts, so the work is done by a separate
//! program for each network ([linkedin-automation](https://github.com/suenot/linkedin-automation),
//! [x-automation](https://github.com/suenot/x-automation),
//! [instagram-automation](https://github.com/suenot/instagram-automation),
//! [pinterest-automation](https://github.com/suenot/pinterest-automation),
//! [tiktok-automation](https://github.com/suenot/tiktok-automation),
//! [threads-automation](https://github.com/suenot/threads-automation),
//! [facebook-automation](https://github.com/suenot/facebook-automation),
//! [youtube-automation](https://github.com/suenot/youtube-automation)) that keeps a signed-in
//! browser and serves a small HTTP API on loopback. All of them serve the same API, and this crate is its
//! client: one [`AutomationProvider`] for each configured service.
//!
//! A service holds the accounts of one person and knows no users, so these providers must only be
//! registered on a server with a single owner (vasya-server does that in embedded mode).
//! Automation breaks the terms of these networks and an account can be restricted: the operator
//! starts a service on purpose.

pub mod service;

use async_trait::async_trait;
pub use reqwest::Body;
use serde_json::Value;
use service::{HttpService, ServiceMessage};
use std::{
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use vasya_channel::{
    AccountId, Caller, Capabilities, ChannelEvent, ChannelProvider, Chat, ChatId, MediaRef,
    Message, MessageId, Outgoing, Page, ProviderError, ProviderId,
};

pub use service::AccountInfo;

/// A network whose messages come from its own `<id>-automation` program.
#[derive(Debug, PartialEq, Eq)]
pub struct Network {
    /// The provider id, also a segment of the API paths and the prefix of its events.
    pub id: &'static str,
    /// The name people know.
    pub title: &'static str,
    /// What is sent there is published for everyone, like a reply to a comment.
    pub public: bool,
}

impl Network {
    /// The name of the program, for messages to the operator.
    pub fn program(&self) -> String {
        format!("{}-automation", self.id)
    }

    /// The variable that configures the service: `setting("URL")` is `VASYA_X_URL` for X.
    pub fn setting(&self, name: &str) -> String {
        format!("VASYA_{}_{name}", self.id.to_uppercase())
    }
}

/// Every network this crate can serve. A new package that speaks the same API needs one row here.
pub static NETWORKS: &[Network] = &[
    Network {
        id: "linkedin",
        title: "LinkedIn",
        public: false,
    },
    Network {
        id: "x",
        title: "X",
        public: false,
    },
    Network {
        id: "instagram",
        title: "Instagram",
        public: false,
    },
    Network {
        id: "pinterest",
        title: "Pinterest",
        public: false,
    },
    Network {
        id: "tiktok",
        title: "TikTok",
        public: false,
    },
    Network {
        id: "threads",
        title: "Threads",
        public: false,
    },
    Network {
        id: "facebook",
        title: "Facebook",
        public: false,
    },
    // Comments under the owner's videos: a comment with its replies is one chat.
    Network {
        id: "youtube",
        title: "YouTube",
        public: true,
    },
];

pub fn network(id: &str) -> Option<&'static Network> {
    NETWORKS.iter().find(|n| n.id == id)
}

/// Most conversations or messages the service gives in one answer.
const MAX_PAGE: usize = 100;
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

pub type Notifier = Arc<dyn Fn(ChannelEvent) + Send + Sync>;

pub struct AutomationProvider {
    service: HttpService,
    notifier: Arc<RwLock<Option<Notifier>>>,
    events: Mutex<Option<tokio::task::AbortHandle>>,
}

impl AutomationProvider {
    pub fn new(service: HttpService) -> Self {
        Self {
            service,
            notifier: Arc::default(),
            events: Mutex::default(),
        }
    }

    pub fn network(&self) -> &'static Network {
        self.service.network()
    }

    /// Called for each live message (the server turns it into an SSE event).
    pub fn set_notifier(&self, n: Notifier) {
        *self.notifier.write().unwrap() = Some(n);
    }

    /// Start listening for new messages. Call once after the runtime is up; a second call does nothing.
    pub fn start(&self) {
        let mut events = self.events.lock().unwrap();
        if events.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let (service, notifier) = (self.service.clone(), self.notifier.clone());
        *events = Some(tokio::spawn(listen(service, notifier)).abort_handle());
    }

    pub async fn accounts(&self) -> Result<Vec<AccountInfo>, ProviderError> {
        self.service.accounts().await
    }

    /// Open a sign-in window on the computer where the service runs: for a new account, or to
    /// sign in again to a known one. Returns the account id at once; its status tells the rest.
    pub async fn sign_in(&self, account: Option<&str>) -> Result<String, ProviderError> {
        self.service.sign_in(account).await
    }

    /// Forget the account: the service closes its browser and deletes its session.
    pub async fn remove(&self, account: &str) -> Result<(), ProviderError> {
        self.service.remove(account).await
    }

    /// What can be published in this network (kinds of posts, limits, audiences), or null.
    pub async fn publishing(&self) -> Result<Value, ProviderError> {
        self.service.publishing().await
    }

    /// Publish a post: `body` is the multipart form of the service, passed on as it comes, and
    /// carries its own request id. Answers before the post is out; `post` tells the rest.
    pub async fn publish(
        &self,
        account: &str,
        content_type: &str,
        body: Body,
    ) -> Result<Value, ProviderError> {
        self.service.publish(account, content_type, body).await
    }

    /// Newest posts published here, with their states.
    pub async fn posts(&self, account: &str, limit: usize) -> Result<Vec<Value>, ProviderError> {
        self.service.posts(account, limit).await
    }

    pub async fn post(&self, account: &str, request: &str) -> Result<Value, ProviderError> {
        self.service.post(account, request).await
    }
}

async fn listen(service: HttpService, notifier: Arc<RwLock<Option<Notifier>>>) {
    let (mut cursor, mut pause) = (String::new(), RETRY_FIRST);
    loop {
        match service.events(&cursor).await {
            Ok(batch) => {
                pause = RETRY_FIRST;
                cursor = batch.cursor;
                let notify = notifier.read().unwrap().clone();
                for event in batch.events {
                    let message = to_message(event.message, &event.conversation);
                    if let Some(notify) = &notify {
                        notify(ChannelEvent {
                            account_id: AccountId(event.account),
                            chat_id: Some(ChatId(event.conversation)),
                            kind: "new-message".into(),
                            payload: serde_json::to_value(&message).unwrap_or_default(),
                        });
                    }
                }
            }
            Err(e) => {
                tracing::debug!(network = service.network().id, error = %e, "events unavailable");
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(RETRY_MAX);
            }
        }
    }
}

/// Service ids start with the time in milliseconds: "<ms>.<the network's id>".
fn seconds(id: &str) -> i64 {
    id.split('.')
        .next()
        .and_then(|ms| ms.parse::<i64>().ok())
        .unwrap_or(0)
        / 1000
}

/// `created_at` tells the time as well as the network does; an id may begin with a number that only
/// keeps the order.
fn written(m: &ServiceMessage) -> i64 {
    m.created_at
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map_or_else(|| seconds(&m.id), |t| t.timestamp())
}

fn to_message(m: ServiceMessage, chat: &str) -> Message {
    let timestamp = written(&m);
    let text = match (m.subject, m.text) {
        (Some(s), t) if !s.is_empty() && !t.is_empty() => format!("{s}\n\n{t}"),
        (Some(s), t) if t.is_empty() => s,
        (_, t) => t,
    };
    Message {
        timestamp,
        id: MessageId(m.id),
        chat_id: ChatId(chat.to_string()),
        text: (!text.is_empty()).then_some(text),
        sender: Some(m.sender.name),
        outgoing: m.outgoing,
        // "forwarded" says how the message came, not what is attached to it.
        media: m
            .attachments
            .into_iter()
            .find(|a| a.kind != "forwarded")
            .map(|a| MediaRef {
                kind: match a.kind.as_str() {
                    "image" | "video" | "audio" => a.kind,
                    "gif" => "image".into(),
                    "file" => "document".into(),
                    _ => "other".into(),
                },
                mime: None,
                name: a.name,
                size: None,
            }),
        sender_id: Some(m.sender.id),
    }
}

#[async_trait]
impl ChannelProvider for AutomationProvider {
    fn id(&self) -> ProviderId {
        self.network().id.into()
    }
    fn capabilities(&self) -> Capabilities {
        let own = Capabilities::HISTORY | Capabilities::SEND | Capabilities::LIVE_UPDATES;
        if self.network().public {
            own | Capabilities::PUBLIC
        } else {
            own
        }
    }
    async fn list_accounts(&self, _: &Caller) -> Result<Vec<AccountId>, ProviderError> {
        Ok(self
            .accounts()
            .await?
            .into_iter()
            .filter(|a| a.signed_in_once())
            .map(|a| AccountId(a.account_id))
            .collect())
    }
    async fn list_chats(
        &self,
        _: &Caller,
        acct: &AccountId,
        page: Page,
    ) -> Result<Vec<Chat>, ProviderError> {
        // The service gives the newest conversations only, so there is no second page.
        if page.offset_id.is_some() {
            return Ok(vec![]);
        }
        let list = self
            .service
            .conversations(&acct.0, page.limit.clamp(1, MAX_PAGE))
            .await?;
        Ok(list
            .into_iter()
            .map(|c| Chat {
                title: c.title,
                username: match c.participants.as_slice() {
                    [one] if !c.group && !one.handle.is_empty() => Some(one.handle.clone()),
                    _ => None,
                },
                phone: None,
                unread: Some(c.unread),
                last_message: c.last_message.map(|m| to_message(m, &c.id)),
                id: ChatId(c.id),
            })
            .collect())
    }
    async fn history(
        &self,
        _: &Caller,
        acct: &AccountId,
        chat: &ChatId,
        page: Page,
    ) -> Result<Vec<Message>, ProviderError> {
        let list = self
            .service
            .messages(
                &acct.0,
                &chat.0,
                page.limit.clamp(1, MAX_PAGE),
                page.offset_id.as_deref(),
            )
            .await?;
        Ok(list.into_iter().map(|m| to_message(m, &chat.0)).collect())
    }
    async fn send(
        &self,
        _: &Caller,
        acct: &AccountId,
        chat: &ChatId,
        outgoing: Outgoing,
    ) -> Result<Message, ProviderError> {
        let Outgoing::Text { text } = outgoing;
        if text.trim().is_empty() {
            return Err(ProviderError::InvalidInput("empty message".into()));
        }
        let id = self.service.send(&acct.0, &chat.0, &text).await?;
        Ok(Message {
            timestamp: seconds(&id),
            id: MessageId(id),
            chat_id: chat.clone(),
            text: Some(text),
            sender: None,
            outgoing: true,
            media: None,
            sender_id: None,
        })
    }
    async fn shutdown(&self) -> Result<(), ProviderError> {
        if let Some(h) = self.events.lock().unwrap().take() {
            h.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
