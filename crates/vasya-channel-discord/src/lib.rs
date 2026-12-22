//! Discord (bot accounts) behind the provider-neutral `ChannelProvider` trait.
//!
//! A chat is one Discord channel (a server text channel or a DM with the bot). An account is a
//! bot token, verified against Discord and kept in a [`ConfigStore`] (the server supplies an
//! encrypted one). Each account keeps one gateway connection for live messages, which also feed
//! the "needs a reply" list.

pub mod api;
pub mod gateway;
pub mod inbox;

use api::{ChannelInfo, DiscordApi};
use async_trait::async_trait;
use gateway::{Gateway, GatewayEvent, Sink};
use inbox::{Inbox, Msg, NeedsReply};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use vasya_channel::{
    AccountId, Caller, Capabilities, ChannelEvent, ChannelProvider, Chat, ChatId, Message,
    MessageId, Outgoing, Page, ProviderError, ProviderId,
};

const MAX_TEXT: usize = 2000;
const CHANNEL_CACHE: Duration = Duration::from_secs(60);

/// Needed once: twilight's TLS (rustls) needs a process-wide crypto provider.
pub(crate) fn ensure_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct DiscordConfig {
    pub token: String,
    pub bot_id: u64,
    pub bot_name: String,
    /// Channels where an unanswered question (a message ending in "?") counts as needing a reply.
    #[serde(default)]
    pub watch: Vec<String>,
}
impl std::fmt::Debug for DiscordConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordConfig")
            .field("bot_name", &self.bot_name)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Where bot configs are kept. The server implements it on top of per-user encrypted files.
pub trait ConfigStore: Send + Sync {
    fn save(&self, user: &str, id: &str, c: &DiscordConfig) -> Result<(), String>;
    fn load(&self, user: &str, id: &str) -> Result<Option<DiscordConfig>, String>;
    fn list(&self, user: &str) -> Result<Vec<(String, DiscordConfig)>, String>;
    fn delete(&self, user: &str, id: &str) -> Result<bool, String>;
    /// Every user that has at least one account, so gateways start without a client.
    fn users(&self) -> Result<Vec<String>, String>;
}

/// In-memory store (tests, ephemeral use).
#[derive(Default)]
pub struct MemoryStore(Mutex<HashMap<(String, String), DiscordConfig>>);
impl ConfigStore for MemoryStore {
    fn save(&self, user: &str, id: &str, c: &DiscordConfig) -> Result<(), String> {
        self.0.lock().unwrap().insert((user.into(), id.into()), c.clone());
        Ok(())
    }
    fn load(&self, user: &str, id: &str) -> Result<Option<DiscordConfig>, String> {
        Ok(self.0.lock().unwrap().get(&(user.to_string(), id.to_string())).cloned())
    }
    fn list(&self, user: &str) -> Result<Vec<(String, DiscordConfig)>, String> {
        let mut v: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|((u, _), _)| u == user)
            .map(|((_, id), c)| (id.clone(), c.clone()))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(v)
    }
    fn delete(&self, user: &str, id: &str) -> Result<bool, String> {
        Ok(self.0.lock().unwrap().remove(&(user.to_string(), id.to_string())).is_some())
    }
    fn users(&self) -> Result<Vec<String>, String> {
        let mut v: Vec<_> = self.0.lock().unwrap().keys().map(|(u, _)| u.clone()).collect();
        v.sort();
        v.dedup();
        Ok(v)
    }
}

/// An account as shown to its owner (never the token).
#[derive(Clone, Debug, serde::Serialize)]
pub struct AccountInfo {
    pub account_id: String,
    pub bot_id: String,
    pub bot_name: String,
    /// Gateway state: "connecting", "ready", "closed 4014" (message content intent is off in the
    /// developer portal), "closed 4004" (token rejected), "error" or "off".
    pub gateway: String,
    pub watch: Vec<String>,
}

pub type Notifier = Arc<dyn Fn(ChannelEvent) + Send + Sync>;

#[derive(Default)]
struct State {
    inboxes: Mutex<HashMap<String, Inbox>>,
    gateways: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    status: Mutex<HashMap<String, String>>,
    channels: Mutex<HashMap<String, (Instant, Vec<ChannelInfo>)>>,
    notifier: RwLock<Option<Notifier>>,
}

