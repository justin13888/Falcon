//! Optional OIDC (adr/0005, adr/0103): what the issuer publishes
//! ([`issuer`]), the sign-in Falcon runs there as a confidential client
//! ([`sign_in`]) with a key ([`client_key`]) or a secret, and, here, the
//! check of the JWTs that come of it. A verified token is not yet an
//! account: [`super::Authn`] links its subject to one.

mod client;
mod client_key;
mod issuer;
mod sign_in;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use falcon_core::{AuthConfig, Backoff};
use jiff::Timestamp;
use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde_json::Value;
use tracing::{debug, info, instrument, warn};

use super::failure::{AuthFailureReason, AuthRejection};
use issuer::{Issuer, Jwk, Jwks};
pub use sign_in::{OidcSignIn, SignInFailure};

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

/// Why OIDC could not be set up: the configuration lacks something it
/// needs, or names a credential that cannot be read.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct OidcInitError(String);

/// Verifies the JWTs of one issuer: the bearer tokens it made out to
/// `auth.audience`, and the ID tokens of the sign-ins Falcon started there.
#[derive(Clone)]
pub struct OidcVerifier {
    issuer: Arc<Issuer>,
    audience: String,
    roles_claim: String,
    clock_skew_secs: u64,
}

impl std::fmt::Debug for OidcVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcVerifier")
            .field("issuer", &self.issuer.configured)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

impl OidcVerifier {
    /// A verifier for the configured issuer, which is first asked for
    /// anything when a token or a sign-in needs it.
    ///
    /// # Errors
    ///
    /// When the configuration names no issuer or no audience.
    pub fn from_config(cfg: &AuthConfig) -> Result<Self, OidcInitError> {
        let issuer = cfg
            .issuer
            .as_ref()
            .ok_or_else(|| OidcInitError("auth.issuer not configured".into()))?;
        let audience = cfg.token_audience().ok_or_else(|| {
            OidcInitError("neither auth.audience nor auth.client_id configured".into())
        })?;
        let issuer = Issuer::new(issuer, cfg.jwks_cache_ttl)
            .map_err(|e| OidcInitError(format!("the HTTP client: {}", issuer::causes(&e))))?;
        Ok(Self {
            issuer: Arc::new(issuer),
            audience: audience.to_owned(),
            roles_claim: cfg.roles_claim.clone(),
            clock_skew_secs: cfg.clock_skew.as_secs(),
        })
    }

    /// Ask the issuer until it answers, so that a sign-in finds it known
    /// and the log says from when. Nothing waits for this.
    pub async fn discover(&self) {
        let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(60), 2.0);
        while let Err(error) = self.issuer.metadata().await {
            warn!(%error, "the OIDC issuer does not answer; nobody can sign in there until it does");
            tokio::time::sleep(backoff.next_delay()).await;
        }
        info!(issuer = %self.issuer.configured, "the OIDC issuer answers");
    }

    /// The claims of `token` once its signature, issuer, audience and times
    /// hold.
    async fn decode(&self, token: &str, audience: &str) -> Result<JwtClaims, AuthRejection> {
        use AuthFailureReason as Reason;
        let header =
            decode_header(token).map_err(|_| AuthRejection::new(Reason::Malformed, None))?;
        let kid = header
            .kid
            .ok_or_else(|| AuthRejection::new(Reason::MissingKid, None))?;
        let unavailable = |error: String| {
            warn!(%error, "the OIDC issuer's keys are not available");
            AuthRejection::new(Reason::JwksUnavailable, Some(kid.clone()))
        };
        let find = |jwks: &Jwks| {
            let named = |key: &&Jwk| key.kid.as_deref() == Some(kid.as_str());
            jwks.keys.iter().find(named).cloned()
        };
        let known = find(&*self.issuer.keys().await.map_err(unavailable)?);
        let key = match known {
            Some(key) => key,
            // Perhaps a key it changed to since.
            None => find(&*self.issuer.changed_keys().await.map_err(unavailable)?)
                .ok_or_else(|| AuthRejection::new(Reason::UnknownKid, Some(kid.clone())))?,
        };
        let decoding_key = jwk_to_decoding_key(&key)
            .map_err(|_| AuthRejection::new(Reason::UnsupportedKey, Some(kid.clone())))?;
        let metadata = self.issuer.metadata().await.map_err(unavailable)?;
        let mut validation = Validation::new(header.alg);
        validation.set_audience(&[audience]);
        validation.set_issuer(&[metadata.issuer.as_str()]);
        // Without this a token that names no audience passes as one for ours.
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.validate_nbf = true;
        validation.leeway = self.clock_skew_secs;
        let token = decode::<JwtClaims>(token, &decoding_key, &validation)
            .map_err(|e| from_jwt_error(&e, kid))?;
        debug!(sub = %token.claims.sub, "jwt verified");
        Ok(token.claims)
    }

    /// The claims of the ID token a sign-in as `client_id` got, which must
    /// repeat `nonce` (OpenID Connect Core 3.1.3.7).
    async fn verify_id_token(
        &self,
        token: &str,
        client_id: &str,
        nonce: &str,
    ) -> Result<OidcClaims, AuthRejection> {
        use AuthFailureReason as Reason;
        let claims = self.decode(token, client_id).await?;
        let refuse = |reason| Err(AuthRejection::because(reason));
        // A number, fractions included (RFC 7519, section 2).
        let Some(issued_at) = claims.rest.get("iat").and_then(Value::as_f64) else {
            return refuse(Reason::MissingClaim);
        };
        let now = Timestamp::now().as_duration().as_secs_f64();
        if issued_at > now + Duration::from_secs(self.clock_skew_secs).as_secs_f64() {
            return refuse(Reason::NotYetValid);
        }
        if claims.rest.get("nonce").and_then(Value::as_str) != Some(nonce) {
            return refuse(Reason::BadNonce);
        }
        // A token for several clients says which of them asked for it.
        let several = matches!(&claims.aud, Value::Array(all) if all.len() > 1);
        match claims.rest.get("azp").filter(|azp| !azp.is_null()) {
            Some(party) if party != client_id => return refuse(Reason::BadAudience),
            None if several => return refuse(Reason::BadAudience),
            _ => {}
        }
        Ok(self.claims(claims))
    }

    fn claims(&self, claims: JwtClaims) -> OidcClaims {
        OidcClaims {
            issuer: self.issuer.configured.clone(),
            roles: roles_of(claims.rest.get(&self.roles_claim)),
            sub: claims.sub,
            email: claims.email,
            name: claims.name,
            preferred_username: claims.preferred_username,
        }
    }
}

