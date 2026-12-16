use super::*;
use serde_json::json;

const KEY: [u8; 32] = [7; 32];
const ACC: &str = "acc-1";

fn store() -> Store {
    Store::open_in_memory(&KEY).unwrap()
}

fn chat(id: i64, title: &str, sort: i64) -> ChatRow {
    ChatRow {
        chat_id: id,
        pinned: 0,
        sort,
        data: json!({ "id": id, "title": title }),
    }
}

fn msg(id: i64, text: &str) -> MessageRow {
    MessageRow {
        id,
        date: 1_000 + id,
        data: json!({ "id": id, "text": text }),
    }
}

fn ids(rows: &[Json]) -> Vec<i64> {
    rows.iter().map(|r| r["id"].as_i64().unwrap()).collect()
}

fn accounts() -> Vec<String> {
    vec![ACC.to_string()]
}

#[test]
fn seq_grows_and_unchanged_rows_are_skipped() {
    let s = store();
    let c1 = s.upsert_chats(ACC, &[chat(1, "a", 10), chat(2, "b", 20)]).unwrap();
    assert_eq!(c1.iter().map(|c| c.seq).collect::<Vec<_>>(), vec![1, 2]);
    // Same content: no change, no seq.
    assert!(s.upsert_chats(ACC, &[chat(1, "a", 10)]).unwrap().is_empty());
    assert_eq!(s.seq().unwrap(), 2);
    // A moved chat (sort changed) is a change.
    let c2 = s.upsert_chats(ACC, &[chat(1, "a", 30)]).unwrap();
    assert_eq!(c2[0].seq, 3);
    let order: Vec<i64> = s.chats(ACC).unwrap().iter().map(|c| c.chat_id).collect();
    assert_eq!(order, vec![1, 2]);
}

#[test]
fn pinned_chats_come_first_in_pin_order() {
    let s = store();
    let mut p2 = chat(5, "p2", 1);
    p2.pinned = 2;
    let mut p1 = chat(6, "p1", 0);
    p1.pinned = 1;
    s.upsert_chats(ACC, &[chat(1, "new", 100), p2, p1]).unwrap();
    let order: Vec<i64> = s.chats(ACC).unwrap().iter().map(|c| c.chat_id).collect();
    assert_eq!(order, vec![6, 5, 1]);
}

#[test]
fn replace_tombstones_missing_chats_and_their_messages() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2)]).unwrap();
    s.put_page(ACC, 2, None, 50, &[msg(10, "x")]).unwrap();
    let changes = s.replace_chats(ACC, &[chat(1, "a", 1)]).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].op, Op::Delete);
    assert_eq!(changes[0].chat_id, 2);
    assert!(s.cached_page(ACC, 2, None, 50).unwrap().is_none());
    assert_eq!(s.chats(ACC).unwrap().len(), 1);
    assert!(s.has_chats(ACC).unwrap());
}

#[test]
fn changes_since_pages_and_resumes() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2), chat(3, "c", 3)]).unwrap();
    s.upsert_chats("other", &[chat(9, "z", 1)]).unwrap();
    s.put_page(ACC, 1, None, 50, &[msg(5, "m")]).unwrap();

    let p1 = s.changes_since(&accounts(), 0, None, 2).unwrap();
    assert_eq!(p1.changes.len(), 2);
    assert!(p1.has_more);
    assert_eq!(p1.seq, 2);
    let p2 = s.changes_since(&accounts(), p1.seq, Some(&p1.epoch), 10).unwrap();
    assert!(!p2.has_more);
    // chat 3 and the message; the other account's chat is filtered out.
    assert_eq!(p2.changes.len(), 2);
    assert!(p2.changes.iter().all(|c| c.account_id == ACC));
    assert_eq!(p2.changes[1].entity, Entity::Message);
    assert_eq!(p2.changes[1].message_id, Some(5));
    assert_eq!(p2.seq, s.seq().unwrap());
    let p3 = s.changes_since(&accounts(), p2.seq, Some(&p2.epoch), 10).unwrap();
    assert!(p3.changes.is_empty() && !p3.reset_required);
}

