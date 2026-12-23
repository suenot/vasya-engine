//! Email (IMAP + SMTP) behind the provider-neutral `ChannelProvider` trait.
//!
//! A chat is one correspondent address. Account configs (with the password or
//! token) live in a [`ConfigStore`]; the server supplies an encrypted one.
//!
//! A mailbox is reached in one of three ways ([`MailAuth`]): IMAP and SMTP with
//! a password, the same with a Google sign-in, or through macOS Mail.app.

mod backend;
mod google;
mod mail_app;
pub use backend::ImapSmtpBackend;
pub use google::{GoogleOAuth, SignInState};
pub use mail_app::{MailAppAccount, MailAppBackend, ScriptRunner};

use async_trait::async_trait;
use std::{collections::HashSet, net::IpAddr};
use vasya_channel::{
    AccountId, Caller, Capabilities, ChannelProvider, Chat, ChatId, Message, MessageId, Outgoing,
    Page, ProviderError, ProviderId,
};

const LIMIT_TEXT: usize = 64 * 1024;

/// How the mailbox is opened. Accounts stored before this field existed have a password.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailAuth {
    /// `username` and `password` of the config.
    #[default]
    Password,
    /// Gmail over IMAP and SMTP with tokens from "Sign in with Google".
    Google { refresh_token: String },
    /// An account of macOS Mail.app by its id there; hosts and password stay empty.
    MailApp { account: String },
}
impl MailAuth {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Google { .. } => "google",
            Self::MailApp { .. } => "mail_app",
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct MailConfig {
    pub email: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub auth: MailAuth,
}
impl std::fmt::Debug for MailConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailConfig")
            .field("email", &self.email)
            .field("imap_host", &self.imap_host)
            .field("imap_port", &self.imap_port)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("auth", &self.auth.kind())
            .finish()
    }
}
#[derive(Clone, Debug)]
pub struct Envelope {
    pub mailbox: String,
    pub uid: u32,
    pub date: i64,
    pub from: String,
    pub from_name: Option<String>,
    pub to: Vec<String>,
    pub to_names: Vec<Option<String>>,
    pub subject: Option<String>,
}
#[derive(Clone, Debug)]
pub struct RawMail {
    pub bytes: Vec<u8>,
}
#[async_trait]
pub trait MailBackend: Send + Sync {
    async fn verify(&self, c: &MailConfig) -> Result<(), String>;
    async fn envelopes(&self, c: &MailConfig, limit: usize) -> Result<Vec<Envelope>, String>;
    async fn fetch(&self, c: &MailConfig, mailbox: &str, uid: u32) -> Result<RawMail, String>;
    /// Several letters by (mailbox, uid), in the same order; `None` for one that is gone.
    async fn fetch_many(
        &self,
        c: &MailConfig,
        letters: &[(String, u32)],
    ) -> Result<Vec<Option<RawMail>>, String> {
        let mut out = Vec::with_capacity(letters.len());
        for (mailbox, uid) in letters {
            out.push(Some(self.fetch(c, mailbox, *uid).await?));
        }
        Ok(out)
    }
    async fn send(&self, c: &MailConfig, to: &str, text: &str) -> Result<(), String>;
}
/// Where account configs are kept. The server implements it on top of
/// per-user encrypted files; tests use [`MemoryStore`].
pub trait ConfigStore: Send + Sync {
    fn save(&self, user: &str, id: &str, c: &MailConfig) -> Result<(), String>;
    fn load(&self, user: &str, id: &str) -> Result<Option<MailConfig>, String>;
    fn list(&self, user: &str) -> Result<Vec<AccountInfo>, String>;
    fn delete(&self, user: &str, id: &str) -> Result<bool, String>;
}

/// In-memory store (tests, ephemeral use).
#[derive(Default)]
pub struct MemoryStore(std::sync::Mutex<std::collections::HashMap<(String, String), MailConfig>>);
impl ConfigStore for MemoryStore {
    fn save(&self, user: &str, id: &str, c: &MailConfig) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .insert((user.into(), id.into()), c.clone());
        Ok(())
    }
    fn load(&self, user: &str, id: &str) -> Result<Option<MailConfig>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&(user.to_string(), id.to_string()))
            .cloned())
    }
    fn list(&self, user: &str) -> Result<Vec<AccountInfo>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|((u, _), _)| u == user)
            .map(|((_, id), c)| AccountInfo::new(id, c))
            .collect())
    }
    fn delete(&self, user: &str, id: &str) -> Result<bool, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .remove(&(user.to_string(), id.to_string()))
            .is_some())
    }
}

