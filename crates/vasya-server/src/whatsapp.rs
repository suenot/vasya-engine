//! WhatsApp provider wiring: per-user encrypted account storage.
//!
//! One file per account: `<data_dir>/whatsapp/<owner>/<account>.enc`, where
//! `<owner>` is the hashed user key from `vasya_channel_whatsapp::owner_key`.
//! ChaCha20-Poly1305 under the profile master key, nonce prefixed, owner and
//! account id bound as associated data. Tokens and app secrets never leave
//! this module in clear, and chat history is encrypted along with them.

use std::path::PathBuf;
use std::sync::Arc;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::RngCore;
use vasya_channel_whatsapp::{AccountStore, WaAccount};
use vasya_core::telegram::master_key::MasterKeyProvider;

const MAX_FILE: usize = 128 * 1024 * 1024;

pub struct EncryptedStore {
    dir: PathBuf,
    keys: Arc<dyn MasterKeyProvider>,
}

/// Owner keys are 32 hex characters; anything else could escape the directory.
pub fn valid_owner(owner: &str) -> bool {
    owner.len() == 32 && owner.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl EncryptedStore {
    pub fn new(dir: PathBuf, keys: Arc<dyn MasterKeyProvider>) -> Self {
        Self { dir, keys }
    }
    fn path(&self, owner: &str, id: &str) -> Result<PathBuf, String> {
        if !valid_owner(owner) {
            return Err("invalid owner".into());
        }
        uuid::Uuid::parse_str(id).map_err(|_| "invalid account id".to_string())?;
        Ok(self.dir.join(owner).join(format!("{id}.enc")))
    }
    fn cipher(&self) -> Result<ChaCha20Poly1305, String> {
        let key = self.keys.get_or_create().map_err(|_| "key unavailable".to_string())?;
        Ok(ChaCha20Poly1305::new_from_slice(&key).expect("32-byte key"))
    }
    fn aad(owner: &str, id: &str) -> Vec<u8> {
        format!("wa\0{owner}\0{id}").into_bytes()
    }
}

impl AccountStore for EncryptedStore {
    fn save(&self, owner: &str, id: &str, a: &WaAccount) -> Result<(), String> {
        let path = self.path(owner, id)?;
        let parent = path.parent().ok_or("bad path")?;
        std::fs::create_dir_all(parent).map_err(|_| "could not create storage")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let plain = serde_json::to_vec(a).map_err(|_| "encode failed")?;
        let aad = Self::aad(owner, id);
        let sealed = self
            .cipher()?
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: &plain, aad: &aad })
            .map_err(|_| "encrypt failed")?;
        let tmp = path.with_extension("enc.tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = options.open(&tmp)?;
            f.write_all(&nonce)?;
            f.write_all(&sealed)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
            return Err("could not save account".into());
        }
        Ok(())
    }

    fn load(&self, owner: &str, id: &str) -> Result<Option<WaAccount>, String> {
        let path = self.path(owner, id)?;
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("could not read account".into()),
        };
        if bytes.len() <= 12 || bytes.len() > MAX_FILE {
            return Err("invalid account file".into());
        }
        let aad = Self::aad(owner, id);
        let plain = self
            .cipher()?
            .decrypt(Nonce::from_slice(&bytes[..12]), Payload { msg: &bytes[12..], aad: &aad })
            .map_err(|_| "could not decrypt account")?;
        serde_json::from_slice(&plain).map(Some).map_err(|_| "invalid account".into())
    }

    fn list(&self, owner: &str) -> Result<Vec<String>, String> {
        if !valid_owner(owner) {
            return Err("invalid owner".into());
        }
        let entries = match std::fs::read_dir(self.dir.join(owner)) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(_) => return Err("could not list accounts".into()),
        };
        let mut out: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".enc").map(str::to_string))
            .collect();
        out.sort();
        Ok(out)
    }

    fn owners(&self) -> Result<Vec<String>, String> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(_) => return Err("could not list owners".into()),
        };
        let mut out: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| valid_owner(n))
            .collect();
        out.sort();
        Ok(out)
    }

    fn delete(&self, owner: &str, id: &str) -> Result<bool, String> {
        match std::fs::remove_file(self.path(owner, id)?) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err("could not delete account".into()),
        }
    }
}
