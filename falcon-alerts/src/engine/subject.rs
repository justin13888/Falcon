//! What an alert is about, and why one was held back.

use std::collections::HashMap;

use falcon_core::{
    AlertAudience, AlertNotification, AlertNotificationId, AlertRule, AlertTrigger, CameraId,
    ReviewItemRow, UserId,
};
use jiff::Timestamp;

use crate::faults::Fault;
use crate::rules::{describe, describe_fault};

/// Why a matching rule raised nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Suppressed {
    /// The rule's user may not see the camera, or no longer exists.
    Audience,
    /// The rule notified of this trigger within its cooldown.
    Cooldown,
    /// The user was already notified about this item or fault.
    Duplicate,
}

/// What a rule matched.
#[derive(Debug, Clone, Copy)]
pub(super) enum Subject<'a> {
    Item(&'a ReviewItemRow),
    Fault(&'a Fault),
}

impl Subject<'_> {
    pub(super) fn trigger(self) -> AlertTrigger {
        match self {
            Self::Item(_) => AlertTrigger::ReviewItem,
            Self::Fault(fault) => fault.kind.trigger(),
        }
    }

    pub(super) fn camera(self) -> Option<CameraId> {
        match self {
            Self::Item(item) => Some(item.camera_id),
            Self::Fault(fault) => fault.camera_id,
        }
    }

    /// `rule`'s notification of it, raised at `now`; `camera` names its
    /// camera.
    pub(super) fn notification(
        self,
        rule: &AlertRule,
        camera: &str,
        now: Timestamp,
    ) -> AlertNotification {
        let ((title, body), item, fault_key) = match self {
            Self::Item(item) => (describe(rule, item, camera), Some(item), None),
            Self::Fault(fault) => (describe_fault(rule, fault, camera), None, Some(fault.key())),
        };
        AlertNotification {
            id: AlertNotificationId::new(),
            user_id: rule.user_id,
            rule_id: Some(rule.id),
            trigger: Some(self.trigger()),
            camera_id: self.camera(),
            review_item_id: item.map(|i| i.id),
            fault_key,
            title,
            body,
            labels: item.map(|i| i.labels.clone()).unwrap_or_default(),
            zones: item.map(|i| i.zones.clone()).unwrap_or_default(),
            quiet: rule.quiet_hours.is_some_and(|q| q.contains(now)),
            test: false,
            created_at: now,
        }
    }
}

/// What is read once for all the rules a subject is put to.
pub(super) struct Evaluation<'a> {
    pub(super) subject: Subject<'a>,
    pub(super) now: Timestamp,
    pub(super) audiences: HashMap<UserId, Option<AlertAudience>>,
    pub(super) camera_name: Option<String>,
}

impl<'a> Evaluation<'a> {
    pub(super) fn of(subject: Subject<'a>, now: Timestamp) -> Self {
        Self {
            subject,
            now,
            audiences: HashMap::new(),
            camera_name: None,
        }
    }
}

impl Suppressed {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Audience => "audience",
            Self::Cooldown => "cooldown",
            Self::Duplicate => "duplicate",
        }
    }
}
