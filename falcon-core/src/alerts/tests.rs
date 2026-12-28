use super::*;

#[test]
fn names_round_trip() {
    for mode in [ArmingMode::Home, ArmingMode::Away, ArmingMode::Off] {
        assert_eq!(ArmingMode::parse(mode.as_str()), Some(mode));
    }
    for kind in [
        AlertChannelKind::Webhook,
        AlertChannelKind::UnifiedPush,
        AlertChannelKind::WebPush,
    ] {
        assert_eq!(AlertChannelKind::parse(kind.as_str()), Some(kind));
    }
    for state in [
        DeliveryState::Pending,
        DeliveryState::Delivered,
        DeliveryState::Failed,
    ] {
        assert_eq!(DeliveryState::parse(state.as_str()), Some(state));
    }
    for trigger in AlertTrigger::ALL {
        assert_eq!(AlertTrigger::parse(trigger.as_str()), Some(trigger));
        // Rules store their triggers as JSON, notifications by name.
        assert_eq!(
            serde_json::to_value(trigger).unwrap(),
            serde_json::json!(trigger.as_str())
        );
    }
    assert_eq!(ArmingMode::parse("armed"), None);
}

#[test]
fn weekday_counts_from_a_thursday_epoch() {
    assert_eq!(Weekday::from_days_since_epoch(0), Weekday::Thursday);
    assert_eq!(Weekday::from_days_since_epoch(4), Weekday::Monday);
    assert_eq!(Weekday::from_days_since_epoch(-1), Weekday::Wednesday);
    assert_eq!(Weekday::from_days_since_epoch(-4), Weekday::Sunday);
}

#[test]
fn audience_allows_its_cameras() {
    let (a, b) = (CameraId::new(), CameraId::new());
    let only = AlertAudience::Only([a].into_iter().collect());
    assert!(only.allows(a) && !only.allows(b));
    assert!(AlertAudience::All.allows(b));
}

#[test]
fn push_keys_survive_storage_and_are_not_printed() {
    let keys = PushKeys {
        p256dh: "BCVx-_".into(),
        auth: "BTBZ".into(),
    };
    assert_eq!(PushKeys::from_secret(&keys.to_secret()), Some(keys.clone()));
    assert_eq!(PushKeys::from_secret("topsecret"), None);
    assert!(!format!("{keys:?}").contains("BTBZ"));
}
