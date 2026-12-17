//! The declarative provider catalogue: compiled-in seed data, not runtime configuration.
//!
//! ## What this is for
//!
//! `catalog/providers.toml` at the repository root lists every upstream provider Manarouter knows
//! how to talk to: a base URL, a wire [`Dialect`], an [`AuthKind`], the routes it can serve and —
//! for the three OAuth platforms this project implements itself — the exact header fingerprint the
//! upstream demands. It exists so that `mr providers add <id>` and the panel's "add provider"
//! screen can create a correctly-configured provider in one step, rather than asking an operator to
//! already know a base URL, a dialect and an auth style.
//!
//! ## Why compiled in, and not a file read at startup
//!
//! The catalogue is *seed data*, not configuration. An operator never edits it, the panel never
//! writes it, and no upgrade path ever needs to merge it: it is the list of providers that shipped
//! with this build. Compiling it in with [`include_str!`] makes that literal — there is no path to
//! discover, no relative-to-what question, no file that can go missing at runtime and silently
//! downgrade `mr providers add` to an empty list. The separate, operator-owned file is
//! `~/.config/manarouter/config.json` ([`crate::config`]); once a template is instantiated the
//! result is an ordinary [`Provider`] there, and the catalogue is not consulted again.
//!
//! ## Why it is not on the request path
//!
//! Nothing in the relay reads this module. The compiler in [`crate::snapshot`] receives authored
//! `Provider` values, not templates, so a catalogue entry has no representation in the compiled
//! snapshot and cannot be reached by a request. That is deliberate: the request path pays for the
//! providers the operator actually configured, not for the several dozen that exist as
//! suggestions.
//!
//! ## Malformed catalogue: fail loudly, never panic
//!
//! A template data file that does not parse is a build-time defect that must not be shipped and
//! must not be mistaken for "there are no providers". But [`catalog()`] hands out a
//! `&'static Catalog` and is therefore on the panel's and the CLI's path, where a panic would take
//! down an unrelated command. The two requirements are reconciled by *recording* rather than
//! propagating:
//!
//! * parsing happens once inside a [`OnceLock`];
//! * on success the parsed catalogue is the value of that cell, and the error slot stays empty;
//! * on failure the cell holds an empty catalogue and the error string is kept in a second
//!   [`OnceLock`], retrievable with [`load_error()`] so the panel and the CLI can print it.
//!
//! So the failure is loud (the shipped test `a_malformed_shipped_catalogue_would_be_recorded`
//! asserts the real file parses, and every consumer can call [`load_error()`]) but never fatal to
//! an unrelated request. The alternative — `expect()` in `catalog()` — would turn a bad data file
//! into a panicking panel; silently returning empty without recording anything would hide the
//! defect entirely. This module deliberately does neither.
//!
//! ## Conventions the data file follows
//!
//! * `dialect` uses the kebab-case serde spelling: `open-ai`, `anthropic`, `google`,
//!   `google-ai-studio`, `codex`, `copilot`, `antigravity`, `command-code-go`.
//! * `auth` is [`AuthKind`]'s own internally-tagged serde shape, so it is always an inline table:
//!   `{ type = "bearer" }`, `{ type = "api-key-header", header = "x-api-key" }`,
//!   `{ type = "query-param", param = "key" }` or `{ type = "oauth", platform = "openai-codex" }`.
//!   The OAuth tag is pinned to `oauth` by an explicit `rename` on the variant, because the
//!   container's kebab-case rule would otherwise split the acronym into `o-auth`.
//! * A header value of the form `${name}` is a **template the OAuth layer fills from the
//!   credential at request time**, not a literal to send. It is recorded because a missing header
//!   is a hard upstream 400, so the requirement belongs in the data even when the value is not
//!   static.
//! * `base_url` is the prefix the dialect appends its paths to; a per-route deviation is expressed
//!   in `route_overrides`, keyed by the **client's** route spelled as the kebab-case
//!   [`RouteKind`] — that is, [`RouteKind::as_config_key`]: `chat-completions`, `responses`,
//!   `messages`, `count-tokens`, … The key names the route the client called, never the upstream
//!   path. The value is the path appended to `base_url`: relative (no leading slash) or absolute
//!   (a leading slash). `api_key_url` and `docs_url` are omitted wherever the research dumps did
//!   not record one, because inventing a URL is worse than leaving the panel to say "consult the
//!   provider".
//! * `extra` holds provider-specific facts (OAuth constants, an alternate dialect host, a known
//!   path quirk). It is the escape hatch, so an unknown key is *not* diagnosed as an error — see
//!   [`ProviderTemplate::validate`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;

