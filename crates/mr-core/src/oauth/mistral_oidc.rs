//! OIDC sign-in for the Mistral Vibe CLI (3.2.0) — the credential mode the CLI itself uses.
//!
//! The desktop-app flow in [`super::mistral_api`] ends in a *platform API key*: Mistral's
//! console exchanges the finished browser sign-in for a key. The CLI instead runs a plain OIDC
//! authorization-code flow against `auth.mistral.ai` and puts the resulting **ID token** on the
//! wire. Same login page, different credential shape — which is why this module exists rather
//! than the API-key path growing a flag.
//!
//! Which billing bucket a request spends is decided by the request body's `metadata` block, not
//! by this credential (see [`super::mistral_api`]); and no probe has recorded this ID token
//! completing a request on the REST surface at all — Mistral answered `401 "Invalid API Key"` to
//! it in every live attempt (Dec 2026), which is why the conductor defaults this platform's
//! sign-in to the API-key screen flow and this module stays as the offered alternative.
//!
//! The protocol facts come from the 3.2.0 wheel (`vibe/setup/auth/_oidc_client.py` and
//! siblings); where the wheel is strict, so is this module:
//!
//! * **Public client.** No secret exists. Discovery (`GET {issuer}/.well-known/`
//!   `openid-configuration`) must name the issuer and both endpoints; the exchange posts
//!   `grant_type`, `code`, `redirect_uri`, `client_id` and `code_verifier` as a
//!   form — `client_secret` appears nowhere.
//! * **S256 PKCE, `state` and `nonce`.** `state` is minted by the session layer and
//!   checked on the callback; `nonce` is this module's secret, bound into the authorize URL
//!   and verified inside the ID token's claims after the exchange.
//! * **ID-token validation on every token response** (sign-in *and* refresh): signature
//!   against the issuer's JWKS (RSA PKCS#1 and ECDSA P-256/P-384, the algorithms the
//!   intersection of the discovery list and the ones below admits), `iss`/`aud`/`exp`/
//!   `iat` with a 30-second leeway, a non-empty `sub` that never changes across refreshes,
//!   and the `nonce` claim.
//! * **The wire credential is the ID token**, scoped by tenant headers learned once at
//!   sign-in from `/v1/users/me/workspaces`. A refresh rotates the ID token but never
//!   re-asks that endpoint: the tenant was picked by a human-visible workspace list, and
//!   silently re-picking it would let a background refresh move spend to a different
//!   workspace.
//!
//! Storage rides in [`TokenSet::extra`]: `access_token`/`refresh_token`/`expires_at`
//! keep their OAuth meaning (the *access* token and its lifetime — the refresher's clock),
//! while `oidc_id_token` holds the wire credential and `oidc_id_token_expires_at` its own
//! shorter life. Nothing sensitive is ever logged: the `Debug` types here carry shapes only,
//! and errors quote claims no narrower than the token itself.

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

/// How far past a claim boundary (`exp`, `iat`) a token is still accepted: the wheel's
/// `leeway=30`. Clocks skew; tokens do not care about our clock, only about the issuer's.
pub(crate) const LEEWAY_SECS: i64 = 30;

/// Workspace-list page size the CLI requests (`_PAGE_SIZE`).
const WORKSPACE_PAGE_SIZE: u32 = 100;
/// Workspace-list page cap (`_MAX_PAGES`): 10 pages of 100 workspaces is already more than
/// any human belongs to; past it the listing is treated as unbounded and refused.
const WORKSPACE_MAX_PAGES: u32 = 10;
/// Per-page timeout for the workspace walk (`_PAGE_TIMEOUT_S`).
const WORKSPACE_PAGE_TIMEOUT_SECS: u64 = 10;
/// Per-request timeout for the OIDC discovery, token and JWKS calls.
const OIDC_HTTP_TIMEOUT_SECS: u64 = 15;

// -- Extra-key schema ---------------------------------------------------------
//
// These keys live in TokenSet.extra (flattened into the stored JSON). They are the module's
// whole persistence story: a round trip through the vault must reproduce them byte for byte.

/// The OIDC access token itself; also copied to `TokenSet::access_token` so tooling that
/// reads only the OAuth surface sees a live value.
pub(crate) const KEY_ACCESS: &str = "oidc_access_token";
/// The refresh grant's long-lived secret; also `TokenSet::refresh_token`.
pub(crate) const KEY_REFRESH: &str = "oidc_refresh_token";
/// The issuer the tokens were minted by; refreshes are refused against a different one.
pub(crate) const KEY_ISSUER: &str = "oidc_issuer";
/// The public client id the grant belongs to.
pub(crate) const KEY_CLIENT_ID: &str = "oidc_client_id";
/// The audience the grant was requested for.
pub(crate) const KEY_AUDIENCE: &str = "oidc_audience";
/// The authenticated subject; must never change across a refresh.
pub(crate) const KEY_SUBJECT: &str = "oidc_subject";
/// The `nonce` the sign-in bound; refreshed ID tokens are checked against it too.
pub(crate) const KEY_NONCE: &str = "oidc_nonce";
/// The **wire credential**: the signed ID token exactly as the issuer minted it.
pub(crate) const KEY_ID_TOKEN: &str = "oidc_id_token";

/// The public name of [`KEY_ID_TOKEN`], for surfaces outside the oauth tree (the quota reader)
/// that must name the same `extra` field without the module being reachable from there.
pub fn mistral_oidc_key_id_token() -> &'static str {
    KEY_ID_TOKEN
}
/// The ID token's own expiry (Millis), independent of the access token's.
pub(crate) const KEY_ID_TOKEN_EXPIRES_AT: &str = "oidc_id_token_expires_at";
/// The tenant learned once at sign-in: `{"organization_id": .., "workspace_id": ..}`.
pub(crate) const KEY_TENANT: &str = "oidc_tenant";

/// Millis fields in `extra` are stored as integer milliseconds.
fn millis_value(millis: Millis) -> Value {
    Value::from(millis.0)
}

