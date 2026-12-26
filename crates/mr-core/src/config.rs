//! The authored configuration.
//!
//! ## Where this sits
//!
//! Manarouter keeps its configuration in one file, `~/.config/manarouter/config.json`, with
//! secrets referenced by id and stored separately (see [`crate::secret`]). The file is the single
//! source of truth: the panel edits it, the CLI edits it, an operator can hand-edit it, and the
//! compiler turns it into the routing snapshot the relay reads.
//!
//! ## Why JSON and not TOML
//!
//! TOML is friendlier to hand-editing, and an earlier revision of this project used it. It was
//! rejected for one concrete reason: **unknown-key preservation**. A v2 instance may add fields
//! that a v1 instance has never heard of, and when the v1 instance saves the file it must not
//! destroy them. With `serde_json` the round trip keeps unknown members in a `serde_json::Map` for
//! free, key order is preserved by `preserve_order`, and the file is exactly the shape the panel
//! already speaks. See `docs/22-sync-design.md` for why that matters.
//!
//! ## Unknown keys are data, not noise
//!
//! Every struct here is `#[serde(default)]` and denies nothing. An unrecognised field is captured
//! in `extra` and written back out unchanged. This is the difference between "downgrade is safe"
//! and "downgrade silently corrupts the operator's configuration".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::rental::{HuggingFaceToken, RentalAccount};

use crate::dialect::{InputModality, ReasoningLevel};
use crate::error::{Error, Result};
use crate::model::{Alias, ClientKey, Combo, KeyLimit, Provider};
use crate::quota::probe::{validate_probe_paths, QuotaProbeConfig};
use crate::{
    CONFIG_FORMAT_VERSION, DEFAULT_CONTROL_HOST, DEFAULT_CONTROL_PORT, DEFAULT_RELAY_HOST,
    DEFAULT_RELAY_PORT,
};

/// Serde default for the handful of booleans that mean "on unless switched off".
fn default_true() -> bool {
    true
}

/// Whether a host names the loopback interface.
///
/// Accepts the spellings a person might write plus the `localhost` name, and parses before
/// comparing so that `[::1]`, `::1` and `127.0.0.1` are all handled by the IP parser rather than by
/// string matching, which would get IPv6 wrong.
pub fn is_loopback(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match trimmed.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// Whether binding `host` exposes the listener beyond this machine.
///
/// `0.0.0.0` and `::` are not loopback, so they need no special case: a wildcard bind is the most
/// exposed choice there is, not an exemption from the rule.
pub fn is_remote_exposed(host: &str) -> bool {
    !is_loopback(host)
}

/// How the relay treats an upstream rate limit (HTTP 429).
///
/// By default a transient throttle is **absorbed**: the relay waits out the recovery (up to
/// `max_wait_ms`) and retries the same provider, so an upstream 429 never surfaces to the
/// client, never fails over to another combo step, and never spends a sibling account on a
/// limit the whole provider shares. Set `enabled: false` to surface the upstream 429 right
/// away instead.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RateLimitRetryConfig {
    /// Whether upstream 429s are absorbed by waiting and retrying.
    pub enabled: bool,
    /// Total budget, in milliseconds, to keep waiting and retrying before the 429 surfaces.
    pub max_wait_ms: u64,
    /// The ceiling, in milliseconds, for a *stated* recovery (`Retry-After`). When the provider
    /// names a recovery, it is honored up to this cap even if it exceeds `max_wait_ms` — a
    /// provider saying "retry after 35s" is telling the truth, and surfacing the 429 the moment
    /// it exceeds a short default budget would defeat silent handling.
    pub max_stated_wait_ms: u64,
    /// How long, in milliseconds, to sleep between retries while waiting.
    pub poll_interval_ms: u64,
    /// A hard ceiling on how long one request may stay parked on a persistent 429, in
    /// milliseconds — including the "keep holding silently" cycles that would otherwise wait
    /// forever. When the ceiling is reached the hold ends and the step is reported as failed,
    /// so a dead-throttled provider fails over to the next combo step (or returns an error to
    /// the client) instead of hanging the request indefinitely.
    pub max_total_hold_ms: u64,
}

impl Default for RateLimitRetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_wait_ms: 10_000,
            max_stated_wait_ms: 120_000,
            poll_interval_ms: 2_000,
            max_total_hold_ms: 120_000,
        }
    }
}

/// The whole authored configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Schema version of *this file*, independent of the snapshot format version.
    ///
    /// A newer file is loaded on a best-effort basis and never downgraded in place; a file whose
    /// version is far ahead of what this binary understands is loaded read-only.
    pub format_version: u32,

    /// Where the data plane listens.
    pub relay: Listener,

    /// Where the control plane and its panel listen.
    pub control: ControlListener,

    /// Upstream providers, in operator-chosen order.
    pub providers: Vec<Provider>,

    /// Combos, in operator-chosen order.
    pub combos: Vec<Combo>,

    /// Model name rewrites applied before routing.
    pub aliases: Vec<Alias>,

    /// Callers' keys, and what each is permitted to reach.
    pub client_keys: Vec<ClientKey>,

    /// Quota-tracking behaviour.
    pub quota: QuotaConfig,

    /// How a dead rental parks its whole platform before anything may try it again.
    pub rental_cooldown: RentalCooldownConfig,

    /// The candidate endpoints to try when no quota reader knows where a provider publishes one.
    ///
    /// A sibling of [`Self::quota`] rather than part of it: [`QuotaConfig`] says *whether* and how
    /// often to read a quota, and this says *where to look* when the account declares no
    /// `quotaEndpoint` and no reader was written for the provider. See
    /// [`crate::quota::probe`] for the rules the walk keeps — the paths are relative, the walk stays
    /// on the account's own host, and it stops at the first candidate that answers.
    ///
    /// Written as `quotaProbe` in the file, the same spelling an account uses to override it, and
    /// read from `quota_probe` too so it matches the rest of this file's snake_case keys.
    #[serde(rename = "quotaProbe", alias = "quota_probe")]
    pub quota_probe: QuotaProbeConfig,

    /// Silent rate-limit handling: whether an upstream 429 is waited out and retried instead of
    /// being surfaced to the client (or failing the combo over to another provider).
    #[serde(rename = "rateLimitRetry", alias = "rate_limit_retry")]
    pub rate_limit_retry: RateLimitRetryConfig,

    /// Debug logging of every admitted request's message payload, with a UTC timestamp.
    ///
    /// Off by default: request bodies can contain private user content, and writing them to the
    /// relay's log is a deliberate privacy decision the operator must make. When enabled, each
    /// routed request is logged with its timestamp, client dialect, method, route, resolved
    /// model, and the request body (truncated to [`crate::config::DEBUG_LOG_BODY_MAX`] bytes).
    #[serde(rename = "debugLogMessages", alias = "debug_log_messages")]
    pub debug_log_messages: bool,

    /// Latency-tuning knobs, all with defaults that are right for a laptop.
    pub latency: LatencyConfig,

    /// Reasoning-level and multimodal routing defaults.
    pub routing: RoutingConfig,

    /// Upstream proxies, in operator-chosen order.
    pub proxies: Vec<ProxyConfig>,

    /// People whose accounts egress through their own machine, by account tag.
    ///
    /// Empty is the normal case for a single-operator install: every account then egresses the way
    /// its provider does. See [`PersonConfig`].
    pub people: Vec<PersonConfig>,

    /// How to choose among the eligible proxies.
    pub proxy_strategy: ProxyStrategy,

    /// Whether the relay answers requests that carry no client key at all.
    ///
    /// Defaults to **false**. Without it a relay with no keys refuses to start on a non-loopback
    /// address (see [`Config::validate`]), which is the safe default: an open relay spends the
    /// operator's money for anyone who finds the port.
    pub no_key_required: bool,

    /// Whether [`Self::no_key_required`] may be on while the relay binds a non-loopback address.
    ///
    /// Also defaults to false, and exists so that exposing a keyless relay is a second, separate,
    /// deliberate act rather than a side effect of flipping one switch.
    pub allow_remote_without_key: bool,

    /// Whether the relay auto-starts a down GPU rental instead of parking it.
    ///
    /// Defaults to **false**. When on, a [`crate::dialect::Dialect::ModalVllm`] step whose dial
    /// meets a down signal — a refused connection, or a 502/503 off the endpoint — triggers a
    /// `modal deploy` of the bundle the conductor staged for the account, and the request is
    /// held, re-dialled on a growing backoff, until the provider's cold-start budget elapses.
    /// The deploy is idempotent: one that lands on a running app costs nothing, and the billable
    /// boot happens only while the container is actually down. The feature needs three things the
    /// relay already owns — the staged bundle under `gpu-deploys/` in the configuration
    /// directory, the `modal` CLI on PATH, and the account's credential in the vault — and when
    /// any of them is missing the relay falls back to today's behaviour: the request is parked
    /// and failed over exactly as before. See `docs/25-gpu-rentals.md`.
    #[serde(default)]
    pub auto_start_rentals: bool,

    /// Cross-instance sync groundwork; inert unless enabled.
    pub sync: SyncConfig,

    /// Opt-out automatic release update checks and panel Update button.
    #[serde(default)]
    pub updates: UpdatesConfig,

    /// GPU-rental platform accounts, in operator-chosen order.
    ///
    /// Each entry pairs a platform credential with the plan the operator says it is on. Nothing
    /// here is inferred: an account whose plan was never recorded reads as [`RentalPlan::Unknown`],
    /// and [`crate::gpu::catalog`] carries the per-GPU free-plan facts separately, because the two
    /// questions ("what does this account cost?" and "is this card free on that platform?") have
    /// different answers and must not be collapsed into one flag.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rental_accounts: Vec<RentalAccount>,

    /// HuggingFace tokens, in operator-chosen order.
    ///
    /// Deliberately **not** nested inside [`Self::rental_accounts`]. A token authenticates a
    /// repository fetch, not a rental: one token commonly serves deployments on several accounts,
    /// and an account may host a public model that needs none. Keeping the two collections apart
    /// is what makes a deployment name the token it uses
    /// ([`crate::rental::RentalDeployment::hf_token`]) instead of inheriting one from its biller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub huggingface_tokens: Vec<HuggingFaceToken>,

    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A host and port pair.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Listener {
    /// Interface to bind. Loopback by default: this process holds credentials and must not be
    /// exposed accidentally.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Whether to start one listener per CPU with `SO_REUSEPORT`.
    ///
    /// **Not read yet.** The relay binds one socket regardless of this value and sets
    /// `SO_REUSEPORT` on it unconditionally (see `bind_reuseport` in
    /// `manarouter-relay/src/server.rs`), so today the flag documents the intended design only.
    /// It is kept so an existing file keeps loading; flipping it changes nothing.
    pub reuse_port: bool,
    /// TCP backlog.
    ///
    /// **Not applied yet** — the socket uses the operating system's default backlog.
    pub backlog: u32,
    /// Optional TLS termination: when `cert` and `key` PEM paths are present, this listener serves
    /// HTTPS instead of HTTP. The obvious source of a trusted pair on a tailnet is `tailscale cert`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsFiles>,
}