pub struct DiscordProvider {
    api: Arc<dyn DiscordApi>,
    store: Arc<dyn ConfigStore>,
    gateway: Arc<dyn Gateway>,
    state: Arc<State>,
}

fn invalid(msg: &str) -> ProviderError {
    ProviderError::InvalidInput(msg.into())
}
fn store_err(_: String) -> ProviderError {
    ProviderError::Other("discord account storage failed".into())
}
fn parse_snowflake(s: &str, what: &str) -> Result<u64, ProviderError> {
    s.parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid(&format!("invalid {what} id")))
}

fn to_message(m: &Msg, me: u64) -> Message {
    Message {
        id: MessageId(m.id.to_string()),
        chat_id: ChatId(m.channel.to_string()),
        text: (!m.text.is_empty()).then(|| m.text.clone()),
        timestamp: m.ts,
        sender: Some(m.author.clone()),
        outgoing: m.author_id == me,
        media: None,
        sender_id: Some(m.author_id.to_string()),
    }
}

impl DiscordProvider {
    pub fn new(
        api: Arc<dyn DiscordApi>,
        store: Arc<dyn ConfigStore>,
        gateway: Arc<dyn Gateway>,
    ) -> Self {
        Self {
            api,
            store,
            gateway,
            state: Arc::new(State::default()),
        }
    }

    /// Called for each live message (the server turns it into an SSE event).
    pub fn set_notifier(&self, n: Notifier) {
        *self.state.notifier.write().unwrap() = Some(n);
    }

    /// Start the gateway of every stored account. Call once after the runtime is up.
    pub fn start_all(&self) {
        for user in self.store.users().unwrap_or_default() {
            for (id, cfg) in self.store.list(&user).unwrap_or_default() {
                self.start_gateway(&id, &cfg);
            }
        }
    }

    fn start_gateway(&self, acc: &str, cfg: &DiscordConfig) {
        let mut running = self.state.gateways.lock().unwrap();
        if running.get(acc).is_some_and(|h| !h.is_finished()) {
            return;
        }
        let state = self.state.clone();
        let acc_id = acc.to_string();
        let me = cfg.bot_id;
        let sink: Sink = Arc::new(move |ev| match ev {
            GatewayEvent::Status(s) => {
                state.status.lock().unwrap().insert(acc_id.clone(), s);
            }
            GatewayEvent::Message(m) => ingest(&state, &acc_id, me, m),
        });
        running.insert(acc.to_string(), self.gateway.start(cfg.token.clone(), sink));
    }

    fn stop_gateway(&self, acc: &str) {
        if let Some(h) = self.state.gateways.lock().unwrap().remove(acc) {
            h.abort();
        }
        self.state.status.lock().unwrap().remove(acc);
        self.state.inboxes.lock().unwrap().remove(acc);
        self.state.channels.lock().unwrap().remove(acc);
    }

    fn info(&self, id: &str, c: &DiscordConfig) -> AccountInfo {
        let gateway = self
            .state
            .status
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_else(|| "off".into());
        AccountInfo {
            account_id: id.to_string(),
            bot_id: c.bot_id.to_string(),
            bot_name: c.bot_name.clone(),
            gateway,
            watch: c.watch.clone(),
        }
    }

