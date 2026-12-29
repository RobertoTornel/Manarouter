use crate::file_signature::FileSignature;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::config::{config_dir, write_private};
use crate::error::{Error, Result};

pub const IN_MEMORY_VAULT_PATH: &str = "(in-memory vault; degraded mode)";

pub const KEY_LEN: usize = 32;

pub const NONCE_LEN: usize = 12;

pub const TAG_LEN: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VaultFile {
    pub version: u32,
    pub entries: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub nonce: String,
    pub ct: String,
    pub fingerprint: String,
    pub updated_at: i64,
}

pub struct Vault {
    cipher: Aes256Gcm,
    path: PathBuf,
    file: VaultFile,
    dirty: bool,
    staged: BTreeMap<String, Option<Entry>>,
    key_sig: Option<FileSignature>,
    observed_sig: Option<FileSignature>,
    rotated_view: std::sync::Mutex<Option<(FileSignature, VaultFile)>>,
}

impl Vault {
    pub(crate) fn directory(&self) -> &std::path::Path {
        self.path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
    }
    fn first_entry_opens(cipher: &Aes256Gcm, file: &VaultFile) -> bool {
        let Some((id, entry)) = file.entries.iter().next() else {
            return true;
        };
        decrypt_entry(cipher, id, entry).is_ok()
    }
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::Secret(format!("cannot create {}: {e}", dir.display())))?;
        crate::config::restrict_directory(dir)?;

        let key_path = dir.join("vault.key");
        let path = dir.join("vault.enc");
        let _lock = lock_vault(&path)?;

        let mut key_bytes = match write_key_exclusively(&key_path, &path)? {
            Some(created) => created,
            None => {
                let raw = std::fs::read(&key_path)
                    .map_err(|e| Error::Secret(format!("cannot read vault key: {e}")))?;
                if raw.len() != KEY_LEN {
                    return Err(Error::Secret(format!(
                        "vault key at {} is {} bytes, expected {KEY_LEN}; refusing to start rather than \
                         silently rekeying and losing every stored credential",
                        key_path.display(),
                        raw.len()
                    )));
                }
                raw
            }
        };

        let mut cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes));
        key_bytes.zeroize();

        let (file, mut observed_sig) = read_vault(&path)?;

        let bak_path = dir.join("vault.key.bak");
        if bak_path.exists() && !file.entries.is_empty() {
            if Self::first_entry_opens(&cipher, &file) {
                let _ = std::fs::remove_file(&bak_path);
            } else {
                let raw = std::fs::read(&bak_path).map_err(|e| {
                    Error::Secret(format!(
                        "cannot read backup vault key {}: {e}",
                        bak_path.display()
                    ))
                })?;
                if raw.len() == KEY_LEN {
                    let bak_cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&raw));
                    if Self::first_entry_opens(&bak_cipher, &file) {
                        let mut tmp_suffix = [0u8; 8];
                        rand::rngs::OsRng.fill_bytes(&mut tmp_suffix);
                        let key_tmp = key_path.with_extension(format!(
                            "key.{:016x}.tmp",
                            u64::from_le_bytes(tmp_suffix)
                        ));
                        write_private(&key_tmp, &raw)?;
                        std::fs::rename(&key_tmp, &key_path).map_err(|e| {
                            let _ = std::fs::remove_file(&key_tmp);
                            Error::Secret(format!("cannot restore vault key: {e}"))
                        })?;
                        cipher = bak_cipher;

                        let text = serde_json::to_string_pretty(&file).map_err(|e| {
                            Error::Secret(format!("cannot serialise recovered vault: {e}"))
                        })?;
                        let mut tmp_suffix = [0u8; 8];
                        rand::rngs::OsRng.fill_bytes(&mut tmp_suffix);
                        let suffix = format!("{:016x}.tmp", u64::from_le_bytes(tmp_suffix));
                        let enc_tmp = path.with_extension(format!("enc.{suffix}"));
                        write_private(&enc_tmp, text.as_bytes())?;
                        std::fs::rename(&enc_tmp, &path).map_err(|e| {
                            Error::Secret(format!("cannot rewrite recovered vault: {e}"))
                        })?;
                        observed_sig = FileSignature::read(&path);
                        let _ = std::fs::remove_file(&bak_path);
                    }
                }
            }
        }
        Ok(Self {
            cipher,
            path,
            file,
            dirty: false,
            staged: BTreeMap::new(),
            observed_sig,
            key_sig: FileSignature::read(&key_path),
            rotated_view: std::sync::Mutex::new(None),
        })
    }

    pub fn in_memory() -> Self {
        let mut key = [0u8; KEY_LEN];
        rand::rngs::OsRng.fill_bytes(&mut key);
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
        key.zeroize();
        Self {
            cipher,
            path: PathBuf::from(IN_MEMORY_VAULT_PATH),
            file: VaultFile {
                version: 1,
                entries: BTreeMap::new(),
            },
            dirty: false,
            staged: BTreeMap::new(),
            observed_sig: None,
            key_sig: None,
            rotated_view: std::sync::Mutex::new(None),
        }
    }

    pub fn is_in_memory(&self) -> bool {
        self.path == Path::new(IN_MEMORY_VAULT_PATH)
    }

    pub fn open_default() -> Result<Self> {
        Self::open(config_dir())
    }

    pub fn refreshed(&self) -> Result<Self> {
        match self.path.parent() {
            Some(dir) => Self::open(dir),
            None => Err(Error::Secret(format!(
                "the vault path {} has no parent directory, which should be impossible",
                self.path.display()
            ))),
        }
    }

    pub fn put(&mut self, id: &str, value: &str) -> Result<()> {
        if !self.dirty {
            self.reload_from_disk()?;
        }
        self.put_loaded(id, value)
    }

    fn put_loaded(&mut self, id: &str, value: &str) -> Result<()> {
        let entry = encrypt_entry(&self.cipher, id, value)?;
        self.file.entries.insert(id.to_string(), entry.clone());
        self.staged.insert(id.to_string(), Some(entry));
        self.dirty = true;
        Ok(())
    }

    pub fn put_and_flush(&mut self, id: &str, value: &str) -> Result<()> {
        if !self.dirty {
            self.reload_from_disk()?;
        }
        let prev_entry = self.file.entries.get(id).cloned();
        let prev_staged = self.staged.get(id).cloned();
        let was_dirty = self.dirty;
        self.put_loaded(id, value)?;
        if let Err(err) = self.flush() {
            match prev_entry {
                Some(entry) => {
                    self.file.entries.insert(id.to_string(), entry);
                }
                None => {
                    self.file.entries.remove(id);
                }
            }
            if let Some(staged) = prev_staged {
                self.staged.insert(id.to_string(), staged);
            } else {
                self.staged.remove(id);
            }
            self.dirty = was_dirty;
            return Err(err);
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<String>> {
        let Some(entry) = self.current_entry(id)? else {
            return Ok(None);
        };
        decrypt_entry(&self.cipher, id, &entry).map(Some)
    }

    fn current_entry(&self, id: &str) -> Result<Option<Entry>> {
        let current = FileSignature::read(&self.path);
        if self.dirty || current == self.observed_sig {
            return Ok(self.file.entries.get(id).cloned());
        }
        let mut view = self
            .rotated_view
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((signature, fresh)) = &*view {
            if Some(*signature) == current {
                return Ok(fresh.entries.get(id).cloned());
            }
        }
        let (fresh, signature) = read_vault(&self.path)?;
        let entry = fresh.entries.get(id).cloned();
        *view = signature.map(|signature| (signature, fresh));
        Ok(entry)
    }

    pub fn delete(&mut self, id: &str) -> bool {
        if !self.dirty && self.reload_from_disk().is_err() {
            return false;
        }
        let removed = self.file.entries.remove(id).is_some();
        if removed {
            self.staged.insert(id.to_string(), None);
            self.dirty = true;
        }
        removed
    }

    pub fn reload_from_disk(&mut self) -> Result<()> {
        if self.dirty {
            return Err(Error::Secret(
                "refusing to reload a vault with unflushed changes".into(),
            ));
        }
        (self.file, self.observed_sig) = read_vault(&self.path)?;
        *self
            .rotated_view
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.staged.clear();
        Ok(())
    }

    pub fn contains(&self, id: &str) -> bool {
        self.file.entries.contains_key(id)
    }

    pub fn ids(&self) -> Vec<String> {
        self.file.entries.keys().cloned().collect()
    }

    pub fn fingerprint_of(&self, id: &str) -> Option<&str> {
        self.file.entries.get(id).map(|e| e.fingerprint.as_str())
    }

    pub fn updated_at(&self, id: &str) -> Option<i64> {
        self.file.entries.get(id).map(|e| e.updated_at)
    }

    pub fn len(&self) -> usize {
        self.file.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.file.entries.is_empty()
    }

    pub fn flush(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self.is_in_memory() {
            self.dirty = false;
            self.staged.clear();
            return Ok(());
        }

        let _lock = lock_vault(&self.path)?;
        self.flush_locked()
    }

    fn flush_locked(&mut self) -> Result<()> {
        self.check_key_generation()?;
        let (mut file, _) = read_vault(&self.path)?;
        self.merge_staged(&mut file);
        let text = serde_json::to_string_pretty(&file)
            .map_err(|e| Error::Secret(format!("cannot serialise vault: {e}")))?;

        let mut tmp_suffix = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut tmp_suffix);
        let tmp = self
            .path
            .with_extension(format!("enc.{:016x}.tmp", u64::from_le_bytes(tmp_suffix)));
        write_private(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| Error::Secret(format!("cannot replace vault: {e}")))?;
        self.file = file;
        self.observed_sig = FileSignature::read(&self.path);
        *self
            .rotated_view
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.dirty = false;
        self.staged.clear();
        Ok(())
    }

    pub fn compare_and_flush<F>(
        &mut self,
        id: &str,
        value: Option<&str>,
        matches: F,
    ) -> Result<bool>
    where
        F: FnOnce(&str) -> bool,
    {
        if self.dirty {
            return Err(Error::Secret(
                "conditional write requires a clean vault".into(),
            ));
        }
        if self.is_in_memory() {
            let current = self.get(id)?;
            if !current.as_deref().is_some_and(matches) {
                return Ok(false);
            }
            match value {
                Some(value) => self.put(id, value)?,
                None => {
                    self.delete(id);
                }
            }
            self.flush()?;
            return Ok(true);
        }
        let _lock = lock_vault(&self.path)?;
        self.check_key_generation()?;
        self.reload_from_disk()?;
        let current = self.get(id)?;
        if !current.as_deref().is_some_and(matches) {
            return Ok(false);
        }
        match value {
            Some(value) => self.put(id, value)?,
            None => {
                self.delete(id);
            }
        }
        if let Err(error) = self.flush_locked() {
            self.dirty = false;
            self.staged.clear();
            let _ = self.reload_from_disk();
            return Err(error);
        }
        Ok(true)
    }

    fn check_key_generation(&self) -> Result<()> {
        if FileSignature::read(&self.path.with_file_name("vault.key")) != self.key_sig {
            return Err(Error::Secret(
                "the vault key changed; reopen the vault before writing".into(),
            ));
        }
        Ok(())
    }

    fn merge_staged(&self, file: &mut VaultFile) {
        for (id, entry) in &self.staged {
            if let Some(entry) = entry {
                file.entries.insert(id.clone(), entry.clone());
            } else {
                file.entries.remove(id);
            }
        }
    }

    pub fn rekey(&mut self, new_key: &[u8; KEY_LEN]) -> Result<()> {
        let _lock = lock_vault(&self.path)?;
        self.check_key_generation()?;
        let (mut file, _) = read_vault(&self.path)?;
        self.merge_staged(&mut file);
        let mut plain: Vec<(String, String)> = Vec::with_capacity(file.entries.len());
        for (id, entry) in &file.entries {
            match decrypt_entry(&self.cipher, id, entry) {
                Ok(s) => plain.push((id.clone(), s)),
                Err(err) => {
                    for (_, mut v) in plain {
                        v.zeroize();
                    }
                    return Err(err);
                }
            }
        }

        let new_cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(new_key));
        let mut new_file = VaultFile {
            version: file.version.max(1),
            entries: BTreeMap::new(),
        };
        for (id, mut value) in plain {
            let entry = encrypt_entry(&new_cipher, &id, &value);
            value.zeroize();
            new_file.entries.insert(id, entry?);
        }

        let text = serde_json::to_string_pretty(&new_file)
            .map_err(|e| Error::Secret(format!("cannot serialise vault: {e}")))?;
        let mut tmp_suffix = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut tmp_suffix);
        let suffix = format!("{:016x}.tmp", u64::from_le_bytes(tmp_suffix));
        let key_path = self.path.with_file_name("vault.key");
        let key_tmp = key_path.with_extension(format!("key.{suffix}"));
        let enc_tmp = self.path.with_extension(format!("enc.{suffix}"));

        write_private(&key_tmp, new_key)?;
        if let Err(err) = write_private(&enc_tmp, text.as_bytes()) {
            let _ = std::fs::remove_file(&key_tmp);
            return Err(err);
        }
        let bak_path = key_path.with_file_name("vault.key.bak");
        if let Ok(old_raw) = std::fs::read(&key_path) {
            if old_raw.len() == KEY_LEN {
                let bak_tmp = key_path.with_extension(format!("key.bak.{suffix}"));
                let parked = write_private(&bak_tmp, &old_raw).is_ok()
                    && std::fs::rename(&bak_tmp, &bak_path).is_ok();
                if !parked {
                    let _ = std::fs::remove_file(&bak_tmp);
                }
            }
        }
        if let Err(err) = std::fs::rename(&key_tmp, &key_path) {
            let _ = std::fs::remove_file(&key_tmp);
            let _ = std::fs::remove_file(&enc_tmp);
            return Err(Error::Secret(format!("cannot replace vault key: {err}")));
        }
        if let Err(err) = std::fs::rename(&enc_tmp, &self.path) {
            let _ = std::fs::remove_file(&enc_tmp);
            return Err(Error::Secret(format!("cannot replace vault: {err}")));
        }

        let _ = std::fs::remove_file(&bak_path);
        self.cipher = new_cipher;
        self.file = new_file;
        self.observed_sig = FileSignature::read(&self.path);
        self.key_sig = FileSignature::read(&key_path);
        self.staged.clear();
        *self
            .rotated_view
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.dirty = false;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn encrypt_entry(cipher: &Aes256Gcm, id: &str, value: &str) -> Result<Entry> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: value.as_bytes(),
                aad: id.as_bytes(),
            },
        )
        .map_err(|_| Error::Secret("encryption failed".into()))?;
    Ok(Entry {
        nonce: B64.encode(nonce_bytes),
        ct: B64.encode(&ct),
        fingerprint: fingerprint(value),
        updated_at: crate::ids::now_millis(),
    })
}

