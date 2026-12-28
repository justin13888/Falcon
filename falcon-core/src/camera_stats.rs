//! What each running camera is doing right now, for the health dashboard
//! (adr/0067).
//!
//! The recording and analysis paths write to their camera's [`CameraMeter`];
//! the API reads a [`CameraSnapshot`] of it. Like
//! [`RecordingCursors`](crate::RecordingCursors) this is a one-way edge: a
//! write is a short critical section that never awaits, and nothing here
//! influences what is recorded or analysed.
//!
//! A meter lives as long as its camera's chain. Reconnects keep it; a
//! settings change, which rebuilds the chain, starts a new one, and
//! [`CameraSnapshot::since`] says when.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use parking_lot::{Mutex, RwLock};

use crate::alerts::{CameraDelivery, CameraWatch};
use crate::ids::CameraId;

/// Seconds the bitrate and frame rate are averaged over: long enough to
/// span a few keyframes, which carry most of a stream's bytes.
const RATE_WINDOW_SECS: u64 = 10;
/// How far back latencies are summarised.
const LATENCY_WINDOW: Duration = Duration::from_secs(60);
/// Most latencies kept: a minute at 34 a second. A faster stream is
/// summarised over its latest samples only.
const LATENCY_SAMPLES: usize = 2_048;
/// Minutes gaps are counted over: a day.
const GAP_WINDOW_MINS: u64 = 24 * 60;
/// A hole longer than this is a gap: the tolerance of the playback
/// timeline, which absorbs arrival jitter and duration rounding.
const GAP_TOLERANCE: SignedDuration = SignedDuration::from_secs(1);
/// How old the newest footage may be before the camera counts as in a gap
/// now. The segment being recorded is not footage yet, and it is cut after
/// 8 s at the latest. A camera that has recorded nothing yet is allowed as
/// long to connect, counted from when its meter began.
const OPEN_GAP_AFTER: SignedDuration = SignedDuration::from_secs(30);

/// Every running camera's meter. Cloning shares the map.
#[derive(Debug, Clone, Default)]
pub struct CameraStats {
    meters: Arc<RwLock<HashMap<CameraId, Arc<CameraMeter>>>>,
}

impl CameraStats {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Start measuring `camera` afresh, for a chain that is starting.
    #[must_use]
    pub fn track(&self, camera: CameraId) -> Arc<CameraMeter> {
        let meter = Arc::new(CameraMeter::new());
        self.meters.write().insert(camera, meter.clone());
        meter
    }

    /// Stop reporting `camera`, whose chain stopped.
    pub fn forget(&self, camera: CameraId) {
        self.meters.write().remove(&camera);
    }

    /// What `camera` is doing, or `None` when this process does not run it.
    #[must_use]
    pub fn snapshot(&self, camera: CameraId) -> Option<CameraSnapshot> {
        let meter = self.meters.read().get(&camera).cloned()?;
        Some(meter.snapshot())
    }
}

impl CameraWatch for CameraStats {
    fn deliveries(&self) -> Vec<CameraDelivery> {
        let now = Instant::now();
        self.meters
            .read()
            .iter()
            .map(|(&camera, meter)| meter.delivery_at(camera, now))
            .collect()
    }
}

/// One camera's measurements at a moment.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraSnapshot {
    /// When measuring began: gaps before it are not known, and a camera
    /// that has recorded nothing since is in a gap from here.
    pub since: Timestamp,
    /// What the main stream delivers; `None` while no session is open, or
    /// for its first second or two.
    pub stream: Option<StreamRate>,
    /// Gaps in the recorded footage over the last day.
    pub gaps: GapSummary,
    /// End of the newest recorded footage.
    pub last_footage_at: Option<Timestamp>,
    /// From an access unit's arrival to the end of its decode for analysis;
    /// `None` when nothing was decoded in the last minute.
    pub decoder_lag: Option<LatencySummary>,
    /// From handing a frame's regions to inference to its detections;
    /// `None` when nothing was inferred in the last minute.
    pub inference_latency: Option<LatencySummary>,
    /// How often frames are analysed; `None` while no analyzer runs, or the
    /// camera is excluded for its codec.
    pub analysis_rate: Option<AnalysisRate>,
}

/// How often a camera's frames are analysed now (adr/0062).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnalysisRate {
    /// Frames a second its analysis stream is sampled at.
    pub fps: f32,
    /// How many times that has been lowered below the configured rate; 0 at
    /// the configured rate.
    pub shed_steps: u32,
}

/// A stream's average rate over the last ten seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamRate {
    /// Video and audio payload, without transport overhead.
    pub bits_per_second: f64,
    /// Video frames.
    pub frames_per_second: f64,
}

