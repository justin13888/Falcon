//! The pass/warn/fail verdict: a pure function of [`Observations`].
//!
//! `fail` means Falcon cannot record the camera; `warn` means it records
//! but something it offers (analysis, ONVIF, clean segment cuts) is
//! degraded; `pass` means nothing is. A check that did not run is `skip`
//! and does not count. The overall verdict is the worst check.

use falcon_ingest::StreamObservation;
use falcon_media::VideoCodec;
use serde::{Deserialize, Serialize};

use super::observe::{AnalysisSource, Observations, Stage};

/// The recorder cuts regardless of keyframes once a segment reaches this
/// many seconds (stream/recording.md), so a longer GOP yields segments that
/// do not start on a keyframe.
pub(crate) const MAX_SEGMENT_SECONDS: f64 = 8.0;

/// A check's outcome. Ordered from best to worst; `Skip` sorts first and
/// never decides the overall verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Skip,
    Pass,
    Warn,
    Fail,
}

/// The overall verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Warn,
    Fail,
}

impl Verdict {
    /// The worst non-skipped status; `Pass` when every check skipped.
    #[must_use]
    pub fn of(statuses: impl IntoIterator<Item = Status>) -> Self {
        match statuses.into_iter().max().unwrap_or(Status::Pass) {
            Status::Skip | Status::Pass => Self::Pass,
            Status::Warn => Self::Warn,
            Status::Fail => Self::Fail,
        }
    }
}

/// Every check, in report order. The report carries each exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckId {
    /// The main stream answers DESCRIBE/SETUP/PLAY and delivers frames.
    RtspMain,
    /// The main stream's codec, profile, frame rate and parameter sets.
    Codec,
    /// Keyframes arrive, at an interval the recorder can cut on.
    Gop,
    /// The main stream carries no B-frames.
    BFrames,
    /// A substream is given and delivers frames.
    RtspSub,
    /// Some stream can be analysed: an H.264 substream, or failing that
    /// H.264 main-stream keyframes.
    AnalysisSource,
    /// The recorder writes the main stream into chunks that read back,
    /// demux and decode.
    Record,
    /// The analysis source decodes on the CPU.
    Decode,
    /// Motion detection ran over decoded pictures.
    Motion,
    /// One inference pass ran.
    Inference,
    /// A JPEG still was encoded from a decoded picture.
    Snapshot,
    /// ONVIF `GetDeviceInformation` and the auxiliary device calls.
    OnvifDevice,
    /// An ONVIF pull-point subscription.
    OnvifEvents,
}

impl CheckId {
    /// Every check, in report order.
    pub const ALL: [Self; 13] = [
        Self::RtspMain,
        Self::Codec,
        Self::Gop,
        Self::BFrames,
        Self::RtspSub,
        Self::AnalysisSource,
        Self::Record,
        Self::Decode,
        Self::Motion,
        Self::Inference,
        Self::Snapshot,
        Self::OnvifDevice,
        Self::OnvifEvents,
    ];
}

/// One check's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub id: CheckId,
    pub status: Status,
    /// Machine-readable reasons, empty for `pass`.
    pub codes: Vec<String>,
    /// The underlying error, unredacted until the report is built.
    pub detail: Option<String>,
}

impl Check {
    fn new(id: CheckId, status: Status, codes: &[&str]) -> Self {
        Self {
            id,
            status,
            codes: codes.iter().map(|c| (*c).to_string()).collect(),
            detail: None,
        }
    }

    fn pass(id: CheckId) -> Self {
        Self::new(id, Status::Pass, &[])
    }

    fn with_detail(mut self, detail: &str) -> Self {
        self.detail = (!detail.is_empty()).then(|| detail.to_string());
        self
    }

    /// A stage that did not finish: `Skip` for a skipped one, `failed` for
    /// a failed one.
    fn from_unfinished<T>(id: CheckId, stage: &Stage<T>, failed: Status) -> Self {
        match stage {
            Stage::Skipped(code) => Self::new(id, Status::Skip, &[code]),
            Stage::Failed { code, detail } => Self::new(id, failed, &[code]).with_detail(detail),
            Stage::Done(_) => Self::pass(id),
        }
    }
}

/// The verdict and the checks it was decided on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub verdict: Verdict,
    /// One per [`CheckId::ALL`], in that order.
    pub checks: Vec<Check>,
}