use crate::dialect::{
    AuthKind, Capability, Dialect, InputModality, KeyStrategy, ReasoningLevel, RouteKind,
};
use crate::model::{Provider, QuotaWindow};

/// The catalogue, compiled into the binary.
///
/// The path is relative to *this file*, so `../../../` walks `crates/mr-core/src` → `crates/mr-core`
/// → `crates` → the repository root. A test asserts the string is non-empty precisely so a future
/// move of either file fails in CI rather than producing an empty catalogue in a release build.
const CATALOG_TOML: &str = include_str!("../../../catalog/providers.toml");

/// The parse result, resolved exactly once.
static CATALOG: OnceLock<Catalog> = OnceLock::new();

/// Why the compiled-in catalogue failed to parse, if it did. Empty on success.
static LOAD_ERROR: OnceLock<String> = OnceLock::new();

/// One catalogue entry: everything needed to create a working provider except a credential.
///
/// It mirrors [`Provider`] field for field wherever the value is a property of the *upstream*
/// rather than of this installation. Ids, labels, notes and organisation are omitted because they
/// belong to the operator's configuration, and accounts are omitted because the credential is the
/// one thing the catalogue must never contain.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProviderTemplate {
    /// Stable slug, used as the provider id and as the model-name prefix (`openadapter/…`).
    pub id: String,
    /// Human label for the panel.
    pub label: String,
    /// Which wire API the base URL speaks.
    pub dialect: Dialect,
    /// The prefix every route path is appended to. `https://` unless the provider is loopback.
    pub base_url: String,
    /// How the credential is attached to a request.
    pub auth: AuthKind,
    /// Which client routes this provider can serve.
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    /// How to pick among this provider's accounts once several are attached.
    #[serde(default)]
    pub key_strategy: KeyStrategy,
    /// The OAuth platform id, when this provider logs in rather than taking a pasted key. Kept
    /// separate from `auth` so the panel can answer "which providers can I sign in to?" without
    /// pattern-matching the auth enum.
    #[serde(default)]
    pub oauth_platform: Option<String>,
    /// Fingerprint headers that must accompany every request. A missing one is typically a hard
    /// upstream 400, which is why they live in the data rather than in a comment.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Path segments that override the dialect default, keyed by the **client's** route spelled
    /// as [`RouteKind::as_config_key`] (`chat-completions`, `responses`, `messages`, …). The key
    /// is the route the client called, not the upstream path; the value is the path appended to
    /// `base_url`.
    #[serde(default)]
    pub route_overrides: BTreeMap<String, String>,
    /// Quota windows the provider is known to enforce. Only windows the research actually records
    /// appear here, and they carry `reset_only = true` when the length is known but the limit is
    /// not.
    #[serde(default)]
    pub quota: Vec<QuotaWindow>,
    /// Where an operator obtains a key, when the research recorded it.
    #[serde(default)]
    pub api_key_url: Option<String>,
    /// A short, sourced caveat: an uncertain endpoint, a partially reverse-engineered protocol, or
    /// a platform this build does not implement yet.
    #[serde(default)]
    pub note: Option<String>,
    /// The provider's own documentation, when the research recorded it.
    #[serde(default)]
    pub docs_url: Option<String>,
    /// Provider-specific facts that have no first-class field: OAuth client ids and endpoints,
    /// alternate dialect hosts, path quirks. Preserved verbatim so a migration can read them back.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ProviderTemplate {
    /// Build an authored [`Provider`] from this template, ready for a credential.
    ///
    /// The result is a provider the panel could have produced by hand: the template's dialect, base
    /// URL, auth, capabilities, headers and quota are copied across, and `accounts` is left empty
    /// because only the operator has a credential. Adding an account and saving is all that remains
    /// — see the test `to_provider_passes_validation_once_an_account_is_added`.
    pub fn to_provider(&self) -> Provider {
        let mut provider = Provider::new(self.id.clone(), self.dialect, self.base_url.clone());
        provider.label = Some(self.label.clone());
        provider.auth = self.auth.clone();
        provider.capabilities = self.capabilities.clone();
        provider.key_strategy = self.key_strategy;
        provider.headers = self.headers.clone();
        provider.route_overrides = self.route_overrides.clone();
        provider.quota = self.quota.clone();
        provider.note = self.note.clone();
        provider.extra = self.extra.clone();
        provider
    }

    /// Problems with this entry, for a self-check test.
    ///
    /// This is deliberately *stricter* than [`Provider::validate`]: it checks the invariants the
    /// seed data must hold on its own (identity, a routable base URL, no duplicated capability, an
    /// OAuth template whose two OAuth fields agree) plus the dialect/capability rule that the model
    /// already owns, so a template that would create a misconfigured provider is caught before it
    /// is ever offered to an operator. It also enforces the binding project decision that this
    /// project does not ship providers that authenticate by browser cookie or by scraping a web
    /// session: a marker word in `extra`, a `Cookie` header or a note is reported.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();

        if self.id.trim().is_empty() {
            problems.push("id must not be empty".to_string());
        } else if self.id.contains('/') || self.id.contains(char::is_whitespace) {
            problems.push(format!(
                "id {:?} must not contain '/' or whitespace, because it is used as a model-name \
                 prefix",
                self.id
            ));
        }
        if self.label.trim().is_empty() {
            problems.push("label must not be empty".to_string());
        }
        if !is_routable_base_url(&self.base_url) {
            problems.push(format!(
                "base_url {:?} must be an https:// URL or a loopback http:// URL",
                self.base_url
            ));
        }
        if self.capabilities.is_empty() {
            problems.push("capabilities must not be empty".to_string());
        }
        let mut seen = BTreeSet::new();
        for capability in &self.capabilities {
            if !seen.insert(*capability) {
                problems.push(format!(
                    "capability {} is listed more than once",
                    capability.as_str()
                ));
            }
        }

        match (&self.oauth_platform, &self.auth) {
            (Some(declared), AuthKind::OAuth { platform }) => {
                if declared != platform {
                    problems.push(format!(
                        "oauth_platform {declared:?} disagrees with the auth platform {platform:?}"
                    ));
                }
            }
            (Some(declared), _) => problems.push(format!(
                "oauth_platform {declared:?} is set but auth is not an OAuth shape"
            )),
            (None, AuthKind::OAuth { platform }) => problems.push(format!(
                "auth is OAuth (platform {platform:?}) but oauth_platform is not set"
            )),
            (None, _) => {}
        }

        // Reuse the model's own rule so a template and a hand-built provider cannot disagree about
        // what a dialect can serve.
        problems.extend(self.to_provider().dialect_capability_mismatches());

        problems.extend(forbidden_auth_markers(
            &self.extra,
            &self.headers,
            self.note.as_deref(),
        ));

        problems
    }
}