    /// Verify the token against Discord, store the account and open its gateway.
    pub async fn add(&self, user: &str, token: String) -> Result<AccountInfo, ProviderError> {
        let token = token.trim().to_string();
        if token.is_empty()
            || token.len() > 200
            || token.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid("invalid bot token"));
        }
        let me = self.api.me(&token).await.map_err(ProviderError::InvalidInput)?;
        if self
            .store
            .list(user)
            .map_err(store_err)?
            .iter()
            .any(|(_, c)| c.bot_id == me.id)
        {
            return Err(invalid("this bot is already connected"));
        }
        let cfg = DiscordConfig {
            token,
            bot_id: me.id,
            bot_name: me.name,
            watch: vec![],
        };
        let id = uuid::Uuid::new_v4().to_string();
        self.store.save(user, &id, &cfg).map_err(store_err)?;
        self.start_gateway(&id, &cfg);
        Ok(self.info(&id, &cfg))
    }

    pub fn accounts(&self, user: &str) -> Result<Vec<AccountInfo>, ProviderError> {
        Ok(self
            .store
            .list(user)
            .map_err(store_err)?
            .iter()
            .map(|(id, c)| self.info(id, c))
            .collect())
    }

    pub fn remove(&self, user: &str, id: &str) -> Result<(), ProviderError> {
        match self.store.delete(user, id).map_err(store_err)? {
            true => {
                self.stop_gateway(id);
                Ok(())
            }
            false => Err(ProviderError::NotFound("discord account not found".into())),
        }
    }

    /// Choose the channels where unanswered questions count as needing a reply.
    pub fn set_watch(
        &self,
        user: &str,
        id: &str,
        watch: Vec<String>,
    ) -> Result<AccountInfo, ProviderError> {
        let mut cfg = self.config(user, id)?;
        let mut seen = HashSet::new();
        let mut clean = Vec::new();
        for w in watch.into_iter().take(500) {
            parse_snowflake(&w, "channel")?;
            if seen.insert(w.clone()) {
                clean.push(w);
            }
        }
        cfg.watch = clean;
        self.store.save(user, id, &cfg).map_err(store_err)?;
        Ok(self.info(id, &cfg))
    }

    /// Messages that still wait for an answer from the bot, newest first.
    pub fn needs_reply(
        &self,
        user: &str,
        id: &str,
        limit: usize,
    ) -> Result<Vec<NeedsReply>, ProviderError> {
        let cfg = self.config(user, id)?;
        let watch: HashSet<u64> = cfg.watch.iter().filter_map(|w| w.parse().ok()).collect();
        let inboxes = self.state.inboxes.lock().unwrap();
        Ok(inboxes
            .get(id)
            .map(|i| i.needs_reply(&watch, limit.clamp(1, 200)))
            .unwrap_or_default())
    }

    fn config(&self, user: &str, id: &str) -> Result<DiscordConfig, ProviderError> {
        let cfg = self
            .store
            .load(user, id)
            .map_err(store_err)?
            .ok_or_else(|| ProviderError::NotFound("discord account not found".into()))?;
        // An account added before this process started still needs its gateway.
        self.start_gateway(id, &cfg);
        Ok(cfg)
    }

    async fn guild_channels(&self, id: &str, token: &str) -> Result<Vec<ChannelInfo>, ProviderError> {
        if let Some((at, list)) = self.state.channels.lock().unwrap().get(id) {
            if at.elapsed() < CHANNEL_CACHE {
                return Ok(list.clone());
            }
        }
        let list = self.api.channels(token).await.map_err(ProviderError::Other)?;
        self.state
            .channels
            .lock()
            .unwrap()
            .insert(id.to_string(), (Instant::now(), list.clone()));
        Ok(list)
    }
}

fn ingest(state: &State, acc: &str, me: u64, m: Msg) {
    state
        .inboxes
        .lock()
        .unwrap()
        .entry(acc.to_string())
        .or_insert_with(|| Inbox::new(me))
        .push(m.clone());
    let notifier = state.notifier.read().unwrap().clone();
    if let Some(n) = notifier {
        let msg = to_message(&m, me);
        n(ChannelEvent {
            account_id: AccountId(acc.to_string()),
            chat_id: Some(ChatId(m.channel.to_string())),
            kind: "new-message".into(),
            payload: serde_json::to_value(&msg).unwrap_or_default(),
        });
    }
}

