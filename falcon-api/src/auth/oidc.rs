//! Optional OIDC sign-in (adr/0005): JWT validation against a cached JWKS
//! document.
//!
//! At startup the server reads the `iss` from config and resolves the
//! `/.well-known/openid-configuration` URL, which yields the `jwks_uri`.
//! Tokens are validated with `jsonwebtoken`; the JWKS document is cached
//! for `AuthConfig.jwks_cache_ttl` and refreshed on miss. A verified token
//! is not yet an account: [`super::Authn`] links its subject to one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use falcon_core::AuthConfig;
use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
use parking_lot::Mutex;
use serde::Deserialize;
use tracing::{debug, instrument};

use super::failure::{AuthFailureReason, AuthRejection};

/// What a verified OIDC token says about its subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcClaims {
    /// The issuer the token was verified against.
    pub issuer: String,
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub preferred_username: Option<String>,
    /// The values of the configured roles claim (`auth.roles_claim`): an
    /// array of strings or one string; absent is empty.
    pub roles: Vec<String>,
}

impl OidcClaims {
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }
}

/// Verifies an OIDC bearer token. Whatever the reason, a client sees the
/// same opaque 401, because telling an attacker *which* check failed is free
/// reconnaissance: the [`AuthRejection`] reason feeds telemetry and never
/// the response.
#[async_trait]
pub trait TokenVerifier: Send + Sync + 'static {
    /// Validate a bearer token and return its claims, or the classified
    /// reason it was rejected.
    async fn verify(&self, token: &str) -> Result<OidcClaims, AuthRejection>;

    fn name(&self) -> &'static str;
}

/// Why an [`OidcVerifier`] could not be built: the configuration lacks a
/// field it needs, or the issuer's discovery document was unreachable or
/// unusable.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct OidcInitError(String);

/// OIDC JWT verifier with a JWKS cache.
pub struct OidcVerifier {
    issuer: String,
    audience: String,
    jwks_url: String,
    roles_claim: String,
    cache_ttl: Duration,
    clock_skew_secs: u64,
    inner: ArcSwap<CacheEntry>,
    refresh_lock: Mutex<()>,
}

impl std::fmt::Debug for OidcVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcVerifier")
            .field("issuer", &self.issuer)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct CacheEntry {
    keys: Vec<JwkKey>,
    fetched_at: Instant,
}

#[derive(Clone, Deserialize)]
struct JwksDocument {
    keys: Vec<JwkKey>,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
struct JwkKey {
    kid: Option<String>,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    n: Option<String>,
    e: Option<String>,
    crv: Option<String>,
    x: Option<String>,
    y: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct OidcDiscovery {
    jwks_uri: String,
}

impl OidcVerifier {
    pub async fn from_config(cfg: &AuthConfig) -> Result<Self, OidcInitError> {
        let issuer = cfg
            .issuer
            .as_ref()
            .ok_or_else(|| OidcInitError("auth.issuer not configured".into()))?
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let audience = cfg
            .audience
            .clone()
            .ok_or_else(|| OidcInitError("auth.audience not configured".into()))?;
        let discovery_url = format!("{issuer}/.well-known/openid-configuration");
        let discovery: OidcDiscovery = reqwest_get_json(&discovery_url)
            .await
            .map_err(OidcInitError)?;
        Ok(Self {
            issuer,
            audience,
            jwks_url: discovery.jwks_uri,
            roles_claim: cfg.roles_claim.clone(),
            cache_ttl: cfg.jwks_cache_ttl,
            clock_skew_secs: cfg.clock_skew.as_secs(),
            inner: ArcSwap::from_pointee(CacheEntry {
                keys: Vec::new(),
                fetched_at: Instant::now() - cfg.jwks_cache_ttl - Duration::from_secs(1),
            }),
            refresh_lock: Mutex::new(()),
        })
    }