impl Default for Listener {
    fn default() -> Self {
        Self {
            host: DEFAULT_RELAY_HOST.to_string(),
            port: DEFAULT_RELAY_PORT,
            reuse_port: true,
            backlog: 1024,
            tls: None,
        }
    }
}

/// Certificate and private-key PEM paths for a listener's TLS termination.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TlsFiles {
    /// Path to the PEM certificate (chain).
    pub cert: String,
    /// Path to the PEM private key (PKCS#8).
    pub key: String,
}

/// The control plane's listener, plus its panel protection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ControlListener {
    /// Interface to bind.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Whether the panel may be reached from outside loopback without a password.
    ///
    /// Defaults to `false`. A panel that can mint credentials and spend an operator's quota must
    /// never be open by accident; the reference projects both shipped a literal default password,
    /// which this setting exists to make unnecessary.
    pub allow_remote_without_password: bool,
    /// Argon2id hash of the panel password, if one is set. Never the password itself.
    pub password_hash: Option<String>,
    /// Require the panel password for `mr` CLI commands when a panel password is set.
    ///
    /// Defaults to `true`. If no panel password is set, CLI access bypasses the check automatically.
    #[serde(default = "default_true")]
    pub require_password_for_cli: bool,
    /// Optional TLS termination: when `cert` and `key` PEM paths are present, the panel and its
    /// API serve HTTPS instead of HTTP. The obvious source of a trusted pair on a tailnet is
    /// `tailscale cert`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsFiles>,
}

impl Default for ControlListener {
    fn default() -> Self {
        Self {
            host: DEFAULT_CONTROL_HOST.to_string(),
            port: DEFAULT_CONTROL_PORT,
            allow_remote_without_password: false,
            password_hash: None,
            require_password_for_cli: true,
            tls: None,
        }
    }
}

/// How a dead rental is treated before its platform may be tried again.
///
/// A rented GPU that dies is not a throttled API key: redeploying immediately is what turns one
/// dead kernel into a rapid-fire loop of submissions, and on Kaggle in particular a burst of
/// doomed submissions is exactly the pattern its abuse filters exist to catch. This is the rule
/// that a dead machine buys its *whole platform* a quiet period, not merely the account it
/// happened to run on — one account's death is evidence about the platform's capacity right now,
/// not about that account alone.
///
/// The wait is randomised inside `[min_secs, max_secs]` so a platform that did cool off does not
/// receive every parked request at the same instant when it comes back.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RentalCooldownConfig {
    /// Whether a dead rental parks its platform at all. Off restores immediate retry.
    pub enabled: bool,
    /// The shortest quiet period a dead rental buys, in seconds.
    pub min_secs: u64,
    /// The longest quiet period a dead rental buys, in seconds.
    pub max_secs: u64,
    /// What a request that arrives during the quiet period does.
    ///
    /// `hold` keeps the client waiting on the chance the platform comes back inside its budget;
    /// `reject` answers immediately with a 503, which is the honest answer when the operator knows
    /// the platform will not return before the client's own timeout.
    pub while_cooling: RentalCoolingAction,
}

/// What to do with a request for a platform inside its post-death quiet period.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RentalCoolingAction {
    /// Hold the request, re-dialling until the platform returns or the budget runs out.
    #[default]
    Hold,
    /// Refuse at once with a 503 naming the platform and when it is expected back.
    Reject,
}

impl Default for RentalCooldownConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            // Three to four hours: long enough that a dead Kaggle kernel is not immediately
            // followed by another doomed submission, short enough that a weekly 30 h GPU quota is
            // not spent sitting out a single failure.
            min_secs: 3 * 60 * 60,
            max_secs: 4 * 60 * 60,
            while_cooling: RentalCoolingAction::Hold,
        }
    }
}

impl RentalCooldownConfig {
    /// A quiet period somewhere in the configured range.
    ///
    /// Randomised on purpose: several parked requests that all resume on the same second would
    /// arrive as a burst, which is the shape this whole mechanism exists to avoid. A range that is
    /// inverted or empty still yields a usable number rather than panicking — a hand-edited config
    /// should degrade to `min_secs`, not take the process down.
    pub fn sample_secs(&self, roll: f64) -> u64 {
        let (low, high) = if self.min_secs <= self.max_secs {
            (self.min_secs, self.max_secs)
        } else {
            (self.max_secs, self.min_secs)
        };
        if high == low {
            return low;
        }
        let span = high - low;
        // `roll` is expected in [0, 1); anything else is clamped rather than trusted.
        let clamped = if roll.is_finite() {
            roll.clamp(0.0, 1.0)
        } else {
            0.0
        };
        low + ((span as f64) * clamped) as u64
    }
}

/// Quota-tracking behaviour.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct QuotaConfig {
    /// Whether to record usage at all.
    pub enabled: bool,
    /// Whether observed provider limits override the operator's declared windows.
    ///
    /// True by default: a live `429` with a `retry-after` is better evidence than a guess, and a
    /// provider that has told us we are out must be believed.
    pub live_signals_win: bool,
    /// Default cooldown after a `429` when the provider gave no reset hint.
    pub default_cooldown_secs: u64,
    /// How long an account stays out after an auth failure.
    pub auth_failure_cooldown_secs: u64,
    /// How many consecutive failures mark an account dead until a success is observed.
    pub failures_before_dead: u32,
    /// How the panel draws a remaining allowance.
    pub display: QuotaDisplayConfig,
    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            live_signals_win: true,
            default_cooldown_secs: 60,
            auth_failure_cooldown_secs: 900,
            failures_before_dead: 3,
            display: QuotaDisplayConfig::default(),
            extra: Map::new(),
        }
    }
}

/// How the panel renders a remaining allowance.
///
/// Chunks are the default because they are the honest rendering for the case that matters: a
/// provider that reports only a percentage, or only a remaining/total pair with a coarse
/// resolution, still reads correctly as a partly filled bar, whereas a percentage invites a
/// precision the upstream does not have.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QuotaDisplayConfig {
    /// Chunks or percentages.
    pub mode: QuotaDisplayMode,
    /// How many chunks a full allowance is drawn as. One global count, not per provider.
    pub chunks: u32,
    /// Whether opening the Quota view refreshes every account.
    ///
    /// **False** by default: a refresh reaches the providers, costs one request per account and can
    /// trip their rate limits, so a panel that did it on every page load would spend the operator's
    /// allowance on their own curiosity. With this off the view renders the cached snapshot and says
    /// how old it is until someone presses refresh.
    pub reset_on_load: bool,
    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for QuotaDisplayConfig {
    fn default() -> Self {
        Self {
            mode: QuotaDisplayMode::default(),
            chunks: DEFAULT_QUOTA_CHUNKS,
            reset_on_load: false,
            extra: Map::new(),
        }
    }
}

/// The two allowed renderings. A closed set, so an unknown value in the file is an error rather
/// than a silently ignored setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuotaDisplayMode {
    /// A bar of `chunks` cells: filled pink is what remains, light gray is what is used.
    #[default]
    Chunks,
    /// A single percentage.
    Percentage,
}

/// The default number of cells in a chunk bar.
///
/// Twenty divides evenly by four and by five, so the common fractional allowances (25%, 50%, 75%,
/// 20%, 40%, 60%, 80%) land on whole cells and the bar does not appear to stutter.
pub const DEFAULT_QUOTA_CHUNKS: u32 = 20;

/// The most cells a chunk bar may be drawn with.
///
/// A cap exists because the value comes from a config file and is multiplied into a DOM node count:
/// an operator typo of `100000` should be a validation message, not a frozen browser tab.
pub const MAX_QUOTA_CHUNKS: u32 = 200;

/// Reasoning and multimodal defaults applied while routing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RoutingConfig {
    /// The level a model is asked at when neither the model nor the request names one.
    ///
    /// `high` by default. The design deliberately has no "unset" for this: *some* level must be
    /// chosen for a model that advertises reasoning, and making the operator name it on every model
    /// would be worse than one documented default they can override in two places (here, and per
    /// model via `ModelEntry::default_reasoning_level`).
    pub default_reasoning_level: ReasoningLevel,
    /// Where to send an input type the chosen model cannot accept.
    pub defaults: RoutingDefaults,
    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            default_reasoning_level: ReasoningLevel::High,
            defaults: RoutingDefaults::default(),
            extra: Map::new(),
        }
    }
}

/// One fallback model per input type, each a `provider/model` name (or a combo).
///
/// `text` is deliberately absent: every routable model accepts text, so a text default could never
/// be used and offering one would only invite a misconfiguration that silently never fires.
///
/// A request carrying several unsupported types is satisfied only if a *single* target model
/// accepts all of them; otherwise the relay reports the error naming the defaults, because
/// splitting one request across two upstream models is not something a chat completion can express.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RoutingDefaults {
    /// Fallback model for image input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Fallback model for audio input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    /// Fallback model for video input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
    /// Fallback model for PDF input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf: Option<String>,
    /// Fallback model for any other attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl RoutingDefaults {
    /// The default model for `modality`, or `None` when the operator has not configured one.
    ///
    /// Text always answers `None` — see the type's own documentation for why.
    pub fn for_modality(&self, modality: InputModality) -> Option<&str> {
        match modality {
            InputModality::Text => None,
            InputModality::Image => self.image.as_deref(),
            InputModality::Audio => self.audio.as_deref(),
            InputModality::Video => self.video.as_deref(),
            InputModality::Pdf => self.pdf.as_deref(),
            InputModality::File => self.file.as_deref(),
        }
    }

    /// Every default the operator has actually set, in modality order.
    ///
    /// Used by validation and by the panel so both see the same list, in the same order, without
    /// either having to know which five fields exist.
    pub fn configured(&self) -> Vec<(InputModality, &str)> {
        [
            (InputModality::Image, self.image.as_deref()),
            (InputModality::Audio, self.audio.as_deref()),
            (InputModality::Video, self.video.as_deref()),
            (InputModality::Pdf, self.pdf.as_deref()),
            (InputModality::File, self.file.as_deref()),
        ]
        .into_iter()
        .filter_map(|(modality, model)| model.map(|model| (modality, model)))
        .collect()
    }
}

