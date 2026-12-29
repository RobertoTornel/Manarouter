use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use http::{HeaderName, HeaderValue};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use super::flow::ImpersonatingHttp;
use super::flow::{self, OAuthHttp};
use super::refresh::{endpoint_failure, oauth_failure, FailureClass};
use super::{expires_at_from_secs, oauth_error, Pkce, TokenSet};
use crate::error::Result;
use crate::ids::Millis;
use crate::published::mistral as published;

pub(crate) const LEEWAY_SECS: i64 = 30;

const WORKSPACE_PAGE_SIZE: u32 = 100;
const WORKSPACE_MAX_PAGES: u32 = 10;
const WORKSPACE_PAGE_TIMEOUT_SECS: u64 = 10;
const OIDC_HTTP_TIMEOUT_SECS: u64 = 15;

pub(crate) const KEY_ACCESS: &str = "oidc_access_token";
pub(crate) const KEY_REFRESH: &str = "oidc_refresh_token";
pub(crate) const KEY_ISSUER: &str = "oidc_issuer";
pub(crate) const KEY_CLIENT_ID: &str = "oidc_client_id";
pub(crate) const KEY_AUDIENCE: &str = "oidc_audience";
pub(crate) const KEY_SUBJECT: &str = "oidc_subject";
pub(crate) const KEY_NONCE: &str = "oidc_nonce";
pub(crate) const KEY_ID_TOKEN: &str = "oidc_id_token";

pub fn mistral_oidc_key_id_token() -> &'static str {
    KEY_ID_TOKEN
}
pub(crate) const KEY_ID_TOKEN_EXPIRES_AT: &str = "oidc_id_token_expires_at";
pub(crate) const KEY_TENANT: &str = "oidc_tenant";

fn millis_value(millis: Millis) -> Value {
    Value::from(millis.0)
}

fn millis_from(value: &Value) -> Option<Millis> {
    value.as_i64().map(Millis)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tenant {
    pub(crate) organization_id: String,
    pub(crate) workspace_id: Option<String>,
}

impl Tenant {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "organization_id".to_owned(),
            Value::String(self.organization_id.clone()),
        );
        if let Some(workspace_id) = &self.workspace_id {
            map.insert(
                "workspace_id".to_owned(),
                Value::String(workspace_id.clone()),
            );
        }
        Value::Object(map)
    }

    fn from_value(value: &Value) -> Option<Tenant> {
        let map = value.as_object()?;
        let organization_id = map
            .get("organization_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?
            .to_owned();
        let workspace_id = map
            .get("workspace_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        Some(Tenant {
            organization_id,
            workspace_id,
        })
    }
}

pub(crate) fn is_oidc_credential(tokens: &TokenSet) -> bool {
    tokens.extra.contains_key(KEY_ID_TOKEN)
        || tokens.extra_str("api_key") == Some(published::CLI_OIDC_MARKER)
}

#[derive(Debug, Clone)]
pub(crate) struct OidcEndpoints {
    pub(crate) issuer: String,
    pub(crate) authorization: String,
    pub(crate) token: String,
    pub(crate) jwks: String,
    pub(crate) jwks_keys_cached: Option<Vec<Value>>,
    pub(crate) id_token_signing_alg_values_supported: Option<Vec<String>>,
}

pub(crate) fn endpoints_from_discovery(body: &str) -> Result<OidcEndpoints> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("OIDC discovery document is not JSON: {e}")))?;
    let issuer = value
        .get("issuer")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| oauth_error("OIDC discovery document names no issuer"))?
        .trim_end_matches('/')
        .to_owned();
    let read = |key: &str| -> Result<String> {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| oauth_error(format!("OIDC discovery document names no {key}")))
    };
    Ok(OidcEndpoints {
        issuer,
        authorization: read("authorization_endpoint")?,
        token: read("token_endpoint")?,
        jwks: read("jwks_uri")?,
        jwks_keys_cached: None,
        id_token_signing_alg_values_supported: None,
    })
}

