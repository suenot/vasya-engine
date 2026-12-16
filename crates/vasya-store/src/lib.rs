//! Persistent, encrypted local-first cache for vasya-engine.
//!
//! One SQLite file holds the chat list and recent message pages of every
//! account, plus one global, monotonic change sequence (`seq`). Every write
//! bumps `seq` on the rows it really changes and publishes a [`Change`] on a
//! broadcast channel, so a client can:
//!   1. render from its own cache,
//!   2. ask [`Store::changes_since`] for everything after its last `seq`,
//!   3. follow [`Store::subscribe`] for live changes.
//!
//! Deletions are tombstones (the row stays with `deleted = 1`, payload
//! dropped), so a client that was offline learns about them. [`Store::compact`]
//! purges old tombstones and raises the `floor`; a client behind the floor
//! (or holding another `epoch`) gets `reset_required` and reloads a snapshot.
//!
//! Payloads (chat and message JSON) are sealed with ChaCha20-Poly1305 under a
//! key derived from the profile master key. Ids, dates, seq and flags stay in
//! clear for the indexes. The row identity is the associated data, so a
//! sealed payload cannot be moved to another row. The change-detection hash is
//! keyed too, so it does not reveal short texts.
//!
//! Message pages: per chat the store keeps one contiguous id [`Range`]
//! `[lo, hi]` that it knows completely (`lo = 0`: the start of the chat).
//! `head` means `hi` is the newest message as far as the live update stream
//! knows; it is cleared on start-up, because updates may have been missed
//! while the server was down. Pages inside the range are served from disk.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use sqlite::{Connection, ConnectionThreadSafe, State, Statement, Value};
use tokio::sync::broadcast;

/// Newest messages kept per chat. Older rows are dropped without a change
/// (clients keep their own copies; the server refetches on demand).
pub const MAX_MESSAGES_PER_CHAT: i64 = 3000;
/// Tombstones newer than this many seq steps are kept for offline clients.
pub const TOMBSTONE_KEEP: i64 = 500_000;
/// Chat ids at or below this are channels and supergroups (Bot API `-100…`
/// ids) whose message ids are per chat. All other chats of an account share
/// one message id space, so a deletion there arrives without a chat id.
pub const CHANNEL_ID_CEILING: i64 = -1_000_000_000_000;

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS chats (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT 0,
    sort INTEGER NOT NULL DEFAULT 0,
    hash INTEGER NOT NULL DEFAULT 0,
    data BLOB,
    PRIMARY KEY (account, chat_id)
);
CREATE INDEX IF NOT EXISTS chats_seq ON chats (account, seq);
CREATE TABLE IF NOT EXISTS messages (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    msg_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    date INTEGER NOT NULL DEFAULT 0,
    hash INTEGER NOT NULL DEFAULT 0,
    data BLOB,
    PRIMARY KEY (account, chat_id, msg_id)
);
CREATE INDEX IF NOT EXISTS messages_seq ON messages (account, seq);
CREATE INDEX IF NOT EXISTS messages_id ON messages (account, msg_id);
CREATE TABLE IF NOT EXISTS ranges (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    lo INTEGER NOT NULL,
    hi INTEGER NOT NULL,
    head INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account, chat_id)
);
";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Entity {
    Chat,
    Message,
}

impl Entity {
    fn tag(self) -> &'static str {
        match self {
            Entity::Chat => "chat",
            Entity::Message => "message",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Upsert,
    Delete,
}

/// One row change, in seq order. `data` is the full row (chat or message
/// JSON, the same shape the REST and GraphQL reads return) for upserts and
/// `None` for deletes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub seq: i64,
    pub account_id: String,
    pub entity: Entity,
    pub op: Op,
    pub chat_id: i64,
    pub message_id: Option<i64>,
    pub data: Option<Json>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatRow {
    pub chat_id: i64,
    /// 0 = not pinned; 1 = first pinned chat, 2 = second, ...
    pub pinned: i64,
    /// Order of unpinned chats, newest first: last message date (unix s).
    pub sort: i64,
    pub data: Json,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MessageRow {
    pub id: i64,
    pub date: i64,
    pub data: Json,
}

/// The id interval of one chat that the store holds completely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub lo: i64,
    pub hi: i64,
    pub head: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChangesPage {
    pub changes: Vec<Change>,
    /// Resume point: pass it as `since` next time.
    pub seq: i64,
    pub has_more: bool,
    /// The caller's `since`/`epoch` cannot be continued: reload a snapshot.
    pub reset_required: bool,
    pub epoch: String,
}

pub struct Store {
    conn: Mutex<ConnectionThreadSafe>,
    cipher: ChaCha20Poly1305,
    mac_key: [u8; 32],
    epoch: String,
    tx: broadcast::Sender<Change>,
}

struct Tx<'c> {
    conn: &'c Connection,
    seq: i64,
    changes: Vec<Change>,
}

impl Tx<'_> {
    fn bump(&mut self) -> i64 {
        self.seq += 1;
        self.seq
    }
}

