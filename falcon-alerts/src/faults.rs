//! Watches the system for faults (adr/0072) and has the rule engine raise
//! them: cameras that stop delivering video or whose video is not stored,
//! stores that fail, footage evicted early, and off-site copies behind.
//!
//! A fault that lasts is one occurrence from beginning to end. It is put to
//! the rules again at every check while it lasts, so a rule hears of it
//! once it has lasted as long as the rule asks and the rule's cooldown is
//! over; each user hears of it once.

mod fault;
mod stores;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{
    AlertNotification, AlertTrigger, CameraDelivery, CameraId, CameraWatch, Clock, Event,
    EventPayload, EventStream, EvictionLimit, MIN_CAMERA_OFFLINE_SECONDS,
    MIN_REPLICATION_LAG_SECONDS, PortError,
};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio::sync::Mutex;
use tokio::time::MissedTickBehavior;
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::engine::AlertEngine;

pub(crate) use fault::{Fault, FaultKind, Heard};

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
        let since = camera.delivering_since.get_or_insert(now);
        // The clock was set back: counted from now, not from what is yet to
        // come.
        *since = (*since).min(now);
        let not_stored_for = between(*since, now)
            .min(delivery.running_for)
            .min(delivery.last_footage_ago.unwrap_or(Duration::MAX));
        if not_stored_for < GAP_AFTER {
            camera.gap = None;
            return raised;
        }
        let gap = camera
            .gap
            .get_or_insert_with(|| Open::since(before(now, not_stored_for)));
        let fault = gap.fault(FaultKind::RecordingGap, id, now);
        raised.extend(self.put(&fault, &mut gap.heard).await.unwrap_or_default());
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
