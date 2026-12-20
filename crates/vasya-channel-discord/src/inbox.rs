//! "Needs a reply" rules, pure and testable without the network.
//!
//! The gateway feeds every message it sees into an [`Inbox`]. A message needs a reply when it
//! is addressed to the bot (DM, mention, reply to one of its messages) or is a question in a
//! channel the owner chose to watch, and the bot has not written in that channel since.

use std::collections::{HashMap, HashSet, VecDeque};

/// What the bot needs to know about one message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Msg {
    pub id: u64,
    pub channel: u64,
    /// None in a direct message.
    pub guild: Option<u64>,
    pub author_id: u64,
    pub author: String,
    pub bot: bool,
    pub text: String,
    /// Unix seconds.
    pub ts: i64,
    pub mentions: Vec<u64>,
    /// Author of the message this one replies to.
    pub reply_to_author: Option<u64>,
    pub has_media: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Dm,
    Mention,
    Reply,
    Question,
}

/// One message waiting for an answer.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct NeedsReply {
    pub chat_id: String,
    pub message_id: String,
    pub author: String,
    pub text: String,
    pub timestamp: i64,
    pub reason: Reason,
}

const PER_CHANNEL: usize = 50;
const MAX_CHANNELS: usize = 500;

pub struct Inbox {
    me: u64,
    channels: HashMap<u64, VecDeque<Msg>>,
}

impl Inbox {
    pub fn new(me: u64) -> Self {
        Self {
            me,
            channels: HashMap::new(),
        }
    }

    /// Remember a message (any author). Duplicates are ignored; old ones fall off.
    pub fn push(&mut self, m: Msg) {
        if !self.channels.contains_key(&m.channel) && self.channels.len() >= MAX_CHANNELS {
            // Forget the channel with the oldest newest-message.
            if let Some(oldest) = self
                .channels
                .iter()
                .min_by_key(|(_, q)| q.back().map(|m| m.id).unwrap_or(0))
                .map(|(k, _)| *k)
            {
                self.channels.remove(&oldest);
            }
        }
        let q = self.channels.entry(m.channel).or_default();
        if q.iter().any(|x| x.id == m.id) {
            return;
        }
        let at = q.iter().position(|x| x.id > m.id).unwrap_or(q.len());
        q.insert(at, m);
        while q.len() > PER_CHANNEL {
            q.pop_front();
        }
    }

    /// Every remembered message (any order).
    pub fn recent(&self) -> impl Iterator<Item = &Msg> {
        self.channels.values().flat_map(|q| q.iter())
    }

    /// Messages still waiting for an answer, newest first.
    pub fn needs_reply(&self, watch: &HashSet<u64>, limit: usize) -> Vec<NeedsReply> {
        let mut out = Vec::new();
        for (channel, q) in &self.channels {
            let last_mine = q
                .iter()
                .rev()
                .find(|m| m.author_id == self.me)
                .map(|m| m.id)
                .unwrap_or(0);
            for m in q.iter().filter(|m| m.id > last_mine) {
                if m.author_id == self.me || m.bot {
                    continue;
                }
                let reason = if m.guild.is_none() {
                    Reason::Dm
                } else if m.mentions.contains(&self.me) {
                    Reason::Mention
                } else if m.reply_to_author == Some(self.me) {
                    Reason::Reply
                } else if watch.contains(channel) && m.text.trim_end().ends_with('?') {
                    Reason::Question
                } else {
                    continue;
                };
                out.push(NeedsReply {
                    chat_id: channel.to_string(),
                    message_id: m.id.to_string(),
                    author: m.author.clone(),
                    text: m.text.clone(),
                    timestamp: m.ts,
                    reason,
                });
            }
        }
        out.sort_by(|a, b| {
            b.message_id
                .len()
                .cmp(&a.message_id.len())
                .then_with(|| b.message_id.cmp(&a.message_id))
        });
        out.truncate(limit);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ME: u64 = 1;
    fn msg(id: u64, channel: u64, author: u64, text: &str) -> Msg {
        Msg {
            id,
            channel,
            guild: Some(9),
            author_id: author,
            author: format!("u{author}"),
            bot: false,
            text: text.into(),
            ts: id as i64,
            mentions: vec![],
            reply_to_author: None,
            has_media: false,
        }
    }
    fn reasons(i: &Inbox, watch: &[u64]) -> Vec<(String, Reason)> {
        i.needs_reply(&watch.iter().copied().collect(), 50)
            .into_iter()
            .map(|n| (n.message_id, n.reason))
            .collect()
    }

    #[test]
    fn dm_mention_reply_and_watched_question() {
        let mut i = Inbox::new(ME);
        let mut dm = msg(10, 100, 5, "hi");
        dm.guild = None;
        i.push(dm);
        let mut mention = msg(11, 200, 5, "hey @bot");
        mention.mentions = vec![ME];
        i.push(mention);
        let mut reply = msg(12, 200, 6, "thanks");
        reply.reply_to_author = Some(ME);
        i.push(reply);
        i.push(msg(13, 300, 7, "anyone know how to install?"));
        i.push(msg(14, 300, 7, "just chatting"));
        i.push(msg(15, 400, 7, "unwatched question?"));
        let got = reasons(&i, &[300]);
        assert_eq!(
            got,
            vec![
                ("13".into(), Reason::Question),
                ("12".into(), Reason::Reply),
                ("11".into(), Reason::Mention),
                ("10".into(), Reason::Dm),
            ]
        );
    }

    #[test]
    fn a_bot_message_after_it_answers_the_channel() {
        let mut i = Inbox::new(ME);
        let mut q = msg(20, 200, 5, "help?");
        q.mentions = vec![ME];
        i.push(q);
        assert_eq!(reasons(&i, &[]).len(), 1);
        i.push(msg(21, 200, ME, "here you go"));
        assert!(reasons(&i, &[]).is_empty());
        // A new question after the answer is open again.
        let mut again = msg(22, 200, 5, "and this?");
        again.mentions = vec![ME];
        i.push(again);
        assert_eq!(reasons(&i, &[]), vec![("22".into(), Reason::Mention)]);
    }

    #[test]
    fn other_bots_and_duplicates_are_ignored_and_order_does_not_matter() {
        let mut i = Inbox::new(ME);
        let mut spam = msg(30, 200, 8, "buy now @bot");
        spam.bot = true;
        spam.mentions = vec![ME];
        i.push(spam);
        let mut late = msg(32, 200, 5, "second?");
        late.mentions = vec![ME];
        let mut early = msg(31, 200, 5, "first?");
        early.mentions = vec![ME];
        i.push(late.clone());
        i.push(early);
        i.push(late);
        let got = reasons(&i, &[]);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "32");
    }

    #[test]
    fn ring_is_capped() {
        let mut i = Inbox::new(ME);
        for n in 0..(PER_CHANNEL as u64 + 20) {
            let mut m = msg(100 + n, 200, 5, "x");
            m.mentions = vec![ME];
            i.push(m);
        }
        assert_eq!(i.needs_reply(&HashSet::new(), 500).len(), PER_CHANNEL);
    }
}
