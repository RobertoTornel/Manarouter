//! Typed identifiers.
//!
//! Every identifier is a UUIDv7 rendered as a string. Two properties matter and both are
//! requirements of the v2 cross-instance sync groundwork described in `docs/22-sync-design.md`:
//!
//! 1. **Globally unique and time-ordered.** UUIDv7 embeds a millisecond timestamp, so ids sort by
//!    creation time while remaining collision-free across machines. An autoincrement integer would
//!    collide the moment two instances merged.
//! 2. **Stable across export and import.** The store never regenerates an id, so a record that is
//!    copied to another machine keeps its identity and a merge can tell "the same record changed"
//!    from "a new record appeared".
//!
//! The newtypes exist so that a provider id can never be passed where an account id is expected.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Generate a new time-ordered identifier.
///
/// UUIDv7 is used rather than v4 specifically so that ids created in sequence sort in creation
/// order, which makes the oplog and any future merge deterministic to reason about.
pub fn new_id() -> String {
    Uuid::now_v7().to_string()
}

/// Monotonic per-record revision counter.
///
/// Incremented on every write. A future sync layer compares revisions to decide which side of a
/// conflict wins, and the oplog records them so nothing is silently discarded.
pub type Revision = u64;

macro_rules! typed_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Wrap an existing identifier string.
            ///
            /// Used when loading from storage or a migration rather than when creating a record,
            /// so it deliberately does not validate the format: a migrated id from another system
            /// may legitimately not be a UUID, and rejecting it would lose data.
            pub fn from_raw(s: impl Into<String>) -> Self {
                Self(s.into())
            }

            /// Mint a fresh identifier.
            pub fn generate() -> Self {
                Self(new_id())
            }

            /// Borrow the underlying string.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Consume into the underlying string.
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(s: String) -> Self {
                Self(s)
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self(s.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

typed_id!(
    /// Identifies a provider entry, for example `openadapter` or `command-code`.
    ///
    /// This is the human-facing slug and is used in model names (`openadapter/DeepSeek-V4.1-Flash`),
    /// so unlike every other identifier it is chosen by the operator and is not a UUID.
    ProviderId
);

typed_id!(
    /// Identifies one credential within a provider: one API key, or one OAuth account.
    AccountId
);

typed_id!(
    /// Identifies a combo.
    ComboId
);

typed_id!(
    /// Identifies a client-facing API key that callers use to authenticate to the relay.
    ClientKeyId
);

typed_id!(
    /// Identifies a provider connection in the panel that does not correspond to a real provider,
    /// used for user-defined OpenAI-compatible endpoints.
    NodeId
);

typed_id!(
    /// Identifies a stored OAuth credential set.
    OAuthCredentialId
);

/// A wall-clock instant, stored as milliseconds since the Unix epoch.
///
/// Milliseconds rather than seconds because quota windows are frequently only minutes long, and
/// because latency reporting needs sub-second resolution. A signed integer is used so that a clock
/// skew into the past is representable rather than wrapping to a huge future timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Millis(pub i64);

impl Millis {
    /// The current instant.
    pub fn now() -> Self {
        Self(now_millis())
    }

    /// Construct from a raw millisecond count.
    pub const fn from_millis(v: i64) -> Self {
        Self(v)
    }

    /// The raw millisecond count.
    pub const fn as_millis(self) -> i64 {
        self.0
    }

    /// Whether this instant is strictly before `other`.
    pub const fn is_before(self, other: Self) -> bool {
        self.0 < other.0
    }

    /// This instant moved forward by `secs` seconds.
    pub const fn plus_secs(self, secs: i64) -> Self {
        Self(self.0.saturating_add(secs.saturating_mul(1000)))
    }

    /// This instant moved forward by `ms` milliseconds.
    pub const fn plus_millis(self, ms: i64) -> Self {
        Self(self.0.saturating_add(ms))
    }

    /// How many milliseconds until `self`, or zero if it is already in the past.
    pub fn remaining_ms_until(self, now: Millis) -> i64 {
        self.0.saturating_sub(now.0).max(0)
    }

    /// Render as an RFC 3339 timestamp for the panel and logs.
    pub fn to_rfc3339(self) -> String {
        use time::format_description::well_known::Rfc3339;
        time::OffsetDateTime::from_unix_timestamp_nanos((self.0 as i128).saturating_mul(1_000_000))
            .ok()
            .and_then(|dt| dt.format(&Rfc3339).ok())
            .unwrap_or_else(|| self.0.to_string())
    }
}

impl fmt::Display for Millis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

/// Milliseconds since the Unix epoch, or zero if the clock is before the epoch.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A 64-bit content hash used for model-name lookup in the routing snapshot and for deriving
/// session-affinity keys.
///
/// FNV-1a is chosen over SipHash because it is evaluated on the hot path on a handful of bytes and
/// is not exposed to adversarial input: the model name comes from the operator's own configuration
/// and the session key is never used for a security decision. It is also trivially reproducible in
/// tests, so a snapshot compiled on one machine hashes identically on another.
#[inline]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    h
}
