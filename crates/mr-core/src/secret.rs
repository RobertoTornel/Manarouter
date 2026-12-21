//! The secret vault: credentials, encrypted at rest.
//!
//! ## The problem this solves
//!
//! Both reference routers this project learned from store provider credentials as plaintext JSON in
//! their database. One of them also indexes the dashboard API keys in plaintext and ships with a
//! literal default password. A router holds OAuth refresh tokens for a person's ChatGPT, Copilot
//! and Google accounts; a plaintext store means a database copy, a backup, a support bundle or a
//! careless `git add` hands over live credentials.
//!
//! ## Shape
//!
//! ```text
//! ~/.config/manarouter/
//!   config.json       # references account secrets by id; provider headers are stored verbatim
//!   vault.key         # 32 random bytes, mode 0600, never leaves the machine
//!   vault.enc         # AES-256-GCM ciphertext, one nonce per entry
//! ```
//!
//! The configuration file names a credential by id — `provider/<provider-id>/account/<account-id>`
//! — and this module maps that id to bytes. Nothing else in the codebase stores an *account* key in
//! its serialised form, which is what keeps "greppable for key-shaped strings" a checkable property
//! rather than an aspiration.
//!
//! One deliberate exception sits outside this module: a provider's static `headers` map is written
//! in the clear to `config.json` and to the routing snapshot. Those headers are not credentials by
//! design (see `docs/21-security.md`), and the relay must be able to apply them on every request
//! without decrypting anything. A key placed in a provider header is therefore not protected; the
//! panel and the CLI both point at `mr account add` / the account drawer for that instead.
//!
//! ## Why a key file and not a passphrase
//!
//! A passphrase would be stronger against an attacker who can read the whole config directory, and
//! it was rejected deliberately: this router starts unattended, restarts itself when the operator
//! changes a port, and is expected to survive a reboot without a human present. A passphrase would
//! mean either storing the passphrase somewhere (defeating the purpose) or failing to start. A
//! `0600` key file gives real protection against the realistic threat — a leaked config dump, a
//! database copy, a synced folder, a shoulder-surfed panel screenshot — while keeping the daemon
//! unattended-startable.
//!
//! ## Threat model, stated honestly
//!
//! This protects credentials **at rest** against anyone who obtains a copy of the data without the
//! key file. It does **not** protect against an attacker who can already read arbitrary files as
//! this user; nothing running on the same machine as the daemon can. `docs/21-security.md`
//! states the same thing to the operator.
//!
//! ## Associated data
//!
//! Each entry's id is used as AES-GCM associated data, so ciphertexts cannot be swapped between
//! entries. Without that, a write access to the vault file would let an attacker make the router
//! use provider A's key against provider B.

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

/// Sentinel path marking the non-persistent degraded-mode vault from [`Vault::in_memory`].
///
/// Not a real location: it is never opened, and \`flush\` refuses to write to it.
pub const IN_MEMORY_VAULT_PATH: &str = "(in-memory vault; degraded mode)";

/// Length of the vault key in bytes.
pub const KEY_LEN: usize = 32;

/// Length of the AES-GCM nonce in bytes.
pub const NONCE_LEN: usize = 12;

/// Length of the AES-GCM authentication tag in bytes.
pub const TAG_LEN: usize = 16;

/// The on-disk vault container.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VaultFile {
    /// Container format version, so a future format change can be migrated rather than guessed at.
    pub version: u32,
    /// id to encrypted entry.
    pub entries: BTreeMap<String, Entry>,
}

/// One encrypted credential.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Base64 nonce. Unique per write, never reused.
    pub nonce: String,
    /// Base64 ciphertext including the authentication tag.
    pub ct: String,
    /// A short, non-reversible display label, so the panel can show `sk-…4f2a` without decrypting.
    ///
    /// Stored in the clear on purpose: the panel must be able to render a credential list without
    /// holding the vault key open, and a fingerprint reveals nothing usable.
    pub fingerprint: String,
    /// When this entry was last written, in milliseconds since the epoch.
    pub updated_at: i64,
}