/// The whole catalog, parsed once.
///
/// Constructed only by this module; [`catalog()`] is the sole way to obtain one. The by-id index is
/// a `BTreeMap` rather than a `HashMap` so iteration and diagnostics are deterministic, which
/// matters more here than the lookup constant: this is a panel-facing list, not a hot path.
#[derive(Debug, Default, Clone)]
pub struct Catalog {
    version: u32,
    providers: Vec<ProviderTemplate>,
    by_id: BTreeMap<String, usize>,
}

impl Catalog {
    /// Parse a file that has already been read. Fails on a duplicate id rather than hiding it:
    /// two templates with one id would make `get` depend on file order.
    fn from_file(file: CatalogFile) -> Result<Self, String> {
        let mut by_id = BTreeMap::new();
        for (index, provider) in file.providers.iter().enumerate() {
            if let Some(previous) = by_id.insert(provider.id.clone(), index) {
                return Err(format!(
                    "duplicate provider id {:?} at entries {previous} and {index}",
                    provider.id
                ));
            }
        }
        Ok(Self {
            version: file.version,
            providers: file.providers,
            by_id,
        })
    }

    /// Every template, in file order.
    pub fn all(&self) -> &[ProviderTemplate] {
        &self.providers
    }

    /// Look a template up by its exact id. Use [`Catalog::search`] for the panel's free-text box.
    pub fn get(&self, id: &str) -> Option<&ProviderTemplate> {
        self.by_id
            .get(id)
            .and_then(|index| self.providers.get(*index))
    }