/// One upstream proxy the operator has configured.
///
/// The password is **never** in this struct: like an account credential it is a
/// [`Self::secret_ref`] into the encrypted vault, so a config file that is copied, pasted into an
/// issue or committed by accident leaks a hostname rather than a credential.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProxyConfig {
    /// Stable id, referenced by `Provider::proxy` and `Account::proxy`.
    pub id: String,
    /// Human label for the panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The endpoint, including its scheme: `http://`, `https://`, `socks4://`, `socks5://` or
    /// `socks5h://` (SOCKS5 with hostname resolution performed by the proxy).
    pub url: String,
    /// Username, when the proxy authenticates. Not a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Reference into the secret vault for the password, when the proxy authenticates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    /// Whether the proxy may be chosen. A disabled proxy stays configured but is never dialled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Lower sorts first under the `priority` strategy. Ties fall through to the next strategy
    /// input, so equal priorities do not make selection order depend on map iteration.
    #[serde(default)]
    pub priority: i32,
    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ProxyConfig {
    /// The URL schemes the relay can actually dial.
    pub const SUPPORTED_SCHEMES: [&'static str; 5] =
        ["http", "https", "socks4", "socks5", "socks5h"];

    /// This proxy's scheme, lowercased, or `None` when the URL carries no `scheme://`.
    pub fn scheme(&self) -> Option<String> {
        let (scheme, rest) = self.url.split_once("://")?;
        if scheme.is_empty() || rest.is_empty() {
            return None;
        }
        Some(scheme.to_ascii_lowercase())
    }

    /// The `host:port` this proxy dials, with no scheme, userinfo or path.
    pub fn authority(&self) -> Option<&str> {
        let (_, rest) = self.url.split_once("://")?;
        let rest = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let rest = match rest.rsplit_once('@') {
            Some((_, host)) => host,
            None => rest,
        };
        if rest.is_empty() {
            None
        } else {
            Some(rest)
        }
    }

    /// Whether the endpoint is one the relay can dial at all.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        match self.scheme() {
            None => problems.push(format!(
                "proxy {}: `url` must include a scheme (one of {})",
                self.id,
                Self::SUPPORTED_SCHEMES.join(", ")
            )),
            Some(scheme) => {
                if !Self::SUPPORTED_SCHEMES.contains(&scheme.as_str()) {
                    problems.push(format!(
                        "proxy {}: unsupported scheme `{scheme}` (expected one of {})",
                        self.id,
                        Self::SUPPORTED_SCHEMES.join(", ")
                    ));
                }
                match self.authority() {
                    None => problems.push(format!("proxy {}: `url` names no host", self.id)),
                    Some(authority) if !authority.contains(':') => problems.push(format!(
                        "proxy {}: `{authority}` must include a port",
                        self.id
                    )),
                    Some(_) => {}
                }
            }
        }
        problems
    }
}

/// One person whose accounts egress through their own machine.
///
/// This is the join between two things the operator already writes down separately: an account
/// carries [`crate::Account::tags`], and a proxy carries an endpoint. A person says "the accounts
/// tagged `alice` leave through the proxy `alice-laptop`", and from then on tagging an account is
/// all it takes to route it through her machine.
///
/// The proxy is normally a Tailscale peer's SOCKS5 listener — `socks5h://100.64.0.7:1080`, with
/// the `h` so the *peer* resolves the provider's hostname and the request leaves from her network
/// rather than from this one. A full `tailscale up --exit-node` is machine-wide and cannot be
/// per-account, which is exactly why the per-account proxy is the mechanism here.
///
/// A named local account profile shared by provider credentials and client keys.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersonConfig {
    /// Stable profile ID. The wire name is retained for existing configurations.
    pub tag: String,
    /// Exact identity or label matches, ignoring case and surrounding whitespace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Optional default egress proxy for the profile.
    #[serde(default)]
    pub proxy: String,
    /// Human label for the panel, when the tag is not the name to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl PersonConfig {
    /// A person with no label beyond their tag.
    pub fn new(tag: impl Into<String>, proxy: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            aliases: Vec::new(),
            proxy: proxy.into(),
            label: None,
            extra: Map::new(),
        }
    }

    /// The name to show a person: the label when there is one, the tag otherwise.
    pub fn display(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.tag)
    }
}

/// How to choose among the eligible proxies.
///
/// The same vocabulary the account [`crate::dialect::KeyStrategy`] uses, on purpose: an operator
/// who has learned "least-used" for accounts should not have to learn a second word for proxies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyStrategy {
    /// Lowest `priority` first; ties broken by declaration order.
    #[default]
    Priority,
    /// The proxy carrying the fewest in-flight requests.
    LeastUsed,
    /// Uniformly at random.
    Random,
    /// Cycled in declaration order.
    RoundRobin,
}

/// Latency tuning.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LatencyConfig {
    /// Open a connection during startup and keep it warm per backend.
    pub prewarm: bool,
    /// How long an idle pooled connection is kept before being closed.
    pub pool_idle_secs: u64,
    /// Maximum pooled connections per backend authority.
    pub pool_max_idle_per_host: usize,
    /// Disable Nagle's algorithm on upstream and downstream sockets.
    pub tcp_nodelay: bool,
    /// Default number of participants in a hedge when a combo does not say.
    pub hedge_width: usize,
    /// Default latency window in milliseconds.
    pub hedge_window_ms: u64,
    /// Default cap on the extra upstream calls a hedge may spend per request.
    pub hedge_max_requests: usize,
    /// How long a relay may keep serving a snapshot the conductor has replaced.
    pub snapshot_swap_budget_ms: u64,
    /// Whether to ask upstreams for HTTP/2 when they advertise it.
    pub upstream_http2: bool,
    /// Fields this binary does not know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for LatencyConfig {
    fn default() -> Self {
        Self {
            prewarm: true,
            pool_idle_secs: 90,
            pool_max_idle_per_host: 4,
            tcp_nodelay: true,
            // Three participants is the default because two give no tie-breaking value beyond a
            // single fallback, and beyond three the marginal latency win stops paying for the extra
            // spend. Operators who want differently say so per combo.
            hedge_width: 3,
            hedge_window_ms: 400,
            hedge_max_requests: 4,
            snapshot_swap_budget_ms: 50,
            upstream_http2: true,
            extra: Map::new(),
        }
    }
}

/// Cross-instance sync groundwork.
///
/// Inert by default. It exists now so that the identifiers, tombstones and oplog a future sync
/// feature needs are already present in every row and no migration will be required to turn it on.
/// A peer node participating in P2P config & credential sync.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PeerEntry {
    /// Stable instance UUID of the peer.
    pub id: String,
    /// Human-readable peer label (usually the hostname).
    pub name: String,
    /// Base URL of the peer's conductor (e.g. `http://100.88.142.8:20901`).
    pub url: String,
    /// Lead-election priority (lower wins; ties break on `id`).
    pub priority: u32,
    /// Last successful heartbeat or sync epoch milliseconds.
    pub last_seen_at: Option<i64>,
    /// Reported Manarouter binary version on this peer.
    pub version: Option<String>,
    /// Last reported config revision on this peer.
    pub config_rev: u64,
}

impl Default for PeerEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            url: String::new(),
            priority: 100,
            last_seen_at: None,
            version: None,
            config_rev: 0,
        }
    }
}

/// Role this instance currently holds in the P2P sync network.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PeerRole {
    Lead,
    #[default]
    Member,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SyncConfig {
    /// A stable identity for this instance, generated on first run.
    pub instance_id: Option<String>,
    /// Whether to write changes to the oplog.
    pub record_oplog: bool,
    /// Whether to exchange changes with peers.
    pub enabled: bool,
    /// Legacy peer list (`host:port`). Kept for compatibility.
    pub peers: Vec<String>,
    /// Free-form label, useful when two machines are both `localhost`.
    pub label: Option<String>,
    /// Reachable URL of this instance's conductor for other peers (e.g. Tailscale IP).
    pub advertise_url: Option<String>,
    /// Current cluster role (`lead` or `member`).
    pub role: PeerRole,
    /// Instance ID of the current lead peer.
    pub lead_peer_id: Option<String>,
    /// Conductor URL of the current lead peer.
    pub lead_url: Option<String>,
    /// Monotonically increasing election epoch; higher epoch supersedes older leads.
    pub lead_epoch: u64,
    /// Monotonically increasing synced configuration revision.
    pub config_rev: u64,
    /// How often members sync with the lead, in seconds.
    pub sync_interval_secs: u64,
    /// How long the lead may be unreachable before failover elects a new lead, in seconds.
    pub failover_timeout_secs: u64,
    /// Known members in the sync network.
    pub members: Vec<PeerEntry>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            instance_id: None,
            record_oplog: true,
            enabled: false,
            peers: Vec::new(),
            label: None,
            advertise_url: None,
            role: PeerRole::Member,
            lead_peer_id: None,
            lead_url: None,
            lead_epoch: 0,
            config_rev: 0,
            sync_interval_secs: 30,
            failover_timeout_secs: 90,
            members: Vec::new(),
        }
    }
}

/// Opt-out release update checking and one-click panel installation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpdatesConfig {
    /// When `true`, check GitHub Releases automatically and show the Update button in the panel.
    pub enabled: bool,
    /// GitHub repository in `owner/name` format.
    pub repo: String,
    /// Background release-check interval, in seconds.
    pub check_interval_secs: u64,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            repo: "RobertoTornel/Manarouter".to_owned(),
            check_interval_secs: 3600,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            format_version: CONFIG_FORMAT_VERSION,
            relay: Listener::default(),
            control: ControlListener::default(),
            providers: Vec::new(),
            combos: Vec::new(),
            aliases: Vec::new(),
            client_keys: Vec::new(),
            quota: QuotaConfig::default(),
            rental_cooldown: RentalCooldownConfig::default(),
            quota_probe: QuotaProbeConfig::default(),
            rate_limit_retry: RateLimitRetryConfig::default(),
            debug_log_messages: false,
            latency: LatencyConfig::default(),
            routing: RoutingConfig::default(),
            proxies: Vec::new(),
            people: Vec::new(),
            proxy_strategy: ProxyStrategy::default(),
            no_key_required: false,
            allow_remote_without_key: false,
            auto_start_rentals: false,
            sync: SyncConfig::default(),
            updates: UpdatesConfig::default(),
            rental_accounts: Vec::new(),
            huggingface_tokens: Vec::new(),
            extra: Map::new(),
        }
    }
}

/// The conventional configuration directory.
///
/// Honours `MANAROUTER_CONFIG_DIR` first, so a test or a second instance can be pointed somewhere
/// else without touching the user's real configuration.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MANAROUTER_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("manarouter");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".config").join("manarouter");
    }
    PathBuf::from(".manarouter")
}

/// The conventional configuration file path.
pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// The conventional state directory, for the database and the compiled snapshot.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MANAROUTER_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("manarouter");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("manarouter");
    }
    PathBuf::from(".manarouter")
}

/// The conventional path of the compiled routing snapshot.
pub fn snapshot_path() -> PathBuf {
    state_dir().join("routes.snapshot")
}

/// The conventional path of the state database.
pub fn database_path() -> PathBuf {
    state_dir().join("state.sqlite")
}