/// An account as shown to its owner (never the password or token).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct AccountInfo {
    pub account_id: String,
    pub email: String,
    /// "password", "google" or "mail_app".
    pub via: &'static str,
}
impl AccountInfo {
    pub fn new(id: &str, c: &MailConfig) -> Self {
        Self {
            account_id: id.into(),
            email: c.email.clone(),
            via: c.auth.kind(),
        }
    }
}

pub struct EmailProvider {
    backend: std::sync::Arc<dyn MailBackend>,
    store: std::sync::Arc<dyn ConfigStore>,
    mail_app: Option<MailAppBackend>,
    google: Option<std::sync::Arc<GoogleOAuth>>,
}

fn invalid(msg: &str) -> ProviderError {
    ProviderError::InvalidInput(msg.into())
}
fn store_err(_: String) -> ProviderError {
    ProviderError::Other("email account storage failed".into())
}

impl MailConfig {
    /// An account of macOS Mail.app.
    pub fn mail_app(email: &str, account: &str) -> Self {
        Self {
            email: email.into(),
            imap_host: String::new(),
            imap_port: 0,
            smtp_host: String::new(),
            smtp_port: 0,
            username: String::new(),
            password: String::new(),
            auth: MailAuth::MailApp {
                account: account.into(),
            },
        }
    }
    /// A Gmail account signed in with Google.
    pub fn google(email: &str, refresh_token: &str) -> Self {
        Self {
            email: email.into(),
            imap_host: "imap.gmail.com".into(),
            imap_port: 993,
            smtp_host: "smtp.gmail.com".into(),
            smtp_port: 465,
            username: email.into(),
            password: String::new(),
            auth: MailAuth::Google {
                refresh_token: refresh_token.into(),
            },
        }
    }
    /// Shape checks only (no network). Hosts are checked when connecting.
    pub fn validate(&self) -> Result<(), ProviderError> {
        let ok_text = |s: &str, max: usize| {
            !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
        };
        if !ok_text(&self.email, 254) || self.email.parse::<lettre::Address>().is_err() {
            return Err(invalid("invalid email address"));
        }
        match &self.auth {
            MailAuth::MailApp { account } => {
                return match ok_text(account, 128) {
                    true => Ok(()),
                    false => Err(invalid("invalid Mail account")),
                }
            }
            MailAuth::Google { refresh_token } if !ok_text(refresh_token, 4096) => {
                return Err(invalid("invalid Google token"));
            }
            MailAuth::Password if !ok_text(&self.password, 1024) => {
                return Err(invalid("invalid password"));
            }
            _ => {}
        }
        if !ok_text(&self.username, 254) {
            return Err(invalid("invalid username"));
        }
        for host in [&self.imap_host, &self.smtp_host] {
            if !ok_text(host, 253) || host.contains(['/', ' ', '@', ':']) {
                return Err(invalid("invalid mail server host"));
            }
        }
        if self.imap_port == 0 || self.smtp_port == 0 {
            return Err(invalid("invalid mail server port"));
        }
        Ok(())
    }
}

impl EmailProvider {
    pub fn new(
        backend: std::sync::Arc<dyn MailBackend>,
        store: std::sync::Arc<dyn ConfigStore>,
    ) -> Self {
        Self {
            backend,
            store,
            mail_app: None,
            google: None,
        }
    }
    /// Offer the accounts of Mail.app on this computer.
    pub fn with_mail_app(mut self, mail_app: Option<MailAppBackend>) -> Self {
        self.mail_app = mail_app;
        self
    }
    /// Offer "Sign in with Google". The backend needs the same client for its tokens.
    pub fn with_google(mut self, google: Option<std::sync::Arc<GoogleOAuth>>) -> Self {
        self.google = google;
        self
    }
    fn backend(&self, c: &MailConfig) -> Result<&dyn MailBackend, ProviderError> {
        match c.auth {
            MailAuth::MailApp { .. } => Ok(self.mail_app()?),
            _ => Ok(self.backend.as_ref()),
        }
    }
    /// Verify that the mailbox opens, then store the account. Adding a Google or Mail.app
    /// account again renews the stored one, so its chats keep their account id.
    pub async fn add(&self, user: &str, c: MailConfig) -> Result<AccountInfo, ProviderError> {
        c.validate()?;
        self.backend(&c)?
            .verify(&c)
            .await
            .map_err(ProviderError::InvalidInput)?;
        let known = self
            .accounts(user)?
            .into_iter()
            .find(|a| c.auth != MailAuth::Password && a.via == c.auth.kind() && a.email == c.email);
        let id = known.map_or_else(|| uuid::Uuid::new_v4().to_string(), |a| a.account_id);
        self.store.save(user, &id, &c).map_err(store_err)?;
        Ok(AccountInfo::new(&id, &c))
    }
    pub fn accounts(&self, user: &str) -> Result<Vec<AccountInfo>, ProviderError> {
        self.store.list(user).map_err(store_err)
    }