/// Gaps that ended in the last day, and the one still open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GapSummary {
    pub count: u32,
    pub total: Duration,
    /// Whether the last of them is still open.
    pub open: bool,
}

/// Latencies over the last minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencySummary {
    pub mean: Duration,
    pub p95: Duration,
}

/// One camera's running measurements.
#[derive(Debug)]
pub struct CameraMeter {
    since: Timestamp,
    /// What the second and minute numbers below count from. Monotonic, so
    /// a wall-clock step distorts no rate.
    epoch: Instant,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// The second the open session began.
    session: Option<u64>,
    /// Seconds with frames, oldest first.
    seconds: VecDeque<Second>,
    /// When the last video frame came, in this session or an earlier one.
    last_frame: Option<Instant>,
    footage_end: Option<Timestamp>,
    /// When footage was last stored.
    footage_stored: Option<Instant>,
    /// Minutes in which a gap ended, oldest first.
    gaps: VecDeque<GapMinute>,
    decodes: VecDeque<(Instant, Duration)>,
    inferences: VecDeque<(Instant, Duration)>,
    analysis_rate: Option<AnalysisRate>,
}

#[derive(Debug)]
struct Second {
    at: u64,
    frames: u64,
    bytes: u64,
}

#[derive(Debug)]
struct GapMinute {
    at: u64,
    count: u32,
    total: Duration,
}

impl CameraMeter {
    fn new() -> Self {
        Self {
            since: Timestamp::now(),
            epoch: Instant::now(),
            state: Mutex::default(),
        }
    }

    /// The camera connected.
    pub fn session_started(&self) {
        self.session_started_at(Instant::now());
    }

    /// The camera's session ended.
    pub fn session_ended(&self) {
        let mut state = self.state.lock();
        state.session = None;
        state.seconds.clear();
    }

    /// The camera delivered a frame of `bytes`, of video or audio.
    pub fn frame(&self, bytes: usize, video: bool) {
        self.frame_at(Instant::now(), bytes, video);
    }

    /// Footage from `start` for `duration` was recorded.
    pub fn footage(&self, start: Timestamp, duration: Duration) {
        self.footage_at(Instant::now(), start, duration);
    }

    /// An access unit was decoded for analysis `lag` after it arrived.
    pub fn decoded(&self, lag: Duration) {
        push_sample(&mut self.state.lock().decodes, Instant::now(), lag);
    }

    /// Inference answered after `latency`.
    pub fn inferred(&self, latency: Duration) {
        push_sample(&mut self.state.lock().inferences, Instant::now(), latency);
    }

    /// Frames are analysed at `rate` from now on; `None` while the camera is
    /// excluded for its codec and once the analyzer stopped.
    pub fn analysis_rate(&self, rate: Option<AnalysisRate>) {
        self.state.lock().analysis_rate = rate;
    }

    #[must_use]
    pub fn snapshot(&self) -> CameraSnapshot {
        self.snapshot_at(Instant::now(), Timestamp::now())
    }

