use super::*;

#[test]
fn embedding_round_trips() {
    let v: Vec<f32> = (0..512).map(|i| (i as f32) * 0.001).collect();
    let bytes = encode_embedding(&v);
    assert_eq!(bytes.len(), 2048);
    let back = decode_embedding(&bytes).unwrap();
    assert_eq!(back, v);
}

#[test]
fn embedding_rejects_odd_length() {
    assert!(decode_embedding(&[1, 2, 3]).is_err());
}

#[test]
fn role_and_transport_round_trip_and_order() {
    for r in [Role::Viewer, Role::Operator, Role::Admin] {
        assert_eq!(Role::parse(r.as_str()), Some(r));
    }
    assert!(Role::Viewer < Role::Operator && Role::Operator < Role::Admin);
    assert_eq!(Role::parse("root"), None);
    for t in [SessionTransport::Cookie, SessionTransport::Bearer] {
        assert_eq!(SessionTransport::parse(t.as_str()), Some(t));
    }
}

#[test]
fn camera_state_round_trip() {
    for s in [
        CameraState::Disabled,
        CameraState::Connecting,
        CameraState::Healthy,
        CameraState::Degraded,
        CameraState::Unhealthy,
    ] {
        assert_eq!(parse_camera_db_state(camera_state_as_db_str(s)), Some(s));
    }
}
