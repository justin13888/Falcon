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

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use falcon_core::AuthConfig;
use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{debug, instrument, warn};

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

/// Why a bearer token was rejected — the pinned `reason` taxonomy of
/// docs/api/auth.md, shared by the auth-failure WARN log and the
/// `falcon_auth_failures_total{reason}` label. Internal telemetry only: the
/// client always receives the same opaque `Unauthorized`, because a
/// discriminating error message is a probing oracle (api/auth.md D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailureReason {
    /// `decode_header` failed, or the header lacked the `Bearer ` prefix.
    Malformed,
    /// No `kid` in the token header.
    MissingKid,
    /// `kid` not in the cached JWKS.
    UnknownKid,
    /// The JWK could not become a decoding key (`kty` neither RSA nor EC).
    UnsupportedKey,
    /// Signature verification failed — also the fallback for any
    /// verification error without a more specific mapping.
    BadSignature,
    /// `exp` in the past beyond `auth.clock_skew`.
    Expired,
    /// `aud` ≠ `auth.audience`.
    BadAudience,
    /// `iss` ≠ the configured issuer.
    BadIssuer,
    /// Decode succeeded but a required claim (`sub`) is absent.
    MissingClaim,
    /// The JWKS could not be fetched or refreshed — an availability failure,
    /// not an attack.
    JwksUnavailable,
}

impl AuthFailureReason {
    /// The pinned label value (docs/api/auth.md, docs/core/observability.md).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::MissingKid => "missing_kid",
            Self::UnknownKid => "unknown_kid",
            Self::UnsupportedKey => "unsupported_key",
            Self::BadSignature => "bad_signature",
            Self::Expired => "expired",
            Self::BadAudience => "bad_audience",
            Self::BadIssuer => "bad_issuer",
            Self::MissingClaim => "missing_claim",
            Self::JwksUnavailable => "jwks_unavailable",
        }
    }
}

/// Transport a rejected credential arrived over — the pinned `transport`
/// label of `falcon_auth_failures_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthTransport {
    Http,
    Websocket,
}

impl AuthTransport {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Websocket => "websocket",
        }
    }
}

/// A classified token rejection. Deliberately carries **no token material**
/// (api/auth.md D7): no raw token, no prefix, no signature, no claim values.
/// `kid` is the one header field exempted — a public key name whose presence
/// makes a key-rotation incident diagnosable.
#[derive(Debug)]
pub struct AuthRejection {
    pub reason: AuthFailureReason,
    /// The token header's `kid`, when one was present.
    pub kid: Option<String>,
}

impl AuthRejection {
    #[must_use]
    pub fn new(reason: AuthFailureReason, kid: Option<String>) -> Self {
        Self { reason, kid }
    }

    /// Map a `jsonwebtoken` decode error onto the pinned taxonomy. Anything
    /// unmapped falls back to `bad_signature` rather than inventing a reason.
    fn from_jwt_error(err: &jsonwebtoken::errors::Error, kid: String) -> Self {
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
        Self::new(reason, Some(kid))
    }
}

/// The client-facing conversion is opaque by design: every rejection becomes
/// the same `Unauthorized`, because telling an attacker *which* check failed
/// is free reconnaissance (api/auth.md D7). The classification lives in the
/// WARN log and the counter, never in the response.
impl From<AuthRejection> for ApiError {
    fn from(_: AuthRejection) -> Self {
        ApiError::Unauthorized("invalid bearer token".into())
    }
}

/// Emit the telemetry for one rejected token (docs/api/auth.md): exactly one
/// structured WARN — `client_ip`, `reason`, `kid`, `transport`, `route`, and
/// no token material — and one increment of
/// `falcon_auth_failures_total{reason, transport}`. `client_ip` is a log
/// field only, never a metric label (unbounded cardinality,
/// core/observability.md A3).
pub fn record_auth_failure(
    rejection: &AuthRejection,
    client_ip: Option<IpAddr>,
    transport: AuthTransport,
    route: &str,
) {
    let client_ip = client_ip.map(|ip| ip.to_string());
    warn!(
        client_ip = client_ip.as_deref(),
        reason = rejection.reason.as_str(),
        kid = rejection.kid.as_deref(),
        transport = transport.as_str(),
        route,
        "rejected bearer token"
    );
    metrics::counter!(
        "falcon_auth_failures_total",
        "reason" => rejection.reason.as_str(),
        "transport" => transport.as_str()
    )
    .increment(1);
}