fn int(v: i64) -> Value {
    Value::Integer(v)
}

fn text(v: &str) -> Value {
    Value::String(v.to_string())
}

fn bind_all(st: &mut Statement<'_>, params: &[Value]) -> Result<()> {
    for (i, p) in params.iter().enumerate() {
        st.bind((i + 1, p))?;
    }
    Ok(())
}

fn exec(conn: &Connection, sql: &str, params: &[Value]) -> Result<usize> {
    let mut st = conn.prepare(sql)?;
    bind_all(&mut st, params)?;
    while st.next()? == State::Row {}
    Ok(conn.change_count())
}

fn query<T>(
    conn: &Connection,
    sql: &str,
    params: &[Value],
    mut row: impl FnMut(&Statement<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let mut st = conn.prepare(sql)?;
    bind_all(&mut st, params)?;
    let mut out = Vec::new();
    while st.next()? == State::Row {
        out.push(row(&st)?);
    }
    Ok(out)
}

fn query_one<T>(
    conn: &Connection,
    sql: &str,
    params: &[Value],
    row: impl FnMut(&Statement<'_>) -> Result<T>,
) -> Result<Option<T>> {
    Ok(query(conn, sql, params, row)?.into_iter().next())
}

fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    query_one(conn, "SELECT v FROM meta WHERE k = ?", &[text(key)], |st| {
        Ok(st.read::<String, _>(0)?)
    })
}

fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    exec(
        conn,
        "INSERT INTO meta (k, v) VALUES (?, ?) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
        &[text(key), text(value)],
    )?;
    Ok(())
}