fn authorize_url(
    endpoints: &OidcEndpoints,
    state: &str,
    pkce: &Pkce,
    redirect_uri: &str,
) -> String {
    let nonce = expected_nonce(state);
    let mut url = format!("{}?", endpoints.authorization);
    url.push_str("response_type=code");
    url.push_str(&format!(
        "&client_id={}",
        flow::url_encode(published::CLI_CLIENT_ID)
    ));
    url.push_str(&format!("&redirect_uri={}", flow::url_encode(redirect_uri)));
    url.push_str(&format!(
        "&code_challenge={}",
        flow::url_encode(pkce.challenge())
    ));
    url.push_str("&code_challenge_method=S256");
    url.push_str(&format!("&state={}", flow::url_encode(state)));
    url.push_str(&format!("&nonce={}", flow::url_encode(&nonce)));
    url.push_str(&format!("&scope={}", flow::url_encode(published::SCOPES)));
    url.push_str(&format!(
        "&audience={}",
        flow::url_encode(published::CLI_AUDIENCE)
    ));
    url
}

fn expected_nonce(state: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"manarouter-vibe-oidc-nonce");
    h.update(state.as_bytes());
    URL_SAFE_NO_PAD.encode(h.finalize())
}

fn verify_jws(token: &str, keys: &[Value], allowed_algs: &[&str]) -> Result<Map<String, Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(oauth_error("ID token is not a three-part JWT"));
    }
    let header_bytes = URL_SAFE_NO_PAD
        .decode(parts[0].trim_end_matches('='))
        .map_err(|_| oauth_error("ID token header is not base64url"))?;
    let header: Value = serde_json::from_slice(&header_bytes)
        .map_err(|_| oauth_error("ID token header is not JSON"))?;
    let alg = header
        .get("alg")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("ID token header names no algorithm"))?;
    if !allowed_algs.contains(&alg) {
        return Err(oauth_error(format!(
            "ID token algorithm {alg:?} is not one this client accepts"
        )));
    }
    let kid = header.get("kid").and_then(Value::as_str);
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let signature = URL_SAFE_NO_PAD
        .decode(parts[2].trim_end_matches('='))
        .map_err(|_| oauth_error("ID token signature is not base64url"))?;

    let mut last_error = oauth_error("ID token matched no key in the issuer's JWKS");
    for key in keys {
        if let Some(key_alg) = key.get("alg").and_then(Value::as_str) {
            if key_alg != alg {
                continue;
            }
        }
        if let (Some(key_kid), Some(kid)) = (key.get("kid").and_then(Value::as_str), kid) {
            if key_kid != kid {
                continue;
            }
        }
        match verify_with_jwk(alg, key, signing_input.as_bytes(), &signature) {
            Ok(()) => {
                let payload = URL_SAFE_NO_PAD
                    .decode(parts[1].trim_end_matches('='))
                    .map_err(|_| oauth_error("ID token payload is not base64url"))?;
                return serde_json::from_slice(&payload)
                    .map_err(|_| oauth_error("ID token payload is not JSON"));
            }
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn verify_with_jwk(alg: &str, key: &Value, message: &[u8], signature: &[u8]) -> Result<()> {
    let kty = key
        .get("kty")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("JWK names no key type"))?;
    let b64 = |name: &str| -> Result<Vec<u8>> {
        key.get(name)
            .and_then(Value::as_str)
            .map(|v| URL_SAFE_NO_PAD.decode(v.trim_end_matches('=')))
            .transpose()
            .map_err(|_| oauth_error(format!("JWK field {name} is not base64url")))?
            .ok_or_else(|| oauth_error(format!("JWK has no {name}")))
    };
    match (kty, alg) {
        ("RSA", "RS256" | "RS384" | "RS512") => {
            let n = b64("n")?;
            let e = b64("e")?;
            let spki = rsa_spki(trim_leading_zeros(&n), trim_leading_zeros(&e));
            let algorithm: Alg = match alg {
                "RS256" => WEBPKI_RSA_SHA256,
                "RS384" => WEBPKI_RSA_SHA384,
                _ => WEBPKI_RSA_SHA512,
            };
            verify_with_algorithm(algorithm, &spki, message, signature)
        }
        ("EC", "ES256" | "ES384") => {
            let x = b64("x")?;
            let y = b64("y")?;
            let algorithm: Alg = match (alg, x.len(), y.len()) {
                ("ES256", 32, 32) => WEBPKI_ECDSA_P256,
                ("ES384", 48, 48) => WEBPKI_ECDSA_P384,
                _ => {
                    return Err(oauth_error(format!(
                        "ID token {alg} key does not match the curve's coordinate length"
                    )))
                }
            };
            let mut public = Vec::with_capacity(1 + x.len() + y.len());
            public.push(0x04);
            public.extend_from_slice(&x);
            public.extend_from_slice(&y);
            verify_with_algorithm(algorithm, &public, message, signature)
        }
        _ => Err(oauth_error(format!(
            "ID token algorithm {alg:?} with key type {kty:?} is not supported"
        ))),
    }
}

fn trim_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    &bytes[first..]
}

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        return vec![len as u8];
    }
    let big_endian: Vec<u8> = len
        .to_be_bytes()
        .into_iter()
        .skip_while(|byte| *byte == 0)
        .collect();
    let mut out = vec![0x80 | big_endian.len() as u8];
    out.extend_from_slice(&big_endian);
    out
}