    /// What the bundled capability table knows about one `provider/model`.
    ///
    /// Consulted by the compiler when a [`ModelEntry`](crate::model::ModelEntry) has not declared
    /// its own `reasoning_levels` or `input_modalities`. The table is keyed by canonical provider
    /// family (see `tools/gen-model-meta.py`), so this tries the provider-qualified key first and
    /// falls back to the provider-agnostic one — that ordering is what makes two providers offering
    /// the same model id seed *their own* capabilities rather than a union of both.
    pub fn model_meta(&self, provider_id: &str, model_id: &str) -> Option<ModelMeta<'_>> {
        let table = model_meta()?;
        let qualified = format!(
            "{}/{}",
            provider_id.to_ascii_lowercase(),
            model_id.to_ascii_lowercase()
        );
        let entry = table
            .by_provider_model
            .get(&qualified)
            .or_else(|| table.by_model.get(&model_id.to_ascii_lowercase()))?;
        Some(ModelMeta {
            levels: &entry.levels,
            modalities: &entry.modalities,
            max_output_tokens: entry.max_output_tokens,
            context_length: entry.context_length,
        })
    }

    /// The bundled ceiling for a model's output tokens, when the table knows one. Used by the
    /// snapshot compiler as a fallback when the operator's model entry carries no ceiling of its
    /// own — a request larger than the upstream's cap would otherwise be refused with a 400.
    pub fn model_max_output_tokens(&self, provider_id: &str, model_id: &str) -> Option<u32> {
        self.model_meta(provider_id, model_id)?.max_output_tokens
    }

    /// The bundled context window for a model, when the table knows one. Used by the snapshot
    /// compiler as a fallback when the operator's entry carries none.
    pub fn model_context_length(&self, provider_id: &str, model_id: &str) -> Option<u32> {
        self.model_meta(provider_id, model_id)?.context_length
    }

    /// Case-insensitive search over id, label and note — what the panel's "add provider" box calls.
    ///
    /// An empty query returns everything, so the box shows a full list before the user types.
    pub fn search(&self, query: &str) -> Vec<&ProviderTemplate> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return self.providers.iter().collect();
        }
        self.providers
            .iter()
            .filter(|provider| {
                provider.id.to_lowercase().contains(&needle)
                    || provider.label.to_lowercase().contains(&needle)
                    || provider
                        .note
                        .as_deref()
                        .is_some_and(|note| note.to_lowercase().contains(&needle))
            })
            .collect()
    }

    /// How many templates the catalogue ships.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Whether the catalogue is empty. An empty catalogue in a release build means the compiled-in
    /// file was lost or unparseable — check [`load_error()`].
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// The data file's format version, so a migration can tell one revision from the next.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Templates that support an OAuth login rather than a pasted key.
    pub fn oauth_capable(&self) -> Vec<&ProviderTemplate> {
        self.providers
            .iter()
            .filter(|provider| provider.oauth_platform.is_some())
            .collect()
    }

    /// Templates that can serve a given route.
    pub fn supporting(&self, route: RouteKind) -> Vec<&ProviderTemplate> {
        let needed = Capability::for_route(route);
        self.providers
            .iter()
            .filter(|provider| provider.capabilities.contains(&needed))
            .collect()
    }
}

