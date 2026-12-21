use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use mr_core::{
    error::{Error, Result},
    ids::Millis,
    oauth::{
        refresh::{CredentialStore, FailureClass, Refresher, VaultStore},
        AccountIdentity, OAuthPlatform, Pkce, RedirectPorts, TokenSet,
    },
    secret::Vault,
};

const SLOT: &str = "oauth-fixture";
const NOW: Millis = Millis(1_700_000_000_000);

struct TokenEndpoint {
    script: Mutex<VecDeque<(String, Result<TokenSet>)>>,
    calls: Mutex<Vec<String>>,
}

impl TokenEndpoint {
    fn new(script: impl IntoIterator<Item = (&'static str, Result<TokenSet>)>) -> &'static Self {
        Box::leak(Box::new(Self {
            script: Mutex::new(
                script
                    .into_iter()
                    .map(|(key, reply)| (key.to_owned(), reply))
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
        }))
    }
}

#[async_trait]
impl OAuthPlatform for TokenEndpoint {
    fn id(&self) -> &'static str {
        "fixture"
    }
    fn label(&self) -> &'static str {
        "Fixture"
    }
    fn description(&self) -> &'static str {
        "Scripted token endpoint"
    }
    fn begins_with_loopback(&self) -> bool {
        false
    }
    fn redirect_ports(&self) -> RedirectPorts {
        unreachable!("refresh never opens a callback")
    }
    fn requires_pkce(&self) -> bool {
        false
    }
    fn validates_redirect_port(&self) -> bool {
        false
    }
    fn authorization_url(&self, _: &str, _: Option<&Pkce>, _: u16) -> Result<String> {
        unreachable!("refresh never starts a login")
    }
    async fn exchange_code(&self, _: &str, _: Option<&Pkce>, _: u16) -> Result<TokenSet> {
        unreachable!("only the stored refresh token should be exchanged")
    }
    async fn refresh(&self, token: &str) -> Result<TokenSet> {
        self.calls.lock().unwrap().push(token.to_owned());
        // Other callers can enter Refresher while the first exchange is still pending.
        tokio::task::yield_now().await;
        let (expected, reply) = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected token exchange");
        assert_eq!(token, expected);
        reply
    }
    async fn account_identity(&self, _: &TokenSet) -> Result<AccountIdentity> {
        unreachable!("refresh does not need account discovery")
    }
    fn apply_credential(&self, _: &TokenSet) -> Vec<(http::HeaderName, http::HeaderValue)> {
        Vec::new()
    }
    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }
    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(60)
    }
}

fn grant(access: &str, refresh: Option<&str>, expires_in_secs: i64) -> TokenSet {
    let mut grant = TokenSet::new(access);
    grant.refresh_token = refresh.map(str::to_owned);
    grant.expires_at = NOW.plus_secs(expires_in_secs);
    grant
}

fn fixture(original: &TokenSet) -> (tempfile::TempDir, Arc<VaultStore>) {
    let directory = tempfile::tempdir().unwrap();
    let vault = Arc::new(VaultStore::new(Vault::open(directory.path()).unwrap()));
    vault.save(SLOT, original).unwrap();
    (directory, vault)
}

#[tokio::test]
async fn overlapping_forced_refreshes_spend_a_single_use_token_once() {
    let original = grant("old access", Some("single use"), 20);
    let rotated = grant("new access", Some("replacement"), 3600);
    let (directory, vault) = fixture(&original);
    let endpoint = TokenEndpoint::new([("single use", Ok(rotated))]);
    let refresher = Refresher::with_clock(endpoint, vault, || NOW);

    let (a, b, c) = tokio::join!(
        refresher.ensure_fresh(SLOT, true),
        refresher.ensure_fresh(SLOT, true),
        refresher.ensure_fresh(SLOT, false),
    );
    for result in [a, b, c] {
        assert_eq!(result.unwrap().access_token, "new access");
    }
    let reopened = VaultStore::new(Vault::open(directory.path()).unwrap());
    assert_eq!(
        reopened
            .load(SLOT)
            .unwrap()
            .unwrap()
            .refresh_token
            .as_deref(),
        Some("replacement")
    );
    assert_eq!(*endpoint.calls.lock().unwrap(), ["single use"]);
}

