//! The compiled routing snapshot: the flat, pre-resolved routing table the relay reads on every
//! request.
//!
//! ## Why there are two representations
//!
//! The authored configuration in [`crate::config`] is rich and hand-editable: it may hold disabled
//! providers, disabled accounts, hidden models, aliases that chain, hedges whose participant list
//! is implicit, and steps that point at providers which no longer exist. None of that should be
//! interpreted while a request is in flight. The compiler in this module flattens the authored
//! form once, at the moment the operator saves, into the layout below.
//!
//! The relay's contract is deliberately narrow: it loads a snapshot, swaps it in through a
//! [`SnapshotHandle`], and from then on asks one question per request — "what does `model` mean?"
//! — which is one hash lookup and one string comparison.
//!
//! ## What "no per-request parse" does and does not buy
//!
//! It **does** buy that every interpretation decision is made here and never again. Account order
//! is resolved (disabled accounts dropped, the rest sorted by priority), hidden models are gone,
//! hedge participant indices are remapped onto the surviving steps, alias chains are followed to a
//! final target, and the lookup index that answers `provider/model`, bare model ids and combo names
//! is built once. The request path is an atomic load of an `Arc` plus a hash lookup; it never
//! walks a `Config`, sorts anything, or resolves an alias chain.
//!
//! It does **not** buy literal zero-copy reads out of a memory-mapped file. [`RoutingSnapshot::decode`]
//! validates the frame and then builds owned `String`s and `Vec`s, so a decoded snapshot lives on
//! the ordinary heap. The on-disk form is still a versioned, checksummed, string-deduplicated
//! binary frame, because the same bytes have to cross a process boundary and must fail closed when
//! truncated or corrupted; but a reader should not expect the in-memory snapshot to borrow from
//! the file it came from. Truly zero-copy would require a layout-stable `repr(C)` schema and an
//! mmap whose lifetime is tied to the file, and the portability and validation costs of that are
//! not worth paying for a table that is read once per reload. This is an honest trade, not an
//! accident: the earlier ambition of reading fields straight out of shared memory was given up in
//! favour of a format that can be validated and rejected cleanly.
//!
//! ## The on-disk frame
//!
//! ```text
//! magic[8] | version u32 | digest u64 | payload_len u32 | checksum u64 | payload[..]
//! ```
//!
//! `checksum` is FNV-1a over `version || digest || payload`, so a single flipped byte anywhere
//! meaningful is caught by [`verify_header`] before any structure is built. `payload_len` is
//! separately checked against the actual byte count, which is what turns a truncated file into a
//! precise "truncated" error rather than a successful parse of a half-valid routing table.
//!
//! The payload begins with a string table and refers to every string by index. Provider ids, base
//! URLs, header names, model ids and auth-kind parameter names repeat heavily across the table, and
//! the string table is what keeps the frame from being dominated by the same slug copied a hundred
//! times. A step therefore stores only its provider index and model; every other per-step field is
//! reconstructed from the provider it points at, so there is exactly one copy of each base URL and
//! timeout in the compiled form.
//!
//! ## Precedence and the lookup index
//!
//! One requested string can match several things at once: an alias `from`, a combo id, a combo
//! name, a `provider/model` pair, and a bare model id might all be the same text. The index is a
//! `HashMap<u64, u32>` keyed on `fnv1a64` of the ASCII-lowercased key, where the value is the head
//! of a chain of [`IndexEntry`] records. Every entry carries its original (folded) key and a
//! precedence rank, and a lookup walks the chain comparing the **full string** — a hash collision
//! therefore costs one extra comparison, it never routes to the wrong combo. When several entries
//! genuinely share a key, the lowest rank wins: alias, then combo id, then combo name, then
//! `provider/model`, then bare model id.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use crate::config::{Config, ProxyConfig, ProxyStrategy};
use crate::dialect::{
    AuthKind, Capability, ComboStrategy, Dialect, InputModality, KeyStrategy, MidstreamPolicy,
    ReasoningLevel, WinnerFailMode, WinnerMetric,
};
use crate::error::{Error, Result};
use crate::ids::{fnv1a64, AccountId, ClientKeyId, ComboId, Millis, ProviderId};
use crate::model::{
    Account, ClientKey, ComboStep, CompressionMode, CompressionSpec, CooldownScope,
    Http2Preference, KeyLimits, ModelEntry, PricingPlan, Provider,
};
use crate::secret::account_secret_id;
use crate::{SNAPSHOT_MAGIC, SNAPSHOT_VERSION};

/// Bytes before the payload in every frame: magic, version, digest, payload length and checksum.
const HEADER_LEN: usize = 32;

/// How many alias hops [`RoutingSnapshot::resolve`] will follow before giving up.
///
/// Alias chains are flattened at compile time, so a runtime chain longer than one hop means the
/// snapshot was built by something else or is corrupt. The bound exists so a hand-edited or
/// malicious file degrades to `NotFound` instead of hanging the relay.
const MAX_ALIAS_HOPS: usize = 8;

const RANK_ALIAS: u8 = 0;
const RANK_COMBO_ID: u8 = 1;
const RANK_COMBO_NAME: u8 = 2;
const RANK_QUALIFIED: u8 = 3;
// Ranks 4 and below are unused since Feature 3 removed the bare-model fallback. They are left
// unassigned rather than renumbered so a value written by an older snapshot is *rejected* by
// `link_entries` instead of silently acquiring a new meaning.

/// The lookup keys that are *derived* from a model id by appending a level suffix.
///
/// They rank between a combo name and the model's own id, which is exactly "a real model id wins
/// over a stripped suffix": `antigravity/gemini-3.8-flash-low` is a model in its own right, so the
/// rank [`RANK_QUALIFIED`] entry for it is what answers, and the entry derived from
/// `gemini-3.8-flash` plus the level `low` is only consulted when there is no such model.
const RANK_QUALIFIED_LEVEL: u8 = 5;
/// The highest rank any index entry may carry; `link_entries` rejects anything above it.
const RANK_MAX: u8 = RANK_QUALIFIED_LEVEL;

/// The level-name spellings that may appear as a `-<suffix>` on a model name.
///
/// Only the canonical spellings [`ReasoningLevel::parse`] accepts *and* that this table lists. The
/// table is what makes suffix detection allocation-free and, more importantly, predictable: a model
/// called `foo-bar` must never be read as a model `foo` at a level `bar`, and it is not, because
/// `bar` is not in this list.
const LEVEL_SUFFIXES: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "ultra", "max",
];

/// The level named by a `-<suffix>` at the end of `name`, if there is one.
///
/// `name` is a model id, not a whole request name, so `deepseek/deepseek-v4.1-flash-max` yields
/// `max` and `some/deepseek` yields `None`.
fn level_suffix(name: &str) -> Option<ReasoningLevel> {
    let (_, suffix) = name.rsplit_once('-')?;
    LEVEL_SUFFIXES
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(suffix))
        .and_then(|candidate| ReasoningLevel::parse(candidate))
}

/// A compiled, immutable routing table.
///
/// Everything the relay needs to answer "what does this model name mean" is here, already
/// resolved. The snapshot is normally read through a [`SnapshotHandle`] so that a recompile can be
/// swapped in without stopping traffic.
///
/// The fields are private on purpose: the lookup index and the entry chains have invariants that
/// only the compiler and the decoder know how to establish, and the relay should read plans
/// through the accessors rather than mutate the table around them.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutingSnapshot {
    /// Copied from [`Config::routing_digest`] so a relay can tell "the file changed" from "the
    /// bytes changed" without comparing whole snapshots.
    digest: u64,
    /// When the compiler ran. Kept for the panel and for reload logging; never used for routing.
    built_at: Millis,
    /// Defaults used to reroute inputs unsupported by the initially selected model.
    routing_defaults: crate::config::RoutingDefaults,
    /// Providers in configured order, disabled ones removed. This order is also the order of a
    /// bare-model lookup's tie-break.
    providers: Vec<ProviderPlan>,
    /// Enabled combos only, in configured order.
    combos: Vec<ComboPlan>,
    /// Aliases with their chains already flattened to a final target.
    aliases: Vec<AliasPlan>,
    /// Enabled client keys with their rolling quota windows, so the relay enforces a key's budget
    /// without re-reading the authored configuration on every request.
    keys: Vec<KeyPlan>,
    /// Usable proxies, in configured order. Disabled proxies are dropped here rather than skipped
    /// at dial time, because "configured but never dialled" is a decision, not a runtime check.
    proxies: Vec<ProxyPlan>,
    /// How a provider or account with no explicit proxy override picks one.
    proxy_strategy: ProxyStrategy,
    /// Hash bucket heads: `fnv1a64(folded key)` to an index in `index_entries`.
    index: HashMap<u64, u32>,
    /// Every lookup key, in insertion order. `next` chains entries that share a bucket.
    index_entries: Vec<IndexEntry>,
}

impl Default for RoutingSnapshot {
    /// An empty snapshot with a zero digest and no routes.
    ///
    /// A default is never a routing decision: it is a placeholder for a handle that has not been
    /// given a compiled table yet, so every lookup on it returns `Resolution::NotFound`.
    fn default() -> Self {
        Self {
            digest: 0,
            built_at: Millis::from_millis(0),
            routing_defaults: crate::config::RoutingDefaults::default(),
            providers: Vec::new(),
            combos: Vec::new(),
            aliases: Vec::new(),
            keys: Vec::new(),
            proxies: Vec::new(),
            proxy_strategy: ProxyStrategy::default(),
            index: HashMap::new(),
            index_entries: Vec::new(),
        }
    }
}

/// One lookup key and what it resolves to.
///
/// `key` is stored on the entry rather than being implied by the hash because a hash collision must
/// be verified by comparing the string. `rank` decides precedence when several entries share the
/// same key, and `next` walks the bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IndexEntry {
    /// The lookup key, ASCII-lowercased at compile time.
    key: String,
    /// Lower wins. See the `RANK_*` constants.
    rank: u8,
    /// What this key resolves to.
    target: IndexTarget,
    /// The next entry in the same hash bucket, if any.
    next: Option<u32>,
}

/// The destination of an index entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum IndexTarget {
    /// Another alias hop. Should not occur after compile-time flattening, but is handled.
    Alias { alias: u32 },
    /// A combo, by index into the combo list. `level` is `Some` only when the client named a tier.
    Combo { combo: u32, level: Option<u8> },
    /// A provider model, by provider index and index into that provider's step list.
    ///
    /// `level` is what the request will actually run at; `requested` is what the name asked for.
    /// When they differ, the requested level was not one the model offers and the model's highest
    /// available level was substituted, which is the one substitution the design allows instead of
    /// failing. Both are stored so that comparison is a field read rather than a re-parse of the
    /// name that produced the entry.
    Step {
        provider: u32,
        step: u32,
        level: u8,
        requested: u8,
    },
}

/// A placeholder used when a combo names a model the provider no longer carries.
///
/// `Config::validate` reports the dangling step, but the compiler must still produce *a* step: it
/// is a static placeholder so the combo keeps working if the model comes back, and it carries no
/// reasoning levels and no modalities, which is the honest answer for a model that does not exist.
static UNKNOWN_MODEL: std::sync::LazyLock<ModelEntry> = std::sync::LazyLock::new(|| ModelEntry {
    id: String::new(),
    source: crate::model::ModelSource::Manual,
    label: None,
    context_length: None,
    max_output_tokens: None,
    capabilities: Vec::new(),
    input_modalities: Vec::new(),
    reasoning_levels: Vec::new(),
    default_reasoning_level: None,
    reasoning_wire: None,
    input_price_per_mtok: None,
    output_price_per_mtok: None,
    pricing: None,
    pricing_model: None,
    request_overrides: None,
    synced_at: None,
    hidden: false,
});

/// The highest rank set in a level bitmask, or `None` when it is empty.
fn highest_rank(mask: u32) -> u8 {
    ReasoningLevel::ALL
        .into_iter()
        .rev()
        .find(|level| mask & (1u32 << level.rank()) != 0)
        .map(|level| level.rank())
        .unwrap_or(ReasoningLevel::None.rank())
}

/// A compiled alias: the name a client sends mapped to its final target.
///
/// The `to` stored here is the end of the chain, not the next hop. Flattening at compile time means
/// the relay never pays for a chain walk, and a chain that loops is rejected while compiling rather
/// than bounded at request time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasPlan {
    /// The name the client sends.
    pub from: String,
    /// The final target, after following any alias-to-alias hops.
    pub to: String,
    /// Whether this alias was generated from a naming convention rather than authored by hand.
    pub generated: bool,
}

/// A compiled combo: an ordered fallback chain with all of its policy pre-resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComboPlan {
    /// Stable identifier.
    pub id: ComboId,
    /// The name clients call. Indexed alongside the id at a lower precedence.
    pub name: String,
    /// How the steps are traversed.
    pub strategy: ComboStrategy,
    /// The survivable, enabled steps in the operator's order. Disabled steps and steps pointing at
    /// disabled providers never reach the snapshot.
    pub steps: Vec<StepPlan>,
    /// The hedged race, with participant indices already remapped onto `steps`.
    pub hedge: HedgePlan,
    /// Sticky-success expiry after inactivity, in seconds; zero disables it.
    pub sticky_success_window_secs: u32,
    /// What to do when the committed model dies after bytes have been sent.
    pub midstream_policy: MidstreamPolicy,
    /// Attempts allowed before the combo gives up.
    pub max_retries: u8,
    /// Delay between attempts of the same step.
    pub retry_delay_ms: u64,
    /// Whether a winning step stays sticky for a conversation.
    pub affinity: bool,
    /// Off-path compression configuration. Carried here so the relay never reads the authored
    /// config to find out whether to run a transform.
    pub compression: CompressionSpec,
    /// A system message the operator wants prepended to every request on this combo.
    ///
    /// Carried on the plan for the same reason as compression: the request path must not read
    /// the authored config, and the value has to survive into a snapshot the conductor replaced
    /// mid-flight.
    pub system_message: Option<String>,
    /// `fnv1a64` over the routing-relevant fields of this plan.
    ///
    /// This is the cheap "did anything I care about change" check. It is computed from the compiled
    /// plan, not from [`crate::model::Combo::signature`], so a change to affinity or compression —
    /// which the authored signature does not cover — still moves it.
    pub signature: u64,
}

