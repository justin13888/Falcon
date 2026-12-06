//! Whether a rule matches a review item (adr/0043), and what the
//! notification it raises says.

use falcon_core::{AlertRule, ArmingMode, ReviewItemRow};

/// Whether `rule` asks to hear about `item` while `mode` is in force: it is
/// enabled and armed for `mode`, and the item passes each of its filters.
/// An empty list filter passes everything; a non-empty one needs any of its
/// values. Off disarms every rule.
#[must_use]
pub fn matches(rule: &AlertRule, item: &ReviewItemRow, mode: ArmingMode) -> bool {
    fn any_of(wanted: &[String], have: &[String]) -> bool {
        wanted.is_empty() || wanted.iter().any(|w| have.contains(w))
    }
    rule.enabled
        && mode != ArmingMode::Off
        && rule.arming_modes.contains(&mode)
        && rule.severities.contains(&item.severity)
        && (rule.cameras.is_empty() || rule.cameras.contains(&item.camera_id))
        && any_of(&rule.labels, &item.labels)
        && any_of(&rule.zones, &item.zones)
}

/// The most characters a title or body holds, so a push message stays
/// well inside UnifiedPush's 4 KiB.
pub const MAX_TEXT_CHARS: usize = 200;

fn clip(text: String) -> String {
    if text.chars().count() <= MAX_TEXT_CHARS {
        text
    } else {
        let mut clipped: String = text.chars().take(MAX_TEXT_CHARS - 1).collect();
        clipped.push('…');
        clipped
    }
}

/// The title and body a notification about `item` from `rule` carries:
/// what was seen and where, then the rule and its zones.
#[must_use]
pub fn describe(rule: &AlertRule, item: &ReviewItemRow, camera: &str) -> (String, String) {
    let labels = item.labels.join(", ");
    let mut chars = labels.chars();
    let seen = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Activity".to_owned(),
    };
    let title = format!("{seen} at {camera}");
    let body = if item.zones.is_empty() {
        rule.name.clone()
    } else {
        format!("{} · in {}", rule.name, item.zones.join(", "))
    };
    (clip(title), clip(body))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{AlertRuleId, CameraId, ReviewItemId, ReviewSeverity, UserId};
    use jiff::Timestamp;
    use proptest::prelude::*;

    use super::*;

    pub(crate) fn item(camera: CameraId) -> ReviewItemRow {
        ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: camera,
            severity: ReviewSeverity::Alert,
            started_at: Timestamp::UNIX_EPOCH,
            ended_at: None,
            labels: vec!["car".into(), "person".into()],
            zones: vec!["driveway".into()],
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        }
    }

    fn open_rule() -> AlertRule {
        AlertRule {
            id: AlertRuleId::new(),
            user_id: UserId::new(),
            name: "everything".into(),
            enabled: true,
            cameras: Vec::new(),
            labels: Vec::new(),
            zones: Vec::new(),
            severities: vec![ReviewSeverity::Alert],
            arming_modes: vec![ArmingMode::Home, ArmingMode::Away],
            cooldown_seconds: 0,
            quiet_hours: None,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
        }
    }

    #[test]
    fn each_filter_narrows() {
        let camera = CameraId::new();
        let it = item(camera);
        let base = open_rule();
        assert!(matches(&base, &it, ArmingMode::Away));

        let cases: Vec<(AlertRule, bool)> = vec![
            (
                AlertRule {
                    enabled: false,
                    ..base.clone()
                },
                false,
            ),
            (
                AlertRule {
                    cameras: vec![CameraId::new()],
                    ..base.clone()
                },
                false,
            ),
            (
                AlertRule {
                    cameras: vec![camera],
                    ..base.clone()
                },
                true,
            ),
            (
                AlertRule {
                    labels: vec!["dog".into()],
                    ..base.clone()
                },
                false,
            ),
            (
                AlertRule {
                    labels: vec!["dog".into(), "person".into()],
                    ..base.clone()
                },
                true,
            ),
            (
                AlertRule {
                    zones: vec!["porch".into()],
                    ..base.clone()
                },
                false,
            ),
            (
                AlertRule {
                    zones: vec!["driveway".into()],
                    ..base.clone()
                },
                true,
            ),
            (
                AlertRule {
                    severities: vec![ReviewSeverity::Detection],
                    ..base.clone()
                },
                false,
            ),
            (
                AlertRule {
                    arming_modes: vec![ArmingMode::Home],
                    ..base.clone()
                },
                false,
            ),
        ];
        for (rule, want) in cases {
            assert_eq!(matches(&rule, &it, ArmingMode::Away), want, "{rule:?}");
        }
    }

    #[test]
    fn off_disarms_every_rule() {
        let mut rule = open_rule();
        rule.arming_modes.push(ArmingMode::Off);
        assert!(!matches(&rule, &item(CameraId::new()), ArmingMode::Off));
    }

    #[test]
    fn describe_names_what_where_and_why() {
        let rule = AlertRule {
            name: "Driveway".into(),
            ..open_rule()
        };
        let (title, body) = describe(&rule, &item(CameraId::new()), "Front");
        assert_eq!(title, "Car, person at Front");
        assert_eq!(body, "Driveway · in driveway");
        let bare = ReviewItemRow {
            labels: Vec::new(),
            zones: Vec::new(),
            ..item(CameraId::new())
        };
        assert_eq!(
            describe(&rule, &bare, "Front"),
            ("Activity at Front".into(), "Driveway".into())
        );
    }

    proptest! {
        /// Texts are clipped to the bound, whatever their characters.
        #[test]
        fn texts_stay_within_the_bound(name in "\\PC{0,400}", camera in "\\PC{0,400}") {
            let rule = AlertRule { name, ..open_rule() };
            let (title, body) = describe(&rule, &item(CameraId::new()), &camera);
            prop_assert!(title.chars().count() <= MAX_TEXT_CHARS);
            prop_assert!(body.chars().count() <= MAX_TEXT_CHARS);
        }

        /// Adding a value to a non-empty filter never unmatches an item.
        #[test]
        fn widening_a_label_filter_keeps_a_match(extra in "[a-z]{1,8}") {
            let rule = AlertRule { labels: vec!["person".into()], ..open_rule() };
            let it = item(CameraId::new());
            prop_assert!(matches(&rule, &it, ArmingMode::Home));
            let mut wider = rule.clone();
            wider.labels.push(extra);
            prop_assert!(matches(&wider, &it, ArmingMode::Home));
        }
    }
}