fn rsa_spki(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut rsa_key = Vec::new();
    rsa_key.push(0x30);
    rsa_key.extend(der_len(der_int(n).len() + der_int(e).len()));
    rsa_key.extend(der_int(n));
    rsa_key.extend(der_int(e));
    rsa_key
}

fn der_int(bytes: &[u8]) -> Vec<u8> {
    let needs_pad = bytes.first().is_some_and(|first| first & 0x80 != 0);
    let mut out = Vec::new();
    out.push(0x02);
    out.extend(der_len(bytes.len() + usize::from(needs_pad)));
    if needs_pad {
        out.push(0x00);
    }
    out.extend(bytes);
    out
}

type Alg = &'static dyn rustls_pki_types::SignatureVerificationAlgorithm;

const WEBPKI_RSA_SHA256: Alg = webpki::ring::RSA_PKCS1_2048_8192_SHA256;
const WEBPKI_RSA_SHA384: Alg = webpki::ring::RSA_PKCS1_2048_8192_SHA384;
const WEBPKI_RSA_SHA512: Alg = webpki::ring::RSA_PKCS1_2048_8192_SHA512;
const WEBPKI_ECDSA_P256: Alg = webpki::ring::ECDSA_P256_SHA256;
const WEBPKI_ECDSA_P384: Alg = webpki::ring::ECDSA_P384_SHA384;

fn verify_with_algorithm(
    algorithm: Alg,
    public: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<()> {
    algorithm
        .verify_signature(public, message, signature)
        .map_err(|_| oauth_error("ID token signature does not verify against the issuer's key"))
}

pub(crate) struct RawTokenResponse {
    pub(crate) access_token: String,
    pub(crate) refresh_token: Option<String>,
    pub(crate) id_token: Option<String>,
    pub(crate) expires_in: i64,
}

pub(crate) fn parse_token_response(body: &str) -> Result<RawTokenResponse> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("OIDC token response is not JSON: {e}")))?;
    let token_type = value
        .get("token_type")
        .and_then(Value::as_str)
        .unwrap_or("bearer");
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(oauth_error(format!(
            "OIDC token response has an unsupported token type {token_type:?}"
        )));
    }
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| oauth_error("OIDC token response has no access_token"))?
        .to_owned();
    let expires_in = value
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|s| *s > 0)
        .ok_or_else(|| oauth_error("OIDC token response has no positive expires_in"))?;
    Ok(RawTokenResponse {
        access_token,
        refresh_token: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        id_token: value
            .get("id_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        expires_in,
    })
}

pub(crate) struct ValidatedIdToken {
    pub(crate) subject: String,
    pub(crate) id_token: String,
    pub(crate) id_token_expires_at: Millis,
}

