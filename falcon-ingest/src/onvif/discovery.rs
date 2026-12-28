//! WS-Discovery: find ONVIF devices with a SOAP-over-UDP multicast probe.
//!
//! The probe speaks the WS-Discovery revision the ONVIF core specification
//! normatively references (April 2005, with WS-Addressing 200408) — that is
//! the dialect actual Profile S devices answer. The response parser matches by
//! local name only, so a device answering with the OASIS 2009 (WS-Discovery
//! 1.1) namespaces parses identically.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::Instant;
use tracing::debug;
use url::Url;
use uuid::Uuid;

use super::error::OnvifError;
use super::soap::parse_xml;

/// The WS-Discovery IPv4 multicast group.
pub const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);

/// The WS-Discovery port.
pub const MULTICAST_PORT: u16 = 3702;

/// Largest datagram accepted from a device.
const MAX_DATAGRAM: usize = 64 * 1024;

/// One device that answered the probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    /// The stable `EndpointReference/Address` (usually `urn:uuid:…`), when
    /// the device sent one.
    pub endpoint_reference: Option<String>,
    /// The device-service URLs from `XAddrs` — feed one to
    /// [`OnvifClient::new`](super::OnvifClient::new).
    pub xaddrs: Vec<Url>,
    /// The device's advertised scopes (`onvif://www.onvif.org/…`).
    pub scopes: Vec<String>,
    /// The advertised types as sent (QNames, e.g.
    /// `dn:NetworkVideoTransmitter`).
    pub types: Vec<String>,
    /// The socket address the reply came from.
    pub from: SocketAddr,
}

/// Probe the local network via multicast and collect every reply that
/// arrives within `timeout`. Malformed replies are skipped (logged at
/// `debug`), never fatal; duplicates (same endpoint reference) are folded.
pub async fn discover(timeout: Duration) -> Result<Vec<DiscoveredDevice>, OnvifError> {
    probe(SocketAddr::from((MULTICAST_ADDR, MULTICAST_PORT)), timeout).await
}

/// Probe one target address — the multicast group, or a specific device for
/// a directed (unicast) probe — and collect replies until `timeout`.
pub async fn probe(
    target: SocketAddr,
    timeout: Duration,
) -> Result<Vec<DiscoveredDevice>, OnvifError> {
    let socket = UdpSocket::bind(("0.0.0.0", 0)).await?;
    if target.ip().is_multicast() {
        // Link-local discovery per SOAP-over-UDP; never route beyond it.
        socket.set_multicast_ttl_v4(1)?;
    }

    let message_id = format!("urn:uuid:{}", Uuid::now_v7());
    let envelope = probe_envelope(&message_id);
    socket.send_to(envelope.as_bytes(), target).await?;

    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut devices: Vec<DiscoveredDevice> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (len, from) = match tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await {
            Ok(Ok(received)) => received,
            // Window elapsed: discovery is done, not failed.
            Err(_) => break,
            Ok(Err(err)) => return Err(err.into()),
        };
        let datagram = buf.get(..len).unwrap_or_default();
        match parse_probe_matches(datagram, from, Some(&message_id)) {
            Ok(matches) => {
                for device in matches {
                    let key = device
                        .endpoint_reference
                        .clone()
                        .unwrap_or_else(|| from.to_string());
                    if seen.insert(key) {
                        devices.push(device);
                    }
                }
            }
            Err(err) => debug!(%from, error = %err, "skipping malformed ws-discovery reply"),
        }
    }
    Ok(devices)
}

/// The probe envelope: WS-Discovery `Probe` for `dn:NetworkVideoTransmitter`
/// with a fresh `MessageID`.
fn probe_envelope(message_id: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
         xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" \
         xmlns:dn=\"http://www.onvif.org/ver10/network/wsdl\">\
         <s:Header>\
         <a:Action s:mustUnderstand=\"1\">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action>\
         <a:MessageID>{message_id}</a:MessageID>\
         <a:To s:mustUnderstand=\"1\">urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>\
         </s:Header>\
         <s:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></s:Body>\
         </s:Envelope>"
    )
}

#[cfg(fuzzing)]
pub(super) fn read_answer(datagram: &[u8]) {
    let from = SocketAddr::from(([192, 0, 2, 1], MULTICAST_PORT));
    let _ = std::hint::black_box(parse_probe_matches(datagram, from, Some("urn:uuid:x")));
}

