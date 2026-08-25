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
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use falcon_core::{Clock, HealthSignal};
use falcon_db::{
    AudioEventRow, AudioRepo, DetectionEventRow, DetectionRepo, FaceMatchRow, FaceRepo,
};
use metrics::{counter, gauge};
use parking_lot::Mutex;
use tracing::{debug, error, warn};

/// A row whose insert failed and is awaiting retry.
#[derive(Debug, Clone)]
pub enum DeferredWrite {
    Detection(DetectionEventRow),
    FaceMatch(FaceMatchRow),
    Audio(AudioEventRow),
}

impl DeferredWrite {
    fn kind(&self) -> &'static str {
        match self {
            Self::Detection(_) => "detection",
            Self::FaceMatch(_) => "face_match",
            Self::Audio(_) => "audio",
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
            Self::Audio(row) => format!(
                "audio event {} (camera {}, label {:?})",
                row.id, row.camera_id, row.label
            ),
        }
    }
}

/// The repository bundle one flush pass writes through. The CV scheduler's
/// queue holds detection/face rows; the audio analyzer's queue holds audio
/// rows ([cv/audio](../../docs/cv/audio.md) deferred-write posture). A write
/// whose kind has no matching repo in the bundle is treated as a retry
/// failure — never a silent drop.
enum FlushRepos<'a> {
    Cv {
        detections: &'a Arc<dyn DetectionRepo>,
        faces: &'a Arc<dyn FaceRepo>,
    },
    Audio(&'a Arc<dyn AudioRepo>),
}

/// A queued entry: the deferred write plus its enqueue time and a monotonic
/// identity tag. The tag lets the flush re-verify that the entry it just
/// wrote (outside the lock) is still at the front before popping — a
/// concurrent at-capacity enqueue may have overflowed it away mid-write, and
/// a purely positional `pop_front` would then discard a row that was never
/// retried.
struct QueuedWrite {
    seq: u64,
    enqueued_at: DateTime<Utc>,
    write: DeferredWrite,
}

/// Bounded FIFO of failed detection/face writes.
pub struct DeferredWriteQueue {
    capacity: usize,
    max_age: Duration,
    clock: Arc<dyn Clock>,
    /// The `cv:persistence` component's ONE shared signal
    /// (core/event-bus.md): both queues (CV rows and audio rows) hold the
    /// same instance, each degrading under its own [`Self::health_cause`],
    /// so one queue draining to empty never masks the other's drops.
    health: Arc<HealthSignal>,
    /// This queue's cause key on the shared signal — distinct per queue.
    health_cause: String,
    /// Source of [`QueuedWrite::seq`] tags.
    next_seq: AtomicU64,
    inner: Mutex<VecDeque<QueuedWrite>>,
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
    /// `health` is the `cv:persistence` component's shared signal;
    /// `health_cause` is this queue's own cause key on it — the CV and audio
    /// queues pass distinct causes so their episodes aggregate instead of
    /// masking each other (core/event-bus.md `HealthSignal`).
    #[must_use]
    pub fn new(
        capacity: usize,
        max_age: Duration,
        clock: Arc<dyn Clock>,
        health: Arc<HealthSignal>,
        health_cause: impl Into<String>,
    ) -> Self {
        Self {
            capacity: capacity.max(1),
            max_age,
            clock,
            health,
            health_cause: health_cause.into(),
            next_seq: AtomicU64::new(0),
            inner: Mutex::new(VecDeque::new()),
        }
    }

    /// Enqueue a failed write for retry. On overflow the **oldest** entry is
    /// dropped with a loud error and the `cv:persistence` component degrades
    /// — old data yields to new so the queue always holds the freshest rows.
    pub fn enqueue(&self, write: DeferredWrite) {
        let now = self.clock.now();
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let dropped = {
            let mut guard = self.inner.lock();
            let dropped = if guard.len() >= self.capacity {
                guard.pop_front()
            } else {
                None
            };
            guard.push_back(QueuedWrite {
                seq,
                enqueued_at: now,
                write,
            });
            gauge!("falcon_cv_deferred_depth").set(guard.len() as f64);
            dropped
        };
        if let Some(dropped) = dropped {
            self.drop_loudly(&dropped.write, dropped.enqueued_at, "overflow");
        }
    }

