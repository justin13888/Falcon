//! Signing people in at the issuer as a confidential client (adr/0103):
//! the authorization code flow with PKCE, `state`, `nonce` and `iss`.
//!
//! With `auth.client_key` it is the flow FAPI 2.0 asks for, whole: the
//! request is pushed (RFC 9126), the client proves itself with a signed
//! assertion (RFC 7523), and the code and the token are bound to a key
//! (DPoP, RFC 9449). With `auth.client_secret` it is the plain one, and the
//! request is pushed only to an issuer that requires it.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use falcon_core::AuthConfig;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use url::Url;

use super::client::{Client, Credential, endpoint, short};
use super::client_key::ClientKey;
use super::{OidcClaims, OidcInitError, OidcVerifier, random};
use crate::auth::failure::AuthRejection;

/// Where the issuer sends the browser back to, under the public origin.
const CALLBACK: &str = "/api/auth/oidc/callback";
const SCOPE: &str = "openid profile email";

/// Why a sign-in did not succeed. The text is for the log.
#[derive(Debug, thiserror::Error)]
pub enum SignInFailure {
    /// The issuer does not answer, or answers that it cannot now.
    #[error("the issuer is not available: {0}")]
    Unavailable(String),
    /// The issuer refused the client, or its answer does not hold.
    #[error("{0}")]
    Refused(String),
    /// The ID token does not hold.
    #[error("the ID token was refused: {}", .0.reason.as_str())]
    IdToken(AuthRejection),
}

/// A sign-in to send the browser to the issuer for. The server keeps
/// `nonce` and `code_verifier`; only `state` goes through the browser.
pub struct StartedSignIn {
    pub url: String,
    pub state: String,
    pub nonce: String,
    pub code_verifier: String,
}

impl std::fmt::Debug for StartedSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartedSignIn").finish_non_exhaustive()
    }
}

/// The client Falcon is at the issuer.
#[derive(Clone)]
pub struct OidcSignIn(Arc<Client>);

