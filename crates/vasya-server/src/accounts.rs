//! Account ownership: which user owns which telegram account.
//!
//! Per-user isolation is mandatory — every /accounts/{acc}/... route checks
//! ownership here. Semantics mirror the sync backend's `ensure_account_access`:
//! an unowned account is claimed by the first user to touch it
//! (self-provisioning), an account owned by someone else is a 403.
//!
//! Persistence is a JSON file in the data dir so embedded-local mode needs
//! no database. A Postgres-backed implementation can replace this for large
//! multi-user deployments (task #7 adds agent keys alongside).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};

use crate::error::ApiError;

/// Ids that are never real account ids, so they are never claimed: strings a
/// client produces when it formats a missing id ("None" from Python or Rust
/// Debug; "null", "undefined", "NaN" from JavaScript), and malformed ids that
/// no session could have (account ids are at most 128 ASCII letters, digits,
/// `-` and `_`). A claim of a malformed id could not be logged out.
fn is_placeholder_id(account_id: &str) -> bool {
    account_id.is_empty()
        || account_id.len() > 128
        || !account_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || matches!(
            account_id.to_ascii_lowercase().as_str(),
            "none" | "null" | "undefined" | "nan"
        )
}

pub struct AccountStore {
    path: PathBuf,
    owners: Mutex<HashMap<String, String>>, // account_id -> user_id
    pending: Mutex<HashMap<String, String>>, // transient QR login reservations
    /// Runs before an unowned account id gets an owner: data cached for an
    /// earlier holder of the id must not reach the new one.
    on_claim: OnceLock<ClaimHook>,
}

type ClaimHook = Box<dyn Fn(&str) -> Result<()> + Send + Sync>;