#[async_trait]
impl ChannelProvider for DiscordProvider {
    fn id(&self) -> ProviderId {
        "discord".into()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::HISTORY | Capabilities::SEND | Capabilities::LIVE_UPDATES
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
        let cfg = self.config(&caller.user_id, &acct.0)?;
        let mut chats: Vec<Chat> = self
            .guild_channels(&acct.0, &cfg.token)
            .await?
            .into_iter()
            .map(|c| Chat {
                id: ChatId(c.id.to_string()),
                title: format!("{} · #{}", c.guild_name, c.name),
                username: None,
                phone: None,
                unread: None,
                last_message: None,
            })
            .collect();
        // Direct messages with the bot are not listed by Discord: the ones seen live are added.
        let mut dms: HashMap<u64, String> = HashMap::new();
        if let Some(inbox) = self.state.inboxes.lock().unwrap().get(&acct.0) {
            for m in inbox.recent() {
                if m.guild.is_none() && m.author_id != cfg.bot_id {
                    dms.insert(m.channel, m.author.clone());
                }
            }
        }
        let mut dms: Vec<_> = dms.into_iter().collect();
        dms.sort();
        for (channel, name) in dms {
            chats.push(Chat {
                id: ChatId(channel.to_string()),
                title: name,
                username: None,
                phone: None,
                unread: None,
                last_message: None,
            });
        }
        if let Some(after) = &page.offset_id {
            if let Some(pos) = chats.iter().position(|c| &c.id.0 == after) {
                chats.drain(..=pos);
            }
        }
        chats.truncate(page.limit.clamp(1, 500));
        Ok(chats)
    }
    async fn history(
        &self,
        caller: &Caller,
        acct: &AccountId,
        chat: &ChatId,
        page: Page,
    ) -> Result<Vec<Message>, ProviderError> {
        let cfg = self.config(&caller.user_id, &acct.0)?;
        let channel = parse_snowflake(&chat.0, "chat")?;
        let before = page
            .offset_id
            .as_deref()
            .map(|b| parse_snowflake(b, "message"))
            .transpose()?;
        let limit = page.limit.clamp(1, 100) as u16;
        let list = self
            .api
            .messages(&cfg.token, channel, before, limit)
            .await
            .map_err(ProviderError::Other)?;
        Ok(list.iter().map(|m| to_message(m, cfg.bot_id)).collect())
    }
    async fn send(
        &self,
        caller: &Caller,
        acct: &AccountId,
        chat: &ChatId,
        outgoing: Outgoing,
    ) -> Result<Message, ProviderError> {
        let cfg = self.config(&caller.user_id, &acct.0)?;
        let channel = parse_snowflake(&chat.0, "chat")?;
        let Outgoing::Text { text } = outgoing;
        if text.trim().is_empty() {
            return Err(invalid("empty message"));
        }
        if text.chars().count() > MAX_TEXT {
            return Err(invalid("a Discord message holds at most 2000 characters"));
        }
        let sent = self
            .api
            .post(&cfg.token, channel, &text, None)
            .await
            .map_err(ProviderError::Other)?;
        // Our own post answers the channel at once; the gateway echo is deduplicated by id.
        ingest_quiet(&self.state, &acct.0, cfg.bot_id, sent.clone());
        Ok(to_message(&sent, cfg.bot_id))
    }
    async fn shutdown(&self) -> Result<(), ProviderError> {
        for (_, h) in self.state.gateways.lock().unwrap().drain() {
            h.abort();
        }
        Ok(())
    }
}

