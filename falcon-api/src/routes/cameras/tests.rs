use super::validate::{parse_transport, validate_camera_url};
use super::*;
use falcon_core::RtspTransport;

#[test]
fn camera_url_schemes_are_restricted() {
    assert!(validate_camera_url("rtsp://cam/stream").is_ok());
    assert!(validate_camera_url("synthetic://x/y").is_ok());
    assert!(matches!(
        validate_camera_url("http://cam/stream"),
        Err(ApiError::BadRequest(m)) if m == "camera.url scheme must be rtsp or synthetic"
    ));
    assert!(matches!(
        validate_camera_url("not a url"),
        Err(ApiError::BadRequest(m)) if m.starts_with("invalid camera url")
    ));
}

/// Credentials inside a URL would be stored in clear (adr/0046).
#[test]
fn a_url_carrying_credentials_is_refused() {
    for url in [
        "rtsp://admin:secret@cam/s",
        "rtsp://admin@cam/s",
        "rtsp://:pw@cam/s",
    ] {
        assert!(
            matches!(validate_camera_url(url), Err(ApiError::BadRequest(m)) if m.contains("credentials")),
            "{url}"
        );
    }
}

#[test]
fn transports_are_tcp_or_udp() {
    assert_eq!(parse_transport("tcp").unwrap(), RtspTransport::Tcp);
    assert_eq!(parse_transport("udp").unwrap(), RtspTransport::Udp);
    assert!(parse_transport("http").is_err());
}
