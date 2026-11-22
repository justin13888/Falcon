//! Falcon recording: the per-camera fMP4 recorder, the supervisor that
//! keeps each camera's ingest-to-recorder chain alive, and the retention
//! and orphan sweepers (adr/0029-crate-topology.pkl).

mod error;
mod orphan;
mod recorder;
mod retention;
mod supervisor;

#[cfg(test)]
mod test_helpers;

pub use error::RecordError;
pub use orphan::{OrphanConfig, OrphanSweeper};
pub use recorder::{Recorder, RecorderConfig};
pub use retention::{CameraRetention, EvictionConfig, RetentionConfig, RetentionSweeper};
pub use supervisor::{BackoffConfig, CameraSupervisor, SupervisorConfig};
