//! The camera's own motion detector as an analysis trigger (adr/0035).
//!
//! [`DeviceMotion`] is an [`OnvifMotionSink`]: the pull-point driver that
//! already feeds the recording gate delivers into it too. It turns the
//! device's edges into a [`DeviceVerdict`] with a hold after motion ends and
//! a maximum alarm length for devices that never send motion-off. The
//! analyzer reads that verdict through an [`AnalysisMotion`] and plans each
//! access unit with [`plan`]: whether to decode it, whether to run luma
//! motion on it, and whether to infer on the whole frame.

use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::{CameraId, MotionSource};
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::OnvifMotionSink;

/// Timing for one camera's [`DeviceMotion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceMotionConfig {
    /// How long motion persists after the device reports it ended.
    pub hold: Duration,
    /// How long one device alarm may last before it is treated as over;
    /// `None` never expires one.
    pub max_alarm: Option<Duration>,
}

/// What the device currently says about motion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceVerdict {
    /// The device has never delivered a notification, or its feed is lost:
    /// there is no information to gate on.
    Unknown,
    /// An alarm is live, or ended less than the hold ago.
    Motion,
    /// No alarm, or the last one expired.
    Still,
}

#[derive(Debug, Default)]
struct DeviceState {
    /// The device's last edge was motion-on.
    active: bool,
    /// When the current alarm began: its first motion-on edge.
    alarm_since: Option<Instant>,
    /// Motion persists until here after an alarm ended.
    hold_until: Option<Instant>,
    /// The feed is delivering and has delivered at least once.
    live: bool,
    ever_delivered: bool,
    /// The current alarm's expiry has been reported.
    expiry_reported: bool,
}

/// One camera's device motion, as analysis sees it.
#[derive(Debug)]
pub struct DeviceMotion {
    camera: String,
    config: DeviceMotionConfig,
    state: Mutex<DeviceState>,
}

impl DeviceMotion {
    #[must_use]
    pub fn new(camera_id: CameraId, config: DeviceMotionConfig) -> Self {
        Self {
            camera: camera_id.to_string(),
            config,
            state: Mutex::new(DeviceState::default()),
        }
    }

    /// The verdict now.
    #[must_use]
    pub fn verdict(&self) -> DeviceVerdict {
        self.verdict_at(Instant::now())
    }

    /// The verdict at `now`.
    #[must_use]
    pub fn verdict_at(&self, now: Instant) -> DeviceVerdict {
        let mut state = self.state.lock();
        if !state.live {
            return DeviceVerdict::Unknown;
        }
        if state.active {
            if self.expired(&state, now) {
                if !std::mem::replace(&mut state.expiry_reported, true) {
                    drop(state);
                    warn!(camera = %self.camera,
                        max_alarm_seconds = self.config.max_alarm.map_or(0, |d| d.as_secs()),
                        "device motion alarm exceeded onvif_max_alarm_seconds with no motion-off; \
                         treating it as over until the next motion-start");
                }
                return DeviceVerdict::Still;
            }
            return DeviceVerdict::Motion;
        }
        if state.hold_until.is_some_and(|until| now < until) {
            DeviceVerdict::Motion
        } else {
            DeviceVerdict::Still
        }
    }

    /// Record a motion edge the device reported at `now`.
    pub fn record_at(&self, active: bool, now: Instant) {
        let mut state = self.state.lock();
        let first = !std::mem::replace(&mut state.ever_delivered, true);
        if first {
            state.live = true;
        }
        if active {
            // Only an edge starts an alarm: a device resending motion-on
            // while its alarm is live, or expired, does not extend it.
            if !state.active {
                state.active = true;
                state.alarm_since = Some(now);
                state.expiry_reported = false;
            }
            state.hold_until = None;
        } else if state.active {
            // An expired alarm is already over; its motion-off starts no
            // hold.
            let expired = self.expired(&state, now);
            state.active = false;
            state.alarm_since = None;
            state.hold_until = (!expired).then(|| now + self.config.hold);
        }
        drop(state);
        if first {
            info!(camera = %self.camera,
                "first ONVIF motion notification received; analysis follows the device's detector");
        }
    }

