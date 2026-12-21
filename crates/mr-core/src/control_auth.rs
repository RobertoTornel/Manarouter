//! Shared authentication for the relay's local `/control` endpoints.
//!
//! The relay and conductor run as independent local processes, so the relay's loopback check
//! alone cannot tell the conductor apart from another local caller. Both processes therefore share
//! a random token stored as an owner-only file under the configured state directory:
//!
//! * the relay provisions it at startup, creating it atomically and exclusively, and reuses an
//!   existing valid file on restart;
//! * the conductor reads it at call time and sends it in a request header;
//! * the token is never placed in a URL, query string, or log line.
//!
//! The state directory follows `MANAROUTER_STATE_DIR`, so staging instances have their own token.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rand::RngCore;

use crate::config;

/// Request header carrying the internal control token.
pub const HEADER: &str = "x-manarouter-control-token";

/// File name under the state directory.
const TOKEN_FILE: &str = "control.token";

/// Random token size in bytes (256 bits). Hex encoding yields 64 characters.
const TOKEN_BYTES: usize = 32;

/// Bounds for a token read from disk. Generated tokens are 64 hex characters.
const MIN_TOKEN_LEN: usize = 32;
const MAX_TOKEN_LEN: usize = 256;

/// Conventional path of the shared control token.
pub fn token_path() -> PathBuf {
    token_path_in(&config::state_dir())
}

/// Path of the shared control token under an explicit state directory.
pub fn token_path_in(state_dir: &Path) -> PathBuf {
    state_dir.join(TOKEN_FILE)
}

/// Provision the relay's control token under the configured state directory.
///
/// An existing valid token is reused so a relay restart does not break a running conductor.
/// Missing files are created with an owner-only temporary file and linked into place atomically;
/// concurrent first starts therefore agree on one token and never overwrite each other.
pub fn provision_token() -> Result<String, String> {
    provision_token_in(&config::state_dir())
}

/// Provision the relay's control token under an explicit state directory.
pub fn provision_token_in(state_dir: &Path) -> Result<String, String> {
    let path = token_path_in(state_dir);
    if std::fs::symlink_metadata(&path).is_ok() {
        return load_token_in(state_dir);
    }

    if !state_dir.exists() {
        std::fs::create_dir_all(state_dir).map_err(|e| {
            format!(
                "cannot create the state directory {}: {e}",
                state_dir.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700)).map_err(
                |e| {
                    format!(
                        "cannot restrict the state directory {}: {e}",
                        state_dir.display()
                    )
                },
            )?;
        }
    }

    let token = random_token();
    let tmp = temporary_path(state_dir);
    let mut file = create_private_file(&tmp)?;
    if let Err(e) = file
        .write_all(token.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all())
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "cannot write the control token at {}: {e}",
            tmp.display()
        ));
    }
    drop(file);

    match std::fs::hard_link(&tmp, &path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            sync_directory(state_dir);
            Ok(token)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp);
            load_token_in(state_dir)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!(
                "cannot install the control token at {}: {e}",
                path.display()
            ))
        }
    }
}

/// Load the relay's control token from the configured state directory at call time.
pub fn load_token() -> Result<String, String> {
    load_token_in(&config::state_dir())
}

/// Load the relay's control token from an explicit state directory.
///
/// Refuses a missing, symlinked, wrongly owned, or non-owner-only file so a local permission
/// mistake cannot silently downgrade the control boundary.
pub fn load_token_in(state_dir: &Path) -> Result<String, String> {
    let path = token_path_in(state_dir);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!("control token at {} is a symlink", path.display()));
    }
    let file = options.open(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "control token not found at {}; start the relay to provision it",
                path.display()
            )
        } else {
            format!("cannot open control token at {}: {e}", path.display())
        }
    })?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("cannot inspect control token at {}: {e}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "control token at {} is not a regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and does not mutate process state.
        let euid = unsafe { libc::geteuid() };
        if metadata.uid() != euid {
            return Err(format!(
                "control token at {} is not owned by the current user",
                path.display()
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "control token at {} must be owner-only (mode 0600)",
                path.display()
            ));
        }
    }
    if metadata.len() > MAX_TOKEN_LEN as u64 + 2 {
        return Err(format!("control token at {} is too large", path.display()));
    }
    let mut raw = String::new();
    file.take(MAX_TOKEN_LEN as u64 + 3)
        .read_to_string(&mut raw)
        .map_err(|e| format!("cannot read control token at {}: {e}", path.display()))?;
    if raw.len() > MAX_TOKEN_LEN + 2 {
        return Err(format!("control token at {} is too large", path.display()));
    }
    let token = raw.trim();
    if token.len() < MIN_TOKEN_LEN
        || token.len() > MAX_TOKEN_LEN
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("control token at {} is malformed", path.display()));
    }
    Ok(token.to_owned())
}

/// Compare a presented header value with the expected token in constant time.
pub fn tokens_match(expected: &str, presented: &str) -> bool {
    if expected.is_empty() || presented.is_empty() {
        return false;
    }
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    let expected = Sha256::digest(expected.as_bytes());
    let presented = Sha256::digest(presented.as_bytes());
    expected.ct_eq(&presented).into()
}

fn random_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut token = String::with_capacity(TOKEN_BYTES * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(token, "{byte:02x}");
    }
    token
}

fn temporary_path(state_dir: &Path) -> PathBuf {
    let mut suffix = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut suffix);
    let mut suffix_hex = String::with_capacity(16);
    for byte in suffix {
        use std::fmt::Write as _;
        let _ = write!(suffix_hex, "{byte:02x}");
    }
    state_dir.join(format!(
        ".{TOKEN_FILE}.{}.{}.tmp",
        std::process::id(),
        suffix_hex
    ))
}

fn create_private_file(path: &Path) -> Result<std::fs::File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot restrict {}: {e}", path.display()))?;
    }
    Ok(file)
}

fn sync_directory(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisioning_is_private_exclusive_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let token = provision_token_in(&state).unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(load_token_in(&state).unwrap(), token);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(token_path_in(&state)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        let again = provision_token_in(&state).unwrap();
        assert_eq!(again, token);
        let entries: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("control.token")]);
    }

    #[test]
    fn loading_rejects_a_token_other_users_can_read() {
        let dir = tempfile::tempdir().unwrap();
        let token = "a".repeat(64);
        let path = token_path_in(dir.path());
        std::fs::write(&path, format!("{token}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let error = load_token_in(dir.path()).unwrap_err();
        assert!(error.contains("owner-only"), "{error}");
    }

    #[test]
    fn comparison_requires_an_exact_nonempty_match() {
        let token = "a".repeat(64);
        assert!(tokens_match(&token, &token));
        assert!(!tokens_match(&token, &"a".repeat(63)));
        assert!(!tokens_match(&token, &"b".repeat(64)));
        assert!(!tokens_match("", ""));
    }
}
