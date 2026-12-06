//! What the axum host knows about a request that the Kynos service cannot
//! see: the client IP resolved through the trusted-proxy allowlist, and the
//! request path.
//!
//! The host forwards each request into the Kynos service inside
//! [`RequestMeta::scope`], so code that runs while the service serves it --
//! the authenticator logging a rejected token, a handler writing an audit
//! entry -- reads it back with [`RequestMeta::current`]. Telemetry only,
//! never an authorization input (api/http.md D7). A request that did not
//! come through the host (an in-process test client) has none, and the
//! consumers omit the fields.

use std::future::Future;
use std::net::IpAddr;

tokio::task_local! {
    static META: RequestMeta;
}

/// Per-request facts the host resolved before handing the request on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestMeta {
    /// The client IP, when the host established one.
    pub client_ip: Option<IpAddr>,
    /// The request path, without the query string.
    pub path: Option<String>,
}

impl RequestMeta {
    /// Run `future` with `self` as the current request's metadata.
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        META.scope(self, future).await
    }

    /// The current request's metadata, or the empty value outside a scope.
    #[must_use]
    pub fn current() -> Self {
        META.try_with(Clone::clone).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn current_reads_the_enclosing_scope_and_is_empty_outside() {
        assert_eq!(RequestMeta::current(), RequestMeta::default());
        let meta = RequestMeta {
            client_ip: Some(IpAddr::from([198, 51, 100, 4])),
            path: Some("/api/cameras".into()),
        };
        let seen = meta.clone().scope(async { RequestMeta::current() }).await;
        assert_eq!(seen, meta);
    }
}