/// One attemptable upstream: a provider and a model, with everything needed to issue the request
/// already copied in.
///
/// The step is self-contained on purpose. The relay holds a `&StepPlan` and a credential it looked
/// up by [`AccountPlan`] reference; it never has to chase back into the provider to find a timeout
/// or a base URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepPlan {
    /// Index into [`RoutingSnapshot::providers`].
    pub provider_index: u32,
    /// The provider's slug, copied here so a step can be logged without another lookup.
    pub provider_id: ProviderId,
    /// The model id as the upstream expects it. **Without** any `-<level>` suffix: the suffix
    /// selects [`StepPlan::level`], and sending it upstream would name a model that does not exist.
    pub model: String,
    /// The API shape this provider speaks.
    pub dialect: Dialect,
    /// How the credential is attached.
    pub auth: AuthKind,
    /// Base URL including any version path.
    pub base_url: String,
    /// How long to wait for the upstream connection to establish.
    pub connect_timeout_ms: u64,
    /// How long to wait for the first response byte.
    pub ttfb_timeout_ms: u64,
    /// How long the stream may go silent before it is treated as stalled.
    pub idle_timeout_ms: u64,
    /// Total time allowed for the whole request.
    pub total_timeout_ms: u64,
    /// The reasoning level this resolution was asked for, as `ReasoningLevel::rank`.
    pub level: u8,
    /// Which levels this model offers, as a bitmask over [`ReasoningLevel::rank`].
    ///
    /// Zero means the model advertises none, which is a real answer: it is why a `-high` suffix on
    /// such a model is not a `-<level>` at all but part of the model's own id.
    pub levels: u32,
    /// The level used when a request names this model with no suffix.
    pub default_level: u8,
    /// The JSON fragment to merge into the upstream body at each level, indexed by level rank.
    ///
    /// `None` means "send nothing for this level" — which is the correct answer for `none`, for a
    /// dialect that has nothing to say, and for a level the model does not offer (that combination
    /// cannot be resolved to, but the encoding stays honest rather than fabricating a fragment).
    pub reasoning_json: [Option<String>; 8],
    /// Which input types this model accepts, as a bitmask over
    /// [`InputModality`](crate::dialect::InputModality)'s discriminant.
    pub input_modalities: u32,
    /// How this model is priced, when anything is known. Compiled in so a cost estimate on the
    /// request path never reads configuration or the bundled table.
    pub pricing: Option<PricingPlan>,
    /// Declared or discovered context window. Provider-level max_context overrides this value.
    pub context_length: Option<u32>,
    /// The model's declared output-token ceiling, when known. The request path clamps a client's
    /// `max_tokens` family to this so an upstream cap (for example agnes's 65536) cannot refuse
    /// every request with a constant body.
    pub max_output_tokens: Option<u32>,
    /// Which of the provider's accounts this step may use, resolved from the authored selectors.
    ///
    /// `None` means every account, which is what a step that names no selection means and what
    /// every direct `provider/model` resolution gets. `Some` carries account ids in the provider's
    /// own order, so the relay filters candidates by identity and never parses a tag at request
    /// time. `Some(vec![])` is a real state: the selectors matched only accounts that are disabled,
    /// and the step is unusable rather than silently widened back to all of them.
    pub accounts: Option<Vec<AccountId>>,
    /// Hand-authored request fields to merge into the outgoing body for this model, copied from
    /// [`ModelEntry::request_overrides`] at compile time. Encoded to a JSON string so a `StepPlan`
    /// stays self-contained and cheap to clone: the relay parses it once per request only when it
    /// is present.
    pub request_overrides: Option<String>,
}

impl StepPlan {
    /// Whether `level` is one this model offers.
    #[inline]
    pub fn supports_level(&self, level: ReasoningLevel) -> bool {
        self.levels & (1u32 << level.rank()) != 0
    }

    /// The reasoning levels this model offers, ascending.
    pub fn levels(&self) -> Vec<ReasoningLevel> {
        ReasoningLevel::ALL
            .into_iter()
            .filter(|level| self.supports_level(*level))
            .collect()
    }

    /// Whether this model accepts `modality`.
    #[inline]
    pub fn accepts_modality(&self, modality: crate::dialect::InputModality) -> bool {
        self.input_modalities & (1u32 << modality.as_u8()) != 0
    }

    /// The reasoning fragment to send at `level`, if any.
    ///
    /// `None` means "send no reasoning field", which is the correct answer for `none`, for a
    /// dialect with nothing to say, and for a level this model does not offer. The level is passed
    /// in rather than read from [`StepPlan::level`] because that field is only the *default*: a
    /// request that named a tier resolves to a different level, and reading the default here would
    /// silently send the wrong one.
    pub fn reasoning_fragment_for(&self, level: ReasoningLevel) -> Option<&str> {
        self.reasoning_json[level.rank() as usize].as_deref()
    }

    /// The reasoning fragment to send at this step's default level, if any.
    pub fn reasoning_fragment(&self) -> Option<&str> {
        ReasoningLevel::from_u8(self.level).and_then(|level| self.reasoning_fragment_for(level))
    }
}

/// A compiled provider: dialect, credential attachment, ordered accounts and per-route settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderPlan {
    /// The operator-chosen slug.
    pub id: ProviderId,
    /// Human label for the panel.
    pub label: Option<String>,
    /// Which API shape this provider speaks.
    pub dialect: Dialect,
    /// Base URL including any version path.
    pub base_url: String,
    /// How to attach a credential.
    pub auth: AuthKind,
    /// How to choose among `accounts`.
    pub key_strategy: KeyStrategy,
    /// What a refusal takes out of rotation: this credential, this model on it, or this model across
    /// every credential of the provider. See [`CooldownScope`].
    pub cooldown_scope: CooldownScope,
    /// Enabled accounts, ordered by ascending priority (ties keep their authored order).
    ///
    /// The relay reads this order directly; it must not re-sort, because the authored array order
    /// is the tie-break the operator sees in the panel.
    pub accounts: Vec<AccountPlan>,
    /// The [`ProxyPlan::id`] this provider's traffic must use, or `None` when the operator set no
    /// override.
    ///
    /// An account-level override takes precedence; when neither is set the snapshot's
    /// [`ProxyStrategy`] chooses. The id is kept **verbatim** rather than resolved to the set of
    /// dialable proxies, because "no override" and "an override that names a proxy which is
    /// currently disabled" are different situations and must not compile to the same value: the
    /// first is answered by the strategy, the second by a direct connection.
    ///
    /// A reference to a proxy that does not exist at all is a configuration error, reported by
    /// [`Config::validate`] before the relay ever starts.
    pub proxy: Option<String>,
    /// Routes this provider can serve.
    pub capabilities: Vec<Capability>,
    /// Connection-establishment timeout.
    pub connect_timeout_ms: u64,
    /// First-byte timeout.
    pub ttfb_timeout_ms: u64,
    /// Stream-idle timeout.
    pub idle_timeout_ms: u64,
    /// Whole-request timeout.
    pub total_timeout_ms: u64,
    /// Extra headers for every upstream request.
    pub headers: BTreeMap<String, String>,
    /// Per-route path overrides.
    pub route_overrides: BTreeMap<String, String>,
    /// Whether to negotiate HTTP/2.
    pub http2: Http2Preference,
    /// Whether to keep idle connections warm.
    pub prewarm: bool,
    /// KV-pool budget for self-hosted providers.
    pub kv_pool_tokens: Option<u64>,
    /// Maximum declared context tokens.
    pub max_context: Option<u64>,
    /// Maximum concurrent requests accepted by the endpoint.
    pub max_concurrent: Option<u32>,
    /// Price per second in USD. When set, GPU-second billing is enabled.
    pub price_per_second: Option<f64>,
    /// The declared monthly spend cap for this provider's model, in USD, when this provider is a
    /// rental deployment with a cap.
    ///
    /// Carried into the snapshot the same way `rental` is — as the one compiled question the relay
    /// needs at request time rather than as raw `extra` JSON, because the relay deliberately does
    /// not carry the authored `extra` map (see `rental`). The value comes from
    /// `extra["rental"]["monthly_cap_usd"]`; `None` means the operator declared no cap (absent is
    /// not zero — a zero cap is a valid "cap reached immediately" declaration, see
    /// [`crate::rental_caps::monthly_cap_usd_from_extra`]).
    pub monthly_cap_usd: Option<f64>,
    /// Request timeout used to accommodate cold starts.
    pub cold_start_ttfb_timeout_ms: Option<u64>,
    /// Whether this provider is a GPU rental we started, rather than a hosted API.
    ///
    /// Carried into the snapshot so the relay can decide, per request, whether a 502/503 means
    /// "the container is still booting" (hold and re-dial) or "the upstream is having an outage"
    /// (fail fast). It is a plain bool rather than the raw `extra` map because the relay needs one
    /// question answered, and copying every provider's arbitrary JSON into the snapshot to answer
    /// it would widen the wire format for no gain.
    ///
    /// True when the provider carries a `serve` record - which only `create-serve-deployment`
    /// writes, and only for a tunnel this instance opened - or when the dialect is
    /// [`crate::dialect::Dialect::ModalVllm`], which is a Modal app by construction.
    pub rental: bool,
    /// Which rental platform this provider's machine runs on, when it is a rental.
    ///
    /// Carried so a dead machine can park its **whole platform** rather than the one account it
    /// happened to run on: one kernel dying says something about Kaggle's capacity right now, not
    /// about that Kaggle account alone, and re-submitting immediately is what turns a single death
    /// into a burst of doomed submissions. `None` for a hosted API, which has no platform to park.
    pub rental_platform: Option<String>,
    /// Serve metadata copied from `provider.extra["serve"]` so the relay can wake a Kaggle serve
    /// kernel directly without hopping through the conductor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve: Option<serde_json::Value>,
    /// One step per visible model, so a `provider/model` or bare-model request can be served
    /// without a combo. Hidden models are absent.
    pub steps: Vec<StepPlan>,
    /// Model ids the operator marked hidden: present on the provider, absent from `steps`, and
    /// never routed against.
    ///
    /// The list exists only so a miss can distinguish "no such model" from "that model is hidden",
    /// which are fixed differently — a typo versus a checkbox. It carries no credential and no
    /// routing decision.
    pub hidden_models: Vec<String>,
}

/// A compiled account: scheduling metadata plus a reference to the credential, never its value.
///
/// `secret_ref` names vault material; `oauth_ref` names an OAuth metadata record in the Store.
/// The compiler resolves the conventional [`account_secret_id`] fallback for static credentials;
/// the relay resolves OAuth metadata to its vault reference at request time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountPlan {
    /// Stable identifier.
    pub id: AccountId,
    /// Human label.
    pub label: Option<String>,
    /// Vault id for a static credential, or `None` for a purely OAuth account.
    pub secret_ref: Option<String>,
    /// Vault id for a stored OAuth credential set, if this account uses one.
    pub oauth_ref: Option<String>,
    /// Lower is tried first under [`KeyStrategy::Priority`].
    pub priority: i32,
    /// Relative weight, reserved for weighted selection.
    pub weight: u32,
    /// Maximum simultaneous in-flight requests. Zero means unlimited.
    pub max_concurrent: u32,
    /// If non-empty, only these model ids may use this account.
    pub models_allow: Vec<String>,
    /// If non-empty, these model ids may not use this account. Always wins over `models_allow`.
    pub models_deny: Vec<String>,
    /// The resolved model set of the provider plan this account is on, when it names one.
    ///
    /// Compiled here rather than looked up per request: the authored config names the plan by
    /// id, and the snapshot resolves that id to its model list once, so the request path
    /// compares one list instead of walking the provider's plans. An account naming no plan
    /// compiles to `None`, which gates nothing - the documented default.
    pub plan_models: Option<Vec<String>>,
    /// The [`ProxyPlan::id`] this account's traffic must use, or `None` when the operator set no
    /// override here.
    ///
    /// The override is per *account* as well as per provider because a single credential may be
    /// region-locked: moving just that account behind a proxy must not move the whole provider.
    /// `None` is not "direct": it means the provider's override applies next, and if that is also
    /// absent the snapshot's [`ProxyStrategy`] decides.
    ///
    /// The id is kept verbatim, for the same reason as [`ProviderPlan::proxy`].
    pub proxy: Option<String>,
    /// Values for the named placeholders in the provider's base URL.
    ///
    /// Compiled from [`crate::model::Account::placeholders`] and carried here because the relay
    /// fills the placeholders in at request time, once this account has been chosen. Keeping it
    /// per account is the whole point: one provider, several accounts, several values.
    pub placeholders: std::collections::BTreeMap<String, String>,
    /// Declared remaining credit in **US cents**, rounded from
    /// [`crate::model::Account::credit_usd`].
    ///
    /// Cents rather than dollars so the fine-tuning floor is an exact integer comparison and this
    /// plan stays `Eq`: a `f64` in a compiled snapshot would make `AccountPlan` only `PartialEq`
    /// for a number the router never spends. `None` means the operator declared nothing; it is not
    /// a zero balance. A declared zero is `Some(0)`.
    pub credit_cents: Option<u64>,
    /// The declared quota windows that can stop this account, already resolved against the
    /// provider's defaults.
    ///
    /// Resolved, not authored: an account with windows of its own uses those, and an account
    /// without them inherits the provider's. Doing it here means the request path never has to know
    /// which level a window came from, and the two levels cannot be applied inconsistently by
    /// different callers.
    ///
    /// Only windows that constrain something are kept — a window with every limit at zero, or one
    /// marked [`crate::model::QuotaWindow::reset_only`], is a reset clock rather than a limit and
    /// is carried by the configuration, not by the data plane. A window whose length is not
    /// positive is dropped too: there is no interval to count over, and enforcement cannot be
    /// derived from it.
    pub quota: Vec<crate::model::QuotaWindow>,
    /// What the operator has declared this account costs, when they declared it.
    ///
    /// A `None` here is unlabelled, and the relay reads unlabelled as free: an account in a
    /// configuration that predates billing labels must never be pushed to the back of the pick
    /// order on the strength of a guess. See [`crate::model::BillingPlan`].
    pub billing_plan: Option<crate::model::BillingPlan>,
    /// Per-model cost labels, read before [`AccountPlan::billing_plan`].
    ///
    /// Compiled verbatim from [`crate::model::Account::model_billing`]; the match semantics live
    /// with the relay's picker, which reads the same pattern shapes the allow lists accept.
    pub model_billing: std::collections::BTreeMap<String, crate::model::BillingPlan>,
}