fn decrypt_entry(cipher: &Aes256Gcm, id: &str, entry: &Entry) -> Result<String> {
    let nonce_bytes = B64
        .decode(&entry.nonce)
        .map_err(|e| Error::Secret(format!("entry {id} has a malformed nonce: {e}")))?;
    if nonce_bytes.len() != NONCE_LEN {
        return Err(Error::Secret(format!(
            "entry {id} has a wrong-length nonce"
        )));
    }
    let ct = B64
        .decode(&entry.ct)
        .map_err(|e| Error::Secret(format!("entry {id} has malformed ciphertext: {e}")))?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &ct,
                aad: id.as_bytes(),
            },
        )
        .map_err(|_| {
            Error::Secret(format!(
                "entry {id} failed to decrypt: the vault key does not match this entry, or the \
                 file has been altered"
            ))
        })?;
    String::from_utf8(plain)
        .map_err(|e| Error::Secret(format!("entry {id} is not valid UTF-8: {e}")))
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vault")
            .field("path", &self.path)
            .field("entries", &self.file.entries.len())
            .field("version", &self.file.version)
            .finish_non_exhaustive()
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

fn read_vault(path: &Path) -> Result<(VaultFile, Option<FileSignature>)> {
    use std::io::Read;

    let empty = || VaultFile {
        version: 1,
        entries: BTreeMap::new(),
    };
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((empty(), None)),
        Err(error) => return Err(Error::Secret(format!("cannot open vault: {error}"))),
    };
    let signature = file
        .metadata()
        .ok()
        .and_then(|meta| FileSignature::from_metadata(&meta));
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| Error::Secret(format!("cannot read vault: {error}")))?;
    let file = if text.trim().is_empty() {
        empty()
    } else {
        serde_json::from_str::<VaultFile>(&text).map_err(|error| {
            Error::Secret(format!("vault at {} is corrupt: {error}", path.display()))
        })?
    };
    if file.version > 1 {
        return Err(Error::Secret(format!(
            "vault at {} has container version {}, newer than this build reads (1)",
            path.display(),
            file.version
        )));
    }
    Ok((file, signature))
}

