use super::*;
use serde_json::json;

const KEY: [u8; 32] = [7; 32];
const ACC: &str = "acc-1";
/// No fence: nothing was written after the (simulated) fetch started.
const F: i64 = i64::MAX;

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
    let c1 = s
        .upsert_chats(ACC, &[chat(1, "a", 10), chat(2, "b", 20)])
        .unwrap();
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
    s.upsert_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2)])
        .unwrap();
    s.put_page(ACC, 2, None, 50, &[msg(10, "x")], F).unwrap();
    let changes = s.replace_chats(ACC, &[chat(1, "a", 1)], F).unwrap();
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
    s.upsert_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2), chat(3, "c", 3)])
        .unwrap();
    s.upsert_chats("other", &[chat(9, "z", 1)]).unwrap();
    s.put_page(ACC, 1, None, 50, &[msg(5, "m")], F).unwrap();

    let p1 = s.changes_since(&accounts(), 0, None, 2).unwrap();
    assert_eq!(p1.changes.len(), 2);
    assert!(p1.has_more);
    assert_eq!(p1.seq, 2);
    let p2 = s
        .changes_since(&accounts(), p1.seq, Some(&p1.epoch), 10)
        .unwrap();
    assert!(!p2.has_more);
    // chat 3 and the message; the other account's chat is filtered out.
    assert_eq!(p2.changes.len(), 2);
    assert!(p2.changes.iter().all(|c| c.account_id == ACC));
    assert_eq!(p2.changes[1].entity, Entity::Message);
    assert_eq!(p2.changes[1].message_id, Some(5));
    assert_eq!(p2.seq, s.seq().unwrap());
    let p3 = s
        .changes_since(&accounts(), p2.seq, Some(&p2.epoch), 10)
        .unwrap();
    assert!(p3.changes.is_empty() && !p3.reset_required);
}

#[test]
fn reset_on_foreign_epoch_future_seq_or_below_floor() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2)])
        .unwrap();
    assert!(
        s.changes_since(&accounts(), 0, Some("nope"), 10)
            .unwrap()
            .reset_required
    );
    assert!(
        s.changes_since(&accounts(), 99, None, 10)
            .unwrap()
            .reset_required
    );
    s.delete_chats(ACC, &[1]).unwrap(); // seq 3, tombstone
    s.upsert_chats(ACC, &[chat(3, "c", 3)]).unwrap(); // seq 4
    assert_eq!(s.compact(1).unwrap(), 1);
    let r = s.changes_since(&accounts(), 1, None, 10).unwrap();
    assert!(r.reset_required);
    assert_eq!(r.seq, 4);
    assert!(
        !s.changes_since(
            &accounts(),
            3,
            Some(&s.cursor_epoch(&accounts()).unwrap()),
            10
        )
        .unwrap()
        .reset_required
    );
    // A fresh client (since 0) is never reset: it gets the live rows.
    let fresh = s.changes_since(&accounts(), 0, None, 10).unwrap();
    assert!(!fresh.reset_required);
    assert!(fresh.changes.iter().all(|c| c.op == Op::Upsert));
}

#[test]
fn newest_page_is_served_from_disk_until_restart() {
    let s = store();
    assert!(s.cached_page(ACC, 1, None, 3).unwrap().is_none());
    s.put_page(
        ACC,
        1,
        None,
        3,
        &[msg(30, "c"), msg(20, "b"), msg(10, "a")],
        F,
    )
    .unwrap();
    assert_eq!(
        ids(&s.cached_page(ACC, 1, None, 3).unwrap().unwrap()),
        vec![30, 20, 10]
    );
    assert_eq!(
        ids(&s.cached_page(ACC, 1, None, 2).unwrap().unwrap()),
        vec![30, 20]
    );
    // Older than the range: unknown.
    assert!(s.cached_page(ACC, 1, Some(10), 3).unwrap().is_none());
    // A live message extends a head range.
    s.upsert_message(ACC, 1, &msg(40, "d"), true).unwrap();
    assert_eq!(
        ids(&s.cached_page(ACC, 1, None, 2).unwrap().unwrap()),
        vec![40, 30]
    );
    // After a restart the head is not trusted.
    s.reset_heads().unwrap();
    assert!(s.cached_page(ACC, 1, None, 2).unwrap().is_none());
    // ... but older pages inside the range still are.
    assert_eq!(
        ids(&s.cached_page(ACC, 1, Some(40), 2).unwrap().unwrap()),
        vec![30, 20]
    );
}