/// How far ahead of this binary a file's `format_version` may be before it is treated as read-only.
///
/// One version of slack lets a newer instance add fields that an older binary preserves and writes
/// back. Beyond that, the file may express intent the older binary cannot honour, so it is loaded
/// but never saved.
pub const MAX_KNOWN_FORMAT_VERSION: u32 = CONFIG_FORMAT_VERSION + 1;

/// Dialect spellings that predate a rename, paired with the canonical spelling each maps to.
///
/// Listed in one place, and consulted only by [`migrate_document`], so that the migration is the
/// single spot in the codebase where old dialect data is understood. [`crate::Dialect::parse`]
/// deliberately rejects every legacy spelling here that it does not also accept.
///
/// `openai` is the deliberate exception: [`Dialect::parse`] accepts it, but the config-file serde
/// spelling is `open-ai` (the `kebab-case` rename), so a file that still carries `openai` fails to
/// load. Rewriting it to `open-ai` keeps the file loadable without changing which upstream shape
/// it selects.
pub const LEGACY_DIALECT_SPELLINGS: &[(&str, &str)] = &[
    ("command-code", "command-code-go"),
    ("commandcode", "command-code-go"),
    ("cmd", "command-code-go"),
    ("openai", "open-ai"),
];

/// File-name suffix given to the copy of a config file taken before it is migrated:
/// `config.json` becomes `config.json.pre-migration.bak`.
///
/// B1 shipped this as `.pre-command-code-go.bak`, naming the one migration that existed. It is
/// named for the *step* rather than for one migration now that a second one (dropping generated
/// aliases) exists, so the filename keeps describing what happened as more are added.
pub const MIGRATION_BACKUP_SUFFIX: &str = ".pre-migration.bak";

/// Run every config-file migration this binary knows about over raw JSON text.
///
/// Returns `Some(rewritten_json)` when at least one migration applied and `None` when the text is
/// already current — in which case the caller parses the original bytes and nothing is written.
///
/// Working on the raw document rather than on a deserialised [`Config`] is deliberate twice over:
/// the pre-rename dialect spelling has no `Dialect` variant left to deserialise into, and a raw
/// rewrite preserves unknown keys, key order and every unrelated byte of the operator's file.
fn migrate_document(text: &str, path: &Path) -> Result<Option<String>> {
    let mut document: Value = serde_json::from_str(text)
        .map_err(|e| Error::Config(format!("{} is not valid config JSON: {e}", path.display())))?;

    // Additive on purpose: a new migration is one more line here, and the write below happens when
    // *any* of them changed something. Every step must be idempotent, because this runs on every
    // load of a file that has not been rewritten yet.
    let dialects = migrate_dialect_spellings(&mut document);
    let auths = migrate_legacy_auth(&mut document);
    let aliases = migrate_generated_aliases(&mut document);
    if dialects.is_empty() && auths.is_empty() && aliases == 0 {
        return Ok(None);
    }
    if !dialects.is_empty() {
        tracing::info!(
            count = dialects.len(),
            "rewrote legacy dialect spellings in the config"
        );
    }
    if !auths.is_empty() {
        tracing::info!(
            count = auths.len(),
            "rewrote legacy auth spellings in the config"
        );
    }
    if aliases > 0 {
        tracing::info!(
            count = aliases,
            "removed generated model aliases; bare model names now resolve only as aliases or combos"
        );
    }

    let mut json = serde_json::to_string_pretty(&document)
        .map_err(|e| Error::Config(format!("cannot serialise migrated config: {e}")))?;
    json.push('\n');
    Ok(Some(json))
}

/// Delete machine-generated model aliases from a raw config document.
///
/// Returns how many were removed. These entries were produced by an earlier version's naming
/// convention, and the whole point of Feature 3 is that a bare model name no longer resolves: an
/// operator's hand-written aliases are left alone, but a generated one would keep quietly
/// resurrecting the behaviour the feature removed. Only `generated: true` is touched — an alias an
/// operator wrote is never removed, even if it looks machine-made.
///
/// Entries that are not objects, or that carry no `generated` key, are left untouched rather than
/// guessed at, so a malformed file is handed to the ordinary deserialiser to complain about.
pub fn migrate_generated_aliases(document: &mut Value) -> usize {
    let Some(aliases) = document.get_mut("aliases").and_then(Value::as_array_mut) else {
        return 0;
    };
    let before = aliases.len();
    // Legacy bare-model generated aliases are scrubbed: they kept a retired naming convention
    // alive. A rental call name (`modal-gpu/…`) is a different, *live* kind of generated alias —
    // the deployment's own address, minted beside its provider — so it is preserved rather than
    // guessed at. Only the legacy shape is dropped; a new rental alias survives, and a
    // `generated: true` name outside the rental prefix is still treated as the retired form.
    aliases.retain(|alias| {
        let generated = matches!(alias.get("generated").and_then(Value::as_bool), Some(true));
        if !generated {
            return true;
        }
        let from = alias.get("from").and_then(Value::as_str).unwrap_or("");
        crate::rental::generated_alias_is_live(from)
    });
    before - aliases.len()
}

/// Rewrite legacy dialect spellings in a raw config document.
///
/// Returns the index of every provider rewritten, in file order, so a caller can report exactly
/// what changed. Matching ignores case because the file is routinely hand-edited; the value
/// written is always the canonical spelling paired with the legacy one. Providers are the
/// only place a dialect is authored, so that is the only array inspected.
pub fn migrate_dialect_spellings(document: &mut Value) -> Vec<usize> {
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut rewritten = Vec::new();
    for (index, provider) in providers.iter_mut().enumerate() {
        let Some(dialect) = provider.get_mut("dialect") else {
            continue;
        };
        let Some(spelling) = dialect.as_str() else {
            continue;
        };
        let canonical = LEGACY_DIALECT_SPELLINGS
            .iter()
            .find_map(|(legacy, canonical)| {
                legacy.eq_ignore_ascii_case(spelling).then_some(*canonical)
            });
        let Some(canonical) = canonical else {
            continue;
        };
        *dialect = Value::String(canonical.to_string());
        rewritten.push(index);
    }
    rewritten
}

/// Rewrite a legacy bare-string `auth` value into the current internally-tagged object form.
///
/// `auth: "bearer"` was the old spelling of the now-default [`AuthKind::Bearer`], which is now
/// written as `{"type": "bearer"}` because [`AuthKind`] is internally tagged
/// ([`crate::dialect::AuthKind`]). Matching ignores case because the file is routinely hand-edited.
/// Providers are the only place auth is authored, so that is the only array inspected.
pub fn migrate_legacy_auth(document: &mut Value) -> Vec<usize> {
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut rewritten = Vec::new();
    for (index, provider) in providers.iter_mut().enumerate() {
        let Some(auth) = provider.get_mut("auth") else {
            continue;
        };
        let Value::String(spelling) = auth else {
            continue;
        };
        let object = match spelling.to_ascii_lowercase().as_str() {
            "bearer" => serde_json::json!({"type": "bearer"}),
            _ => continue,
        };
        *auth = object;
        rewritten.push(index);
    }
    rewritten
}

/// Keep the operator's original bytes beside the file before rewriting it.
///
/// The backup name is chosen so that it never overwrites an existing file: a second migration
/// (say, an old file restored from a backup) gets `.2`, `.3`, … rather than destroying the first
/// backup. Failing here aborts the migration *before* the config is replaced, so a read-only
/// config directory cannot leave the operator with neither the old file nor the new one.
/// The accepted spelling closest to what the operator typed, when one is clearly closest.
///
/// A plain edit distance with a margin: the winner must be strictly nearer than every other
/// candidate, so `antigravityy` suggests `antigravity` while a value that is equidistant between two
/// spellings suggests nothing. Suggesting nothing is the safe outcome — a wrong automatic edit to a
/// configuration file is harder to notice than an error message.
fn closest_variant<'a>(typed: &str, accepted: &[&'a str]) -> Option<&'a str> {
    let scored: Vec<(usize, &str)> = accepted
        .iter()
        .filter(|candidate| !candidate.is_empty())
        .map(|candidate| (edit_distance(typed, candidate), *candidate))
        .collect();
    let mut best: Option<(usize, &str)> = None;
    for (distance, candidate) in scored.iter().copied() {
        match best {
            Some((best_distance, _)) if distance >= best_distance => {}
            _ => best = Some((distance, candidate)),
        }
    }
    let (best_distance, best_candidate) = best?;
    // The margin: a suggestion must be a near-miss, not merely the least-bad of a long list.
    let longest = typed.chars().count().max(best_candidate.chars().count());
    if best_distance * 3 > longest.max(1) {
        return None;
    }
    let second = scored
        .iter()
        .filter(|(_, candidate)| *candidate != best_candidate)
        .map(|(distance, _)| *distance)
        .min()
        .unwrap_or(usize::MAX);
    (second > best_distance).then_some(best_candidate)
}

/// Levenshtein distance, capped at the length of the longer input.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    // One row per character of `b`, plus the empty-prefix column, so `previous[j]` is the
    // distance between the first `i` characters of `a` and the first `j` of `b`.
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

fn backup_before_migration(path: &Path, original: &str) -> Result<()> {
    let mut base = path.as_os_str().to_os_string();
    base.push(MIGRATION_BACKUP_SUFFIX);
    let mut target = PathBuf::from(base);
    let mut attempt = 1u32;
    while target.exists() {
        attempt += 1;
        let mut next = path.as_os_str().to_os_string();
        next.push(MIGRATION_BACKUP_SUFFIX);
        next.push(format!(".{attempt}"));
        target = PathBuf::from(next);
    }
    std::fs::write(&target, original.as_bytes()).map_err(|e| {
        Error::Config(format!(
            "cannot write the pre-migration backup {}: {e}; the config was left unchanged",
            target.display()
        ))
    })
}

/// Write already-serialised config JSON to `path` atomically: sibling temporary file, `fsync`,
/// then rename.
///
/// The file is mode 0644 inside a 0700 directory. That is correct **only** because account secrets
/// are not in it: they live in the vault and appear here as `secret_ref` ids. Provider `headers`
/// *are* in it verbatim, which is documented in `docs/21-security.md` — do not treat this file as
/// secret-free.
///
/// Shared by [`Config::save`] and the load-time migration so there is exactly one write path, and
/// therefore exactly one place where a crash could truncate the config. The caller is responsible
/// for creating the parent directory.
fn write_config_atomically(path: &Path, json: &str) -> Result<()> {
    // The temporary name must be unique per writer. A fixed `config.json.tmp` is shared by the
    // conductor and every `mr` command, so two saves that overlap can interleave on one file:
    // the second truncates what the first is still writing, and the rename then publishes a
    // document with a hole in it. The snapshot writer already names its temp file with the pid.
    // The counter keeps two saves from threads of one process (the conductor serves requests
    // concurrently) from sharing a temporary file as well.
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp_name = format!(
        ".{}.{}.{}.tmp",
        file_name_of(path),
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let tmp = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(temp_name),
        None => PathBuf::from(temp_name),
    };
    let written = (|| -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| Error::Config(format!("cannot write {}: {e}", tmp.display())))?;
        f.write_all(json.as_bytes())
            .map_err(|e| Error::Config(format!("cannot write {}: {e}", tmp.display())))?;
        f.sync_all()
            .map_err(|e| Error::Config(format!("cannot flush {}: {e}", tmp.display())))?;
        // The config references secret ids but never contains secrets, so 0644 is acceptable; the
        // directory is not, because it also holds the vault.
        std::fs::rename(&tmp, path)
            .map_err(|e| Error::Config(format!("cannot replace {}: {e}", path.display())))
    })();
    if written.is_err() {
        // Do not leave a stray temporary file behind on a full disk or a failed rename.
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// The final path component, for building a sibling temporary name.
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.json")
        .to_owned()
}