#[cfg(unix)]
fn lock_vault(path: &Path) -> Result<std::fs::File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("lock"))
        .map_err(|error| Error::Secret(format!("cannot open vault lock: {error}")))?;
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(lock);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(Error::Secret(format!("cannot lock vault: {error}")));
        }
    }
}

#[cfg(not(unix))]
fn lock_vault(_: &Path) -> Result<()> {
    Ok(())
}

fn write_key_exclusively(key_path: &Path, vault_path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Write;

    if key_path.exists() {
        return Ok(None);
    }
    if vault_path.exists() {
        let existing = std::fs::read_to_string(vault_path)
            .map_err(|e| Error::Secret(format!("cannot read {}: {e}", vault_path.display())))?;
        let has_content = match serde_json::from_str::<VaultFile>(&existing) {
            Ok(f) => !f.entries.is_empty(),
            Err(_) => !existing.trim().is_empty(),
        };
        if has_content {
            return Err(Error::Secret(format!(
                "vault at {} still holds credentials but {} is missing; refusing to start \
                 rather than generating a new key and losing every stored credential. \
                 Restore the key file, or move the vault aside to start empty",
                vault_path.display(),
                key_path.display()
            )));
        }
    }
    let mut b = vec![0u8; KEY_LEN];
    rand::rngs::OsRng.fill_bytes(&mut b);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(key_path) {
        Ok(mut file) => {
            if let Err(e) = file.write_all(&b).and_then(|()| file.sync_all()) {
                b.zeroize();
                let _ = std::fs::remove_file(key_path);
                return Err(Error::Secret(format!(
                    "cannot write {}: {e}",
                    key_path.display()
                )));
            }
            Ok(Some(b))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            b.zeroize();
            Ok(None)
        }
        Err(e) => {
            b.zeroize();
            Err(Error::Secret(format!(
                "cannot create {}: {e}",
                key_path.display()
            )))
        }
    }
}

pub fn fingerprint(value: &str) -> String {
    let n = value.chars().count();
    if n <= 8 {
        return "••••".to_string();
    }
    let prefix: String = value
        .chars()
        .take(if value.starts_with("sk-") { 3 } else { 2 })
        .collect();
    let suffix: String = value
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

pub fn looks_like_a_credential(s: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AIza",
        "ya29.",
        "glpat-",
        "hf_",
        "r8_",
        "gsk_",
        "pplx-",
        "sk-ant-",
        "GOCSPX-",
    ];
    if PREFIXES.iter().any(|p| s.starts_with(p)) && s.len() >= 20 {
        return true;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() == 3
        && parts[0].len() > 8
        && parts[1].len() > 8
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
    {
        return true;
    }
    s.len() >= 40
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn account_secret_id(provider_id: &str, account_id: &str) -> String {
    format!("provider/{provider_id}/account/{account_id}")
}

pub fn client_key_secret_id(client_key_id: &str) -> String {
    format!("client-key/{client_key_id}")
}

pub fn provider_secret_id(provider_id: &str) -> String {
    format!("provider/{provider_id}/secret")
}