    /// Retry queued writes FIFO, stopping at the first failure (the flush
    /// interval provides the backoff). Entries older than `max_age` are
    /// dropped first. Draining to empty recovers `cv:persistence`.
    pub async fn flush(&self, detections: &Arc<dyn DetectionRepo>, faces: &Arc<dyn FaceRepo>) {
        self.flush_inner(FlushRepos::Cv { detections, faces }).await;
    }

    /// [`Self::flush`] for a queue holding audio-event rows — the audio
    /// analyzer's flush tick ([cv/audio](../../docs/cv/audio.md)). Shares the
    /// expiry / overflow / health machinery with the CV flush.
    pub async fn flush_audio(&self, audio: &Arc<dyn AudioRepo>) {
        self.flush_inner(FlushRepos::Audio(audio)).await;
    }

    async fn flush_inner(&self, repos: FlushRepos<'_>) {
        // Phase 1: expire. FIFO order means expired entries sit at the front.
        let now = self.clock.now();
        loop {
            let expired = {
                let mut guard = self.inner.lock();
                match guard.front() {
                    Some(entry) if age_of(entry.enqueued_at, now) > self.max_age => {
                        let entry = guard.pop_front();
                        gauge!("falcon_cv_deferred_depth").set(guard.len() as f64);
                        entry
                    }
                    _ => None,
                }
            };
            match expired {
                Some(entry) => self.drop_loudly(&entry.write, entry.enqueued_at, "expired"),
                None => break,
            }
        }

        // Phase 2: drain. Clone the front, write outside the lock, and pop
        // ONLY if the front is still the entry just written (`seq` match). A
        // concurrent at-capacity enqueue can overflow the in-flight entry
        // away mid-write; the row then both landed and was counted as a loud
        // overflow drop (an accepted false positive), and the new front is a
        // different, never-retried entry that a positional pop would have
        // silently discarded.
        let mut flushed = 0usize;
        loop {
            let Some((seq, write)) = self
                .inner
                .lock()
                .front()
                .map(|entry| (entry.seq, entry.write.clone()))
            else {
                break;
            };
            let result = match (&write, &repos) {
                (DeferredWrite::Detection(row), FlushRepos::Cv { detections, .. }) => {
                    detections.insert(row).await
                }
                (DeferredWrite::FaceMatch(row), FlushRepos::Cv { faces, .. }) => {
                    faces.record_match(row).await
                }
                (DeferredWrite::Audio(row), FlushRepos::Audio(audio)) => audio.insert(row).await,
                // A write whose kind the caller's repo bundle cannot serve
                // (a wiring bug — the two queues hold disjoint kinds): stop
                // this pass so it is retried, never silently discarded.
                (write, _) => {
                    warn!(
                        kind = write.kind(),
                        "deferred write kind does not match the flushing repo bundle; \
                         leaving it queued"
                    );
                    return;
                }
            };
            match result {
                Ok(()) => {
                    let mut guard = self.inner.lock();
                    if guard.front().is_some_and(|entry| entry.seq == seq) {
                        guard.pop_front();
                        gauge!("falcon_cv_deferred_depth").set(guard.len() as f64);
                    }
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
        // Queue is empty: THIS queue's episode (if any) is over. The shared
        // `cv:persistence` signal publishes Up only once the other queue's
        // cause has cleared too.
        self.health
            .recover_cause(&self.health_cause, "deferred write queue drained to empty");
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
        self.health.degrade_cause(
            &self.health_cause,
            format!(
                "deferred {} writes dropped ({reason}); database writes are failing",
                write.kind()
            ),
        );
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
    use falcon_core::{BroadcastEventBus, CameraId, EventBus, EventId, EventPayload};
    use falcon_core::{HealthStatus, SystemHealthEvent};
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
            Arc::new(HealthSignal::new("cv:persistence", bus)),
            "cv-writes",
        );
        (q, sub)
    }

    async fn health_statuses(sub: &mut falcon_core::EventStream) -> Vec<HealthStatus> {
        let mut statuses = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(20), sub.next()).await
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

    /// The flush writes the front entry outside the lock and then pops. A
    /// concurrent at-capacity `enqueue` can overflow that same front entry
    /// away mid-write, shifting a NEVER-retried row into the front position —
    /// a purely positional `pop_front` then discarded it, contradicting the
    /// "a concurrent enqueue never races the retry" comment. The flush must
    /// re-verify the front's identity before popping.
    #[tokio::test]
    async fn concurrent_overflow_during_flush_does_not_discard_unretried_rows() {
        let clock = ManualClock::new();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let q = Arc::new(DeferredWriteQueue::new(
            1,
            Duration::from_secs(300),
            clock,
            Arc::new(HealthSignal::new("cv:persistence", bus)),
            "cv-writes",
        ));

        let row_a = detection_row();
        let a_id = row_a.id;
        let row_c = detection_row();
        let c_id = row_c.id;
        q.enqueue(DeferredWrite::Detection(row_a));

        let inserted = Arc::new(Mutex::new(Vec::<EventId>::new()));
        let inserted_clone = inserted.clone();
        let q_clone = q.clone();
        let first_call = std::sync::atomic::AtomicBool::new(true);
        let mut detections = MockDetectionRepo::new();
        detections.expect_insert().returning(move |row| {
            inserted_clone.lock().push(row.id);
            if first_call.swap(false, std::sync::atomic::Ordering::SeqCst) {
                // While the flush writes row A outside the lock, an
                // at-capacity enqueue overflows A out (capacity 1) and lands
                // row C at the front.
                q_clone.enqueue(DeferredWrite::Detection(row_c.clone()));
            }
            Ok(())
        });
        let detections: Arc<dyn DetectionRepo> = Arc::new(detections);
        let faces: Arc<dyn FaceRepo> = Arc::new(MockFaceRepo::new());

        q.flush(&detections, &faces).await;
        // Backstop tick in case an implementation defers C to the next flush.
        q.flush(&detections, &faces).await;

        let inserted = inserted.lock().clone();
        assert!(inserted.contains(&a_id), "row A was retried");
        assert!(
            inserted.contains(&c_id),
            "row C was never retried and must not be discarded by a \
             positional pop racing the overflow"
        );
        assert_eq!(q.depth(), 0);
    }

    /// The systemic multi-instance defect this queue participated in: the CV
    /// and audio queues used to each hold a private `cv:persistence`
    /// `HealthSignal`, so the audio queue's routine drain-to-empty published
    /// `Up` while the CV queue still had dropped rows — and the CV queue's
    /// next drop was swallowed by its own already-degraded instance. With
    /// ONE shared signal and per-queue causes, the healthy queue's flush is
    /// silent and `Up` publishes only when the LAST degraded queue drains.
    #[tokio::test]
    async fn two_queues_share_one_persistence_signal() {
        let clock = ManualClock::new();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let health = Arc::new(HealthSignal::new("cv:persistence", bus));
        let cv_q = DeferredWriteQueue::new(
            1,
            Duration::from_secs(300),
            clock.clone(),
            health.clone(),
            "cv-writes",
        );
        let audio_q = DeferredWriteQueue::new(
            8,
            Duration::from_secs(300),
            clock,
            health.clone(),
            "audio-writes",
        );

        // CV queue overflows: one Degraded on the shared component.
        cv_q.enqueue(DeferredWrite::Detection(detection_row()));
        cv_q.enqueue(DeferredWrite::Detection(detection_row())); // drops oldest
        assert_eq!(
            health_statuses(&mut sub).await,
            vec![HealthStatus::Degraded]
        );

        // The (empty) audio queue's routine flush must NOT publish Up: the
        // CV queue's drop episode is still open.
        let audio_repo: Arc<dyn AudioRepo> = Arc::new(falcon_db::MockAudioRepo::new());
        audio_q.flush_audio(&audio_repo).await;
        assert!(
            health_statuses(&mut sub).await.is_empty(),
            "a healthy queue's flush must not mask the degraded queue"
        );
        assert!(health.is_degraded());

        // The CV queue drains: now (last cause cleared) exactly one Up.
        let mut detections = MockDetectionRepo::new();
        detections.expect_insert().returning(|_| Ok(()));
        let detections: Arc<dyn DetectionRepo> = Arc::new(detections);
        let faces: Arc<dyn FaceRepo> = Arc::new(MockFaceRepo::new());
        cv_q.flush(&detections, &faces).await;
        assert_eq!(health_statuses(&mut sub).await, vec![HealthStatus::Up]);
        assert!(!health.is_degraded());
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