pub(crate) fn validate_id_token(
    id_token: &str,
    endpoints: &OidcEndpoints,
    expected_nonce: Option<&str>,
    previous: Option<&TokenSet>,
) -> Result<ValidatedIdToken> {
    const SUPPORTED: [&str; 5] = ["RS256", "RS384", "RS512", "ES256", "ES384"];
    let allowed: Vec<&str> = SUPPORTED
        .iter()
        .copied()
        .filter(|alg| {
            advertised_algs(endpoints)
                .map(|set| set.iter().any(|a| a == alg))
                .unwrap_or(true)
        })
        .collect();
    if allowed.is_empty() {
        return Err(oauth_error(
            "OIDC issuer has no supported ID-token signing algorithm",
        ));
    }

    let claims = verify_jws(id_token, endpoints.jwks_keys(), &allowed)?;

    let iss = claims
        .get("iss")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("ID token carries no issuer claim"))?;
    if iss.trim_end_matches('/') != endpoints.issuer.trim_end_matches('/') {
        return Err(oauth_error(
            "ID token issuer does not match the OIDC issuer",
        ));
    }
    let audience_ok = match claims.get("aud") {
        Some(Value::String(aud)) => aud == published::CLI_CLIENT_ID,
        Some(Value::Array(auds)) => auds
            .iter()
            .filter_map(Value::as_str)
            .any(|aud| aud == published::CLI_CLIENT_ID),
        _ => false,
    };
    if !audience_ok {
        return Err(oauth_error(
            "ID token audience does not include this client",
        ));
    }
    let now = Millis::now().as_millis() / 1000;
    let exp = claims
        .get("exp")
        .and_then(Value::as_i64)
        .ok_or_else(|| oauth_error("ID token carries no expiry"))?;
    if now > exp + LEEWAY_SECS {
        return Err(oauth_error("ID token has expired"));
    }
    if let Some(iat) = claims.get("iat").and_then(Value::as_i64) {
        if iat > now + LEEWAY_SECS {
            return Err(oauth_error("ID token is issued in the future"));
        }
    }
    let subject = claims
        .get("sub")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| oauth_error("OIDC identity has no subject"))?
        .to_owned();

    match (expected_nonce, previous) {
        (Some(nonce), _) => {
            let claim = claims
                .get("nonce")
                .and_then(Value::as_str)
                .ok_or_else(|| oauth_error("ID token carries no nonce claim"))?;
            if !flow::state_matches(nonce, claim) {
                return Err(oauth_error("ID token nonce does not match the sign-in"));
            }
        }
        (None, Some(_)) => {
            if let Some(claim) = claims.get("nonce").and_then(Value::as_str) {
                let stored = previous
                    .and_then(|t| t.extra_str(KEY_NONCE))
                    .ok_or_else(|| {
                        oauth_error("OIDC re-login required: original nonce is unavailable")
                    })?;
                if !flow::state_matches(stored, claim) {
                    return Err(oauth_error("ID token nonce does not match the sign-in"));
                }
            }
        }
        (None, None) => {}
    }

    if let Some(prev) = previous {
        if let Some(stored) = prev.extra_str(KEY_SUBJECT) {
            if stored != subject {
                return Err(oauth_error(
                    "OIDC refresh changed the authenticated identity",
                ));
            }
        }
    }

    Ok(ValidatedIdToken {
        subject,
        id_token: id_token.to_owned(),
        id_token_expires_at: Millis((exp as i64).saturating_mul(1000)),
    })
}

fn advertised_algs(endpoints: &OidcEndpoints) -> Option<Vec<String>> {
    endpoints.id_token_signing_alg_values_supported.clone()
}