fn millis_from(value: &Value) -> Option<Millis> {
    value.as_i64().map(Millis)
}

/// The tenant a completion request is scoped to, read from a stored token set.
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

/// Whether a stored token set is an OIDC credential of this module rather than a Mistral
/// platform API key. The relay branches on this to decide which credential goes on the wire.
pub(crate) fn is_oidc_credential(tokens: &TokenSet) -> bool {
    tokens.extra.contains_key(KEY_ID_TOKEN)
        || tokens.extra_str("api_key") == Some(published::CLI_OIDC_MARKER)
}

/// Which endpoints the flow talks to. Parsed from the issuer's discovery document, never
/// assembled from strings, so an issuer that moves its endpoints is followed rather than
/// broken — and one that names a different issuer is refused.
#[derive(Debug, Clone)]
pub(crate) struct OidcEndpoints {
    pub(crate) issuer: String,
    pub(crate) authorization: String,
    pub(crate) token: String,
    pub(crate) jwks: String,
    /// The issuer's JWKS, fetched with discovery and cached on the struct: one round trip,
    /// not one per token call.
    pub(crate) jwks_keys_cached: Option<Vec<Value>>,
    /// The advertised ID-token signing algorithms from the discovery document, or `None`
    /// when the document said nothing (then every supported algorithm is allowed, which is
    /// what a silent issuer deserves rather than a refusal).
    pub(crate) id_token_signing_alg_values_supported: Option<Vec<String>>,
}

/// Parse and validate a discovery document. The wheel requires the issuer and all three
/// endpoints; a document that skips any of them is a discovery failure, not a fallback.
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

/// The authorize URL for one sign-in attempt.
///
/// `nonce` rides in the URL and must reach [`exchange`] with the code, so the session
/// layer's `state` carries it: the state minted for the callback is combined with the
/// nonce through SHA-256 into a second, independent value, and [`expected_nonce`] reverses
/// the combination at exchange time. The nonce never touches storage before the token
/// response validates, and never appears in an error.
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

/// The nonce the ID token must carry for a sign-in minted with `state`.
fn expected_nonce(state: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"manarouter-vibe-oidc-nonce");
    h.update(state.as_bytes());
    URL_SAFE_NO_PAD.encode(h.finalize())
}

/// Validate an ID token's JWS signature against one JWK from the issuer's key set.
///
/// The algorithms are the RFC 7518 set the wheel accepts, mapped onto the ring
/// implementations already in the dependency tree: RSA PKCS#1 v1.5 with SHA-256/384/512 and
/// ECDSA P-256/P-384 over SHA-256/384 in ASN.1 (JWS) form. Anything else - EdDSA, PSS,
/// `none` - is refused, not attempted: a JWS algorithm an issuer never advertised is a
/// downgrade attempt.
///
/// The JWK's key material is rebuilt into the encoding the verifier expects: RSA \`(n, e)\`
/// big-endian without leading zeros, EC P-256/P-384 as the uncompressed \`04 || x || y\`
/// point. The signing input is the JWS \`header.payload\` segment; the signature is the
/// base64url-decoded third segment.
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

/// Decode one JWK into key bytes and hand the triple to the algorithm table.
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
            // ring's RSA verifier parses the public key as the DER SubjectPublicKeyInfo
            // encoding; the (n, e) JWK fields are re-encoded into that SPKI below so a JWKS
            // key never has to pass through a full certificate. RFC 3279 §2.3.1: the
            // subjectPublicKey is a BIT STRING wrapping the RSAPublicKey SEQUENCE of
            // INTEGERs, and the algorithm identifier is rsaEncryption with NULL params.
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
            // The trait's `public_key` is the `subjectPublicKey` value, not the whole SPKI: for
            // an EC key that is the uncompressed point `0x04 || x || y`, which is exactly what
            // ring's ECDSA verifiers parse. A coordinate whose length does not match the named
            // curve is a malformed key rather than a verification failure to retry.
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

/// Encode a DER length: short form under 0x80, long form otherwise.
///
/// A 2048-bit RSA modulus is 256 bytes, so the wrapping `RSAPublicKey` SEQUENCE is 265 —
/// past the short form. Encoding that as `0x81 0x09` (the low byte only) produced a
/// structurally valid-looking key that could never verify: the live login failed with
/// "ID token signature does not verify against the issuer's key" until this carried the
/// real length. The long form takes as many bytes as the length needs, big-endian.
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
    // ring's RSA verifier parses the public key as the DER RSAPublicKey SEQUENCE:
    //   RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }
    // (NOT the full SPKI wrapper — the SPKI is only used for X.509 certificate chains.)
    let mut rsa_key = Vec::new();
    rsa_key.push(0x30);
    rsa_key.extend(der_len(der_int(n).len() + der_int(e).len()));
    rsa_key.extend(der_int(n));
    rsa_key.extend(der_int(e));
    rsa_key
}

/// Encode a DER INTEGER from unsigned big-endian magnitude bytes.
///
/// DER INTEGERs are signed, so a magnitude whose top bit is set would read as negative and
/// needs a leading 0x00. A 2048-bit modulus almost always has its top bit set, which is why
/// omitting this pad makes the key parse into a *negative* modulus and every signature fail.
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

/// The algorithm table: webpki's ring-backed verifiers, which are the same
/// `ring::signature::UnparsedPublicKey` verifications the tree already builds. The SPKI is the
/// full structure above; the verifier takes (public key bytes, message, signature) directly.
type Alg = &'static dyn rustls_pki_types::SignatureVerificationAlgorithm;

const WEBPKI_RSA_SHA256: Alg = webpki::ring::RSA_PKCS1_2048_8192_SHA256;
const WEBPKI_RSA_SHA384: Alg = webpki::ring::RSA_PKCS1_2048_8192_SHA384;
const WEBPKI_RSA_SHA512: Alg = webpki::ring::RSA_PKCS1_2048_8192_SHA512;
const WEBPKI_ECDSA_P256: Alg = webpki::ring::ECDSA_P256_SHA256;
const WEBPKI_ECDSA_P384: Alg = webpki::ring::ECDSA_P384_SHA384;

