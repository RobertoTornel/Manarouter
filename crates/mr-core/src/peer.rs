use rand::Rng;

pub const CLUSTER_TOKEN_VAULT_KEY: &str = "system/peer_cluster_token";

pub const PAIRING_CODE_TTL_SECS: i64 = 10 * 60;

const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeAction {
    Unchanged,
    TakeRemote,
    PushLocal,
    Conflict,
}

pub fn payload_digest(payload: &str) -> String {
    crate::ids::sha256_hex(payload.as_bytes())
}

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
    MergeAction::Conflict
}

pub fn elect_lead(candidates: &[(u32, &str)]) -> Option<String> {
    candidates
        .iter()
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, id)| (*id).to_owned())
}

pub fn generate_pairing_code() -> String {
    let mut rng = rand::thread_rng();
    let mut group = || -> String {
        (0..4)
            .map(|_| CODE_ALPHABET[rng.gen_range(0..CODE_ALPHABET.len())] as char)
            .collect()
    };
    format!("MR-{}-{}", group(), group())
}

pub fn normalize_pairing_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

pub fn generate_cluster_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill(&mut bytes);
    crate::ids::hex_encode(&bytes)
}

pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    crate::ids::constant_time_eq(a.as_bytes(), b.as_bytes())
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