#[test]
fn reset_on_foreign_epoch_future_seq_or_below_floor() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2)]).unwrap();
    assert!(s.changes_since(&accounts(), 0, Some("nope"), 10).unwrap().reset_required);
    assert!(s.changes_since(&accounts(), 99, None, 10).unwrap().reset_required);
    s.delete_chats(ACC, &[1]).unwrap(); // seq 3, tombstone
    s.upsert_chats(ACC, &[chat(3, "c", 3)]).unwrap(); // seq 4
    assert_eq!(s.compact(1).unwrap(), 1);
    let r = s.changes_since(&accounts(), 1, None, 10).unwrap();
    assert!(r.reset_required);
    assert_eq!(r.seq, 4);
    assert!(!s.changes_since(&accounts(), 3, None, 10).unwrap().reset_required);
    // A fresh client (since 0) is never reset: it gets the live rows.
    let fresh = s.changes_since(&accounts(), 0, None, 10).unwrap();
    assert!(!fresh.reset_required);
    assert!(fresh.changes.iter().all(|c| c.op == Op::Upsert));
}

#[test]
fn newest_page_is_served_from_disk_until_restart() {
    let s = store();
    assert!(s.cached_page(ACC, 1, None, 3).unwrap().is_none());
    s.put_page(ACC, 1, None, 3, &[msg(30, "c"), msg(20, "b"), msg(10, "a")]).unwrap();
    assert_eq!(ids(&s.cached_page(ACC, 1, None, 3).unwrap().unwrap()), vec![30, 20, 10]);
    assert_eq!(ids(&s.cached_page(ACC, 1, None, 2).unwrap().unwrap()), vec![30, 20]);
    // Older than the range: unknown.
    assert!(s.cached_page(ACC, 1, Some(10), 3).unwrap().is_none());
    // A live message extends a head range.
    s.upsert_message(ACC, 1, &msg(40, "d"), true).unwrap();
    assert_eq!(ids(&s.cached_page(ACC, 1, None, 2).unwrap().unwrap()), vec![40, 30]);
    // After a restart the head is not trusted.
    s.reset_heads().unwrap();
    assert!(s.cached_page(ACC, 1, None, 2).unwrap().is_none());
    // ... but older pages inside the range still are.
    assert_eq!(ids(&s.cached_page(ACC, 1, Some(40), 2).unwrap().unwrap()), vec![30, 20]);
}

#[test]
fn older_pages_merge_and_reach_the_start() {
    let s = store();
    s.put_page(ACC, 1, None, 2, &[msg(50, "e"), msg(40, "d")]).unwrap();
    s.put_page(ACC, 1, Some(40), 2, &[msg(30, "c"), msg(20, "b")]).unwrap();
    assert_eq!(s.range(ACC, 1).unwrap().unwrap(), Range { lo: 20, hi: 50, head: true });
    // Short page: the start of the chat.
    s.put_page(ACC, 1, Some(20), 2, &[msg(10, "a")]).unwrap();
    assert_eq!(s.range(ACC, 1).unwrap().unwrap().lo, 0);
    // Now any page is complete, even a short one at the start.
    assert_eq!(ids(&s.cached_page(ACC, 1, Some(20), 5).unwrap().unwrap()), vec![10]);
    assert_eq!(ids(&s.cached_page(ACC, 1, Some(45), 2).unwrap().unwrap()), vec![40, 30]);
}

#[test]
fn a_gap_resets_the_head_range() {
    let s = store();
    s.put_page(ACC, 1, None, 2, &[msg(20, "b"), msg(10, "a")]).unwrap();
    s.reset_heads().unwrap();
    // Many messages later, the newest page no longer touches the old range.
    s.put_page(ACC, 1, None, 2, &[msg(90, "y"), msg(80, "x")]).unwrap();
    assert_eq!(s.range(ACC, 1).unwrap().unwrap(), Range { lo: 80, hi: 90, head: true });
    assert!(s.cached_page(ACC, 1, Some(80), 2).unwrap().is_none());
}

#[test]
fn refetch_tombstones_messages_deleted_upstream() {
    let s = store();
    s.put_page(ACC, 1, None, 3, &[msg(30, "c"), msg(20, "b"), msg(10, "a")]).unwrap();
    let changes = s.put_page(ACC, 1, None, 3, &[msg(30, "c2"), msg(10, "a"), msg(5, "z")]).unwrap();
    let deleted: Vec<_> = changes.iter().filter(|c| c.op == Op::Delete).map(|c| c.message_id).collect();
    assert_eq!(deleted, vec![Some(20)]);
    let edited: Vec<_> = changes.iter().filter(|c| c.op == Op::Upsert).map(|c| c.message_id).collect();
    assert_eq!(edited, vec![Some(30), Some(5)]);
    assert_eq!(ids(&s.cached_page(ACC, 1, None, 3).unwrap().unwrap()), vec![30, 10, 5]);
}

