//! On-demand snapshots of main streams (adr/0065): each running camera
//! keeps its latest main keyframe here, and it is decoded only when a
//! snapshot is asked for.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_api::{Snapshot, SnapshotError, SnapshotSource};
use falcon_core::{CameraId, Clock, MaskConfig};
use falcon_ingest::{KeyframeNotice, with_parameter_sets};
use falcon_media::VideoCodec;
use falcon_vision::keyframe_jpeg;
use jiff::SignedDuration;
use parking_lot::{Mutex, RwLock};
use tokio::sync::Semaphore;
use tracing::warn;

/// How old a keyframe a snapshot may show. Cameras commonly send one every
/// few seconds, and some stretch that to most of a minute on a still scene.
const MAX_AGE: SignedDuration = SignedDuration::from_secs(60);
/// How long a request waits for the snapshots before it.
const MAX_WAIT: Duration = Duration::from_secs(10);

/// One running camera's latest main keyframe.
#[derive(Debug)]
pub(crate) struct KeyframeTap {
    masks: Vec<MaskConfig>,
    latest: Mutex<Option<Latest>>,
}

#[derive(Debug, Clone)]
struct Latest {
    keyframe: KeyframeNotice,
    /// Its JPEG, once one was asked for.
    jpeg: Option<Bytes>,
}

impl KeyframeTap {
    /// Replace the keyframe held.
    pub(crate) fn hold(&self, keyframe: KeyframeNotice) {
        *self.latest.lock() = Some(Latest {
            keyframe,
            jpeg: None,
        });
    }

    /// Keep the JPEG made of `keyframe`, unless a newer one came meanwhile.
    fn keep(&self, keyframe: &KeyframeNotice, jpeg: &Bytes) {
        if let Some(latest) = self.latest.lock().as_mut()
            && latest.keyframe.received_at == keyframe.received_at
            && latest.keyframe.pts == keyframe.pts
        {
            latest.jpeg = Some(jpeg.clone());
        }
    }
}

/// The running cameras' taps, and the one decode they share.
pub(crate) struct Snapshots {
    taps: RwLock<HashMap<CameraId, Arc<KeyframeTap>>>,
    /// One permit: a full-size decode is most of a core for a moment, and
    /// recording and analysis come first.
    decoding: Arc<Semaphore>,
    clock: Arc<dyn Clock>,
}

impl Snapshots {
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            taps: RwLock::default(),
            decoding: Arc::new(Semaphore::new(1)),
            clock,
        }
    }

    /// Start holding a camera's keyframes, to be shown under `masks`.
    pub(crate) fn tap(&self, camera_id: CameraId, masks: Vec<MaskConfig>) -> Arc<KeyframeTap> {
        let tap = Arc::new(KeyframeTap {
            masks,
            latest: Mutex::new(None),
        });
        self.taps.write().insert(camera_id, tap.clone());
        tap
    }

    /// Forget a camera that stopped.
    pub(crate) fn remove(&self, camera_id: CameraId) {
        self.taps.write().remove(&camera_id);
    }

    /// The camera's keyframe to show, if it is recent enough.
    fn latest(&self, camera_id: CameraId) -> Result<(Arc<KeyframeTap>, Latest), SnapshotError> {
        let tap = self.taps.read().get(&camera_id).cloned();
        let tap = tap.ok_or(SnapshotError::NoKeyframe)?;
        let latest = tap.latest.lock().clone();
        let latest = latest
            .filter(|l| self.clock.now().duration_since(l.keyframe.received_at) <= MAX_AGE)
            .ok_or(SnapshotError::NoKeyframe)?;
        Ok((tap, latest))
    }
}

#[async_trait]
impl SnapshotSource for Snapshots {
    async fn snapshot(&self, camera_id: CameraId) -> Result<Snapshot, SnapshotError> {
        // Answered before waiting for a turn to decode.
        let (_, latest) = self.latest(camera_id)?;
        match latest.keyframe.codec {
            VideoCodec::H264 => {}
            VideoCodec::H265 => return Err(SnapshotError::UnsupportedCodec("H.265")),
        }
        let turn = tokio::time::timeout(MAX_WAIT, self.decoding.clone().acquire_owned())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(SnapshotError::Busy)?;
        // The request before this one may have made it.
        let (tap, Latest { keyframe, jpeg }) = self.latest(camera_id)?;
        let captured_at = keyframe.received_at;
        if let Some(jpeg) = jpeg {
            return Ok(Snapshot { jpeg, captured_at });
        }
        // The decode keeps its turn, and its result, even if the request is
        // abandoned, so abandoned requests cannot pile decodes up.
        let made = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            let unit = with_parameter_sets(&keyframe.params, &keyframe.payload);
            let jpeg = Bytes::from(keyframe_jpeg(&unit, &tap.masks)?);
            tap.keep(&keyframe, &jpeg);
            Ok::<_, falcon_vision::CvError>(jpeg)
        })
        .await;
        let error: Box<dyn std::error::Error + Send + Sync> = match made {
            Ok(Ok(jpeg)) => return Ok(Snapshot { jpeg, captured_at }),
            Ok(Err(e)) => e.into(),
            Err(e) => e.into(),
        };
        warn!(camera_id = %camera_id, error = %error, "snapshot not made");
        Err(SnapshotError::Undecodable)
    }
}
