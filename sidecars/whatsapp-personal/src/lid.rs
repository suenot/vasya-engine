//! Phone numbers for chats that WhatsApp keys by a hidden id (LID, "<digits>@lid").
//!
//! The server stores such a chat under that id and the client can show it only as
//! "Contact …1234". WhatsApp itself knows the number behind most LIDs (the library keeps a
//! local LID-to-phone store, live messages carry the other side's phone number, history sync
//! brings a list of pairs), so the sidecar tells the server "+<digits>" for those chats. The
//! server uses it as the title only while the chat has no name of its own.

use std::collections::BTreeMap;

/// Most phone titles sent in one push (the server refuses more than 5000).
pub const PHONES_PER_PUSH: usize = 500;

/// The digits of a JID's user part on one of the given servers ("<digits>[:device]@<server>").
fn user_on<'a>(jid: &'a str, servers: &[&str]) -> Option<&'a str> {
    let (user, server) = jid.split_once('@')?;
    let user = user.split_once(':').map_or(user, |(u, _)| u);
    (servers.contains(&server) && !user.is_empty() && user.bytes().all(|b| b.is_ascii_digit())).then_some(user)
}

/// The LID user of a direct chat keyed by a hidden id, or `None` for any other chat.
pub fn lid_user(jid: &str) -> Option<&str> {
    user_on(jid, &["lid"])
}

/// The phone number (digits) of a phone-number JID, or `None`.
pub fn pn_user(jid: &str) -> Option<&str> {
    user_on(jid, &["s.whatsapp.net", "c.us"])
}

/// The chat id the server keeps for a LID user.
pub fn lid_chat(lid_user: &str) -> String {
    format!("{lid_user}@lid")
}

/// The title shown for a phone number: "+" and its digits (5 to 15 of them, as in E.164).
pub fn phone_title(pn_user: &str) -> Option<String> {
    ((5..=15).contains(&pn_user.len()) && pn_user.bytes().all(|b| b.is_ascii_digit())).then(|| format!("+{pn_user}"))
}

/// Chat id to title for (LID user, phone number) pairs. Malformed pairs and our own LID (that
/// chat is named "+<number> (You)" elsewhere) are left out; a later pair for the same LID wins.
pub fn phone_titles<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>, own_lid: Option<&str>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (lid, pn) in pairs {
        let Some(title) = phone_title(pn) else { continue };
        if lid.is_empty() || !lid.bytes().all(|b| b.is_ascii_digit()) || Some(lid) == own_lid {
            continue;
        }
        out.insert(lid_chat(lid), title);
    }
    out
}

/// Split a large set into pushes of at most `size` entries.
pub fn chunked(all: BTreeMap<String, String>, size: usize) -> Vec<BTreeMap<String, String>> {
    let mut out: Vec<BTreeMap<String, String>> = Vec::new();
    for (k, v) in all {
        match out.last_mut() {
            Some(last) if last.len() < size.max(1) => {
                last.insert(k, v);
            }
            _ => out.push(BTreeMap::from([(k, v)])),
        }
    }
    out
}

/// The phone number a live message states for its direct LID chat: the author's number on an
/// incoming message, the recipient's on one we sent from another device. `None` when the
/// chat is not a LID chat or the message carries no number (the local store is asked then).
pub fn live_phone<'a>(chat: &str, from_me: bool, sender_alt: Option<&'a str>, recipient_alt: Option<&'a str>) -> Option<&'a str> {
    lid_user(chat)?;
    let alt = if from_me { recipient_alt } else { sender_alt };
    alt.and_then(pn_user)
}

/// (LID user, phone number) pairs a history sync carries: its mapping list and the phone JID
/// of each LID conversation.
pub fn history_pairs<'a>(
    mappings: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>)>,
    conversations: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Vec<(&'a str, &'a str)> {
    let from_list = mappings.into_iter().filter_map(|(lid, pn)| Some((lid_user(lid?)?, pn_user(pn?)?)));
    let from_chats = conversations.into_iter().filter_map(|(id, pn)| Some((lid_user(id)?, pn_user(pn?)?)));
    from_list.chain(from_chats).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_titles() {
        assert_eq!(lid_user("100000000000001@lid"), Some("100000000000001"));
        assert_eq!(lid_user("100000000000001:7@lid"), Some("100000000000001"));
        assert_eq!(lid_user("15550000001@s.whatsapp.net"), None);
        assert_eq!(lid_user("120363000000000001@g.us"), None);
        assert_eq!(lid_user("abc@lid"), None);
        assert_eq!(pn_user("15550000001@s.whatsapp.net"), Some("15550000001"));
        assert_eq!(pn_user("15550000001:2@s.whatsapp.net"), Some("15550000001"));
        assert_eq!(pn_user("100000000000001@lid"), None);
        assert_eq!(phone_title("15550000001").as_deref(), Some("+15550000001"));
        assert_eq!(phone_title("1234"), None);
        assert_eq!(phone_title("1234567890123456"), None);
        assert_eq!(phone_title("1555 000"), None);
        assert_eq!(lid_chat("100000000000001"), "100000000000001@lid");
    }

    #[test]
    fn titles_skip_own_and_malformed() {
        let t = phone_titles(
            [("100000000000001", "15550000001"), ("100000000000002", "15550000002"), ("bad", "15550000003"), ("100000000000004", "x"), ("100000000000001", "15550000011")],
            Some("100000000000002"),
        );
        assert_eq!(t.len(), 1);
        assert_eq!(t["100000000000001@lid"], "+15550000011", "the later pair wins");
    }

    #[test]
    fn chunks_keep_everything() {
        let all: BTreeMap<String, String> = (0..1203).map(|i| (format!("{i}@lid"), "+15550000001".to_string())).collect();
        let parts = chunked(all.clone(), PHONES_PER_PUSH);
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![500, 500, 203]);
        assert_eq!(parts.into_iter().flatten().collect::<BTreeMap<_, _>>(), all);
        assert!(chunked(BTreeMap::new(), 10).is_empty());
    }

    #[test]
    fn live_messages_state_the_other_side() {
        let (chat, pn, lid) = ("100000000000001@lid", Some("15550000001@s.whatsapp.net"), Some("100000000000009@lid"));
        assert_eq!(live_phone(chat, false, pn, None), Some("15550000001"), "incoming: the author's number");
        assert_eq!(live_phone(chat, true, None, pn), Some("15550000001"), "sent from the phone: the recipient's number");
        assert_eq!(live_phone(chat, true, pn, None), None, "our own number is not the contact's");
        assert_eq!(live_phone(chat, false, lid, None), None);
        assert_eq!(live_phone("15550000001@s.whatsapp.net", false, pn, None), None, "a phone chat needs nothing");
        assert_eq!(live_phone("120363000000000001@g.us", false, pn, None), None, "groups are named by subject");
    }

    #[test]
    fn history_pairs_from_list_and_chats() {
        let pairs = history_pairs(
            [(Some("100000000000001@lid"), Some("15550000001@s.whatsapp.net")), (None, Some("15550000002@s.whatsapp.net")), (Some("100000000000003@lid"), None)],
            [("100000000000004@lid", Some("15550000004@s.whatsapp.net")), ("15550000005@s.whatsapp.net", None), ("120363000000000001@g.us", Some("15550000006@s.whatsapp.net"))],
        );
        assert_eq!(pairs, vec![("100000000000001", "15550000001"), ("100000000000004", "15550000004")]);
    }
}
