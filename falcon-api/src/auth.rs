//! OIDC authentication: JWT validation against a cached JWKS document.
//!
//! At startup the server reads the `iss` from config and resolves the
//! `/.well-known/openid-configuration` URL, which yields the `jwks_uri`.
//! Tokens are validated with `jsonwebtoken`; the JWKS document is cached
//! for `AuthConfig.jwks_cache_ttl` and refreshed on miss.
//!
//! Authentication has two layers. The compile-time `dev-noauth` feature
//! makes [`NoAuthVerifier`] available (injecting a synthetic "dev" user with
//! the `admin` role for every request); the runtime switch is
//! `auth.enabled = false`, which selects that verifier. This is intended
//! only for local development and end-to-end tests: a featureless build (one
//! compiled without `dev-noauth`) refuses to start whenever auth is
//! disabled, regardless of `--debug`/`--release` profile
//! (`falcon-server/src/wiring.rs`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use falcon_core::AuthConfig;
use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{debug, instrument};

use crate::error::ApiError;

/// Authenticated principal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub roles: Vec<String>,
}

impl User {
    pub fn dev_admin() -> Self {
        Self {
            sub: "dev".into(),
            email: Some("dev@falcon.local".into()),
            name: Some("Dev User".into()),
            roles: vec!["admin".into()],
        }
    }

    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }
}

#[async_trait]
pub trait TokenVerifier: Send + Sync + 'static {
    /// Validate a bearer token and return the authenticated user.
    async fn verify(&self, token: &str) -> Result<User, ApiError>;
    fn name(&self) -> &'static str;
}

/// Skip verification; useful for unit tests and the `dev-noauth` feature.
#[derive(Debug, Clone)]
pub struct NoAuthVerifier;

#[async_trait]
impl TokenVerifier for NoAuthVerifier {
    async fn verify(&self, _token: &str) -> Result<User, ApiError> {
        Ok(User::dev_admin())
    }
    fn name(&self) -> &'static str {
        "noauth"
    }
}

/// OIDC JWT verifier with a JWKS cache.
pub struct OidcVerifier {
    issuer: String,
    audience: String,
    jwks_url: String,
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
    pub async fn from_config(cfg: &AuthConfig) -> Result<Self, ApiError> {
        let issuer = cfg
            .issuer
            .as_ref()
            .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("auth.issuer not configured")))?
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let audience = cfg
            .audience
            .clone()
            .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("auth.audience not configured")))?;
        let discovery_url = format!("{issuer}/.well-known/openid-configuration");
        let discovery: OidcDiscovery = reqwest_get_json(&discovery_url).await?;
        Ok(Self {
            issuer,
            audience,
            jwks_url: discovery.jwks_uri,
            cache_ttl: cfg.jwks_cache_ttl,
            clock_skew_secs: cfg.clock_skew.as_secs(),
            inner: ArcSwap::from_pointee(CacheEntry {
                keys: Vec::new(),
                fetched_at: Instant::now() - cfg.jwks_cache_ttl - Duration::from_secs(1),
            }),
            refresh_lock: Mutex::new(()),
        })
    }

    async fn ensure_jwks(&self) -> Result<Vec<JwkKey>, ApiError> {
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
        // Re-acquire the lock just long enough to update the cache; no .await
        // inside the critical section.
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
    async fn verify(&self, token: &str) -> Result<User, ApiError> {
        let header = decode_header(token)
            .map_err(|e| ApiError::Unauthorized(format!("invalid jwt header: {e}")))?;
        let kid = header
            .kid
            .ok_or_else(|| ApiError::Unauthorized("jwt missing kid".into()))?;
        let alg = header.alg;
        let keys = self.ensure_jwks().await?;
        let key = keys
            .iter()
            .find(|k| k.kid.as_deref() == Some(kid.as_str()))
            .ok_or_else(|| ApiError::Unauthorized(format!("unknown kid {kid}")))?;
        let decoding_key = jwk_to_decoding_key(key)
            .map_err(|e| ApiError::Unauthorized(format!("invalid jwk: {e}")))?;
        let mut validation = Validation::new(alg);
        validation.set_audience(&[self.audience.as_str()]);
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.leeway = self.clock_skew_secs;

        let token_data = decode::<JwtClaims>(token, &decoding_key, &validation)
            .map_err(|e| ApiError::Unauthorized(format!("jwt verify failed: {e}")))?;
        let claims = token_data.claims;
        debug!(sub = %claims.sub, "jwt verified");
        Ok(User {
            sub: claims.sub,
            email: claims.email,
            name: claims.name,
            roles: claims.roles.unwrap_or_default(),
        })
    }
    fn name(&self) -> &'static str {
        "oidc"
    }
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    sub: String,
    #[allow(dead_code)]
    iss: String,
    #[allow(dead_code)]
    #[serde(default)]
    aud: serde_json::Value,
    email: Option<String>,
    name: Option<String>,
    roles: Option<Vec<String>>,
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

async fn reqwest_get_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, ApiError> {
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("build reqwest client: {e}")))?
        .get(url)
        .send()
        .await
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("GET {url}: {e}")))?;
    if !resp.status().is_success() {
        return Err(ApiError::Internal(anyhow::anyhow!(
            "GET {url} status {}",
            resp.status()
        )));
    }
    resp.json::<T>()
        .await
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("decode {url}: {e}")))
}

/// Helper used by tests: build a [`User`] without going through OIDC.
#[doc(hidden)]
pub fn test_user(sub: &str, roles: &[&str]) -> User {
    User {
        sub: sub.to_string(),
        email: None,
        name: None,
        roles: roles.iter().map(|s| (*s).to_string()).collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn noauth_returns_dev_admin() {
        let v = NoAuthVerifier;
        let user = v.verify("any").await.unwrap();
        assert_eq!(user.sub, "dev");
        assert!(user.has_role("admin"));
    }
}
