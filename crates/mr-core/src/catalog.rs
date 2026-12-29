use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;

use crate::dialect::{
    AuthKind, Capability, Dialect, InputModality, KeyStrategy, ReasoningLevel, RouteKind,
};
use crate::model::{Provider, QuotaWindow};

const CATALOG_TOML: &str = include_str!("../../../catalog/providers.toml");

static CATALOG: OnceLock<Catalog> = OnceLock::new();

static LOAD_ERROR: OnceLock<String> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProviderTemplate {
    pub id: String,
    pub label: String,
    pub dialect: Dialect,
    pub base_url: String,
    pub auth: AuthKind,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub key_strategy: KeyStrategy,
    #[serde(default)]
    pub oauth_platform: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub route_overrides: BTreeMap<String, String>,
    #[serde(default)]
    pub quota: Vec<QuotaWindow>,
    #[serde(default)]
    pub api_key_url: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub docs_url: Option<String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ProviderTemplate {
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

        problems.extend(self.to_provider().dialect_capability_mismatches());

        problems.extend(forbidden_auth_markers(
            &self.extra,
            &self.headers,
            self.note.as_deref(),
        ));

        problems
    }
}

#[derive(Debug, Default, Clone)]
pub struct Catalog {
    version: u32,
    providers: Vec<ProviderTemplate>,
    by_id: BTreeMap<String, usize>,
}

impl Catalog {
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

    pub fn all(&self) -> &[ProviderTemplate] {
        &self.providers
    }

    pub fn get(&self, id: &str) -> Option<&ProviderTemplate> {
        self.by_id
            .get(id)
            .and_then(|index| self.providers.get(*index))
    }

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

    pub fn model_max_output_tokens(&self, provider_id: &str, model_id: &str) -> Option<u32> {
        self.model_meta(provider_id, model_id)?.max_output_tokens
    }

    pub fn model_context_length(&self, provider_id: &str, model_id: &str) -> Option<u32> {
        self.model_meta(provider_id, model_id)?.context_length
    }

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

    pub fn len(&self) -> usize {
        self.providers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn oauth_capable(&self) -> Vec<&ProviderTemplate> {
        self.providers
            .iter()
            .filter(|provider| provider.oauth_platform.is_some())
            .collect()
    }

    pub fn supporting(&self, route: RouteKind) -> Vec<&ProviderTemplate> {
        let needed = Capability::for_route(route);
        self.providers
            .iter()
            .filter(|provider| provider.capabilities.contains(&needed))
            .collect()
    }
}

pub fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| match parse_shipped() {
        Ok(catalog) => catalog,
        Err(error) => {
            let _ = LOAD_ERROR.set(error);
            Catalog::default()
        }
    })
}

pub fn load_error() -> Option<&'static str> {
    let _ = catalog();
    LOAD_ERROR.get().map(String::as_str)
}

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

#[derive(Debug, Deserialize)]
struct CatalogFile {
    version: u32,
    providers: Vec<ProviderTemplate>,
}

fn is_routable_base_url(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        return !rest.trim_matches('/').is_empty();
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

const FORBIDDEN_AUTH_MARKERS: [&str; 3] = ["cookie", "session_token", "scrap"];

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

pub const MODEL_META_JSON: &str = include_str!("../../../catalog/model_meta.json");

static MODEL_META: OnceLock<Option<ModelMetaTable>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelMeta<'a> {
    pub levels: &'a [ReasoningLevel],
    pub modalities: &'a [InputModality],
    pub max_output_tokens: Option<u32>,
    pub context_length: Option<u32>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct ModelMetaTable {
    pub format_version: u32,
    pub source: String,
    #[serde(default)]
    pub by_model: BTreeMap<String, ModelMetaEntry>,
    #[serde(default)]
    pub by_provider_model: BTreeMap<String, ModelMetaEntry>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct ModelMetaEntry {
    #[serde(default)]
    pub levels: Vec<ReasoningLevel>,
    #[serde(default)]
    pub modalities: Vec<InputModality>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub context_length: Option<u32>,
}

impl ModelMetaTable {
    pub fn len(&self) -> usize {
        self.by_model.len() + self.by_provider_model.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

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