    pub fn has_mail_app(&self) -> bool {
        self.mail_app.is_some()
    }
    fn mail_app(&self) -> Result<&MailAppBackend, ProviderError> {
        self.mail_app.as_ref().ok_or_else(|| {
            ProviderError::Unsupported(
                "Mail.app accounts work only when Vasya runs on the Mac where Mail is set up"
                    .into(),
            )
        })
    }
    /// Accounts of Mail.app on this computer.
    pub async fn mail_app_accounts(&self) -> Result<Vec<MailAppAccount>, ProviderError> {
        self.mail_app()?
            .accounts()
            .await
            .map_err(ProviderError::Upstream)
    }
    /// Add an account of Mail.app by its id there.
    pub async fn add_mail_app(
        &self,
        user: &str,
        account: &str,
    ) -> Result<AccountInfo, ProviderError> {
        let all = self.mail_app_accounts().await?;
        let found = all.into_iter().find(|a| a.id == account);
        let found =
            found.ok_or_else(|| ProviderError::NotFound("no such account in Mail".into()))?;
        self.add(user, MailConfig::mail_app(&found.email, &found.id))
            .await
    }

    pub fn has_google(&self) -> bool {
        self.google.is_some()
    }
    fn google(&self) -> Result<&GoogleOAuth, ProviderError> {
        self.google.as_deref().ok_or_else(|| {
            ProviderError::Unsupported("Google sign-in is not set up on this server".into())
        })
    }
    /// Begin "Sign in with Google": the sign-in id and the page to open in a browser.
    pub fn google_start(
        &self,
        user: &str,
        redirect: &str,
    ) -> Result<(String, String), ProviderError> {
        self.google()?
            .start(user, redirect)
            .map_err(ProviderError::InvalidInput)
    }
    pub fn google_state(&self, user: &str, id: &str) -> Result<SignInState, ProviderError> {
        self.google()?
            .state(user, id)
            .ok_or_else(|| ProviderError::NotFound("this sign-in is over, start again".into()))
    }
    /// The browser came back from Google with a code or an error. Adds the account and returns
    /// what to show in the browser.
    pub async fn google_finish(
        &self,
        id: &str,
        answer: Result<&str, &str>,
    ) -> Result<SignInState, ProviderError> {
        let google = self.google()?;
        let callback = google.claim(id).ok_or_else(|| {
            ProviderError::NotFound("This sign-in is over. Start again in Vasya.".into())
        })?;
        let added = async {
            let code = answer.map_err(|e| match e {
                "access_denied" => "Access was not given.".to_string(),
                _ => "Google did not finish the sign-in.".to_string(),
            })?;
            let grant = google.exchange(code, &callback).await?;
            self.add(
                &callback.user,
                MailConfig::google(&grant.email, &grant.refresh_token),
            )
            .await
            .map_err(|e| match e {
                ProviderError::InvalidInput(m) => m,
                _ => "The account could not be saved.".into(),
            })
        }
        .await;
        let state = match added {
            Ok(a) => SignInState::Done {
                account_id: a.account_id,
                email: a.email,
            },
            Err(error) => SignInState::Failed { error },
        };
        google.settle(id, state.clone());
        Ok(state)
    }
    pub fn remove(&self, user: &str, id: &str) -> Result<(), ProviderError> {
        match self.store.delete(user, id).map_err(store_err)? {
            true => Ok(()),
            false => Err(ProviderError::NotFound("email account not found".into())),
        }
    }
    fn config(&self, caller: &Caller, id: &AccountId) -> Result<MailConfig, ProviderError> {
        self.store
            .load(&caller.user_id, &id.0)
            .map_err(store_err)?
            .ok_or_else(|| ProviderError::NotFound("email account not found".into()))
    }
}
#[async_trait]
impl ChannelProvider for EmailProvider {
    fn id(&self) -> ProviderId {
        "email".into()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::HISTORY | Capabilities::SEND | Capabilities::THREADS
    }
    async fn list_accounts(&self, c: &Caller) -> Result<Vec<AccountId>, ProviderError> {
        Ok(self
            .accounts(&c.user_id)?
            .into_iter()
            .map(|a| AccountId(a.account_id))
            .collect())
    }
    async fn list_chats(
        &self,
        caller: &Caller,
        acct: &AccountId,
        page: Page,
    ) -> Result<Vec<Chat>, ProviderError> {
        let cfg = self.config(caller, acct)?;
        let env = self
            .backend(&cfg)?
            .envelopes(&cfg, 500)
            .await
            .map_err(ProviderError::Upstream)?;
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for e in env {
            let (address, name) = counterpart(&cfg.email, &e);
            let id = address.to_lowercase();
            if seen.insert(id.clone()) {
                out.push(Chat {
                    id: ChatId(id.clone()),
                    title: name.filter(|s| !s.is_empty()).unwrap_or_else(|| id.clone()),
                    username: None,
                    phone: None,
                    unread: None,
                    last_message: None,
                });
            }
        }
        Ok(page_items(out, page, None))
    }
    async fn history(
        &self,
        caller: &Caller,
        acct: &AccountId,
        chat: &ChatId,
        page: Page,
    ) -> Result<Vec<Message>, ProviderError> {
        let cfg = self.config(caller, acct)?;
        let backend = self.backend(&cfg)?;
        let env = backend
            .envelopes(&cfg, 1000)
            .await
            .map_err(ProviderError::Upstream)?;
        let mut selected = env
            .into_iter()
            .filter(|e| counterpart(&cfg.email, e).0.eq_ignore_ascii_case(&chat.0))
            .collect::<Vec<_>>();
        selected.sort_by_key(|e| std::cmp::Reverse(e.date));
        let start = page
            .offset_id
            .as_deref()
            .and_then(|s| {
                selected
                    .iter()
                    .position(|e| format!("{}:{}", e.mailbox, e.uid) == s)
            })
            .map_or(0, |i| i + 1);
        let mut out = Vec::new();
        let shown: Vec<Envelope> = selected.into_iter().skip(start).take(page.limit).collect();
        let wanted: Vec<_> = shown.iter().map(|e| (e.mailbox.clone(), e.uid)).collect();
        let letters = backend
            .fetch_many(&cfg, &wanted)
            .await
            .map_err(ProviderError::Upstream)?;
        for (e, raw) in shown.into_iter().zip(letters) {
            let Some(raw) = raw else { continue };
            let text = extract_text(&raw.bytes);
            out.push(Message {
                id: MessageId(format!("{}:{}", e.mailbox, e.uid)),
                chat_id: chat.clone(),
                text,
                timestamp: e.date,
                sender: Some(
                    e.from_name
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| e.from.clone()),
                ),
                outgoing: e.from.eq_ignore_ascii_case(&cfg.email),
                media: None,
                sender_id: None,
            });
        }
        Ok(out)
    }
    async fn send(
        &self,
        caller: &Caller,
        acct: &AccountId,
        chat: &ChatId,
        outgoing: Outgoing,
    ) -> Result<Message, ProviderError> {
        let cfg = self.config(caller, acct)?;
        let Outgoing::Text { text } = outgoing;
        if chat.0.parse::<lettre::Address>().is_err() {
            return Err(invalid("chat id must be an email address"));
        }
        self.backend(&cfg)?
            .send(&cfg, &chat.0, &text)
            .await
            .map_err(ProviderError::Upstream)?;
        Ok(Message {
            id: MessageId(format!("Sent:{}", uuid::Uuid::new_v4())),
            chat_id: chat.clone(),
            text: Some(text),
            timestamp: chrono_now(),
            sender: Some(cfg.email.clone()),
            outgoing: true,
            media: None,
            sender_id: None,
        })
    }
}
fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn counterpart(email: &str, e: &Envelope) -> (String, Option<String>) {
    if e.from.eq_ignore_ascii_case(email) {
        for (i, to) in e.to.iter().enumerate() {
            if !to.eq_ignore_ascii_case(email) {
                return (to.clone(), e.to_names.get(i).cloned().flatten());
            }
        }
    }
    (e.from.clone(), e.from_name.clone())
}
fn page_items<T>(v: Vec<T>, p: Page, _unused: Option<()>) -> Vec<T> {
    v.into_iter()
        .skip(
            p.offset_id
                .as_ref()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0),
        )
        .take(p.limit)
        .collect()
}
pub fn extract_text(raw: &[u8]) -> Option<String> {
    let m = mail_parser::MessageParser::default().parse(raw)?;
    let mut value = m.body_text(0).map(|s| s.into_owned());
    if value.is_none() {
        value = m.body_html(0).map(|s| strip_html(&s));
    }
    value.map(|s| {
        if s.len() > LIMIT_TEXT {
            let mut n = LIMIT_TEXT;
            while !s.is_char_boundary(n) {
                n -= 1;
            }
            s[..n].to_owned()
        } else {
            s
        }
    })
}
fn strip_html(s: &str) -> String {
    let (mut out, mut tag) = (String::new(), false);
    for c in s.chars() {
        match c {
            '<' => tag = true,
            '>' => tag = false,
            _ if !tag => out.push(c),
            _ => {}
        }
    }
    out
}
pub fn address_is_forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_multicast()
                || a.is_unspecified()
                || a.octets()[0] == 0
        }
        IpAddr::V6(a) => {
            a.is_loopback()
                || a.is_unspecified()
                || a.is_multicast()
                || a.is_unique_local()
                || a.is_unicast_link_local()
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct FakeBackend(Vec<Envelope>);
    #[async_trait]
    impl MailBackend for FakeBackend {
        async fn verify(&self, _: &MailConfig) -> Result<(), String> {
            Ok(())
        }
        async fn envelopes(&self, _: &MailConfig, _: usize) -> Result<Vec<Envelope>, String> {
            Ok(self.0.clone())
        }
        async fn fetch(&self, _: &MailConfig, _: &str, _: u32) -> Result<RawMail, String> {
            Ok(RawMail {
                bytes: b"From: sender@example.com\r\nContent-Type: text/plain\r\n\r\nbody".to_vec(),
            })
        }
        async fn send(&self, _: &MailConfig, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
    }
    fn envelope(mailbox: &str, uid: u32, date: i64, from: &str, to: &str) -> Envelope {
        Envelope {
            mailbox: mailbox.into(),
            uid,
            date,
            from: from.into(),
            from_name: None,
            to: vec![to.into()],
            to_names: vec![None],
            subject: None,
        }
    }
    fn config() -> MailConfig {
        MailConfig {
            email: "me@example.com".into(),
            imap_host: "mail.example.com".into(),
            imap_port: 993,
            smtp_host: "mail.example.com".into(),
            smtp_port: 465,
            username: "me".into(),
            password: "secret".into(),
            auth: MailAuth::Password,
        }
    }

    #[tokio::test]
    async fn groups_chats_and_paginates_history_by_uid() {
        let backend = Arc::new(FakeBackend(vec![
            envelope("INBOX", 4, 40, "a@example.com", "me@example.com"),
            envelope("Sent", 9, 30, "me@example.com", "B@example.com"),
            envelope("INBOX", 2, 20, "a@example.com", "me@example.com"),
        ]));
        let provider = EmailProvider::new(backend, Arc::new(MemoryStore::default()));
        let acct_id = provider.add("u", config()).await.unwrap().account_id;
        let caller = Caller::new("u");
        let chats = provider
            .list_chats(
                &caller,
                &AccountId(acct_id.clone()),
                Page {
                    limit: 50,
                    offset_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            chats.iter().map(|c| c.id.0.as_str()).collect::<Vec<_>>(),
            ["a@example.com", "b@example.com"]
        );
        let history = provider
            .history(
                &caller,
                &AccountId(acct_id.clone()),
                &ChatId("a@example.com".into()),
                Page {
                    limit: 1,
                    offset_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(history[0].id.0, "INBOX:4");
        let next = provider
            .history(
                &caller,
                &AccountId(acct_id.clone()),
                &ChatId("a@example.com".into()),
                Page {
                    limit: 1,
                    offset_id: Some("INBOX:4".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(next[0].id.0, "INBOX:2");
    }
    #[test]
    fn extracts_plain_html_and_truncates() {
        assert_eq!(
            extract_text(b"Content-Type: text/plain\r\n\r\nhello").as_deref(),
            Some("hello")
        );
        assert_eq!(
            extract_text(b"Content-Type: text/html\r\n\r\n<p>hello</p>").as_deref(),
            Some("hello\n")
        );
        let raw = format!(
            "Content-Type: text/plain\r\n\r\n{}",
            "x".repeat(LIMIT_TEXT + 1)
        );
        assert_eq!(extract_text(raw.as_bytes()).unwrap().len(), LIMIT_TEXT);
    }
    #[test]
    fn rejects_local_ip_ranges_and_redacts_password_debug() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.1.1",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(address_is_forbidden(ip.parse().unwrap()), "{ip}");
        }
        assert!(!format!("{:?}", config()).contains("secret"));
    }

    #[tokio::test]
    async fn accounts_are_isolated_per_user_and_never_expose_password() {
        let provider = EmailProvider::new(
            Arc::new(FakeBackend(vec![])),
            Arc::new(MemoryStore::default()),
        );
        let id = provider.add("alice", config()).await.unwrap().account_id;
        assert!(provider.accounts("bob").unwrap().is_empty());
        assert!(provider.remove("bob", &id).is_err());
        let page = Page {
            limit: 10,
            offset_id: None,
        };
        let err = provider
            .list_chats(&Caller::new("bob"), &AccountId(id.clone()), page)
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::NotFound(_)));
        let listed = serde_json::to_string(&provider.accounts("alice").unwrap()).unwrap();
        assert!(!listed.contains("secret") && listed.contains("me@example.com"));
        provider.remove("alice", &id).unwrap();
        assert!(provider.accounts("alice").unwrap().is_empty());
    }

    #[test]
    fn validates_config_shape() {
        assert!(config().validate().is_ok());
        let bad = |f: fn(&mut MailConfig)| {
            let mut c = config();
            f(&mut c);
            c.validate().is_err()
        };
        assert!(bad(|c| c.email = "nope".into()));
        assert!(bad(|c| c.imap_port = 0));
        assert!(bad(|c| c.smtp_host = "a b".into()));
        assert!(bad(|c| c.imap_host = "host/path".into()));
        assert!(bad(|c| c.password = String::new()));
        assert!(bad(|c| c.username = "x\ny".into()));
    }

    #[tokio::test]
    async fn send_rejects_non_address_chat() {
        let provider = EmailProvider::new(
            Arc::new(FakeBackend(vec![])),
            Arc::new(MemoryStore::default()),
        );
        let id = provider.add("u", config()).await.unwrap().account_id;
        let err = provider
            .send(
                &Caller::new("u"),
                &AccountId(id),
                &ChatId("not an address".into()),
                Outgoing::Text { text: "hi".into() },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::InvalidInput(_)));
    }

    #[test]
    fn accounts_stored_before_auth_kinds_still_load() {
        let mut old = serde_json::to_value(config()).unwrap();
        old.as_object_mut().unwrap().remove("auth");
        let c: MailConfig = serde_json::from_value(old).unwrap();
        assert!(c.auth == MailAuth::Password);
        assert!(MailConfig::mail_app("me@example.com", "A1")
            .validate()
            .is_ok());
        assert!(MailConfig::google("me@example.com", "").validate().is_err());
        let shown = format!("{:?}", MailConfig::google("me@example.com", "r-token"));
        assert!(!shown.contains("r-token"));
    }

    /// Google's token endpoint: gives tokens for code "good" and refresh token "refresh-1".
    async fn fake_google(scope: &'static str) -> (Arc<GoogleOAuth>, Arc<std::sync::Mutex<u32>>) {
        use axum::{extract::Form, http::StatusCode, routing::post, Json, Router};
        use base64::Engine;
        let refreshes = Arc::new(std::sync::Mutex::new(0));
        let count = refreshes.clone();
        let app = Router::new().route(
            "/token",
            post(move |Form(f): Form<std::collections::HashMap<String, String>>| async move {
                assert_eq!(f["client_id"], "id");
                assert_eq!(f["client_secret"], "client-secret");
                let id = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(br#"{"email":"Me@Gmail.com"}"#);
                if f["grant_type"] == "authorization_code" && f["code"] == "good" {
                    assert_eq!(f["code_verifier"].len(), 64);
                    return (StatusCode::OK, Json(serde_json::json!({
                        "access_token": "access-1", "expires_in": 30, "refresh_token": "refresh-1",
                        "id_token": format!("h.{id}.s"), "scope": scope,
                    })));
                }
                if f["grant_type"] == "refresh_token" && f["refresh_token"] == "refresh-1" {
                    *count.lock().unwrap() += 1;
                    return (StatusCode::OK, Json(serde_json::json!({
                        "access_token": "access-2", "expires_in": 3600,
                    })));
                }
                (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": "invalid_grant" })))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let google = GoogleOAuth::with_token_url("id", "client-secret", &url).unwrap();
        (Arc::new(google), refreshes)
    }
    fn with_google(google: Arc<GoogleOAuth>) -> EmailProvider {
        EmailProvider::new(
            Arc::new(FakeBackend(vec![])),
            Arc::new(MemoryStore::default()),
        )
        .with_google(Some(google))
    }
    const MAIL: &str = "openid https://mail.google.com/ email";
    const REDIRECT: &str = "http://127.0.0.1:8787/api/v1/email/google/callback";

    #[tokio::test]
    async fn google_sign_in_adds_one_account_and_works_once() {
        let (google, _) = fake_google(MAIL).await;
        let provider = with_google(google);
        let (id, url) = provider.google_start("u", REDIRECT).unwrap();
        assert!(url.starts_with("https://accounts.google.com/"));
        assert!(url.contains(&format!("state={id}")) && url.contains("code_challenge_method=S256"));
        assert!(!url.contains("client-secret"));
        assert_eq!(
            provider.google_state("u", &id).unwrap(),
            SignInState::Waiting
        );
        assert!(provider.google_state("other", &id).is_err());

        let done = provider.google_finish(&id, Ok("good")).await.unwrap();
        let SignInState::Done { account_id, email } = &done else {
            panic!("{done:?}");
        };
        assert_eq!(email, "me@gmail.com");
        assert_eq!(provider.google_state("u", &id).unwrap(), done);
        assert!(
            provider.google_finish(&id, Ok("good")).await.is_err(),
            "used twice"
        );

        // Signing in again renews the same account.
        let (id, _) = provider.google_start("u", REDIRECT).unwrap();
        provider.google_finish(&id, Ok("good")).await.unwrap();
        let accounts = provider.accounts("u").unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(
            (&accounts[0].account_id, accounts[0].via),
            (account_id, "google")
        );
        assert!(!serde_json::to_string(&accounts)
            .unwrap()
            .contains("refresh-1"));
    }

    #[tokio::test]
    async fn google_sign_in_fails_without_mail_access_or_consent() {
        let (google, _) = fake_google("openid email").await;
        let provider = with_google(google);
        for answer in [Ok("good"), Ok("bad"), Err("access_denied")] {
            let (id, _) = provider.google_start("u", REDIRECT).unwrap();
            let state = provider.google_finish(&id, answer).await.unwrap();
            assert!(matches!(state, SignInState::Failed { .. }), "{answer:?}");
        }
        assert!(provider.google_finish("unknown", Ok("good")).await.is_err());
        assert!(provider.accounts("u").unwrap().is_empty());
    }

    #[tokio::test]
    async fn access_tokens_are_reused_until_they_expire() {
        let (google, refreshes) = fake_google(MAIL).await;
        assert_eq!(google.access_token("refresh-1").await.unwrap(), "access-2");
        assert_eq!(google.access_token("refresh-1").await.unwrap(), "access-2");
        assert_eq!(*refreshes.lock().unwrap(), 1);
        let ended = google.access_token("revoked").await.unwrap_err();
        assert!(ended.contains("Sign in with Google again"));
    }

    #[tokio::test]
    async fn sources_that_are_off_say_so() {
        let provider = EmailProvider::new(
            Arc::new(FakeBackend(vec![])),
            Arc::new(MemoryStore::default()),
        );
        assert!(!provider.has_mail_app() && !provider.has_google());
        let unsupported = |e| matches!(e, ProviderError::Unsupported(_));
        assert!(unsupported(provider.mail_app_accounts().await.unwrap_err()));
        assert!(unsupported(
            provider.google_start("u", REDIRECT).unwrap_err()
        ));
        let c = MailConfig::mail_app("me@example.com", "A1");
        assert!(unsupported(provider.add("u", c).await.unwrap_err()));
    }
}