pub(crate) fn token_set_from_response(
    response: &RawTokenResponse,
    endpoints: &OidcEndpoints,
    validated: &ValidatedIdToken,
    previous: Option<&TokenSet>,
) -> TokenSet {
    let mut tokens = TokenSet::new(response.access_token.clone());
    tokens.refresh_token = Some(
        response
            .refresh_token
            .clone()
            .or_else(|| previous.as_ref().and_then(|t| t.refresh_token.clone()))
            .unwrap_or_default(),
    );
    tokens.expires_at = expires_at_from_secs(response.expires_in);
    tokens.token_type = "Bearer".to_owned();
    tokens.scopes = published::SCOPES.split(' ').map(str::to_owned).collect();

    let extra = &mut tokens.extra;
    extra.insert(
        KEY_ACCESS.into(),
        Value::String(response.access_token.clone()),
    );
    if let Some(refresh) = &tokens.refresh_token {
        extra.insert(KEY_REFRESH.into(), Value::String(refresh.clone()));
    }
    extra.insert(KEY_ISSUER.into(), Value::String(endpoints.issuer.clone()));
    extra.insert(
        KEY_CLIENT_ID.into(),
        Value::String(published::CLI_CLIENT_ID.to_owned()),
    );
    extra.insert(
        KEY_AUDIENCE.into(),
        Value::String(published::CLI_AUDIENCE.to_owned()),
    );
    extra.insert(KEY_SUBJECT.into(), Value::String(validated.subject.clone()));
    if let Some(nonce) = expected_nonce_of(previous) {
        extra.insert(KEY_NONCE.into(), Value::String(nonce));
    }
    extra.insert(
        KEY_ID_TOKEN.into(),
        Value::String(validated.id_token.clone()),
    );
    extra.insert(
        KEY_ID_TOKEN_EXPIRES_AT.into(),
        millis_value(validated.id_token_expires_at),
    );
    if let Some(tenant) = previous.and_then(tenant_of) {
        extra.insert(KEY_TENANT.into(), tenant.to_value());
    }
    tokens
}

fn expected_nonce_of(previous: Option<&TokenSet>) -> Option<String> {
    previous
        .and_then(|t| t.extra_str(KEY_NONCE))
        .map(str::to_owned)
}

pub(crate) fn identity_from_id_token(
    id_token: &str,
    tenant: &Tenant,
) -> Result<super::AccountIdentity> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err(oauth_error("ID token is not a three-part JWT"));
    }
    let payload = URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .map_err(|_| oauth_error("ID token payload is not base64url"))?;
    let claims: Value = serde_json::from_slice(&payload)
        .map_err(|_| oauth_error("ID token payload is not JSON"))?;
    let read = |key: &str| {
        claims
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let id = read("sub").ok_or_else(|| oauth_error("OIDC identity has no subject"))?;
    let email = read("email");
    let label = read("name")
        .or_else(|| email.clone())
        .or_else(|| read("preferred_username"))
        .unwrap_or_else(|| {
            tenant
                .workspace_id
                .clone()
                .unwrap_or_else(|| tenant.organization_id.clone())
        });
    Ok(super::AccountIdentity {
        id,
        label,
        email,
        plan: None,
    })
}

pub(crate) fn tenant_of(tokens: &TokenSet) -> Option<Tenant> {
    Tenant::from_value(tokens.extra.get(KEY_TENANT)?)
}

pub(crate) async fn discover_tenant(
    http: &dyn OAuthHttp,
    id_token: &str,
    workspace_id_override: Option<&str>,
) -> Result<Tenant> {
    let url_base = format!("{}{}", published::API, published::CLI_WORKSPACES_PATH);
    let mut offset: u32 = 0;
    for _page in 0..WORKSPACE_MAX_PAGES {
        let url = format!(
            "{}?limit={}&offset={}",
            url_base, WORKSPACE_PAGE_SIZE, offset
        );
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(WORKSPACE_PAGE_TIMEOUT_SECS),
            http.get(&url, &[("Authorization", &format!("Bearer {id_token}"))]),
        )
        .await
        .map_err(|_| oauth_error("timed out listing OIDC workspaces"))??;
        if reply.status == 401 {
            return Err(oauth_error("OIDC sign-in was refused; sign in again"));
        }
        if !(200..300).contains(&reply.status) {
            return Err(oauth_failure(
                FailureClass::Transient,
                PLATFORM_ID,
                format!("the workspace listing answered HTTP {}", reply.status),
            ));
        }
        let page: Value = serde_json::from_str(&reply.body)
            .map_err(|e| oauth_error(format!("the workspace listing is not JSON: {e}")))?;
        let workspaces = page
            .get("workspaces")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for workspace in &workspaces {
            let id = workspace
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let organization_id = workspace
                .get("organization_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if organization_id.is_empty() {
                continue;
            }
            let picked = match workspace_id_override {
                Some(want) => !want.is_empty() && id == want,
                None => true,
            };
            if picked {
                return Ok(Tenant {
                    organization_id: organization_id.to_owned(),
                    workspace_id: (!id.is_empty()).then(|| id.to_owned()),
                });
            }
        }
        if (workspaces.len() as u32) < WORKSPACE_PAGE_SIZE {
            break;
        }
        offset += WORKSPACE_PAGE_SIZE;
    }
    Err(oauth_error("No accessible OIDC workspace found"))
}