    fn second(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.epoch).as_secs()
    }

    fn session_started_at(&self, now: Instant) {
        let mut state = self.state.lock();
        state.session = Some(self.second(now));
        state.seconds.clear();
    }

    fn frame_at(&self, now: Instant, bytes: usize, video: bool) {
        let at = self.second(now);
        let (bytes, frames) = (bytes as u64, u64::from(video));
        let mut state = self.state.lock();
        if video {
            state.last_frame = Some(now);
        }
        match state.seconds.back_mut() {
            Some(last) if last.at == at => {
                last.bytes = last.bytes.saturating_add(bytes);
                last.frames += frames;
            }
            _ => state.seconds.push_back(Second { at, frames, bytes }),
        }
        while state
            .seconds
            .front()
            .is_some_and(|s| s.at.saturating_add(RATE_WINDOW_SECS) < at)
        {
            state.seconds.pop_front();
        }
    }

    fn footage_at(&self, now: Instant, start: Timestamp, duration: Duration) {
        let end = SignedDuration::try_from(duration)
            .ok()
            .and_then(|d| start.checked_add(d).ok())
            .unwrap_or(start);
        let minute = self.second(now) / 60;
        let mut state = self.state.lock();
        state.footage_stored = Some(now);
        let (previous, tolerance) = match state.footage_end.replace(end) {
            Some(previous) => (previous, GAP_TOLERANCE),
            // The first footage closes the gap a snapshot reported open.
            None => (self.since, OPEN_GAP_AFTER),
        };
        let hole = start.duration_since(previous);
        if hole <= tolerance {
            return;
        }
        let hole = hole.unsigned_abs();
        match state.gaps.back_mut() {
            Some(last) if last.at == minute => {
                last.count += 1;
                last.total = last.total.saturating_add(hole);
            }
            _ => state.gaps.push_back(GapMinute {
                at: minute,
                count: 1,
                total: hole,
            }),
        }
        while state
            .gaps
            .front()
            .is_some_and(|g| g.at.saturating_add(GAP_WINDOW_MINS) <= minute)
        {
            state.gaps.pop_front();
        }
    }

    fn delivery_at(&self, camera_id: CameraId, now: Instant) -> CameraDelivery {
        let state = self.state.lock();
        CameraDelivery {
            camera_id,
            running_for: now.saturating_duration_since(self.epoch),
            last_frame_ago: state.last_frame.map(|at| now.saturating_duration_since(at)),
            last_footage_ago: state
                .footage_stored
                .map(|at| now.saturating_duration_since(at)),
        }
    }

    fn snapshot_at(&self, now: Instant, wall: Timestamp) -> CameraSnapshot {
        let second = self.second(now);
        let state = self.state.lock();
        let stream = state
            .session
            .and_then(|began| rate(&state.seconds, began, second));
        let mut gaps = GapSummary::default();
        for gap in &state.gaps {
            if gap.at.saturating_add(GAP_WINDOW_MINS) > second / 60 {
                gaps.count = gaps.count.saturating_add(gap.count);
                gaps.total = gaps.total.saturating_add(gap.total);
            }
        }
        let last_footage_at = state.footage_end;
        let decodes = recent(&state.decodes, now);
        let inferences = recent(&state.inferences, now);
        let analysis_rate = state.analysis_rate;
        drop(state);

        let open = wall.duration_since(last_footage_at.unwrap_or(self.since));
        if open > OPEN_GAP_AFTER {
            gaps.count = gaps.count.saturating_add(1);
            gaps.total = gaps.total.saturating_add(open.unsigned_abs());
            gaps.open = true;
        }
        CameraSnapshot {
            since: self.since,
            stream,
            gaps,
            last_footage_at,
            decoder_lag: summarise(decodes),
            inference_latency: summarise(inferences),
            analysis_rate,
        }
    }
}

/// The rate over the whole seconds of the window: neither the current
/// second nor the one the session `began` in is complete.
#[allow(clippy::cast_precision_loss)]
fn rate(seconds: &VecDeque<Second>, began: u64, now: u64) -> Option<StreamRate> {
    let from = now.saturating_sub(RATE_WINDOW_SECS).max(began + 1);
    let span = now.checked_sub(from).filter(|s| *s > 0)? as f64;
    let (mut frames, mut bytes) = (0u64, 0u64);
    for s in seconds.iter().filter(|s| (from..now).contains(&s.at)) {
        frames += s.frames;
        bytes = bytes.saturating_add(s.bytes);
    }
    Some(StreamRate {
        bits_per_second: bytes as f64 * 8.0 / span,
        frames_per_second: frames as f64 / span,
    })
}

fn push_sample(samples: &mut VecDeque<(Instant, Duration)>, now: Instant, value: Duration) {
    if samples.len() == LATENCY_SAMPLES {
        samples.pop_front();
    }
    samples.push_back((now, value));
}

fn recent(samples: &VecDeque<(Instant, Duration)>, now: Instant) -> Vec<Duration> {
    samples
        .iter()
        .filter(|(at, _)| now.saturating_duration_since(*at) <= LATENCY_WINDOW)
        .map(|(_, value)| *value)
        .collect()
}