fn meta_i64(conn: &Connection, key: &str) -> Result<i64> {
    Ok(meta_get(conn, key)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn derive(master: &[u8; 32], label: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"vasya-store/v1/");
    h.update(label);
    h.update(master);
    h.finalize().into()
}

fn aad(account: &str, entity: Entity, chat_id: i64, msg_id: i64) -> Vec<u8> {
    format!("{account}\0{}\0{chat_id}\0{msg_id}", entity.tag()).into_bytes()
}

impl Store {
    /// Open (or create) the store file. A file written under another master
    /// key cannot be read, so it is wiped (it is a cache) and gets a new epoch.
    pub fn open(path: impl AsRef<Path>, master_key: &[u8; 32]) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("create store dir")?;
        }
        let conn = Connection::open_thread_safe(path).context("open store")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Self::init(conn, master_key)
    }

    pub fn open_in_memory(master_key: &[u8; 32]) -> Result<Self> {
        Self::init(Connection::open_thread_safe(":memory:")?, master_key)
    }

    fn init(mut conn: ConnectionThreadSafe, master_key: &[u8; 32]) -> Result<Self> {
        conn.set_busy_timeout(5000)?;
        conn.execute(SCHEMA).context("store schema")?;
        let enc_key = derive(master_key, b"enc");
        let mac_key = derive(master_key, b"mac");
        let check = hex(&Sha256::digest(derive(master_key, b"check"))[..8]);
        let epoch = match (meta_get(&conn, "keycheck")?, meta_get(&conn, "epoch")?) {
            (Some(k), Some(e)) if k == check => e,
            (found, _) => {
                if found.is_some() {
                    tracing::warn!("store written under another key: wiping the cache");
                }
                conn.execute(
                    "DELETE FROM chats; DELETE FROM messages; DELETE FROM ranges; DELETE FROM meta;",
                )?;
                let mut raw = [0u8; 8];
                rand::rngs::OsRng.fill_bytes(&mut raw);
                let e = hex(&raw);
                meta_set(&conn, "keycheck", &check)?;
                meta_set(&conn, "epoch", &e)?;
                e
            }
        };
        let (tx, _) = broadcast::channel(4096);
        Ok(Self {
            conn: Mutex::new(conn),
            cipher: ChaCha20Poly1305::new_from_slice(&enc_key).expect("32-byte key"),
            mac_key,
            epoch,
            tx,
        })
    }

    /// Random id of this store file; changes when the file is wiped.
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Live changes after commit. A lagging receiver gets `Lagged` and should
    /// resume with [`Store::changes_since`].
    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.tx.subscribe()
    }

    pub fn seq(&self) -> Result<i64> {
        let conn = self.lock()?;
        meta_i64(&conn, "seq")
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, ConnectionThreadSafe>> {
        self.conn.lock().map_err(|_| anyhow!("store lock poisoned"))
    }

    fn seal(&self, aad: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let sealed = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad })
            .map_err(|_| anyhow!("encrypt failed"))?;
        let mut out = Vec::with_capacity(12 + sealed.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    fn unseal(&self, aad: &[u8], blob: &[u8]) -> Result<Json> {
        if blob.len() < 12 {
            return Err(anyhow!("sealed payload too short"));
        }
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(&blob[..12]), Payload { msg: &blob[12..], aad })
            .map_err(|_| anyhow!("decrypt failed"))?;
        Ok(serde_json::from_slice(&plain)?)
    }

    fn mac(&self, plain: &[u8], extra: &[i64]) -> i64 {
        let mut h = Sha256::new();
        h.update(self.mac_key);
        h.update(plain);
        for x in extra {
            h.update(x.to_le_bytes());
        }
        let d = h.finalize();
        i64::from_le_bytes(d[..8].try_into().expect("8 bytes"))
    }

    /// Run `f` in one write transaction; publish its changes after commit.
    fn write<T>(&self, f: impl FnOnce(&mut Tx<'_>) -> Result<T>) -> Result<(T, Vec<Change>)> {
        let (value, changes) = {
            let guard = self.lock()?;
            let conn: &Connection = &guard;
            conn.execute("BEGIN IMMEDIATE")?;
            let start = match meta_i64(conn, "seq") {
                Ok(s) => s,
                Err(e) => {
                    let _ = conn.execute("ROLLBACK");
                    return Err(e);
                }
            };
            let mut tx = Tx {
                conn,
                seq: start,
                changes: Vec::new(),
            };
            let result = f(&mut tx).and_then(|v| {
                if tx.seq != start {
                    meta_set(conn, "seq", &tx.seq.to_string())?;
                }
                conn.execute("COMMIT")?;
                Ok(v)
            });
            match result {
                Ok(v) => (v, tx.changes),
                Err(e) => {
                    let _ = conn.execute("ROLLBACK");
                    return Err(e);
                }
            }
        };
        for c in &changes {
            let _ = self.tx.send(c.clone());
        }
        Ok((value, changes))
    }

    // --- chats ---------------------------------------------------------------

    fn put_chat(&self, tx: &mut Tx<'_>, account: &str, row: &ChatRow) -> Result<()> {
        let plain = serde_json::to_vec(&row.data)?;
        let hash = self.mac(&plain, &[row.pinned, row.sort]);
        let current = query_one(
            tx.conn,
            "SELECT hash, deleted FROM chats WHERE account = ? AND chat_id = ?",
            &[text(account), int(row.chat_id)],
            |st| Ok((st.read::<i64, _>(0)?, st.read::<i64, _>(1)?)),
        )?;
        if current == Some((hash, 0)) {
            return Ok(());
        }
        let seq = tx.bump();
        let blob = self.seal(&aad(account, Entity::Chat, row.chat_id, 0), &plain)?;
        exec(
            tx.conn,
            "INSERT INTO chats (account, chat_id, seq, deleted, pinned, sort, hash, data)
             VALUES (?, ?, ?, 0, ?, ?, ?, ?)
             ON CONFLICT (account, chat_id) DO UPDATE SET seq = excluded.seq, deleted = 0,
                 pinned = excluded.pinned, sort = excluded.sort, hash = excluded.hash,
                 data = excluded.data",
            &[
                text(account),
                int(row.chat_id),
                int(seq),
                int(row.pinned),
                int(row.sort),
                int(hash),
                Value::Binary(blob),
            ],
        )?;
        tx.changes.push(Change {
            seq,
            account_id: account.to_string(),
            entity: Entity::Chat,
            op: Op::Upsert,
            chat_id: row.chat_id,
            message_id: None,
            data: Some(row.data.clone()),
        });
        Ok(())
    }

    fn drop_chat(&self, tx: &mut Tx<'_>, account: &str, chat_id: i64) -> Result<()> {
        let seq = tx.seq + 1;
        let n = exec(
            tx.conn,
            "UPDATE chats SET seq = ?, deleted = 1, hash = 0, data = NULL
             WHERE account = ? AND chat_id = ? AND deleted = 0",
            &[int(seq), text(account), int(chat_id)],
        )?;
        if n == 0 {
            return Ok(());
        }
        tx.bump();
        let both = [text(account), int(chat_id)];
        exec(tx.conn, "DELETE FROM messages WHERE account = ? AND chat_id = ?", &both)?;
        exec(tx.conn, "DELETE FROM ranges WHERE account = ? AND chat_id = ?", &both)?;
        tx.changes.push(Change {
            seq,
            account_id: account.to_string(),
            entity: Entity::Chat,
            op: Op::Delete,
            chat_id,
            message_id: None,
            data: None,
        });
        Ok(())
    }

    fn read_chats(&self, conn: &Connection, account: &str, chat_id: Option<i64>) -> Result<Vec<ChatRow>> {
        let (sql, params) = match chat_id {
            Some(id) => (
                "SELECT chat_id, pinned, sort, data FROM chats
                 WHERE account = ? AND chat_id = ? AND deleted = 0",
                vec![text(account), int(id)],
            ),
            None => (
                "SELECT chat_id, pinned, sort, data FROM chats
                 WHERE account = ? AND deleted = 0
                 ORDER BY pinned = 0, pinned, sort DESC, chat_id DESC",
                vec![text(account)],
            ),
        };
        query(conn, sql, &params, |st| {
            let chat_id = st.read::<i64, _>(0)?;
            let blob = st.read::<Vec<u8>, _>(3)?;
            Ok(ChatRow {
                chat_id,
                pinned: st.read::<i64, _>(1)?,
                sort: st.read::<i64, _>(2)?,
                data: self.unseal(&aad(account, Entity::Chat, chat_id, 0), &blob)?,
            })
        })
    }

    /// Upsert chats; rows whose content did not change get no new seq.
    pub fn upsert_chats(&self, account: &str, rows: &[ChatRow]) -> Result<Vec<Change>> {
        Ok(self
            .write(|tx| {
                for row in rows {
                    self.put_chat(tx, account, row)?;
                }
                Ok(())
            })?
            .1)
    }

    /// The full chat list of an account: upsert `rows`, tombstone the rest.
    pub fn replace_chats(&self, account: &str, rows: &[ChatRow]) -> Result<Vec<Change>> {
        Ok(self
            .write(|tx| {
                let keep: HashSet<i64> = rows.iter().map(|r| r.chat_id).collect();
                let present = query(
                    tx.conn,
                    "SELECT chat_id FROM chats WHERE account = ? AND deleted = 0",
                    &[text(account)],
                    |st| Ok(st.read::<i64, _>(0)?),
                )?;
                for row in rows {
                    self.put_chat(tx, account, row)?;
                }
                for id in present.into_iter().filter(|id| !keep.contains(id)) {
                    self.drop_chat(tx, account, id)?;
                }
                Ok(())
            })?
            .1)
    }

    pub fn delete_chats(&self, account: &str, chat_ids: &[i64]) -> Result<Vec<Change>> {
        Ok(self
            .write(|tx| {
                for id in chat_ids {
                    self.drop_chat(tx, account, *id)?;
                }
                Ok(())
            })?
            .1)
    }

    /// Read-modify-write one chat. `f` returns whether it changed the row.
    pub fn patch_chat(
        &self,
        account: &str,
        chat_id: i64,
        f: impl FnOnce(&mut ChatRow) -> bool,
    ) -> Result<Option<Change>> {
        let (_, changes) = self.write(|tx| {
            let Some(mut row) = self.read_chats(tx.conn, account, Some(chat_id))?.pop() else {
                return Ok(());
            };
            if f(&mut row) {
                self.put_chat(tx, account, &row)?;
            }
            Ok(())
        })?;
        Ok(changes.into_iter().next())
    }

    /// Live chat list, pinned first (in pin order), then newest first.
    pub fn chats(&self, account: &str) -> Result<Vec<ChatRow>> {
        let conn = self.lock()?;
        self.read_chats(&conn, account, None)
    }

    pub fn chat(&self, account: &str, chat_id: i64) -> Result<Option<ChatRow>> {
        let conn = self.lock()?;
        Ok(self.read_chats(&conn, account, Some(chat_id))?.pop())
    }

    /// Whether any chat list (even an empty one after deletions) was stored.
    pub fn has_chats(&self, account: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(query_one(
            &conn,
            "SELECT 1 FROM chats WHERE account = ? LIMIT 1",
            &[text(account)],
            |_| Ok(()),
        )?
        .is_some())
    }

    // --- messages --------------------------------------------------------------

    fn put_message(&self, tx: &mut Tx<'_>, account: &str, chat_id: i64, row: &MessageRow) -> Result<()> {
        let plain = serde_json::to_vec(&row.data)?;
        let hash = self.mac(&plain, &[row.date]);
        let current = query_one(
            tx.conn,
            "SELECT hash, deleted FROM messages WHERE account = ? AND chat_id = ? AND msg_id = ?",
            &[text(account), int(chat_id), int(row.id)],
            |st| Ok((st.read::<i64, _>(0)?, st.read::<i64, _>(1)?)),
        )?;
        if current == Some((hash, 0)) {
            return Ok(());
        }
        let seq = tx.bump();
        let blob = self.seal(&aad(account, Entity::Message, chat_id, row.id), &plain)?;
        exec(
            tx.conn,
            "INSERT INTO messages (account, chat_id, msg_id, seq, deleted, date, hash, data)
             VALUES (?, ?, ?, ?, 0, ?, ?, ?)
             ON CONFLICT (account, chat_id, msg_id) DO UPDATE SET seq = excluded.seq,
                 deleted = 0, date = excluded.date, hash = excluded.hash, data = excluded.data",
            &[
                text(account),
                int(chat_id),
                int(row.id),
                int(seq),
                int(row.date),
                int(hash),
                Value::Binary(blob),
            ],
        )?;
        tx.changes.push(Change {
            seq,
            account_id: account.to_string(),
            entity: Entity::Message,
            op: Op::Upsert,
            chat_id,
            message_id: Some(row.id),
            data: Some(row.data.clone()),
        });
        Ok(())
    }

    fn drop_message(&self, tx: &mut Tx<'_>, account: &str, chat_id: i64, id: i64) -> Result<()> {
        let seq = tx.seq + 1;
        let n = exec(
            tx.conn,
            "UPDATE messages SET seq = ?, deleted = 1, hash = 0, data = NULL
             WHERE account = ? AND chat_id = ? AND msg_id = ? AND deleted = 0",
            &[int(seq), text(account), int(chat_id), int(id)],
        )?;
        if n == 0 {
            return Ok(());
        }
        tx.bump();
        tx.changes.push(Change {
            seq,
            account_id: account.to_string(),
            entity: Entity::Message,
            op: Op::Delete,
            chat_id,
            message_id: Some(id),
            data: None,
        });
        Ok(())
    }

    fn get_range(conn: &Connection, account: &str, chat_id: i64) -> Result<Option<Range>> {
        query_one(
            conn,
            "SELECT lo, hi, head FROM ranges WHERE account = ? AND chat_id = ?",
            &[text(account), int(chat_id)],
            |st| {
                Ok(Range {
                    lo: st.read::<i64, _>(0)?,
                    hi: st.read::<i64, _>(1)?,
                    head: st.read::<i64, _>(2)? != 0,
                })
            },
        )
    }

    fn set_range(conn: &Connection, account: &str, chat_id: i64, r: Range) -> Result<()> {
        exec(
            conn,
            "INSERT INTO ranges (account, chat_id, lo, hi, head) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (account, chat_id) DO UPDATE SET lo = excluded.lo, hi = excluded.hi,
                 head = excluded.head",
            &[text(account), int(chat_id), int(r.lo), int(r.hi), int(r.head as i64)],
        )?;
        Ok(())
    }

    /// Keep the newest [`MAX_MESSAGES_PER_CHAT`] rows; raise the range floor.
    fn trim(&self, tx: &mut Tx<'_>, account: &str, chat_id: i64) -> Result<()> {
        let cut = query_one(
            tx.conn,
            "SELECT msg_id FROM messages WHERE account = ? AND chat_id = ?
             ORDER BY msg_id DESC LIMIT 1 OFFSET ?",
            &[text(account), int(chat_id), int(MAX_MESSAGES_PER_CHAT - 1)],
            |st| Ok(st.read::<i64, _>(0)?),
        )?;
        let Some(cut) = cut else { return Ok(()) };
        exec(
            tx.conn,
            "DELETE FROM messages WHERE account = ? AND chat_id = ? AND msg_id < ?",
            &[text(account), int(chat_id), int(cut)],
        )?;
        if let Some(mut r) = Self::get_range(tx.conn, account, chat_id)? {
            if r.lo < cut {
                r.lo = cut;
                if r.hi < r.lo {
                    r.hi = r.lo;
                }
                Self::set_range(tx.conn, account, chat_id, r)?;
            }
        }
        Ok(())
    }

    /// Store one page fetched from the provider: `before = None` is the newest
    /// page, `Some(x)` the page of ids below `x` (Telegram `offset_id`).
    /// Rows the provider no longer returns inside the covered interval were
    /// deleted there and become tombstones. Extends the chat's [`Range`].
    pub fn put_page(
        &self,
        account: &str,
        chat_id: i64,
        before: Option<i64>,
        limit: usize,
        rows: &[MessageRow],
    ) -> Result<Vec<Change>> {
        Ok(self
            .write(|tx| {
                let ids: HashSet<i64> = rows.iter().map(|r| r.id).collect();
                let min = rows.iter().map(|r| r.id).min();
                let max = rows.iter().map(|r| r.id).max();
                let hi_cov = match before {
                    None => max.unwrap_or(0),
                    Some(b) => b - 1,
                };
                let lo_cov = if rows.len() < limit.max(1) {
                    0
                } else {
                    min.unwrap_or(0)
                };
                for row in rows {
                    self.put_message(tx, account, chat_id, row)?;
                }
                if hi_cov >= lo_cov {
                    let present = query(
                        tx.conn,
                        "SELECT msg_id FROM messages WHERE account = ? AND chat_id = ?
                         AND deleted = 0 AND msg_id BETWEEN ? AND ?",
                        &[text(account), int(chat_id), int(lo_cov), int(hi_cov)],
                        |st| Ok(st.read::<i64, _>(0)?),
                    )?;
                    for id in present.into_iter().filter(|id| !ids.contains(id)) {
                        self.drop_message(tx, account, chat_id, id)?;
                    }
                }
                let newest = before.is_none();
                let next = match Self::get_range(tx.conn, account, chat_id)? {
                    Some(c) if lo_cov <= c.hi.saturating_add(1) && c.lo <= hi_cov.saturating_add(1) => Range {
                        lo: c.lo.min(lo_cov),
                        hi: c.hi.max(hi_cov),
                        head: c.head || newest,
                    },
                    Some(c) if !newest => c,
                    _ => Range {
                        lo: lo_cov,
                        hi: hi_cov,
                        head: newest,
                    },
                };
                Self::set_range(tx.conn, account, chat_id, next)?;
                self.trim(tx, account, chat_id)?;
                Ok(())
            })?
            .1)
    }

    /// A page served from disk, newest first, or `None` when the store does
    /// not hold that page completely (fetch it and call [`Store::put_page`]).
    /// The newest page needs `head`: after a restart it is fetched once.
    pub fn cached_page(
        &self,
        account: &str,
        chat_id: i64,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Option<Vec<Json>>> {
        let conn = self.lock()?;
        let Some(r) = Self::get_range(&conn, account, chat_id)? else {
            return Ok(None);
        };
        let upper = match before {
            None if r.head => i64::MAX,
            None => return Ok(None),
            Some(b) if b - 1 >= r.lo && (b - 1 <= r.hi || r.head) => b - 1,
            Some(_) => return Ok(None),
        };
        let rows = query(
            &conn,
            "SELECT msg_id, data FROM messages WHERE account = ? AND chat_id = ? AND deleted = 0
             AND msg_id >= ? AND msg_id <= ? ORDER BY msg_id DESC LIMIT ?",
            &[text(account), int(chat_id), int(r.lo), int(upper), int(limit as i64)],
            |st| {
                let id = st.read::<i64, _>(0)?;
                let blob = st.read::<Vec<u8>, _>(1)?;
                self.unseal(&aad(account, Entity::Message, chat_id, id), &blob)
            },
        )?;
        if rows.len() >= limit || r.lo == 0 {
            Ok(Some(rows))
        } else {
            Ok(None)
        }
    }

    /// Upsert one message. `live`: it came from the update stream (or our
    /// own send), so a head range grows to include it.
    pub fn upsert_message(&self, account: &str, chat_id: i64, row: &MessageRow, live: bool) -> Result<Vec<Change>> {
        Ok(self
            .write(|tx| {
                self.put_message(tx, account, chat_id, row)?;
                if live {
                    if let Some(mut r) = Self::get_range(tx.conn, account, chat_id)? {
                        if r.head && row.id > r.hi {
                            r.hi = row.id;
                            Self::set_range(tx.conn, account, chat_id, r)?;
                        }
                    }
                }
                self.trim(tx, account, chat_id)?;
                Ok(())
            })?
            .1)
    }

    /// Read-modify-write one stored message; `f` returns whether it changed.
    pub fn patch_message(
        &self,
        account: &str,
        chat_id: i64,
        id: i64,
        f: impl FnOnce(&mut Json) -> bool,
    ) -> Result<Option<Change>> {
        let (_, changes) = self.write(|tx| {
            let row = query_one(
                tx.conn,
                "SELECT date, data FROM messages WHERE account = ? AND chat_id = ? AND msg_id = ?
                 AND deleted = 0",
                &[text(account), int(chat_id), int(id)],
                |st| Ok((st.read::<i64, _>(0)?, st.read::<Vec<u8>, _>(1)?)),
            )?;
            let Some((date, blob)) = row else { return Ok(()) };
            let mut data = self.unseal(&aad(account, Entity::Message, chat_id, id), &blob)?;
            if f(&mut data) {
                self.put_message(tx, account, chat_id, &MessageRow { id, date, data })?;
            }
            Ok(())
        })?;
        Ok(changes.into_iter().next())
    }

    /// Tombstone messages. `chat_id = None`: the ids are account-wide
    /// (Telegram users and basic groups), so every non-channel chat is searched.
    pub fn delete_messages(&self, account: &str, chat_id: Option<i64>, ids: &[i64]) -> Result<Vec<Change>> {
        Ok(self
            .write(|tx| {
                for &id in ids {
                    let chats = match chat_id {
                        Some(c) => vec![c],
                        None => query(
                            tx.conn,
                            "SELECT chat_id FROM messages WHERE account = ? AND msg_id = ?
                             AND chat_id > ? AND deleted = 0",
                            &[text(account), int(id), int(CHANNEL_ID_CEILING)],
                            |st| Ok(st.read::<i64, _>(0)?),
                        )?,
                    };
                    for c in chats {
                        self.drop_message(tx, account, c, id)?;
                    }
                }
                Ok(())
            })?
            .1)
    }

    pub fn range(&self, account: &str, chat_id: i64) -> Result<Option<Range>> {
        let conn = self.lock()?;
        Self::get_range(&conn, account, chat_id)
    }

    /// Forget every `head` flag: call on start-up, before the update pumps
    /// run, because updates may have been missed while the server was down.
    pub fn reset_heads(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute("UPDATE ranges SET head = 0")?;
        Ok(())
    }

    /// Remove everything of one account (logout). Emits no changes: the
    /// account's clients drop their cache with the account.
    pub fn purge_account(&self, account: &str) -> Result<()> {
        let conn = self.lock()?;
        for table in ["chats", "messages", "ranges"] {
            exec(&conn, &format!("DELETE FROM {table} WHERE account = ?"), &[text(account)])?;
        }
        Ok(())
    }

    // --- sync ------------------------------------------------------------------

    /// Changes with `seq > since` for the given accounts, oldest first.
    /// `epoch`: the epoch the caller's `since` belongs to (None = fresh).
    pub fn changes_since(
        &self,
        accounts: &[String],
        since: i64,
        epoch: Option<&str>,
        limit: usize,
    ) -> Result<ChangesPage> {
        let conn = self.lock()?;
        let now = meta_i64(&conn, "seq")?;
        let floor = meta_i64(&conn, "floor")?;
        let reset = since < 0
            || since > now
            || (since > 0 && since < floor)
            || epoch.is_some_and(|e| e != self.epoch);
        if reset || accounts.is_empty() {
            return Ok(ChangesPage {
                changes: Vec::new(),
                seq: if reset { now } else { since },
                has_more: false,
                reset_required: reset,
                epoch: self.epoch.clone(),
            });
        }
        let marks = (0..accounts.len())
            .map(|i| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT seq, account, 0, chat_id, 0, deleted, data FROM chats
               WHERE seq > ?1 AND account IN ({marks})
             UNION ALL
             SELECT seq, account, 1, chat_id, msg_id, deleted, data FROM messages
               WHERE seq > ?1 AND account IN ({marks})
             ORDER BY 1 LIMIT ?2"
        );
        let mut params = vec![int(since), int(limit as i64 + 1)];
        params.extend(accounts.iter().map(|a| text(a)));
        let mut changes = query(&conn, &sql, &params, |st| {
            let account = st.read::<String, _>(1)?;
            let is_msg = st.read::<i64, _>(2)? == 1;
            let chat_id = st.read::<i64, _>(3)?;
            let msg_id = st.read::<i64, _>(4)?;
            let deleted = st.read::<i64, _>(5)? != 0;
            let entity = if is_msg { Entity::Message } else { Entity::Chat };
            let data = if deleted {
                None
            } else {
                let blob = st.read::<Vec<u8>, _>(6)?;
                Some(self.unseal(&aad(&account, entity, chat_id, msg_id), &blob)?)
            };
            Ok(Change {
                seq: st.read::<i64, _>(0)?,
                account_id: account,
                entity,
                op: if deleted { Op::Delete } else { Op::Upsert },
                chat_id,
                message_id: is_msg.then_some(msg_id),
                data,
            })
        })?;
        let has_more = changes.len() > limit;
        changes.truncate(limit);
        let seq = if has_more {
            changes.last().map(|c| c.seq).unwrap_or(since)
        } else {
            now
        };
        Ok(ChangesPage {
            changes,
            seq,
            has_more,
            reset_required: false,
            epoch: self.epoch.clone(),
        })
    }

    /// Purge tombstones older than `keep` seq steps and raise the floor.
    /// Returns the number of purged rows.
    pub fn compact(&self, keep: i64) -> Result<usize> {
        let conn = self.lock()?;
        let now = meta_i64(&conn, "seq")?;
        let floor = now - keep;
        if floor <= meta_i64(&conn, "floor")? {
            return Ok(0);
        }
        let mut purged = 0;
        for table in ["chats", "messages"] {
            purged += exec(
                &conn,
                &format!("DELETE FROM {table} WHERE deleted = 1 AND seq <= ?"),
                &[int(floor)],
            )?;
        }
        meta_set(&conn, "floor", &floor.to_string())?;
        Ok(purged)
    }
}


#[cfg(test)]
mod tests;
