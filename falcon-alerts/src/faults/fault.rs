//! A fault, its key, and which rules it counts for.

use std::collections::HashSet;
use std::time::Duration;

use falcon_core::{AlertRule, AlertRuleId, AlertTrigger, CameraId, FootageEvictedEvent, UserId};
use jiff::Timestamp;

/// One occurrence of a fault, as it stands now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Fault {
    pub(crate) kind: FaultKind,
    /// The camera it concerns; `None` when it is a store's.
    pub(crate) camera_id: Option<CameraId>,
    /// When it began, which tells this occurrence from the next.
    pub(crate) since: Timestamp,
    pub(crate) lasted: Duration,
}

/// What went wrong, with what a notification says of it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FaultKind {
    CameraOffline,
    /// The end of an outage, and the users who heard of the outage.
    CameraOnline {
        told: HashSet<UserId>,
    },
    RecordingGap,
    StorageFailure {
        component: String,
        detail: String,
    },
    FootageEvicted(FootageEvictedEvent),
    ReplicationLag {
        target: String,
    },
}

impl FaultKind {
    pub(crate) fn trigger(&self) -> AlertTrigger {
        match self {
            Self::CameraOffline => AlertTrigger::CameraOffline,
            Self::CameraOnline { .. } => AlertTrigger::CameraOnline,
            Self::RecordingGap => AlertTrigger::RecordingGap,
            Self::StorageFailure { .. } => AlertTrigger::StorageFailure,
            Self::FootageEvicted(_) => AlertTrigger::FootageEvicted,
            Self::ReplicationLag { .. } => AlertTrigger::ReplicationLag,
        }
    }
}

impl Fault {
    /// Names this occurrence, for the store's dedup. Eviction is one
    /// occurrence whichever cameras it takes from.
    pub(crate) fn key(&self) -> String {
        let subject = match &self.kind {
            FaultKind::CameraOffline | FaultKind::CameraOnline { .. } | FaultKind::RecordingGap => {
                self.camera_id.map(|c| c.to_string()).unwrap_or_default()
            }
            FaultKind::StorageFailure { component, .. } => component.clone(),
            FaultKind::FootageEvicted(evicted) => evicted.limit.as_str().to_owned(),
            FaultKind::ReplicationLag { target } => target.clone(),
        };
        format!("{}:{subject}:{}", self.kind.trigger().as_str(), self.since)
    }

    /// Whether `user` heard of what this fault is the end of. They hear of
    /// the end too, whatever the rule's cooldown, so that the last word on
    /// a camera is never that it is offline when it is not.
    pub(crate) fn owed(&self, user: UserId) -> bool {
        matches!(&self.kind, FaultKind::CameraOnline { told } if told.contains(&user))
    }

    /// Whether it is worth telling under `rule` to a user it is not owed
    /// to: it has lasted as long as the rule asks. A rule for both ends of
    /// an outage that said nothing of its start says nothing of its end.
    pub(crate) fn counts_for(&self, rule: &AlertRule) -> bool {
        let least = match self.kind {
            FaultKind::CameraOnline { .. }
                if rule.triggers.contains(&AlertTrigger::CameraOffline) =>
            {
                return false;
            }
            FaultKind::CameraOffline | FaultKind::CameraOnline { .. } => {
                rule.camera_offline_seconds
            }
            FaultKind::ReplicationLag { .. } => rule.replication_lag_seconds,
            FaultKind::RecordingGap
            | FaultKind::StorageFailure { .. }
            | FaultKind::FootageEvicted(_) => 0,
        };
        self.lasted >= Duration::from_secs(u64::from(least))
    }
}

/// Who an occurrence of a fault has been put to.
#[derive(Debug, Default)]
pub(crate) struct Heard {
    /// The users who were notified.
    pub(crate) users: HashSet<UserId>,
    /// The rules whose silence was counted, so a fault that is checked
    /// again counts once.
    pub(crate) silent: HashSet<AlertRuleId>,
}