#[test]
fn deletes_without_chat_skip_channels() {
    let s = store();
    let channel = -1_001_234_567_890;
    s.put_page(ACC, 7, None, 50, &[msg(100, "user chat")]).unwrap();
    s.put_page(ACC, channel, None, 50, &[msg(100, "channel post")]).unwrap();
    let changes = s.delete_messages(ACC, None, &[100]).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].chat_id, 7);
    assert_eq!(ids(&s.cached_page(ACC, channel, None, 50).unwrap().unwrap()), vec![100]);
    let c = s.delete_messages(ACC, Some(channel), &[100, 101]).unwrap();
    assert_eq!(c.len(), 1);
}

#[test]
fn patch_edits_message_and_chat() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1)]).unwrap();
    s.put_page(ACC, 1, None, 50, &[msg(10, "old")]).unwrap();
    let c = s
        .patch_message(ACC, 1, 10, |m| {
            m["text"] = json!("new");
            true
        })
        .unwrap()
        .unwrap();
    assert_eq!(c.data.unwrap()["text"], "new");
    assert!(s.patch_message(ACC, 1, 99, |_| true).unwrap().is_none());
    let c = s
        .patch_chat(ACC, 1, |row| {
            row.sort = 500;
            row.data["unreadCount"] = json!(1);
            true
        })
        .unwrap()
        .unwrap();
    assert_eq!(c.data.unwrap()["unreadCount"], 1);
    assert!(s.patch_chat(ACC, 1, |_| false).unwrap().is_none());
}

#[test]
fn trim_keeps_the_newest_rows_and_raises_the_floor() {
    let s = store();
    let rows: Vec<MessageRow> = (1..=MAX_MESSAGES_PER_CHAT + 10).rev().map(|i| msg(i, "m")).collect();
    s.put_page(ACC, 1, None, rows.len() + 1, &rows).unwrap();
    let r = s.range(ACC, 1).unwrap().unwrap();
    assert_eq!(r.lo, 11);
    assert!(s.cached_page(ACC, 1, Some(11), 5).unwrap().is_none());
    assert_eq!(ids(&s.cached_page(ACC, 1, Some(16), 5).unwrap().unwrap()), vec![15, 14, 13, 12, 11]);
}

#[tokio::test]
async fn subscribers_get_changes_after_commit() {
    let s = store();
    let mut rx = s.subscribe();
    s.upsert_chats(ACC, &[chat(1, "a", 1)]).unwrap();
    let c = rx.recv().await.unwrap();
    assert_eq!((c.seq, c.chat_id, c.op), (1, 1, Op::Upsert));
}

#[test]
fn file_is_encrypted_and_reopens_with_the_same_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let epoch;
    {
        let s = Store::open(&path, &KEY).unwrap();
        epoch = s.epoch().to_string();
        s.upsert_chats(ACC, &[chat(1, "very secret title", 1)]).unwrap();
        s.put_page(ACC, 1, None, 50, &[msg(10, "very secret text")]).unwrap();
    }
    let mut raw = std::fs::read(&path).unwrap();
    if let Ok(wal) = std::fs::read(dir.path().join("store.db-wal")) {
        raw.extend(wal);
    }
    let hay = String::from_utf8_lossy(&raw);
    assert!(!hay.contains("very secret"));

    let s = Store::open(&path, &KEY).unwrap();
    assert_eq!(s.epoch(), epoch);
    assert_eq!(s.chats(ACC).unwrap()[0].data["title"], "very secret title");
    assert_eq!(s.seq().unwrap(), 2);
    drop(s);

    // Another key cannot read it: the cache is wiped under a new epoch.
    let s = Store::open(&path, &[8; 32]).unwrap();
    assert_ne!(s.epoch(), epoch);
    assert!(s.chats(ACC).unwrap().is_empty());
    assert!(!s.has_chats(ACC).unwrap());
}

#[test]
fn purge_account_removes_only_that_account() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1)]).unwrap();
    s.upsert_chats("other", &[chat(1, "b", 1)]).unwrap();
    s.purge_account(ACC).unwrap();
    assert!(s.chats(ACC).unwrap().is_empty());
    assert_eq!(s.chats("other").unwrap().len(), 1);
}