/// The whole catalog, parsed once.
///
/// The first call parses [`CATALOG_TOML`]; every later call returns the same reference. On failure
/// the returned catalogue is empty and the reason is recorded for [`load_error()`] — see the module
/// documentation for why this is neither a panic nor a silent empty list.
pub fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| match parse_shipped() {
        Ok(catalog) => catalog,
        Err(error) => {
            // `set` can only fail if something already stored a reason, which cannot happen before
            // the first parse; ignore the result rather than panicking over an unreachable branch.
            let _ = LOAD_ERROR.set(error);
            Catalog::default()
        }
    })
}

/// Why the compiled-in catalogue failed to parse, if it did.
///
/// Returns `None` after a successful parse. The panel and the CLI call this to explain an empty
/// provider list instead of showing one as if it were the whole truth.
pub fn load_error() -> Option<&'static str> {
    // Make sure the one-shot parse has happened before reporting on it.
    let _ = catalog();
    LOAD_ERROR.get().map(String::as_str)
}

/// Parse the compiled-in data file. Kept separate from [`catalog()`] so tests can assert on the
/// real file's contents, and so the failure path is a plain `Result` rather than a `OnceLock`.
fn parse_shipped() -> Result<Catalog, String> {
    if CATALOG_TOML.trim().is_empty() {
        return Err(
            "catalog/providers.toml is empty: the include_str! path resolved to nothing"
                .to_string(),
        );
    }
    let file: CatalogFile =
        toml::from_str(CATALOG_TOML).map_err(|e| format!("catalog/providers.toml: {e}"))?;
    Catalog::from_file(file)
}

/// The on-disk shape of `catalog/providers.toml`.
#[derive(Debug, Deserialize)]
struct CatalogFile {
    /// Data-file format version. Required, so a file that predates versioning fails loudly instead
    /// of being read as version 0.
    version: u32,
    /// Every template, in the order the file lists them.
    providers: Vec<ProviderTemplate>,
}

/// Whether a base URL is one this project is willing to dial: `https://` anywhere, or `http://`
/// only when it points at the loopback interface, so a plaintext credential can never be sent to a
/// remote host by a typo in the catalogue.
fn is_routable_base_url(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        return !rest.trim_matches('/').is_empty();
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.rsplit_once(':') {
        // Keep the host only when what follows the last colon is a port, so `[::1]` is not split.
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

/// Marker words that mean an entry crosses the project's binding "no cookie, no web session"
/// line. Matched case-insensitively against extra keys and values, header names, and the note.
const FORBIDDEN_AUTH_MARKERS: [&str; 3] = ["cookie", "session_token", "scrap"];

/// Report any marker word found in the fields that describe a provider's auth. Returns one problem
/// per offending field so the message names the field rather than only the word.
fn forbidden_auth_markers(
    extra: &BTreeMap<String, serde_json::Value>,
    headers: &BTreeMap<String, String>,
    note: Option<&str>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut check = |field: String, text: &str| {
        let lower = text.to_ascii_lowercase();
        if let Some(marker) = FORBIDDEN_AUTH_MARKERS
            .into_iter()
            .find(|marker| lower.contains(marker))
        {
            problems.push(format!(
                "{field} mentions {marker:?}: this project does not ship providers that \
                 authenticate by browser cookie or by scraping a web session"
            ));
        }
    };
    for (key, value) in extra {
        check(format!("extra key {key:?}"), key);
        check(format!("extra value for {key:?}"), &value.to_string());
    }
    for (name, value) in headers {
        check(format!("header name {name:?}"), name);
        check(format!("header {name:?} value"), value);
    }
    if let Some(note) = note {
        check("note".to_string(), note);
    }
    problems
}

// ---------------------------------------------------------------------------------------------
// The bundled model-capability table
// ---------------------------------------------------------------------------------------------

/// The bundled per-model capability table, generated by `tools/gen-model-meta.py`.
///
/// It answers two questions the operator is not required to answer by hand: which reasoning tiers a
/// model offers and which input types it accepts. [`ModelMeta`] carries the answer; the *seeding
/// rule* lives in the compiler, so this module only has to report what the table says — including
/// "nothing", which is a real answer and must stay distinguishable from "empty list".
pub const MODEL_META_JSON: &str = include_str!("../../../catalog/model_meta.json");

/// The parsed table, resolved exactly once.
static MODEL_META: OnceLock<Option<ModelMetaTable>> = OnceLock::new();

/// What the table knows about one model.
///
/// Both lists are borrowed from the parsed table and are already in canonical
/// [`ReasoningLevel`](crate::dialect::ReasoningLevel) and
/// [`InputModality`](crate::dialect::InputModality) order, so a caller can compare or index them
/// without normalising again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelMeta<'a> {
    /// Reasoning tiers the model advertises. Empty means the table has no tier data for it.
    pub levels: &'a [ReasoningLevel],
    /// Input types the model accepts. Empty means "text only, as far as the table knows".
    pub modalities: &'a [InputModality],
    /// The model's maximum output-token ceiling, when the table knows it.
    pub max_output_tokens: Option<u32>,
    /// The model's context window, when the table knows it.
    pub context_length: Option<u32>,
}

/// The whole bundled table.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct ModelMetaTable {
    /// Data-file format version. Required, so a file that predates versioning fails loudly rather
    /// than being read as version 0.
    pub format_version: u32,
    /// Where the data came from, for `docs/credits.md` and the panel.
    pub source: String,
    /// Model id (with or without a provider prefix) to its capabilities.
    #[serde(default)]
    pub by_model: BTreeMap<String, ModelMetaEntry>,
    /// `provider/model` to its capabilities, for the models two providers disagree about.
    #[serde(default)]
    pub by_provider_model: BTreeMap<String, ModelMetaEntry>,
}