#[test]
fn older_pages_merge_and_reach_the_start() {
    let s = store();
    s.put_page(ACC, 1, None, 2, &[msg(50, "e"), msg(40, "d")], F)
        .unwrap();
    s.put_page(ACC, 1, Some(40), 2, &[msg(30, "c"), msg(20, "b")], F)
        .unwrap();
    assert_eq!(
        s.range(ACC, 1).unwrap().unwrap(),
        Range {
            lo: 20,
            hi: 50,
            head: true
        }
    );
    // Short page: the start of the chat.
    s.put_page(ACC, 1, Some(20), 2, &[msg(10, "a")], F).unwrap();
    assert_eq!(s.range(ACC, 1).unwrap().unwrap().lo, 0);
    // Now any page is complete, even a short one at the start.
    assert_eq!(
        ids(&s.cached_page(ACC, 1, Some(20), 5).unwrap().unwrap()),
        vec![10]
    );
    assert_eq!(
        ids(&s.cached_page(ACC, 1, Some(45), 2).unwrap().unwrap()),
        vec![40, 30]
    );
}

#[test]
fn a_gap_resets_the_head_range() {
    let s = store();
    s.put_page(ACC, 1, None, 2, &[msg(20, "b"), msg(10, "a")], F)
        .unwrap();
    s.reset_heads().unwrap();
    // Many messages later, the newest page no longer touches the old range.
    s.put_page(ACC, 1, None, 2, &[msg(90, "y"), msg(80, "x")], F)
        .unwrap();
    assert_eq!(
        s.range(ACC, 1).unwrap().unwrap(),
        Range {
            lo: 80,
            hi: 90,
            head: true
        }
    );
    assert!(s.cached_page(ACC, 1, Some(80), 2).unwrap().is_none());
}

#[test]
fn refetch_tombstones_messages_deleted_upstream() {
    let s = store();
    s.put_page(
        ACC,
        1,
        None,
        3,
        &[msg(30, "c"), msg(20, "b"), msg(10, "a")],
        F,
    )
    .unwrap();
    let changes = s
        .put_page(
            ACC,
            1,
            None,
            3,
            &[msg(30, "c2"), msg(10, "a"), msg(5, "z")],
            F,
        )
        .unwrap();
    let deleted: Vec<_> = changes
        .iter()
        .filter(|c| c.op == Op::Delete)
        .map(|c| c.message_id)
        .collect();
    assert_eq!(deleted, vec![Some(20)]);
    let edited: Vec<_> = changes
        .iter()
        .filter(|c| c.op == Op::Upsert)
        .map(|c| c.message_id)
        .collect();
    assert_eq!(edited, vec![Some(30), Some(5)]);
    assert_eq!(
        ids(&s.cached_page(ACC, 1, None, 3).unwrap().unwrap()),
        vec![30, 10, 5]
    );
}

#[test]
fn deletes_without_chat_skip_channels() {
    let s = store();
    let channel = -1_001_234_567_890;
    s.put_page(ACC, 7, None, 50, &[msg(100, "user chat")], F)
        .unwrap();
    s.put_page(ACC, channel, None, 50, &[msg(100, "channel post")], F)
        .unwrap();
    let changes = s.delete_messages(ACC, None, &[100]).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].chat_id, 7);
    assert_eq!(
        ids(&s.cached_page(ACC, channel, None, 50).unwrap().unwrap()),
        vec![100]
    );
    // 101 is not stored, but the chat is known: the deletion is kept too.
    let c = s.delete_messages(ACC, Some(channel), &[100, 101]).unwrap();
    assert_eq!(c.len(), 2);
}

#[test]
fn patch_edits_message_and_chat() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1)]).unwrap();
    s.put_page(ACC, 1, None, 50, &[msg(10, "old")], F).unwrap();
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
    let rows: Vec<MessageRow> = (1..=MAX_MESSAGES_PER_CHAT + 10)
        .rev()
        .map(|i| msg(i, "m"))
        .collect();
    s.put_page(ACC, 1, None, rows.len() + 1, &rows, F).unwrap();
    let r = s.range(ACC, 1).unwrap().unwrap();
    assert_eq!(r.lo, 11);
    assert!(s.cached_page(ACC, 1, Some(11), 5).unwrap().is_none());
    assert_eq!(
        ids(&s.cached_page(ACC, 1, Some(16), 5).unwrap().unwrap()),
        vec![15, 14, 13, 12, 11]
    );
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
        s.upsert_chats(ACC, &[chat(1, "very secret title", 1)])
            .unwrap();
        s.put_page(ACC, 1, None, 50, &[msg(10, "very secret text")], F)
            .unwrap();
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

