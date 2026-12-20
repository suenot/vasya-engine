//! Discord provider wiring: per-user encrypted bot-token storage.
//!
//! Each account is one file `<data_dir>/discord/<hash(user)>/<account>.enc` (ChaCha20-Poly1305
//! under the profile master key, nonce prefixed, the owner and account id bound as associated
//! data so a file cannot be moved to another user or id). `users.enc` lists the users that have
//! accounts (sealed the same way), so the gateways can start without a client being open.
//! The token never leaves this module in clear.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::RngCore;
use sha2::{Digest, Sha256};
use vasya_channel_discord::{ConfigStore, DiscordConfig};
use vasya_core::telegram::master_key::MasterKeyProvider;

const USERS_FILE: &str = "users.enc";
const USERS_AAD: &[u8] = b"discord-users";

pub struct EncryptedStore {
    dir: PathBuf,
    keys: Arc<dyn MasterKeyProvider>,
}

impl EncryptedStore {
    pub fn new(dir: PathBuf, keys: Arc<dyn MasterKeyProvider>) -> Self {
        Self { dir, keys }
    }

    fn user_dir(&self, user: &str) -> PathBuf {
        let hash = Sha256::digest(user.as_bytes());
        self.dir.join(
            hash[..16]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        )
    }

    fn path(&self, user: &str, id: &str) -> Result<PathBuf, String> {
        // Ids are server-generated UUIDs: anything else could escape the dir.
        uuid::Uuid::parse_str(id).map_err(|_| "invalid account id".to_string())?;
        Ok(self.user_dir(user).join(format!("{id}.enc")))
    }

    fn cipher(&self) -> Result<ChaCha20Poly1305, String> {
        let key = self
            .keys
            .get_or_create()
            .map_err(|_| "key unavailable".to_string())?;
        Ok(ChaCha20Poly1305::new_from_slice(&key).expect("32-byte key"))
    }

    fn aad(user: &str, id: &str) -> Vec<u8> {
        format!("{user}\0{id}").into_bytes()
    }

    fn seal_to(&self, path: &Path, plain: &[u8], aad: &[u8]) -> Result<(), String> {
        let parent = path.parent().ok_or("bad path")?;
        std::fs::create_dir_all(parent).map_err(|_| "could not create storage")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let sealed = self
            .cipher()?
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad })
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
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
            return Err("could not save account".into());
        }
        Ok(())
    }

    fn open_from(&self, path: &Path, aad: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("could not read account".into()),
        };
        if bytes.len() <= 12 || bytes.len() > 64 * 1024 {
            return Err("invalid account file".into());
        }
        self.cipher()?
            .decrypt(
                Nonce::from_slice(&bytes[..12]),
                Payload {
                    msg: &bytes[12..],
                    aad,
                },
            )
            .map(Some)
            .map_err(|_| "could not decrypt account".into())
    }

    fn read_users(&self) -> Result<Vec<String>, String> {
        match self.open_from(&self.dir.join(USERS_FILE), USERS_AAD)? {
            None => Ok(vec![]),
            Some(plain) => serde_json::from_slice(&plain).map_err(|_| "invalid user list".into()),
        }
    }

    fn write_users(&self, users: &[String]) -> Result<(), String> {
        let plain = serde_json::to_vec(users).map_err(|_| "encode failed")?;
        self.seal_to(&self.dir.join(USERS_FILE), &plain, USERS_AAD)
    }
}

impl ConfigStore for EncryptedStore {
    fn save(&self, user: &str, id: &str, c: &DiscordConfig) -> Result<(), String> {
        let path = self.path(user, id)?;
        let plain = serde_json::to_vec(c).map_err(|_| "encode failed")?;
        self.seal_to(&path, &plain, &Self::aad(user, id))?;
        let mut users = self.read_users().unwrap_or_default();
        if !users.iter().any(|u| u == user) {
            users.push(user.to_string());
            self.write_users(&users)?;
        }
        Ok(())
    }

    fn load(&self, user: &str, id: &str) -> Result<Option<DiscordConfig>, String> {
        let path = self.path(user, id)?;
        match self.open_from(&path, &Self::aad(user, id))? {
            None => Ok(None),
            Some(plain) => serde_json::from_slice(&plain)
                .map(Some)
                .map_err(|_| "invalid account".into()),
        }
    }

    fn list(&self, user: &str) -> Result<Vec<(String, DiscordConfig)>, String> {
        let entries = match std::fs::read_dir(self.user_dir(user)) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(_) => return Err("could not list accounts".into()),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".enc") else {
                continue;
            };
            if let Ok(Some(c)) = self.load(user, id) {
                out.push((id.to_string(), c));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn delete(&self, user: &str, id: &str) -> Result<bool, String> {
        match std::fs::remove_file(self.path(user, id)?) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err("could not delete account".into()),
        }
    }

    fn users(&self) -> Result<Vec<String>, String> {
        self.read_users()
    }
}
