//! Unit tests for the pure halves of `falcon discover`: target parsing,
//! label derivation, credential redaction, and the two output renderers.
//! The probe itself is exercised by `falcon-ingest`'s discovery tests
//! against a local UDP fixture.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::net::SocketAddr;

use falcon_ingest::DiscoveredDevice;
use url::Url;

use super::*;

fn device(from: &str, xaddr: &str) -> DiscoveredDevice {
    DiscoveredDevice {
        endpoint_reference: Some("urn:uuid:1".to_owned()),
        xaddrs: vec![Url::parse(xaddr).unwrap()],
        scopes: vec!["onvif://www.onvif.org/Profile/Streaming".to_owned()],
        types: vec!["dn:NetworkVideoTransmitter".to_owned()],
        from: from.parse::<SocketAddr>().unwrap(),
    }
}

fn resolved(stream: Option<&str>, mfr: Option<&str>, model: Option<&str>) -> Resolved {
    Resolved {
        device: device("192.0.2.10:3702", "http://192.0.2.10/onvif/device_service"),
        manufacturer: mfr.map(str::to_owned),
        model: model.map(str::to_owned),
        stream_uri: stream.map(|s| Url::parse(s).unwrap()),
        error: None,
    }
}

#[test]
fn a_bare_host_takes_the_ws_discovery_port() {
    assert_eq!(
        parse_target("192.0.2.10").unwrap(),
        "192.0.2.10:3702".parse::<SocketAddr>().unwrap()
    );
}

#[test]
fn an_explicit_port_is_honoured() {
    assert_eq!(
        parse_target("192.0.2.10:5000").unwrap(),
        "192.0.2.10:5000".parse::<SocketAddr>().unwrap()
    );
}

#[test]
fn a_nonsense_target_is_a_usage_error() {
    assert!(parse_target("not a host").is_err());
}

/// Some cameras answer GetStreamUri with `user:pass@` inline. Printing that
/// would put a password in terminal scrollback and, under --toml, in a
/// config file -- which configuration.md D5 keeps credentials out of.
#[test]
fn inline_credentials_are_stripped_from_a_stream_uri() {
    let uri = Url::parse("rtsp://admin:hunter2@192.0.2.10:554/Streaming/Channels/101").unwrap();
    let printed = redact_credentials(&uri);
    assert!(!printed.contains("hunter2"), "{printed}");
    assert!(!printed.contains("admin"), "{printed}");
    assert!(printed.contains("192.0.2.10:554"), "{printed}");
}

#[test]
fn a_uri_without_credentials_is_unchanged() {
    let uri = Url::parse("rtsp://192.0.2.10:554/stream").unwrap();
    assert_eq!(redact_credentials(&uri), uri.to_string());
}

#[test]
fn labels_are_slugged_from_manufacturer_and_model() {
    let r = resolved(None, Some("ACME Optics"), Some("Cam/2000 Pro"));
    assert_eq!(label_for(&r, 0), "acme-optics-cam-2000-pro");
}

#[test]
fn labels_fall_back_to_the_address_without_an_identity() {
    let r = resolved(None, None, None);
    assert_eq!(label_for(&r, 0), "192-0-2-10");
}

/// A label must always be a usable TOML key, even for an identity that
/// slugs down to nothing.
#[test]
fn an_unsluggable_identity_still_yields_a_key() {
    let r = resolved(None, Some("///"), Some("---"));
    assert_eq!(label_for(&r, 4), "camera-5");
}

#[test]
fn toml_output_is_a_pasteable_camera_block() {
    let devices = vec![resolved(
        Some("rtsp://192.0.2.10:554/stream1"),
        Some("ACME"),
        Some("C1"),
    )];
    let mut out = Vec::new();
    write_toml(&mut out, &devices).unwrap();
    let text = String::from_utf8(out).unwrap();

    assert!(text.contains("[cameras.acme-c1]"), "{text}");
    assert!(
        text.contains(r#"url = "rtsp://192.0.2.10:554/stream1""#),
        "{text}"
    );
    assert!(text.contains("onvif_url = "), "{text}");
    // Credentials are configured out-of-band; a block must never carry them.
    assert!(!text.contains("password"), "{text}");
}

/// A device that could not be resolved is reported, not emitted as a
/// half-written block: a config file is either pasteable or it is not.
#[test]
fn toml_output_skips_devices_with_no_stream_uri() {
    let devices = vec![resolved(None, Some("ACME"), Some("C1"))];
    let mut out = Vec::new();
    write_toml(&mut out, &devices).unwrap();
    assert!(String::from_utf8(out).unwrap().trim().is_empty());
}

#[test]
fn toml_escapes_quotes_in_a_device_name() {
    let devices = vec![resolved(
        Some("rtsp://192.0.2.10/s"),
        Some(r#"AC"ME"#),
        Some("C1"),
    )];
    let mut out = Vec::new();
    write_toml(&mut out, &devices).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains(r#"name = "AC\"ME C1""#), "{text}");
}

#[test]
fn the_listing_names_a_device_that_needs_credentials() {
    let devices = vec![resolved(None, None, None)];
    let mut out = Vec::new();
    write_listing(&mut out, &devices).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("needs credentials"), "{text}");
    assert!(text.contains("192.0.2.10"), "{text}");
}

/// An unreachable or refusing device is usually the one being looked for,
/// so the listing must show it and say why enrichment stopped.
#[test]
fn the_listing_reports_why_enrichment_failed() {
    let mut r = resolved(None, None, None);
    r.error = Some("GetDeviceInformation failed: 401 Unauthorized".to_owned());
    let mut out = Vec::new();
    write_listing(&mut out, &[r]).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("401 Unauthorized"), "{text}");
}

#[test]
fn the_listing_prints_a_resolved_stream_uri() {
    let devices = vec![resolved(
        Some("rtsp://192.0.2.10:554/stream1"),
        Some("ACME"),
        Some("C1"),
    )];
    let mut out = Vec::new();
    write_listing(&mut out, &devices).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("ACME C1"), "{text}");
    assert!(text.contains("rtsp://192.0.2.10:554/stream1"), "{text}");
}