/// Verify one signature with a webpki algorithm. A failed verification is a malformed-or-
/// forged token either way, and the two are deliberately indistinguishable here.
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

// -- Token-response handling --------------------------------------------------

/// One token-endpoint reply, validated. `id_token` may be absent on a refresh that did not
/// rotate it (the wheel falls back to the previous one); every other field is required.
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

/// Everything the claims validation checks, checked. Returns the validated pieces a caller
/// stores: subject, ID token expiry (Millis) and the nonce that must be carried forward.
///
/// `previous` is the stored credential on a refresh (`None` at sign-in). Its presence
/// changes three checks: the subject must not change, the nonce claim (when present) must
/// match the *stored* one, and an absent `id_token` means "keep the previous one" rather
/// than an error — the wheel's exact fallback order.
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
    // The advertised-algorithms gate: intersect what discovery advertises with what this
    // client can actually verify. An issuer advertising only EdDSA has no common ground
    // with us and the flow must say so rather than skip verification.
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
    // aud may be a string or the single-element array RFC 7519 allows; the client id must
    // be *the* audience (an azp-style multi-audience token is not ours).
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

    // Nonce: required at sign-in; on refresh the claim may be absent (the wheel accepts
    // that) but when present it must equal the stored sign-in nonce.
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

/// The advertised algorithm list, cached alongside the endpoints after discovery. Stored in
/// the endpoints struct by [`discover`]; parsed here so tests can drive it directly.
fn advertised_algs(endpoints: &OidcEndpoints) -> Option<Vec<String>> {
    endpoints.id_token_signing_alg_values_supported.clone()
}

/// The stored credential shape, built from a validated token response.
///
/// `previous` (a refresh) pins the immutable fields: issuer, client id, audience, nonce and
/// tenant all survive untouched; only the token material and its clocks rotate.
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

/// The nonce a stored credential carries; a refresh keeps the sign-in's value.
fn expected_nonce_of(previous: Option<&TokenSet>) -> Option<String> {
    previous
        .and_then(|t| t.extra_str(KEY_NONCE))
        .map(str::to_owned)
}

/// The claim-shape half of [`validate_id_token`], without signature or nonce checks: every
/// structural rule (iss/aud/exp/iat/sub) applied to claims the caller already trusts the
/// signature of. Kept as its own function because the tests drive it directly and because
/// `validate_id_token` composes it with the JWS and nonce gates.
#[cfg(test)]
fn claim_gate_accepts(claims: &Value, endpoints: &OidcEndpoints) -> bool {
    let iss = claims
        .get("iss")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if iss.trim_end_matches('/') != endpoints.issuer.trim_end_matches('/') {
        return false;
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
        return false;
    }
    let now = Millis::now().as_millis() / 1000;
    let exp = match claims.get("exp").and_then(Value::as_i64) {
        Some(exp) => exp,
        None => return false,
    };
    if now > exp + LEEWAY_SECS {
        return false;
    }
    if let Some(iat) = claims.get("iat").and_then(Value::as_i64) {
        if iat > now + LEEWAY_SECS {
            return false;
        }
    }
    matches!(
        claims.get("sub").and_then(Value::as_str),
        Some(sub) if !sub.is_empty()
    )
}

/// The refresh-side gate on top of [`claim_gate_accepts`]: subject identity and the stored
/// sign-in nonce must both survive.
#[cfg(test)]
fn refresh_gate_accepts(claims: &Value, previous: &TokenSet) -> bool {
    let subject = claims
        .get("sub")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if previous.extra_str(KEY_SUBJECT) != Some(subject) {
        return false;
    }
    match (
        claims.get("nonce").and_then(Value::as_str),
        previous.extra_str(KEY_NONCE),
    ) {
        (Some(claim), Some(stored)) => flow::state_matches(stored, claim),
        (None, _) => true,
        (Some(_), None) => false,
    }
}

/// The account identity an OIDC sign-in already carries in its ID token.
///
/// The reference CLI finishes a sign-in with discovery, exchange, ID-token validation and a
/// save — it never asks the console who the user is. The console's `/api/vibe/whoami` and
/// `/api/vibe/account-context` both answer 401 to a `user token` (they only accept API
/// keys), so calling them here turned every successful sign-in into a permanent failure.
///
/// The claims are as authoritative as the identity endpoint would be: the token was
/// signature-checked against the issuer's JWKS immediately before this runs, so `sub` is the
/// subject the issuer vouches for, and `email`/`name` are the same profile the consent
/// screen listed. `plan` stays absent: it is billing data, not a claim.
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
    // The label is what the panel lists: the person's name when the issuer released one,
    // else their email, else the workspace they signed in to.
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

/// Read the stored tenant out of a token set.
pub(crate) fn tenant_of(tokens: &TokenSet) -> Option<Tenant> {
    Tenant::from_value(tokens.extra.get(KEY_TENANT)?)
}

// -- Workspace discovery ------------------------------------------------------

/// The one workspace the flow picks, from the ID-token-bearer listing.
///
/// The CLI walks `GET /v1/users/me/workspaces?limit=100&offset=N` with **only** the ID token
/// attached — no tenant headers yet, there is no tenant before this call — and picks the
/// workspace whose id matches `VIBE_CLI_OIDC_WORKSPACE_ID` when the operator pinned one,
/// otherwise the first entry. A 401 means the ID token itself was refused (re-login); an
/// exhausted walk with nothing in it is the wheel's "No accessible OIDC workspace found".
/// Redirects are refused rather than followed: the surface answers on its origin, and a
/// redirect here would be a hijack, not a bounce.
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

/// Header pair set for an OIDC credential: exactly what the CLI 3.2.0 puts on a completion
/// request (`_cli_oidc_platform_credentials.py`) — the ID token as bearer, then the tenant
/// headers, with the workspace header omitted entirely when no workspace was picked (an
/// empty value would be a hard upstream refusal, not an empty scope).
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

