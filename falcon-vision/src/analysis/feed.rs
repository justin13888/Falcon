//! A camera's analysis input: access units handed from ingest to its
//! [`super::CameraAnalyzer`] without ever blocking ingest.

use std::time::Duration;

use bytes::Bytes;
use falcon_core::CameraId;
use jiff::Timestamp;
use metrics::counter;
use tokio::sync::mpsc;

use crate::decoder::KeyframeCodec;

/// One access unit of a camera's analysis stream, Annex-B framed, in decode
/// order.
#[derive(Debug, Clone)]
pub struct AnalysisAccessUnit {
    pub codec: KeyframeCodec,
    pub payload: Bytes,
    pub pts: Duration,
    pub keyframe: bool,
    /// When ingest received it: analysis lag is measured from here.
    pub received_at: Timestamp,
}

/// The sending half of a camera's analysis input.
///
/// A full queue drops the access unit, and because a P-frame cannot decode
/// without its predecessors, the feed then drops everything up to the next
/// keyframe rather than handing the decoder a broken chain.
#[derive(Debug)]
pub struct AnalysisFeed {
    tx: mpsc::Sender<AnalysisAccessUnit>,
    resync: bool,
    camera: String,
}

impl AnalysisFeed {
    /// A feed and the receiver its analyzer reads.
    #[must_use]
    pub fn channel(
        camera_id: CameraId,
        capacity: usize,
    ) -> (Self, mpsc::Receiver<AnalysisAccessUnit>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            Self {
                tx,
                resync: false,
                camera: camera_id.to_string(),
            },
            rx,
        )
    }

    /// Offer one access unit. Returns `false` when it was dropped.
    pub fn push(&mut self, unit: AnalysisAccessUnit) -> bool {
        if !(self.resync && !unit.keyframe) {
            match self.tx.try_send(unit) {
                Ok(()) => {
                    self.resync = false;
                    return true;
                }
                Err(_) => self.resync = true,
            }
        }
        counter!("falcon_vision_access_units_dropped_total", "camera" => self.camera.clone())
            .increment(1);
        false
    }
}
