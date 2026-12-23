//! Frames in, segments and parts out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use falcon_core::CameraId;
use falcon_media::{
    CutConfig, FrameKind, LiveFrameSink, MediaFrame, Mp4SegmentMuxer, PartCut, SegmentCutter,
    SegmentMuxer, StreamParameters, nal,
};
use jiff::Timestamp;
use metrics::counter;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::{LiveConfig, LiveStream, StreamKind};

/// Frames buffered between ingest and the muxer: a few seconds of video with
/// audio. Muxing takes microseconds a frame, so only a stalled runtime fills
/// it.
const FEED_CAPACITY: usize = 256;

/// The live path of one camera stream: the stream, the end frames go in at,
/// and the task that muxes them.
#[must_use]
pub fn live_stream(
    camera_id: CameraId,
    kind: StreamKind,
    config: LiveConfig,
) -> (Arc<LiveStream>, LiveFeed, LiveMuxer) {
    let stream = Arc::new(LiveStream::new(camera_id, kind, config, Timestamp::now()));
    let (tx, rx) = mpsc::channel(FEED_CAPACITY);
    let rejoin = Arc::new(AtomicBool::new(false));
    let feed = LiveFeed {
        stream: stream.clone(),
        tx,
        rejoin: rejoin.clone(),
        session: parking_lot::Mutex::new(FeedSession::default()),
    };
    let muxer = LiveMuxer {
        stream: stream.clone(),
        rx,
        rejoin,
        muxer: Mp4SegmentMuxer::new(),
        session: None,
    };
    (stream, feed, muxer)
}

enum Input {
    /// Frames follow from a keyframe, coded with these parameters.
    Start(Arc<StreamParameters>),
    Frame(MediaFrame),
}

#[derive(Default)]
struct FeedSession {
    params: Option<Arc<StreamParameters>>,
    /// The muxer has been given a start and every frame since.
    joined: bool,
}

/// Where ingest hands frames in. Costs a flag check per frame while nobody
/// watches an on-demand stream.
pub struct LiveFeed {
    stream: Arc<LiveStream>,
    tx: mpsc::Sender<Input>,
    /// Set by the muxer when it dropped its session: frames alone are of no
    /// use to it until the next start.
    rejoin: Arc<AtomicBool>,
    session: parking_lot::Mutex<FeedSession>,
}

impl std::fmt::Debug for LiveFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveFeed")
            .field("stream", &self.stream)
            .finish_non_exhaustive()
    }
}

impl LiveFrameSink for LiveFeed {
    fn session_started(&self, params: &StreamParameters) {
        *self.session.lock() = FeedSession {
            params: Some(Arc::new(params.clone())),
            joined: false,
        };
    }

    fn frame(&self, frame: &MediaFrame) {
        let mut session = self.session.lock();
        if !self.stream.wanted() {
            session.joined = false;
            return;
        }
        if self.rejoin.swap(false, Ordering::AcqRel) {
            session.joined = false;
        }
        if !session.joined {
            // Decoding starts at a keyframe, with a decoder configuration.
            let (true, FrameKind::Video(_), Some(params)) =
                (frame.is_keyframe, frame.kind, session.params.clone())
            else {
                return;
            };
            session.joined = self.tx.try_send(Input::Start(params)).is_ok();
        }
        if session.joined && self.tx.try_send(Input::Frame(frame.clone())).is_err() {
            // What follows a lost frame does not decode, so the stream
            // starts again at the next keyframe.
            session.joined = false;
            counter!("falcon_live_feed_overruns_total",
                "camera" => self.stream.camera_id.to_string(),
                "stream" => self.stream.kind.as_str())
            .increment(1);
        }
    }
}

struct MuxSession {
    params: StreamParameters,
    cutter: SegmentCutter,
    /// PTS of the last video frame, and how long after the one before.
    last_pts: Option<Duration>,
    interval: Option<Duration>,
}

impl MuxSession {
    /// What the cutter still buffers, as the last cut of this session.
    /// `next` is when the frame that ends it plays, where one does on the
    /// same clock; audio from then on stays buffered.
    fn drain(&mut self, next: Option<Duration>) -> Option<PartCut> {
        let mut cut = match next {
            Some(next) => self.cutter.drain_before(next),
            None => self.cutter.drain(),
        }?;
        // The cutter ends the cut where its last frame starts. That frame
        // plays for as long as the one before it, or until the next. Capped,
        // as either may be a stall.
        let until_next = self
            .last_pts
            .zip(next)
            .map(|(last, next)| next.saturating_sub(last));
        let shown = self
            .interval
            .into_iter()
            .chain(until_next)
            .min()
            .unwrap_or_default()
            .min(CutConfig::default().target);
        cut.duration += shown;
        cut.closes = cut.closes.map(|segment| segment + shown);
        // A lone frame of unknown length is nothing to play.
        (!cut.duration.is_zero()).then_some(cut)
    }
}