/// A compiled client key: everything the relay needs to authenticate a request and charge it to
/// the right rolling window.
///
/// The key itself is never here — [`Self::key_hash`] is the stored SHA-256, exactly as the config
/// holds it, so a snapshot file is no more sensitive than the config file it was compiled from.
///
/// The quota windows are compiled in because enforcement is a per-request hot path: reading them
/// out of the authored configuration would mean either re-parsing JSON per request or keeping a
/// second copy of the config alive in the data plane, and both defeat the point of a snapshot. Only
/// enabled keys appear; every optional window is preserved exactly as authored, so the relay can
/// distinguish an absent window from an explicitly configured uncapped window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyPlan {
    /// Stable identifier, used for usage rows and log fields.
    pub id: ClientKeyId,
    /// Human label, for the panel and for logs.
    pub label: String,
    /// Lowercase hex SHA-256 of the key. Never the key.
    pub key_hash: String,
    /// Short non-secret prefix kept for display, for example `mr-3f9a`.
    pub prefix: Option<String>,
    /// If non-empty, the key may only call these model ids (globs allowed).
    pub allow_models: Vec<String>,
    /// If non-empty, the key may only call these routes.
    pub allow_routes: Vec<String>,
    /// Flat, non-rolling request budget. Zero means unlimited.
    ///
    /// Kept alongside [`Self::limits`] because the two are both enforced when both are set; the
    /// flat budget predates the rolling windows and existing keys still carry it.
    pub limit_requests: u64,
    /// Rolling token and request caps, by window.
    pub limits: KeyLimits,
}

/// A compiled upstream proxy: where to dial, and the vault reference for its password.
///
/// The password is a [`Self::secret_ref`] for the same reason an account credential is: a snapshot
/// file that leaks must cost the operator a hostname, not a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyPlan {
    /// Stable id, referenced by [`ProviderPlan::proxy`] and [`AccountPlan::proxy`].
    pub id: String,
    /// Human label for the panel.
    pub label: Option<String>,
    /// The endpoint, including its scheme.
    pub url: String,
    /// Username, when the proxy authenticates. Not a secret.
    pub username: Option<String>,
    /// Reference into the secret vault for the password, when the proxy authenticates.
    pub secret_ref: Option<String>,
    /// Lower sorts first under [`ProxyStrategy::Priority`].
    pub priority: i32,
}

/// A compiled hedge: who races, and how the race is resolved.
///
/// Participant indices have been remapped from the authored step list onto
/// [`ComboPlan::steps`](ComboPlan), and a race with fewer than two surviving participants is
/// reported as disabled rather than being executed with the machinery and none of the benefit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HedgePlan {
    /// Whether the race runs at all.
    pub enabled: bool,
    /// Indices into the owning combo's `steps`, in priority order.
    pub participants: Vec<u16>,
    /// The eligibility window in milliseconds. Not a timeout.
    pub window_ms: u16,
    /// What counts as having replied.
    pub winner_metric: WinnerMetric,
    /// What to do when the winner dies.
    pub on_winner_fail: WinnerFailMode,
    /// Whether losers are cancelled once a winner is committed.
    pub cancel_losers: bool,
    /// Extra grace for a lower-priority participant before it is abandoned.
    pub loser_grace_ms: u16,
}

/// What a requested model name resolved to.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolution<'a> {
    /// A combo matched; the relay should walk its steps.
    ///
    /// `level` is `Some` only when the client asked for a tier **by name** (`combo-name-high`).
    /// `None` means the name carried no suffix, and each step then runs at its own model's default
    /// level — forcing the configuration default onto every step would override a per-model
    /// `default_reasoning_level` the operator set deliberately.
    Combo {
        plan: &'a ComboPlan,
        level: Option<u8>,
    },
    /// A concrete provider/model matched; the relay should call it directly, at `level`.
    ///
    /// `substituted` is `true` when the level asked for was not one the model offers and the
    /// model's highest available level was used instead. The relay logs it and the panel shows it;
    /// nothing else about the resolution changes.
    Direct {
        step: &'a StepPlan,
        level: u8,
        substituted: bool,
    },
    /// Nothing matched, with a reason specific enough to hand to the operator.
    ///
    /// The reason is what makes a 404 actionable: "no combo, alias or model matches" is true but
    /// useless when what the operator actually typed was a bare model id that used to work, and the
    /// answer they need is "names must be `provider/model`, or a combo or alias".
    NotFound { reason: std::borrow::Cow<'a, str> },
}

impl<'a> Resolution<'a> {
    /// A `NotFound` with a reason that is already a `String`.
    fn not_found(reason: String) -> Self {
        Resolution::NotFound {
            reason: reason.into(),
        }
    }
}

/// The relay's hot-swap handle for the compiled snapshot.
///
/// The handle is `Clone` and shares one [`ArcSwap`], so every worker in the process observes the
/// same table and sees an install at the same moment.
#[derive(Clone)]
pub struct SnapshotHandle {
    inner: Arc<ArcSwap<RoutingSnapshot>>,
}

impl SnapshotHandle {
    /// Wrap a freshly compiled snapshot in a swappable handle.
    pub fn new(initial: RoutingSnapshot) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(initial)),
        }
    }

    /// The snapshot currently installed.
    ///
    /// This is the hot path: one atomic load plus a refcount increment. It performs **no**
    /// allocation and clones no routing data, and it must stay that way. If a future change finds
    /// itself wanting to transform or filter here, that work belongs in the compiler instead.
    pub fn current(&self) -> Arc<RoutingSnapshot> {
        self.inner.load_full()
    }

    /// Install a newly compiled snapshot, visible to every worker immediately.
    ///
    /// Readers already holding a reference to the previous snapshot keep it until they drop it, so
    /// an in-flight request always finishes against a consistent table.
    pub fn install(&self, next: RoutingSnapshot) {
        self.inner.store(Arc::new(next));
    }

    /// Load a snapshot from disk, install it, and return its digest.
    ///
    /// Nothing is installed if the file cannot be read or decoded, so a corrupt reload leaves the
    /// relay serving the previous table rather than failing.
    pub fn reload_from(&self, path: &Path) -> Result<u64> {
        let next = RoutingSnapshot::load_from(path)?;
        let digest = next.digest();
        self.install(next);
        Ok(digest)
    }
}

