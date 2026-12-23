//! Whether a rule matches a review item or a fault (adr/0071), and what the
//! notification it raises says.

use std::time::Duration;

use falcon_core::{
    AlertRule, AlertTrigger, ArmingMode, CameraGroupId, CameraId, EvictionLimit, ReviewItemRow,
};

use crate::faults::{Fault, FaultKind};

/// Whether `rule` is armed for `mode`. Off arms none.
fn armed(rule: &AlertRule, mode: ArmingMode) -> bool {
    mode != ArmingMode::Off && rule.arming_modes.contains(&mode)
}

/// Whether `rule` is about `camera`, which belongs now to `groups`.
fn about(rule: &AlertRule, camera: CameraId, groups: &[CameraGroupId]) -> bool {
    (rule.cameras.is_empty() && rule.camera_groups.is_empty())
        || rule.cameras.contains(&camera)
        || rule.camera_groups.iter().any(|g| groups.contains(g))
}

/// Whether `rule` asks to hear about `item` while `mode` is in force: it is
/// enabled, answers to review items and is armed for `mode`, and the item
/// passes each of its filters. An empty list filter passes everything; a
/// non-empty one needs any of its values. Off disarms every rule.
///
/// The rule's cameras and camera groups are one filter: the item passes
/// when its camera is named, or is in one of `groups` (the groups the
/// item's camera belongs to now) that the rule names (adr/0049).
#[must_use]
pub fn matches(
    rule: &AlertRule,
    item: &ReviewItemRow,
    groups: &[CameraGroupId],
    mode: ArmingMode,
) -> bool {
    fn any_of(wanted: &[String], have: &[String]) -> bool {
        wanted.is_empty() || wanted.iter().any(|w| have.contains(w))
    }
    rule.enabled
        && rule.triggers.contains(&AlertTrigger::ReviewItem)
        && armed(rule, mode)
        && rule.severities.contains(&item.severity)
        && about(rule, item.camera_id, groups)
        && any_of(&rule.labels, &item.labels)
        && any_of(&rule.zones, &item.zones)
}