#[tokio::test]
async fn transient_refusal_preserves_tokens_and_forced_repair_can_bypass_backoff() {
    let original = grant("still stored", Some("retryable"), 0);
    let (_directory, vault) = fixture(&original);
    let endpoint = TokenEndpoint::new([
        (
            "retryable",
            Err(Error::Io(std::io::Error::other("connection dropped"))),
        ),
        ("retryable", Ok(grant("rotated", Some("next"), 3600))),
    ]);
    let refresher = Refresher::with_clock(endpoint, vault.clone(), || NOW);

    assert_eq!(
        refresher.ensure_fresh(SLOT, false).await.unwrap_err().class,
        FailureClass::Transient
    );
    assert_eq!(
        refresher
            .ensure_fresh(SLOT, false)
            .await
            .unwrap()
            .access_token,
        "still stored"
    );
    assert_eq!(
        vault.load(SLOT).unwrap().unwrap().refresh_token.as_deref(),
        Some("retryable")
    );
    assert_eq!(*endpoint.calls.lock().unwrap(), ["retryable"]);

    assert_eq!(
        refresher
            .ensure_fresh(SLOT, true)
            .await
            .unwrap()
            .access_token,
        "rotated"
    );
    assert_eq!(*endpoint.calls.lock().unwrap(), ["retryable", "retryable"]);
}

#[tokio::test]
async fn signing_in_again_clears_the_permanent_verdict_for_the_previous_grant() {
    for (old, new) in [
        ("short old", "short new"),
        ("same-token-prefix.old", "same-token-prefix.new"),
        ("same access token", "same access token"),
    ] {
        let (_directory, vault) = fixture(&grant(old, None, 0));
        let endpoint =
            TokenEndpoint::new([("new grant", Ok(grant("renewed login", Some("next"), 3600)))]);
        let refresher = Refresher::with_clock(endpoint, vault.clone(), || NOW);

        for force in [false, true] {
            assert_eq!(
                refresher.ensure_fresh(SLOT, force).await.unwrap_err().class,
                FailureClass::Permanent
            );
        }
        assert!(endpoint.calls.lock().unwrap().is_empty());
        vault
            .save(SLOT, &grant(new, Some("new grant"), 10))
            .unwrap();
        assert_eq!(
            refresher
                .ensure_fresh(SLOT, false)
                .await
                .unwrap()
                .access_token,
            "renewed login",
            "the replacement of {old:?} with {new:?}",
        );
        assert_eq!(*endpoint.calls.lock().unwrap(), ["new grant"]);
    }
}

struct ReadOnlyVault(Arc<VaultStore>);

impl CredentialStore for ReadOnlyVault {
    fn load(&self, id: &str) -> Result<Option<TokenSet>> {
        self.0.load(id)
    }
    fn save(&self, _: &str, _: &TokenSet) -> Result<()> {
        Err(Error::Secret("fixture write failed".into()))
    }
}

#[tokio::test]
async fn an_unpersisted_rotation_is_reported_as_failure() {
    let (_directory, vault) = fixture(&grant("previous", Some("old grant"), 0));
    let endpoint =
        TokenEndpoint::new([("old grant", Ok(grant("unpersisted", Some("next"), 3600)))]);
    let refresher = Refresher::with_clock(endpoint, Arc::new(ReadOnlyVault(vault.clone())), || NOW);

    let error = refresher.ensure_fresh(SLOT, false).await.unwrap_err();
    assert_eq!(error.class, FailureClass::Transient);
    assert!(error.message.contains("could not be saved"));
    assert_eq!(vault.load(SLOT).unwrap().unwrap().access_token, "previous");
    assert_eq!(*endpoint.calls.lock().unwrap(), ["old grant"]);
}

#[test]
fn conditional_refresh_writes_preserve_independent_replacement() {
    let original = grant("old", Some("old grant"), 0);
    let replacement = grant("login", Some("new grant"), 3600);
    let rotated = grant("rotated", Some("rotated grant"), 3600);
    let (directory, stale) = fixture(&original);
    let independent = VaultStore::new(Vault::open(directory.path()).unwrap());
    independent.save(SLOT, &replacement).unwrap();
    assert!(!stale.replace_if_current(SLOT, &original, None).unwrap());
    assert!(!stale
        .replace_if_current(SLOT, &original, Some(&rotated))
        .unwrap());
    assert_eq!(
        independent.load(SLOT).unwrap().unwrap().access_token,
        "login"
    );
    assert!(stale.replace_if_current(SLOT, &replacement, None).unwrap());
    assert!(independent.load(SLOT).unwrap().is_none());
}