/// One thing wrong with a configuration file, and what would fix it.
///
/// Produced by [`Config::problems`] from a load failure or from [`Config::validate`], and consumed
/// by the control plane's suggested-fixes endpoint. The split between the human sentence and the
/// machine-applicable change is the whole point: a panel can show the sentence, and offer a button
/// that applies the change without either the operator or this process hand-editing JSON.
///
/// A problem whose `fix` is `None` is reported but not offered as a button: the panel then says so
/// and points at the file, which is the honest answer for anything this build cannot repair safely.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ConfigProblem {
    /// A short, stable identifier for the kind of problem, e.g. `unknown_dialect`.
    pub code: String,
    /// The human-readable sentence, suitable for showing as-is.
    pub detail: String,
    /// The path inside the document the problem is about, when it has one (`providers.3.dialect`).
    pub path: Option<String>,
    /// The replacement value for that path, when a fix can be stated as one.
    ///
    /// `None` means the fix is not a single value: deleting a dangling reference or dropping a
    /// duplicated key is a structural edit the panel performs itself.
    pub value: Option<serde_json::Value>,
    /// What applying the fix will do, in one sentence, shown beside the button.
    pub fix: Option<String>,
    /// The exact quoted literal in the file to replace, when the repair is a text substitution.
    ///
    /// A substitution rather than a re-serialisation on purpose: the operator hand-edits this
    /// file, and rewriting it from the parsed document would reformat every line and discard their
    /// layout. The literal includes its quotes so a name that also appears inside a longer string
    /// cannot be clipped by accident.
    pub find: Option<String>,
}

impl ConfigProblem {
    /// A problem the panel can only report.
    fn report(code: &str, detail: String) -> Self {
        Self {
            code: code.to_owned(),
            detail,
            path: None,
            value: None,
            fix: None,
            find: None,
        }
    }

    /// A problem with a one-value repair at `path`.
    fn repair(
        code: &str,
        detail: String,
        path: String,
        value: serde_json::Value,
        fix: String,
        find: String,
    ) -> Self {
        Self {
            code: code.to_owned(),
            detail,
            path: Some(path),
            value: Some(value),
            fix: Some(fix),
            find: Some(find),
        }
    }
}