impl RoutingSnapshot {
    /// Compile an authored configuration into a snapshot.
    ///
    /// This is the only place that interprets routing configuration. It removes disabled providers,
    /// accounts and combos, drops hidden models, orders accounts by priority, flattens alias
    /// chains, remaps hedge participants and builds the lookup index.
    ///
    /// Failure modes are deliberate:
    ///
    /// * A combo whose routable steps all name a provider that does not exist is an
    ///   `Error::Snapshot` naming the combo. That is an operator typo which would otherwise fail at
    ///   request time.
    /// * A combo whose steps are merely disabled, or point only at providers the operator has
    ///   disabled, is silently omitted. Disabling a provider is a deliberate act and must not make
    ///   the whole snapshot fail to compile.
    /// * An alias cycle is an `Error::Snapshot` naming the alias, because a chain that never
    ///   terminates has no correct flattened target.
    pub fn compile(config: &Config) -> Result<Self> {
        let built_at = Millis::now();
        let digest = config.routing_digest();

        // Proxies and keys are compiled before providers so that a provider or account override can
        // be tested against the list of proxies the relay is actually allowed to dial. Doing it the
        // other way round would leave the relay reconciling a dangling id per request.
        let proxies: Vec<ProxyPlan> = config
            .proxies
            .iter()
            .filter(|proxy| proxy.enabled)
            .map(proxy_plan)
            .collect();

        let keys: Vec<KeyPlan> = config
            .client_keys
            .iter()
            .filter(|key| key.enabled)
            .map(key_plan)
            .collect();

        let mut providers: Vec<ProviderPlan> = Vec::with_capacity(config.providers.len());
        let mut provider_index: HashMap<&str, u32> = HashMap::with_capacity(config.providers.len());
        let mut disabled_providers: HashSet<&str> = HashSet::new();

        for provider in &config.providers {
            if !provider.enabled {
                disabled_providers.insert(provider.id.as_str());
                continue;
            }
            let index = providers.len() as u32;
            provider_index.insert(provider.id.as_str(), index);

            let mut accounts: Vec<&Account> =
                provider.accounts.iter().filter(|a| a.enabled).collect();
            // A stable sort: priority is the primary key and the authored array order is the
            // tie-break, which is exactly what the panel shows the operator.
            accounts.sort_by_key(|a| a.priority);
            let accounts = accounts
                .into_iter()
                .map(|a| {
                    let person = config
                        .person_for_account(a)
                        .map(|p| p.proxy.as_str())
                        .filter(|proxy| !proxy.is_empty());
                    account_plan(
                        provider.id.as_str(),
                        a,
                        person,
                        provider.effective_windows(a),
                        &provider.model_plans,
                    )
                })
                .collect();

            let mut plan = ProviderPlan {
                id: provider.id.clone(),
                label: provider.label.clone(),
                dialect: provider.dialect,
                base_url: provider.base_url.clone(),
                auth: provider.auth.clone(),
                key_strategy: provider.key_strategy,
                cooldown_scope: provider.cooldown_scope,
                accounts,
                proxy: provider.proxy.as_deref().map(str::to_owned),
                capabilities: provider.capabilities.clone(),
                connect_timeout_ms: provider.connect_timeout_ms,
                ttfb_timeout_ms: provider.ttfb_timeout_ms,
                idle_timeout_ms: provider.idle_timeout_ms,
                total_timeout_ms: provider.total_timeout_ms,
                headers: provider.headers.clone(),
                route_overrides: provider.route_overrides.clone(),
                http2: provider.http2,
                prewarm: provider.prewarm,
                kv_pool_tokens: provider.kv_pool_tokens,
                max_context: provider.max_context,
                max_concurrent: provider.max_concurrent,
                price_per_second: provider.price_per_second,
                // The deployment's declared cap, read from the same `extra["rental"]` record the
                // deployment itself lives in. `None` when the operator declared none; the relay
                // treats that as uncapped.
                monthly_cap_usd: crate::rental_caps::monthly_cap_usd_from_extra(&provider.extra),
                cold_start_ttfb_timeout_ms: provider.cold_start_ttfb_timeout_ms,
                rental: provider.dialect == crate::dialect::Dialect::ModalVllm
                    || provider.extra.contains_key("serve"),
                // Read from the serve record rather than inferred from the dialect: a Kaggle
                // serve is an ordinary OpenAI-dialect provider pointing at a tunnel, so the
                // dialect says nothing about where the machine came from. A Modal provider
                // carries no serve record when it is hand-written, and its dialect is the proof.
                rental_platform: provider
                    .extra
                    .get("serve")
                    .and_then(|serve| serve.get("platform"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        (provider.dialect == crate::dialect::Dialect::ModalVllm)
                            .then(|| "modal".to_owned())
                    }),
                serve: provider.extra.get("serve").cloned(),
                steps: Vec::new(),
                hidden_models: provider
                    .models
                    .iter()
                    .filter(|m| m.hidden)
                    .map(|m| m.id.clone())
                    .collect(),
            };
            let visible: Vec<&ModelEntry> = provider.models.iter().filter(|m| !m.hidden).collect();
            let mut steps = Vec::with_capacity(visible.len());
            for model in &visible {
                steps.push(plan_step(
                    index,
                    &plan,
                    model,
                    config.routing.default_reasoning_level,
                ));
            }
            plan.steps = steps;
            providers.push(plan);
        }

        // Authored providers by id, so a combo's step can find the model entry the operator
        // actually wrote (including its `reasoning_wire` and pricing) without a second lookup
        // structure that could disagree with the one the index was built from.
        let entries: HashMap<&str, &crate::model::Provider> = config
            .providers
            .iter()
            .map(|p| (p.id.as_str(), p))
            .collect();

        let mut combos: Vec<ComboPlan> = Vec::with_capacity(config.combos.len());
        for combo in &config.combos {
            if !combo.enabled {
                continue;
            }
            if combo.steps.len() > u16::MAX as usize {
                return Err(Error::Snapshot(format!(
                    "combo {:?} has {} steps, more than the {} a compiled plan can index",
                    combo.name,
                    combo.steps.len(),
                    u16::MAX
                )));
            }

            // `remap[i]` is where authored step `i` ended up, so hedge participants and
            // stable-fallback references can be rewritten onto the surviving steps.
            let mut remap: Vec<Option<u16>> = vec![None; combo.steps.len()];
            let mut steps: Vec<StepPlan> = Vec::with_capacity(combo.steps.len());
            let mut unknown: Vec<String> = Vec::new();
            let mut expander = ComboExpander {
                config,
                entries: &entries,
                providers: &providers,
                provider_index: &provider_index,
                disabled_providers: &disabled_providers,
                default_level: config.routing.default_reasoning_level,
                chain: vec![combo.name.clone()],
            };

            for (authored_index, step) in combo.steps.iter().enumerate() {
                let before = steps.len();
                expander.add_authored(step, &mut steps, &mut unknown)?;
                if steps.len() > before {
                    // A nested combo can expand to several steps; a hedge participant or stable
                    // fallback that named this authored step follows its first expanded step.
                    remap[authored_index] = Some(before as u16);
                }
            }
            if steps.len() > u16::MAX as usize {
                return Err(Error::Snapshot(format!(
                    "combo {:?} expands to {} steps, more than the {} a compiled plan can index",
                    combo.name,
                    steps.len(),
                    u16::MAX
                )));
            }

            if steps.is_empty() {
                if !unknown.is_empty() {
                    return Err(Error::Snapshot(format!(
                        "combo {:?} has no routable steps: every enabled step references an unknown \
                         provider ({})",
                        combo.name,
                        unknown.join(", ")
                    )));
                }
                // Every step was disabled, or every provider it named is currently disabled.
                // Omit the combo rather than failing the whole compile.
                continue;
            }
            // Some steps are routable, so the combo still works; unknown ones have been dropped and
            // `Config::validate` is the place that reports them to the operator.

            let participants: Vec<u16> = combo
                .hedge
                .resolved_participants(combo.steps.len())
                .into_iter()
                .filter_map(|i| remap.get(i as usize).copied().flatten())
                .collect();
            let on_winner_fail = match &combo.hedge.on_winner_fail {
                WinnerFailMode::StableFallback { step } => {
                    match remap.get(*step as usize).copied().flatten() {
                        Some(remapped) => WinnerFailMode::StableFallback { step: remapped },
                        // The step the fallback pointed at is no longer routable, so the mode
                        // cannot be honoured; fall back to the default rather than dangling.
                        None => WinnerFailMode::default(),
                    }
                }
                other => other.clone(),
            };
            let hedge = HedgePlan {
                enabled: combo.hedge.enabled && participants.len() >= 2,
                participants,
                window_ms: combo.hedge.window_ms,
                winner_metric: combo.hedge.winner_metric,
                on_winner_fail,
                cancel_losers: combo.hedge.cancel_losers,
                loser_grace_ms: combo.hedge.loser_grace_ms,
            };

            let mut plan = ComboPlan {
                id: combo.id.clone(),
                name: combo.name.clone(),
                strategy: combo.strategy,
                steps,
                hedge,
                sticky_success_window_secs: combo.sticky_success_window_secs,
                midstream_policy: combo.midstream_policy,
                max_retries: combo.max_retries,
                retry_delay_ms: combo.retry_delay_ms,
                affinity: combo.affinity,
                compression: combo.compression.clone(),
                system_message: combo.system_message.clone(),
                signature: 0,
            };
            plan.signature = plan_signature(&plan);
            combos.push(plan);
        }

        let aliases = compile_aliases(config)?;

        let mut index_entries: Vec<IndexEntry> = Vec::new();
        for (i, alias) in aliases.iter().enumerate() {
            index_entries.push(IndexEntry {
                key: alias.from.to_ascii_lowercase(),
                rank: RANK_ALIAS,
                target: IndexTarget::Alias { alias: i as u32 },
                next: None,
            });
        }
        for (i, combo) in combos.iter().enumerate() {
            let combo_index = i as u32;
            if !combo.id.as_str().is_empty() {
                index_entries.push(IndexEntry {
                    key: combo.id.as_str().to_ascii_lowercase(),
                    rank: RANK_COMBO_ID,
                    target: IndexTarget::Combo {
                        combo: combo_index,
                        level: None,
                    },
                    next: None,
                });
            }
            if !combo.name.is_empty() {
                index_entries.push(IndexEntry {
                    key: combo.name.to_ascii_lowercase(),
                    rank: RANK_COMBO_NAME,
                    target: IndexTarget::Combo {
                        combo: combo_index,
                        level: None,
                    },
                    next: None,
                });
                // A combo can carry the same `-<level>` suffix a model can, which is how a route
                // is pinned to a tier without editing it: `coding-high` runs `coding` at `high`.
                // A suffix that is not a level name produces nothing here, so an ordinary combo
                // name containing a dash is left exactly as it was.
                for level in LEVEL_SUFFIXES {
                    let Some(level) = ReasoningLevel::parse(level) else {
                        continue;
                    };
                    index_entries.push(IndexEntry {
                        key: format!("{}-{}", combo.name, level.as_str()).to_ascii_lowercase(),
                        rank: RANK_COMBO_NAME,
                        target: IndexTarget::Combo {
                            combo: combo_index,
                            level: Some(level.rank()),
                        },
                        next: None,
                    });
                }
            }
        }
        // Qualified `provider/model` keys, then the level-qualified forms.
        //
        // Order is what encodes precedence, and `link_entries` compares rank rather than insertion
        // order, so these two passes are independent: a model's own id always beats a
        // `base-level` reading of it.
        for (provider_index, provider) in providers.iter().enumerate() {
            for (step_index, step) in provider.steps.iter().enumerate() {
                // An exact model id runs at the tier its own name ends in when that tier is one it
                // offers, and otherwise at its default. The distinction matters for a model called
                // `gemini-3.8-flash-low`: the trailing `low` is part of the id *and* names the tier
                // it should run at, and resolving it must not be reported as a substitution.
                let level = level_suffix(&step.model)
                    .filter(|level| step.supports_level(*level))
                    .unwrap_or_else(|| {
                        ReasoningLevel::from_u8(step.default_level).unwrap_or(ReasoningLevel::None)
                    });
                index_entries.push(IndexEntry {
                    key: format!("{}/{}", provider.id.as_str(), step.model).to_ascii_lowercase(),
                    rank: RANK_QUALIFIED,
                    target: IndexTarget::Step {
                        provider: provider_index as u32,
                        step: step_index as u32,
                        level: level.rank(),
                        requested: level.rank(),
                    },
                    next: None,
                });
            }
        }
        for (provider_index, provider) in providers.iter().enumerate() {
            for (step_index, step) in provider.steps.iter().enumerate() {
                let prefix = format!("{}/", provider.id.as_str());
                // A real model id that merely *ends* in a level word is not also a `base-level`
                // name for a shorter model. `antigravity/gemini-3.8-flash-low` is a model; it must
                // not shadow anything, and the model it would otherwise be read as
                // (`gemini-3.8-flash`) is a different, real model that has its own entries.
                if level_suffix(&step.model).is_some() {
                    continue;
                }
                for level in LEVEL_SUFFIXES {
                    let Some(level) = ReasoningLevel::parse(level) else {
                        continue;
                    };
                    let offered = step.supports_level(level);
                    index_entries.push(IndexEntry {
                        key: format!("{prefix}{}-{}", step.model, level.as_str())
                            .to_ascii_lowercase(),
                        rank: RANK_QUALIFIED_LEVEL,
                        // An out-of-range level reroutes to the model's highest available one
                        // rather than failing; the flag the relay reports comes from comparing
                        // `target.level` with what the name asked for, so nothing extra is stored.
                        target: IndexTarget::Step {
                            provider: provider_index as u32,
                            step: step_index as u32,
                            level: if offered {
                                level.rank()
                            } else {
                                // Out of range reroutes to the highest available level. A model
                                // reporting no levels at all reroutes to `none`, which sends no
                                // reasoning fragment rather than inventing support.
                                highest_rank(step.levels)
                            },
                            requested: level.rank(),
                        },
                        next: None,
                    });
                }
            }
        }
        // There is deliberately **no** bare-model pass. Feature 3 removed the bare-id fallback:
        // a name with no provider prefix resolves only as an alias or a combo, because the old
        // fallback made two providers offering one model id resolve by configured order — a
        // routing decision nobody wrote down. The error a miss returns says exactly this.

        let mut snapshot = RoutingSnapshot {
            digest,
            built_at,
            routing_defaults: config.routing.defaults.clone(),
            providers,
            combos,
            aliases,
            keys,
            proxies,
            proxy_strategy: config.proxy_strategy,
            index: HashMap::new(),
            index_entries,
        };
        snapshot.link_entries()?;
        Ok(snapshot)
    }

    /// The routing digest this snapshot was compiled from.
    ///
    /// Equal to [`Config::routing_digest`] of the configuration that produced it.
    pub fn digest(&self) -> u64 {
        self.digest
    }

    /// When the compiler ran.
    pub fn built_at(&self) -> Millis {
        self.built_at
    }

    /// The fallback model defaults for unsupported request modalities.
    pub fn routing_defaults(&self) -> &crate::config::RoutingDefaults {
        &self.routing_defaults
    }

    /// The compiled providers, in configured order.
    pub fn providers(&self) -> &[ProviderPlan] {
        &self.providers
    }

    /// The compiled combos, in configured order.
    pub fn combos(&self) -> &[ComboPlan] {
        &self.combos
    }

    /// The compiled aliases, each already flattened to its final target.
    pub fn aliases(&self) -> &[AliasPlan] {
        &self.aliases
    }

    /// The enabled client keys with their rolling quota windows compiled in.
    ///
    /// The relay matches a presented key by comparing its hash against these plans, so the order is
    /// the configured order and nothing here is sorted: key counts are small and a linear scan over
    /// a handful of constant-time comparisons is cheaper than a second hash index maintained in two
    /// places.
    pub fn keys(&self) -> &[KeyPlan] {
        &self.keys
    }

    /// The proxies the relay may dial, in configured order.
    pub fn proxies(&self) -> &[ProxyPlan] {
        &self.proxies
    }

    /// How a provider or account with no override picks a proxy.
    pub fn proxy_strategy(&self) -> ProxyStrategy {
        self.proxy_strategy
    }

    /// A proxy by id, for a caller holding a compiled [`ProviderPlan::proxy`] or
    /// [`AccountPlan::proxy`].
    ///
    /// This is a linear scan on purpose: the proxy list is a handful of entries, and an id index
    /// would be one more thing to keep consistent across encode and decode for no measurable gain.
    pub fn proxy(&self, id: &str) -> Option<&ProxyPlan> {
        self.proxies.iter().find(|proxy| proxy.id == id)
    }

