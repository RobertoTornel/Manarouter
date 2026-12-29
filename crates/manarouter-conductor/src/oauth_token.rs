use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use mr_core::oauth::refresh::{Refresher, VaultStore};

type Refreshers = HashMap<String, Arc<Refresher>>;

fn refreshers() -> &'static Refreshers {
    static REFRESHERS: OnceLock<Refreshers> = OnceLock::new();
    REFRESHERS.get_or_init(|| {
        let Ok(vault) = mr_core::secret::Vault::open(mr_core::config::config_dir()) else {
            return HashMap::new();
        };
        let store = Arc::new(VaultStore::new(vault));
        mr_core::oauth::platforms()
            .iter()
            .map(|platform| {
                (
                    platform.id().to_owned(),
                    Arc::new(Refresher::new(*platform, Arc::clone(&store) as _)),
                )
            })
            .collect()
    })
}

pub async fn tokens(platform: &str, reference: &str) -> Result<mr_core::oauth::TokenSet, String> {
    let Some(refresher) = refreshers().get(platform) else {
        return Err(format!(
            "no OAuth platform is registered under `{platform}`, so this account cannot be refreshed"
        ));
    };
    refresher
        .ensure_fresh(reference, false)
        .await
        .map_err(|failure| failure.message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenUse {
    Request,
    Quota,
}

fn select_token(minted: &mr_core::oauth::TokenSet, platform: &str, usage: TokenUse) -> String {
    if usage == TokenUse::Quota && platform == "github-copilot" {
        if let Some(github) = minted.refresh_token.as_deref() {
            return github.to_owned();
        }
    }
    if platform == "mistral-vibe-api" {
        if let Some(id_token) = minted.extra_str(mr_core::oauth::mistral_oidc_key_id_token()) {
            return id_token.to_owned();
        }
    }
    minted.access_token.clone()
}

pub async fn credential_and_dpop(
    state: &crate::state::AppState,
    provider: &mr_core::model::Provider,
    account: &mr_core::model::Account,
    usage: TokenUse,
) -> Result<
    (
        Option<String>,
        BTreeMap<String, serde_json::Value>,
        Option<serde_json::Value>,
    ),
    String,
> {
    if let (mr_core::dialect::AuthKind::OAuth { platform }, Some(reference)) =
        (&provider.auth, account.oauth_ref.as_ref())
    {
        let id = mr_core::OAuthCredentialId::from_raw(reference.as_str());
        let record = state
            .store
            .get_oauth_credential(&id)
            .map_err(|e| format!("could not read the OAuth credential metadata: {e}"))?
            .ok_or_else(|| {
                "the OAuth credential metadata is missing; sign the account in again".to_string()
            })?;
        if record.platform != *platform {
            return Err(format!(
                "the stored credential belongs to `{}`, not `{platform}`",
                record.platform
            ));
        }
        let minted = tokens(platform, &record.vault_ref).await?;
        let credential = select_token(&minted, platform, usage);
        let dpop_key = minted.extra.get("freecode_dpop_key").cloned();
        let context = minted
            .extra
            .iter()
            .filter(|(key, _)| key.as_str() != "freecode_dpop_key")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        return Ok((Some(credential), context, dpop_key));
    }

    let Some(reference) = &account.secret_ref else {
        return Ok((None, BTreeMap::new(), None));
    };
    let mut vault = state.vault.lock().await;
    let stored = match vault.get(reference) {
        Ok(Some(secret)) => Some(secret),
        Ok(None) => {
            if vault.reload_from_disk().is_err() {
                None
            } else {
                vault
                    .get(reference)
                    .map_err(|e| format!("vault read failed: {e}"))?
            }
        }
        Err(e) => return Err(format!("vault read failed: {e}")),
    };
    Ok((stored, BTreeMap::new(), None))
}