/// Muxes a [`LiveFeed`]'s frames into its [`LiveStream`].
pub struct LiveMuxer {
    stream: Arc<LiveStream>,
    rx: mpsc::Receiver<Input>,
    rejoin: Arc<AtomicBool>,
    muxer: Mp4SegmentMuxer,
    session: Option<MuxSession>,
}

impl std::fmt::Debug for LiveMuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveMuxer")
            .field("stream", &self.stream)
            .finish_non_exhaustive()
    }
}

impl LiveMuxer {
    /// Mux until `cancel` fires or the feed is dropped. May be called again
    /// after a call that did not finish.
    pub async fn run(&mut self, cancel: CancellationToken) {
        loop {
            // Media held for viewers that left is dropped.
            let held = self.session.is_some();
            let stream = self.stream.clone();
            tokio::select! {
                () = cancel.cancelled() => return,
                () = stream.until_idle(), if held => {
                    self.session = None;
                    self.stream.clear();
                    self.rejoin.store(true, Ordering::Release);
                }
                input = self.rx.recv() => match input {
                    Some(Input::Start(params)) => self.start(params.as_ref().clone(), None).await,
                    Some(Input::Frame(frame)) => self.frame(frame).await,
                    None => return,
                },
            }
        }
    }

    /// Begin an epoch with `params`, serving what the last one still
    /// buffers. `next` is the PTS of the frame it begins with, if the
    /// camera's clock goes on.
    async fn start(&mut self, params: StreamParameters, next: Option<Duration>) {
        let mut last = self.session.take();
        if let Some(last) = &mut last
            && let Some(cut) = last.drain(next)
        {
            self.push(&last.params, &cut).await;
        }
        match self.muxer.init_segment(&params).await {
            Ok(init) => {
                self.stream.begin_epoch(init);
                // On the same clock the cutter goes on, as audio it holds
                // may belong to the new epoch.
                let cutter = last.filter(|_| next.is_some()).map_or_else(
                    || {
                        SegmentCutter::new(CutConfig {
                            part: self.stream.config.part,
                            ..CutConfig::default()
                        })
                    },
                    |last| last.cutter,
                );
                self.session = Some(MuxSession {
                    params,
                    cutter,
                    last_pts: None,
                    interval: None,
                });
            }
            Err(e) => {
                warn!(camera_id = %self.stream.camera_id, error = %e,
                    "live stream has no usable codec configuration");
            }
        }
    }

    /// Mux `cut` and serve it.
    async fn push(&self, params: &StreamParameters, cut: &PartCut) {
        let muxed = self
            .muxer
            .build_part(params, &cut.frames, cut.duration, cut.opens.is_some())
            .await;
        match muxed {
            Ok(bytes) => self.stream.push_part(cut, bytes),
            Err(e) => {
                warn!(camera_id = %self.stream.camera_id, error = %e, "live part not muxed");
            }
        }
    }

    async fn frame(&mut self, frame: MediaFrame) {
        let Some(session) = &mut self.session else {
            return;
        };
        let FrameKind::Video(codec) = frame.kind else {
            session.cutter.push_audio(frame);
            return;
        };
        // New in-band parameter sets are a new decoder configuration, as in
        // the recorder.
        if frame.is_keyframe
            && let Some(sets) = nal::extract_inband_parameter_sets(codec, &frame.payload)
            && !session.params.codec_config_eq(&sets)
        {
            debug!(camera_id = %self.stream.camera_id, "live stream changed codec configuration");
            let params = StreamParameters {
                vps: sets.vps,
                sps: sets.sps,
                pps: sets.pps,
                width: None,
                height: None,
                ..session.params.clone()
            };
            self.start(params, Some(frame.pts)).await;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        session.interval = session
            .last_pts
            .map(|last| frame.pts.saturating_sub(last))
            .or(session.interval);
        session.last_pts = Some(frame.pts);
        let cut = session.cutter.push(frame, false);
        if let (Some(cut), Some(session)) = (cut, &self.session) {
            self.push(&session.params, &cut).await;
        }
    }
}