    /// Resolve a requested model name to a combo, if one matches.
    ///
    /// This is [`RoutingSnapshot::resolve`] restricted to the combo case, for callers that
    /// genuinely only handle combos. A direct provider/model hit returns `None` here; use `resolve`
    /// to see it.
    pub fn lookup(&self, requested: &str) -> Option<&ComboPlan> {
        match self.resolve(requested) {
            Resolution::Combo { plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// Resolve a requested model name.
    ///
    /// The order is fixed and deliberate and lives entirely in the compiled index: a user alias,
    /// then a combo id, then a combo name (optionally with a `-<level>` suffix), then
    /// `provider/model` (optionally with a `-<level>` suffix, with the model's own id winning over
    /// the suffix reading), and finally a bare model id. The alias step is flattened at compile
    /// time, so at most one extra hop is ever taken here; the loop bound is purely a guard against
    /// a snapshot built by something that did not flatten.
    ///
    /// Matching is ASCII-case-insensitive. Model ids and provider slugs are ASCII by construction,
    /// and folding only ASCII keeps this allocation-free on the hot path.
    ///
    /// A miss carries a reason (see [`Resolution::NotFound`]), because "nothing matched" is not
    /// actionable when the operator typed a bare model id that used to work.
    pub fn resolve(&self, requested: &str) -> Resolution<'_> {
        let mut key = requested;
        for _ in 0..=MAX_ALIAS_HOPS {
            match self.lookup_target(key) {
                Some(IndexTarget::Alias { alias }) => match self.aliases.get(*alias as usize) {
                    Some(plan) => key = plan.to.as_str(),
                    None => {
                        return Resolution::not_found(format!(
                            "alias {requested:?} points at a target this snapshot does not carry"
                        ))
                    }
                },
                Some(IndexTarget::Combo { combo, level }) => {
                    return match self.combos.get(*combo as usize) {
                        Some(plan) => Resolution::Combo {
                            plan,
                            level: *level,
                        },
                        None => Resolution::not_found(format!(
                            "combo index {combo} is out of range for this snapshot"
                        )),
                    }
                }
                Some(IndexTarget::Step {
                    provider,
                    step,
                    level,
                    requested: asked,
                }) => {
                    return match self
                        .providers
                        .get(*provider as usize)
                        .and_then(|p| p.steps.get(*step as usize))
                    {
                        Some(plan) => Resolution::Direct {
                            step: plan,
                            level: *level,
                            substituted: level != asked,
                        },
                        None => Resolution::not_found(format!(
                            "the model table moved under {requested:?}; reload the snapshot"
                        )),
                    }
                }
                None => return Resolution::not_found(self.explain_miss(requested)),
            }
        }
        Resolution::not_found(format!(
            "alias {requested:?} does not resolve: its chain is longer than the {MAX_ALIAS_HOPS} \
             hops a compiled snapshot allows"
        ))
    }

    /// Why a name matched nothing, phrased for the operator who typed it.
    ///
    /// The distinctions matter because the three cases need different fixes: a name with no
    /// provider prefix is now an error by design (Feature 3 removed the bare-id fallback), an
    /// unknown provider is a typo in the prefix, and a known provider with an unknown model is a
    /// typo in the model or a model that was never synced.
    fn explain_miss(&self, requested: &str) -> String {
        match requested.split_once('/') {
            None => format!(
                "no combo, alias or model matches {requested:?}. A name with no provider prefix \
                 must be a combo or an alias; a model is addressed as provider/model, optionally \
                 with a -<level> suffix such as {requested}-high."
            ),
            Some((provider, rest)) => {
                if let Some(hidden) = self.hidden_model_named(provider, rest) {
                    // A hidden model is not a missing one, and telling the operator it does not
                    // exist sends them to sync models that are already there. The fix is one
                    // checkbox, so say that instead.
                    format!(
                        "provider {provider:?} has a model {hidden:?}, but it is hidden: show it in \
                         the provider's model list to route to it"
                    )
                } else if self.providers.iter().any(|p| p.id.as_str() == provider) {
                    // Naming a *level* that the model does not offer is not a miss: those keys are
                    // indexed against the model's highest level. So the only way to get here with a
                    // known provider is a genuine model miss, and naming the closest candidate
                    // would be a guess this code deliberately does not make.
                    format!(
                        "provider {provider:?} exists but does not offer a model matching {rest:?}"
                    )
                } else {
                    format!(
                        "unknown provider {provider:?} in {requested:?}; configured providers are {}",
                        self.provider_ids()
                    )
                }
            }
        }
    }

    /// The hidden model id `name` would have matched, if any.
    ///
    /// `name` may carry a `-<level>` suffix, because that is how a request pins a tier, so the
    /// suffix is stripped before the comparison when it names a level. Matching is exact and
    /// case-sensitive, like the routing index: a near miss is still a miss and must say so.
    fn hidden_model_named(&self, provider: &str, name: &str) -> Option<String> {
        let plan = self.providers.iter().find(|p| p.id.as_str() == provider)?;
        let base = match level_suffix(name) {
            Some(_) => name.rsplit_once('-').map(|(base, _)| base).unwrap_or(name),
            None => name,
        };
        plan.hidden_models
            .iter()
            .find(|hidden| hidden.as_str() == base)
            .cloned()
    }

    /// The configured provider ids, comma-separated, for a miss message.
    fn provider_ids(&self) -> String {
        if self.providers.is_empty() {
            return "none (no provider is enabled)".to_string();
        }
        self.providers
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Encode to the on-disk frame.
    ///
    /// Encoding is deterministic for a given snapshot: the same table produces the same bytes, so
    /// a snapshot can be compared byte-for-byte across machines. The body is one serde JSON
    /// document of the compiled plans ([`SnapshotBody`]); the 32-byte header frame — magic,
    /// version, routing digest, payload length, checksum — is unchanged from the hand-rolled
    /// codec this replaced, because it is the part another process ([`verify_header`]) reads
    /// without decoding.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let body = SnapshotBody {
            built_at: self.built_at,
            routing_defaults: SnapshotDefaults {
                image: self.routing_defaults.image.clone(),
                audio: self.routing_defaults.audio.clone(),
                video: self.routing_defaults.video.clone(),
                pdf: self.routing_defaults.pdf.clone(),
                file: self.routing_defaults.file.clone(),
            },
            providers: self.providers.clone(),
            combos: self.combos.clone(),
            aliases: self.aliases.clone(),
            keys: self.keys.clone(),
            proxies: self.proxies.clone(),
            proxy_strategy: self.proxy_strategy,
            index_entries: self.index_entries.clone(),
        };
        let payload = serde_json::to_vec(&body)
            .map_err(|e| Error::Snapshot(format!("a compiled plan cannot be encoded: {e}")))?;
        if u32::try_from(payload.len()).is_err() {
            return Err(Error::Snapshot(
                "snapshot payload exceeds the 4 GiB the frame can address".into(),
            ));
        }
        Ok(assemble(self.digest, &payload))
    }

    /// Decode from the on-disk frame.
    ///
    /// Every read is bounds-checked, so malformed input produces an `Error::Snapshot` and never a
    /// panic: a wrong magic, an unknown version, a short read, a bad checksum, trailing bytes or
    /// a payload that is not the expected JSON document are each reported distinctly. The lookup
    /// index itself is **not** persisted — [`Self::link_entries`] rebuilds the hash buckets and
    /// chains from the entry list, which is the single place that invariant is established.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let (_version, digest) = verify_header(bytes)?;
        let payload_len = read_u32_at(bytes, 20)? as usize;
        let payload = bytes
            .get(HEADER_LEN..HEADER_LEN + payload_len)
            .ok_or_else(|| {
                Error::Snapshot(
                    "snapshot is truncated: the header declares more payload than is present"
                        .into(),
                )
            })?;

        let body: SnapshotBody = serde_json::from_slice(payload).map_err(|e| {
            Error::Snapshot(format!(
                "snapshot payload is not a valid compiled plan: {e}"
            ))
        })?;

        let mut snapshot = RoutingSnapshot {
            digest,
            built_at: body.built_at,
            routing_defaults: crate::config::RoutingDefaults {
                image: body.routing_defaults.image,
                audio: body.routing_defaults.audio,
                video: body.routing_defaults.video,
                pdf: body.routing_defaults.pdf,
                file: body.routing_defaults.file,
                extra: Default::default(),
            },
            providers: body.providers,
            combos: body.combos,
            aliases: body.aliases,
            keys: body.keys,
            proxies: body.proxies,
            proxy_strategy: body.proxy_strategy,
            index: HashMap::new(),
            index_entries: body.index_entries,
        };
        snapshot.link_entries()?;
        Ok(snapshot)
    }

