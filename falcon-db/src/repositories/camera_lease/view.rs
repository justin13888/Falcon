//! The cluster as one replica's heartbeat sees it.

use std::collections::HashMap;
use std::time::Duration;

use falcon_core::{CameraId, ReplicaId};

/// Who shares the database, as one replica sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterView {
    /// Cameras stored.
    pub cameras: u32,
    /// Replicas running, this one included once it has beaten.
    pub replicas: u32,
    /// The running replica that does what only one of them should: the one
    /// whose id sorts first.
    pub leader: Option<ReplicaId>,
    /// Cameras no replica holds.
    pub unowned: u32,
    /// How soon the first lease another replica holds ends, unless renewed.
    pub next_expiry: Option<Duration>,
    /// The cameras other replicas hold, and where each such replica says it
    /// is reached.
    pub elsewhere: HashMap<CameraId, Option<String>>,
}