/// The mean and the nearest-rank 95th percentile.
fn summarise(mut values: Vec<Duration>) -> Option<LatencySummary> {
    values.sort_unstable();
    let rank = (values.len() * 95).div_ceil(100);
    let p95 = *values.get(rank.checked_sub(1)?)?;
    let total: Duration = values.iter().sum();
    Some(LatencySummary {
        mean: total / u32::try_from(values.len()).unwrap_or(u32::MAX),
        p95,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    /// Ten frames a second of 1,000 bytes, with an audio frame of 250 bytes
    /// beside each: 10 fps, and 100 kbit/s counting both.
    #[test]
    fn a_steady_stream_reads_its_own_rate() {
        let meter = CameraMeter::new();
        let start = meter.epoch + secs(0.5);
        meter.session_started_at(start);
        for i in 0..200u32 {
            let at = start + secs(f64::from(i) * 0.1);
            meter.frame_at(at, 1_000, true);
            meter.frame_at(at, 250, false);
        }
        let now = start + secs(20.0);
        let rate = meter.snapshot_at(now, Timestamp::now()).stream.unwrap();
        assert!((rate.frames_per_second - 10.0).abs() < 0.11, "{rate:?}");
        assert!(
            (rate.bits_per_second - 100_000.0).abs() < 1_100.0,
            "{rate:?}"
        );
    }

    /// A session that delivers nothing reads zero; one not open, or open
    /// too briefly to measure, reads nothing at all.
    #[test]
    fn no_rate_without_a_session_and_zero_from_a_silent_one() {
        let meter = CameraMeter::new();
        let at = |s: f64| meter.epoch + secs(s);
        let stream = |s: f64| meter.snapshot_at(at(s), Timestamp::now()).stream;
        assert_eq!(stream(5.0), None);
        meter.session_started_at(at(5.0));
        meter.frame_at(at(5.1), 10, true);
        assert_eq!(stream(5.9), None);
        let silent = stream(30.0).unwrap();
        assert!(silent.bits_per_second.abs() < f64::EPSILON);
        assert!(silent.frames_per_second.abs() < f64::EPSILON);
        meter.session_ended();
        assert_eq!(stream(31.0), None);
    }

    /// The last video frame is remembered past its session; audio alone is
    /// no video, and a camera no longer run is not watched.
    #[test]
    fn a_delivery_tells_how_long_ago_video_came() {
        let camera = CameraId::new();
        let stats = CameraStats::new();
        let meter = stats.track(camera);
        let ago = |s: f64| meter.delivery_at(camera, meter.epoch + secs(s));
        assert_eq!(ago(12.0).running_for, secs(12.0));
        assert_eq!(ago(12.0).last_frame_ago, None);
        meter.session_started_at(meter.epoch);
        meter.frame_at(meter.epoch + secs(20.0), 10, true);
        meter.session_ended();
        meter.frame_at(meter.epoch + secs(25.0), 10, false);
        assert_eq!(ago(30.0).last_frame_ago, Some(secs(10.0)));
        assert_eq!(ago(30.0).last_footage_ago, None);
        // Whatever time of day it is of.
        meter.footage_at(meter.epoch + secs(27.0), Timestamp::UNIX_EPOCH, secs(2.0));
        assert_eq!(ago(30.0).last_footage_ago, Some(secs(3.0)));

        let watched = |stats: &CameraStats| {
            stats
                .deliveries()
                .iter()
                .map(|d| d.camera_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(watched(&stats), [camera]);
        stats.forget(camera);
        assert!(watched(&stats).is_empty());
    }

    /// Consecutive footage, with jitter inside the tolerance, has no gap; a
    /// longer hole is one, until a day after it ended.
    #[test]
    fn a_hole_past_the_tolerance_is_a_gap_for_a_day() {
        let meter = CameraMeter::new();
        let wall = Timestamp::now();
        let at = |s: i64| wall + SignedDuration::from_secs(s);
        let now = meter.epoch;
        meter.footage_at(now, at(0), secs(2.0));
        meter.footage_at(now, at(3), secs(2.0));
        assert_eq!(meter.snapshot_at(now, at(5)).gaps, GapSummary::default());

        meter.footage_at(now, at(65), secs(2.0));
        let snapshot = meter.snapshot_at(now, at(67));
        assert_eq!(snapshot.last_footage_at, Some(at(67)));
        let gap = GapSummary {
            count: 1,
            total: secs(60.0),
            open: false,
        };
        assert_eq!(snapshot.gaps, gap);

        let day = Duration::from_secs(GAP_WINDOW_MINS * 60);
        let almost = now + day - secs(60.0);
        assert_eq!(meter.snapshot_at(almost, at(67)).gaps, gap);
        assert_eq!(meter.snapshot_at(now + day, at(67)).gaps.count, 0);
    }

    /// A camera that stopped recording is in a gap before it recovers, and
    /// recovering closes that gap rather than adding another.
    #[test]
    fn an_outage_is_an_open_gap_until_footage_returns() {
        let meter = CameraMeter::new();
        let at = |s: i64| meter.since + SignedDuration::from_secs(s);
        meter.footage_at(meter.epoch, at(0), secs(2.0));
        assert!(!meter.snapshot_at(meter.epoch, at(32)).gaps.open);
        let mut gap = GapSummary {
            count: 1,
            total: secs(98.0),
            open: true,
        };
        assert_eq!(meter.snapshot_at(meter.epoch, at(100)).gaps, gap);
        meter.footage_at(meter.epoch, at(100), secs(2.0));
        gap.open = false;
        assert_eq!(meter.snapshot_at(meter.epoch, at(102)).gaps, gap);
    }

    /// A camera down since its meter began, as after a restart, is in a gap
    /// from then, which its first footage closes; one that connects within
    /// the allowance never was.
    #[test]
    fn an_outage_from_the_start_is_a_gap_and_connecting_is_not() {
        let meter = CameraMeter::new();
        let at = |s: i64| meter.since + SignedDuration::from_secs(s);
        let gaps = |s| meter.snapshot_at(meter.epoch, at(s)).gaps;
        assert_eq!(gaps(30), GapSummary::default());
        let mut gap = GapSummary {
            count: 1,
            total: secs(500.0),
            open: true,
        };
        assert_eq!(gaps(500), gap);
        assert_eq!(
            meter.snapshot_at(meter.epoch, at(500)).last_footage_at,
            None
        );
        meter.footage_at(meter.epoch, at(500), secs(2.0));
        gap.open = false;
        assert_eq!(gaps(502), gap);

        let meter = CameraMeter::new();
        let at = |s: i64| meter.since + SignedDuration::from_secs(s);
        meter.footage_at(meter.epoch, at(30), secs(2.0));
        assert_eq!(
            meter.snapshot_at(meter.epoch, at(32)).gaps,
            GapSummary::default()
        );
    }

    /// Latencies older than a minute are gone, and p95 is the nearest rank.
    #[test]
    fn latencies_cover_the_last_minute() {
        let meter = CameraMeter::new();
        let start = meter.epoch;
        {
            let mut state = meter.state.lock();
            push_sample(&mut state.decodes, start, secs(9.0));
            for ms in 1..=100u64 {
                push_sample(
                    &mut state.decodes,
                    start + secs(30.0),
                    Duration::from_millis(ms),
                );
            }
        }
        let snapshot = meter.snapshot_at(start + secs(61.0), Timestamp::now());
        assert_eq!(
            snapshot.decoder_lag,
            Some(LatencySummary {
                mean: Duration::from_micros(50_500),
                p95: Duration::from_millis(95),
            })
        );
        assert_eq!(snapshot.inference_latency, None);
        let later = meter.snapshot_at(start + secs(91.0), Timestamp::now());
        assert_eq!(later.decoder_lag, None);
    }

    #[test]
    fn a_camera_is_reported_from_track_to_forget() {
        let stats = CameraStats::new();
        let camera = CameraId::new();
        assert!(stats.snapshot(camera).is_none());
        let first = stats.track(camera);
        first.decoded(secs(1.0));
        assert!(stats.snapshot(camera).unwrap().decoder_lag.is_some());
        let _second = stats.track(camera);
        first.decoded(secs(1.0));
        assert!(
            stats.snapshot(camera).unwrap().decoder_lag.is_none(),
            "a rebuilt chain starts afresh"
        );
        stats.forget(camera);
        assert!(stats.snapshot(camera).is_none());
    }

    proptest! {
        /// Whatever arrives, memory stays bounded, the gap totals are the
        /// sum of the holes past the tolerance, and p95 lies in the samples.
        #[test]
        fn measurements_are_bounded_and_add_up(
            holes_ms in prop::collection::vec(0u64..5_000, 1..200),
            latencies_ms in prop::collection::vec(0u64..10_000, 1..3_000),
        ) {
            let meter = CameraMeter::new();
            let mut wall = Timestamp::now();
            let mut now = meter.epoch;
            meter.session_started_at(now);
            meter.footage_at(now, wall, Duration::ZERO);
            let (mut count, mut total) = (0, Duration::ZERO);
            for hole in &holes_ms {
                let hole = Duration::from_millis(*hole);
                wall += hole;
                now += hole;
                meter.frame_at(now, 1, true);
                meter.footage_at(now, wall, Duration::ZERO);
                if hole > Duration::from_secs(1) {
                    count += 1;
                    total += hole;
                }
            }
            for ms in &latencies_ms {
                push_sample(&mut meter.state.lock().inferences, now, Duration::from_millis(*ms));
            }
            let snapshot = meter.snapshot_at(now, wall);
            prop_assert_eq!(snapshot.gaps, GapSummary { count, total, open: false });
            let latency = snapshot.inference_latency.unwrap();
            prop_assert!(latencies_ms.contains(&(latency.p95.as_millis() as u64)));
            let state = meter.state.lock();
            prop_assert!(state.inferences.len() <= LATENCY_SAMPLES);
            prop_assert!(state.seconds.len() as u64 <= RATE_WINDOW_SECS + 1);
            prop_assert!(state.gaps.len() as u64 <= GAP_WINDOW_MINS);
        }
    }
}