    /// Write the frame atomically: a sibling temporary file, `fsync`, then rename.
    ///
    /// The relay may be reading this path at any moment, so a partially written file is never
    /// allowed to be visible. On any failure the temporary file is removed rather than left for the
    /// next start to trip over.
    pub fn write_to(&self, path: &Path) -> Result<()> {
        let bytes = self.encode()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    Error::Snapshot(format!("cannot create {}: {e}", parent.display()))
                })?;
            }
        }
        let temp = temp_sibling(path);
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temp, path)
        })();
        match result {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = std::fs::remove_file(&temp);
                Err(Error::Snapshot(format!(
                    "cannot write snapshot {}: {e}",
                    path.display()
                )))
            }
        }
    }

    /// Load and decode a snapshot from a file.
    pub fn load_from(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|e| {
            // An absent file is a distinct case from an unreadable one, and callers act on the
            // difference: the first run of a process that has never compiled a snapshot is not an
            // error, while a file that exists and cannot be read is something an operator should
            // know about. Collapsing both into one variant made "compile me a fresh one" impossible
            // to express, which is how a relay ends up unable to start on a fresh install.
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NotFound(format!("no snapshot at {}", path.display()))
            } else {
                Error::Snapshot(format!("cannot read snapshot {}: {e}", path.display()))
            }
        })?;
        Self::decode(&bytes)
    }

    /// Look up one key in the index, applying precedence and verifying collisions by full string.
    ///
    /// The chain walk is bounded by the number of entries, so a snapshot whose `next` pointers were
    /// built wrongly (or a hand-edited in-memory table) cannot hang a request.
    fn lookup_target(&self, requested: &str) -> Option<&IndexTarget> {
        let hash = fnv1a64_lower_ascii(requested.as_bytes());
        let mut cursor = *self.index.get(&hash)?;
        let mut best: Option<&IndexEntry> = None;
        let mut budget = self.index_entries.len() + 1;
        while budget > 0 {
            budget -= 1;
            let entry = match self.index_entries.get(cursor as usize) {
                Some(entry) => entry,
                None => break,
            };
            if entry.key.eq_ignore_ascii_case(requested) {
                let better = match best {
                    Some(current) => entry.rank < current.rank,
                    None => true,
                };
                if better {
                    best = Some(entry);
                }
            }
            match entry.next {
                Some(next) if (next as usize) < self.index_entries.len() => cursor = next,
                _ => break,
            }
        }
        best.map(|entry| &entry.target)
    }

    /// Rebuild the hash bucket heads and `next` chains from `index_entries`.
    ///
    /// Entries are linked in vector order, each becoming the new head of its bucket. This is the
    /// single place the index invariant is established, which is why `encode` need not persist the
    /// chain: decoding the same entry order reproduces it exactly.
    fn link_entries(&mut self) -> Result<()> {
        self.index.clear();
        for i in 0..self.index_entries.len() {
            let target = self.index_entries[i].target.clone();
            self.validate_target(&target)?;
            if self.index_entries[i].rank > RANK_MAX {
                return Err(Error::Snapshot(format!(
                    "snapshot lookup entry {i} has unknown precedence rank {}",
                    self.index_entries[i].rank
                )));
            }
            let hash = fnv1a64_lower_ascii(self.index_entries[i].key.as_bytes());
            let next = self.index.get(&hash).copied();
            self.index_entries[i].next = next;
            self.index.insert(hash, i as u32);
        }
        Ok(())
    }

    /// Reject an index target that points at a structure which does not exist.
    fn validate_target(&self, target: &IndexTarget) -> Result<()> {
        match target {
            IndexTarget::Alias { alias } => {
                if *alias as usize >= self.aliases.len() {
                    return Err(Error::Snapshot(format!(
                        "snapshot lookup entry points at alias {alias}, but only {} aliases exist",
                        self.aliases.len()
                    )));
                }
            }
            IndexTarget::Combo { combo, .. } => {
                if *combo as usize >= self.combos.len() {
                    return Err(Error::Snapshot(format!(
                        "snapshot lookup entry points at combo {combo}, but only {} combos exist",
                        self.combos.len()
                    )));
                }
            }
            IndexTarget::Step { provider, step, .. } => {
                let plan = self.providers.get(*provider as usize).ok_or_else(|| {
                    Error::Snapshot(format!(
                        "snapshot lookup entry points at provider {provider}, but only {} providers \
                         exist",
                        self.providers.len()
                    ))
                })?;
                if *step as usize >= plan.steps.len() {
                    return Err(Error::Snapshot(format!(
                        "snapshot lookup entry points at step {step} of provider {provider}, which \
                         has only {} steps",
                        plan.steps.len()
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Validate a frame's magic, version, length and checksum and return `(version, digest)`.
///
/// This exists so a relay can decide whether a file is worth [`RoutingSnapshot::decode`]ing at all
/// — for example to skip a reload whose digest is already installed — without building the
/// snapshot. It does hash the payload, because the checksum is the only thing that distinguishes a
/// truncated file from a valid one; what it avoids is allocating the snapshot's owned structures.
pub fn verify_header(bytes: &[u8]) -> Result<(u32, u64)> {
    if bytes.len() < SNAPSHOT_MAGIC.len() {
        return Err(Error::Snapshot(format!(
            "snapshot is truncated: {} bytes, too few for the {} magic bytes",
            bytes.len(),
            SNAPSHOT_MAGIC.len()
        )));
    }
    if bytes[..SNAPSHOT_MAGIC.len()] != SNAPSHOT_MAGIC {
        return Err(Error::Snapshot(
            "snapshot magic bytes do not match: this is not a compiled routing snapshot".into(),
        ));
    }
    if bytes.len() < HEADER_LEN {
        return Err(Error::Snapshot(format!(
            "snapshot is truncated: {} bytes, too few for the {HEADER_LEN}-byte header",
            bytes.len()
        )));
    }

    let version = read_u32_at(bytes, 8)?;
    if version != SNAPSHOT_VERSION {
        return Err(Error::Snapshot(format!(
            "snapshot version {version} is not understood; this binary speaks version \
             {SNAPSHOT_VERSION}"
        )));
    }
    let digest = read_u64_at(bytes, 12)?;
    let payload_len = read_u32_at(bytes, 20)? as usize;
    let expected = HEADER_LEN.checked_add(payload_len).ok_or_else(|| {
        Error::Snapshot("snapshot payload length overflows the address space".into())
    })?;
    if bytes.len() < expected {
        return Err(Error::Snapshot(format!(
            "snapshot is truncated: the header declares a {payload_len}-byte payload ({expected} \
             bytes total) but only {} bytes are present",
            bytes.len()
        )));
    }
    if bytes.len() > expected {
        return Err(Error::Snapshot(format!(
            "snapshot has {} trailing bytes after its {payload_len}-byte payload",
            bytes.len() - expected
        )));
    }

    let stored = read_u64_at(bytes, 24)?;
    let actual = checksum(version, digest, &bytes[HEADER_LEN..expected]);
    if stored != actual {
        return Err(Error::Snapshot(format!(
            "snapshot checksum mismatch: the header claims {stored:#018x} but the payload hashes to \
             {actual:#018x}"
        )));
    }
    Ok((version, digest))
}

/// Build a complete frame around an already-encoded payload.
fn assemble(digest: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&SNAPSHOT_MAGIC);
    out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    out.extend_from_slice(&digest.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum(SNAPSHOT_VERSION, digest, payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// FNV-1a over `version || digest || payload`.
///
/// Folding the version and digest in means a corrupted header is caught by the same check that
/// catches a corrupted payload, so `verify_header` can trust everything it returns.
fn checksum(version: u32, digest: u64, payload: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let version_bytes = version.to_le_bytes();
    let digest_bytes = digest.to_le_bytes();
    let mut hash = OFFSET;
    for chunk in [&version_bytes[..], &digest_bytes[..], payload] {
        for &byte in chunk {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(PRIME);
        }
    }
    hash
}

///
/// The hot path calls this with the requested key, and compile/decode fold keys with the same ASCII
/// rule, so the hashes agree. Full Unicode case folding is deliberately not used: model ids and
/// provider slugs are ASCII, and allocating a `String` per request to handle a case that cannot
/// occur would defeat the point of a compiled table.
fn fnv1a64_lower_ascii(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for &byte in bytes {
        hash ^= byte.to_ascii_lowercase() as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Read a little-endian `u32` at a fixed offset without ever panicking.
fn read_u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| Error::Snapshot("snapshot offset overflow".into()))?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        Error::Snapshot(format!(
            "snapshot is truncated: {end} bytes are needed to read a u32 at offset {offset}, but \
             only {} are present",
            bytes.len()
        ))
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Read a little-endian `u64` at a fixed offset without ever panicking.
fn read_u64_at(bytes: &[u8], offset: usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| Error::Snapshot("snapshot offset overflow".into()))?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        Error::Snapshot(format!(
            "snapshot is truncated: {end} bytes are needed to read a u64 at offset {offset}, but \
             only {} are present",
            bytes.len()
        ))
    })?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

/// A sibling path used for the atomic write, unique per process.
fn temp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "snapshot".to_string());
    // The counter keeps two writes from threads of one process off the same temporary file.
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp_name = format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    }
}

/// Build a compiled account from the authored one.
///
/// The credential reference is resolved here, once: an explicit `secret_ref` is kept, an account
/// with no OAuth reference falls back to the conventional [`account_secret_id`] vault path, and an
/// OAuth account keeps only its metadata reference. The relay opens the vault after resolving its
/// metadata record; this module only handles ids.
///
/// `windows` is the account's **effective** quota declaration — its own if it wrote any, otherwise
/// the provider's — so that resolution happens once, here, rather than on every request.
fn account_plan(
    provider_id: &str,
    account: &Account,
    person_proxy: Option<&str>,
    windows: &[crate::model::QuotaWindow],
    provider_plans: &[crate::model::ModelPlan],
) -> AccountPlan {
    let secret_ref = match &account.secret_ref {
        Some(explicit) => Some(explicit.clone()),
        None if account.oauth_ref.is_none() => {
            Some(account_secret_id(provider_id, account.id.as_str()))
        }
        None => None,
    };
    let oauth_ref = account.oauth_ref.as_ref().map(|id| id.as_str().to_string());
    AccountPlan {
        id: account.id.clone(),
        label: account.label.clone(),
        secret_ref,
        oauth_ref,
        priority: account.priority,
        weight: account.weight,
        max_concurrent: account.max_concurrent,
        models_allow: account.models_allow.clone(),
        models_deny: account.models_deny.clone(),
        // The authored config names a plan by id; resolve it to the plan's model set here,
        // once, so the relay never walks the provider's plan list on the request path. An
        // account naming an unknown plan compiles to no gate: the config validator reports
        // the dangling reference, and refusing to route an entire account over a typo would
        // turn a warning into an outage.
        plan_models: account
            .model_plan
            .as_deref()
            .and_then(|plan_id| provider_plans.iter().find(|p| p.id == plan_id))
            .map(|plan| plan.models.clone()),
        // The account's own choice wins; otherwise the person it is tagged for decides, which is
        // what makes tagging an account enough to send it through that person's machine. A proxy
        // id that is missing or disabled resolves to a direct connection at request time, so a
        // person whose machine is off costs their accounts their egress, not their requests.
        proxy: account
            .proxy
            .clone()
            .or_else(|| person_proxy.map(str::to_owned)),
        placeholders: account
            .placeholders
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        credit_cents: account.credit_usd.map(cents_from_usd),
        // Only windows that can actually stop an account are compiled: an inert window is dead
        // weight on the hot path, and a window with no positive length has no interval to count
        // over — the configuration validator already refuses it, but a hand-built `Config` gets
        // the same treatment here rather than an infinite one.
        quota: windows
            .iter()
            .filter(|window| window.seconds > 0 && window.constrains())
            .cloned()
            .collect(),
        billing_plan: account.billing_plan,
        model_billing: account.model_billing.clone(),
    }
}

/// Round a dollar amount to whole cents.
///
/// `as u64` saturates and a negative value was already refused by validation, but `.max(0.0)`
/// keeps a plan compiled from a hand-built config from wrapping; the relay treats the result as
/// "unknown" only when the operator declared nothing at all.
fn cents_from_usd(usd: f64) -> u64 {
    (usd * 100.0).round().max(0.0) as u64
}

/// Build a proxy plan without its disabled configuration metadata.
fn proxy_plan(proxy: &ProxyConfig) -> ProxyPlan {
    ProxyPlan {
        id: proxy.id.clone(),
        label: proxy.label.clone(),
        url: proxy.url.clone(),
        username: proxy.username.clone(),
        secret_ref: proxy.secret_ref.clone(),
        priority: proxy.priority,
    }
}

/// Build a client-key plan, preserving the three authored optional windows verbatim.
///
/// In particular, an explicit all-zero window is retained rather than collapsed to `None`: the
/// authored config distinguishes an absent window from an explicit window whose dimensions are
/// uncapped, and a compiled representation should not erase that distinction.
fn key_plan(key: &ClientKey) -> KeyPlan {
    KeyPlan {
        id: key.id.clone(),
        label: key.label.clone(),
        key_hash: key.key_hash.clone(),
        prefix: key.prefix.clone(),
        allow_models: key.allow_models.clone(),
        allow_routes: key.allow_routes.clone(),
        limit_requests: key.limit_requests,
        limits: key.limits,
    }
}

/// Expands one combo's authored steps into the flat step list the relay executes.
///
/// A step may name a provider/model pair or another combo. A combo target is spliced in place: the
/// nested combo contributes its enabled steps, in its own order, and the outer combo keeps its
/// strategy, hedge, retries and compression. Expansion is recursive, so a combo can be assembled
/// from smaller routes; [`Self::chain`] makes a loop an error naming the chain instead of a
/// request that never terminates.
struct ComboExpander<'a> {
    config: &'a Config,
    entries: &'a HashMap<&'a str, &'a Provider>,
    providers: &'a [ProviderPlan],
    provider_index: &'a HashMap<&'a str, u32>,
    disabled_providers: &'a HashSet<&'a str>,
    default_level: ReasoningLevel,
    /// Names of the combos currently being expanded, outermost first.
    chain: Vec<String>,
}

impl ComboExpander<'_> {
    /// Append the steps `step` contributes, returning whether it contributed any.
    fn add_authored(
        &mut self,
        step: &ComboStep,
        out: &mut Vec<StepPlan>,
        unknown: &mut Vec<String>,
    ) -> Result<bool> {
        if !step.enabled {
            return Ok(false);
        }
        if let Some(target) = &step.combo {
            return self.add_combo_target(target, out, unknown);
        }
        match self.provider_index.get(step.provider.as_str()) {
            Some(&provider) => {
                let plan = &self.providers[provider as usize];
                // The entry comes from the authored configuration rather than from the compiled
                // plan, so a combo step is built from exactly the same metadata a direct
                // `provider/model` request is, with no second derivation to drift.
                let entry = self
                    .entries
                    .get(step.provider.as_str())
                    .and_then(|source| {
                        source
                            .models
                            .iter()
                            .find(|m| m.id.eq_ignore_ascii_case(&step.model))
                    })
                    .unwrap_or(&UNKNOWN_MODEL);
                // A step may pin its own tier; otherwise the routing default applies.
                // `plan_step` clamps a level the model does not offer to the model's highest one,
                // so an over-asked level degrades instead of failing.
                let mut planned = plan_step(
                    provider,
                    plan,
                    entry,
                    step.level.unwrap_or(self.default_level),
                );
                if planned.model.is_empty() {
                    planned.model = step.model.clone();
                }
                planned.accounts = self.resolve_accounts(step, plan);
                out.push(planned);
                Ok(true)
            }
            None => {
                if !self.disabled_providers.contains(step.provider.as_str()) {
                    unknown.push(step.provider.as_str().to_string());
                }
                Ok(false)
            }
        }
    }

    /// Resolve a step's authored account selectors against the provider's compiled accounts.
    ///
    /// `None` means the step names no selection and every account may serve it. Otherwise the
    /// result is the ids of the accounts the selectors name, in the provider's own order — which is
    /// priority order, so the relay's existing ranking still decides among them.
    ///
    /// The selectors are matched against the *authored* accounts rather than the compiled ones
    /// because a tag lives on the account and the compiled plan carries only what the request path
    /// needs. A selector that names only disabled accounts therefore resolves to an empty list: the
    /// operator asked for those accounts and they are not available, which is a step that cannot
    /// serve rather than a step that quietly serves from everyone.
    fn resolve_accounts(&self, step: &ComboStep, plan: &ProviderPlan) -> Option<Vec<AccountId>> {
        if step.accounts.is_empty() {
            return None;
        }
        let authored = self.config.provider(step.provider.as_str());
        let mut selected = Vec::new();
        for account in &plan.accounts {
            let source = authored.and_then(|provider| {
                provider
                    .accounts
                    .iter()
                    .find(|candidate| candidate.id == account.id)
            });
            let named = step.accounts.iter().any(|selector| match source {
                Some(source) => crate::model::account_selector_matches(selector, source),
                // A compiled account with no authored counterpart cannot happen, but matching on
                // the id alone keeps the resolution total rather than silently selecting nothing.
                None => account.id.as_str() == selector.trim(),
            });
            if named {
                selected.push(account.id.clone());
            }
        }
        Some(selected)
    }

    fn add_combo_target(
        &mut self,
        target: &str,
        out: &mut Vec<StepPlan>,
        unknown: &mut Vec<String>,
    ) -> Result<bool> {
        let Some(nested) = self.config.combo(target) else {
            return Err(Error::Snapshot(format!(
                "combo step routes to unknown combo {target:?}"
            )));
        };
        // A disabled combo is not routable at all, so it contributes nothing; the outer combo
        // either keeps its other steps or is omitted by the caller as unroutable.
        if !nested.enabled {
            return Ok(false);
        }
        if self.chain.iter().any(|name| name == &nested.name) {
            let mut chain = self.chain.clone();
            chain.push(nested.name.clone());
            return Err(Error::Snapshot(format!(
                "combo routing loop: {}",
                chain.join(" -> ")
            )));
        }
        self.chain.push(nested.name.clone());
        let before = out.len();
        for step in &nested.steps {
            self.add_authored(step, out, unknown)?;
        }
        self.chain.pop();
        Ok(out.len() > before)
    }
}

/// Build a step from an already-compiled provider.
///
/// Everything except the model's own metadata and the provider index is copied from the provider,
/// so the encoded frame carries one copy of each base URL and timeout rather than one per model.
fn plan_step(
    index: u32,
    provider: &ProviderPlan,
    model: &ModelEntry,
    default_reasoning_level: ReasoningLevel,
) -> StepPlan {
    let levels = effective_levels(model, provider);
    let modalities = effective_modalities(model);
    // The default has to be a level the model actually offers, or the snapshot would carry a step
    // whose own default it does not support — and the decoder rejects exactly that, because it
    // would be a step that emits a fragment the model never agreed to.
    //
    // Two cases are worth naming. A model with **no** levels at all gets `none`, which emits no
    // fragment: a fabricated `high` on a model that never advertised reasoning is the kind of
    // invented capability this project refuses to show. A model that offers levels but not the
    // configured default gets its **highest** one, which is the same substitution rule an
    // out-of-range `-<level>` suffix follows.
    let default_level = if levels == 0 {
        ReasoningLevel::None
    } else {
        let configured = model.default_level(default_reasoning_level);
        if levels & (1u32 << configured.rank()) != 0 {
            configured
        } else {
            ReasoningLevel::from_u8(highest_rank(levels)).unwrap_or(ReasoningLevel::None)
        }
    };
    StepPlan {
        provider_index: index,
        provider_id: provider.id.clone(),
        model: model.id.clone(),
        dialect: provider.dialect,
        auth: provider.auth.clone(),
        base_url: provider.base_url.clone(),
        connect_timeout_ms: provider.connect_timeout_ms,
        ttfb_timeout_ms: provider.ttfb_timeout_ms,
        idle_timeout_ms: provider.idle_timeout_ms,
        total_timeout_ms: provider.total_timeout_ms,
        level: default_level.rank(),
        levels,
        default_level: default_level.rank(),
        reasoning_json: reasoning_fragments(provider.dialect, model, levels),
        input_modalities: modalities,
        pricing: model.pricing.clone(),
        max_output_tokens: model.max_output_tokens.or_else(|| {
            // The catalog knows the upstream's output ceiling for many models (including ones
            // whose API listing omits it, e.g. agnes). Without it the relay cannot clamp a
            // client's `max_tokens` and the upstream refuses the request with a 400.
            crate::catalog::catalog().model_max_output_tokens(provider.id.as_str(), &model.id)
        }),
        // A direct `provider/model` resolution has no authored step and therefore no selection;
        // `add_authored` fills this in for a combo step.
        accounts: None,
        // Hand-authored request fields survive into the plan as an encoded string so the relay
        // merges them without holding a reference to the model entry that produced them. Only an
        // object is useful: a scalar override has no key to merge under, so anything else is
        // dropped here and reported by the validator rather than silently ignored on the wire.
        request_overrides: model
            .request_overrides
            .as_ref()
            .and_then(|map| serde_json::to_string(&map).ok()),
        context_length: provider
            .max_context
            .and_then(|context| u32::try_from(context).ok())
            .or(model.context_length)
            .or_else(|| {
                crate::catalog::catalog().model_context_length(provider.id.as_str(), &model.id)
            }),
    }
}

/// The levels a model offers, as a bitmask.
///
/// The precedence lives in [`crate::model::effective_reasoning_levels`] so the panel, the validator
/// and this compiler cannot disagree about it: the operator's explicit list wins, then the bundled
/// provider catalogue, then the dialect's own list when the model or provider declares reasoning
/// support. That function also caps the result to what the dialect can put on the wire, which is
/// why a stale `max` on an OpenAI-shaped provider never becomes an offered tier here even before
/// validation has had a chance to report it.
fn effective_levels(model: &ModelEntry, provider: &ProviderPlan) -> u32 {
    crate::model::effective_reasoning_levels(
        provider.id.as_str(),
        provider.dialect,
        &provider.capabilities,
        model,
    )
    .iter()
    .fold(0u32, |mask, level| mask | (1u32 << level.rank()))
}

/// The input modalities a model accepts, as a bitmask over `InputModality`'s discriminant.
///
/// Text is always accepted: a model that could not take text is not a chat model, and the
/// rewritten-on-unsupported-input path depends on there being one type that always works.
///
/// When the operator has declared nothing, **every** modality is on. Most providers never
/// report `input_modalities` at all, and deriving text-only (or text+image from a `Vision`
/// capability) turned that missing report into a refusal the upstream never issued. The
/// request is sent and the upstream's own answer is the verdict: if it rejects the image,
/// that failure — not a router guess — is what says the model does not support it. An
/// explicit declaration is the only thing that turns a modality off, and it is what the
/// modality-fallback rewrite keys off.
fn effective_modalities(model: &ModelEntry) -> u32 {
    let declared = |modalities: &[InputModality]| {
        modalities
            .iter()
            .fold(1u32 << InputModality::Text.as_u8(), |mask, modality| {
                mask | (1u32 << modality.as_u8())
            })
    };
    if !model.input_modalities.is_empty() {
        return declared(&model.input_modalities);
    }
    InputModality::ALL
        .iter()
        .fold(0u32, |mask, modality| mask | (1u32 << modality.as_u8()))
}

/// The per-level reasoning fragment for a step, indexed by level rank.
///
/// A per-model `reasoning_wire` entry replaces the dialect default **wholesale** for that level;
/// this is why the result is a table of encoded JSON strings rather than a merge performed later.
/// Encoding is fallible in principle (a serialiser can fail on an unrepresentable float) and
/// infallible for the fragments this module can produce, so a failure is reported by sending
/// nothing for that level rather than by failing the whole compile — the same "never invent a
/// capability" rule applies in reverse: never invent a fragment either.
fn reasoning_fragments(dialect: Dialect, model: &ModelEntry, levels: u32) -> [Option<String>; 8] {
    let mut out: [Option<String>; 8] = Default::default();
    for level in ReasoningLevel::ALL {
        if levels & (1u32 << level.rank()) == 0 {
            continue;
        }
        let mut fragment = match model
            .reasoning_wire
            .as_ref()
            .and_then(|map| map.get(&level))
        {
            // An explicit `null` in `reasoning_wire` is the operator saying "send nothing here",
            // which is a different statement from "no opinion" and must survive as one.
            Some(value) if value.is_null() => None,
            Some(value) => Some(value.clone()),
            None => dialect_reasoning_fragment(dialect, level),
        };
        // A budget larger than the model can emit is a request the upstream refuses (Anthropic)
        // or an answer that never gets written (Gemini spends it all thinking). The model's own
        // `max_output_tokens` is the only honest ceiling, and clamping only lowers a number, so an
        // authored `reasoning_wire` is fitted by the same rule instead of being trusted blindly.
        if let Some(value) = fragment.as_mut() {
            if !fit_thinking_budget(dialect, value, model.max_output_tokens) {
                fragment = None;
            } else {
                state_thinking_output_cap(dialect, value, model);
            }
        }
        out[level.rank() as usize] = fragment.and_then(|value| serde_json::to_string(&value).ok());
    }
    out
}

/// State the output allowance a thinking budget has to fit inside.
///
/// A budget is not a free-standing number: it is carved out of the same allowance the answer comes
/// from, and an upstream that reads both from one body compares them before it does any work.
/// Cloud Code answers Anthropic's `max_tokens` must be greater than `thinking.budget_tokens` when a
/// budget arrives, as antigravity bodies do, without the `maxOutputTokens` it is measured against —
/// the model then reasons under a ceiling it was never told about.
///
/// So the ceiling travels with the budget, and only for the dialects that carry thinking inside
/// `generationConfig`: Anthropic is handed `max_tokens` by its own translator, and the
/// `reasoning_effort` dialects have no budget to pair. The relay still lets a client's stated cap
/// win, because it refits the budget to that cap before merging and never overwrites a field the
/// request already set.
fn state_thinking_output_cap(
    dialect: Dialect,
    fragment: &mut serde_json::Value,
    model: &ModelEntry,
) {
    if !matches!(
        dialect,
        Dialect::Google | Dialect::Antigravity | Dialect::GoogleAiStudio
    ) {
        return;
    }
    let Some(ceiling) = model.max_output_tokens else {
        // Nothing declared is nothing to state: inventing a ceiling would be inventing a limit
        // the model may not have.
        return;
    };
    if !mentions_thinking_budget(fragment) {
        return;
    }
    // The fragment is shaped exactly as deep as the field it has to reach: `generationConfig` is
    // at the top level for Gemini, and under the envelope's `request` for Antigravity.
    let generation = match fragment.get_mut("generationConfig") {
        Some(generation) => Some(generation),
        None => fragment
            .get_mut("request")
            .and_then(|envelope| envelope.get_mut("generationConfig")),
    };
    if let Some(serde_json::Value::Object(generation)) = generation {
        if !generation.contains_key("maxOutputTokens") {
            generation.insert("maxOutputTokens".into(), serde_json::Value::from(ceiling));
        }
    }
}
/// The level→fragment table for one dialect.
///
/// These are the documented defaults from `plan.md` §4.5. The relay merges the selected fragment
/// into the upstream body; Google, Antigravity and Google AI Studio take thinking inside a nested
/// `generationConfig`, so their fragments are shaped to reach that field and are fitted to the
/// budget range the surface accepts.
fn dialect_reasoning_fragment(
    dialect: Dialect,
    level: ReasoningLevel,
) -> Option<serde_json::Value> {
    if level == ReasoningLevel::None {
        // `none` emits no reasoning fragment at all, on every dialect. Sending
        // `{"reasoning_effort":"none"}` to a provider that does not recognise the value is a 400,
        // and omitting the field is how every one of them expresses "do not reason".
        return None;
    }
    if dialect == Dialect::Cursor || dialect == Dialect::Freebuff {
        // The Cursor agent frame carries no reasoning field of any kind: the model is named by id
        // and the server decides how much to think. Freebuff is the same on its chat surface — the
        // CLI's body names the model and the root agent, and no effort field survives the envelope.
        // `expressible_reasoning_levels` therefore offers only `none` for both, and a non-`none`
        // level reaching this point means a hand-built step bypassed the compiler. Emitting a
        // fragment would be pointless — the relay's Cursor encoder reads only the model id from
        // this body, and Freebuff's transport envelopes whatever it is handed — so the honest
        // answer is the same one `none` gets.
        return None;
    }
    let effort = effort_spelling(dialect, level);
    Some(match dialect {
        // Cursor is grouped here only because the match must be total: the early return above
        // answers for it before this table is reached, and reading the effort spelling the other
        // dialects use is a truer summary of "no field on the wire" than inventing a shape.
        Dialect::OpenAi
        | Dialect::MistralVibeApi
        | Dialect::Copilot
        | Dialect::CommandCodeGo
        | Dialect::Cursor
        // Freebuff is grouped here only because the match must be total: the early return above
        // answers for it before this table is reached.
        | Dialect::Freebuff => {
            serde_json::json!({ "reasoning_effort": effort })
        }
        Dialect::Codex => {
            serde_json::json!({ "reasoning": { "effort": effort, "summary": "auto" } })
        }
        // ZCode is the same body shape as Anthropic — the app builds it with the AI SDK's
        // Anthropic client — so it takes the same `thinking` fragment, budget and all. Claude
        // Code's surface is Anthropic Messages unchanged apart from the identity block, so the
        // same `thinking` fragment is what its models accept.
        Dialect::Anthropic | Dialect::Zcode | Dialect::ClaudeCli | Dialect::Freecode => serde_json::json!({
            "thinking": { "type": "enabled", "budget_tokens": thinking_budget(level) }
        }),
        // The AI Studio surface takes a level **or** a budget and refuses a body carrying both —
        // "You can only set only one of thinking budget and thinking level." — and its budget is
        // capped at 65535 where Cloud Code takes 131072. So this dialect is sent the level alone:
        // a dimensionless switch is the only thinking control that cannot fall outside a range,
        // and sending one field cannot collide with a rule about sending two. Everything from
        // `medium` up is the surface's `high`, exactly as on the dialects above, because that is
        // the vocabulary the Gemini 3 models publish (`low`, `high`; not `minimal`).
        Dialect::GoogleAiStudio => serde_json::json!({
            "generationConfig": {
                "thinkingConfig": {
                    "thinkingLevel": if level.rank() >= ReasoningLevel::High.rank() { "high" } else { "low" },
                }
            }
        }),
        // Both fields, because on this dialect the effort alone does not bound the thinking.
        //
        // Measured through the relay against Qwen3.8-27B: a request stating `max_tokens: 256` with
        // `reasoning_effort: low` spent 256 of 256 output tokens thinking and answered with
        // `content: null` and `finish_reason: "length"` — a successful reply carrying no answer,
        // which is the failure a client reports as the model "shitting the bed". The effort string
        // is a preference the template may ignore; `thinking_token_budget` is the field vLLM
        // documents as "Maximum number of tokens allowed for thinking operations", and the one
        // that forces the reasoning end so an answer follows. So the effort stays for surfaces
        // that read it and the budget is what actually protects the answer — and because the
        // budget is a real number in `BUDGET_KEYS`, [`fit_thinking_budget`] lower it under
        // whatever `max_tokens` the request states, which is what keeps the two halves inside one
        // allowance.
        Dialect::ModalVllm => serde_json::json!({
            "reasoning_effort": effort,
            "thinking_token_budget": thinking_budget(level),
        }),
        // Google and Antigravity take thinking inside `generationConfig`. The relay's merge is
        // recursive, so the fragment is shaped exactly as deep as the field it has to reach.
        // `thinkingLevel` is a two-value switch in the Gemini API, so everything from `medium` up
        // is `high` with the corresponding budget.
        Dialect::Google | Dialect::Antigravity => {
            let generation = serde_json::json!({
                "generationConfig": {
                    "thinkingConfig": {
                        "thinkingLevel": if level.rank() >= ReasoningLevel::High.rank() { "high" } else { "low" },
                        "thinkingBudget": thinking_budget(level),
                    }
                }
            });
            if dialect == Dialect::Antigravity {
                // Antigravity's body is an envelope (`{project, model, request, userAgent}`), so a
                // fragment aimed at the Gemini payload has to sit under `request`. At the envelope's
                // top level it is not a field of anything: the upstream answers 400
                // `Unknown name "generationConfig": Cannot find field.`
                serde_json::json!({ "request": generation })
            } else {
                generation
            }
        }
    })
}

/// The `reasoning_effort` string a provider accepts for a level.
///
/// These dialects name the effort, so their vocabulary is the six strings listed in
/// [`Dialect::expressible_reasoning_levels`]. `ultra` and `max` are not among them and a compiled
/// step never offers either: the request reroutes to the model's highest offered tier through the
/// ordinary `-<level>` rule. The arms below remain as a last-resort mapping so a malformed or
/// hand-built step cannot put a string the upstream has never heard of into a body; reaching them
/// would mean the compiled level mask was bypassed.
fn effort_spelling(dialect: Dialect, level: ReasoningLevel) -> &'static str {
    match dialect {
        // `xhigh` is the ceiling for the OpenAI-shaped providers, so the two tiers above it land
        // there rather than being passed through.
        Dialect::OpenAi | Dialect::Copilot | Dialect::CommandCodeGo | Dialect::Codex => match level
        {
            ReasoningLevel::Minimal => "minimal",
            ReasoningLevel::Low => "low",
            ReasoningLevel::Medium => "medium",
            ReasoningLevel::High => "high",
            ReasoningLevel::XHigh | ReasoningLevel::Ultra | ReasoningLevel::Max => "xhigh",
            ReasoningLevel::None => "none",
        },
        // Anthropic's `thinking.budget_tokens` is written by the fragment, not by this spelling,
        // so the canonical name is the honest answer for any dialect this table does not know.
        _ => level.as_str(),
    }
}

/// The thinking-token budget for a level, ported from OmniRoute's `EFFORT_BUDGETS` (MIT).
///
/// Claude's `thinking.budget_tokens` has to be a real number, so unlike `reasoning_effort` there is
/// nothing to omit. `high` is deliberately the provider's own maximum rather than a computed guess,
/// and it is only a starting point: what a model can actually emit is the *model's* ceiling, not
/// this table's, so [`fit_thinking_budget`] fits the number to the ceiling a model declares and the
/// relay fits it again to the `max_tokens` a particular request states. Sending 131072 to a model
/// that can emit 64000 is not merely wasteful — Anthropic rejects the pair outright with
/// `max_tokens must be greater than thinking.budget_tokens` — so this table alone must never reach
/// a body.
const fn thinking_budget(level: ReasoningLevel) -> u32 {
    match level {
        ReasoningLevel::None => 0,
        ReasoningLevel::Minimal | ReasoningLevel::Low => 1024,
        ReasoningLevel::Medium => 10240,
        ReasoningLevel::High
        | ReasoningLevel::XHigh
        | ReasoningLevel::Ultra
        | ReasoningLevel::Max => 131_072,
    }
}

/// Room left under a ceiling so an answer can follow the thinking that was paid for.
///
/// A budget that consumes the whole output allowance is the empty-answer failure: the model thinks
/// until the candidate is exhausted, the upstream reports `MAX_TOKENS`, and a client that does not
/// render reasoning sees a successful reply with no text in it.
pub const THINKING_HEADROOM_TOKENS: u32 = 4096;

/// The smallest thinking budget worth sending.
///
/// Anthropic refuses `budget_tokens` below 1024, and below this there is no room to think *and*
/// answer anyway, so a budget squeezed under it is dropped by omitting the field entirely rather
/// than by sending a number the upstream will reject.
pub const MIN_THINKING_BUDGET: u32 = 1024;

/// The spellings a dialect may use for a thinking budget.
const BUDGET_KEYS: [&str; 5] = [
    "budget_tokens",
    "budgetTokens",
    "thinking_budget",
    "thinkingBudget",
    // vLLM spells it this way on its OpenAI surface, as a first-class field of
    // `ChatCompletionRequest` rather than a vendor extension.
    "thinking_token_budget",
];

/// Does anything in `value` name a thinking budget?
fn mentions_thinking_budget(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, inner)| {
            BUDGET_KEYS.contains(&key.as_str()) || mentions_thinking_budget(inner)
        }),
        serde_json::Value::Array(items) => items.iter().any(mentions_thinking_budget),
        _ => false,
    }
}