#[test]
fn a_schema_change_rebuilds_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let epoch;
    {
        let s = Store::open(&path, &KEY).unwrap();
        epoch = s.epoch().to_string();
        s.upsert_chats(ACC, &[chat(1, "a", 1)]).unwrap();
        meta_set(&s.lock().unwrap(), "schema", "1").unwrap();
    }
    let s = Store::open(&path, &KEY).unwrap();
    assert_ne!(s.epoch(), epoch);
    assert!(s.chats(ACC).unwrap().is_empty());
    assert_eq!(s.seq().unwrap(), 0);
}

#[test]
fn a_page_does_not_undo_live_writes_made_during_the_fetch() {
    let s = store();
    s.put_page(
        ACC,
        1,
        None,
        3,
        &[msg(30, "c"), msg(20, "b"), msg(10, "a")],
        F,
    )
    .unwrap();
    let fence = s.seq().unwrap();
    // While the provider is asked: a new message and an edit arrive live.
    s.upsert_message(ACC, 1, &msg(40, "d"), true).unwrap();
    s.patch_message(ACC, 1, 30, |m| {
        m["text"] = json!("c-edited");
        true
    })
    .unwrap();
    // The page was read before both.
    let changes = s
        .put_page(
            ACC,
            1,
            None,
            3,
            &[msg(30, "c"), msg(20, "b"), msg(10, "a")],
            fence,
        )
        .unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    let page = s.cached_page(ACC, 1, None, 4).unwrap().unwrap();
    assert_eq!(ids(&page), vec![40, 30, 20, 10]);
    assert_eq!(page[1]["text"], "c-edited");
}

#[test]
fn a_listing_does_not_drop_chats_added_during_the_fetch() {
    let s = store();
    s.replace_chats(ACC, &[chat(1, "a", 1)], F).unwrap();
    let fence = s.seq().unwrap();
    s.upsert_chats(ACC, &[chat(2, "new", 2)]).unwrap();
    s.patch_chat(ACC, 1, |row| {
        row.sort = 9;
        true
    })
    .unwrap();
    let changes = s.replace_chats(ACC, &[chat(1, "a", 1)], fence).unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    let order: Vec<i64> = s.chats(ACC).unwrap().iter().map(|c| c.chat_id).collect();
    assert_eq!(order, vec![1, 2]);
    assert_eq!(s.chat(ACC, 1).unwrap().unwrap().sort, 9);
}

#[test]
fn the_newest_page_reconciles_rows_above_it() {
    let s = store();
    s.put_page(ACC, 1, None, 2, &[msg(50, "e"), msg(40, "d")], F)
        .unwrap();
    // 50 was deleted upstream; the newest page now ends at 40.
    let changes = s
        .put_page(ACC, 1, None, 2, &[msg(40, "d"), msg(30, "c")], F)
        .unwrap();
    let deleted: Vec<_> = changes
        .iter()
        .filter(|c| c.op == Op::Delete)
        .map(|c| c.message_id)
        .collect();
    assert_eq!(deleted, vec![Some(50)]);
    assert_eq!(
        ids(&s.cached_page(ACC, 1, None, 2).unwrap().unwrap()),
        vec![40, 30]
    );
    // An empty newest page: the chat has no messages left.
    let changes = s.put_page(ACC, 1, None, 2, &[], F).unwrap();
    assert_eq!(changes.iter().filter(|c| c.op == Op::Delete).count(), 2);
}