pub(crate) fn oidc_credential_headers(tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
    let mut headers = Vec::with_capacity(3);
    if let Some(id_token) = tokens.extra_str(KEY_ID_TOKEN) {
        if let Some(pair) = super::header("authorization", &format!("Bearer {id_token}")) {
            headers.push(pair);
        }
    }
    if let Some(tenant) = tenant_of(tokens) {
        if let Some(pair) = super::header("x-external-organization-id", &tenant.organization_id) {
            headers.push(pair);
        }
        if let Some(workspace_id) = &tenant.workspace_id {
            if let Some(pair) = super::header("x-external-workspace-id", workspace_id) {
                headers.push(pair);
            }
        }
    }
    headers
}

impl OidcEndpoints {
    fn jwks_keys(&self) -> &[Value] {
        self.jwks_keys_cached.as_deref().unwrap_or(&[])
    }
}

async fn discover(http: &dyn OAuthHttp) -> Result<OidcEndpoints> {
    let url = format!("{}{}", published::CLI_ISSUER, published::CLI_DISCOVERY_PATH);
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(OIDC_HTTP_TIMEOUT_SECS),
        http.get(&url, &[("Accept", "application/json")]),
    )
    .await
    .map_err(|_| oauth_error("timed out fetching the OIDC discovery document"))??;
    if !(200..300).contains(&reply.status) {
        return Err(oauth_failure(
            FailureClass::Transient,
            PLATFORM_ID,
            format!("the OIDC discovery document answered HTTP {}", reply.status),
        ));
    }
    let document: Value = serde_json::from_str(&reply.body)
        .map_err(|e| oauth_error(format!("OIDC discovery document is not JSON: {e}")))?;
    let advertised = document
        .get("id_token_signing_alg_values_supported")
        .and_then(Value::as_array)
        .map(|algs| {
            algs.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
    let mut endpoints = endpoints_from_discovery(&reply.body)?;
    endpoints.id_token_signing_alg_values_supported = advertised;
    let jwks = fetch_jwks(http, &endpoints.jwks).await?;
    endpoints.jwks_keys_cached = Some(jwks);
    Ok(endpoints)
}

async fn fetch_jwks(http: &dyn OAuthHttp, jwks_uri: &str) -> Result<Vec<Value>> {
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(OIDC_HTTP_TIMEOUT_SECS),
        http.get(jwks_uri, &[("Accept", "application/json")]),
    )
    .await
    .map_err(|_| oauth_error("timed out fetching the OIDC JWKS"))??;
    if !(200..300).contains(&reply.status) {
        return Err(oauth_failure(
            FailureClass::Transient,
            PLATFORM_ID,
            format!("the OIDC JWKS answered HTTP {}", reply.status),
        ));
    }
    let value: Value = serde_json::from_str(&reply.body)
        .map_err(|e| oauth_error(format!("the OIDC JWKS is not JSON: {e}")))?;
    Ok(value
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

async fn exchange_code(
    http: &dyn OAuthHttp,
    endpoints: &OidcEndpoints,
    code: &str,
    code_verifier: &str,
) -> Result<RawTokenResponse> {
    let reply = http
        .post_form(
            &endpoints.token,
            &[("Accept", "application/json")],
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", published::CLI_REDIRECT_URI),
                ("client_id", published::CLI_CLIENT_ID),
                ("code_verifier", code_verifier),
            ],
        )
        .await?;
    if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
        return Err(oauth_failure(failure.0, "mistral-vibe-api", failure.1));
    }
    parse_token_response(&reply.body)
}

pub(crate) fn refresh_request_body(refresh_token: &str) -> Vec<(String, String)> {
    vec![
        ("grant_type".to_owned(), "refresh_token".to_owned()),
        ("refresh_token".to_owned(), refresh_token.to_owned()),
        ("client_id".to_owned(), published::CLI_CLIENT_ID.to_owned()),
    ]
}