/// The vault: a key, and the encrypted entries it protects.
///
/// Cheap to clone the *values* out of, but not `Clone` itself: the key is held in one place and
/// zeroed on drop, and copying it around would defeat that.
///
/// # Visibility of other processes' writes
///
/// A handle is not frozen at open time. [`Vault::get`] is bounded by at most one `stat` of the
/// vault file: when the signature has changed since this handle last
/// read or wrote it — because the panel, the CLI or the conductor stored, rotated or deleted a
/// credential — the handle transparently re-reads the file before answering. A rotation by
/// another process is therefore visible on the next `get`, without restarting the relay or
/// opening a second handle, and the re-read preserves the flush-merge machinery: a handle with
/// unflushed changes of its own keeps serving its staged values and never reloads over them.
///
/// The read-side helpers that serve listings rather than credentials (`contains`, `ids`,
/// `fingerprint_of`, `updated_at`, `len`) still answer from the snapshot this handle last loaded
/// or wrote; they exist so the panel can render a list cheaply and are refreshed by the same
/// write-path reloads as before.
pub struct Vault {
    cipher: Aes256Gcm,
    path: PathBuf,
    file: VaultFile,
    /// Entries written since the last [`Vault::flush`], so a batch of updates costs one `fsync`.
    dirty: bool,
    /// Ids this handle changed since its last load or write, with the live value (`None` =
    /// delete). Applied to the freshest file on flush so two processes cannot silently erase each
    /// other's unflushed changes.
    staged: BTreeMap<String, Option<Entry>>,
    /// Key generation held by this handle. A rekey invalidates pending writes from old handles.
    key_sig: Option<FileSignature>,
    /// The signature of the vault file as of the last load or write, so a read can tell
    /// — for one `stat` — whether another process has written since.
    ///
    /// `None` when the file did not exist at the last load (fresh install, in-memory vault).
    /// Updated only by the `&mut` paths (`open`, `reload_from_disk`, `flush`), which own the
    /// file's content; the read path consults it and caches what it finds in `rotated_view`.
    observed_sig: Option<FileSignature>,
    /// Content read fresh from disk after a signature change, cached against the signature it
    /// was read at.
    ///
    /// Interior mutability is what lets [`Vault::get`] stay `&self` while still serving the
    /// current on-disk value. This is deliberately *beside* `file`, not a replacement for it:
    /// `fingerprint_of` hands out a borrow into `file`, which interior mutability on `file`
    /// itself could not honour. `Some` only ever holds content at least as fresh as `file`;
    /// the write paths clear it so the next read re-derives it.
    rotated_view: std::sync::Mutex<Option<(FileSignature, VaultFile)>>,
}

