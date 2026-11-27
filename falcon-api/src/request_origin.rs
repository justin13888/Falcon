//! Main-listener guard against DNS rebinding and cross-site requests
//! ([api/http] "Host and Origin checks").

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use falcon_core::ServerConfig;
use tracing::debug;
use url::Url;

use crate::error::ApiError;

/// The detail of every [`refuse_foreign_requests`] refusal. Fixed, so a
/// refusal never echoes the offending `Host` or `Origin` back.
const REFUSAL_DETAIL: &str = "foreign Host or Origin";

/// Refuse a request from a foreign `Host` or `Origin` with `403` and a fixed
/// [`ApiError::Forbidden`] body. A request is refused when:
///
/// - its `Host` (the URI authority when there is no `Host`, as in HTTP/2)
///   is malformed or names a host [`ServerConfig::allows_host`] refuses:
///   anything but an IP literal, `localhost` or a `*.localhost` name, or a
///   `server.allowed_hosts` entry (case-insensitive, port and one trailing
///   `.` ignored); or
/// - it carries an `Origin` that is not `server.public_origin`, not in
///   `server.cors_allow_origins`, and whose host and port differ from the
///   request's `Host` — a port-less `Host` stands for the Origin scheme's
///   default port, and the scheme itself is not compared. `Origin: null` is
///   always refused.
///
/// A request without either header passes. The composition root layers this
/// over the main router only; the operations listener is not guarded.
pub async fn refuse_foreign_requests(
    State(server): State<Arc<ServerConfig>>,
    req: Request,
    next: Next,
) -> Response {
    if is_foreign(&req, &server) {
        return ApiError::Forbidden(REFUSAL_DETAIL.to_string()).into_response();
    }
    next.run(req).await
}

/// The [`refuse_foreign_requests`] decision, logging the offending value at
/// debug.
fn is_foreign(req: &Request, server: &ServerConfig) -> bool {
    let host = match req.headers().get(header::HOST) {
        Some(value) => match value.to_str() {
            Ok(text) => Some(text),
            Err(_) => {
                debug!(host = ?value, "refused a request with a non-text Host");
                return true;
            }
        },
        None => req.uri().authority().map(|a| a.as_str()),
    };
    let host = match host {
        Some(raw) => match split_authority(raw) {
            Some(parts) if server.allows_host(parts.0) => Some(parts),
            _ => {
                debug!(host = raw, "refused a request naming a foreign Host");
                return true;
            }
        },
        None => None,
    };
    if let Some(origin) = req.headers().get(header::ORIGIN)
        && !origin_is_allowed(origin, host, server)
    {
        debug!(origin = ?origin, "refused a request from a foreign Origin");
        return true;
    }
    false
}

/// Split a `host[:port]` authority into its host (an IPv6 literal without
/// brackets) and port. `None` when it is malformed.
fn split_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':')?.parse().ok()?)
        };
        return Some((host, port));
    }
    // An unbracketed IPv6 literal has no port to split off.
    if authority.parse::<Ipv6Addr>().is_ok() {
        return Some((authority, None));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port.parse().ok()?)),
        None => (authority, None),
    };
    (!host.is_empty()).then_some((host, port))
}

/// Whether a request carrying `origin` may proceed: the Origin is
/// `public_origin` or in `cors_allow_origins` (the list the CORS layer
/// echoes), or its host and port are the request's own `host`.
fn origin_is_allowed(
    origin: &HeaderValue,
    host: Option<(&str, Option<u16>)>,
    server: &ServerConfig,
) -> bool {
    // `null` and other opaque origins never parse to a host.
    let Some(url) = origin.to_str().ok().and_then(|o| Url::parse(o).ok()) else {
        return false;
    };
    let origin_tuple = url.origin();
    if !origin_tuple.is_tuple() {
        return false;
    }
    if server
        .cors_allow_origins
        .iter()
        .chain(&server.public_origin)
        .any(|allowed| allowed.origin() == origin_tuple)
    {
        return true;
    }
    let (Some((host, port)), Some(origin_host), Some(origin_port)) =
        (host, url.host(), url.port_or_known_default())
    else {
        return false;
    };
    let scheme_default = match url.scheme() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    port.or(scheme_default) == Some(origin_port) && same_host(host, &origin_host)
}

/// Whether a request's `Host` names the same host as an Origin: equal IP
/// addresses, or domains equal ignoring ASCII case. One trailing `.` on
/// either side is ignored, as [`ServerConfig::allows_host`] ignores it.
fn same_host(host: &str, origin_host: &url::Host<&str>) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    match (host.parse::<IpAddr>(), origin_host) {
        (Ok(IpAddr::V4(a)), url::Host::Ipv4(b)) => a == *b,
        (Ok(IpAddr::V6(a)), url::Host::Ipv6(b)) => a == *b,
        (Err(_), url::Host::Domain(domain)) => {
            host.eq_ignore_ascii_case(domain.strip_suffix('.').unwrap_or(domain))
        }
        _ => false,
    }
}