impl Config {
    /// Turn a load or validation failure into a list the panel can act on.
    ///
    /// Two sources feed this. A parse failure carries serde's own message, which names a line and a
    /// column but not a setting; [`Self::problems_from_error`] recognises the shapes this project can
    /// actually produce (a bad dialect, a bad auth kind, a wrong type) and maps them onto a path and a
    /// value. A *valid* document that fails [`Self::validate`] yields one problem per complaint, which
    /// is where most real breakage lives: a dangling account reference, an empty provider id.
    ///
    /// Both are advisory in the same way: the caller decides whether to show them, and only a problem
    /// carrying both a `path` and a `value` is offered as a one-click fix.
    /// Apply a suggested fix to the document on disk, as a surgical text substitution.
    ///
    /// Deliberately *not* a parse-and-re-serialise. The config file is hand-edited, and rewriting
    /// it from the parsed document would normalise every line and turn a one-word repair into a
    /// whole-file diff the operator cannot review. Instead the exact quoted literal the problem
    /// named is replaced, once, and the result is parsed before it is written: a substitution that
    /// would produce an invalid document is refused rather than saved.
    ///
    /// The original bytes are kept beside the file first, so even a fix that turns out to be wrong
    /// is one copy away from being undone.
    pub fn apply_fix(path: impl AsRef<Path>, problem: &ConfigProblem) -> Result<Config> {
        let path = path.as_ref();
        let (Some(find), Some(value)) = (problem.find.as_deref(), problem.value.as_ref()) else {
            return Err(Error::Config(
                "this problem has no suggested fix; edit the configuration by hand".to_owned(),
            ));
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display())))?;
        let replacement = match value {
            Value::String(s) => serde_json::to_string(s),
            other => serde_json::to_string(other),
        }
        .map_err(|e| Error::Config(format!("cannot serialise the fix: {e}")))?;

        // Exactly one occurrence, or nothing happens. A literal that appears twice is ambiguous:
        // replacing both could rewrite a setting the operator never complained about, and replacing
        // the first would be a coin flip.
        let occurrences = text.matches(find).count();
        if occurrences != 1 {
            return Err(Error::Config(format!(
                "the text to replace ({find}) appears {occurrences} times in {}; refusing an ambiguous fix",
                path.display()
            )));
        }
        let repaired = text.replacen(find, &replacement, 1);

        // Parse before writing. A fix that produces something the parser rejects must not reach
        // the disk, or the repair would be worse than the fault.
        let parsed = Self::from_json(&repaired, path)?;
        backup_before_migration(path, &text)?;
        write_config_atomically(path, &repaired)?;
        Ok(parsed)
    }

    pub fn problems(&self) -> Vec<ConfigProblem> {
        self.validate()
            .into_iter()
            .map(|detail| ConfigProblem::report("invalid_config", detail))
            .collect()
    }

    /// Recognise the parse failures this build can turn into an actionable fix.
    ///
    /// serde reports an unknown enum variant with the list of accepted values, which is exactly what a
    /// fix needs: the operator typed `antigravityy`, and the message already names `antigravity`. The
    /// value is lifted back out of the message rather than re-derived, so the suggestion is the
    /// setting's own accepted spelling and cannot drift from the parser.
    pub fn problems_from_error(error: &Error) -> Vec<ConfigProblem> {
        let Error::Config(message) = error else {
            return Vec::new();
        };
        let mut out = Vec::new();

        // serde's unknown-variant message: `unknown variant \`x\`, expected one of \`a\`, \`b\``.
        if let Some(rest) = message.split("unknown variant").nth(1) {
            let typed = rest.split('`').nth(1).unwrap_or_default().to_owned();
            if !typed.is_empty() {
                // Splitting on the backticks alternates prose and quoted values, and the first
                // quoted value is the rejected one. The accepted spellings are therefore every
                // second entry from index 3 on: the parser's own list, in the parser's own order,
                // so a suggestion cannot name a spelling the parser would itself reject.
                let accepted: Vec<&str> = rest
                    .split('`')
                    .skip(3)
                    .step_by(2)
                    .map(str::trim)
                    .filter(|v| !v.is_empty() && !v.starts_with("at line"))
                    .collect();
                let detail = if accepted.is_empty() {
                    format!(
                        "the configuration names {typed:?}, which this build does not recognise"
                    )
                } else {
                    format!(
                        "the configuration names {typed:?}, which this build does not recognise; it accepts {}",
                        accepted.join(", ")
                    )
                };
                // A suggestion only when exactly one value is close enough to be unambiguous. Two
                // equally-close spellings would be a guess, and a wrong guess in a config file is
                // worse than no button.
                let suggestion = closest_variant(&typed, &accepted);
                out.push(match suggestion {
                    Some(value) if !value.is_empty() => ConfigProblem::repair(
                        "unknown_variant",
                        detail,
                        String::new(),
                        serde_json::Value::String(value.to_owned()),
                        format!("replace {typed:?} with {value:?}"),
                        format!("{typed:?}"),
                    ),
                    _ => ConfigProblem::report("unknown_variant", detail),
                });
            }
        }

        if out.is_empty() {
            out.push(ConfigProblem::report("unreadable_config", message.clone()));
        }
        out
    }
    /// Load from the conventional location, or return defaults if it does not exist.
    pub fn load_default() -> Result<Self> {
        Self::load(config_path())
    }

    /// Load from a path.
    ///
    /// A missing file is not an error: it yields defaults, which is what makes a first run work
    /// without a setup step.
    ///
    /// ## One-time migrations
    ///
    /// A file written before the `command-code` → `command-code-go` dialect rename is rewritten
    /// here, with its original bytes kept as a sibling backup, and then loaded. This is the only
    /// place the old spelling is understood: [`crate::Dialect::parse`] rejects it outright, so a
    /// stale file that somehow reaches the parser fails loudly rather than silently selecting an
    /// upstream. The migration runs in memory even when the file must not be saved (a much newer
    /// `format_version`), so a downgrade still starts.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(Error::Config(format!(
                    "cannot read {}: {e}",
                    path.display()
                )));
            }
        };
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let Some(migrated) = migrate_document(&text, path)? else {
            return Self::from_json(&text, path);
        };
        let config = Self::from_json(&migrated, path)?;
        if config.is_writable() {
            // Backup first: if either write fails, the operator still has the original on disk
            // rather than a half-migrated config with nothing to fall back to.
            backup_before_migration(path, &text)?;
            write_config_atomically(path, &migrated)?;
        }
        Ok(config)
    }

    /// Parse from JSON text, reporting the path in any error message.
    pub fn from_json(text: &str, path: &Path) -> Result<Self> {
        serde_json::from_str(text)
            .map_err(|e| Error::Config(format!("{} is not valid config JSON: {e}", path.display())))
    }

    /// Serialise to pretty JSON with a trailing newline.
    ///
    /// Pretty rather than compact on purpose: the file is routinely read and hand-edited by an
    /// operator debugging a routing decision, and a single 200 KB line makes that impossible.
    pub fn to_json(&self) -> Result<String> {
        let mut s = serde_json::to_string_pretty(self)
            .map_err(|e| Error::Config(format!("cannot serialise config: {e}")))?;
        s.push('\n');
        Ok(s)
    }

    /// Save atomically: write a sibling temporary file, `fsync`, then rename.
    ///
    /// A crash mid-save must never leave a truncated config behind, because a truncated config
    /// means the next start has no providers. Rename within a directory is atomic on every platform
    /// this targets.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        // Enforce the promise the loader makes. A configuration written by a newer binary is
        // loaded read-only; without this check an older binary would happily rewrite it and drop
        // or reinterpret whatever it did not understand — the exact failure the version field
        // exists to prevent. The load-time migration path never reaches here with a newer file,
        // because it takes the same decision before rewriting.
        if !self.is_writable() {
            return Err(Error::Config(format!(
                "refusing to save: this configuration is format_version {}, newer than this \
                 binary understands ({}). Upgrade manarouter, or copy the file aside to start \
                 from a fresh configuration",
                self.format_version, MAX_KNOWN_FORMAT_VERSION
            )));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::Config(format!("cannot create {}: {e}", parent.display())))?;
            restrict_directory(parent)?;
        }
        let json = self.to_json()?;
        write_config_atomically(path, &json)
    }

    /// The problems that must stop a process from starting, excluding advisories.
    ///
    /// The relay starts on this rather than on [`Config::validate`], so that a configuration the
    /// panel and the CLI are happy to write is also a configuration the gateway will boot.
    pub fn validate_fatal(&self) -> Vec<String> {
        self.validate()
            .into_iter()
            .filter(|problem| !is_advisory(problem))
            .collect()
    }

    /// Save to the conventional location.
    pub fn save_default(&self) -> Result<()> {
        self.save(config_path())
    }

    /// Whether this file may be written back.
    pub fn is_writable(&self) -> bool {
        self.format_version <= MAX_KNOWN_FORMAT_VERSION
    }

    /// Collect everything wrong with this configuration.
    ///
    /// Returns *all* problems rather than the first, because an operator fixing a config by hand
    /// benefits enormously from seeing the whole list at once. An empty result means valid.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();

        if self.format_version > MAX_KNOWN_FORMAT_VERSION {
            problems.push(format!(
                "config format_version {} is newer than this binary understands ({}); \
                 it will be loaded but never saved",
                self.format_version, MAX_KNOWN_FORMAT_VERSION
            ));
        }

        if self.relay.port == self.control.port && self.relay.host == self.control.host {
            problems.push(format!(
                "relay and control plane both want {}:{}, which cannot both bind",
                self.relay.host, self.relay.port
            ));
        }

        // Duplicate ids would make a reference ambiguous, which is worse than a missing reference
        // because it resolves to the wrong thing silently.
        let mut seen = BTreeMap::new();
        for p in &self.providers {
            if seen.insert(p.id.as_str().to_string(), "provider").is_some() {
                problems.push(format!("duplicate provider id {}", p.id));
            }
            problems.extend(
                p.validate()
                    .into_iter()
                    .map(|m| format!("provider {}: {m}", p.id)),
            );
        }

        let provider_ids: Vec<crate::ProviderId> =
            self.providers.iter().map(|p| p.id.clone()).collect();
        // Lookup for the reasoning-level check below: a combo step's level is bounded by the
        // provider's dialect, and the step itself carries only names.
        let providers_by_id: BTreeMap<&str, &crate::Provider> =
            self.providers.iter().map(|p| (p.id.as_str(), p)).collect();
        // Model ids per provider, for checking combo steps. A provider that lists no models is
        // left alone: it is the normal state between "provider created" and "models synced", and a
        // combo is often authored first. A provider that *does* list models, however, must carry
        // the one a step names — otherwise the compiler substitutes its empty placeholder and the
        // relay sends `"model": ""` upstream, which fails at request time with no hint why.
        let models_by_provider: BTreeMap<&str, std::collections::BTreeSet<&str>> = self
            .providers
            .iter()
            .map(|p| {
                (
                    p.id.as_str(),
                    p.models.iter().map(|m| m.id.as_str()).collect(),
                )
            })
            .collect();
        // Accounts per provider, for checking a step's account selection. Both the ids and the
        // tags are needed: a selector may name either, and a selector that names neither is a typo
        // that would otherwise make the step silently unusable at request time.
        let accounts_by_provider: BTreeMap<&str, Vec<&crate::model::Account>> = self
            .providers
            .iter()
            .map(|p| (p.id.as_str(), p.accounts.iter().collect()))
            .collect();
        let mut combo_ids = BTreeMap::new();
        let mut combo_names = BTreeMap::new();
        for c in &self.combos {
            if combo_ids
                .insert(c.id.as_str().to_string(), "combo")
                .is_some()
            {
                problems.push(format!("duplicate combo id {}", c.id));
            }
            // The name is the callable model id and is also how a combo target is spelled, so two
            // combos sharing one would make every reference to it a coin toss.
            if c.name.trim().is_empty() {
                problems.push(format!("combo {} has an empty name", c.id));
            } else if combo_names.insert(c.name.as_str(), c.id.as_str()).is_some() {
                problems.push(format!("duplicate combo name {:?}", c.name));
            }
            // `Combo::validate` is handed the provider list so it can report a step that names a
            // provider nobody declared. Discovering that at request time is the worst moment.
            problems.extend(
                c.validate(&provider_ids)
                    .into_iter()
                    .map(|m| format!("combo {}: {m}", c.id)),
            );
            for (index, step) in c.steps.iter().enumerate() {
                // A step that names a combo is expanded into that combo's steps rather than
                // dispatched to a provider, so provider and model checks do not apply to it.
                if let Some(target) = &step.combo {
                    if !target.trim().is_empty() && self.combo(target).is_none() {
                        problems.push(format!(
                            "combo {}: step {} routes to unknown combo {:?}",
                            c.id,
                            index + 1,
                            target
                        ));
                    }
                    continue;
                }
                let Some(provider) = providers_by_id.get(step.provider.as_str()) else {
                    continue; // an unknown provider is already reported above
                };
                let accounts = accounts_by_provider
                    .get(step.provider.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for selector in &step.accounts {
                    if let Some(problem) = account_selector_problem(selector, accounts) {
                        problems.push(format!("combo {}: step {} {problem}", c.id, index + 1));
                    }
                }
                if let Some(level) = step.level {
                    if let Some(reason) = provider.unsendable_level_reason(level) {
                        problems.push(format!(
                            "combo {}: step {} pins reasoning level {:?}, but {reason}",
                            c.id,
                            index + 1,
                            level.as_str(),
                        ));
                    }
                }
                let Some(models) = models_by_provider.get(step.provider.as_str()) else {
                    continue;
                };
                if models.is_empty() || models.contains(step.model.as_str()) {
                    continue;
                }
                problems.push(format!(
                    "combo {}: step {} names model {:?}, which provider {} does not offer \
                     (known models: {})",
                    c.id,
                    index + 1,
                    step.model,
                    step.provider,
                    models.iter().copied().collect::<Vec<_>>().join(", "),
                ));
            }
        }

        // A combo may route to another combo, which is useful and also a way to write a loop no
        // request could ever finish. Every target is resolved above; here the reference graph is
        // walked once so a cycle is reported with the chain that closes it rather than as a
        // mysterious failure at request time.
        let mut settled: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for combo in &self.combos {
            let mut chain = Vec::new();
            if let Some(cycle) = combo_cycle(self, combo, &mut chain, &mut settled) {
                problems.push(format!(
                    "combo {}: routing loop {}",
                    combo.id,
                    cycle.join(" -> ")
                ));
            }
        }

        // A combo is addressable by id *and* by name, so an alias may target either. Checking only
        // the id would report a perfectly resolvable alias as broken.
        let combo_addr: Vec<&str> = self
            .combos
            .iter()
            .flat_map(|c| [c.id.as_str(), c.name.as_str()])
            .collect();
        let mut seen_aliases: BTreeMap<&str, &str> = BTreeMap::new();
        // Computed once: `reachable_model_ids` allocates a fresh vector and walks every account's
        // allow and deny lists, so calling it inside the loop made validating N aliases cost
        // N full rebuilds of the model list on every panel save and every startup.
        let reachable_ids = self.reachable_model_ids();
        // A step model is also addressable qualified — `provider/model`, the spelling the combo
        // steps themselves use. Without this set the validator reported a perfectly routable
        // alias target as broken (observed: an alias to `claude-code/claude-haiku-5-5` was
        // refused while the relay served that exact name).
        let qualified_ids = self.reachable_models();
        for a in &self.aliases {
            if !combo_addr.contains(&a.to.as_str())
                && !provider_ids.iter().any(|p| p.as_str() == a.to.as_str())
                && !reachable_ids.iter().any(|m| m == &a.to)
                && !qualified_ids.iter().any(|m| m == &a.to)
            {
                problems.push(format!(
                    "alias {} points at {}, which is neither a combo, a provider, nor a model",
                    a.from, a.to
                ));
            }
            if seen_aliases
                .insert(a.from.as_str(), a.to.as_str())
                .is_some()
            {
                problems.push(format!("duplicate alias name {}", a.from));
            }
        }

        let mut client_key_ids = BTreeMap::new();
        for k in &self.client_keys {
            if client_key_ids.insert(k.id.as_str(), ()).is_some() {
                problems.push(format!("duplicate client key id {}", k.id));
            }
        }

        if self.latency.hedge_width == 0 {
            problems.push("latency.hedge_width must be at least 1".to_string());
        }
        if self.latency.hedge_max_requests == 0 {
            problems.push("latency.hedge_max_requests must be at least 1".to_string());
        }
        // Zero idle timeout means disable idle connection retention. The max-idle count must be
        // positive: hyper's zero handling is implementation-specific and a zero cap obscures intent.
        if self.latency.pool_max_idle_per_host == 0 {
            problems.push("latency.pool_max_idle_per_host must be at least 1".to_string());
        }
        if self.latency.pool_idle_secs > 86_400 {
            problems.push("latency.pool_idle_secs must not exceed 86400 seconds".to_string());
        }

        problems.extend(self.validate_routing());
        problems.extend(self.validate_quota_probe());
        problems.extend(self.validate_proxies());
        problems.extend(self.validate_people());
        problems.extend(self.validate_keyless());

        problems
    }

    /// Validate `quotaProbe`.
    ///
    /// The rule reported here is the one that keeps a probe on the host the credential belongs to: a
    /// candidate is a path on an account's own base URL, so an entry carrying a scheme or a second
    /// host is refused — naming the entry — rather than sent. The walk refuses the same inputs and
    /// an account's own `quotaProbe` never passes through this function, so this is the early,
    /// arrival-time half of one rule and not a second rule.
    fn validate_quota_probe(&self) -> Vec<String> {
        validate_probe_paths("quotaProbe.paths", &self.quota_probe.paths)
    }

    /// Validate `routing.defaults` and `quota.display`.
    fn validate_routing(&self) -> Vec<String> {
        let mut problems = Vec::new();

        // Every default must name something this config can actually resolve, or it is a setting
        // that silently never works: the request is rewritten to a name that then 404s.
        for (modality, model) in self.routing.defaults.configured() {
            let named_provider = model.split_once('/').map(|(p, _)| p);
            let known = match named_provider {
                Some(provider) => self.providers.iter().any(|p| p.id.as_str() == provider),
                // A bare default is only usable if it names a combo, since bare model ids are no
                // longer routable.
                None => self.combo(model).is_some(),
            };
            if !known {
                problems.push(format!(
                    "routing.defaults.{} names `{model}`, which is not a provider/model pair or a combo",
                    modality.as_str()
                ));
            }
        }

        if self.quota.display.chunks == 0 {
            problems.push("quota.display.chunks must be at least 1".to_string());
        }
        if self.quota.display.chunks > MAX_QUOTA_CHUNKS {
            problems.push(format!(
                "quota.display.chunks must not exceed {MAX_QUOTA_CHUNKS}"
            ));
        }

        problems
    }

    /// Validate the proxy list and every reference into it.
    fn validate_proxies(&self) -> Vec<String> {
        let mut problems = Vec::new();

        let mut seen: BTreeMap<&str, ()> = BTreeMap::new();
        for proxy in &self.proxies {
            if seen.insert(proxy.id.as_str(), ()).is_some() {
                problems.push(format!("duplicate proxy id {}", proxy.id));
            }
            if proxy.id.trim().is_empty() {
                problems.push("proxy id must not be empty".to_string());
            }
            problems.extend(proxy.validate());
        }

        // A reference to a proxy that does not exist is reported here rather than at dial time,
        // because the fallback is a silent direct connection: without this check the operator's
        // belief that traffic is proxied and the reality would differ with nothing to notice.
        for p in &self.providers {
            if let Some(id) = p.proxy.as_deref() {
                if self.proxy(id).is_none() {
                    problems.push(format!("provider {} names unknown proxy {id}", p.id));
                }
            }
            for a in &p.accounts {
                if let Some(id) = a.proxy.as_deref() {
                    if self.proxy(id).is_none() {
                        problems.push(format!(
                            "provider {} account {} names unknown proxy {id}",
                            p.id, a.id
                        ));
                    }
                }
            }
        }

        problems
    }

    fn validate_people(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen = BTreeMap::new();
        for person in &self.people {
            let tag = person.tag.trim();
            if tag.is_empty() {
                problems.push("person with an empty tag".to_string());
                continue;
            }
            if seen.insert(tag.to_ascii_lowercase(), tag).is_some() {
                problems.push(format!("duplicate person tag {tag:?}"));
            }
            if !person.proxy.is_empty() && self.proxy(&person.proxy).is_none() {
                problems.push(format!(
                    "person {tag:?} egresses through unknown proxy {:?}",
                    person.proxy
                ));
            }
        }
        for person in &self.people {
            for alias in &person.aliases {
                let name = alias.trim().to_ascii_lowercase();
                if name.is_empty() {
                    problems.push(format!(
                        "account profile {:?} has an empty alias",
                        person.tag
                    ));
                } else if seen
                    .insert(name, person.tag.trim())
                    .is_some_and(|id| id != person.tag.trim())
                {
                    problems.push(format!(
                        "account profile alias {alias:?} matches multiple profiles"
                    ));
                }
            }
        }
        for provider in &self.providers {
            for account in &provider.accounts {
                if let Some(id) = account.owner.as_deref().filter(|id| !id.is_empty()) {
                    if self.person_for_tag(id).is_none() {
                        problems.push(format!(
                            "account {} names unknown profile {id:?}",
                            account.id
                        ));
                    }
                }
            }
        }
        for key in &self.client_keys {
            if let Some(id) = key.owner.as_deref() {
                if self.person_for_tag(id).is_none() {
                    problems.push(format!(
                        "client key {} names unknown profile {id:?}",
                        key.id
                    ));
                }
            }
        }
        problems
    }

    /// Refuse an unauthenticated relay that anyone on the network could reach.
    ///
    /// The startup path performs the same check against the address it is about to bind; doing it
    /// here as well means `mr config validate` and the panel's save both report it *before* an
    /// operator restarts a service and discovers it by the process refusing to come up.
    fn validate_keyless(&self) -> Vec<String> {
        let mut problems = Vec::new();

        if self.serves_keyless() && is_remote_exposed(&self.relay.host) {
            if self.no_key_required && self.allow_remote_without_key {
                // Explicitly permitted: both switches were set on purpose.
            } else {
                let because = if self.no_key_required {
                    "no_key_required is set"
                } else {
                    "no client keys are configured"
                };
                problems.push(format!(
                    "relay would listen on {}:{} with no authentication ({because}); \
                     create a key with `mr key create`, bind 127.0.0.1, or set \
                     relay.no_key_required and relay.allow_remote_without_key if that is truly intended",
                    self.relay.host, self.relay.port
                ));
            }
        }

        if self.allow_remote_without_key && !self.no_key_required {
            // Not an error, but the operator has set the guard without the thing it guards, which
            // almost always means they set the wrong one of the two flags.
            problems.push(
                "relay.allow_remote_without_key is set but relay.no_key_required is not; \
                 the allowance has no effect"
                    .to_string(),
            );
        }

        problems
    }

    /// Resolve a client-supplied model name through the alias table.
    ///
    /// Returns the name unchanged when no alias matches, which is what makes a client that already
    /// speaks a provider's real model id work without any configuration.
    pub fn resolve_alias<'a>(&'a self, requested: &'a str) -> &'a str {
        self.aliases
            .iter()
            .find(|a| a.from == requested)
            .map(|a| a.to.as_str())
            .unwrap_or(requested)
    }

    /// Find a provider by id.
    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.id.as_str() == id)
    }

    /// Find a combo by id or by name.
    ///
    /// Both are accepted because the panel addresses a combo by id while a person refers to it by
    /// the name they gave it.
    pub fn combo(&self, id_or_name: &str) -> Option<&Combo> {
        self.combos
            .iter()
            .find(|c| c.id.as_str() == id_or_name || c.name == id_or_name)
    }

    /// The configured proxy with this id, if any.
    pub fn proxy(&self, id: &str) -> Option<&ProxyConfig> {
        self.proxies.iter().find(|p| p.id == id)
    }

    /// The person whose tag is `tag`, if any.
    ///
    /// Case-insensitive for the same reason [`crate::Account::has_tag`] is: the tag is typed by a
    /// person, and a case difference is not a different person.
    pub fn person_for_tag(&self, tag: &str) -> Option<&PersonConfig> {
        let wanted = tag.trim();
        if wanted.is_empty() {
            return None;
        }
        self.people
            .iter()
            .find(|p| p.tag.trim().eq_ignore_ascii_case(wanted))
    }

    /// Resolve explicit assignment, legacy tags, and then exact identity or label matches.
    pub fn person_for_account(&self, account: &crate::model::Account) -> Option<&PersonConfig> {
        if let Some(owner) = account.owner.as_deref() {
            return self.person_for_tag(owner);
        }
        account
            .tags
            .iter()
            .find_map(|tag| self.person_for_tag(tag))
            .or_else(|| {
                [account.identity.as_deref(), account.label.as_deref()]
                    .into_iter()
                    .flatten()
                    .find_map(|identity| {
                        let identity = identity.trim();
                        if identity.is_empty() {
                            return None;
                        }
                        self.people.iter().find(|person| {
                            person.tag.trim().eq_ignore_ascii_case(identity)
                                || person
                                    .aliases
                                    .iter()
                                    .any(|alias| alias.trim().eq_ignore_ascii_case(identity))
                        })
                    })
            })
    }

    /// Every enabled proxy, for selection.
    pub fn enabled_proxies(&self) -> Vec<&ProxyConfig> {
        self.proxies.iter().filter(|p| p.enabled).collect()
    }

    /// The configured proxy ID, including an explicit assignment to a disabled proxy.
    pub fn assigned_proxy<'a>(
        &'a self,
        provider: &'a Provider,
        account: Option<&'a crate::model::Account>,
    ) -> Option<&'a str> {
        account
            .and_then(|a| a.proxy.as_deref())
            .or_else(|| {
                account
                    .and_then(|a| self.person_for_account(a))
                    .map(|person| person.proxy.as_str())
                    .filter(|proxy| !proxy.is_empty())
            })
            .or(provider.proxy.as_deref())
    }

    /// The assigned proxy, if it is enabled.
    pub fn effective_proxy(
        &self,
        provider: &Provider,
        account: Option<&crate::model::Account>,
    ) -> Option<&ProxyConfig> {
        self.proxy(self.assigned_proxy(provider, account)?)
            .filter(|proxy| proxy.enabled)
    }

    /// Whether the relay is configured to serve unauthenticated requests.
    ///
    /// Two ways to be open, and they are not the same: an operator who has configured **no** client
    /// keys at all has an open relay by omission, which is what `no_key_required` makes explicit
    /// and opt-in.
    pub fn serves_keyless(&self) -> bool {
        self.no_key_required || self.client_keys.is_empty()
    }

    /// Every model reachable through a combo or a provider, for the panel's model picker.
    pub fn reachable_models(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in &self.combos {
            for s in &c.steps {
                let q = format!("{}/{}", s.provider, s.model);
                if !out.contains(&q) {
                    out.push(q);
                }
            }
        }
        for p in &self.providers {
            for m in &p.models {
                let q = format!("{}/{}", p.id, m.id);
                if !out.contains(&q) {
                    out.push(q);
                }
            }
        }
        out
    }

    /// Every bare model id reachable through any provider, without the provider prefix.
    ///
    /// Used by validation to decide whether an alias target names something real, and by the panel
    /// to offer a model picker.
    pub fn reachable_model_ids(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in &self.combos {
            for s in &c.steps {
                // A step that routes to another combo names no model. Check the target itself,
                // not the empty model field: a hand-edited file can carry both a target and a
                // stale model id, and that model is not routed by this step.
                if s.combo.is_some() {
                    continue;
                }
                if !out.contains(&s.model) {
                    out.push(s.model.clone());
                }
            }
        }
        for p in &self.providers {
            for m in &p.models {
                if !out.contains(&m.id) {
                    out.push(m.id.clone());
                }
            }
        }
        out
    }

    /// A stable digest of everything that affects routing.
    ///
    /// The conductor uses it to skip recompiling a snapshot when nothing routing-relevant changed,
    /// which matters because a recompile swaps the relay's tables and briefly costs a cache line.
    pub fn routing_digest(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        use std::hash::{Hash, Hasher};
        for (index, p) in self.providers.iter().enumerate() {
            // Array position is the provider's priority order, so it is routing-relevant. Hashing
            // the position rather than a hypothetical `order` field is what makes a drag-reorder in
            // the panel trigger a recompile.
            index.hash(&mut hasher);
            p.id.as_str().hash(&mut hasher);
            // The compiled provider plan also carries the base URL, dialect, auth, headers,
            // timeouts, route overrides, account credentials, quota windows, billing and model
            // reasoning settings, none of which are listed field by field below. Without them a
            // hand edit to one of those, followed by a relay restart, loaded the old snapshot
            // because its digest still matched. The authored provider's own JSON covers all of
            // it; a spurious recompile after an unrelated edit is cheap, a stale route is not.
            if let Ok(authored) = serde_json::to_string(p) {
                authored.hash(&mut hasher);
            }
            p.enabled.hash(&mut hasher);
            p.key_strategy.hash(&mut hasher);
            // The scope decides which keys a refusal is recorded under, so it changes routing as
            // much as the strategy does: a change must invalidate the digest and recompile.
            p.cooldown_scope.hash(&mut hasher);
            p.proxy.hash(&mut hasher);
            p.kv_pool_tokens.hash(&mut hasher);
            p.max_context.hash(&mut hasher);
            p.max_concurrent.hash(&mut hasher);
            p.price_per_second.map(f64::to_bits).hash(&mut hasher);
            p.cold_start_ttfb_timeout_ms.hash(&mut hasher);
            for (account_index, a) in p.accounts.iter().enumerate() {
                account_index.hash(&mut hasher);
                a.id.as_str().hash(&mut hasher);
                a.priority.hash(&mut hasher);
                a.weight.hash(&mut hasher);
                a.enabled.hash(&mut hasher);
                a.models_allow.hash(&mut hasher);
                a.models_deny.hash(&mut hasher);
                // A plan reference gates the account's catalogue as hard as the lists above; a
                // change here must recompile the snapshot.
                a.model_plan.hash(&mut hasher);
                // A tag decides which machine the account egresses from, so it is routing-relevant
                // even though it reads like a note.
                a.tags.hash(&mut hasher);
                a.owner.hash(&mut hasher);
                if !self.people.is_empty() {
                    a.identity.hash(&mut hasher);
                    a.label.hash(&mut hasher);
                }
                a.proxy.hash(&mut hasher);
            }
            for plan in &p.model_plans {
                plan.id.hash(&mut hasher);
                plan.label.hash(&mut hasher);
                plan.models.hash(&mut hasher);
            }
            for m in &p.models {
                m.id.hash(&mut hasher);
                m.hidden.hash(&mut hasher);
                m.context_length.hash(&mut hasher);
                if let Some(price) = &m.pricing {
                    price.source.hash(&mut hasher);
                    price.input_per_mtok.map(f64::to_bits).hash(&mut hasher);
                    price.output_per_mtok.map(f64::to_bits).hash(&mut hasher);
                    price
                        .cache_read_per_mtok
                        .map(f64::to_bits)
                        .hash(&mut hasher);
                    price
                        .cache_write_per_mtok
                        .map(f64::to_bits)
                        .hash(&mut hasher);
                }
            }
        }
        for c in &self.combos {
            c.id.as_str().hash(&mut hasher);
            c.signature().hash(&mut hasher);
        }
        for a in &self.aliases {
            a.from.hash(&mut hasher);
            a.to.hash(&mut hasher);
        }
        for (key_index, k) in self.client_keys.iter().enumerate() {
            // Authentication, permission checks and quota enforcement all read these compiled key
            // fields. Hash them explicitly so changing a limit or rotating a key cannot leave the
            // relay using the old plan merely because the snapshot digest stayed the same.
            key_index.hash(&mut hasher);
            k.id.as_str().hash(&mut hasher);
            k.key_hash.hash(&mut hasher);
            k.enabled.hash(&mut hasher);
            k.allow_models.hash(&mut hasher);
            k.allow_routes.hash(&mut hasher);
            k.allow_combos.hash(&mut hasher);
            k.limit_requests.hash(&mut hasher);
            k.limits.rps.hash(&mut hasher);
            k.limits.rpm.hash(&mut hasher);
            k.limits.rpd.hash(&mut hasher);
            k.limits.rpw.hash(&mut hasher);
            k.limits.per_ip.hash(&mut hasher);
            hash_key_limit(k.limits.session_5h, &mut hasher);
            hash_key_limit(k.limits.weekly_1w, &mut hasher);
            hash_key_limit(k.limits.monthly_30d, &mut hasher);
        }
        // Proxy settings affect where a provider's requests leave the machine. Hash the authored
        // order as a tiebreak input for strategies that use declaration order, and include disabled
        // entries too: re-enabling one must invalidate the plan.
        self.proxy_strategy.hash(&mut hasher);
        // A person joins a tag to a proxy, so both halves change where traffic leaves from.
        for (person_index, person) in self.people.iter().enumerate() {
            person_index.hash(&mut hasher);
            person.tag.hash(&mut hasher);
            person.aliases.hash(&mut hasher);
            person.proxy.hash(&mut hasher);
            person.label.hash(&mut hasher);
        }
        for (proxy_index, proxy) in self.proxies.iter().enumerate() {
            proxy_index.hash(&mut hasher);
            proxy.id.hash(&mut hasher);
            proxy.url.hash(&mut hasher);
            proxy.label.hash(&mut hasher);
            proxy.username.hash(&mut hasher);
            proxy.secret_ref.hash(&mut hasher);
            proxy.enabled.hash(&mut hasher);
            proxy.priority.hash(&mut hasher);
        }
        // Hashed field by field rather than by deriving `Hash`, because both blocks carry a
        // flattened `extra` map for unknown-key preservation and a map cannot be hashed. Only the
        // fields that change a routing decision are included.
        self.quota.enabled.hash(&mut hasher);
        self.quota.live_signals_win.hash(&mut hasher);
        self.quota.failures_before_dead.hash(&mut hasher);
        self.latency.hedge_width.hash(&mut hasher);
        self.latency.hedge_window_ms.hash(&mut hasher);
        self.latency.hedge_max_requests.hash(&mut hasher);
        // The routing defaults are baked into the compiled snapshot
        // (`default_reasoning_level` and `routing_defaults`), so leaving them out of the digest
        // let a panel edit to a modality fallback, or to the reasoning default, leave the digest
        // unchanged. The relay only reloads a snapshot whose digest differs, so the operator's
        // change would silently never reach the data plane.
        self.routing.default_reasoning_level.hash(&mut hasher);
        self.routing.defaults.image.hash(&mut hasher);
        self.routing.defaults.audio.hash(&mut hasher);
        self.routing.defaults.video.hash(&mut hasher);
        self.routing.defaults.pdf.hash(&mut hasher);
        self.routing.defaults.file.hash(&mut hasher);
        hasher.finish()
    }
}