#[test]
fn deletions_of_unstored_messages_still_reach_clients() {
    let s = store();
    // Unknown chat, unknown account: nothing to tell anyone.
    assert!(s.delete_messages(ACC, Some(5), &[1]).unwrap().is_empty());
    assert!(s.delete_messages(ACC, None, &[1]).unwrap().is_empty());
    s.replace_chats(ACC, &[chat(5, "a", 1)], F).unwrap();
    // Known chat, message not stored (trimmed or never fetched).
    let c = s.delete_messages(ACC, Some(5), &[7]).unwrap();
    assert_eq!(
        (c.len(), c[0].chat_id, c[0].message_id, c[0].op),
        (1, 5, Some(7), Op::Delete)
    );
    // Repeating it changes nothing.
    assert!(s.delete_messages(ACC, Some(5), &[7]).unwrap().is_empty());
    // Account-wide, no stored copy: a chat 0 tombstone.
    let c = s.delete_messages(ACC, None, &[8]).unwrap();
    assert_eq!((c.len(), c[0].chat_id, c[0].message_id), (1, 0, Some(8)));
    let page = s.changes_since(&accounts(), 0, None, 50).unwrap();
    assert!(page
        .changes
        .iter()
        .any(|c| c.chat_id == 0 && c.message_id == Some(8) && c.op == Op::Delete));
}

#[test]
fn trim_counts_only_live_rows_and_keeps_tombstones() {
    let s = store();
    let rows: Vec<MessageRow> = (1..=MAX_MESSAGES_PER_CHAT)
        .rev()
        .map(|i| msg(i, "m"))
        .collect();
    s.put_page(ACC, 1, None, rows.len() + 1, &rows, F).unwrap();
    s.delete_messages(ACC, Some(1), &[MAX_MESSAGES_PER_CHAT])
        .unwrap();
    // One live row less than the cap: a new message trims nothing.
    s.upsert_message(ACC, 1, &msg(MAX_MESSAGES_PER_CHAT + 1, "n"), true)
        .unwrap();
    assert_eq!(s.range(ACC, 1).unwrap().unwrap().lo, 0);
    // The next one trims the oldest live row; the tombstone stays.
    s.upsert_message(ACC, 1, &msg(MAX_MESSAGES_PER_CHAT + 2, "n"), true)
        .unwrap();
    assert_eq!(s.range(ACC, 1).unwrap().unwrap().lo, 2);
    let page = s.changes_since(&accounts(), 0, None, 10_000).unwrap();
    assert!(page
        .changes
        .iter()
        .any(|c| c.message_id == Some(MAX_MESSAGES_PER_CHAT) && c.op == Op::Delete));
}

#[test]
fn a_chat_removed_and_listed_again_resets_its_history_for_old_cursors() {
    let s = store();
    s.replace_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2)], F)
        .unwrap();
    s.put_page(ACC, 2, None, 50, &[msg(10, "old")], F).unwrap();
    let since = s.seq().unwrap();
    s.replace_chats(ACC, &[chat(1, "a", 1)], F).unwrap(); // chat 2 removed
    let removed_at = s.seq().unwrap();
    s.replace_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 3)], F)
        .unwrap(); // back
    let epoch = s.cursor_epoch(&accounts()).unwrap();
    let page = s
        .changes_since(&accounts(), since, Some(&epoch), 50)
        .unwrap();
    let seen: Vec<_> = page
        .changes
        .iter()
        .map(|c| (c.seq, c.chat_id, c.op))
        .collect();
    assert_eq!(
        seen,
        vec![(removed_at, 2, Op::Delete), (removed_at + 1, 2, Op::Upsert)]
    );
    // A cursor past the removal sees only the new row.
    let page = s
        .changes_since(&accounts(), removed_at, Some(&epoch), 50)
        .unwrap();
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.changes[0].op, Op::Upsert);
}

#[test]
fn an_empty_listing_counts_as_listed_until_purge() {
    let s = store();
    assert!(!s.has_chats(ACC).unwrap());
    s.replace_chats(ACC, &[], F).unwrap();
    assert!(s.has_chats(ACC).unwrap());
    assert_eq!(s.accounts().unwrap(), vec![ACC.to_string()]);
    s.purge_account(ACC).unwrap();
    assert!(!s.has_chats(ACC).unwrap());
    assert!(s.accounts().unwrap().is_empty());
}

