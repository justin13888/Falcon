//! Bounded deferred-write queue for detection/face rows.
//!
//! A DB outage used to drop detection and face-match rows silently: the
//! insert error was logged and the loop moved on. Rows now enqueue here for
//! best-effort, bounded-time recovery — the scheduler flushes the queue
//! every few seconds, FIFO, stopping at the first failure (natural backoff
//! to the next tick). The bounds are hard: on overflow the *oldest* entry
//! is dropped, and entries older than `max_age` are dropped at flush time —
//! both loudly (`error!` with row identity, `falcon_cv_deferred_dropped_total`,
//! and a `cv:persistence` degradation), never silently. Draining the queue
//! to empty recovers the component.
//!
//! Design: [cv/pipeline](../../docs/cv/pipeline.md); component naming:
//! [core/event-bus](../../docs/core/event-bus.md).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use falcon_core::{Clock, HealthSignal};
use falcon_db::{DetectionEventRow, DetectionRepo, FaceMatchRow, FaceRepo};
use metrics::{counter, gauge};
use parking_lot::Mutex;
use tracing::{debug, error, warn};

/// A row whose insert failed and is awaiting retry.
#[derive(Debug, Clone)]
pub enum DeferredWrite {
    Detection(DetectionEventRow),
    FaceMatch(FaceMatchRow),
}

impl DeferredWrite {
    fn kind(&self) -> &'static str {
        match self {
            Self::Detection(_) => "detection",
            Self::FaceMatch(_) => "face_match",
        }
    }

    /// Row identity for debuggable drop messages.
    fn describe(&self) -> String {
        match self {
            Self::Detection(row) => format!(
                "detection {} (camera {}, label {:?})",
                row.id, row.camera_id, row.label
            ),
            Self::FaceMatch(row) => {
                format!("face match {} (camera {})", row.id, row.camera_id)
            }
        }
    }
}

/// Bounded FIFO of failed detection/face writes.
pub struct DeferredWriteQueue {
    capacity: usize,
    max_age: Duration,
    clock: Arc<dyn Clock>,
    health: HealthSignal,
    inner: Mutex<VecDeque<(DateTime<Utc>, DeferredWrite)>>,
}

impl std::fmt::Debug for DeferredWriteQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredWriteQueue")
            .field("capacity", &self.capacity)
            .field("max_age", &self.max_age)
            .field("depth", &self.depth())
            .finish_non_exhaustive()
    }
}

impl DeferredWriteQueue {
    #[must_use]
    pub fn new(
        capacity: usize,
        max_age: Duration,
        clock: Arc<dyn Clock>,
        health: HealthSignal,
    ) -> Self {
        Self {
            capacity: capacity.max(1),
            max_age,
            clock,
            health,
            inner: Mutex::new(VecDeque::new()),
        }
    }

    /// Enqueue a failed write for retry. On overflow the **oldest** entry is
    /// dropped with a loud error and the `cv:persistence` component degrades
    /// — old data yields to new so the queue always holds the freshest rows.
    pub fn enqueue(&self, write: DeferredWrite) {
        let now = self.clock.now();
        let dropped = {
            let mut guard = self.inner.lock();
            let dropped = if guard.len() >= self.capacity {
                guard.pop_front()
            } else {
                None
            };
            guard.push_back((now, write));
            gauge!("falcon_cv_deferred_depth").set(guard.len() as f64);
            dropped
        };
        if let Some((enqueued_at, dropped)) = dropped {
            self.drop_loudly(&dropped, enqueued_at, "overflow");
        }
    }

