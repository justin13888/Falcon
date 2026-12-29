//! Falcon as the issuer's client: its credential, and the requests it
//! proves itself in.

use std::sync::Arc;

use jiff::Timestamp;
use reqwest::StatusCode;
use serde::Deserialize;

use super::OidcVerifier;
use super::client_key::ClientKey;
use super::issuer::{Metadata, causes};
use super::sign_in::SignInFailure;

const ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

pub(super) enum Credential {
    Key(Box<ClientKey>),
    Secret(String),
}

/// Falcon as the issuer knows it.
pub(super) struct Client {
    pub verifier: OidcVerifier,
    pub client_id: String,
    pub credential: Credential,
    pub redirect_uri: String,
}

/// An OAuth error response (RFC 6749, 5.2).
#[derive(Default, Deserialize)]
#[serde(default)]
struct Refusal {
    error: String,
    error_description: String,
}

impl Client {
    /// What the issuer publishes, if a sign-in with this credential can
    /// work there.
    pub(super) async fn metadata(&self) -> Result<Arc<Metadata>, SignInFailure> {
        let metadata = self
            .verifier
            .issuer
            .metadata()
            .await
            .map_err(SignInFailure::Unavailable)?;
        let missing = match &self.credential {
            Credential::Key(_) => missing_for_a_key(&metadata),
            Credential::Secret(_) => Vec::new(),
        };
        if missing.is_empty() {
            Ok(metadata)
        } else {
            Err(SignInFailure::Refused(format!(
                "the issuer does not say it supports {}, which auth.client_key needs; \
                 auth.client_secret works without",
                missing.join(", ")
            )))
        }
    }

    /// `POST` a form as this client, with a DPoP proof when `prove` and it
    /// has a key.
    pub(super) async fn post<T: serde::de::DeserializeOwned>(
        &self,
        metadata: &Metadata,
        url: &str,
        form: &[(&'static str, String)],
        prove: bool,
    ) -> Result<T, SignInFailure> {
        let mut dpop_nonce = None;
        loop {
            let response = self
                .request(metadata, url, form, prove, dpop_nonce.as_deref())
                .send()
                .await
                .map_err(|e| SignInFailure::Unavailable(format!("POST {url}: {}", causes(&e))))?;
            let status = response.status();
            if status.is_success() {
                return response
                    .json()
                    .await
                    .map_err(|e| SignInFailure::Refused(format!("POST {url}: {}", causes(&e))));
            }
            let offered = response
                .headers()
                .get("dpop-nonce")
                .and_then(|nonce| nonce.to_str().ok())
                .map(str::to_owned);
            let refusal: Refusal = response.json().await.unwrap_or_default();
            // RFC 9449, section 8: once, with the nonce it asks for.
            if refusal.error == "use_dpop_nonce" && dpop_nonce.is_none() && offered.is_some() {
                dpop_nonce = offered;
                continue;
            }
            let text = format!(
                "POST {url}: status {status}, {:?}: {:?}",
                short(&refusal.error),
                short(&refusal.error_description)
            );
            return Err(
                if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                    SignInFailure::Unavailable(text)
                } else {
                    SignInFailure::Refused(text)
                },
            );
        }
    }

    fn request(
        &self,
        metadata: &Metadata,
        url: &str,
        form: &[(&'static str, String)],
        prove: bool,
        dpop_nonce: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let request = self.verifier.issuer.http.post(url);
        let mut form = form.to_vec();
        match &self.credential {
            Credential::Key(key) => {
                let now = Timestamp::now().as_second();
                let assertion = key.assertion(&self.client_id, &metadata.issuer, now);
                form.push(("client_assertion_type", ASSERTION_TYPE.to_owned()));
                form.push(("client_assertion", assertion));
                if !form.iter().any(|(name, _)| *name == "client_id") {
                    form.push(("client_id", self.client_id.clone()));
                }
                let request = request.form(&form);
                if prove {
                    request.header("DPoP", key.proof(url, dpop_nonce, now))
                } else {
                    request
                }
            }
            Credential::Secret(secret) => {
                // RFC 8414: an issuer that says nothing takes the header.
                let header = metadata
                    .token_endpoint_auth_methods_supported
                    .as_ref()
                    .is_none_or(|all| all.iter().any(|m| m == "client_secret_basic"));
                if header {
                    // RFC 6749, 2.3.1: each encoded as in a form.
                    let encoded = |s: &str| {
                        url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>()
                    };
                    request
                        .basic_auth(encoded(&self.client_id), Some(encoded(secret)))
                        .form(&form)
                } else {
                    form.retain(|(name, _)| *name != "client_id");
                    form.push(("client_id", self.client_id.clone()));
                    form.push(("client_secret", secret.clone()));
                    request.form(&form)
                }
            }
        }
    }
}

/// What a sign-in with a key needs that the issuer does not say it has.
fn missing_for_a_key(metadata: &Metadata) -> Vec<&'static str> {
    let lists = |all: &Option<Vec<String>>, one: &str| {
        all.as_ref().is_some_and(|all| all.iter().any(|a| a == one))
    };
    [
        (
            metadata.pushed_authorization_request_endpoint.is_some(),
            "pushed authorization requests",
        ),
        (
            lists(
                &metadata.token_endpoint_auth_methods_supported,
                "private_key_jwt",
            ),
            "private_key_jwt",
        ),
        (
            lists(
                &metadata.token_endpoint_auth_signing_alg_values_supported,
                "EdDSA",
            ),
            "client assertions signed with EdDSA",
        ),
        (
            metadata
                .dpop_signing_alg_values_supported
                .iter()
                .any(|alg| alg == "EdDSA"),
            "DPoP with EdDSA",
        ),
    ]
    .into_iter()
    .filter_map(|(has, what)| (!has).then_some(what))
    .collect()
}

/// The endpoint the discovery document calls `name`.
pub(super) fn endpoint<'a>(url: Option<&'a String>, name: &str) -> Result<&'a str, SignInFailure> {
    url.map(String::as_str)
        .ok_or_else(|| SignInFailure::Refused(format!("the issuer publishes no {name}")))
}

/// As much of a stranger's text as belongs in a log.
pub(super) fn short(text: &str) -> String {
    text.chars().take(200).collect()
}
