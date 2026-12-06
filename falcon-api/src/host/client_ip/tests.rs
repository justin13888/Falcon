#![allow(clippy::unwrap_used)]

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::http::HeaderMap;
use axum::routing::get;
use ipnet::IpNet;

use super::*;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn nets(entries: &[&str]) -> Vec<IpNet> {
    entries
        .iter()
        .map(|e| {
            e.parse::<IpNet>()
                .or_else(|_| e.parse::<IpAddr>().map(IpNet::from))
                .unwrap()
        })
        .collect()
}

fn xff(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", value.parse().unwrap());
    headers
}

#[test]
fn untrusted_peer_spoofed_xff_is_ignored() {
    // A direct client forging X-Forwarded-For must not be believed: the
    // header is not parsed at all when the peer is not allowlisted.
    let peer = ip("203.0.113.7");
    let got = client_ip(peer, &xff("10.9.9.9"), &nets(&["127.0.0.1/32"]));
    assert_eq!(got, peer);
}

#[test]
fn empty_allowlist_never_honors_xff() {
    let peer = ip("127.0.0.1");
    assert_eq!(client_ip(peer, &xff("10.9.9.9"), &[]), peer);
}

#[test]
fn trusted_peer_resolves_the_rightmost_untrusted_hop() {
    // Chain: attacker-prepended spoof, then the real client, appended by
    // the trusted proxy. Walking right to left, the first non-trusted
    // entry — the real client — wins; the spoof is discarded.
    let trusted = nets(&["127.0.0.1/32"]);
    let got = client_ip(ip("127.0.0.1"), &xff("10.9.9.9, 198.51.100.4"), &trusted);
    assert_eq!(got, ip("198.51.100.4"));
}

#[test]
fn trusted_intermediate_hops_are_skipped() {
    let trusted = nets(&["127.0.0.1", "172.18.0.0/16"]);
    let got = client_ip(ip("127.0.0.1"), &xff("198.51.100.4, 172.18.0.10"), &trusted);
    assert_eq!(got, ip("198.51.100.4"));
}

#[test]
fn every_entry_trusted_falls_back_to_peer() {
    let trusted = nets(&["127.0.0.0/8"]);
    let got = client_ip(ip("127.0.0.1"), &xff("127.0.0.2, 127.0.0.3"), &trusted);
    assert_eq!(got, ip("127.0.0.1"));
}

#[test]
fn absent_or_malformed_header_falls_back_to_peer() {
    let trusted = nets(&["127.0.0.1/32"]);
    let peer = ip("127.0.0.1");
    assert_eq!(client_ip(peer, &HeaderMap::new(), &trusted), peer);
    assert_eq!(client_ip(peer, &xff("not-an-ip"), &trusted), peer);
    assert_eq!(client_ip(peer, &xff(""), &trusted), peer);
    // A malformed entry left of a trusted one degrades to the peer too.
    let loopback = nets(&["127.0.0.0/8"]);
    assert_eq!(client_ip(peer, &xff("garbage, 127.0.0.2"), &loopback), peer);
}

#[test]
fn ipv6_peer_and_hops_resolve() {
    let trusted = nets(&["::1", "fd00::/8"]);
    let got = client_ip(ip("::1"), &xff("2001:db8::5, fd00::10"), &trusted);
    assert_eq!(got, ip("2001:db8::5"));
}

#[test]
fn repeated_xff_headers_are_joined_in_order() {
    let trusted = nets(&["127.0.0.1/32"]);
    let mut headers = HeaderMap::new();
    headers.append("x-forwarded-for", "10.9.9.9".parse().unwrap());
    headers.append("x-forwarded-for", "198.51.100.4".parse().unwrap());
    assert_eq!(
        client_ip(ip("127.0.0.1"), &headers, &trusted),
        ip("198.51.100.4")
    );
}

#[tokio::test]
async fn resolve_client_ip_middleware_inserts_the_extension() {
    use tower::ServiceExt as _;

    let trusted = Arc::new(nets(&["127.0.0.1/32"]));
    let app = Router::new()
        .route(
            "/probe",
            get(|req: Request| async move {
                req.extensions()
                    .get::<ClientIp>()
                    .map_or_else(|| "none".to_string(), ToString::to_string)
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            trusted,
            resolve_client_ip,
        ));

    let mut req = axum::http::Request::builder()
        .uri("/probe")
        .header("x-forwarded-for", "198.51.100.4")
        .body(axum::body::Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4444))));
    let res = app.clone().oneshot(req).await.unwrap();
    let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
    assert_eq!(&body[..], b"198.51.100.4");

    // No connect info (a bare test request): no extension is inserted.
    let req = axum::http::Request::builder()
        .uri("/probe")
        .body(axum::body::Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
    assert_eq!(&body[..], b"none");
}