impl AccountStore {
    /// Loads the store from `path`, starting empty when the file is absent.
    pub fn open(path: PathBuf) -> Result<Self> {
        let mut owners: HashMap<String, String> = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).context("accounts file is malformed")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e).context("failed to read accounts file"),
        };
        let store = Self {
            path,
            owners: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            on_claim: OnceLock::new(),
        };
        // Older builds claimed placeholder ids such as "None" and malformed
        // ids; drop them.
        let before = owners.len();
        owners.retain(|account_id, _| !is_placeholder_id(account_id));
        if owners.len() != before {
            tracing::warn!(
                dropped = before - owners.len(),
                "dropping placeholder account ids"
            );
            store.persist(&owners)?;
        }
        *store.owners.lock().unwrap() = owners;
        Ok(store)
    }

    fn persist(&self, owners: &HashMap<String, String>) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(owners)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Set the hook that clears an account id's leftovers before a claim.
    /// A failing hook refuses the claim.
    pub fn on_claim(&self, hook: impl Fn(&str) -> Result<()> + Send + Sync + 'static) {
        let _ = self.on_claim.set(Box::new(hook));
    }

    fn before_claim(&self, account_id: &str) -> Result<(), ApiError> {
        match self.on_claim.get() {
            Some(hook) => hook(account_id).map_err(ApiError::internal),
            None => Ok(()),
        }
    }

    /// Claim-on-first-touch ownership check.
    pub fn ensure_access(&self, user_id: &str, account_id: &str) -> Result<(), ApiError> {
        let pending = self.pending.lock().unwrap();
        if pending.contains_key(account_id) {
            return Err(ApiError::BadRequest("Account authorization pending".into()));
        }
        let mut owners = self.owners.lock().unwrap();
        match owners.get(account_id) {
            Some(owner) if owner == user_id => Ok(()),
            Some(_) => Err(ApiError::Forbidden(
                "This account belongs to another user".into(),
            )),
            None if is_placeholder_id(account_id) => {
                Err(ApiError::BadRequest("not an account id".into()))
            }
            None => {
                self.before_claim(account_id)?;
                owners.insert(account_id.to_string(), user_id.to_string());
                self.persist(&owners).map_err(ApiError::internal)?;
                Ok(())
            }
        }
    }

    /// Reserve a new QR login before any account route can claim its ID.
    pub fn reserve_pending(&self, user_id: &str, account_id: &str) -> Result<(), ApiError> {
        let mut pending = self.pending.lock().unwrap();
        let owners = self.owners.lock().unwrap();
        if pending.contains_key(account_id) || owners.contains_key(account_id) {
            return Err(ApiError::BadRequest("Account ID already exists".into()));
        }
        pending.insert(account_id.to_string(), user_id.to_string());
        Ok(())
    }

    pub fn is_pending_owner(&self, user_id: &str, account_id: &str) -> bool {
        self.pending
            .lock()
            .unwrap()
            .get(account_id)
            .map(String::as_str)
            == Some(user_id)
    }

    /// Persist ownership before the authenticated Telegram session is exposed.
    pub fn promote_pending(&self, user_id: &str, account_id: &str) -> Result<(), ApiError> {
        let mut pending = self.pending.lock().unwrap();
        let mut owners = self.owners.lock().unwrap();
        if owners.get(account_id).map(String::as_str) == Some(user_id) {
            return Ok(());
        }
        if pending.get(account_id).map(String::as_str) != Some(user_id) {
            return Err(ApiError::NotFound("QR login session not found".into()));
        }
        self.before_claim(account_id)?;
        owners.insert(account_id.to_string(), user_id.to_string());
        if let Err(error) = self.persist(&owners) {
            owners.remove(account_id);
            return Err(ApiError::internal(error));
        }
        pending.remove(account_id);
        Ok(())
    }

    pub fn release_pending(&self, account_id: &str) {
        self.pending.lock().unwrap().remove(account_id);
    }

    /// Whether any user owns the account.
    pub fn is_claimed(&self, account_id: &str) -> bool {
        self.owners.lock().unwrap().contains_key(account_id)
    }

    /// Non-claiming read-only ownership check (event filtering).
    pub fn is_owner(&self, user_id: &str, account_id: &str) -> bool {
        let owners = self.owners.lock().unwrap();
        owners.get(account_id).map(String::as_str) == Some(user_id)
    }

    /// Accounts owned by `user_id`.
    pub fn list_for(&self, user_id: &str) -> Vec<String> {
        let owners = self.owners.lock().unwrap();
        let mut ids: Vec<String> = owners
            .iter()
            .filter(|(_, owner)| owner.as_str() == user_id)
            .map(|(acc, _)| acc.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Drop ownership (after logout/account removal).
    pub fn release(&self, account_id: &str) -> Result<(), ApiError> {
        self.pending.lock().unwrap().remove(account_id);
        let mut owners = self.owners.lock().unwrap();
        if owners.remove(account_id).is_some() {
            self.persist(&owners).map_err(ApiError::internal)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, AccountStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountStore::open(dir.path().join("accounts.json")).unwrap();
        (dir, store)
    }

    #[test]
    fn claim_on_first_touch_then_isolate() {
        let (_dir, store) = temp_store();
        store.ensure_access("alice", "acc-1").unwrap();
        // Owner keeps access, others are rejected.
        store.ensure_access("alice", "acc-1").unwrap();
        assert!(matches!(
            store.ensure_access("bob", "acc-1"),
            Err(ApiError::Forbidden(_))
        ));
        assert_eq!(store.list_for("alice"), vec!["acc-1"]);
        assert!(store.list_for("bob").is_empty());
    }

    #[test]
    fn a_claim_first_clears_the_id_and_fails_closed() {
        let (_dir, store) = temp_store();
        let cleared = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let log = cleared.clone();
        store.on_claim(move |account| {
            if account == "broken" {
                anyhow::bail!("disk full");
            }
            log.lock().unwrap().push(account.to_string());
            Ok(())
        });
        store.ensure_access("alice", "acc-1").unwrap();
        // The owner's later reads do not clear anything.
        store.ensure_access("alice", "acc-1").unwrap();
        assert_eq!(*cleared.lock().unwrap(), vec!["acc-1"]);

        // Released and claimed by someone else: cleared again first.
        store.release("acc-1").unwrap();
        store.ensure_access("bob", "acc-1").unwrap();
        assert_eq!(cleared.lock().unwrap().len(), 2);

        // A failed clear refuses the claim.
        assert!(store.ensure_access("alice", "broken").is_err());
        assert!(!store.is_claimed("broken"));
    }

    #[test]
    fn placeholder_ids_are_never_claimed() {
        let (_dir, store) = temp_store();
        let long = "a".repeat(129);
        for id in [
            "None",
            "null",
            "undefined",
            "NaN",
            "NONE",
            "",
            "'acc-1'",
            "acc 1",
            "acc/1",
            long.as_str(),
        ] {
            assert!(matches!(
                store.ensure_access("alice", id),
                Err(ApiError::BadRequest(_))
            ));
        }
        assert!(store.list_for("alice").is_empty());
    }

    #[test]
    fn open_drops_stored_placeholder_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        std::fs::write(
            &path,
            r#"{"None":"alice","'acc-1'":"alice","acc-1":"alice"}"#,
        )
        .unwrap();
        let store = AccountStore::open(path.clone()).unwrap();
        assert_eq!(store.list_for("alice"), vec!["acc-1"]);
        let saved: HashMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!saved.contains_key("None"));
        assert!(!saved.contains_key("'acc-1'"));
    }

    #[test]
    fn persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        {
            let store = AccountStore::open(path.clone()).unwrap();
            store.ensure_access("alice", "acc-1").unwrap();
        }
        let reopened = AccountStore::open(path).unwrap();
        assert!(matches!(
            reopened.ensure_access("bob", "acc-1"),
            Err(ApiError::Forbidden(_))
        ));
    }

    #[test]
    fn release_makes_account_claimable_again() {
        let (_dir, store) = temp_store();
        store.ensure_access("alice", "acc-1").unwrap();
        store.release("acc-1").unwrap();
        store.ensure_access("bob", "acc-1").unwrap();
    }

    #[test]
    fn qr_reservation_blocks_claim_until_promotion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let store = AccountStore::open(path.clone()).unwrap();
        store.reserve_pending("alice", "qr-1").unwrap();
        assert!(store.is_pending_owner("alice", "qr-1"));
        assert!(store.ensure_access("bob", "qr-1").is_err());
        assert!(store.ensure_access("alice", "qr-1").is_err());
        assert!(store.promote_pending("bob", "qr-1").is_err());
        assert!(store.list_for("alice").is_empty());
        assert!(!AccountStore::open(path.clone())
            .unwrap()
            .is_owner("alice", "qr-1"));
        store.promote_pending("alice", "qr-1").unwrap();
        assert!(store.is_owner("alice", "qr-1"));
        assert!(AccountStore::open(path).unwrap().is_owner("alice", "qr-1"));
    }
}