/// Judge one run.
#[must_use]
pub fn assess(obs: &Observations) -> Assessment {
    let checks = vec![
        rtsp_main(obs),
        codec(obs),
        gop(obs),
        b_frames(obs),
        rtsp_sub(obs),
        analysis_source_check(obs),
        record(obs),
        decode(obs),
        motion(obs),
        inference(obs),
        snapshot(obs),
        onvif_device(obs),
        onvif_events(obs),
    ];
    Assessment {
        verdict: Verdict::of(checks.iter().map(|c| c.status)),
        checks,
    }
}

/// Which stream analysis would decode, and its codec: the substream when
/// one is given and answers, otherwise the main stream's keyframes. `None`
/// when that stream did not answer.
#[must_use]
pub fn analysis_source(obs: &Observations) -> Option<(AnalysisSource, VideoCodec)> {
    match &obs.sub {
        Some(Ok(sub)) => Some((AnalysisSource::Substream, sub.codec)),
        Some(Err(_)) => None,
        None => obs
            .main
            .as_ref()
            .ok()
            .map(|main| (AnalysisSource::MainKeyframes, main.codec)),
    }
}

fn rtsp_main(obs: &Observations) -> Check {
    match &obs.main {
        Ok(_) => Check::pass(CheckId::RtspMain),
        Err(err) => {
            Check::new(CheckId::RtspMain, Status::Fail, &["rtsp_main_failed"]).with_detail(err)
        }
    }
}

fn codec(obs: &Observations) -> Check {
    let Ok(main) = &obs.main else {
        return Check::new(CheckId::Codec, Status::Skip, &["main_unavailable"]);
    };
    let mut codes = Vec::new();
    if main.framerate.is_none() {
        codes.push("framerate_unknown");
    }
    if main.parameter_sets.is_none() {
        codes.push("parameter_sets_unclassified");
    }
    if main.codec == VideoCodec::H264 && main.bit_depth.is_some_and(|depth| depth > 8) {
        // openh264 decodes 8-bit H.264 only and there is no hardware
        // decoder to fall back on (adr/0013).
        codes.push("h264_high_bit_depth");
    }
    warn_if_any(CheckId::Codec, &codes)
}

fn gop(obs: &Observations) -> Check {
    let Ok(main) = &obs.main else {
        return Check::new(CheckId::Gop, Status::Skip, &["main_unavailable"]);
    };
    gop_of(main)
}

/// The GOP check on one stream observation.
fn gop_of(main: &StreamObservation) -> Check {
    if main.keyframes_seen == 0 {
        return Check::new(CheckId::Gop, Status::Fail, &["no_keyframes"]);
    }
    match main.keyframe_interval_seconds {
        None => Check::new(CheckId::Gop, Status::Warn, &["keyframe_interval_unknown"]),
        Some(seconds) if seconds > MAX_SEGMENT_SECONDS => Check::new(
            CheckId::Gop,
            Status::Warn,
            &["keyframe_interval_exceeds_max_segment_duration"],
        ),
        Some(_) => Check::pass(CheckId::Gop),
    }
}

fn b_frames(obs: &Observations) -> Check {
    match &obs.record {
        Stage::Done(record) if record.b_frames.present() => {
            // The recorder writes decode order with dts == pts, so
            // reordered frames are stored with the wrong presentation time.
            Check::new(CheckId::BFrames, Status::Warn, &["b_frames_present"])
        }
        Stage::Done(_) => Check::pass(CheckId::BFrames),
        Stage::Skipped(_) | Stage::Failed { .. } => {
            Check::new(CheckId::BFrames, Status::Skip, &["not_observed"])
        }
    }
}

fn rtsp_sub(obs: &Observations) -> Check {
    match &obs.sub {
        None => Check::new(CheckId::RtspSub, Status::Warn, &["substream_missing"]),
        Some(Err(err)) => {
            Check::new(CheckId::RtspSub, Status::Warn, &["rtsp_sub_failed"]).with_detail(err)
        }
        Some(Ok(_)) => Check::pass(CheckId::RtspSub),
    }
}