#[async_trait]
pub trait TokenVerifier: Send + Sync + 'static {
    /// Validate a bearer token and return the authenticated user.
    async fn verify(&self, token: &str) -> Result<User, ApiError>;

    /// Like [`verify`](Self::verify), but a rejection carries the pinned
    /// [`AuthFailureReason`] so callers can feed [`record_auth_failure`].
    /// The default delegates to `verify` and classifies any rejection as
    /// `bad_signature` (the taxonomy's unmapped fallback); [`OidcVerifier`]
    /// overrides it with the real per-check classification.
    async fn verify_classified(&self, token: &str) -> Result<User, AuthRejection> {
        self.verify(token)
            .await
            .map_err(|_| AuthRejection::new(AuthFailureReason::BadSignature, None))
    }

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
            .ok_or_else(|| ApiError::Internal("auth.issuer not configured".into()))?
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let audience = cfg
            .audience
            .clone()
            .ok_or_else(|| ApiError::Internal("auth.audience not configured".into()))?;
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
        self.verify_classified(token).await.map_err(ApiError::from)
    }

    async fn verify_classified(&self, token: &str) -> Result<User, AuthRejection> {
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
            .map_err(|e| AuthRejection::from_jwt_error(&e, kid))?;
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
        .map_err(|e| ApiError::Internal(format!("build reqwest client: {e}").into()))?
        .get(url)
        .send()
        .await
        .map_err(|e| ApiError::Internal(format!("GET {url}: {e}").into()))?;
    if !resp.status().is_success() {
        return Err(ApiError::Internal(
            format!("GET {url} status {}", resp.status()).into(),
        ));
    }
    resp.json::<T>()
        .await
        .map_err(|e| ApiError::Internal(format!("decode {url}: {e}").into()))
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

    #[test]
    fn reason_labels_match_the_pinned_taxonomy() {
        // The ten pinned `reason` values (docs/api/auth.md,
        // docs/core/observability.md). A drift here silently breaks alerting.
        let expected = [
            (AuthFailureReason::Malformed, "malformed"),
            (AuthFailureReason::MissingKid, "missing_kid"),
            (AuthFailureReason::UnknownKid, "unknown_kid"),
            (AuthFailureReason::UnsupportedKey, "unsupported_key"),
            (AuthFailureReason::BadSignature, "bad_signature"),
            (AuthFailureReason::Expired, "expired"),
            (AuthFailureReason::BadAudience, "bad_audience"),
            (AuthFailureReason::BadIssuer, "bad_issuer"),
            (AuthFailureReason::MissingClaim, "missing_claim"),
            (AuthFailureReason::JwksUnavailable, "jwks_unavailable"),
        ];
        for (reason, label) in expected {
            assert_eq!(reason.as_str(), label);
        }
        assert_eq!(AuthTransport::Http.as_str(), "http");
        assert_eq!(AuthTransport::Websocket.as_str(), "websocket");
    }

    #[test]
    fn client_facing_error_is_opaque_regardless_of_reason() {
        // The classification is internal telemetry; every rejection converts
        // to the same Unauthorized so the 401 is not a probing oracle (D7).
        let a: ApiError =
            AuthRejection::new(AuthFailureReason::Expired, Some("kid-1".into())).into();
        let b: ApiError = AuthRejection::new(AuthFailureReason::UnknownKid, None).into();
        assert_eq!(a.to_string(), b.to_string());
        assert!(!a.to_string().contains("kid-1"), "no kid in client errors");
    }
}
