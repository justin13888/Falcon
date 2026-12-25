//! Writing review items and the activity series.

use falcon_core::ReviewItemRow;
use jiff::Timestamp;
use metrics::counter;
use tracing::warn;

use super::state::State;
use super::{CameraAnalyzer, MAX_PENDING_REVIEWS};

impl CameraAnalyzer {
    /// Write `rows` after any still pending from a failed write, in order.
    /// A row that fails waits for the next tick; a later row for the same
    /// item replaces it, since each row carries the item's whole state.
    pub(super) async fn write_reviews(&self, state: &mut State, rows: Vec<ReviewItemRow>) {
        for row in rows {
            state.review_pending.retain(|p| p.id != row.id);
            state.review_pending.push(row);
        }
        while let Some(row) = state.review_pending.first() {
            if let Err(e) = self.outputs.reviews.upsert_review_item(row).await {
                warn!(camera_id = %self.camera_id, review_item_id = %row.id, error = %e,
                    "review item not recorded; retrying");
                counter!("falcon_vision_review_write_failures_total").increment(1);
                state.review_sweep = true;
                break;
            }
            if row.ended_at.is_some() {
                counter!("falcon_vision_review_items_total",
                    "severity" => row.severity.as_str())
                .increment(1);
            }
            state.review_pending.remove(0);
        }
        if state.review_pending.len() > MAX_PENDING_REVIEWS {
            let excess = state.review_pending.len() - MAX_PENDING_REVIEWS;
            warn!(camera_id = %self.camera_id, dropped = excess,
                "review item writes kept failing; dropping the oldest");
            state.review_pending.drain(..excess);
        }
        // Once nothing is pending, close what an earlier analyzer of this
        // camera, or a write this one lost, left open: at start, and after
        // any failed write, since a dropped closing row cannot be retried.
        if state.review_sweep && state.review_pending.is_empty() {
            match self
                .outputs
                .reviews
                .close_open_review_items(Some(self.camera_id), state.review.current())
                .await
            {
                Ok(closed) => {
                    state.review_sweep = false;
                    if closed > 0 {
                        warn!(camera_id = %self.camera_id, closed,
                            "closed review items left open by a lost write");
                        counter!("falcon_vision_review_items_reclosed_total").increment(closed);
                    }
                }
                Err(e) => {
                    warn!(camera_id = %self.camera_id, error = %e,
                        "leftover review items not closed; retrying");
                    counter!("falcon_vision_review_write_failures_total").increment(1);
                }
            }
        }
    }

    /// Write the activity buckets that ended by `now`, oldest first (adr/0070).
    /// One a request still out may add labels to waits for it, and one whose
    /// write fails waits for the next tick.
    pub(super) async fn write_activity(&self, state: &mut State, now: Timestamp) {
        let before = state
            .inflight
            .as_ref()
            .map_or(now, |inflight| now.min(inflight.received_at));
        while let Some(row) = state.activity.finished(before) {
            if let Err(e) = self.outputs.sink.record_activity(&row).await {
                warn!(camera_id = %self.camera_id, bucket = %row.started_at, error = %e,
                    "activity bucket not recorded; retrying");
                counter!("falcon_vision_activity_write_failures_total").increment(1);
                break;
            }
            state.activity.written(&row);
        }
        let dropped = state.activity.trim();
        if dropped > 0 {
            warn!(camera_id = %self.camera_id, dropped,
                "activity writes kept failing; dropping the oldest buckets");
            counter!("falcon_vision_activity_dropped_total").increment(dropped as u64);
        }
    }
}
