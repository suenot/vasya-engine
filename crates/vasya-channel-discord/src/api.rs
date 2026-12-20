//! Discord REST through `twilight-http` (no hand-written client).

use crate::inbox::Msg;
use async_trait::async_trait;
use std::{collections::HashMap, sync::Mutex};
use twilight_http::Client;
use twilight_model::{
    channel::{ChannelType, Message},
    id::Id,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotInfo {
    pub id: u64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelInfo {
    pub id: u64,
    pub guild_id: u64,
    pub guild_name: String,
    pub name: String,
}

/// The REST calls the provider needs. The real one talks to Discord; tests use a fake.
#[async_trait]
pub trait DiscordApi: Send + Sync {
    async fn me(&self, token: &str) -> Result<BotInfo, String>;
    /// Text and announcement channels of every server the bot is in.
    async fn channels(&self, token: &str) -> Result<Vec<ChannelInfo>, String>;
    async fn messages(
        &self,
        token: &str,
        channel: u64,
        before: Option<u64>,
        limit: u16,
    ) -> Result<Vec<Msg>, String>;
    async fn post(
        &self,
        token: &str,
        channel: u64,
        text: &str,
        reply_to: Option<u64>,
    ) -> Result<Msg, String>;
}

/// Turn a Discord message into the fields the provider uses.
pub fn to_msg(m: &Message) -> Msg {
    Msg {
        id: m.id.get(),
        channel: m.channel_id.get(),
        guild: m.guild_id.map(|g| g.get()),
        author_id: m.author.id.get(),
        author: m
            .author
            .global_name
            .clone()
            .unwrap_or_else(|| m.author.name.clone()),
        bot: m.author.bot,
        text: m.content.clone(),
        ts: m.timestamp.as_secs(),
        mentions: m.mentions.iter().map(|u| u.id.get()).collect(),
        reply_to_author: m.referenced_message.as_ref().map(|r| r.author.id.get()),
        has_media: !m.attachments.is_empty(),
    }
}

/// Discord errors carry the token in nothing we print, but keep messages short and generic.
fn err(what: &str, e: impl std::fmt::Display) -> String {
    format!("{what}: {e}")
}

#[derive(Default)]
pub struct TwilightApi {
    clients: Mutex<HashMap<String, std::sync::Arc<Client>>>,
}

impl TwilightApi {
    pub fn new() -> Self {
        Self::default()
    }
    fn client(&self, token: &str) -> std::sync::Arc<Client> {
        self.clients
            .lock()
            .unwrap()
            .entry(token.to_string())
            .or_insert_with(|| std::sync::Arc::new(Client::new(token.to_string())))
            .clone()
    }
}

fn id<M>(v: u64) -> Result<Id<M>, String> {
    Id::new_checked(v).ok_or_else(|| "invalid id".to_string())
}

#[async_trait]
impl DiscordApi for TwilightApi {
    async fn me(&self, token: &str) -> Result<BotInfo, String> {
        let u = self
            .client(token)
            .current_user()
            .await
            .map_err(|e| err("Discord rejected the token", e))?
            .model()
            .await
            .map_err(|e| err("bad answer from Discord", e))?;
        if !u.bot {
            return Err("this token is not a bot token".into());
        }
        Ok(BotInfo {
            id: u.id.get(),
            name: u.name,
        })
    }

    async fn channels(&self, token: &str) -> Result<Vec<ChannelInfo>, String> {
        let client = self.client(token);
        let guilds = client
            .current_user_guilds()
            .await
            .map_err(|e| err("could not list servers", e))?
            .models()
            .await
            .map_err(|e| err("bad answer from Discord", e))?;
        let mut out = Vec::new();
        for g in guilds {
            let chans = client
                .guild_channels(g.id)
                .await
                .map_err(|e| err("could not list channels", e))?
                .models()
                .await
                .map_err(|e| err("bad answer from Discord", e))?;
            for c in chans {
                if matches!(c.kind, ChannelType::GuildText | ChannelType::GuildAnnouncement) {
                    out.push(ChannelInfo {
                        id: c.id.get(),
                        guild_id: g.id.get(),
                        guild_name: g.name.clone(),
                        name: c.name.clone().unwrap_or_default(),
                    });
                }
            }
        }
        Ok(out)
    }

    async fn messages(
        &self,
        token: &str,
        channel: u64,
        before: Option<u64>,
        limit: u16,
    ) -> Result<Vec<Msg>, String> {
        let client = self.client(token);
        let channel = id(channel)?;
        let limit = limit.clamp(1, 100);
        let req = client.channel_messages(channel);
        let list = match before {
            Some(b) => req.before(id(b)?).limit(limit).await,
            None => req.limit(limit).await,
        }
        .map_err(|e| err("could not read messages", e))?
        .models()
        .await
        .map_err(|e| err("bad answer from Discord", e))?;
        Ok(list.iter().map(to_msg).collect())
    }

    async fn post(
        &self,
        token: &str,
        channel: u64,
        text: &str,
        reply_to: Option<u64>,
    ) -> Result<Msg, String> {
        let client = self.client(token);
        let mut req = client
            .create_message(id(channel)?)
            .content(text);
        if let Some(r) = reply_to {
            req = req.reply(id(r)?);
        }
        let m = req
            .await
            .map_err(|e| err("could not send", e))?
            .model()
            .await
            .map_err(|e| err("bad answer from Discord", e))?;
        Ok(to_msg(&m))
    }
}