#[test]
fn fetches_fenced_before_a_purge_are_dropped() {
    let s = store();
    s.replace_chats(ACC, &[chat(1, "a", 1)], F).unwrap();
    let fence = s.seq().unwrap();
    s.purge_account(ACC).unwrap();
    assert!(s
        .replace_chats(ACC, &[chat(1, "a", 1)], fence)
        .unwrap()
        .is_empty());
    assert!(s
        .put_page(ACC, 1, None, 50, &[msg(1, "x")], fence)
        .unwrap()
        .is_empty());
    assert!(s.chats(ACC).unwrap().is_empty());
    // A new session (fence after the purge) writes again.
    let fresh = s.seq().unwrap();
    assert_eq!(
        s.replace_chats(ACC, &[chat(1, "a", 1)], fresh)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_cursor_belongs_to_its_account_set() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1)]).unwrap();
    let p = s.changes_since(&accounts(), 0, None, 10).unwrap();
    assert!(
        !s.changes_since(&accounts(), p.seq, Some(&p.epoch), 10)
            .unwrap()
            .reset_required
    );
    let both = vec![ACC.to_string(), "other".to_string()];
    assert!(
        s.changes_since(&both, p.seq, Some(&p.epoch), 10)
            .unwrap()
            .reset_required
    );
    // Order does not matter.
    let rev = vec!["other".to_string(), ACC.to_string()];
    assert_eq!(
        s.cursor_epoch(&both).unwrap(),
        s.cursor_epoch(&rev).unwrap()
    );
}

#[test]
fn forgetting_one_chat_keeps_the_other_pages() {
    let s = store();
    s.put_page(ACC, 1, None, 2, &[msg(50, "e"), msg(40, "d")], F)
        .unwrap();
    s.put_page(ACC, 2, None, 2, &[msg(9, "x"), msg(8, "y")], F)
        .unwrap();
    s.forget_range(ACC, Some(1)).unwrap();
    assert!(s.cached_page(ACC, 1, None, 2).unwrap().is_none());
    assert!(s.cached_page(ACC, 2, None, 2).unwrap().is_some());
    s.forget_range(ACC, None).unwrap();
    assert!(s.cached_page(ACC, 2, None, 2).unwrap().is_none());
}

#[test]
fn forgotten_ranges_refetch_every_page_once() {
    let s = store();
    s.put_page(ACC, 1, None, 2, &[msg(50, "e"), msg(40, "d")], F)
        .unwrap();
    s.put_page(ACC, 1, Some(40), 2, &[msg(30, "c"), msg(20, "b")], F)
        .unwrap();
    s.forget_ranges().unwrap();
    assert!(s.cached_page(ACC, 1, None, 2).unwrap().is_none());
    assert!(s.cached_page(ACC, 1, Some(40), 2).unwrap().is_none());
    // The rows themselves stay for sync clients.
    assert_eq!(
        s.changes_since(&accounts(), 0, None, 10)
            .unwrap()
            .changes
            .len(),
        4
    );
}

#[test]
fn a_page_fetched_before_its_chat_was_removed_is_dropped() {
    let s = store();
    s.replace_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2)], F)
        .unwrap();
    let fence = s.seq().unwrap();
    s.replace_chats(ACC, &[chat(1, "a", 1)], F).unwrap(); // chat 2 removed
    assert!(s
        .put_page(ACC, 2, None, 50, &[msg(10, "old")], fence)
        .unwrap()
        .is_empty());
    assert!(s.message(ACC, 2, 10).unwrap().is_none());
    // Fetched after the removal: stored.
    let fresh = s.seq().unwrap();
    assert_eq!(
        s.put_page(ACC, 2, None, 50, &[msg(10, "new")], fresh)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_page_fetched_before_the_cache_forgot_it_is_dropped() {
    let s = store();
    s.put_page(ACC, 1, None, 50, &[msg(10, "v1")], F).unwrap();
    let fence = s.seq().unwrap();
    s.forget_range(ACC, Some(1)).unwrap();
    assert!(s
        .put_page(ACC, 1, None, 50, &[msg(10, "stale")], fence)
        .unwrap()
        .is_empty());
    assert!(s.range(ACC, 1).unwrap().is_none());
    // Forgetting the whole account fences every chat of it.
    s.put_page(ACC, 2, None, 50, &[msg(20, "x")], F).unwrap();
    let fence = s.seq().unwrap();
    s.forget_range(ACC, None).unwrap();
    assert!(s
        .put_page(ACC, 2, None, 50, &[msg(20, "stale")], fence)
        .unwrap()
        .is_empty());
    assert!(s.range(ACC, 2).unwrap().is_none());
    // A fetch started afterwards fills the cache again.
    let fresh = s.seq().unwrap();
    s.put_page(ACC, 1, None, 50, &[msg(10, "v2")], fresh)
        .unwrap();
    assert!(s.range(ACC, 1).unwrap().is_some());
    assert_eq!(s.message(ACC, 1, 10).unwrap().unwrap()["text"], "v2");
}

#[test]
fn a_page_does_not_bring_back_a_message_deleted_account_wide() {
    let s = store();
    s.replace_chats(ACC, &[chat(1, "a", 1)], F).unwrap();
    let fence = s.seq().unwrap();
    // Not stored yet: recorded under chat 0.
    s.delete_messages(ACC, None, &[10]).unwrap();
    s.put_page(
        ACC,
        1,
        None,
        50,
        &[msg(11, "kept"), msg(10, "deleted")],
        fence,
    )
    .unwrap();
    assert!(s.message(ACC, 1, 10).unwrap().is_none());
    assert!(s.message(ACC, 1, 11).unwrap().is_some());
    // A channel numbers its own messages: its id 10 is another message.
    let channel = CHANNEL_ID_CEILING - 5;
    s.put_page(ACC, channel, None, 50, &[msg(10, "channel")], fence)
        .unwrap();
    assert!(s.message(ACC, channel, 10).unwrap().is_some());
}

#[test]
fn deletions_are_remembered_for_history_served_without_a_listing() {
    let s = store();
    s.put_page(ACC, 1, None, 50, &[msg(10, "a")], F).unwrap();
    // Id 5 is not stored, but the account served history: a client may hold it.
    let changes = s.delete_messages(ACC, None, &[5]).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].chat_id, 0);
    // A channel that is not listed and whose pages were forgotten on start-up.
    let channel = CHANNEL_ID_CEILING - 5;
    s.put_page(ACC, channel, None, 50, &[msg(10, "c")], F)
        .unwrap();
    s.forget_ranges().unwrap();
    assert_eq!(
        s.delete_messages(ACC, Some(channel), &[3]).unwrap().len(),
        1
    );
    // An account that never served anything records nothing.
    assert!(s.delete_messages("other", None, &[5]).unwrap().is_empty());
}