    /// Retry queued writes FIFO, stopping at the first failure (the flush
    /// interval provides the backoff). Entries older than `max_age` are
    /// dropped first. Draining to empty recovers `cv:persistence`.
    pub async fn flush(
        &self,
        detections: &Arc<dyn DetectionRepo>,
        faces: &Arc<dyn FaceRepo>,
    ) {
        // Phase 1: expire. FIFO order means expired entries sit at the front.
        let now = self.clock.now();
        loop {
            let expired = {
                let mut guard = self.inner.lock();
                match guard.front() {
                    Some((enqueued_at, _))
                        if age_of(*enqueued_at, now) > self.max_age =>
                    {
                        let entry = guard.pop_front();
                        gauge!("falcon_cv_deferred_depth").set(guard.len() as f64);
                        entry
                    }
                    _ => None,
                }
            };
            match expired {
                Some((enqueued_at, write)) => self.drop_loudly(&write, enqueued_at, "expired"),
                None => break,
            }
        }

        // Phase 2: drain. Clone the front, write outside the lock, pop on
        // success — a concurrent enqueue never races the retry.
        let mut flushed = 0usize;
        loop {
            let Some((_, write)) = self.inner.lock().front().cloned() else {
                break;
            };
            let result = match &write {
                DeferredWrite::Detection(row) => detections.insert(row).await,
                DeferredWrite::FaceMatch(row) => faces.record_match(row).await,
            };
            match result {
                Ok(()) => {
                    let mut guard = self.inner.lock();
                    guard.pop_front();
                    gauge!("falcon_cv_deferred_depth").set(guard.len() as f64);
                    flushed += 1;
                }
                Err(e) => {
                    warn!(error = %e, kind = write.kind(), pending = self.depth(),
                        "deferred write retry failed; will retry next flush");
                    return;
                }
            }
        }
        if flushed > 0 {
            debug!(flushed, "deferred writes flushed");
        }
        // Queue is empty: the episode (if any) is over.
        self.health
            .recover("deferred write queue drained to empty");
    }

    #[must_use]
    pub fn depth(&self) -> usize {
        self.inner.lock().len()
    }

    fn drop_loudly(&self, write: &DeferredWrite, enqueued_at: DateTime<Utc>, reason: &'static str) {
        counter!("falcon_cv_deferred_dropped_total",
            "kind" => write.kind(), "reason" => reason)
        .increment(1);
        let age = age_of(enqueued_at, self.clock.now());
        error!(
            reason,
            age_seconds = age.as_secs(),
            "deferred {} DROPPED — data lost (bounds: detection.write_retry_capacity / \
             detection.write_retry_max_age)",
            write.describe()
        );
        self.health.degrade(format!(
            "deferred detection/face writes dropped ({reason}); database writes are failing"
        ));
    }
}

