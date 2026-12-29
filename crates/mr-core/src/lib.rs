pub mod account_quota;
pub mod catalog;
pub mod config;
pub mod control_auth;
pub mod dialect;
pub mod error;
pub mod file_signature;
pub mod gpu;
pub mod ids;
pub mod lane;
pub mod model;
pub mod notebook;
pub mod oauth;
pub mod peer;
pub mod placeholders;
pub mod pricing;
pub mod published;
pub mod quota;
pub mod rental;
pub mod rental_caps;
pub mod rental_journal;
pub mod secret;
pub mod snapshot;
pub mod store;
pub mod tls;
pub mod usage;

pub use error::{Error, Result};

pub use dialect::{
    AccountState, AffinityMode, AuthKind, Capability, ComboStrategy, Dialect, KeyStrategy,
    MidstreamPolicy, ProviderHealth, RouteKind, WindowKind, WinnerFailMode, WinnerMetric,
};
pub use ids::{
    fnv1a64, now_millis, AccountId, ClientKeyId, ComboId, Fnv1a64, Millis, OAuthCredentialId,
    ProviderId, Revision,
};
pub use model::{
    Account, Alias, ClientKey, Combo, ComboStep, CompressionMode, CompressionSpec, CooldownScope,
    HedgeSpec, Http2Preference, ModelEntry, ModelSource, Provider, QuotaWindow,
};

pub const DEFAULT_RELAY_HOST: &str = "127.0.0.1";

pub const DEFAULT_RELAY_PORT: u16 = 20900;

pub const DEFAULT_CONTROL_HOST: &str = "127.0.0.1";

pub const DEFAULT_CONTROL_PORT: u16 = 20901;

pub const CONFIG_FORMAT_VERSION: u32 = 1;

pub const SNAPSHOT_MAGIC: [u8; 8] = *b"MROUTES1";

pub const SNAPSHOT_VERSION: u32 = 33;

pub const SCHEMA_VERSION: u32 = 10;