/// Whether `rule` asks to hear about `fault` while `mode` is in force. The
/// mode counts only for a rule whose faults follow arming, and its cameras
/// only for a fault of one camera: a store is every camera's.
///
/// How long the fault must have lasted is the engine's to judge.
pub(crate) fn matches_fault(
    rule: &AlertRule,
    fault: &Fault,
    groups: &[CameraGroupId],
    mode: ArmingMode,
) -> bool {
    rule.enabled
        && rule.triggers.contains(&fault.kind.trigger())
        && (!rule.faults_follow_arming || armed(rule, mode))
        && fault
            .camera_id
            .is_none_or(|camera| about(rule, camera, groups))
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

/// The title and body a notification about `fault` from `rule` carries:
/// what is wrong and where, then the rule and what is known of it.
/// `camera` names the fault's camera, when it has one.
pub(crate) fn describe_fault(rule: &AlertRule, fault: &Fault, camera: &str) -> (String, String) {
    let lasted = span(fault.lasted);
    let (title, detail) = match &fault.kind {
        FaultKind::CameraOffline => (
            format!("{camera} is offline"),
            format!("no video for {lasted}"),
        ),
        FaultKind::CameraOnline { .. } => (
            format!("{camera} is back online"),
            format!("it sent no video for {lasted}"),
        ),
        FaultKind::RecordingGap => (
            format!("{camera} is not being recorded"),
            format!("it sends video, but none was stored for {lasted}"),
        ),
        FaultKind::StorageFailure { detail, .. } => ("Storage problem".to_owned(), detail.clone()),
        FaultKind::FootageEvicted(evicted) => {
            let short = match evicted.limit {
                EvictionLimit::Disk => "the disk is short of room",
                EvictionLimit::StoreQuota => "the storage quota is used up",
            };
            let events = if evicted.event_chunks > 0 {
                ", events included"
            } else {
                ""
            };
            (
                format!("Footage from {camera} deleted early"),
                format!(
                    "{short}: {:.0} to {:.0} is gone{events}",
                    evicted.started_at, evicted.ended_at
                ),
            )
        }
        FaultKind::ReplicationLag { target } => (
            "Off-site copy is behind".to_owned(),
            format!("{target} is {lasted} behind"),
        ),
    };
    (clip(title), clip(format!("{} · {detail}", rule.name)))
}

/// `duration` in its largest whole unit, and in seconds up to two minutes.
fn span(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0..120 => format!("{seconds} s"),
        120..7_200 => format!("{} min", seconds / 60),
        7_200..172_800 => format!("{} h", seconds / 3_600),
        _ => format!("{} days", seconds / 86_400),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{AlertRuleId, CameraGroupId, CameraId, ReviewItemId, ReviewSeverity, UserId};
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
            label_scores: std::collections::BTreeMap::new(),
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
            triggers: vec![AlertTrigger::ReviewItem],
            cameras: Vec::new(),
            camera_groups: Vec::new(),
            labels: Vec::new(),
            zones: Vec::new(),
            severities: vec![ReviewSeverity::Alert],
            arming_modes: vec![ArmingMode::Home, ArmingMode::Away],
            faults_follow_arming: false,
            camera_offline_seconds: 30,
            replication_lag_seconds: 3_600,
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
        assert!(matches(&base, &it, &[], ArmingMode::Away));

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
            assert_eq!(matches(&rule, &it, &[], ArmingMode::Away), want, "{rule:?}");
        }
    }

    #[test]
    fn camera_groups_scope_with_cameras() {
        let camera = CameraId::new();
        let it = item(camera);
        let (outside, garage) = (CameraGroupId::new(), CameraGroupId::new());
        let by_group = AlertRule {
            camera_groups: vec![outside],
            ..open_rule()
        };
        assert!(matches(
            &by_group,
            &it,
            &[garage, outside],
            ArmingMode::Away
        ));
        assert!(!matches(&by_group, &it, &[garage], ArmingMode::Away));
        // A group deleted since, or with the camera removed, matches
        // nothing: the rule never widens to every camera.
        assert!(!matches(&by_group, &it, &[], ArmingMode::Away));
        // A named camera passes whatever its groups.
        let either = AlertRule {
            cameras: vec![camera],
            ..by_group.clone()
        };
        assert!(matches(&either, &it, &[], ArmingMode::Away));
        let other = AlertRule {
            cameras: vec![CameraId::new()],
            ..by_group
        };
        assert!(!matches(&other, &it, &[garage], ArmingMode::Away));
    }

    #[test]
    fn off_disarms_every_rule() {
        let mut rule = open_rule();
        rule.arming_modes.push(ArmingMode::Off);
        assert!(!matches(
            &rule,
            &item(CameraId::new()),
            &[],
            ArmingMode::Off
        ));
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
            prop_assert!(matches(&rule, &it, &[], ArmingMode::Home));
            let mut wider = rule.clone();
            wider.labels.push(extra);
            prop_assert!(matches(&wider, &it, &[], ArmingMode::Home));
        }

        /// A rule scoped only to groups matches exactly the items whose
        /// camera belongs now to one of them.
        #[test]
        fn a_group_scope_matches_exactly_current_members(
            named in proptest::collection::vec(0..6usize, 1..4),
            member_of in proptest::collection::vec(0..6usize, 0..4),
        ) {
            let ids: Vec<CameraGroupId> = (0..6).map(|_| CameraGroupId::new()).collect();
            let pick = |v: &[usize]| v.iter().filter_map(|&i| ids.get(i).copied()).collect::<Vec<_>>();
            let rule = AlertRule { camera_groups: pick(&named), ..open_rule() };
            let groups = pick(&member_of);
            let want = named.iter().any(|n| member_of.contains(n));
            prop_assert_eq!(
                matches(&rule, &item(CameraId::new()), &groups, ArmingMode::Home),
                want
            );
        }
    }
}
