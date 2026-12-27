//! Falcon recording: the per-camera fMP4 recorder and its chunk writer,
//! boot-time chunk recovery, the supervisor that keeps each camera's
//! ingest-to-recorder chain alive, the recording schedules and retention
//! tiers (adr/0066), the retention and orphan sweepers, and off-site
//! replication (adr/0077, adr/0036, adr/0063).

mod chunk_index;
mod chunking;
mod error;
mod orphan;
mod pull_queue;
mod recorder;
mod recovery;
mod replication;
mod retention;
mod schedule;
mod supervisor;

#[cfg(test)]
mod test_helpers;

pub use chunk_index::{IndexError, footage_of_index};
pub use error::RecordError;
pub use orphan::{OrphanConfig, OrphanSweeper, camera_of_key, recording_of_key};
pub use recorder::{Recorder, RecorderConfig};
pub use recovery::{
    RecoveryReport, fail_abandoned_recordings, recover_open_chunks, retry_unowned_chunks,
};
pub use replication::{DbOutbox, ReplicaTarget, Replicator};
pub use retention::{
    CameraRecordingPolicies, EvictionConfig, RecordingPolicies, RetentionConfig, RetentionSweeper,
    SweepReport,
};
pub use supervisor::{BackoffConfig, CameraSupervisor, SupervisorConfig};