// Behaviour over HTTP lives in tests/request_origin.rs.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use proptest::prelude::*;
    use tower::ServiceExt as _;

    use super::*;

    #[test]
    fn split_authority_handles_ports_and_ipv6() {
        assert_eq!(split_authority("example.com"), Some(("example.com", None)));
        assert_eq!(
            split_authority("example.com:8080"),
            Some(("example.com", Some(8080)))
        );
        assert_eq!(split_authority("[::1]:3000"), Some(("::1", Some(3000))));
        assert_eq!(split_authority("[::1]"), Some(("::1", None)));
        assert_eq!(split_authority("::1"), Some(("::1", None)));
        for malformed in [
            "",
            ":3000",
            "example.com:",
            "example.com:http",
            "example.com:99999",
            "[::1",
            "[::1]3000",
        ] {
            assert_eq!(split_authority(malformed), None, "{malformed:?}");
        }
    }

    /// Hostnames of letter-first labels: under the URL standard a name whose
    /// last label is all digits parses as an IPv4 address instead. No label
    /// starts with `x`, so none is an `xn--` punycode label, which `Url`
    /// rejects unless it decodes.
    fn hostname() -> impl Strategy<Value = String> {
        "[a-wyz][a-z0-9-]{0,10}(\\.[a-wyz][a-z0-9-]{0,10}){0,3}"
    }

    /// An address as it appears in an authority: IPv6 in brackets.
    fn ip_literal(ip: IpAddr) -> String {
        match ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        }
    }

    proptest! {
        #[test]
        fn split_authority_round_trips_addresses_and_hostnames(
            ip in any::<IpAddr>(),
            name in hostname(),
            port in any::<u16>(),
        ) {
            let authority = format!("{}:{port}", ip_literal(ip));
            let (host, parsed_port) = split_authority(&authority).unwrap();
            prop_assert_eq!(host.parse::<IpAddr>().unwrap(), ip);
            prop_assert_eq!(parsed_port, Some(port));
            let authority = format!("{name}:{port}");
            prop_assert_eq!(split_authority(&authority), Some((name.as_str(), Some(port))));
            prop_assert_eq!(split_authority(&name), Some((name.as_str(), None)));
        }

        /// Outside the configured lists, an Origin passes exactly when its
        /// host and port are the request's `Host`.
        #[test]
        fn an_origin_passes_exactly_when_it_names_the_hosts_host_and_port(
            name in hostname(),
            other_name in hostname(),
            port in any::<u16>(),
            other_port in any::<u16>(),
            https in any::<bool>(),
        ) {
            prop_assume!(port != other_port && !name.eq_ignore_ascii_case(&other_name));
            let scheme = if https { "https" } else { "http" };
            let server = ServerConfig::default();
            let host = Some((name.as_str(), Some(port)));
            let origin = |name: &str, port: u16| {
                HeaderValue::from_str(&format!("{scheme}://{name}:{port}")).unwrap()
            };
            prop_assert!(origin_is_allowed(&origin(&name, port), host, &server));
            prop_assert!(!origin_is_allowed(&origin(&name, other_port), host, &server));
            prop_assert!(!origin_is_allowed(&origin(&other_name, port), host, &server));
        }

        /// A port-less `Host` stands for the Origin scheme's default port, and
        /// only that port.
        #[test]
        fn a_port_less_host_matches_only_the_schemes_default_port(
            name in hostname(),
            port in any::<u16>(),
            https in any::<bool>(),
        ) {
            let (scheme, default) = if https { ("https", 443) } else { ("http", 80) };
            prop_assume!(port != default);
            let server = ServerConfig::default();
            let host = Some((name.as_str(), None));
            let origin = |port: Option<u16>| {
                let text = match port {
                    Some(port) => format!("{scheme}://{name}:{port}"),
                    None => format!("{scheme}://{name}"),
                };
                HeaderValue::from_str(&text).unwrap()
            };
            prop_assert!(origin_is_allowed(&origin(None), host, &server));
            prop_assert!(origin_is_allowed(&origin(Some(default)), host, &server));
            prop_assert!(!origin_is_allowed(&origin(Some(port)), host, &server));
        }

        /// The same exactness for an address, IPv6 bracketed in both the
        /// `Host` and the Origin.
        #[test]
        fn an_origin_passes_exactly_when_it_names_the_hosts_address_and_port(
            ip in any::<IpAddr>(),
            other_ip in any::<IpAddr>(),
            port in any::<u16>(),
            other_port in any::<u16>(),
            https in any::<bool>(),
        ) {
            prop_assume!(ip != other_ip && port != other_port);
            let scheme = if https { "https" } else { "http" };
            let server = ServerConfig::default();
            let authority = format!("{}:{port}", ip_literal(ip));
            let host = split_authority(&authority);
            prop_assert!(host.is_some());
            let origin = |ip: IpAddr, port: u16| {
                HeaderValue::from_str(&format!("{scheme}://{}:{port}", ip_literal(ip))).unwrap()
            };
            prop_assert!(origin_is_allowed(&origin(ip, port), host, &server));
            prop_assert!(!origin_is_allowed(&origin(ip, other_port), host, &server));
            prop_assert!(!origin_is_allowed(&origin(other_ip, port), host, &server));
        }
    }

    /// Without a `Host` header (HTTP/2 carries `:authority` instead) the URI
    /// authority is checked; a `Host` that is not text is refused.
    #[tokio::test]
    async fn the_uri_authority_stands_in_for_a_missing_host() {
        let app = Router::new().route("/x", get(|| async { "ok" })).layer(
            axum::middleware::from_fn_with_state(
                Arc::new(ServerConfig::default()),
                refuse_foreign_requests,
            ),
        );
        for (uri, expected) in [
            ("http://evil.example/x", StatusCode::FORBIDDEN),
            ("http://localhost:3000/x", StatusCode::OK),
            ("/x", StatusCode::OK),
        ] {
            let req = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), expected, "{uri}");
        }
        let req = axum::http::Request::builder()
            .uri("/x")
            .header(header::HOST, HeaderValue::from_bytes(b"\xff").unwrap())
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
}
