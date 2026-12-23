//! Watches the system for faults (adr/0072) and has the rule engine raise
//! them: cameras that stop delivering video or whose video is not stored,
//! stores that fail, footage evicted early, and off-site copies behind.
//!
//! A fault that lasts is one occurrence from beginning to end. It is put to
//! the rules again at every check while it lasts, so a rule hears of it
//! once it has lasted as long as the rule asks and the rule's cooldown is
//! over; each user hears of it once.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{
    AlertNotification, AlertRule, AlertRuleId, AlertTrigger, CameraDelivery, CameraId, CameraWatch,
    Clock, Event, EventPayload, EventStream, EvictionLimit, FootageEvictedEvent, HealthStatus,
    MIN_CAMERA_OFFLINE_SECONDS, MIN_REPLICATION_LAG_SECONDS, PortError, ReplicaBacklog,
    SystemHealthEvent, UserId,
};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio::sync::Mutex;
use tokio::time::MissedTickBehavior;
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::engine::AlertEngine;

/// How often the cameras and the open faults are checked.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// How long a camera delivers no video before it counts as silent at all:
/// the least `camera_offline_seconds` a rule may name.
pub const SILENT_AFTER: Duration = Duration::from_secs(MIN_CAMERA_OFFLINE_SECONDS as u64);
/// How long a camera that delivers video goes without any of it stored
/// before that is a recording gap. A segment is cut after 8 s at the
/// latest, and the health API calls a gap open after as long.
pub const GAP_AFTER: Duration = Duration::from_secs(30);
/// How often replication is checked: it reads a table that a long backfill
/// makes large.
pub const LAG_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// How far behind an off-site copy is before it lags at all: the least
/// `replication_lag_seconds` a rule may name.
pub const LAG_AFTER: Duration = Duration::from_secs(MIN_REPLICATION_LAG_SECONDS as u64);
/// How long a camera that is not running stays known. A settings change
/// stops every camera for a moment, and one offline before it that is
/// offline after it is one outage.
const FORGET_AFTER: SignedDuration = SignedDuration::from_mins(10);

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

/// A fault that has begun and not ended.
#[derive(Debug)]
struct Open {
    since: Timestamp,
    heard: Heard,
}

impl Open {
    fn since(since: Timestamp) -> Self {
        Self {
            since,
            heard: Heard::default(),
        }
    }

    fn fault(&self, kind: FaultKind, camera_id: Option<CameraId>, now: Timestamp) -> Fault {
        Fault {
            kind,
            camera_id,
            since: self.since,
            lasted: between(self.since, now),
        }
    }
}

/// From `start` to `end`, or nothing when the clock was set back.
fn between(start: Timestamp, end: Timestamp) -> Duration {
    Duration::try_from(end.duration_since(start)).unwrap_or_default()
}

/// `ago` before `now`.
fn before(now: Timestamp, ago: Duration) -> Timestamp {
    now.checked_sub(ago).unwrap_or(now)
}

#[derive(Debug)]
struct Camera {
    /// When it was last running.
    seen_at: Timestamp,
    /// When it was first seen to deliver since it was last silent or, if a
    /// check saw that, restarting.
    delivering_since: Option<Timestamp>,
    outage: Option<Open>,
    gap: Option<Open>,
}

#[derive(Debug, Default)]
struct State {
    cameras: HashMap<CameraId, Camera>,
    /// Degraded storage components, with what each says is wrong.
    stores: HashMap<String, (Open, String)>,
    evictions: HashMap<EvictionLimit, Open>,
    lags: HashMap<String, Open>,
    lag_checked_at: Option<Timestamp>,
}

/// Finds faults and puts them to the [`AlertEngine`].
///
/// What it knows is held in memory: after a restart a fault that still
/// lasts is a new occurrence.
pub struct FaultMonitor {
    engine: Arc<AlertEngine>,
    cameras: Arc<dyn CameraWatch>,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl std::fmt::Debug for FaultMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultMonitor").finish_non_exhaustive()
    }
}