// -- HTTP steps (discovery, exchange, refresh) ---------------------------------

impl OidcEndpoints {
    /// The cached JWKS keys; empty until discovery has fetched them.
    fn jwks_keys(&self) -> &[Value] {
        self.jwks_keys_cached.as_deref().unwrap_or(&[])
    }
}

/// Fetch discovery + JWKS in one step (the wheel fetches JWKS lazily per validation; fetching
/// it with discovery keeps the exchange to one round trip before the token call).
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
    // One round trip for both: the JWKS is needed at the first validation anyway, and a
    // discovery document that advertises a jwks_uri nobody can read is a broken issuer.
    let jwks = fetch_jwks(http, &endpoints.jwks).await?;
    endpoints.jwks_keys_cached = Some(jwks);
    Ok(endpoints)
}

/// Fetch the issuer's JWKS and return its keys.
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

/// The exchange: form body exactly as the wheel posts it. `client_secret` appears nowhere —
/// this is a public client, and sending an empty secret would be refused as a client mismatch.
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

/// The refresh grant: form body, `client_id`, **no** `scope` (the wheel omits it and the
/// issuer rejects a narrowed or repeated scope on this client), **no** `client_secret`.
pub(crate) fn refresh_request_body(refresh_token: &str) -> Vec<(String, String)> {
    vec![
        ("grant_type".to_owned(), "refresh_token".to_owned()),
        ("refresh_token".to_owned(), refresh_token.to_owned()),
        ("client_id".to_owned(), published::CLI_CLIENT_ID.to_owned()),
    ]
}

/// The refresh: exchange's sibling with the different grant. The validated response replaces
/// the token material; issuer, client id, audience, subject, nonce and tenant are pinned from
/// the previous set and never re-fetched.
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
    // An ID token may be absent on refresh: the wheel keeps the previous one. Validation of
    // the *new* one (when present) still runs in full.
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
    // The wheel's fallback: no rotated ID token means the previous one stays exactly as it
    // was, expiry included.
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

// -- Platform surface ----------------------------------------------------------

/// The platform id both modes share: one provider, two credential shapes.
pub(crate) const PLATFORM_ID: &str = "mistral-vibe-api";

/// The OIDC half of the Mistral Vibe platform.
///
/// Sign-in: [`super::session`]'s browser flow binds the fixed 8766 loopback port, the
/// operator's browser returns the code, and [`finish`] runs discovery, the exchange, ID-token
/// validation and the workspace walk. Refresh: [`refresh`] rotates the token material only.
pub(crate) struct OidcFlow;

impl OidcFlow {
    /// The authorize URL for a sign-in attempt whose listener is bound to `_port`.
    ///
    /// The port is accepted for the session layer's signature and deliberately unused: the
    /// CLI's registration pins the redirect to 8766 and the issuer compares byte for byte.
    pub(crate) fn authorization_url(
        &self,
        state: &str,
        pkce: Option<&Pkce>,
        _port: u16,
    ) -> Result<String> {
        let pkce =
            pkce.ok_or_else(|| oauth_error("Mistral OIDC login requires a PKCE verifier"))?;
        // Discovery is deferred to the exchange so the authorize URL can be built without a
        // network round trip first (the panel shows it immediately); the authorization
        // endpoint is the issuer's stable well-known location, validated against discovery
        // before the code is spent.
        let endpoints = OidcEndpoints {
            issuer: published::CLI_ISSUER.to_owned(),
            authorization: format!("{}{}", published::CLI_ISSUER, "/oauth2/auth"),
            token: format!("{}{}", published::CLI_ISSUER, "/oauth2/token"),
            // Probed 2026-12-03: /oauth2/jwks answers 404; the issuer publishes the key set
            // at the well-known path below. Discovery is what normally supplies this, so the
            // fallback only matters when the document cannot be read.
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

    /// Complete a sign-in: exchange the callback code, validate the ID token against the
    /// live discovery document and JWKS, then walk the workspace list for the tenant.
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
        // The authorization endpoint actually used must be the one discovery names: a
        // mismatch means the issuer moved its surface (or something intercepted it).
        // UNCERTAIN: the wheel compares exact strings; an issuer that reorders its query
        // defaults would fail this check, which is the safe direction to fail in.
        let response = exchange_code(&http, &endpoints, code, pkce.verifier()).await?;
        let id_token = response
            .id_token
            .as_deref()
            .ok_or_else(|| oauth_error("OIDC response did not include an ID token"))?;
        let validated =
            validate_id_token(id_token, &endpoints, Some(&expected_nonce(state)), None)?;
        let mut tokens = token_set_from_response(&response, &endpoints, &validated, None);
        // The tenant walk happens only here, never on refresh.
        let tenant = discover_tenant(&http, &validated.id_token, None).await?;
        tokens.extra.insert(KEY_TENANT.into(), tenant.to_value());
        Ok(tokens)
    }

    /// Rotate the token material for an existing OIDC credential.
    ///
    /// The tenant is *not* re-discovered: it was picked once, by the sign-in, and a
    /// background refresh silently moving spend to a different workspace would be a billing
    /// change the operator never approved.
    pub(crate) async fn refresh(
        &self,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        let http = ImpersonatingHttp::new()?;
        // discover() already fetched the JWKS: the refresh validates the rotated ID token
        // against exactly the keys sign-in would have used.
        let endpoints = discover(&http).await?;
        refresh_tokens(&http, &endpoints, refresh_token, previous).await
    }
}
// -- Unit tests -----------------------------------------------------------------
//
// Every test is offline: the protocol surface is driven through the pure functions
// (discovery parsing, token parsing, claims validation with a pre-built JWK, tenant
// selection with a canned listing), so a regression here is about shapes and refusals,
// never about the network.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::flow::HttpReply;
    use ring::rand::SystemRandom;
    use ring::signature::EcdsaKeyPair;
    use ring::signature::KeyPair as _;
    use ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING;
    use serde_json::json;
    /// Sign a test JWT with the ES256 key whose public half the tests publish as a JWK.
    fn es256_sign(signing_input: &str) -> String {
        let pair = test_key_pair();
        let signature = pair
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .expect("signing succeeds");
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    }