impl Vault {
    /// Directory containing this vault, used to coordinate credential refresh across processes.
    pub(crate) fn directory(&self) -> &std::path::Path {
        self.path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
    }
    /// Open the vault in a directory, creating the key and an empty vault file if absent.
    /// Whether `cipher` can decrypt the first entry of `file`.
    ///
    /// Used at open time to tell a live key from a parked backup. An empty vault trivially
    /// matches, which is correct: there is nothing the wrong key could have destroyed.
    fn first_entry_opens(cipher: &Aes256Gcm, file: &VaultFile) -> bool {
        let Some((id, entry)) = file.entries.iter().next() else {
            return true;
        };
        let Ok(nonce_bytes) = B64.decode(&entry.nonce) else {
            return false;
        };
        // `Nonce::from_slice` panics on any other length, and this file is on disk.
        if nonce_bytes.len() != NONCE_LEN {
            return false;
        }
        let Ok(ct) = B64.decode(&entry.ct) else {
            return false;
        };
        cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &ct,
                    aad: id.as_bytes(),
                },
            )
            .is_ok()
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
        // The key bytes are no longer needed in this form: the cipher owns its expanded key
        // schedule, and leaving a copy in a heap allocation would be the easiest thing to recover
        // from a core dump.
        key_bytes.zeroize();

        let (file, mut observed_sig) = read_vault(&path)?;

        // A rekey rotates `vault.key` and `vault.enc` with two renames; a crash between them
        // leaves a fresh key next to old ciphertext. The key that was live before the rotation
        // is parked at `vault.key.bak` until the rotation completes, so an open that finds the
        // live key cannot decrypt the store can adopt the parked key and rewrite the store under
        // it: the vault heals instead of bricking.
        let bak_path = dir.join("vault.key.bak");
        if bak_path.exists() && !file.entries.is_empty() {
            if Self::first_entry_opens(&cipher, &file) {
                // The rotation finished (or never started); the backup is stale litter.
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
                        // Adopt the parked key: atomically replace the live key, rewrite the
                        // store under it, and drop the backup. The vault is consistent again.
                        // Atomic replace: truncating the live key in place would leave a
                        // zero-length key file if the process died mid-write.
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

    /// A vault that exists only in memory: a real cipher, a fresh random key, no file.
    ///
    /// Degraded mode needs a vault handle to build its state, but the whole point of that path is
    /// that on-disk state may be unreadable. Retrying open and panicking when it fails a second
    /// time turns "the vault is corrupt" - which degraded mode exists to *report* - into a crash
    /// that hides the configuration error behind an abort. This yields an empty vault that can be
    /// read and written like any other, but whose writes are never persisted; nothing the operator
    /// stores through the panel while degraded silently overwrites the real vault when it returns.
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

    /// Whether this is the non-persistent degraded-mode handle from [`Vault::in_memory`].
    ///
    /// Callers that would otherwise write to disk use this to report "unavailable while degraded"
    /// rather than accept a secret that will vanish.
    pub fn is_in_memory(&self) -> bool {
        self.path == Path::new(IN_MEMORY_VAULT_PATH)
    }

    /// Open the vault in the conventional config directory.
    pub fn open_default() -> Result<Self> {
        Self::open(config_dir())
    }

    /// Re-read the same vault from disk, as a fresh snapshot.
    ///
    /// A [`Vault`] holds the entries it read when it was opened. That is the right shape for a
    /// process that owns the file — writes go through the same handle, and `put` reloads when the
    /// handle is clean — but the relay is *not* that process: the panel and `mr` store credentials
    /// while it runs, and a snapshot taken at startup cannot see any of them. The symptom is not
    /// subtle once you look for it: an account given a credential through the panel reports "no
    /// credential in the vault" until the relay restarts, so a working provider looks broken.
    ///
    /// This is the read-side remedy: a caller that finds nothing can ask for a fresh snapshot and
    /// look again. It costs one file read, and only on the path where something was already missing.
    pub fn refreshed(&self) -> Result<Self> {
        match self.path.parent() {
            Some(dir) => Self::open(dir),
            None => Err(Error::Secret(format!(
                "the vault path {} has no parent directory, which should be impossible",
                self.path.display()
            ))),
        }
    }

    /// Store or replace a secret.
    ///
    /// The id doubles as AES-GCM associated data, which binds the ciphertext to its slot.
    pub fn put(&mut self, id: &str, value: &str) -> Result<()> {
        if !self.dirty {
            self.reload_from_disk()?;
        }
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ct = self
            .cipher
            .encrypt(
                nonce,
                Payload {
                    msg: value.as_bytes(),
                    aad: id.as_bytes(),
                },
            )
            .map_err(|_| Error::Secret("encryption failed".into()))?;

        let entry = Entry {
            nonce: B64.encode(nonce_bytes),
            ct: B64.encode(&ct),
            fingerprint: fingerprint(value),
            updated_at: crate::ids::now_millis(),
        };
        self.file.entries.insert(id.to_string(), entry.clone());
        self.staged.insert(id.to_string(), Some(entry));
        self.dirty = true;
        Ok(())
    }

    /// Store a secret and immediately flush it to disk, rolling back the in-memory entry if the
    /// flush fails so a transient I/O error does not leave `dirty = true` and brick future reloads.
    pub fn put_and_flush(&mut self, id: &str, value: &str) -> Result<()> {
        if !self.dirty {
            self.reload_from_disk()?;
        }
        let prev_entry = self.file.entries.get(id).cloned();
        let prev_staged = self.staged.get(id).cloned();
        let was_dirty = self.dirty;
        self.put(id, value)?;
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

    /// Retrieve a secret.
    ///
    /// Returns `Ok(None)` for an absent id, which is the normal state for a provider the operator
    /// has configured but not yet authenticated. A *decryption* failure is an error rather than a
    /// `None`, because it means the vault key or the file is wrong — a condition that must be
    /// reported rather than silently treated as "no credential here".
    ///
    /// The lookup is served against the *current* on-disk vault, not the snapshot this handle
    /// opened with: one `stat` per call detects a file another process has written (a credential
    /// added, rotated or deleted by the panel, the CLI or the conductor) and transparently
    /// re-reads before answering, so a rotation is visible on the next `get` without opening a
    /// second handle or restarting. A missing file, or one whose signature still matches, is
    /// served from memory without touching the disk beyond that single `stat`. A handle with
    /// unflushed changes of its own keeps serving them — the reload never replaces staged
    /// entries.
    pub fn get(&self, id: &str) -> Result<Option<String>> {
        let Some(entry) = self.current_entry(id)? else {
            return Ok(None);
        };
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

        let plain = self
            .cipher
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
            .map(Some)
            .map_err(|e| Error::Secret(format!("entry {id} is not valid UTF-8: {e}")))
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

    /// Remove a secret. Returns whether anything was removed.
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

    /// Reload the current encrypted file, preserving this handle's cipher/key.
    pub fn reload_from_disk(&mut self) -> Result<()> {
        if self.dirty {
            return Err(Error::Secret(
                "refusing to reload a vault with unflushed changes".into(),
            ));
        }
        (self.file, self.observed_sig) = read_vault(&self.path)?;
        // The rotation view is defined against `observed_sig`; a fresh reload makes it redundant.
        *self
            .rotated_view
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.staged.clear();
        Ok(())
    }

    /// Whether an id is present.
    pub fn contains(&self, id: &str) -> bool {
        self.file.entries.contains_key(id)
    }

    /// Every id in the vault, sorted.
    pub fn ids(&self) -> Vec<String> {
        self.file.entries.keys().cloned().collect()
    }

    /// The display fingerprint for an id, without decrypting it.
    pub fn fingerprint_of(&self, id: &str) -> Option<&str> {
        self.file.entries.get(id).map(|e| e.fingerprint.as_str())
    }

    /// When an id was last written, in milliseconds since the epoch.
    pub fn updated_at(&self, id: &str) -> Option<i64> {
        self.file.entries.get(id).map(|e| e.updated_at)
    }

    /// How many secrets are stored.
    pub fn len(&self) -> usize {
        self.file.entries.len()
    }

    /// Whether the vault is empty.
    pub fn is_empty(&self) -> bool {
        self.file.entries.is_empty()
    }

    /// Write pending changes to disk, atomically and with owner-only permissions.
    pub fn flush(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self.is_in_memory() {
            // Degraded mode has no file to write to, and Drop flushes on the way out:
            // without this the process would create a file named after the placeholder path.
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

        // A per-write temporary name: a shared tmp file would let one process truncate
        // the file the other is writing and then rename the mixture over a good vault.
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
        // The rotation view predates this write; dropping it makes the next `get` serve `self.file`
        // (which now carries the staged change) until someone else writes.
        *self
            .rotated_view
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.dirty = false;
        self.staged.clear();
        Ok(())
    }

    /// Atomically replace or remove a value only if the current value passes `matches`.
    /// A dirty handle cannot safely participate in a conditional write.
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

    /// Move the vault to a new key, re-encrypting every entry.
    ///
    /// Used when an operator suspects the key file has been copied. Every entry is decrypted with
    /// the old key and written under a fresh nonce with the new one, so a previously captured vault
    /// file is useless afterwards.
    pub fn rekey(&mut self, new_key: &[u8; KEY_LEN]) -> Result<()> {
        let _lock = lock_vault(&self.path)?;
        self.check_key_generation()?;
        let (mut file, _) = read_vault(&self.path)?;
        self.merge_staged(&mut file);
        let mut plain: Vec<(String, String)> = Vec::with_capacity(file.entries.len());
        for (id, entry) in &file.entries {
            let nonce_bytes = B64
                .decode(&entry.nonce)
                .map_err(|e| Error::Secret(format!("entry {id} has a malformed nonce: {e}")))?;
            if nonce_bytes.len() != NONCE_LEN {
                for (_, mut v) in plain {
                    v.zeroize();
                }
                return Err(Error::Secret(format!(
                    "entry {id} has a wrong-length nonce"
                )));
            }
            let ct = B64
                .decode(&entry.ct)
                .map_err(|e| Error::Secret(format!("entry {id} has malformed ciphertext: {e}")))?;
            let value = match self.cipher.decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &ct,
                    aad: id.as_bytes(),
                },
            ) {
                Ok(v) => v,
                Err(_) => {
                    for (_, mut v) in plain {
                        v.zeroize();
                    }
                    return Err(Error::Secret(format!(
                        "entry {id} failed to decrypt during rekey"
                    )));
                }
            };
            let s = match String::from_utf8(value) {
                Ok(s) => s,
                Err(e) => {
                    for (_, mut v) in plain {
                        v.zeroize();
                    }
                    return Err(Error::Secret(format!("entry {id} is not valid UTF-8: {e}")));
                }
            };
            plain.push((id.clone(), s));
        }

        let new_cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(new_key));
        let mut new_file = VaultFile {
            version: file.version.max(1),
            entries: BTreeMap::new(),
        };
        for (id, mut value) in plain {
            let mut nonce_bytes = [0u8; NONCE_LEN];
            rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
            let ct = new_cipher.encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: value.as_bytes(),
                    aad: id.as_bytes(),
                },
            );
            let fp = fingerprint(&value);
            value.zeroize();
            let ct = ct.map_err(|_| Error::Secret("encryption failed during rekey".into()))?;
            new_file.entries.insert(
                id,
                Entry {
                    nonce: B64.encode(nonce_bytes),
                    ct: B64.encode(&ct),
                    fingerprint: fp,
                    updated_at: crate::ids::now_millis(),
                },
            );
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
        // Park the live key before it is replaced, so an open that finds the new key next to
        // unchanged ciphertext can recover (see `Vault::open`). The backup is dropped once the
        // rotation has fully landed.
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
        // The old view decrypts under a key this handle no longer holds; drop it.
        *self
            .rotated_view
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.dirty = false;
        Ok(())
    }

    /// The vault file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::fmt::Debug for Vault {
    /// Prints the vault's shape and never its key.
    ///
    /// A derived `Debug` would render the expanded AES key schedule into any log line that
    /// happened to format a `Vault`, which is exactly the kind of accidental disclosure this module
    /// exists to prevent.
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
        // Best effort: a caller that forgot to flush should not lose data, and a caller that
        // deliberately discarded changes is rare enough that durability is the better default.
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
    // Read the signature from the same descriptor as the bytes. A concurrent rename can change
    // what the path points to without changing the generation this descriptor represents.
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
        // The descriptor remains owned by `lock`, and closing it releases the advisory lock.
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

/// Atomically create `vault.key` with `O_CREAT | O_EXCL` (`0600`) when absent, returning
/// `Ok(Some(key_bytes))` if this call minted the key or `Ok(None)` if an existing key should be
/// read. Prevents concurrent first-starts from overwriting each other's newly generated keys.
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

/// A short, non-reversible display label for a secret.
///
/// Shows a recognisable prefix and the last four characters, which is enough for a person to tell
/// two keys apart in a list and not enough to use one. Short values reveal nothing at all, because
/// a four-character prefix of an eight-character secret would be half of it.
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

/// Whether a string looks like a credential, for the CI check that no key is ever committed.
///
/// Deliberately biased towards false positives: a check that misses a real key is worthless, while
/// a check that flags a harmless string costs someone thirty seconds.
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
    // A JWT: three base64url segments with a decodable-looking header. A refresh or access token
    // in this shape is the most likely thing to leak, and it has no giveaway prefix.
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
    // A long opaque hex or base64 blob is a plausible key and worth flagging.
    s.len() >= 40
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The conventional vault id for a provider's account credential.
pub fn account_secret_id(provider_id: &str, account_id: &str) -> String {
    format!("provider/{provider_id}/account/{account_id}")
}

/// The conventional vault id for a client key's material.
pub fn client_key_secret_id(client_key_id: &str) -> String {
    format!("client-key/{client_key_id}")
}

/// The conventional vault id for a provider-wide secret, when an account is not involved.
pub fn provider_secret_id(provider_id: &str) -> String {
    format!("provider/{provider_id}/secret")
}