    async fn ensure_jwks(&self) -> Result<Vec<JwkKey>, String> {
        let current = self.inner.load();
        if current.fetched_at.elapsed() < self.cache_ttl && !current.keys.is_empty() {
            return Ok(current.keys.clone());
        }
        // We can't hold the parking_lot Mutex across the .await, so the
        // pattern here is a simple compare-and-swap on the ArcSwap with a
        // best-effort attempt at not stampeding. Concurrent refreshes will
        // happen rarely (only on cache expiry) and cost only an extra HTTP
        // request; the final swap is atomic so the cache stays consistent.
        let doc: JwksDocument = reqwest_get_json(&self.jwks_url).await?;
        let keys = doc.keys;
        {
            let _g = self.refresh_lock.lock();
            self.inner.store(Arc::new(CacheEntry {
                keys: keys.clone(),
                fetched_at: Instant::now(),
            }));
        }
        Ok(keys)
    }
}

#[async_trait]
impl TokenVerifier for OidcVerifier {
    #[instrument(skip(self, token))]
    async fn verify(&self, token: &str) -> Result<OidcClaims, AuthRejection> {
        use AuthFailureReason as Reason;
        let header =
            decode_header(token).map_err(|_| AuthRejection::new(Reason::Malformed, None))?;
        let kid = header
            .kid
            .ok_or_else(|| AuthRejection::new(Reason::MissingKid, None))?;
        let alg = header.alg;
        let keys = self
            .ensure_jwks()
            .await
            .map_err(|_| AuthRejection::new(Reason::JwksUnavailable, Some(kid.clone())))?;
        let key = keys
            .iter()
            .find(|k| k.kid.as_deref() == Some(kid.as_str()))
            .ok_or_else(|| AuthRejection::new(Reason::UnknownKid, Some(kid.clone())))?;
        let decoding_key = jwk_to_decoding_key(key)
            .map_err(|_| AuthRejection::new(Reason::UnsupportedKey, Some(kid.clone())))?;
        let mut validation = Validation::new(alg);
        validation.set_audience(&[self.audience.as_str()]);
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.leeway = self.clock_skew_secs;

        let token_data = decode::<JwtClaims>(token, &decoding_key, &validation)
            .map_err(|e| from_jwt_error(&e, kid))?;
        let claims = token_data.claims;
        debug!(sub = %claims.sub, "jwt verified");
        let roles = roles_of(claims.rest.get(&self.roles_claim));
        Ok(OidcClaims {
            issuer: self.issuer.clone(),
            sub: claims.sub,
            email: claims.email,
            name: claims.name,
            preferred_username: claims.preferred_username,
            roles,
        })
    }

    fn name(&self) -> &'static str {
        "oidc"
    }
}

/// Map a `jsonwebtoken` decode error onto the pinned taxonomy. Anything
/// unmapped falls back to `bad_signature` rather than inventing a reason.
fn from_jwt_error(err: &jsonwebtoken::errors::Error, kid: String) -> AuthRejection {
    use jsonwebtoken::errors::ErrorKind;
    let reason = match err.kind() {
        ErrorKind::ExpiredSignature => AuthFailureReason::Expired,
        ErrorKind::InvalidAudience => AuthFailureReason::BadAudience,
        ErrorKind::InvalidIssuer => AuthFailureReason::BadIssuer,
        // A body that decoded but failed claim deserialization: the only
        // required claim is `sub` (JwtClaims), so this is `missing_claim`.
        ErrorKind::Json(_) => AuthFailureReason::MissingClaim,
        _ => AuthFailureReason::BadSignature,
    };
    AuthRejection::new(reason, Some(kid))
}

/// The roles claim as strings: an array keeps its string members, a lone
/// string is one role, anything else is none.
fn roles_of(claim: Option<&serde_json::Value>) -> Vec<String> {
    match claim {
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        Some(serde_json::Value::String(role)) => vec![role.clone()],
        _ => Vec::new(),
    }
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    sub: String,
    #[allow(dead_code)]
    iss: String,
    email: Option<String>,
    name: Option<String>,
    preferred_username: Option<String>,
    /// Every other claim, so the roles claim can be any name.
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

fn jwk_to_decoding_key(key: &JwkKey) -> Result<DecodingKey, jsonwebtoken::errors::Error> {
    match key.kty.as_str() {
        "RSA" => {
            let (Some(n), Some(e)) = (key.n.as_deref(), key.e.as_deref()) else {
                return Err(jsonwebtoken::errors::ErrorKind::InvalidRsaKey(
                    "missing n or e".into(),
                )
                .into());
            };
            DecodingKey::from_rsa_components(n, e)
        }
        "EC" => {
            let (Some(x), Some(y)) = (key.x.as_deref(), key.y.as_deref()) else {
                return Err(jsonwebtoken::errors::ErrorKind::InvalidEcdsaKey.into());
            };
            // jsonwebtoken expects (x,y) as base64url components for EC keys.
            DecodingKey::from_ec_components(x, y)
        }
        _other => Err(jsonwebtoken::errors::ErrorKind::InvalidAlgorithm.into()),
    }
}

async fn reqwest_get_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("build reqwest client: {e}"))?
        .get(url)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GET {url} status {}", resp.status()));
    }
    resp.json::<T>()
        .await
        .map_err(|e| format!("decode {url}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_claim_reads_an_array_or_one_string() {
        let array = serde_json::json!(["admin", 7, "viewer"]);
        assert_eq!(roles_of(Some(&array)), vec!["admin", "viewer"]);
        let one = serde_json::json!("operator");
        assert_eq!(roles_of(Some(&one)), vec!["operator"]);
        assert!(roles_of(Some(&serde_json::json!({"a": 1}))).is_empty());
        assert!(roles_of(None).is_empty());
    }
}