    fn expired(&self, state: &DeviceState, now: Instant) -> bool {
        match (self.config.max_alarm, state.alarm_since) {
            (Some(max), Some(since)) => now.saturating_duration_since(since) >= max,
            _ => false,
        }
    }
}

impl OnvifMotionSink for DeviceMotion {
    /// The analyzer asks for its verdict live, as each access unit arrives
    /// ([`DeviceMotion::verdict`]), so its edges stay on the same monotonic
    /// clock as that question rather than on the arrival stamp the recording
    /// gates compare against lagging frames.
    fn motion(&self, active: bool, _at: jiff::Timestamp) {
        self.record_at(active, Instant::now());
    }

    fn feed_lost(&self) {
        self.state.lock().live = false;
    }

    fn feed_restored(&self) {
        let mut state = self.state.lock();
        // A subscription answering is not a verdict: until the device has
        // delivered one, analysis keeps following luma.
        if state.ever_delivered {
            state.live = true;
        }
    }
}

/// The motion source a camera's analyzer follows, with the device handle
/// the ONVIF modes read.
#[derive(Debug, Clone, Default)]
pub enum AnalysisMotion {
    /// Luma motion regions only (adr/0011).
    #[default]
    Luma,
    /// Decode and infer only while the device reports motion.
    Onvif(Arc<DeviceMotion>),
    /// Either luma regions or device motion triggers inference.
    Both(Arc<DeviceMotion>),
}

impl AnalysisMotion {
    /// The source `source` names over `device`; the luma source when a
    /// device mode has no device to read.
    #[must_use]
    pub fn new(source: MotionSource, device: Option<Arc<DeviceMotion>>) -> Self {
        match (source, device) {
            (MotionSource::Onvif, Some(device)) => Self::Onvif(device),
            (MotionSource::Both, Some(device)) => Self::Both(device),
            _ => Self::Luma,
        }
    }

    /// How to treat the next access unit.
    pub(crate) fn plan(&self) -> UnitPlan {
        match self {
            Self::Luma => plan(MotionSource::Luma, DeviceVerdict::Unknown),
            Self::Onvif(device) => plan(MotionSource::Onvif, device.verdict()),
            Self::Both(device) => plan(MotionSource::Both, device.verdict()),
        }
    }
}

/// What the analyzer does with one access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnitPlan {
    /// Feed it to the decoder.
    pub(crate) decode: bool,
    /// Run luma motion regions on the decoded frame.
    pub(crate) luma: bool,
    /// Infer on whole-frame tiles when luma yields no regions.
    pub(crate) tiles: bool,
}

/// The plan for `source` given the device's `verdict` (adr/0035). With no
/// device information every source analyses as luma does.
pub(crate) fn plan(source: MotionSource, verdict: DeviceVerdict) -> UnitPlan {
    let luma = UnitPlan {
        decode: true,
        luma: true,
        tiles: false,
    };
    match (source, verdict) {
        (MotionSource::Luma, _) | (_, DeviceVerdict::Unknown) => luma,
        (MotionSource::Onvif, DeviceVerdict::Motion) => UnitPlan {
            decode: true,
            luma: false,
            tiles: true,
        },
        (MotionSource::Onvif, DeviceVerdict::Still) => UnitPlan {
            decode: false,
            luma: false,
            tiles: false,
        },
        (MotionSource::Both, DeviceVerdict::Motion) => UnitPlan {
            tiles: true,
            ..luma
        },
        (MotionSource::Both, DeviceVerdict::Still) => luma,
    }
}

/// Keeps a decoder that skipped access units from being fed a P-frame
/// whose references it never saw.
#[derive(Debug, Default)]
pub(crate) struct Resync {
    waiting: bool,
}

impl Resync {
    /// Whether an access unit under `plan` reaches the decoder. Skipping one
    /// makes the decoder wait for the next keyframe.
    pub(crate) fn admit(&mut self, plan: UnitPlan, keyframe: bool) -> bool {
        if !plan.decode {
            self.waiting = true;
            return false;
        }
        if self.waiting && !keyframe {
            return false;
        }
        self.waiting = false;
        true
    }
}

#[cfg(test)]
mod tests;