#[async_trait]
impl TokenVerifier for OidcVerifier {
    #[instrument(skip(self, token))]
    async fn verify(&self, token: &str) -> Result<OidcClaims, AuthRejection> {
        let claims = self.decode(token, &self.audience).await?;
        Ok(self.claims(claims))
    }

    fn name(&self) -> &'static str {
        "oidc"
    }
}

/// 32 random bytes, as base64url: a `state`, a `nonce`, a PKCE verifier or
/// the ID of a proof.
fn random() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// Map a `jsonwebtoken` decode error onto the pinned taxonomy. Anything
/// unmapped falls back to `bad_signature` rather than inventing a reason.
fn from_jwt_error(err: &jsonwebtoken::errors::Error, kid: String) -> AuthRejection {
    use jsonwebtoken::errors::ErrorKind;
    let reason = match err.kind() {
        ErrorKind::ExpiredSignature => AuthFailureReason::Expired,
        ErrorKind::InvalidAudience => AuthFailureReason::BadAudience,
        ErrorKind::InvalidIssuer => AuthFailureReason::BadIssuer,
        ErrorKind::ImmatureSignature => AuthFailureReason::NotYetValid,
        // A body that decoded but failed claim deserialization: it lacks
        // `sub` or `iss` (JwtClaims).
        ErrorKind::Json(_) | ErrorKind::MissingRequiredClaim(_) => AuthFailureReason::MissingClaim,
        _ => AuthFailureReason::BadSignature,
    };
    AuthRejection::new(reason, Some(kid))
}

/// The roles claim as strings: an array keeps its string members, a lone
/// string is one role, anything else is none.
fn roles_of(claim: Option<&Value>) -> Vec<String> {
    match claim {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        Some(Value::String(role)) => vec![role.clone()],
        _ => Vec::new(),
    }
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    sub: String,
    #[allow(
        dead_code,
        reason = "never read, but a token without an issuer fails to decode"
    )]
    iss: String,
    #[serde(default)]
    aud: Value,
    email: Option<String>,
    name: Option<String>,
    preferred_username: Option<String>,
    /// Every other claim, so the roles claim can be any name, and what only
    /// an ID token is checked for refuses no bearer token.
    #[serde(flatten)]
    rest: serde_json::Map<String, Value>,
}

fn jwk_to_decoding_key(key: &Jwk) -> Result<DecodingKey, jsonwebtoken::errors::Error> {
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
        "OKP" => match (key.crv.as_deref(), key.x.as_deref()) {
            (Some("Ed25519"), Some(x)) => DecodingKey::from_ed_components(x),
            _ => Err(jsonwebtoken::errors::ErrorKind::InvalidEddsaKey.into()),
        },
        _other => Err(jsonwebtoken::errors::ErrorKind::InvalidAlgorithm.into()),
    }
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