fn analysis_source_check(obs: &Observations) -> Check {
    let id = CheckId::AnalysisSource;
    match analysis_source(obs) {
        None => Check::new(id, Status::Warn, &["analysis_source_unavailable"]),
        Some((AnalysisSource::Substream, VideoCodec::H264)) => Check::pass(id),
        // adr/0013: analysis decodes H.264 only. An HEVC main stream is
        // recorded as passthrough; an HEVC substream analyses nothing.
        Some((AnalysisSource::Substream, VideoCodec::H265)) => {
            Check::new(id, Status::Warn, &["substream_not_h264"])
        }
        Some((AnalysisSource::MainKeyframes, VideoCodec::H264)) => {
            Check::new(id, Status::Warn, &["analysis_on_main_keyframes"])
        }
        Some((AnalysisSource::MainKeyframes, VideoCodec::H265)) => {
            Check::new(id, Status::Warn, &["analysis_impossible_main_h265"])
        }
    }
}

fn record(obs: &Observations) -> Check {
    let id = CheckId::Record;
    let Stage::Done(record) = &obs.record else {
        return Check::from_unfinished(id, &obs.record, Status::Fail);
    };
    let mut codes = Vec::new();
    if record.fragments == 0 {
        codes.push("no_fragments_recorded");
    }
    if !record.init_ok {
        codes.push("init_segment_unreadable");
    }
    if !record.errors.is_empty() || record.fragments_verified < record.fragments {
        codes.push("fragments_unreadable");
    }
    if record.decoded_pictures == Some(0) {
        codes.push("recorded_footage_undecodable");
    }
    let mut check = if codes.is_empty() {
        Check::pass(id)
    } else {
        Check::new(id, Status::Fail, &codes)
    };
    if let Some(first) = record.errors.first() {
        check = check.with_detail(first);
    }
    if check.status == Status::Pass && record.unaligned_fragments > 0 {
        // Recorded and readable, but some segments start mid-GOP and are
        // not seekable on their own.
        check = Check::new(id, Status::Warn, &["fragments_not_keyframe_aligned"]);
    }
    check
}

fn decode(obs: &Observations) -> Check {
    let id = CheckId::Decode;
    let Stage::Done(analysis) = &obs.analysis else {
        return Check::from_unfinished(id, &obs.analysis, Status::Warn);
    };
    if analysis.frames_decoded == 0 {
        Check::new(id, Status::Warn, &["decode_failed"])
    } else if analysis.decode_errors > 0 {
        Check::new(id, Status::Warn, &["decode_errors"])
    } else {
        Check::pass(id)
    }
}

fn motion(obs: &Observations) -> Check {
    let id = CheckId::Motion;
    let Stage::Done(analysis) = &obs.analysis else {
        return Check::from_unfinished(id, &obs.analysis, Status::Warn);
    };
    // The first picture only learns the background.
    if analysis.frames_sampled < 2 {
        Check::new(id, Status::Warn, &["motion_not_evaluated"])
    } else {
        Check::pass(id)
    }
}

fn inference(obs: &Observations) -> Check {
    Check::from_unfinished(CheckId::Inference, &obs.inference, Status::Warn)
}

fn snapshot(obs: &Observations) -> Check {
    let id = CheckId::Snapshot;
    let Stage::Done(analysis) = &obs.analysis else {
        return Check::from_unfinished(id, &obs.analysis, Status::Warn);
    };
    if analysis.snapshot.is_some() {
        Check::pass(id)
    } else {
        Check::new(id, Status::Warn, &["snapshot_unavailable"])
    }
}

fn onvif_device(obs: &Observations) -> Check {
    let id = CheckId::OnvifDevice;
    let Stage::Done(onvif) = &obs.onvif else {
        return Check::from_unfinished(id, &obs.onvif, Status::Warn);
    };
    let codes: Vec<&str> = onvif.device.warnings.iter().map(String::as_str).collect();
    warn_if_any(id, &codes)
}

fn onvif_events(obs: &Observations) -> Check {
    let id = CheckId::OnvifEvents;
    match &obs.onvif {
        Stage::Done(onvif) => Check::from_unfinished(id, &onvif.events, Status::Warn),
        Stage::Skipped(_) | Stage::Failed { .. } => {
            Check::new(id, Status::Skip, &["onvif_unavailable"])
        }
    }
}

fn warn_if_any(id: CheckId, codes: &[&str]) -> Check {
    if codes.is_empty() {
        Check::pass(id)
    } else {
        Check::new(id, Status::Warn, codes)
    }
}