/// Lower every thinking budget inside `value` to at most `cap`, in place.
fn lower_thinking_budgets(value: &mut serde_json::Value, cap: u32) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if BUDGET_KEYS.contains(&key.as_str()) {
                    if let Some(number) = inner.as_u64() {
                        if number > u64::from(cap) {
                            *inner = serde_json::Value::from(cap);
                        }
                        continue;
                    }
                }
                lower_thinking_budgets(inner, cap);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                lower_thinking_budgets(item, cap);
            }
        }
        _ => {}
    }
}

/// The thinking-budget range a dialect accepts, when the dialect publishes one.
///
/// Only the AI Studio surface states a numeric range for the budget — and it states it as an
/// error, "thinking_budget must be in the range [-1, 65535]", which is a bound a request has to
/// respect just as much as a schema would be. Cloud Code and Anthropic publish no such range: for
/// them the honest bound is the model's own output allowance, which is what a ceiling is for.
///
/// `-1` is inside the range and means "let the model decide", so the lower bound needs no code:
/// it is not a budget this module writes, and [`lower_thinking_budgets`] only lowers a number.
/// Whether the dialect accepts a thinking budget of exactly zero, meaning "do not think".
///
/// Anthropic's `budget_tokens` has a floor (1024) and rejects anything under it, so for that
/// surface a budget too small to be legal must be dropped rather than lowered. vLLM documents
/// its `thinking_token_budget` as "a non-negative integer or -1 for unlimited", so zero is a
/// value it honours — which is what lets a small `max_tokens` still get an answer.
pub const fn accepts_zero_thinking_budget(dialect: Dialect) -> bool {
    matches!(dialect, Dialect::ModalVllm)
}