/// Why `selector` cannot select any account of `accounts`, if it cannot.
///
/// The selector vocabulary itself lives in [`crate::model::account_selector_matches`]; this only
/// reports the two ways it can fail to name anything — an empty selector, and one that matches no
/// account of the provider the step names. A selector that matches only *disabled* accounts is not
/// reported: that is a deliberate state (the person is away, the key is parked), and the step
/// becomes unusable rather than silently widening back to every account.
fn account_selector_problem(selector: &str, accounts: &[&crate::model::Account]) -> Option<String> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Some("has an empty account selector".to_string());
    }
    if accounts
        .iter()
        .any(|account| crate::model::account_selector_matches(trimmed, account))
    {
        return None;
    }
    let known: Vec<&str> = accounts.iter().map(|a| a.id.as_str()).collect();
    Some(format!(
        "selects {trimmed:?}, which matches no account of this provider (accounts: {})",
        if known.is_empty() {
            "none".to_string()
        } else {
            known.join(", ")
        }
    ))
}

/// Walk combo targets and return the chain that closes a routing loop, if one exists.
///
/// `chain` is the path from the combo validation started at; `settled` holds combos already proven
/// acyclic, so a diamond of references is walked once rather than once per path. A target that does
/// not resolve is reported by the caller and is skipped here.
fn combo_cycle<'a>(
    config: &'a Config,
    combo: &'a crate::model::Combo,
    chain: &mut Vec<String>,
    settled: &mut std::collections::BTreeSet<&'a str>,
) -> Option<Vec<String>> {
    if chain.iter().any(|seen| seen == &combo.name) {
        let mut loop_chain = chain.clone();
        loop_chain.push(combo.name.clone());
        return Some(loop_chain);
    }
    if settled.contains(combo.id.as_str()) {
        return None;
    }
    chain.push(combo.name.clone());
    for step in &combo.steps {
        let Some(target) = step.combo.as_deref() else {
            continue;
        };
        let Some(next) = config.combo(target) else {
            continue;
        };
        if let Some(loop_chain) = combo_cycle(config, next, chain, settled) {
            return Some(loop_chain);
        }
    }
    chain.pop();
    settled.insert(combo.id.as_str());
    None
}

