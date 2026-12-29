//! What an OIDC issuer publishes: its discovery document and its signing
//! keys, fetched when they are first needed and kept for
//! `auth.jwks_cache_ttl`. An issuer that is down is asked again by whoever
//! needs it next, so neither startup nor anything already signed in waits
//! for it (adr/0103).

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// The longest any one request to the issuer takes.
const TIMEOUT: Duration = Duration::from_secs(5);
/// How long a failure answers for the requests that waited behind it, so an
/// issuer that never answers costs them one timeout and not one each.
const FAILURE_KEPT: Duration = Duration::from_secs(1);
/// An unknown key asks for the keys again, unless they are younger.
const KEYS_SETTLED: Duration = Duration::from_secs(10);

/// The parts of the discovery document Falcon uses (OpenID Connect
/// Discovery, RFC 8414, RFC 9126, RFC 9207, RFC 9449).
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Metadata {
    pub issuer: String,
    pub jwks_uri: String,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub pushed_authorization_request_endpoint: Option<String>,
    #[serde(default)]
    pub require_pushed_authorization_requests: bool,
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
    pub token_endpoint_auth_signing_alg_values_supported: Option<Vec<String>>,
    #[serde(default)]
    pub dpop_signing_alg_values_supported: Vec<String>,
    #[serde(default)]
    pub authorization_response_iss_parameter_supported: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct Jwks {
    pub keys: Vec<Jwk>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Jwk {
    pub kid: Option<String>,
    pub kty: String,
    pub crv: Option<String>,
    pub n: Option<String>,
    pub e: Option<String>,
    pub x: Option<String>,
    pub y: Option<String>,
}

/// One issuer, and what it last published.
pub(super) struct Issuer {
    /// `auth.issuer` without a trailing slash: what accounts are linked to.
    pub configured: String,
    /// For the requests that carry a code or a credential, which a redirect
    /// would take along to wherever it points: it follows none.
    pub http: reqwest::Client,
    /// For what the issuer publishes, which may be behind a redirect.
    documents: reqwest::Client,
    ttl: Duration,
    metadata: Cached<Metadata>,
    keys: Cached<Jwks>,
}

impl Issuer {
    pub(super) fn new(issuer: &url::Url, ttl: Duration) -> Result<Self, reqwest::Error> {
        Ok(Self {
            configured: issuer.as_str().trim_end_matches('/').to_owned(),
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            documents: reqwest::Client::builder().timeout(TIMEOUT).build()?,
            ttl,
            metadata: Cached::default(),
            keys: Cached::default(),
        })
    }

    /// The discovery document, an old one when the issuer does not answer.
    pub(super) async fn metadata(&self) -> Result<Arc<Metadata>, String> {
        let fetched = self.metadata.get(self.ttl, || self.discover()).await;
        match fetched {
            Ok(metadata) => Ok(metadata),
            Err(e) => self.metadata.last().await.ok_or(e),
        }
    }

    async fn discover(&self) -> Result<Metadata, String> {
        let url = format!("{}/.well-known/openid-configuration", self.configured);
        let metadata: Metadata = self.get_json(&url).await?;
        // OpenID Connect Discovery 4.3: a document that speaks for another
        // issuer would have its tokens accepted here.
        if metadata.issuer.trim_end_matches('/') != self.configured {
            return Err(format!(
                "{url} is for the issuer {:?}, not {:?}",
                metadata.issuer, self.configured
            ));
        }
        Ok(metadata)
    }

    /// The signing keys, fetched if they are older than the cache keeps
    /// them. Never old ones: a key the issuer withdrew must stop counting.
    pub(super) async fn keys(&self) -> Result<Arc<Jwks>, String> {
        self.keys_within(self.ttl).await
    }

    /// The signing keys after the issuer may have changed them.
    pub(super) async fn changed_keys(&self) -> Result<Arc<Jwks>, String> {
        self.keys_within(KEYS_SETTLED).await
    }

    async fn keys_within(&self, age: Duration) -> Result<Arc<Jwks>, String> {
        let metadata = self.metadata().await?;
        self.keys
            .get(age, || self.get_json(&metadata.jwks_uri))
            .await
    }

    async fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T, String> {
        let response = self
            .documents
            .get(url)
            .send()
            .await
            .map_err(|e| format!("GET {url}: {}", causes(&e)))?;
        if !response.status().is_success() {
            return Err(format!("GET {url}: status {}", response.status()));
        }
        response
            .json()
            .await
            .map_err(|e| format!("GET {url}: {}", causes(&e)))
    }
}

/// An error and what caused it: reqwest's own message stops at "error
/// sending request", which a certificate nobody trusts and a wrong port
/// share. The URL, which it would repeat, is left out.
pub(super) fn causes(e: &reqwest::Error) -> String {
    let mut text = if e.is_timeout() {
        "no answer in time".to_owned()
    } else {
        "the request failed".to_owned()
    };
    let mut cause = std::error::Error::source(e);
    while let Some(e) = cause {
        text = format!("{text}: {e}");
        cause = e.source();
    }
    text
}

/// A value fetched by one caller at a time, whom the others wait for.
struct Cached<T>(Mutex<Slot<T>>);

struct Slot<T> {
    value: Option<(Arc<T>, Instant)>,
    failure: Option<(String, Instant)>,
}

impl<T> Default for Cached<T> {
    fn default() -> Self {
        Self(Mutex::new(Slot {
            value: None,
            failure: None,
        }))
    }
}

impl<T> Cached<T> {
    /// The value if it is younger than `age`, else what `fetch` answers.
    async fn get<F>(&self, age: Duration, fetch: impl FnOnce() -> F) -> Result<Arc<T>, String>
    where
        F: Future<Output = Result<T, String>>,
    {
        let mut slot = self.0.lock().await;
        if let Some((value, at)) = &slot.value
            && at.elapsed() < age
        {
            return Ok(Arc::clone(value));
        }
        if let Some((failure, at)) = &slot.failure
            && at.elapsed() < FAILURE_KEPT
        {
            return Err(failure.clone());
        }
        match fetch().await {
            Ok(value) => {
                let value = Arc::new(value);
                slot.value = Some((Arc::clone(&value), Instant::now()));
                slot.failure = None;
                Ok(value)
            }
            Err(e) => {
                slot.failure = Some((e.clone(), Instant::now()));
                Err(e)
            }
        }
    }

    /// The last value fetched, however old.
    async fn last(&self) -> Option<Arc<T>> {
        let slot = self.0.lock().await;
        slot.value.as_ref().map(|(value, _)| Arc::clone(value))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    const AGE: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn a_value_is_fetched_again_once_it_is_old_or_wanted_newer() {
        let (cached, fetches) = (Cached::default(), AtomicU32::new(0));
        let get = |age| {
            cached.get(age, || async {
                Ok(fetches.fetch_add(1, Ordering::Relaxed))
            })
        };
        assert_eq!(*get(AGE).await.unwrap(), 0);
        tokio::time::advance(KEYS_SETTLED).await;
        assert_eq!(*get(AGE).await.unwrap(), 0);
        assert_eq!(*get(KEYS_SETTLED).await.unwrap(), 1);
        assert_eq!(*get(KEYS_SETTLED).await.unwrap(), 1);
        tokio::time::advance(AGE).await;
        assert_eq!(*get(AGE).await.unwrap(), 2);
    }

    /// Callers that waited behind a request that failed share its failure,
    /// and what was fetched before stays to be had.
    #[tokio::test(start_paused = true)]
    async fn a_failure_is_shared_for_a_moment() {
        let (cached, fetches) = (Cached::default(), AtomicU32::new(0));
        let fail = || {
            cached.get(AGE, || async {
                fetches.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(TIMEOUT).await;
                Err("down".to_owned())
            })
        };
        let (one, two) = tokio::join!(fail(), fail());
        assert_eq!((one, two), (Err("down".into()), Err("down".into())));
        assert_eq!(fetches.load(Ordering::Relaxed), 1);
        assert_eq!(cached.last().await, None);

        tokio::time::advance(FAILURE_KEPT).await;
        assert_eq!(*cached.get(AGE, || async { Ok(7) }).await.unwrap(), 7);
        tokio::time::advance(AGE).await;
        fail().await.unwrap_err();
        assert_eq!(cached.last().await.as_deref(), Some(&7));
    }
}
