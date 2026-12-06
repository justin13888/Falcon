//! Resolving the client IP through the trusted-proxy allowlist
//! (docs/api/http.md).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use ipnet::IpNet;

/// The client IP resolved for one request through the trusted-proxy
/// allowlist ([`client_ip`]). Injected as a request extension by
/// [`resolve_client_ip`] and consumed by the auth-failure telemetry and
/// audit entries. Telemetry only, never an authorization input (api/http.md
/// D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

impl std::fmt::Display for ClientIp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Resolve the client IP for a request (docs/api/http.md):
///
/// 1. A peer **not** in `trusted` is the client — `X-Forwarded-For` is
///    ignored entirely (any direct client can set it; believing it would let
///    an attacker write arbitrary addresses into the security log).
/// 2. A trusted peer's `X-Forwarded-For` is walked **right to left**; trusted
///    entries are skipped and the first non-trusted entry — the rightmost
///    untrusted hop — wins. Everything further left was appended by something
///    Falcon does not trust and is discarded.
/// 3. Every entry trusted, or the header absent/malformed/unparseable ⇒ fall
///    back to the peer address. A malformed header is never a request error:
///    client IP is telemetry, not authorization input (api/http.md D7).
#[must_use]
pub fn client_ip(peer_addr: IpAddr, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    let is_trusted = |ip: IpAddr| trusted.iter().any(|net| net.contains(&ip));
    if !is_trusted(peer_addr) {
        return peer_addr;
    }
    // Join repeated X-Forwarded-For headers in arrival order — per RFC 9110
    // list semantics that is equivalent to one comma-separated header, which
    // is what append-style proxy chains produce (api/http.md A4).
    let mut chain = String::new();
    for value in headers.get_all("x-forwarded-for") {
        let Ok(part) = value.to_str() else {
            // A non-ASCII header is malformed: fall back to the peer.
            return peer_addr;
        };
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(part);
    }
    for entry in chain.split(',').rev() {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Ok(ip) = entry.parse::<IpAddr>() else {
            // A malformed entry poisons everything left of it — an untrusted
            // writer put it there — so degrade to the peer address.
            return peer_addr;
        };
        if !is_trusted(ip) {
            return ip;
        }
    }
    peer_addr
}

/// Middleware resolving one [`ClientIp`] per request from the connection's
/// peer address, the `X-Forwarded-For` header, and the
/// `server.trusted_proxies` allowlist ([`client_ip`]). Requires the server to
/// be driven with `into_make_service_with_connect_info::<SocketAddr>()`.
/// Without connect info (unit tests, embeddings) no extension is inserted and
/// downstream consumers simply omit the field.
pub async fn resolve_client_ip(
    State(trusted): State<Arc<Vec<IpNet>>>,
    mut req: Request,
    next: Next,
) -> Response {
    if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() {
        let ip = client_ip(peer.ip(), req.headers(), &trusted);
        req.extensions_mut().insert(ClientIp(ip));
    }
    next.run(req).await
}

#[cfg(test)]
mod tests;