async fn refresh_tokens(
    http: &dyn OAuthHttp,
    endpoints: &OidcEndpoints,
    refresh_token: &str,
    previous: &TokenSet,
) -> Result<TokenSet> {
    let pairs = refresh_request_body(refresh_token);
    let owned: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let reply = http
        .post_form(&endpoints.token, &[("Accept", "application/json")], &owned)
        .await?;
    if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
        return Err(oauth_failure(failure.0, "mistral-vibe-api", failure.1));
    }
    let response = parse_token_response(&reply.body)?;
    let validated = if let Some(id_token) = &response.id_token {
        validate_id_token(id_token, endpoints, None, Some(previous))?
    } else {
        let stored = previous
            .extra_str(KEY_ID_TOKEN)
            .ok_or_else(|| oauth_error("OIDC refresh returned no ID token and none is stored"))?
            .to_owned();
        let expires_at = previous
            .extra
            .get(KEY_ID_TOKEN_EXPIRES_AT)
            .and_then(millis_from)
            .unwrap_or(previous.expires_at);
        ValidatedIdToken {
            subject: previous
                .extra_str(KEY_SUBJECT)
                .unwrap_or_default()
                .to_owned(),
            id_token: stored,
            id_token_expires_at: expires_at,
        }
    };
    let mut tokens = token_set_from_response(&response, endpoints, &validated, Some(previous));
    if response.id_token.is_none() {
        tokens.extra.insert(
            KEY_ID_TOKEN.into(),
            Value::String(validated.id_token.clone()),
        );
        tokens.extra.insert(
            KEY_ID_TOKEN_EXPIRES_AT.into(),
            millis_value(validated.id_token_expires_at),
        );
    }
    Ok(tokens)
}

pub(crate) const PLATFORM_ID: &str = "mistral-vibe-api";

pub(crate) struct OidcFlow;

impl OidcFlow {
    pub(crate) fn authorization_url(
        &self,
        state: &str,
        pkce: Option<&Pkce>,
        _port: u16,
    ) -> Result<String> {
        let pkce =
            pkce.ok_or_else(|| oauth_error("Mistral OIDC login requires a PKCE verifier"))?;
        let endpoints = OidcEndpoints {
            issuer: published::CLI_ISSUER.to_owned(),
            authorization: format!("{}{}", published::CLI_ISSUER, "/oauth2/auth"),
            token: format!("{}{}", published::CLI_ISSUER, "/oauth2/token"),
            jwks: format!("{}{}", published::CLI_ISSUER, "/.well-known/jwks.json"),
            jwks_keys_cached: None,
            id_token_signing_alg_values_supported: None,
        };
        Ok(authorize_url(
            &endpoints,
            state,
            pkce,
            published::CLI_REDIRECT_URI,
        ))
    }

    pub(crate) async fn finish(
        &self,
        code: &str,
        state: &str,
        pkce: Option<&Pkce>,
    ) -> Result<TokenSet> {
        let pkce =
            pkce.ok_or_else(|| oauth_error("Mistral OIDC exchange requires a PKCE verifier"))?;
        let http = ImpersonatingHttp::new()?;
        let endpoints = discover(&http).await?;
        let response = exchange_code(&http, &endpoints, code, pkce.verifier()).await?;
        let id_token = response
            .id_token
            .as_deref()
            .ok_or_else(|| oauth_error("OIDC response did not include an ID token"))?;
        let validated =
            validate_id_token(id_token, &endpoints, Some(&expected_nonce(state)), None)?;
        let mut tokens = token_set_from_response(&response, &endpoints, &validated, None);
        let tenant = discover_tenant(&http, &validated.id_token, None).await?;
        tokens.extra.insert(KEY_TENANT.into(), tenant.to_value());
        Ok(tokens)
    }

    pub(crate) async fn refresh(
        &self,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        let http = ImpersonatingHttp::new()?;
        let endpoints = discover(&http).await?;
        refresh_tokens(&http, &endpoints, refresh_token, previous).await
    }
}
