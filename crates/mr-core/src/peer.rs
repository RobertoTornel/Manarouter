//! Pure helpers for peer-to-peer config sync, 3-way conflict detection, lead election,
//! pairing codes, and release version comparison.
//!
//! All functions here are deterministic and I/O-free so they can be verified directly
//! without spawning listeners or touching the filesystem.

use rand::Rng;
use sha2::{Digest, Sha256};

/// Vault key where the shared cluster sync bearer token is stored on every joined peer.
pub const CLUSTER_TOKEN_VAULT_KEY: &str = "system/peer_cluster_token";

/// Default pairing-code lifetime in seconds (10 minutes).
pub const PAIRING_CODE_TTL_SECS: i64 = 10 * 60;

/// Unambiguous uppercase alphanumeric alphabet (omits `0`, `O`, `1`, `I`).
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// Result of comparing one entity's `base`, `local`, and `remote` digests during sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeAction {
    /// Local and remote already agree (or all three are absent).
    Unchanged,
    /// Only remote changed since base — safe to apply remote locally.
    TakeRemote,
    /// Only local changed since base — safe to propagate local to the lead.
    PushLocal,
    /// Both local and remote changed differently since base — operator must decide.
    Conflict,
}

/// SHA-256 hex digest of a canonical UTF-8 payload string.
pub fn payload_digest(payload: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    let out = hasher.finalize();
    let mut hex = String::with_capacity(out.len() * 2);
    for byte in out {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Deterministic 3-way merge decision for a single synced entity.
///
/// `None` means the entity is absent (never existed or deleted) on that side.
pub fn three_way_merge(
    base: Option<&str>,
    local: Option<&str>,
    remote: Option<&str>,
) -> MergeAction {
    if local == remote {
        return MergeAction::Unchanged;
    }
    if local == base {
        return MergeAction::TakeRemote;
    }
    if remote == base {
        return MergeAction::PushLocal;
    }
    // Both diverged from base (including first-time join with differing local & remote).
    MergeAction::Conflict
}

/// Deterministic lead election across reachable peers.
///
/// Each candidate is `(priority, peer_id)`. Lower priority number wins; ties break on
/// lexicographically smaller `peer_id` so every node computes the exact same winner.
pub fn elect_lead(candidates: &[(u32, &str)]) -> Option<String> {
    candidates
        .iter()
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, id)| (*id).to_owned())
}

/// Generate a human-friendly, cryptographically random one-time pairing code (`MR-XXXX-XXXX`).
pub fn generate_pairing_code() -> String {
    let mut rng = rand::thread_rng();
    let mut group = || -> String {
        (0..4)
            .map(|_| CODE_ALPHABET[rng.gen_range(0..CODE_ALPHABET.len())] as char)
            .collect()
    };
    format!("MR-{}-{}", group(), group())
}

/// Normalize a user-typed pairing code for comparison (trim, uppercase, strip dashes/spaces).
pub fn normalize_pairing_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Generate a 32-byte random hex cluster token for peer-to-peer authentication.
pub fn generate_cluster_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Parse a semver-like tag (`v0.5.7`, `0.5.8`, `0.5.8-rc1`) into `(major, minor, patch)`.
pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// Return `true` when `latest` is strictly newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Constant-time byte-slice comparison for bearer tokens and pairing code hashes.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_way_merge_handles_all_cases() {
        assert_eq!(
            three_way_merge(Some("a"), Some("a"), Some("a")),
            MergeAction::Unchanged
        );
        assert_eq!(three_way_merge(None, None, None), MergeAction::Unchanged);
        assert_eq!(
            three_way_merge(Some("a"), Some("b"), Some("b")),
            MergeAction::Unchanged
        );
        assert_eq!(
            three_way_merge(Some("a"), Some("a"), Some("b")),
            MergeAction::TakeRemote
        );
        assert_eq!(
            three_way_merge(None, None, Some("new")),
            MergeAction::TakeRemote
        );
        assert_eq!(
            three_way_merge(Some("a"), Some("b"), Some("a")),
            MergeAction::PushLocal
        );
        assert_eq!(
            three_way_merge(Some("a"), None, Some("a")),
            MergeAction::PushLocal
        );
        assert_eq!(
            three_way_merge(Some("a"), Some("b"), Some("c")),
            MergeAction::Conflict
        );
        assert_eq!(
            three_way_merge(None, Some("local"), Some("remote")),
            MergeAction::Conflict
        );
        assert_eq!(
            three_way_merge(Some("a"), None, Some("b")),
            MergeAction::Conflict
        );
    }

    #[test]
    fn lead_election_is_deterministic_by_priority_then_id() {
        assert_eq!(elect_lead(&[]), None);
        assert_eq!(
            elect_lead(&[(20, "peer-a"), (10, "peer-z"), (10, "peer-b")]),
            Some("peer-b".to_owned())
        );
    }

    #[test]
    fn pairing_code_format_and_normalization() {
        let code = generate_pairing_code();
        assert!(code.starts_with("MR-"));
        assert_eq!(code.len(), 12);
        assert_eq!(
            normalize_pairing_code(" mr-ab23 cd45 "),
            normalize_pairing_code("MRAB23CD45")
        );
    }

    #[test]
    fn version_comparison_handles_v_prefix() {
        assert!(is_newer_version("0.5.7", "v0.5.8"));
        assert!(is_newer_version("0.5.7", "0.6.0"));
        assert!(!is_newer_version("0.5.7", "v0.5.7"));
        assert!(!is_newer_version("0.5.8", "v0.5.7"));
        assert!(!is_newer_version("invalid", "v0.5.8"));
    }

    #[test]
    fn constant_time_eq_checks_length_and_content() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }
}