/// Parse one `ProbeMatches` datagram. When `expect_relates_to` is given and
/// the reply carries a `RelatesTo`, a mismatch is rejected (it answers some
/// other probe on the network).
fn parse_probe_matches(
    datagram: &[u8],
    from: SocketAddr,
    expect_relates_to: Option<&str>,
) -> Result<Vec<DiscoveredDevice>, OnvifError> {
    let doc = parse_xml(datagram)?;

    if let (Some(expected), Some(relates)) = (expect_relates_to, doc.find("RelatesTo"))
        && relates.text() != expected
    {
        return Err(OnvifError::Parse(format!(
            "RelatesTo {:?} does not match probe {expected:?}",
            relates.text()
        )));
    }

    let mut matches = Vec::new();
    let mut nodes = Vec::new();
    doc.find_all("ProbeMatch", &mut nodes);
    for node in nodes {
        let endpoint_reference = node
            .find("EndpointReference")
            .and_then(|epr| epr.child("Address"))
            .map(|a| a.text().to_string())
            .filter(|a| !a.is_empty());
        let xaddrs = node
            .find("XAddrs")
            .map(|x| {
                x.text()
                    .split_whitespace()
                    .filter_map(|s| Url::parse(s).ok())
                    .collect()
            })
            .unwrap_or_default();
        let scopes = node
            .find("Scopes")
            .map(|s| s.text().split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let types = node
            .find("Types")
            .map(|t| t.text().split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        matches.push(DiscoveredDevice {
            endpoint_reference,
            xaddrs,
            scopes,
            types,
            from,
        });
    }
    Ok(matches)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use assert_matches::assert_matches;

    use super::super::soap::parse_xml;
    use super::*;

    fn probe_matches_fixture(relates_to: &str) -> String {
        // The 2009 (WS-Discovery 1.1) namespaces on purpose: the parser is
        // prefix- and namespace-agnostic, so both dialects must parse.
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://www.w3.org/2003/05/soap-envelope"
                   xmlns:wsa="http://www.w3.org/2005/08/addressing"
                   xmlns:d="http://docs.oasis-open.org/ws-dd/ns/discovery/2009/01"
                   xmlns:dn="http://www.onvif.org/ver10/network/wsdl">
  <SOAP-ENV:Header>
    <wsa:RelatesTo>{relates_to}</wsa:RelatesTo>
    <wsa:Action>http://docs.oasis-open.org/ws-dd/ns/discovery/2009/01/ProbeMatches</wsa:Action>
  </SOAP-ENV:Header>
  <SOAP-ENV:Body>
    <d:ProbeMatches>
      <d:ProbeMatch>
        <wsa:EndpointReference><wsa:Address>urn:uuid:0a1b2c3d-1111-2222-3333-444455556666</wsa:Address></wsa:EndpointReference>
        <d:Types>dn:NetworkVideoTransmitter</d:Types>
        <d:Scopes>onvif://www.onvif.org/type/video_encoder onvif://www.onvif.org/name/EC-2000</d:Scopes>
        <d:XAddrs>http://10.0.0.5/onvif/device_service http://[fe80::1]/onvif/device_service</d:XAddrs>
        <d:MetadataVersion>1</d:MetadataVersion>
      </d:ProbeMatch>
    </d:ProbeMatches>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#
        )
    }

    fn addr() -> SocketAddr {
        "10.0.0.5:3702".parse().unwrap()
    }

    #[test]
    fn probe_envelope_golden() {
        let env = probe_envelope("urn:uuid:test-id");
        assert!(env.contains(
            "<a:Action s:mustUnderstand=\"1\">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action>"
        ));
        assert!(env.contains("<a:MessageID>urn:uuid:test-id</a:MessageID>"));
        assert!(env.contains(
            "<a:To s:mustUnderstand=\"1\">urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>"
        ));
        assert!(env.contains("<d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe>"));
        // Well-formed by our own parser.
        parse_xml(env.as_bytes()).unwrap();
    }

    #[test]
    fn parses_probe_matches_fixture() {
        let fixture = probe_matches_fixture("urn:uuid:x");
        let devices = parse_probe_matches(fixture.as_bytes(), addr(), Some("urn:uuid:x")).unwrap();
        assert_eq!(devices.len(), 1);
        let device = &devices[0];
        assert_eq!(
            device.endpoint_reference.as_deref(),
            Some("urn:uuid:0a1b2c3d-1111-2222-3333-444455556666")
        );
        assert_eq!(device.xaddrs.len(), 2);
        assert_eq!(
            device.xaddrs[0].as_str(),
            "http://10.0.0.5/onvif/device_service"
        );
        assert_eq!(device.scopes.len(), 2);
        assert_eq!(device.types, vec!["dn:NetworkVideoTransmitter"]);
        assert_eq!(device.from, addr());
    }

    #[test]
    fn mismatched_relates_to_is_rejected() {
        let fixture = probe_matches_fixture("urn:uuid:someone-elses-probe");
        assert_matches!(
            parse_probe_matches(fixture.as_bytes(), addr(), Some("urn:uuid:mine")),
            Err(OnvifError::Parse(_))
        );
    }

    #[test]
    fn garbage_datagram_is_a_typed_error() {
        assert_matches!(
            parse_probe_matches(b"\x00\x01garbage", addr(), None),
            Err(OnvifError::Parse(_))
        );
    }

    #[test]
    fn empty_probe_matches_yields_no_devices() {
        let xml = b"<Envelope><Body><ProbeMatches/></Body></Envelope>";
        assert_eq!(parse_probe_matches(xml, addr(), None).unwrap(), vec![]);
    }

    /// Hermetic SOAP-over-UDP round trip against a local socket fixture: the
    /// fixture receives the probe, checks its shape, answers once with
    /// garbage (must be skipped) and once with a valid `ProbeMatches`
    /// echoing the probe's `MessageID` in `RelatesTo`.
    #[tokio::test]
    async fn probe_against_local_udp_fixture() {
        let fixture = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fixture_addr = fixture.local_addr().unwrap();

        let responder = tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            let (len, from) = fixture.recv_from(&mut buf).await.unwrap();
            let probe = String::from_utf8(buf[..len].to_vec()).unwrap();
            assert!(probe.contains("NetworkVideoTransmitter"));
            // Extract the MessageID to echo it back.
            let doc = parse_xml(probe.as_bytes()).unwrap();
            let message_id = doc.find("MessageID").unwrap().text().to_string();
            assert!(message_id.starts_with("urn:uuid:"));

            fixture.send_to(b"not xml at all", from).await.unwrap();
            let reply = probe_matches_fixture(&message_id);
            fixture.send_to(reply.as_bytes(), from).await.unwrap();
        });

        let devices = probe(fixture_addr, Duration::from_millis(500))
            .await
            .unwrap();
        responder.await.unwrap();

        assert_eq!(devices.len(), 1);
        assert_eq!(
            devices[0].xaddrs[0].as_str(),
            "http://10.0.0.5/onvif/device_service"
        );
        assert_eq!(devices[0].from.ip(), fixture_addr.ip());
    }

    /// A reply answering a different probe is ignored; duplicates of the
    /// same endpoint are folded.
    #[tokio::test]
    async fn probe_ignores_foreign_replies_and_folds_duplicates() {
        let fixture = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fixture_addr = fixture.local_addr().unwrap();

        let responder = tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            let (len, from) = fixture.recv_from(&mut buf).await.unwrap();
            let doc = parse_xml(&buf[..len]).unwrap();
            let message_id = doc.find("MessageID").unwrap().text().to_string();

            // Foreign reply: RelatesTo some other probe.
            let foreign = probe_matches_fixture("urn:uuid:not-this-probe");
            fixture.send_to(foreign.as_bytes(), from).await.unwrap();
            // Two identical valid replies: folded to one device.
            let reply = probe_matches_fixture(&message_id);
            fixture.send_to(reply.as_bytes(), from).await.unwrap();
            fixture.send_to(reply.as_bytes(), from).await.unwrap();
        });

        let devices = probe(fixture_addr, Duration::from_millis(500))
            .await
            .unwrap();
        responder.await.unwrap();
        assert_eq!(devices.len(), 1);
    }

    /// No replies at all: an empty list after the window, not an error.
    #[tokio::test]
    async fn silent_network_yields_empty_list() {
        let fixture = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fixture_addr = fixture.local_addr().unwrap();
        let devices = probe(fixture_addr, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(devices, vec![]);
    }
}