pub const fn dialect_budget_ceiling(dialect: Dialect) -> Option<u32> {
    match dialect {
        Dialect::GoogleAiStudio => Some(65_535),
        _ => None,
    }
}

/// Fit the thinking budget in `fragment` under `ceiling` output tokens, in place.
///
/// Returns whether the fragment still says anything worth sending. `false` means the ceiling leaves
/// no room to both think and answer, and the caller must drop the fragment rather than send a
/// thinking level the model cannot honour.
///
/// Two bounds can apply and the tighter one wins: the model's output allowance, which the budget is
/// carved out of, and the dialect's own accepted range. A fragment that names no budget is left
/// untouched, and so is one whose bounds are both unknown — a model that declares no output limit
/// and a dialect that states no range have said nothing to fit against, and inventing a limit would
/// be inventing a capability. Clamping only ever lowers a number, so it is safe to apply to a
/// fragment the operator authored as well as to a dialect default.
pub fn fit_thinking_budget(
    dialect: Dialect,
    fragment: &mut serde_json::Value,
    ceiling: Option<u32>,
) -> bool {
    if !mentions_thinking_budget(fragment) {
        return true;
    }
    let model_cap = ceiling.map(|ceiling| ceiling.saturating_sub(THINKING_HEADROOM_TOKENS));
    let Some(cap) = model_cap
        .into_iter()
        .chain(dialect_budget_ceiling(dialect))
        .min()
    else {
        return true;
    };
    if cap < MIN_THINKING_BUDGET {
        if accepts_zero_thinking_budget(dialect) {
            // A cap this small leaves no room to think *and* answer, so the honest budget is
            // none at all: the answer gets the whole allowance and the reasoning is skipped.
            // Measured on Qwen3.8-27B, that is the difference between `content: null` at
            // `max_tokens: 256` and an immediate answer — and a caller who asked for 256 output
            // tokens did not want 256 tokens of thinking underneath them.
            lower_thinking_budgets(fragment, 0);
            return true;
        }
        return false;
    }
    lower_thinking_budgets(fragment, cap);
    true
}

/// `fnv1a64` over the routing-relevant fields of a compiled combo.
///
/// Fields that cannot affect routing — the label, the note, the panel sort order — are excluded on
/// purpose, so cosmetic edits do not invalidate affinity or force a reload.
fn plan_signature(plan: &ComboPlan) -> u64 {
    // The two tags below predate the serde body codec and survive it because the signature is a
    // *hash of meaning*, not of bytes: stable across encodings, so affinity keyed on it survives
    // a codec change without invalidating every conversation.
    fn compression_mode_tag(mode: CompressionMode) -> u8 {
        match mode {
            CompressionMode::Rtk => 0,
            CompressionMode::SystemPrompt => 1,
        }
    }
    fn winner_fail_tag(mode: &WinnerFailMode) -> u8 {
        match mode {
            WinnerFailMode::RerunExcluding { .. } => 0,
            WinnerFailMode::PickHighestPassed => 1,
            WinnerFailMode::PickHighestPassedDifferentProvider => 2,
            WinnerFailMode::StableFallback { .. } => 3,
        }
    }
    let mut hash = fnv1a64(plan.id.as_str().as_bytes());
    hash ^= fnv1a64(plan.name.as_bytes());
    hash ^= fnv1a64(&[plan.strategy as u8]);
    hash ^= fnv1a64(&[plan.midstream_policy as u8]);
    hash ^= fnv1a64(&plan.max_retries.to_le_bytes());
    hash ^= fnv1a64(&plan.retry_delay_ms.to_le_bytes());
    hash ^= fnv1a64(&[plan.affinity as u8]);
    hash ^= fnv1a64(&plan.sticky_success_window_secs.to_le_bytes());
    hash ^= fnv1a64(&[plan.compression.enabled as u8]);
    hash ^= fnv1a64(&[compression_mode_tag(plan.compression.mode)]);
    hash ^= fnv1a64(&(plan.compression.min_bytes as u64).to_le_bytes());
    hash ^= fnv1a64(plan.system_message.as_deref().unwrap_or("").as_bytes());
    hash ^= fnv1a64(&[plan.hedge.enabled as u8]);
    hash ^= fnv1a64(&plan.hedge.window_ms.to_le_bytes());
    hash ^= fnv1a64(&plan.hedge.loser_grace_ms.to_le_bytes());
    hash ^= fnv1a64(&[plan.hedge.cancel_losers as u8]);
    hash ^= fnv1a64(plan.hedge.winner_metric.as_str().as_bytes());
    hash ^= fnv1a64(&[winner_fail_tag(&plan.hedge.on_winner_fail)]);
    match &plan.hedge.on_winner_fail {
        WinnerFailMode::RerunExcluding { max_rounds } => hash ^= fnv1a64(&[*max_rounds]),
        WinnerFailMode::StableFallback { step } => hash ^= fnv1a64(&step.to_le_bytes()),
        WinnerFailMode::PickHighestPassed | WinnerFailMode::PickHighestPassedDifferentProvider => {}
    }
    for participant in &plan.hedge.participants {
        hash ^= fnv1a64(&participant.to_le_bytes());
    }
    for step in &plan.steps {
        hash ^= fnv1a64(&step.provider_index.to_le_bytes());
        hash ^= fnv1a64(step.provider_id.as_str().as_bytes());
        hash ^= fnv1a64(step.model.as_bytes());
        hash ^= fnv1a64(&[step.dialect as u8]);
        hash ^= fnv1a64(step.base_url.as_bytes());
        hash ^= fnv1a64(&step.connect_timeout_ms.to_le_bytes());
        hash ^= fnv1a64(&step.ttfb_timeout_ms.to_le_bytes());
        hash ^= fnv1a64(&step.idle_timeout_ms.to_le_bytes());
        hash ^= fnv1a64(&step.total_timeout_ms.to_le_bytes());
    }
    hash
}

/// Flatten authored aliases to their final targets, rejecting cycles.
///
/// A cycle has no correct flattened target, so it is a compile error naming the alias rather than
/// something the relay has to detect at request time. An alias whose target does not exist is kept
/// as-is: a dangling alias simply never resolves, which is the least surprising behaviour while a
/// provider is being added.
fn compile_aliases(config: &Config) -> Result<Vec<AliasPlan>> {
    let mut authored: Vec<(String, String, bool)> = Vec::with_capacity(config.aliases.len());
    let mut seen: HashSet<String> = HashSet::new();
    for alias in &config.aliases {
        if alias.generated {
            // A generated alias is one the router minted itself. The *legacy* kind — a bare model
            // name — is the retired convention: the config loader scrubs it with a backup, and
            // filtering here protects callers that compile an in-memory Config directly (tests,
            // embedders and future control-plane code) from quietly reintroducing the old
            // bare-model route. The *rental* kind — `modal-gpu/…`, the call name a deployment
            // mints beside its provider — is live routing state and is kept, exactly like a
            // manual alias.
            if !crate::rental::generated_alias_is_live(&alias.from) {
                continue;
            }
        }
        let from = alias.from.trim();
        let to = alias.to.trim();
        if from.is_empty() || to.is_empty() {
            continue;
        }
        if !seen.insert(from.to_ascii_lowercase()) {
            // First definition wins, matching the index's first-inserted-head rule.
            continue;
        }
        authored.push((from.to_string(), to.to_string(), alias.generated));
    }

    let lookup: HashMap<String, String> = authored
        .iter()
        .map(|(from, to, _)| (from.to_ascii_lowercase(), to.clone()))
        .collect();

    let mut out = Vec::with_capacity(authored.len());
    for (from, to, generated) in authored {
        let mut target = to;
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(from.to_ascii_lowercase());
        loop {
            let folded = target.to_ascii_lowercase();
            if !visited.insert(folded.clone()) {
                return Err(Error::Snapshot(format!(
                    "alias {from:?} forms a cycle: {from:?} -> ... -> {target:?} -> ... back to an \
                     earlier alias"
                )));
            }
            match lookup.get(&folded) {
                Some(next) => target = next.clone(),
                None => break,
            }
        }
        out.push(AliasPlan {
            from,
            to: target,
            generated,
        });
    }
    Ok(out)
}

/// Encode a provider.
/// The serialised form of a compiled routing snapshot's body.
///
/// A mirror of [`RoutingSnapshot`]'s persisted fields rather than a derive on the type itself:
/// the snapshot owns a live lookup index (`index: HashMap<u64, u32>`) that [`RoutingSnapshot::link_entries`]
/// rebuilds from `index_entries` on every load — persisting it would both widen the wire format
/// and risk a stale bucket being trusted over the entry list it must agree with. The routing
/// defaults are mirrored for the same reason the old codec copied them field by field: the
/// authored type carries a pass-through `extra` map that has never been part of the compiled
/// snapshot, and a `#[serde(flatten)]` would silently start persisting it one day.
///
/// Versioned by the frame header ([`SNAPSHOT_VERSION`]): an unknown field in an older frame or a
/// missing field in a newer one is rejected by the header before this type is ever asked to parse,
/// so `#[serde(deny_unknown_fields)]` is deliberately NOT used — a forward-compatible read of a
/// *newer* body is impossible anyway (the header refuses it), and the error message serde
/// produces for a genuinely corrupt body is clearer without it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SnapshotBody {
    /// When the compiler ran.
    built_at: Millis,
    /// Modality fallback defaults (the five named fields only, never the authored extras).
    routing_defaults: SnapshotDefaults,
    /// Providers in configured order, disabled ones removed.
    providers: Vec<ProviderPlan>,
    /// Enabled combos only, in configured order.
    combos: Vec<ComboPlan>,
    /// Aliases with chains already flattened.
    aliases: Vec<AliasPlan>,
    /// Enabled client keys with their rolling windows.
    keys: Vec<KeyPlan>,
    /// Enabled upstream proxies.
    proxies: Vec<ProxyPlan>,
    /// How a request with no proxy override picks one.
    proxy_strategy: ProxyStrategy,
    /// The lookup entries; the hash buckets are rebuilt from these on load.
    index_entries: Vec<IndexEntry>,
}

/// The five named modality fallbacks, as the compiled snapshot persists them.
///
/// The authored [`crate::config::RoutingDefaults`] cannot be reused here because its `extra`
/// map is `#[serde(flatten)]`-ed: serializing it would persist operator fields the compiled
/// snapshot has never carried, and deserializing would accept them as if they had been.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct SnapshotDefaults {
    /// Fallback model for image input.
    image: Option<String>,
    /// Fallback model for audio input.
    audio: Option<String>,
    /// Fallback model for video input.
    video: Option<String>,
    /// Fallback model for PDF input.
    pdf: Option<String>,
    /// Fallback model for any other attachment.
    file: Option<String>,
}