/// Like [`ingest`] without a notification (the caller already has the message).
fn ingest_quiet(state: &State, acc: &str, me: u64, m: Msg) {
    state
        .inboxes
        .lock()
        .unwrap()
        .entry(acc.to_string())
        .or_insert_with(|| Inbox::new(me))
        .push(m);
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::BotInfo;

    #[derive(Default)]
    struct Fake {
        posted: Mutex<Vec<(u64, String)>>,
    }
    #[async_trait]
    impl DiscordApi for Fake {
        async fn me(&self, token: &str) -> Result<BotInfo, String> {
            match token {
                "good-token" => Ok(BotInfo { id: 77, name: "newsbot".into() }),
                "other-token" => Ok(BotInfo { id: 78, name: "second".into() }),
                _ => Err("Discord rejected the token".into()),
            }
        }
        async fn channels(&self, _: &str) -> Result<Vec<ChannelInfo>, String> {
            Ok(vec![
                ChannelInfo { id: 500, guild_id: 9, guild_name: "Home".into(), name: "general".into() },
                ChannelInfo { id: 501, guild_id: 9, guild_name: "Home".into(), name: "news".into() },
            ])
        }
        async fn messages(&self, _: &str, channel: u64, before: Option<u64>, limit: u16) -> Result<Vec<Msg>, String> {
            let all = [30u64, 20, 10];
            Ok(all
                .into_iter()
                .filter(|id| before.map_or(true, |b| *id < b))
                .take(limit as usize)
                .map(|id| msg(id, channel, 5, "old"))
                .collect())
        }
        async fn post(&self, _: &str, channel: u64, text: &str, _: Option<u64>) -> Result<Msg, String> {
            self.posted.lock().unwrap().push((channel, text.to_string()));
            Ok(msg(150, channel, 77, text))
        }
    }

    fn msg(id: u64, channel: u64, author: u64, text: &str) -> Msg {
        Msg {
            id,
            channel,
            guild: Some(9),
            author_id: author,
            author: format!("user{author}"),
            bot: author == 77,
            text: text.into(),
            ts: 1_700_000_000 + id as i64,
            mentions: vec![],
            reply_to_author: None,
            has_media: false,
        }
    }

    /// A gateway that starts nothing but lets the test push events through the real sink.
    #[derive(Default)]
    struct Manual(Mutex<Vec<Sink>>);
    impl Gateway for Manual {
        fn start(&self, _: String, sink: Sink) -> tokio::task::AbortHandle {
            self.0.lock().unwrap().push(sink);
            tokio::spawn(std::future::pending::<()>()).abort_handle()
        }
    }

    fn setup() -> (DiscordProvider, Arc<Fake>, Arc<Manual>) {
        let api = Arc::new(Fake::default());
        let gw = Arc::new(Manual::default());
        let p = DiscordProvider::new(api.clone(), Arc::new(MemoryStore::default()), gw.clone());
        (p, api, gw)
    }
    fn caller(u: &str) -> Caller {
        Caller::new(u)
    }
    fn page(limit: usize, offset: Option<&str>) -> Page {
        Page { limit, offset_id: offset.map(String::from) }
    }

    #[tokio::test]
    async fn add_verifies_the_token_and_hides_it() {
        let (p, _, _) = setup();
        assert!(p.add("u1", "bad".into()).await.is_err());
        assert!(p.add("u1", "with space".into()).await.is_err());
        let a = p.add("u1", "good-token".into()).await.unwrap();
        assert_eq!(a.bot_name, "newsbot");
        assert_eq!(a.bot_id, "77");
        let json = serde_json::to_string(&p.accounts("u1").unwrap()).unwrap();
        assert!(!json.contains("good-token"));
        // The same bot twice is refused; another bot is fine.
        assert!(p.add("u1", "good-token".into()).await.is_err());
        assert!(p.add("u1", "other-token".into()).await.is_ok());
        assert_eq!(p.accounts("u1").unwrap().len(), 2);
    }

    #[tokio::test]
    async fn accounts_belong_to_their_user() {
        let (p, _, _) = setup();
        let a = p.add("u1", "good-token".into()).await.unwrap();
        let acct = AccountId(a.account_id.clone());
        assert!(p.list_chats(&caller("u2"), &acct, page(10, None)).await.is_err());
        assert!(p.accounts("u2").unwrap().is_empty());
        assert!(matches!(p.remove("u2", &a.account_id), Err(ProviderError::NotFound(_))));
        p.remove("u1", &a.account_id).unwrap();
        assert!(p.accounts("u1").unwrap().is_empty());
    }

    #[tokio::test]
    async fn lists_channels_pages_history_and_sends() {
        let (p, api, _) = setup();
        let a = p.add("u1", "good-token".into()).await.unwrap();
        let acct = AccountId(a.account_id);
        let c = caller("u1");
        let chats = p.list_chats(&c, &acct, page(1, None)).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].title, "Home · #general");
        let next = p.list_chats(&c, &acct, page(10, Some("500"))).await.unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].id.0, "501");

        let chat = ChatId("500".into());
        let h = p.history(&c, &acct, &chat, page(2, None)).await.unwrap();
        assert_eq!(h.iter().map(|m| m.id.0.as_str()).collect::<Vec<_>>(), ["30", "20"]);
        let h2 = p.history(&c, &acct, &chat, page(10, Some("20"))).await.unwrap();
        assert_eq!(h2.len(), 1);
        assert!(p.history(&c, &acct, &ChatId("x".into()), page(2, None)).await.is_err());

        assert!(p.send(&c, &acct, &chat, Outgoing::Text { text: "  ".into() }).await.is_err());
        assert!(p
            .send(&c, &acct, &chat, Outgoing::Text { text: "x".repeat(2001) })
            .await
            .is_err());
        let sent = p.send(&c, &acct, &chat, Outgoing::Text { text: "News!".into() }).await.unwrap();
        assert!(sent.outgoing);
        assert_eq!(api.posted.lock().unwrap()[0], (500, "News!".to_string()));
    }

    #[tokio::test]
    async fn live_messages_feed_the_needs_reply_list_and_a_post_answers_it() {
        let (p, _, gw) = setup();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        p.set_notifier(Arc::new(move |e| seen.lock().unwrap().push(e)));
        let a = p.add("u1", "good-token".into()).await.unwrap();
        let sink = gw.0.lock().unwrap()[0].clone();
        assert_eq!(p.accounts("u1").unwrap()[0].gateway, "off");
        sink(GatewayEvent::Status("ready".into()));
        assert_eq!(p.accounts("u1").unwrap()[0].gateway, "ready");

        let mut mention = msg(100, 500, 5, "@newsbot when is the release?");
        mention.mentions = vec![77];
        sink(GatewayEvent::Message(mention));
        let mut dm = msg(101, 900, 6, "hello");
        dm.guild = None;
        sink(GatewayEvent::Message(dm));
        sink(GatewayEvent::Message(msg(102, 501, 5, "chatter")));

        let n = p.needs_reply("u1", &a.account_id, 50).unwrap();
        assert_eq!(n.iter().map(|x| x.message_id.as_str()).collect::<Vec<_>>(), ["101", "100"]);
        assert_eq!(events.lock().unwrap().len(), 3);
        assert_eq!(events.lock().unwrap()[0].kind, "new-message");

        // The DM shows up as a chat.
        let acct = AccountId(a.account_id.clone());
        let chats = p.list_chats(&caller("u1"), &acct, page(50, None)).await.unwrap();
        assert!(chats.iter().any(|c| c.id.0 == "900" && c.title == "user6"));

        // Answering in channel 500 resolves that one only.
        p.send(&caller("u1"), &acct, &ChatId("500".into()), Outgoing::Text { text: "Friday".into() })
            .await
            .unwrap();
        let n = p.needs_reply("u1", &a.account_id, 50).unwrap();
        assert_eq!(n.iter().map(|x| x.message_id.as_str()).collect::<Vec<_>>(), ["101"]);
    }

    #[tokio::test]
    async fn watched_channels_count_questions() {
        let (p, _, gw) = setup();
        let a = p.add("u1", "good-token".into()).await.unwrap();
        let sink = gw.0.lock().unwrap()[0].clone();
        sink(GatewayEvent::Message(msg(200, 501, 5, "how do I install it?")));
        assert!(p.needs_reply("u1", &a.account_id, 50).unwrap().is_empty());
        assert!(p.set_watch("u1", &a.account_id, vec!["abc".into()]).is_err());
        let info = p.set_watch("u1", &a.account_id, vec!["501".into(), "501".into()]).unwrap();
        assert_eq!(info.watch, vec!["501"]);
        let n = p.needs_reply("u1", &a.account_id, 50).unwrap();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].reason, inbox::Reason::Question);
    }

    #[tokio::test]
    async fn start_all_opens_a_gateway_for_stored_accounts() {
        let (p, _, gw) = setup();
        p.add("u1", "good-token".into()).await.unwrap();
        p.add("u2", "other-token".into()).await.unwrap();
        assert_eq!(gw.0.lock().unwrap().len(), 2);
        p.start_all();
        // Already running: nothing is started twice.
        assert_eq!(gw.0.lock().unwrap().len(), 2);
    }

    /// Talks to the real Discord with a made-up token: checks TLS, the REST error path and that the
    /// gateway reports "closed 4004" (authentication failed). Needs network:
    /// `cargo test -p vasya-channel-discord -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_smoke_invalid_token_is_rejected_over_real_tls() {
        let fake = "MTAwMDAwMDAwMDAwMDAwMDAw.AAAAAA.invalidinvalidinvalidinvalidinvalid";
        let err = api::TwilightApi::new().me(fake).await.unwrap_err();
        assert!(err.contains("rejected"), "{err}");
        let status = Arc::new(Mutex::new(String::new()));
        let seen = status.clone();
        let sink: Sink = Arc::new(move |e| {
            if let GatewayEvent::Status(s) = e {
                *seen.lock().unwrap() = s;
            }
        });
        let handle = gateway::TwilightGateway.start(fake.to_string(), sink);
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if status.lock().unwrap().starts_with("closed") || status.lock().unwrap().as_str() == "stopped" {
                break;
            }
        }
        handle.abort();
        let s = status.lock().unwrap().clone();
        assert!(s == "closed 4004" || s == "stopped", "unexpected gateway status: {s}");
    }
}