#[test]
fn resuming_without_an_epoch_resets() {
    let s = store();
    s.upsert_chats(ACC, &[chat(1, "a", 1)]).unwrap();
    let p = s.changes_since(&accounts(), 0, None, 10).unwrap();
    assert!(
        s.changes_since(&accounts(), p.seq, None, 10)
            .unwrap()
            .reset_required
    );
    assert!(
        !s.changes_since(&accounts(), p.seq, Some(&p.epoch), 10)
            .unwrap()
            .reset_required
    );
}

#[test]
fn a_read_that_started_after_a_purge_pages_on_without_a_reset() {
    // Rows written before another member's purge come first in a fresh
    // read; its cursor stays below the purge seq for several pages.
    let both = vec![ACC.to_string(), "other".to_string()];
    let s = store();
    s.replace_chats(ACC, &[chat(1, "a", 1), chat(2, "b", 2), chat(3, "c", 3)], F)
        .unwrap();
    s.replace_chats("other", &[chat(9, "z", 1)], F).unwrap();
    s.purge_account("other").unwrap();
    let fresh = s.seq().unwrap();
    s.replace_chats("other", &[chat(10, "y", 1)], fresh)
        .unwrap();
    let mut since = 0;
    let mut epoch: Option<String> = None;
    let mut seen = Vec::new();
    for _ in 0..10 {
        let page = s.changes_since(&both, since, epoch.as_deref(), 2).unwrap();
        assert!(!page.reset_required, "page after {since} asked for a reset");
        seen.extend(page.changes.iter().map(|c| c.chat_id));
        since = page.seq;
        epoch = Some(page.epoch);
        if !page.has_more {
            break;
        }
    }
    seen.sort_unstable();
    assert_eq!(seen, vec![1, 2, 3, 10]);
}

#[test]
fn a_cursor_from_before_a_purge_resets_after_the_account_returns() {
    let s = store();
    s.replace_chats(ACC, &[chat(1, "a", 1)], F).unwrap();
    let p = s.changes_since(&accounts(), 0, None, 10).unwrap();
    s.purge_account(ACC).unwrap();
    let fresh = s.seq().unwrap();
    s.replace_chats(ACC, &[chat(2, "b", 1)], fresh).unwrap();
    let r = s
        .changes_since(&accounts(), p.seq, Some(&p.epoch), 10)
        .unwrap();
    assert!(r.reset_required);
    // The cursor of the reset page is valid, and another account's purge
    // does not reset it.
    s.purge_account("other").unwrap();
    assert!(
        !s.changes_since(&accounts(), r.seq, Some(&r.epoch), 10)
            .unwrap()
            .reset_required
    );
}