impl std::fmt::Debug for OidcSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcSignIn")
            .field("client_id", &self.0.client_id)
            .field("redirect_uri", &self.0.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// The fields of a token response (RFC 6749, 5.1) that a sign-in reads.
#[derive(Deserialize)]
struct Tokens {
    id_token: Option<String>,
    token_type: String,
}

#[derive(Deserialize)]
struct Pushed {
    request_uri: String,
}

impl OidcSignIn {
    /// The client `cfg` describes, whose credential is read here, for a
    /// server people reach at `public_origin`. `None` without
    /// `auth.client_id`.
    ///
    /// # Errors
    ///
    /// When the credential is missing or is not one.
    pub fn from_config(
        cfg: &AuthConfig,
        verifier: &OidcVerifier,
        public_origin: &Url,
    ) -> Result<Option<Self>, OidcInitError> {
        let Some(client_id) = cfg.client_id.clone() else {
            return Ok(None);
        };
        let credential = match (&cfg.client_key, &cfg.client_secret) {
            (Some(key), None) => key
                .read()
                .and_then(|text| ClientKey::parse(&text).map_err(str::to_owned))
                .map(|key| Credential::Key(Box::new(key)))
                .map_err(|e| OidcInitError(format!("auth.client_key: {e}")))?,
            (None, Some(secret)) => secret
                .read()
                .map(Credential::Secret)
                .map_err(|e| OidcInitError(format!("auth.client_secret: {e}")))?,
            _ => {
                return Err(OidcInitError(
                    "auth.client_id needs auth.client_key or auth.client_secret".into(),
                ));
            }
        };
        let redirect_uri = public_origin
            .join(CALLBACK)
            .map_err(|e| OidcInitError(format!("server.public_origin: {e}")))?;
        Ok(Some(Self(Arc::new(Client {
            verifier: verifier.clone(),
            client_id,
            credential,
            redirect_uri: redirect_uri.into(),
        }))))
    }

    /// The address to register at the issuer.
    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.0.redirect_uri
    }

    /// The public half of the client's key, as a JWK to register at the
    /// issuer.
    #[must_use]
    pub fn public_key(&self) -> Option<String> {
        match &self.0.credential {
            Credential::Key(key) => Some(key.public_jwk().to_string()),
            Credential::Secret(_) => None,
        }
    }

    /// Begin a sign-in.
    ///
    /// # Errors
    ///
    /// When the issuer does not answer, or refuses the request.
    pub async fn begin(&self) -> Result<StartedSignIn, SignInFailure> {
        let client = &self.0;
        let metadata = client.metadata().await?;
        let (state, nonce, code_verifier) = (random(), random(), random());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&code_verifier));
        let mut request = vec![
            ("client_id", client.client_id.clone()),
            ("response_type", "code".to_owned()),
            ("redirect_uri", client.redirect_uri.clone()),
            ("scope", SCOPE.to_owned()),
            ("state", state.clone()),
            ("nonce", nonce.clone()),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256".to_owned()),
        ];
        let push = match &client.credential {
            Credential::Key(key) => {
                request.push(("dpop_jkt", key.dpop_thumbprint()));
                true
            }
            Credential::Secret(_) => metadata.require_pushed_authorization_requests,
        };
        if push {
            let endpoint = endpoint(
                metadata.pushed_authorization_request_endpoint.as_ref(),
                "pushed_authorization_request_endpoint",
            )?;
            let pushed: Pushed = client.post(&metadata, endpoint, &request, false).await?;
            // All that the browser carries; the issuer has the rest.
            request = vec![
                ("client_id", client.client_id.clone()),
                ("request_uri", pushed.request_uri),
            ];
        }
        let authorize = endpoint(
            metadata.authorization_endpoint.as_ref(),
            "authorization_endpoint",
        )?;
        let mut url = Url::parse(authorize)
            .map_err(|e| SignInFailure::Refused(format!("authorization_endpoint: {e}")))?;
        url.query_pairs_mut().extend_pairs(&request);
        Ok(StartedSignIn {
            url: url.into(),
            state,
            nonce,
            code_verifier,
        })
    }

    /// Check who answered (RFC 9207): the code of one issuer must never be
    /// sent to another.
    ///
    /// # Errors
    ///
    /// When `iss` is another issuer, or missing though this one sends it.
    pub async fn check_issuer(&self, iss: Option<&str>) -> Result<(), SignInFailure> {
        let metadata = self.0.metadata().await?;
        let needed = metadata.authorization_response_iss_parameter_supported
            || matches!(self.0.credential, Credential::Key(_));
        match iss {
            Some(iss) if iss == metadata.issuer => Ok(()),
            None if !needed => Ok(()),
            _ => Err(SignInFailure::Refused(format!(
                "the answer names the issuer {:?}, not {:?}",
                iss.map(short),
                metadata.issuer
            ))),
        }
    }

    /// Trade the code of a sign-in for the claims of whoever signed in.
    ///
    /// # Errors
    ///
    /// When the issuer does not answer or refuses the code, or when what it
    /// answers does not hold.
    pub async fn finish(
        &self,
        code: &str,
        code_verifier: &str,
        nonce: &str,
    ) -> Result<OidcClaims, SignInFailure> {
        let client = &self.0;
        let metadata = client.metadata().await?;
        let form = [
            ("grant_type", "authorization_code".to_owned()),
            ("code", code.to_owned()),
            ("redirect_uri", client.redirect_uri.clone()),
            ("code_verifier", code_verifier.to_owned()),
        ];
        let url = endpoint(metadata.token_endpoint.as_ref(), "token_endpoint")?;
        let tokens: Tokens = client.post(&metadata, url, &form, true).await?;
        // An issuer that ignored the proof left the token to whoever finds it.
        if matches!(client.credential, Credential::Key(_))
            && !tokens.token_type.eq_ignore_ascii_case("DPoP")
        {
            return Err(SignInFailure::Refused(
                "the issuer did not bind its token to a key (DPoP)".into(),
            ));
        }
        let id_token = tokens
            .id_token
            .ok_or_else(|| SignInFailure::Refused("the issuer sent no ID token".into()))?;
        client
            .verifier
            .verify_id_token(&id_token, &client.client_id, nonce)
            .await
            .map_err(SignInFailure::IdToken)
    }
}
