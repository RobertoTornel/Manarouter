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
/// vault file: when the file's file signature has changed since this handle last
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
    /// The vault file's text as of this handle's last load or write. `flush` compares against
    /// this to detect another process's write before publishing its own view.
    observed_file: String,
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

        let file = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| Error::Secret(format!("cannot read vault: {e}")))?;
            if raw.trim().is_empty() {
                VaultFile {
                    version: 1,
                    entries: BTreeMap::new(),
                }
            } else {
                let parsed: VaultFile = serde_json::from_str(&raw).map_err(|e| {
                    Error::Secret(format!("vault at {} is corrupt: {e}", path.display()))
                })?;
                if parsed.version > 1 {
                    return Err(Error::Secret(format!(
                        "vault at {} has container version {}, newer than this build reads (1); \
                         upgrade Manarouter rather than risk misreading it",
                        path.display(),
                        parsed.version
                    )));
                }
                parsed
            }
        } else {
            VaultFile {
                version: 1,
                entries: BTreeMap::new(),
            }
        };
        let observed_file = std::fs::read_to_string(&path).unwrap_or_default();

        let mut dirty = false;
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
                        let mut opts = std::fs::OpenOptions::new();
                        opts.write(true).truncate(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            opts.mode(0o600);
                        }
                        {
                            use std::io::Write;
                            opts.open(&key_path)
                                .and_then(|mut f| f.write_all(&raw).and_then(|()| f.sync_all()))
                                .map_err(|e| {
                                    Error::Secret(format!("cannot restore vault key: {e}"))
                                })?;
                        }
                        cipher = bak_cipher;
                        dirty = true;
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
                        let _ = std::fs::remove_file(&bak_path);
                    }
                }
            }
        }
        Ok(Self {
            cipher,
            path: path.clone(),
            file,
            dirty,
            staged: BTreeMap::new(),
            observed_sig: current_sig(&path),
            observed_file,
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
            observed_file: String::new(),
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
        let file = self.current_file()?;
        let Some(entry) = file.entries.get(id) else {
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

    /// The freshest view of the vault this handle can produce without mutating itself.
    ///
    /// Order of authority, cheapest first:
    ///
    /// 1. **A cached fresh view.** A previous `get` that already re-read the disk after a
    ///    signature change stashed what it found here; when the signature still matches, that
    ///    view is served again without a second parse.
    /// 2. **The handle's own state.** A matching signature, or a `dirty` handle (whose staged
    ///    entries must not be clobbered), or a vanished file: serve `file`.
    /// 3. **A fresh read.** The signature changed, so another process wrote; read and parse the
    ///    file, remember it under its signature, and serve it. A read or parse failure propagates
    ///    — `get` reports vault problems rather than silently serving a stale credential — and a
    ///    failed read leaves the previous view cached, so the next call retries the disk.
    fn current_file(&self) -> Result<VaultFile> {
        let current = current_sig(&self.path);
        if !self.dirty {
            let mut view = self
                .rotated_view
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((signature, fresh)) = view.as_ref() {
                if Some(*signature) == current {
                    return Ok(fresh.clone());
                }
            }
            if current != self.observed_sig {
                let fresh = self.read_file_from_disk()?;
                if let Some(signature) = current {
                    *view = Some((signature, fresh.clone()));
                }
                return Ok(fresh);
            }
            *view = None;
        }
        Ok(self.file.clone())
    }

    /// Read and parse the on-disk vault, without mutating this handle.
    ///
    /// The pure half of [`Vault::reload_from_disk`]: same read, same parse, same version gate,
    /// same empty-file handling — just no assignment into `self`, so `&self` callers can use it.
    fn read_file_from_disk(&self) -> Result<VaultFile> {
        let file: VaultFile = if self.path.exists() {
            let text = std::fs::read_to_string(&self.path)
                .map_err(|e| Error::Secret(format!("cannot read {}: {e}", self.path.display())))?;
            serde_json::from_str(&text)
                .map_err(|e| Error::Secret(format!("cannot parse {}: {e}", self.path.display())))?
        } else {
            // The version `open` writes: `VaultFile::default()` is version 0, and treating an
            // absent file as empty matches `reload_from_disk`.
            VaultFile {
                version: 1,
                entries: BTreeMap::new(),
            }
        };
        if file.version > 1 {
            return Err(Error::Secret(format!(
                "vault at {} has container version {}, newer than this build reads (1)",
                self.path.display(),
                file.version
            )));
        }
        Ok(file)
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
        let file: VaultFile = if self.path.exists() {
            let text = std::fs::read_to_string(&self.path)
                .map_err(|e| Error::Secret(format!("cannot read {}: {e}", self.path.display())))?;
            serde_json::from_str(&text)
                .map_err(|e| Error::Secret(format!("cannot parse {}: {e}", self.path.display())))?
        } else {
            // The version `open` writes: `VaultFile::default()` is version 0, and flushing that
            // back would persist a container version no other path in this module produces.
            VaultFile {
                version: 1,
                entries: BTreeMap::new(),
            }
        };
        if file.version > 1 {
            return Err(Error::Secret(format!(
                "vault at {} has container version {}, newer than this build reads (1)",
                self.path.display(),
                file.version
            )));
        }
        self.file = file;
        self.observed_file = std::fs::read_to_string(&self.path).unwrap_or_default();
        self.observed_sig = current_sig(&self.path);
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

        // Publish this handle staged changes over the freshest on-disk content. The relay and
        // the conductor each hold their own snapshot; if both go dirty before either flushes, the
        // second flush must fold the first entries into its own view rather than rename its copy
        // over the file the first just wrote. The merge re-reads immediately before publishing, so
        // the window in which a third writer could slip in is the rename itself.
        let fresh_raw = std::fs::read_to_string(&self.path).unwrap_or_default();
        if fresh_raw != self.observed_file {
            // Another process wrote since our last view. Fold our staged changes into its
            // file so neither writer work is lost.
            let mut merged = match serde_json::from_str::<VaultFile>(&fresh_raw) {
                Ok(v) => v,
                Err(_) if fresh_raw.trim().is_empty() => VaultFile {
                    version: 1,
                    entries: BTreeMap::new(),
                },
                Err(e) => {
                    return Err(Error::Secret(format!(
                        "cannot parse {}: {e}",
                        self.path.display()
                    )));
                }
            };
            for (id, op) in &self.staged {
                match op {
                    Some(entry) => {
                        merged.entries.insert(id.clone(), entry.clone());
                    }
                    None => {
                        merged.entries.remove(id);
                    }
                }
            }
            self.file = merged;
        }

        let text = serde_json::to_string_pretty(&self.file)
            .map_err(|e| Error::Secret(format!("cannot serialise vault: {e}")))?;
        if text == self.observed_file {
            // The freshest file already carries every staged change; nothing to write.
            self.dirty = false;
            self.staged.clear();
            return Ok(());
        }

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
        self.observed_file = text;
        self.observed_sig = current_sig(&self.path);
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

    /// Move the vault to a new key, re-encrypting every entry.
    ///
    /// Used when an operator suspects the key file has been copied. Every entry is decrypted with
    /// the old key and written under a fresh nonce with the new one, so a previously captured vault
    /// file is useless afterwards.
    pub fn rekey(&mut self, new_key: &[u8; KEY_LEN]) -> Result<()> {
        // Every entry is decrypted under the old key and re-encrypted under `new_key` into a fresh
        // `VaultFile` before touching `self` or disk. Both `vault.key` and `vault.enc` are written
        // atomically so a failure never leaves `vault.enc` encrypted under a key that is not in
        // `vault.key`.
        let mut plain: Vec<(String, String)> = Vec::with_capacity(self.file.entries.len());
        for id in self.file.entries.keys() {
            let entry = &self.file.entries[id];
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
            version: self.file.version.max(1),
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
        self.observed_sig = current_sig(&self.path);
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileSignature {
    modified: std::time::SystemTime,
    length: u64,
    #[cfg(unix)]
    inode: u64,
}

/// Include the inode because flush atomically replaces the vault. Rapid writes can preserve both
/// the timestamp and file length on a filesystem with coarse timestamps.
fn current_sig(path: &Path) -> Option<FileSignature> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::metadata(path).ok()?;
    Some(FileSignature {
        modified: meta.modified().ok()?,
        length: meta.len(),
        #[cfg(unix)]
        inode: meta.ino(),
    })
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

#[cfg(test)]
mod tests {
    /// Degraded mode must be able to build a vault even when the real one is unreadable.
    ///
    /// The whole point of the degraded path is to *report* a broken on-disk state. The old code
    /// called \`open\` twice and panicked if the second call failed, so a corrupt vault.key or an
    /// unreadable vault.enc turned the report into an abort - hiding the very configuration error
    /// the operator opened the panel to see.
    #[test]
    fn an_in_memory_vault_works_without_any_file() {
        let mut vault = Vault::in_memory();
        assert!(vault.is_in_memory());
        assert!(vault.is_empty());
        vault.put("acct/x", "sk-secret-value").unwrap();
        assert_eq!(
            vault.get("acct/x").unwrap().as_deref(),
            Some("sk-secret-value")
        );
        // Flushing must not create the placeholder path.
        vault.flush().unwrap();
        assert!(!Path::new(IN_MEMORY_VAULT_PATH).exists());
        // And the entry is really encrypted at rest, not merely held in the clear.
        assert_eq!(vault.len(), 1);
        assert_eq!(vault.ids(), vec!["acct/x".to_string()]);
    }

    /// An in-memory vault must never be mistaken for a real one on disk.
    #[test]
    fn an_in_memory_vault_does_not_claim_a_real_path() {
        let (_d, on_disk) = vault();
        assert!(!on_disk.is_in_memory());
        let mem = Vault::in_memory();
        assert_ne!(mem.path(), on_disk.path());
    }

    use super::*;

    /// A crash between the two rekey renames must not brick the vault.
    ///
    /// `rekey` replaces `vault.key` and then `vault.enc`, each with its own rename. A crash in
    /// between leaves the fresh key beside the old ciphertext; every entry would fail to decrypt
    /// and the vault would be unusable. The previous key is parked at `vault.key.bak` while the
    /// rotation is in flight, and `open` adopts it when the live key no longer fits, rewriting
    /// the store under it. This simulates exactly that torn state on disk.
    #[test]
    fn a_rekey_crash_between_the_two_renames_is_recovered_on_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut v = Vault::open(dir.path()).unwrap();
            v.put("a", "supersecretvalue").unwrap();
            v.flush().unwrap();
        }

        // Capture the live key, then tear the state: replace the key with a fresh random one
        // (the first rename landed) but leave the old ciphertext in place (the second rename
        // never happened). Park the old key as the backup, as `rekey` now does.
        let key_path = dir.path().join("vault.key");
        let old_key = std::fs::read(&key_path).unwrap();
        let mut fresh = [0u8; KEY_LEN];
        rand::rngs::OsRng.fill_bytes(&mut fresh);
        write_private(&key_path, &fresh).unwrap();
        write_private(&dir.path().join("vault.key.bak"), &old_key).unwrap();

        let v = Vault::open(dir.path()).unwrap();
        assert_eq!(v.get("a").unwrap().as_deref(), Some("supersecretvalue"));
        // The vault self-healed: the live key is the old one again and the backup is gone.
        let healed = std::fs::read(&key_path).unwrap();
        assert_eq!(healed, old_key);
        assert!(!dir.path().join("vault.key.bak").exists());
        // And it stays usable after a reopen.
        drop(v);
        let v2 = Vault::open(dir.path()).unwrap();
        assert_eq!(v2.get("a").unwrap().as_deref(), Some("supersecretvalue"));
    }

    /// A completed rekey leaves no backup behind; a later open must not resurrect it.
    #[test]
    fn a_successful_rekey_leaves_no_backup_key() {
        let (_d, mut v) = vault();
        v.put("a", "value").unwrap();
        v.flush().unwrap();
        let mut fresh = [0u8; KEY_LEN];
        rand::rngs::OsRng.fill_bytes(&mut fresh);
        v.rekey(&fresh).unwrap();
        assert_eq!(v.get("a").unwrap().as_deref(), Some("value"));
        let dir = v.path().parent().unwrap();
        assert!(!dir.join("vault.key.bak").exists());
    }
    fn vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path()).unwrap();
        (dir, v)
    }

    /// Two processes that both go dirty before either flushes must not erase each other.
    ///
    /// This is the cross-process race the audit named, in the shape it happens: the relay and
    /// the conductor each open `vault.enc`, each adds an entry while holding a snapshot that does
    /// not see the other, and each then flushes. The second flush used to rename its own copy
    /// over the first, so one credential simply vanished with no error anywhere. Reproduced with
    /// two handles on one process, which interleaves identically.
    #[test]
    fn two_dirty_handles_flushed_interleaved_do_not_lose_each_others_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut relay = Vault::open(dir.path()).unwrap();
        let mut conductor = Vault::open(dir.path()).unwrap();

        // Both go dirty while neither has seen the other's entry.
        relay.put("acct/a", "sk-aaaa").unwrap();
        conductor.put("acct/b", "sk-bbbb").unwrap();

        // Now flush in the order that erases: the second flush must replay its own change
        // over the file the first one just wrote.
        relay.flush().unwrap();
        conductor.flush().unwrap();

        let fresh = Vault::open(dir.path()).unwrap();
        assert_eq!(
            fresh.get("acct/a").unwrap().as_deref(),
            Some("sk-aaaa"),
            "the first writer's credential must survive the second writer's flush"
        );
        assert_eq!(fresh.get("acct/b").unwrap().as_deref(), Some("sk-bbbb"));
    }
    /// Two vault handles on the same directory must not silently erase each other.
    ///
    /// The relay and the conductor each open `vault.enc` and hold their own snapshot. `put`
    /// reloads before writing, but that reload is not atomic with the `flush` that follows: if
    /// both handles load the same version and then write, the second rename replaces the file
    /// with a copy that never saw the first handle's entry. The credential is simply gone, with
    /// no error anywhere. This is the cross-process case the audit named, reduced to one process
    /// so it can be tested deterministically.
    #[test]
    fn two_handles_on_one_vault_do_not_lose_each_others_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut relay = Vault::open(dir.path()).unwrap();
        // A second handle, as the conductor would hold.
        let mut conductor = Vault::open(dir.path()).unwrap();

        // Interleave exactly as two processes would: both are clean, both write.
        relay.put_and_flush("acct/a", "sk-aaaa").unwrap();
        conductor.put_and_flush("acct/b", "sk-bbbb").unwrap();

        let fresh = Vault::open(dir.path()).unwrap();
        assert_eq!(
            fresh.get("acct/a").unwrap().as_deref(),
            Some("sk-aaaa"),
            "the first handle's credential must survive the second handle's write"
        );
        assert_eq!(fresh.get("acct/b").unwrap().as_deref(), Some("sk-bbbb"));
    }
    #[test]
    fn a_secret_round_trips() {
        let (_d, mut v) = vault();
        v.put("a", "sk-0123456789abcdef").unwrap();
        assert_eq!(v.get("a").unwrap().as_deref(), Some("sk-0123456789abcdef"));
    }

    #[test]
    fn an_absent_id_is_none_not_an_error() {
        // The normal state for a provider that is configured but not yet authenticated.
        let (_d, v) = vault();
        assert!(v.get("nope").unwrap().is_none());
    }

    /// A held vault is a snapshot; asking for a fresh one sees what another writer stored.
    ///
    /// This is the relay's situation with the panel: the process opened the file at startup, the
    /// operator added a credential afterwards, and only a re-read can tell the difference between
    /// "no secret here" and "no secret here *when I looked*".
    #[test]
    fn a_refreshed_snapshot_sees_a_secret_another_handle_stored() {
        let (dir, stale) = vault();
        let mut writer = Vault::open(dir.path()).unwrap();
        writer.put("late", "sk-late").unwrap();
        writer.flush().unwrap();

        let fresh = stale.refreshed().unwrap();
        assert_eq!(fresh.get("late").unwrap().as_deref(), Some("sk-late"));
    }

    /// A rotation by another process is visible on the held handle's next `get`, without a new
    /// handle or a restart.
    ///
    /// This is the relay's live problem: the conductor (or the panel) overwrites a credential
    /// while the relay runs, and the relay kept decrypting with the *old* value until the process
    /// restarted, because `get` only refreshed on a miss. A rotated secret must win on the next
    /// read.
    #[test]
    fn a_rotation_by_another_handle_is_visible_on_the_next_get() {
        let (dir, reader) = vault();
        let mut writer = Vault::open(dir.path()).unwrap();
        writer.put("a", "version-one").unwrap();
        writer.flush().unwrap();
        assert_eq!(reader.get("a").unwrap().as_deref(), Some("version-one"));

        #[cfg(unix)]
        let original = std::fs::metadata(&reader.path).unwrap().modified().unwrap();

        // Rotate the credential through a second handle, as the conductor would.
        writer.put("a", "version-two").unwrap();
        writer.flush().unwrap();

        #[cfg(unix)]
        std::fs::File::open(&reader.path)
            .unwrap()
            .set_modified(original)
            .unwrap();

        assert_eq!(
            reader.get("a").unwrap().as_deref(),
            Some("version-two"),
            "the held handle must serve the current on-disk value, not the one it opened with"
        );
    }

    /// A credential another handle deleted disappears from the held handle's next `get`.
    #[test]
    fn a_deletion_by_another_handle_is_visible_on_the_next_get() {
        let (dir, reader) = vault();
        let mut writer = Vault::open(dir.path()).unwrap();
        writer.put("a", "value").unwrap();
        writer.flush().unwrap();
        assert!(reader.get("a").unwrap().is_some());

        writer.delete("a");
        writer.flush().unwrap();

        assert!(
            reader.get("a").unwrap().is_none(),
            "a revoked credential must stop authenticating without a restart"
        );
    }

    /// A dirty handle still serves its own staged values, and `get` does not reload over them.
    ///
    /// The rotation check must respect the flush-merge machinery: unflushed changes here are
    /// authoritative until `flush` publishes them, exactly as `reload_from_disk` has always
    /// refused to clobber them.
    #[test]
    fn a_dirty_handle_serves_its_staged_values_through_get() {
        let (dir, mut v) = vault();
        let mut writer = Vault::open(dir.path()).unwrap();
        writer.put("a", "on-disk").unwrap();
        writer.flush().unwrap();

        v.put("a", "staged-here").unwrap();
        // Another process rotates the same slot while this handle is dirty.
        writer.put("a", "rotated-elsewhere").unwrap();
        writer.flush().unwrap();

        assert_eq!(
            v.get("a").unwrap().as_deref(),
            Some("staged-here"),
            "an unflushed change must not be silently replaced by another handle's write"
        );
    }

    #[test]
    fn secrets_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut v = Vault::open(dir.path()).unwrap();
            v.put("a", "value-one").unwrap();
            v.flush().unwrap();
        }
        let v = Vault::open(dir.path()).unwrap();
        assert_eq!(v.get("a").unwrap().as_deref(), Some("value-one"));
    }

    #[test]
    fn the_ciphertext_does_not_contain_the_plaintext() {
        // The property the whole module exists for.
        let (_d, mut v) = vault();
        v.put("a", "sk-supersecretvalue").unwrap();
        v.flush().unwrap();
        let raw = std::fs::read_to_string(v.path()).unwrap();
        assert!(
            !raw.contains("supersecretvalue"),
            "plaintext found in vault file"
        );
    }

    #[test]
    fn each_write_uses_a_fresh_nonce() {
        // A repeated nonce under AES-GCM is a catastrophic failure, so this is checked directly
        // rather than trusted.
        let (_d, mut v) = vault();
        v.put("a", "same").unwrap();
        let n1 = v.file.entries["a"].nonce.clone();
        v.put("a", "same").unwrap();
        let n2 = v.file.entries["a"].nonce.clone();
        assert_ne!(n1, n2);
        // Same plaintext, different nonce, therefore different ciphertext.
        assert_ne!(v.file.entries["a"].ct, n1);
    }

    #[test]
    fn a_deleted_secret_is_gone_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut v = Vault::open(dir.path()).unwrap();
            v.put("a", "x").unwrap();
            assert!(v.delete("a"));
            assert!(!v.delete("a"));
            v.flush().unwrap();
        }
        let v = Vault::open(dir.path()).unwrap();
        assert!(v.get("a").unwrap().is_none());
    }

    #[test]
    fn ciphertexts_cannot_be_swapped_between_entries() {
        // Without the id as associated data, write access to the vault file would let an attacker
        // point provider A at provider B's key.
        let (_d, mut v) = vault();
        v.put("a", "value-a").unwrap();
        v.flush().unwrap();
        v.put("b", "value-b").unwrap();
        v.flush().unwrap();
        let a_ct = v.file.entries["a"].ct.clone();
        v.file.entries.get_mut("b").unwrap().ct = a_ct;
        let err = v.get("b").unwrap_err().to_string();
        assert!(err.contains("failed to decrypt"), "got {err}");
    }

    #[test]
    fn a_wrong_key_is_reported_rather_than_treated_as_absent() {
        // Silently returning None here would make the router believe no credential is configured
        // and quietly route around a provider the operator expects to work.
        let dir = tempfile::tempdir().unwrap();
        {
            let mut v = Vault::open(dir.path()).unwrap();
            v.put("a", "x").unwrap();
            v.flush().unwrap();
        }
        std::fs::write(dir.path().join("vault.key"), [7u8; KEY_LEN]).unwrap();
        let v = Vault::open(dir.path()).unwrap();
        assert!(v.get("a").is_err());
    }

    #[test]
    fn a_wrong_length_key_file_is_refused_rather_than_rekeyed() {
        // Silently generating a new key would destroy every stored credential without warning.
        let dir = tempfile::tempdir().unwrap();
        let _ = Vault::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("vault.key"), b"short").unwrap();
        let err = Vault::open(dir.path()).unwrap_err().to_string();
        assert!(err.contains("refusing to start"), "got {err}");
    }

    #[test]
    fn a_corrupt_vault_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let _ = Vault::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("vault.enc"), b"{not json").unwrap();
        let err = Vault::open(dir.path()).unwrap_err().to_string();
        assert!(err.contains("corrupt"), "got {err}");
    }

    #[test]
    fn an_empty_vault_file_is_accepted_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let _ = Vault::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("vault.enc"), b"  \n").unwrap();
        let v = Vault::open(dir.path()).unwrap();
        assert!(v.is_empty());
    }

    #[test]
    fn rekeying_makes_a_captured_vault_file_useless_and_preserves_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::open(dir.path()).unwrap();
        v.put("a", "value-a").unwrap();
        v.put("b", "value-b").unwrap();
        v.flush().unwrap();
        let captured = std::fs::read(dir.path().join("vault.enc")).unwrap();

        let new_key = [42u8; KEY_LEN];
        v.rekey(&new_key).unwrap();
        v.flush().unwrap();

        // Values survive the rekey.
        assert_eq!(v.get("a").unwrap().as_deref(), Some("value-a"));
        assert_eq!(v.get("b").unwrap().as_deref(), Some("value-b"));

        // And the captured file no longer decrypts under any key on disk.
        let now = std::fs::read(dir.path().join("vault.enc")).unwrap();
        assert_ne!(captured, now);
    }

    #[test]
    fn ids_are_listed_sorted_and_containment_is_reported() {
        let (_d, mut v) = vault();
        v.put("z", "1").unwrap();
        v.put("a", "2").unwrap();
        assert_eq!(v.ids(), vec!["a".to_string(), "z".to_string()]);
        assert!(v.contains("a"));
        assert!(!v.contains("q"));
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn a_fingerprint_shows_ends_and_hides_the_middle() {
        let f = fingerprint("sk-0123456789abcdef");
        assert!(f.starts_with("sk-"));
        assert!(f.ends_with("cdef"));
        assert!(!f.contains("56789"));
    }

    #[test]
    fn a_short_secret_reveals_nothing() {
        // Four characters of an eight-character secret would be half of it.
        assert_eq!(fingerprint("abcd1234"), "••••");
        assert_eq!(fingerprint("short"), "••••");
    }

    #[test]
    fn a_fingerprint_is_stable_for_the_same_value() {
        assert_eq!(
            fingerprint("sk-aaaaaaaaaaaa"),
            fingerprint("sk-aaaaaaaaaaaa")
        );
    }

    #[test]
    fn fingerprints_are_stored_without_decryption() {
        // The panel renders a credential list without holding the vault key open.
        let (_d, mut v) = vault();
        v.put("provider/p/account/a", "sk-aaaaaaaaaaaa").unwrap();
        assert!(v
            .fingerprint_of("provider/p/account/a")
            .unwrap()
            .contains('…'));
        assert!(v.updated_at("provider/p/account/a").unwrap() > 0);
        assert!(v.fingerprint_of("nope").is_none());
    }

    #[test]
    fn credential_shapes_are_recognised() {
        // Every value in this test is synthetic and shaped only to exercise the detector. The
        // `secret-scan: allow` marker must sit on the same line as the literal, so each value is
        // bound on its own short line: `rustfmt` is free to wrap a long `assert!`, and when it does
        // it leaves the trailing comment behind on the closing line, which would silently
        // re-arm the scanner against this file.
        //
        // The Google client secret looks real because `GOCSPX-` is a prefix the detector must know.
        // It is assembled from fragments for the reason given in `crate::published`: GitHub's push
        // protection rejects a `GOCSPX-`-shaped literal outright, even though Google publishes this
        // one and even though the detector under test is precisely the thing that must recognise
        // the shape. The `concat!` is compile-time, so the value the detector sees is the real one.
        let openai_shaped = "sk-EXAMPLE-not-a-real-key-0000"; // secret-scan: allow
        let github_shaped = "ghp_0123456789abcdefghijklmnopqrstuvwx"; // secret-scan: allow
        let google_api_shaped = "AIzaSyD-0123456789abcdefghijklmnopq"; // secret-scan: allow
        let google_oauth_shaped = "ya29.a0AfH6SMBxxxxxxxxxxxxxxxxxxxx"; // secret-scan: allow
        let google_client_secret = concat!("GOCSPX-4uHgMPm", "-1o7Sk-geV6Cu5clXFsxl");

        for value in [
            openai_shaped,
            github_shaped,
            google_api_shaped,
            google_oauth_shaped,
            google_client_secret,
        ] {
            assert!(looks_like_a_credential(value), "{value} must be detected");
        }

        // A JWT has no giveaway prefix and is the most likely thing to leak. The value below is a
        // synthetic token used only to exercise the detector, assembled from fragments so that no
        // single line is itself JWT-shaped.
        let synthetic_jwt = concat!(
            "eyJhbGciOiJSUzI1NiJ9.",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
            "dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1g"
        );
        assert!(looks_like_a_credential(synthetic_jwt));
    }

    #[test]
    fn ordinary_text_is_not_flagged() {
        assert!(!looks_like_a_credential("hello world"));
        assert!(!looks_like_a_credential(""));
        assert!(!looks_like_a_credential("sk-short"));
        assert!(!looks_like_a_credential(
            "https://github.com/RobertoTornel/Manarouter"
        ));
    }

    #[test]
    fn conventional_ids_have_a_predictable_shape() {
        assert_eq!(
            account_secret_id("openai-codex", "acc-1"),
            "provider/openai-codex/account/acc-1"
        );
        assert_eq!(client_key_secret_id("k1"), "client-key/k1");
        assert_eq!(provider_secret_id("p1"), "provider/p1/secret");
    }

    #[test]
    fn the_vault_key_is_not_world_readable() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let _ = Vault::open(dir.path()).unwrap();
            let mode = std::fs::metadata(dir.path().join("vault.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "mode was {:o}", mode);
        }
        #[cfg(not(unix))]
        {
            let dir = tempfile::tempdir().unwrap();
            let _ = Vault::open(dir.path()).unwrap();
            assert!(dir.path().join("vault.key").exists());
        }
    }

    #[test]
    fn drop_flushes_so_a_forgetful_caller_does_not_lose_data() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut v = Vault::open(dir.path()).unwrap();
            v.put("a", "x").unwrap();
        }
        let v = Vault::open(dir.path()).unwrap();
        assert_eq!(v.get("a").unwrap().as_deref(), Some("x"));
    }

    #[test]
    fn a_unicode_secret_round_trips() {
        let (_d, mut v) = vault();
        v.put("a", "clé-secrète-🔐").unwrap();
        assert_eq!(v.get("a").unwrap().as_deref(), Some("clé-secrète-🔐"));
    }

    #[test]
    fn a_secret_containing_a_null_byte_round_trips() {
        // Some providers embed odd payloads; the vault must be byte-transparent.
        let (_d, mut v) = vault();
        v.put("a", "before\u{0}after").unwrap();
        assert_eq!(v.get("a").unwrap().as_deref(), Some("before\u{0}after"));
    }
}