/// Hash a rolling-window cap without collapsing absence into an explicit zero cap.
///
/// The `KeyLimit` type intentionally has no `Hash` implementation, and encoding its two numbers
/// alone would make `None` identical to `Some(default)`. The presence byte preserves the distinction
/// made by the authored model and by the snapshot compiler.
fn hash_key_limit<H: std::hash::Hasher>(limit: Option<KeyLimit>, hasher: &mut H) {
    use std::hash::Hash;

    match limit {
        Some(limit) => {
            true.hash(hasher);
            limit.tokens.hash(hasher);
            limit.requests.hash(hasher);
        }
        None => false.hash(hasher),
    }
}

/// Create a directory with owner-only permissions where the platform supports it.
///
/// The config directory holds the secret vault, so on Unix it is `0700`. On Windows the ACL model
/// differs and the default user-profile inheritance is relied on instead.
pub fn restrict_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(path, perms)
            .map_err(|e| Error::Config(format!("cannot restrict {}: {e}", path.display())))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Write a file with owner-only permissions from the moment it is created.
///
/// Creating then chmod-ing leaves a window in which the file is world-readable, which for a secret
/// is a real leak. On Unix the mode is therefore passed to `open` itself.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| Error::Config(format!("cannot create {}: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::File::create(path)
        .map_err(|e| Error::Config(format!("cannot create {}: {e}", path.display())))?;

    file.write_all(contents)
        .map_err(|e| Error::Config(format!("cannot write {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| Error::Config(format!("cannot flush {}: {e}", path.display())))?;
    Ok(())
}

/// Whether a validation problem is advisory rather than fatal.
///
/// Two classes are advisory, and they are spelled *here* so the relay, the CLI and the panel cannot
/// drift apart on them:
///
/// - **A provider with no accounts.** This is the normal state between creating a provider and
///   adding its first credential. The panel deliberately creates providers this way and the
///   quickstart does too, so refusing to start on it would mean the product writes configurations
///   it will not boot.
/// - **An account with no credential attached** (non-Bearer auth). Worth telling the operator
///   about, but one broken provider must not take the whole gateway down.
/// - **An OAuth provider with no platform.** Such a provider cannot log in, but it also cannot do
///   any harm, and the control plane already refuses to create one. A configuration that acquired
///   the problem another way — a hand edit, an import — has to load, because the panel the operator
///   would repair it in is served by this same process. (An *unregistered* platform is not
///   advisory here because it is not a provider-level problem at all; see
///   [`crate::Provider::oauth_platform_problems`].)
///
/// Everything else — an unknown provider, a duplicate id, a bad base URL, a combo with no enabled
/// steps — is a reason not to start, and a reason not to save.
pub fn is_advisory(problem: &str) -> bool {
    problem.contains("has no accounts")
        || problem.contains("has no credential attached")
        || problem.contains("has no OAuth platform")
        || problem.contains("does not offer (known models:")
}
