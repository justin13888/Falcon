//! Publishing review items on the bus (adr/0038, adr/0071): a
//! [`ReviewSink`] that writes through another and then publishes what it
//! wrote, so the rule engine and the event stream see every item analysis
//! records, and none it failed to.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::{
    CameraId, Event, EventBus, EventPayload, PortError, ReviewItemId, ReviewItemRow, ReviewSink,
};

/// Writes review items through `inner`, publishing each one written.
pub struct PublishingReviewSink {
    inner: Arc<dyn ReviewSink>,
    bus: Arc<dyn EventBus>,
}

impl std::fmt::Debug for PublishingReviewSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishingReviewSink")
            .finish_non_exhaustive()
    }
}

impl PublishingReviewSink {
    #[must_use]
    pub fn new(inner: Arc<dyn ReviewSink>, bus: Arc<dyn EventBus>) -> Self {
        Self { inner, bus }
    }
}

#[async_trait]
impl ReviewSink for PublishingReviewSink {
    async fn upsert_review_item(&self, row: &ReviewItemRow) -> Result<(), PortError> {
        self.inner.upsert_review_item(row).await?;
        self.bus
            .publish(Event::new(EventPayload::ReviewItem(row.clone())));
        Ok(())
    }

    /// Closing leftovers changes only their end, which no rule reads, so it
    /// publishes nothing.
    async fn close_open_review_items(
        &self,
        camera_id: Option<CameraId>,
        keep: Option<ReviewItemId>,
    ) -> Result<u64, PortError> {
        self.inner.close_open_review_items(camera_id, keep).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use fake::Recorded;
    use falcon_core::{BroadcastEventBus, ReviewSeverity};
    use jiff::Timestamp;
    use tokio_stream::StreamExt as _;

    use super::*;

    /// A sink that records what it was given, failing when told to.
    mod fake {
        use std::sync::Mutex;

        use super::*;

        #[derive(Default)]
        pub(super) struct Recorded {
            pub(super) fail: bool,
            pub(super) rows: Mutex<Vec<ReviewItemRow>>,
        }

        #[async_trait]
        impl ReviewSink for Recorded {
            async fn upsert_review_item(&self, row: &ReviewItemRow) -> Result<(), PortError> {
                if self.fail {
                    return Err(PortError::new(std::io::Error::other("down")));
                }
                self.rows.lock().unwrap().push(row.clone());
                Ok(())
            }

            async fn close_open_review_items(
                &self,
                _: Option<CameraId>,
                _: Option<ReviewItemId>,
            ) -> Result<u64, PortError> {
                Ok(3)
            }
        }
    }

    fn row() -> ReviewItemRow {
        ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: CameraId::new(),
            severity: ReviewSeverity::Alert,
            started_at: Timestamp::UNIX_EPOCH,
            ended_at: None,
            labels: vec!["person".into()],
            label_scores: std::collections::BTreeMap::new(),
            zones: Vec::new(),
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        }
    }

    /// A written item is published whole; one whose write failed is not.
    #[tokio::test]
    async fn publishes_what_it_wrote_and_nothing_else() {
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(8));
        let mut events = bus.subscribe();
        let ok = Arc::new(Recorded::default());
        let sink = PublishingReviewSink::new(ok.clone(), bus.clone());
        let written = row();
        sink.upsert_review_item(&written).await.unwrap();
        assert_eq!(ok.rows.lock().unwrap().clone(), vec![written.clone()]);

        let failing = PublishingReviewSink::new(
            Arc::new(Recorded {
                fail: true,
                ..Recorded::default()
            }),
            bus.clone(),
        );
        assert!(failing.upsert_review_item(&row()).await.is_err());
        assert_eq!(sink.close_open_review_items(None, None).await.unwrap(), 3);
        bus.publish(Event::new(EventPayload::Lagged { lost: 0 }));

        let first = events.next().await.unwrap();
        assert_eq!(first.payload, EventPayload::ReviewItem(written));
        let second = events.next().await.unwrap();
        assert_eq!(second.payload, EventPayload::Lagged { lost: 0 });
    }
}