/// One row of the bundled table.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct ModelMetaEntry {
    /// Reasoning tiers, in canonical spelling.
    #[serde(default)]
    pub levels: Vec<ReasoningLevel>,
    /// Input modalities, in canonical spelling.
    #[serde(default)]
    pub modalities: Vec<InputModality>,
    /// Maximum output-token allowance, when the source dump reported one.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Context window in tokens, when the source dump reported one.
    #[serde(default)]
    pub context_length: Option<u32>,
}

impl ModelMetaTable {
    /// How many rows the table carries, for diagnostics and a sanity test.
    pub fn len(&self) -> usize {
        self.by_model.len() + self.by_provider_model.len()
    }

    /// Whether the table is empty, which means the shipped data file was unusable.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Look one `provider/model` up, preferring the provider-qualified row.
    ///
    /// Returns the *entry*, so a caller can tell "no row at all" from "a row with no levels"; the
    /// seeding rule treats those differently.
    pub fn get(&self, provider_id: &str, model_id: &str) -> Option<&ModelMetaEntry> {
        let qualified = format!(
            "{}/{}",
            provider_id.to_ascii_lowercase(),
            model_id.to_ascii_lowercase()
        );
        self.by_provider_model
            .get(&qualified)
            .or_else(|| self.by_model.get(&model_id.to_ascii_lowercase()))
    }
}

/// The bundled table, parsed at most once.
///
/// A file that does not parse is **not** a panic: this table is an optimisation for the operator,
/// and every use site has a correct fallback (derive from the provider's declared capabilities, or
/// assume text-only). `None` keeps that property — the alternative would be a panel that
/// dies because a generated data file was truncated.
pub fn model_meta() -> Option<&'static ModelMetaTable> {
    MODEL_META
        .get_or_init(|| match serde_json::from_str::<ModelMetaTable>(MODEL_META_JSON) {
            Ok(table) if !table.is_empty() => Some(table),
            Ok(_) => {
                tracing::warn!("catalog/model_meta.json parsed but carries no models");
                None
            }
            Err(error) => {
                tracing::warn!(%error, "catalog/model_meta.json is unusable; model metadata will be derived");
                None
            }
        })
        .as_ref()
}