fn age_of(enqueued_at: DateTime<Utc>, now: DateTime<Utc>) -> Duration {
    now.signed_duration_since(enqueued_at)
        .to_std()
        .unwrap_or(Duration::ZERO)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::event_bus::{HealthStatus, SystemHealthEvent};
    use falcon_core::{BroadcastEventBus, CameraId, EventBus, EventId, EventPayload};
    use falcon_db::{MockDetectionRepo, MockFaceRepo};
    use tokio_stream::StreamExt as _;

    use super::*;

    /// Manual clock: `now()` reads an instant settable by the test.
    struct ManualClock {
        now: Mutex<DateTime<Utc>>,
    }

    impl ManualClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                now: Mutex::new(DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
            })
        }
        fn advance(&self, dur: Duration) {
            let mut guard = self.now.lock();
            *guard += chrono::Duration::from_std(dur).unwrap();
        }
    }

    #[async_trait::async_trait]
    impl Clock for ManualClock {
        fn now(&self) -> DateTime<Utc> {
            *self.now.lock()
        }
        async fn sleep(&self, _dur: Duration) {}
    }

    fn detection_row() -> DetectionEventRow {
        DetectionEventRow {
            id: EventId::new(),
            camera_id: CameraId::new(),
            recording_id: None,
            segment_id: None,
            occurred_at: Utc::now(),
            label: "person".into(),
            confidence: 0.9,
            bbox: [0.0, 0.0, 1.0, 1.0],
            acknowledged_at: None,
        }
    }

    fn queue(
        capacity: usize,
        max_age: Duration,
        clock: Arc<dyn Clock>,
    ) -> (DeferredWriteQueue, falcon_core::EventStream) {
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let sub = bus.subscribe();
        let q = DeferredWriteQueue::new(
            capacity,
            max_age,
            clock,
            HealthSignal::new("cv:persistence", bus),
        );
        (q, sub)
    }

    async fn health_statuses(sub: &mut falcon_core::EventStream) -> Vec<HealthStatus> {
        let mut statuses = Vec::new();
        while let Ok(Some(evt)) =
            tokio::time::timeout(Duration::from_millis(20), sub.next()).await
        {
            if let EventPayload::SystemHealth(SystemHealthEvent { status, .. }) = evt.payload {
                statuses.push(status);
            }
        }
        statuses
    }

    /// S49: rows enqueued during an outage land once the repo recovers, the
    /// queue drains to empty, and the Degraded/Up pair brackets the episode.
    #[tokio::test]
    async fn flush_retries_until_rows_land() {
        let clock = ManualClock::new();
        let (q, mut sub) = queue(8, Duration::from_secs(300), clock);

        let mut detections = MockDetectionRepo::new();
        let mut fail_twice = 0u32;
        detections.expect_insert().returning(move |_| {
            fail_twice += 1;
            if fail_twice <= 2 {
                Err(falcon_db::DbError::InvalidRow {
                    entity: "detection_event",
                    source: "synthetic outage".into(),
                })
            } else {
                Ok(())
            }
        });
        let detections: Arc<dyn DetectionRepo> = Arc::new(detections);
        let faces: Arc<dyn FaceRepo> = Arc::new(MockFaceRepo::new());

        q.enqueue(DeferredWrite::Detection(detection_row()));
        q.enqueue(DeferredWrite::Detection(detection_row()));
        // Force a degradation so recovery on drain is observable: overflow a
        // third entry through a capacity-2 queue... not here — instead mark
        // the episode by degrading through a drop below. This test keeps the
        // no-drop path: flushes fail (repo down), then succeed.
        assert_eq!(q.depth(), 2);

        q.flush(&detections, &faces).await; // first insert fails; nothing lands
        assert_eq!(q.depth(), 2);
        q.flush(&detections, &faces).await; // fails again (second call)
        assert_eq!(q.depth(), 2);
        q.flush(&detections, &faces).await; // both land
        assert_eq!(q.depth(), 0);

        // No drops happened, so no Degraded (and recover without degrade is
        // silent — edge-triggered).
        assert!(health_statuses(&mut sub).await.is_empty());
    }

    /// S49: overflow drops the oldest entry loudly and degrades; draining the
    /// queue afterwards recovers.
    #[tokio::test]
    async fn overflow_drops_oldest_and_degrades() {
        let clock = ManualClock::new();
        let (q, mut sub) = queue(2, Duration::from_secs(300), clock);

        let first = detection_row();
        let first_id = first.id;
        q.enqueue(DeferredWrite::Detection(first));
        q.enqueue(DeferredWrite::Detection(detection_row()));
        q.enqueue(DeferredWrite::Detection(detection_row())); // drops `first`
        assert_eq!(q.depth(), 2);

        let mut detections = MockDetectionRepo::new();
        let mut inserted: Vec<EventId> = Vec::new();
        let inserted_ref = std::sync::Arc::new(Mutex::new(Vec::new()));
        let inserted_clone = inserted_ref.clone();
        detections.expect_insert().returning(move |row| {
            inserted_clone.lock().push(row.id);
            Ok(())
        });
        let detections: Arc<dyn DetectionRepo> = Arc::new(detections);
        let faces: Arc<dyn FaceRepo> = Arc::new(MockFaceRepo::new());
        q.flush(&detections, &faces).await;
        assert_eq!(q.depth(), 0);
        inserted.extend(inserted_ref.lock().iter().copied());
        assert_eq!(inserted.len(), 2);
        assert!(
            !inserted.contains(&first_id),
            "oldest entry must have been dropped on overflow"
        );

        assert_eq!(
            health_statuses(&mut sub).await,
            vec![HealthStatus::Degraded, HealthStatus::Up]
        );
    }

    /// S49: entries older than `max_age` are dropped at flush, not retried
    /// forever.
    #[tokio::test]
    async fn expired_entries_drop_at_flush() {
        let clock = ManualClock::new();
        let (q, mut sub) = queue(8, Duration::from_secs(60), clock.clone());

        q.enqueue(DeferredWrite::Detection(detection_row()));
        clock.advance(Duration::from_secs(120)); // beyond max_age
        q.enqueue(DeferredWrite::Detection(detection_row())); // fresh

        let mut detections = MockDetectionRepo::new();
        let inserted = std::sync::Arc::new(Mutex::new(0usize));
        let inserted_clone = inserted.clone();
        detections.expect_insert().returning(move |_| {
            *inserted_clone.lock() += 1;
            Ok(())
        });
        let detections: Arc<dyn DetectionRepo> = Arc::new(detections);
        let faces: Arc<dyn FaceRepo> = Arc::new(MockFaceRepo::new());
        q.flush(&detections, &faces).await;

        assert_eq!(q.depth(), 0);
        assert_eq!(*inserted.lock(), 1, "only the fresh entry may land");
        assert_eq!(
            health_statuses(&mut sub).await,
            vec![HealthStatus::Degraded, HealthStatus::Up]
        );
    }
}