impl FaultMonitor {
    #[must_use]
    pub fn new(
        engine: Arc<AlertEngine>,
        cameras: Arc<dyn CameraWatch>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            engine,
            cameras,
            clock,
            state: Mutex::default(),
        }
    }

    /// Check every [`CHECK_INTERVAL`], and at once what `events` report,
    /// until `cancel` fires or the bus closes.
    pub async fn run(self: Arc<Self>, mut events: EventStream, cancel: CancellationToken) {
        info!("fault monitor started");
        let mut ticks = tokio::time::interval(CHECK_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = ticks.tick() => {
                    self.check().await;
                }
                next = events.next() => match next {
                    Some(event) => {
                        self.observe(event).await;
                    }
                    None => break,
                },
            }
        }
        info!("fault monitor stopped");
    }

    /// Look at every camera and off-site copy, and put each fault that
    /// lasts to the rules. Returns the notifications raised. One that could
    /// not be evaluated is logged and tried again at the next check.
    pub async fn check(&self) -> Vec<AlertNotification> {
        let now = self.clock.now();
        let mut state = self.state.lock().await;
        let mut raised = Vec::new();
        for delivery in self.cameras.deliveries() {
            let camera = state
                .cameras
                .entry(delivery.camera_id)
                .or_insert_with(|| Camera {
                    seen_at: now,
                    delivering_since: None,
                    outage: None,
                    gap: None,
                });
            camera.seen_at = now;
            raised.extend(self.check_camera(camera, &delivery, now).await);
        }
        state
            .cameras
            .retain(|_, camera| now.duration_since(camera.seen_at) < FORGET_AFTER);
        for (component, (open, detail)) in &mut state.stores {
            raised.extend(self.store_failure(component, open, detail, now).await);
        }
        let due = state
            .lag_checked_at
            .is_none_or(|at| between(at, now) >= LAG_CHECK_INTERVAL || at > now);
        if due {
            state.lag_checked_at = Some(now);
            raised.extend(self.check_replicas(&mut state.lags, now).await);
        }
        raised
    }

    async fn check_camera(
        &self,
        camera: &mut Camera,
        delivery: &CameraDelivery,
        now: Timestamp,
    ) -> Vec<AlertNotification> {
        let id = Some(delivery.camera_id);
        let silent_for = delivery.last_frame_ago.unwrap_or(delivery.running_for);
        if silent_for >= SILENT_AFTER {
            camera.delivering_since = None;
            // What is not delivered cannot be stored: an outage, not a gap.
            camera.gap = None;
            let outage = camera
                .outage
                .get_or_insert_with(|| Open::since(before(now, silent_for)));
            let fault = outage.fault(FaultKind::CameraOffline, id, now);
            return self
                .put(&fault, &mut outage.heard)
                .await
                .unwrap_or_default();
        }
        if delivery.last_frame_ago.is_none() {
            // Just started: nothing is known of it yet, and what was known
            // of its last run says nothing of this one's footage.
            camera.delivering_since = None;
            camera.gap = None;
            return Vec::new();
        }

        let mut raised = Vec::new();
        if let Some(outage) = &camera.outage {
            let told = outage.heard.users.clone();
            let fault = outage.fault(FaultKind::CameraOnline { told }, id, now);
            // A failure leaves the outage open, so its end is tried again;
            // the store refuses whoever heard of it the first time.
            if let Some(end) = self.put(&fault, &mut Heard::default()).await {
                camera.outage = None;
                raised.extend(end);
            }
        }
        // Nothing can have been stored of the time it was silent, and a
        // camera that restarted since the last check, to deliver at once,
        // knows only of the footage stored since.
        let from =
            (*camera.delivering_since.get_or_insert(now)).max(before(now, delivery.running_for));
        let stored_until = delivery.last_footage_at.map_or(from, |at| at.max(from));
        if between(stored_until, now) < GAP_AFTER {
            camera.gap = None;
            return raised;
        }
        let gap = camera.gap.get_or_insert_with(|| Open::since(stored_until));
        let fault = gap.fault(FaultKind::RecordingGap, id, now);
        raised.extend(self.put(&fault, &mut gap.heard).await.unwrap_or_default());
        raised
    }

    async fn check_replicas(
        &self,
        lags: &mut HashMap<String, Open>,
        now: Timestamp,
    ) -> Vec<AlertNotification> {
        let backlogs = match self.engine.replica_backlogs().await {
            Ok(backlogs) => backlogs,
            Err(e) => {
                failed(&e, AlertTrigger::ReplicationLag);
                return Vec::new();
            }
        };
        let behind: Vec<ReplicaBacklog> = backlogs
            .into_iter()
            .filter(|b| between(b.oldest_queued_at, now) >= LAG_AFTER)
            .collect();
        lags.retain(|target, _| behind.iter().any(|b| &b.target == target));
        let mut raised = Vec::new();
        for ReplicaBacklog {
            target,
            oldest_queued_at,
        } in behind
        {
            let open = lags
                .entry(target.clone())
                .or_insert_with(|| Open::since(oldest_queued_at));
            let fault = Fault {
                // How far behind it is, not for how long it has been.
                lasted: between(oldest_queued_at, now),
                ..open.fault(FaultKind::ReplicationLag { target }, None, now)
            };
            raised.extend(self.put(&fault, &mut open.heard).await.unwrap_or_default());
        }
        raised
    }

    /// Take in what `event` says of a store. Returns the notifications
    /// raised.
    pub async fn observe(&self, event: Event) -> Vec<AlertNotification> {
        let Event { at, payload, .. } = event;
        match payload {
            EventPayload::SystemHealth(health) => self.store_health(health, at).await,
            EventPayload::FootageEvicted(evicted) => {
                let mut state = self.state.lock().await;
                let open = state
                    .evictions
                    .entry(evicted.limit)
                    .or_insert_with(|| Open::since(at));
                let camera = Some(evicted.camera_id);
                let fault = open.fault(FaultKind::FootageEvicted(evicted), camera, at);
                self.put(&fault, &mut open.heard).await.unwrap_or_default()
            }
            EventPayload::Lagged { lost } => {
                warn!(lost, "fault monitor lagged the bus; storage faults lost");
                counter!("falcon_alerts_lagged_events_total").increment(lost);
                // A recovery may be among them, and a fault taken to last
                // for ever would hide the next.
                let mut state = self.state.lock().await;
                state.stores.clear();
                state.evictions.clear();
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    async fn store_health(
        &self,
        health: SystemHealthEvent,
        at: Timestamp,
    ) -> Vec<AlertNotification> {
        let SystemHealthEvent {
            component,
            status,
            detail,
        } = health;
        let mut state = self.state.lock().await;
        // Eviction is told of by what it deletes; its health says when an
        // occurrence of it is over.
        let limit = match component.as_str() {
            "storage:disk" => Some(EvictionLimit::Disk),
            "storage:quota" => Some(EvictionLimit::StoreQuota),
            other if other.starts_with("storage:") => None,
            _ => return Vec::new(),
        };
        if let Some(limit) = limit {
            // Its health also degrades anew: a settings change replaces the
            // sweeper, and one replaced mid-spell never reports recovery.
            state.evictions.remove(&limit);
            return Vec::new();
        }
        if status == HealthStatus::Up {
            state.stores.remove(&component);
            return Vec::new();
        }
        let detail = detail.unwrap_or_else(|| format!("{component} is failing"));
        let (open, detail) = state
            .stores
            .entry(component.clone())
            .or_insert_with(|| (Open::since(at), detail));
        self.store_failure(&component, open, detail, at).await
    }

    async fn store_failure(
        &self,
        component: &str,
        open: &mut Open,
        detail: &str,
        now: Timestamp,
    ) -> Vec<AlertNotification> {
        let kind = FaultKind::StorageFailure {
            component: component.to_owned(),
            detail: detail.to_owned(),
        };
        let fault = open.fault(kind, None, now);
        self.put(&fault, &mut open.heard).await.unwrap_or_default()
    }

    /// Put `fault` to the rules. `None` when that failed.
    async fn put(&self, fault: &Fault, heard: &mut Heard) -> Option<Vec<AlertNotification>> {
        match self.engine.fault(fault, heard).await {
            Ok(raised) => Some(raised),
            Err(e) => {
                failed(&e, fault.kind.trigger());
                None
            }
        }
    }
}

fn failed(error: &PortError, trigger: AlertTrigger) {
    warn!(%error, trigger = trigger.as_str(), "fault alert evaluation failed; will retry");
    counter!("falcon_alerts_evaluation_failures_total").increment(1);
}

#[cfg(test)]
mod tests;