    /// A JWK for the ES256 test key: raw 32-byte coordinates, base64url.
    fn es256_jwk(x: &[u8], y: &[u8]) -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "alg": "ES256",
            "x": URL_SAFE_NO_PAD.encode(x),
            "y": URL_SAFE_NO_PAD.encode(y),
        })
    }

    fn base64url_json(value: &Value) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap())
    }

    fn endpoints() -> OidcEndpoints {
        OidcEndpoints {
            issuer: published::CLI_ISSUER.to_owned(),
            authorization: "https://auth.mistral.ai/oauth2/auth".to_owned(),
            token: "https://auth.mistral.ai/oauth2/token".to_owned(),
            jwks: "https://auth.mistral.ai/.well-known/jwks.json".to_owned(),
            jwks_keys_cached: None,
            id_token_signing_alg_values_supported: None,
        }
    }

    /// A fixed P-256 key for the test signer, as a complete PKCS#8 v1 document: the private
    /// scalar is the 32-byte sequence 1..32, and the public point is that scalar times the
    /// generator. Both halves are constants — the point was derived from the scalar once
    /// (curve arithmetic the test does not need to repeat) and is asserted equal to what ring
    /// parses, so a transcription slip fails loudly here rather than silently in a claim.
    const TEST_PKCS8: [u8; 138] = [
        0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d,
        0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30,
        0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09,
        0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18,
        0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x20, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0x51,
        0x5c, 0x3d, 0x6e, 0xb9, 0xe3, 0x96, 0xb9, 0x04, 0xd3, 0xfe, 0xca, 0x7f, 0x54, 0xfd, 0xcd,
        0x0c, 0xc1, 0xe9, 0x97, 0xbf, 0x37, 0x5d, 0xca, 0x51, 0x5a, 0xd0, 0xa6, 0xc3, 0xb4, 0x03,
        0x5f, 0x45, 0x36, 0xbe, 0x3a, 0x50, 0xf3, 0x18, 0xfb, 0xf9, 0xa5, 0x47, 0x59, 0x02, 0xa2,
        0x21, 0x50, 0x2b, 0xef, 0x0d, 0x57, 0xe0, 0x8c, 0x53, 0xb2, 0xcc, 0x0a, 0x56, 0xf1, 0x7d,
        0x9f, 0x93, 0x54,
    ];

    fn test_key_pair() -> EcdsaKeyPair {
        EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_ASN1_SIGNING,
            &TEST_PKCS8,
            &SystemRandom::new(),
        )
        .expect("the fixed test PKCS#8 document parses")
    }

    /// The public half of TEST_PRIVATE; the test asserts verification against this key.
    fn es256_public() -> (Vec<u8>, Vec<u8>) {
        let pair = test_key_pair();
        let point = pair.public_key().as_ref();
        // 0x04 || x || y, 65 bytes total
        (point[1..33].to_vec(), point[33..65].to_vec())
    }

    fn claims_with(overrides: Value) -> Value {
        let now = Millis::now().as_millis() / 1000;
        let mut claims = json!({
            "iss": published::CLI_ISSUER,
            "aud": published::CLI_CLIENT_ID,
            "sub": "subject-1",
            "exp": now + 3600,
            "iat": now,
        });
        if let (Some(base), Some(extra)) = (claims.as_object_mut(), overrides.as_object()) {
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
        }
        claims
    }
    #[test]
    fn discovery_requires_issuer_and_all_three_endpoints() {
        let full = r#"{"issuer":"https://auth.mistral.ai","authorization_endpoint":"https://auth.mistral.ai/oauth2/auth","token_endpoint":"https://auth.mistral.ai/oauth2/token","jwks_uri":"https://auth.mistral.ai/oauth2/jwks"}"#;
        let parsed = endpoints_from_discovery(full).unwrap();
        assert_eq!(parsed.issuer, "https://auth.mistral.ai");
        assert_eq!(parsed.token, "https://auth.mistral.ai/oauth2/token");

        for missing in [
            r#"{"authorization_endpoint":"a","token_endpoint":"b","jwks_uri":"c"}"#,
            r#"{"issuer":"https://auth.mistral.ai","token_endpoint":"b","jwks_uri":"c"}"#,
            r#"{"issuer":"https://auth.mistral.ai","authorization_endpoint":"a","jwks_uri":"c"}"#,
            r#"{"issuer":"https://auth.mistral.ai","authorization_endpoint":"a","token_endpoint":"b"}"#,
        ] {
            assert!(
                endpoints_from_discovery(missing).is_err(),
                "a discovery document missing a required field must be refused: {missing}"
            );
        }
    }
    fn signed_token(claims: &Value) -> String {
        let header = json!({"alg": "ES256", "typ": "JWT"});
        let hp = format!("{}.{}", base64url_json(&header), base64url_json(claims));
        format!("{hp}.{}", es256_sign(&hp))
    }

    #[test]
    fn an_id_token_with_a_valid_signature_and_claims_verifies() {
        let (x, y) = es256_public();
        let keys = vec![es256_jwk(&x, &y)];
        let id_token = signed_token(&claims_with(json!({})));
        let parsed = verify_jws(&id_token, &keys, &["ES256"]).unwrap();
        assert_eq!(parsed.get("sub").and_then(Value::as_str), Some("subject-1"));
    }

    #[test]
    fn a_tampered_id_token_is_refused() {
        let (x, y) = es256_public();
        let keys = vec![es256_jwk(&x, &y)];
        let id_token = signed_token(&claims_with(json!({})));
        // Flip one payload byte: the signature no longer matches.
        let mut bytes = id_token.into_bytes();
        let last = bytes.len() - 2;
        bytes[last] = if bytes[last] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert!(verify_jws(&tampered, &keys, &["ES256"]).is_err());
    }

    #[test]
    fn the_rsa_public_key_for_a_2048_bit_modulus_is_well_formed_der() {
        // The live login failed here. A 2048-bit modulus is 256 bytes with its top bit set, so:
        // the modulus INTEGER needs a 0x00 sign pad (257 bytes), the wrapping SEQUENCE is 266
        // bytes, and every one of those lengths is past DER's short form. The old encoder wrote
        // only the low byte of each (265 -> 0x09), building a key that could never verify, so
        // every real Mistral ID token looked forged.
        let mut modulus = vec![0u8; 256];
        modulus[0] = 0xC7; // a 2048-bit modulus always has the high bit set
        let spki = rsa_spki(&modulus, &[0x01, 0x00, 0x01]);

        assert_eq!(spki[0], 0x30, "SEQUENCE");
        assert_eq!(&spki[1..4], &[0x82, 0x01, 0x0A], "266 bytes, long form");
        assert_eq!(spki.len(), 270, "4 header + 266 content");
        assert_eq!(&spki[4..5], &[0x02], "modulus INTEGER");
        assert_eq!(
            &spki[5..8],
            &[0x82, 0x01, 0x01],
            "257 bytes after the sign pad"
        );
        assert_eq!(spki[8], 0x00, "the sign pad itself");
        assert_eq!(&spki[9..12], &[0xC7, 0x00, 0x00], "modulus bytes follow");
        // exponent 65537 starts right after the 256 modulus bytes: 9 offset + 256 = 265,
        // then INTEGER tag + length (2) + three magnitude bytes.
        assert_eq!(&spki[265..270], &[0x02, 0x03, 0x01, 0x00, 0x01]);
    }

    #[test]
    fn a_der_length_past_the_short_form_keeps_every_byte() {
        // 265 is the length of the RSAPublicKey SEQUENCE for a 2048-bit modulus. Encoding it as
        // 0x81 0x09 (low byte only) built a key that could never verify.
        assert_eq!(der_len(0x7f), vec![0x7f]);
        assert_eq!(der_len(0x80), vec![0x81, 0x80]);
        assert_eq!(der_len(265), vec![0x82, 0x01, 0x09]);
        assert_eq!(der_len(0x1_00_00), vec![0x83, 0x01, 0x00, 0x00]);
    }

    #[test]
    fn a_der_integer_pads_a_negative_looking_magnitude() {
        // DER INTEGERs are signed: a high-bit-set modulus needs a 0x00 pad or it reads negative.
        assert_eq!(der_int(&[0x01, 0x02]), vec![0x02, 0x02, 0x01, 0x02]);
        assert_eq!(der_int(&[0x80, 0x01]), vec![0x02, 0x03, 0x00, 0x80, 0x01]);
    }

    #[test]
    fn a_wrong_algorithm_is_refused_even_before_keys() {
        // alg=none with an empty signature: refused by the algorithm gate, not by a key.
        let claims = claims_with(json!({}));
        let id_token = format!(
            "{}.{}.",
            base64url_json(&json!({"alg": "none"})),
            base64url_json(&claims)
        );
        let keys = vec![es256_jwk(&[0u8; 32], &[0u8; 32])];
        let error = verify_jws(&id_token, &keys, &["ES256"]).unwrap_err();
        assert!(
            error.to_string().contains("three-part JWT")
                || error.to_string().contains("not one this client accepts"),
            "{error}"
        );
    }
    fn pure_claims_checks() -> OidcEndpoints {
        endpoints()
    }

    #[test]
    fn claim_shapes_are_checked_by_the_pure_half() {
        // Each of these walks the same claim gates validate_id_token runs, driven through
        // the small helper below so the failure is about the claim, not the signature.
        let endpoints = pure_claims_checks();
        let checks: Vec<(&str, Value)> = vec![
            ("wrong issuer", json!({"iss": "https://evil.example"})),
            ("wrong audience", json!({"aud": "someone-else"})),
            ("empty subject", json!({"sub": ""})),
        ];
        for (why, override_claims) in checks {
            let claims = claims_with(override_claims);
            assert!(
                !claim_gate_accepts(&claims, &endpoints),
                "claim gate accepted a token it must refuse: {why}"
            );
        }
        // The unmodified claim set is accepted.
        assert!(claim_gate_accepts(&claims_with(json!({})), &endpoints));
    }

    #[test]
    fn an_expired_id_token_is_refused_beyond_leeway() {
        let endpoints = pure_claims_checks();
        let now = Millis::now().as_millis() / 1000;
        let claims = claims_with(json!({"exp": now - LEEWAY_SECS - 1}));
        assert!(!claim_gate_accepts(&claims, &endpoints));
        // Exactly at the leeway boundary is still accepted (the wheel's leeway=30).
        let edge = claims_with(json!({"exp": now + LEEWAY_SECS}));
        assert!(claim_gate_accepts(&edge, &endpoints));
    }
    #[test]
    fn a_refresh_that_changes_the_subject_or_nonce_is_refused() {
        let mut previous = TokenSet::new("access");
        previous
            .extra
            .insert(KEY_SUBJECT.into(), Value::String("subject-1".into()));
        previous
            .extra
            .insert(KEY_NONCE.into(), Value::String("nonce-1".into()));

        // Same subject and matching nonce: accepted.
        let same = claims_with(json!({"sub": "subject-1", "nonce": "nonce-1"}));
        assert!(refresh_gate_accepts(&same, &previous));

        // A changed subject is the documented hard refusal.
        let changed = claims_with(json!({"sub": "subject-2", "nonce": "nonce-1"}));
        assert!(!refresh_gate_accepts(&changed, &previous));

        // A nonce claim that no longer matches the stored sign-in nonce is refused too.
        let rotated = claims_with(json!({"sub": "subject-1", "nonce": "nonce-2"}));
        assert!(!refresh_gate_accepts(&rotated, &previous));
    }

    #[test]
    fn the_refresh_request_body_has_exactly_the_wheel_fields() {
        let pairs = refresh_request_body("rt-1");
        let names: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, vec!["grant_type", "refresh_token", "client_id"]);
        assert!(pairs.contains(&("grant_type".to_owned(), "refresh_token".to_owned())));
        assert!(pairs.contains(&("refresh_token".to_owned(), "rt-1".to_owned())));
        assert!(pairs.contains(&("client_id".to_owned(), published::CLI_CLIENT_ID.to_owned())));
        // No scope, no client_secret: the issuer refuses a narrowed scope, and this client
        // has no secret at all.
        assert!(!names.contains(&"scope"));
        assert!(!names.contains(&"client_secret"));
    }

    #[test]
    fn the_exchange_body_has_exactly_the_wheel_fields() {
        let body = flow::form_body(&[
            ("grant_type", "authorization_code"),
            ("code", "abc"),
            ("redirect_uri", published::CLI_REDIRECT_URI),
            ("client_id", published::CLI_CLIENT_ID),
            ("code_verifier", "verifier"),
        ]);
        for piece in [
            "grant_type=authorization_code",
            "code=abc",
            "code_verifier=verifier",
        ] {
            assert!(body.contains(piece), "{body} does not contain {piece}");
        }
        assert!(body.contains(&flow::url_encode(published::CLI_REDIRECT_URI)));
        assert!(body.contains(&flow::url_encode(published::CLI_CLIENT_ID)));
        assert!(!body.contains("client_secret"));
        assert!(!body.contains("scope="));
    }
    #[test]
    fn the_authorize_url_carries_pkce_nonce_state_and_audience() {
        let endpoints = endpoints();
        let pkce = Pkce::generate();
        let url = authorize_url(&endpoints, "state-1", &pkce, published::CLI_REDIRECT_URI);
        assert!(url.starts_with("https://auth.mistral.ai/oauth2/auth?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains(&format!(
            "client_id={}",
            flow::url_encode(published::CLI_CLIENT_ID)
        )));
        assert!(url.contains(&format!(
            "redirect_uri={}",
            flow::url_encode(published::CLI_REDIRECT_URI)
        )));
        assert!(url.contains(&format!("code_challenge={}", pkce.challenge())));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=state-1"));
        assert!(url.contains(&format!(
            "nonce={}",
            flow::url_encode(&expected_nonce("state-1"))
        )));
        assert!(url.contains(&format!("scope={}", flow::url_encode(published::SCOPES))));
        assert!(url.contains(&format!(
            "audience={}",
            flow::url_encode(published::CLI_AUDIENCE)
        )));
    }

    /// A fake workspace listing served page by page, with the request-shape assertions the
    /// protocol requires (bearer = ID token, no tenant headers yet).
    struct FakeListHttp {
        pages: Vec<String>,
    }

    #[async_trait::async_trait]
    impl OAuthHttp for FakeListHttp {
        async fn post_form(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _pairs: &[(&str, &str)],
        ) -> Result<HttpReply> {
            unreachable!("the tenant walk only GETs")
        }
        async fn post_json(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _body: String,
        ) -> Result<HttpReply> {
            unreachable!("the tenant walk only GETs")
        }
        async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
            let offset: u32 = url
                .split("offset=")
                .nth(1)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let page = self.pages.get((offset / WORKSPACE_PAGE_SIZE) as usize);
            let auth = headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| *v)
                .unwrap_or_default();
            assert!(
                auth.starts_with("Bearer "),
                "the walk must bear the ID token"
            );
            assert!(
                !headers.iter().any(|(n, _)| n.starts_with("x-external-")),
                "the workspace walk must not carry tenant headers"
            );
            Ok(HttpReply {
                status: 200,
                body: page
                    .cloned()
                    .unwrap_or_else(|| r#"{"workspaces": []}"#.to_owned()),
                content_type: Some("application/json".into()),
            })
        }
    }

    fn workspace_json(id: &str, organization_id: &str) -> String {
        json!({"id": id, "organization_id": organization_id}).to_string()
    }
    #[tokio::test]
    async fn the_first_workspace_is_picked_when_no_override_is_set() {
        let http = FakeListHttp {
            pages: vec![format!(
                r#"{{"workspaces":[{}]}}"#,
                [
                    workspace_json("ws-1", "org-1"),
                    workspace_json("ws-2", "org-2")
                ]
                .join(",")
            )],
        };
        let tenant = discover_tenant(&http, "id-token", None).await.unwrap();
        assert_eq!(tenant.organization_id, "org-1");
        assert_eq!(tenant.workspace_id.as_deref(), Some("ws-1"));
    }

    #[tokio::test]
    async fn the_walk_paginates_when_the_pinned_workspace_is_on_a_later_page() {
        let full_first_page: Vec<String> = (0..WORKSPACE_PAGE_SIZE)
            .map(|i| workspace_json(&format!("ws-fill-{i}"), &format!("org-fill-{i}")))
            .collect();
        let http = FakeListHttp {
            pages: vec![
                format!(r#"{{"workspaces":[{}]}}"#, full_first_page.join(",")),
                format!(
                    r#"{{"workspaces":[{}]}}"#,
                    [workspace_json("ws-late", "org-late")].join(",")
                ),
            ],
        };
        // A full first page (PAGE_SIZE entries) is not the end: the walk continues to the
        // next page and finds the pinned workspace there.
        let tenant = discover_tenant(&http, "id-token", Some("ws-late"))
            .await
            .unwrap();
        assert_eq!(tenant.workspace_id.as_deref(), Some("ws-late"));
        assert_eq!(tenant.organization_id, "org-late");
    }

    #[tokio::test]
    async fn an_empty_listing_is_the_documented_refusal() {
        let http = FakeListHttp { pages: vec![] };
        let error = discover_tenant(&http, "id-token", None).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("No accessible OIDC workspace found"),
            "{error}"
        );
    }

    struct Refusing;

    #[async_trait::async_trait]
    impl OAuthHttp for Refusing {
        async fn post_form(
            &self,
            _: &str,
            _: &[(&str, &str)],
            _: &[(&str, &str)],
        ) -> Result<HttpReply> {
            unreachable!()
        }
        async fn post_json(&self, _: &str, _: &[(&str, &str)], _: String) -> Result<HttpReply> {
            unreachable!()
        }
        async fn get(&self, _: &str, _: &[(&str, &str)]) -> Result<HttpReply> {
            Ok(HttpReply {
                status: 401,
                body: "{}".into(),
                content_type: None,
            })
        }
    }

    #[tokio::test]
    async fn a_401_during_the_walk_names_the_relogin() {
        let error = discover_tenant(&Refusing, "id-token", None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("sign in again"), "{error}");
    }
    #[test]
    fn an_oidc_token_set_round_trips_through_extra() {
        let mut tokens = TokenSet::new("oidc-access");
        tokens.refresh_token = Some("oidc-refresh".to_owned());
        tokens.expires_at = Millis(1_700_000_000_123);
        tokens
            .extra
            .insert(KEY_ACCESS.into(), Value::String("oidc-access".into()));
        tokens
            .extra
            .insert(KEY_REFRESH.into(), Value::String("oidc-refresh".into()));
        tokens.extra.insert(
            KEY_ISSUER.into(),
            Value::String(published::CLI_ISSUER.to_owned()),
        );
        tokens.extra.insert(
            KEY_CLIENT_ID.into(),
            Value::String(published::CLI_CLIENT_ID.to_owned()),
        );
        tokens.extra.insert(
            KEY_AUDIENCE.into(),
            Value::String(published::CLI_AUDIENCE.to_owned()),
        );
        tokens
            .extra
            .insert(KEY_SUBJECT.into(), Value::String("subject-1".into()));
        tokens
            .extra
            .insert(KEY_NONCE.into(), Value::String("nonce-1".into()));
        tokens
            .extra
            .insert(KEY_ID_TOKEN.into(), Value::String("id-token-1".into()));
        tokens.extra.insert(
            KEY_ID_TOKEN_EXPIRES_AT.into(),
            millis_value(Millis(1_700_000_000_999)),
        );
        tokens.extra.insert(
            KEY_TENANT.into(),
            Tenant {
                organization_id: "org-1".to_owned(),
                workspace_id: Some("ws-1".to_owned()),
            }
            .to_value(),
        );

        // Serialize and re-read exactly as the vault does.
        let json = serde_json::to_string(&tokens).unwrap();
        let read: TokenSet = serde_json::from_str(&json).unwrap();
        assert_eq!(read, tokens);
        assert!(is_oidc_credential(&read));
        assert_eq!(read.extra_str(KEY_ID_TOKEN), Some("id-token-1"));
        assert_eq!(
            read.extra
                .get(KEY_ID_TOKEN_EXPIRES_AT)
                .and_then(millis_from),
            Some(Millis(1_700_000_000_999))
        );
        assert_eq!(
            tenant_of(&read),
            Some(Tenant {
                organization_id: "org-1".to_owned(),
                workspace_id: Some("ws-1".to_owned()),
            })
        );
    }

    #[test]
    fn an_api_key_token_set_is_not_oidc() {
        let tokens = TokenSet::new("sk-real-api-key");
        assert!(!is_oidc_credential(&tokens));
    }
    #[test]
    fn the_oidc_header_set_matches_the_wheel_exactly() {
        let mut tokens = TokenSet::new("oidc-access");
        tokens
            .extra
            .insert(KEY_ID_TOKEN.into(), Value::String("id-tok".into()));
        tokens.extra.insert(
            KEY_TENANT.into(),
            Tenant {
                organization_id: "org-9".to_owned(),
                workspace_id: Some("ws-9".to_owned()),
            }
            .to_value(),
        );
        let headers = oidc_credential_headers(&tokens);
        let names: Vec<String> = headers.iter().map(|(n, _)| n.as_str().to_owned()).collect();
        assert_eq!(
            names,
            vec![
                "authorization",
                "x-external-organization-id",
                "x-external-workspace-id",
            ]
        );
        assert_eq!(headers[0].1, "Bearer id-tok");
        assert_eq!(headers[1].1, "org-9");
        assert_eq!(headers[2].1, "ws-9");

        // Without a workspace the header is omitted entirely, never sent empty.
        let mut tokens = TokenSet::new("oidc-access");
        tokens
            .extra
            .insert(KEY_ID_TOKEN.into(), Value::String("id-tok".into()));
        tokens.extra.insert(
            KEY_TENANT.into(),
            Tenant {
                organization_id: "org-9".to_owned(),
                workspace_id: None,
            }
            .to_value(),
        );
        let headers = oidc_credential_headers(&tokens);
        let names: Vec<String> = headers.iter().map(|(n, _)| n.as_str().to_owned()).collect();
        assert_eq!(names, vec!["authorization", "x-external-organization-id"]);
    }

    #[test]
    fn a_token_response_missing_required_fields_is_refused() {
        assert!(parse_token_response(r#"{"token_type":"Bearer","expires_in":3600}"#).is_err());
        assert!(parse_token_response(r#"{"token_type":"Bearer","access_token":"a"}"#,).is_err());
        assert!(parse_token_response(
            r#"{"token_type":"Bearer","access_token":"a","expires_in":0}"#,
        )
        .is_err());
        assert!(
            parse_token_response(r#"{"token_type":"mac","access_token":"a","expires_in":10}"#,)
                .is_err()
        );
        let parsed = parse_token_response(
            r#"{"token_type":"Bearer","access_token":"a","expires_in":3600,"refresh_token":"r","id_token":"i"}"#,
        )
        .unwrap();
        assert_eq!(parsed.access_token, "a");
        assert_eq!(parsed.refresh_token.as_deref(), Some("r"));
        assert_eq!(parsed.id_token.as_deref(), Some("i"));
        assert_eq!(parsed.expires_in, 3600);
    }
}
