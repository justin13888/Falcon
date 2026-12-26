//! Running one job, and settling how it ended.

use std::sync::Arc;

use falcon_core::{ExportError, ExportId, ExportState};
use tracing::{debug, error};

use super::ExportQueue;
use crate::error::LiveError;
use crate::export::Clip;

impl ExportQueue {
    pub(super) async fn execute(&self, id: ExportId) {
        let (range, timelapse, cancelled) = {
            let mut state = self.state.lock();
            let Some(entry) = state.jobs.get_mut(&id) else {
                return;
            };
            entry.job.state = ExportState::Running {
                scanned: 0,
                total: 0,
            };
            (
                entry.job.range,
                entry.job.timelapse,
                Arc::clone(&entry.cancelled),
            )
        };
        debug!(export_id = %id, camera_id = %range.camera_id, "export job started");
        let progress = |scanned: u64, total: u64| {
            if let Some(entry) = self.state.lock().jobs.get_mut(&id) {
                entry.job.state = ExportState::Running { scanned, total };
            }
        };
        let outcome = self
            .exporter
            .scan(range, timelapse, &progress, &cancelled)
            .await;
        self.finish(id, outcome);
        self.changed.notify_one();
        self.release_hold(id).await;
    }

    /// Fail every job an earlier [`Self::run`] left running, and let its
    /// footage go. Not tried again: the scan that ended the worker once may
    /// do so each time.
    pub(super) async fn fail_interrupted(&self) {
        let interrupted: Vec<ExportId> = self
            .state
            .lock()
            .jobs
            .iter_mut()
            .filter(|(_, e)| matches!(e.job.state, ExportState::Running { .. }))
            .map(|(id, e)| {
                error!(export_id = %id, "export job was interrupted");
                let reason = "the export was interrupted".into();
                e.close(ExportState::Failed { reason }, "failed", self.limits.ttl);
                *id
            })
            .collect();
        self.changed.notify_one();
        for id in interrupted {
            self.release_hold(id).await;
        }
    }

    /// Record how job `id`'s scan ended.
    fn finish(&self, id: ExportId, outcome: Result<Option<Clip>, LiveError>) {
        let mut state = self.state.lock();
        // Removed while it ran: its owner no longer wants it.
        let Some(entry) = state.jobs.get_mut(&id) else {
            return;
        };
        let (job_state, label) = match outcome {
            Ok(Some(clip)) => {
                let size_bytes = clip.len();
                entry.clip = Some(Arc::clone(clip.file()));
                (ExportState::Ready { size_bytes }, "ready")
            }
            Ok(None) => (
                ExportState::Failed {
                    reason: ExportError::NoFootage.to_string(),
                },
                "no_footage",
            ),
            Err(LiveError::StillRecording) => (
                ExportState::Failed {
                    reason: ExportError::StillRecording.to_string(),
                },
                "still_recording",
            ),
            Err(e) => {
                error!(export_id = %id, error = %e, "export job failed");
                (
                    ExportState::Failed {
                        reason: "reading the footage failed".into(),
                    },
                    "failed",
                )
            }
        };
        entry.close(job_state, label, self.limits.ttl);
    }
}
