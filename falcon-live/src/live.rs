//! The live path (adr/0068): one camera stream's newest seconds, muxed from
//! the frames ingest delivers and held in memory. Nothing here reads or
//! writes storage or the database, so live view does not depend on what is
//! recorded, or on how.
//!
//! [`live_stream`] makes the three ends of it: a [`LiveFeed`] ingest hands
//! frames to, a [`LiveMuxer`] task that turns them into segments and parts,
//! and the [`LiveStream`] the HTTP routes serve from.

mod demand;
mod muxer;
mod playlist;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use falcon_core::CameraId;
use falcon_media::{CutConfig, PartCut};
use jiff::Timestamp;

use demand::Demand;
pub use muxer::{LiveFeed, LiveMuxer, live_stream};
pub use playlist::Reload;

/// Complete segments a playlist lists: twice the three target durations a
/// plain HLS player starts behind the live edge.
const WINDOW_SEGMENTS: usize = 6;

/// Complete segments kept. A segment stays fetchable for the length of a
/// playlist after it left it (RFC 8216 §6.2.2).
const RETAINED_SEGMENTS: usize = 2 * WINDOW_SEGMENTS;

/// The most media one stream holds, whatever its bitrate and keyframe
/// interval. Past it the oldest complete segments go early, down to
/// [`MIN_SEGMENTS`].
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;

/// Complete segments the byte bound never evicts: what a player needs to
/// play at all.
const MIN_SEGMENTS: usize = 2;

/// How long a request waits for media that is about to exist: a blocking
/// playlist reload, a hinted part. RFC 8216bis advises at most three target
/// durations.
const HOLD: Duration = Duration::from_secs(6);

/// How long the first request of an on-demand stream waits for it to start:
/// connecting, then the camera's next keyframe.
const START: Duration = Duration::from_secs(15);

/// Which of a camera's streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    /// The low-resolution substream.
    Sub,
    /// The stream that is recorded.
    Main,
}

impl StreamKind {
    /// Its name in a URL.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sub => "sub",
            Self::Main => "main",
        }
    }

    /// The kind a URL names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Sub, Self::Main]
            .into_iter()
            .find(|k| k.as_str() == name)
    }
}

/// How a live stream is served.
#[derive(Debug, Clone, Copy)]
pub struct LiveConfig {
    /// Target length of an LL-HLS part, or `None` for plain HLS.
    pub part: Option<Duration>,
    /// Mux only while someone watches, rather than always.
    pub on_demand: bool,
}

/// One initialization of the stream's decoder. A new one starts whenever
/// timestamps restart or the codec configuration changes.
struct Epoch {
    id: u64,
    init: Bytes,
}

struct LivePart {
    bytes: Bytes,
    duration: Duration,
    /// Begins with a keyframe.
    independent: bool,
}

struct LiveSegment {
    /// Media sequence number.
    msn: u64,
    epoch: Arc<Epoch>,
    /// How many decoder changes came before this segment
    /// (`EXT-X-DISCONTINUITY-SEQUENCE`).
    discontinuities: u64,
    started_at: Timestamp,
    independent: bool,
    parts: Vec<LivePart>,
    /// Set once the segment is complete.
    duration: Option<Duration>,
}

impl LiveSegment {
    fn bytes(&self) -> usize {
        self.parts.iter().map(|p| p.bytes.len()).sum()
    }
}

struct State {
    /// The decoder configuration new segments use; `None` until the stream
    /// starts, and after it went idle.
    epoch: Option<Arc<Epoch>>,
    /// Oldest first. Only the last may be incomplete.
    segments: VecDeque<LiveSegment>,
    next_msn: u64,
    next_epoch: u64,
    /// The epoch of the newest segment ever opened.
    last_epoch: Option<u64>,
    discontinuities: u64,
    /// `EXT-X-TARGETDURATION`: the cut target, raised for good by a longer
    /// segment.
    target_seconds: u64,
}

impl State {
    fn segment(&self, msn: u64) -> Option<&LiveSegment> {
        self.segments.iter().rev().find(|s| s.msn == msn)
    }

    fn open(&self) -> Option<&LiveSegment> {
        self.segments.back().filter(|s| s.duration.is_none())
    }

    /// The next part to be cut, as `(msn, index)`.
    fn next_part(&self) -> (u64, usize) {
        self.open()
            .map_or((self.next_msn, 0), |s| (s.msn, s.parts.len()))
    }

    /// Complete the open segment, if there is one, at `duration`, or at that
    /// of the parts it has.
    fn complete(&mut self, duration: Option<Duration>) {
        let Some(open) = self.segments.back_mut().filter(|s| s.duration.is_none()) else {
            return;
        };
        let duration = duration.unwrap_or_else(|| open.parts.iter().map(|p| p.duration).sum());
        open.duration = Some(duration);
        // RFC 8216 §4.4.3.1 compares the rounded duration.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rounded = duration.as_secs_f64().round() as u64;
        self.target_seconds = self.target_seconds.max(rounded);
    }

    fn evict(&mut self) {
        let mut bytes: usize = self.segments.iter().map(LiveSegment::bytes).sum();
        loop {
            let complete = self
                .segments
                .iter()
                .filter(|s| s.duration.is_some())
                .count();
            let over = complete > RETAINED_SEGMENTS
                || (bytes > MAX_STREAM_BYTES && complete > MIN_SEGMENTS);
            if !over {
                break;
            }
            let Some(gone) = self.segments.pop_front() else {
                break;
            };
            bytes -= gone.bytes();
        }
    }
}

/// One camera stream's live edge.
pub struct LiveStream {
    camera_id: CameraId,
    kind: StreamKind,
    config: LiveConfig,
    state: parking_lot::Mutex<State>,
    /// Bumped at every change of `state`, for requests waiting on it.
    progress: tokio::sync::watch::Sender<u64>,
    demand: Demand,
}

impl std::fmt::Debug for LiveStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveStream")
            .field("camera_id", &self.camera_id)
            .field("kind", &self.kind)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl LiveStream {
    fn new(camera_id: CameraId, kind: StreamKind, config: LiveConfig, now: Timestamp) -> Self {
        // A part is never longer than the segment it is cut from.
        let config = LiveConfig {
            part: config
                .part
                .map(|part| part.min(CutConfig::default().target)),
            ..config
        };
        // Numbers start at the wall clock, so a stream made again after a
        // restart continues above what a player saw of the last one: a media
        // sequence never decreases, and no URL is reused for other bytes.
        // A segment lasts at least about a second, so they never catch up.
        let origin = u64::try_from(now.as_second()).unwrap_or_default();
        Self {
            camera_id,
            kind,
            config,
            state: parking_lot::Mutex::new(State {
                epoch: None,
                segments: VecDeque::new(),
                next_msn: origin,
                next_epoch: origin,
                last_epoch: None,
                discontinuities: 0,
                target_seconds: CutConfig::default().target.as_secs(),
            }),
            progress: tokio::sync::watch::Sender::new(0),
            demand: Demand::new(config.on_demand),
        }
    }

    /// Whether the stream is served as low-latency HLS.
    #[must_use]
    pub fn low_latency(&self) -> bool {
        self.config.part.is_some()
    }

    /// Whether frames are wanted now: always, or while someone watches.
    #[must_use]
    pub fn wanted(&self) -> bool {
        self.demand.wanted()
    }

    /// Resolves once frames are wanted.
    pub async fn until_wanted(&self) {
        self.demand.until_wanted().await;
    }

    /// Resolves once nobody has asked for the stream for a while; never for
    /// one that is always on.
    pub async fn until_idle(&self) {
        self.demand.until_idle().await;
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.lock());
        self.progress.send_modify(|n| *n += 1);
    }

    /// Drop all media: nobody watches. Numbering goes on, so a player that
    /// comes back sees a later stream, not another one.
    fn clear(&self) {
        self.update(|s| {
            s.epoch = None;
            s.segments.clear();
        });
    }

    /// Start decoding afresh with `init`.
    fn begin_epoch(&self, init: Bytes) {
        self.update(|s| {
            // A segment cut off mid-way ends with the parts it has.
            s.complete(None);
            s.epoch = Some(Arc::new(Epoch {
                id: s.next_epoch,
                init,
            }));
            s.next_epoch += 1;
        });
    }

    /// Append one muxed part, opening or completing its segment as `cut`
    /// says.
    fn push_part(&self, cut: &PartCut, bytes: Bytes) {
        self.update(|s| {
            let Some(epoch) = s.epoch.clone() else {
                return;
            };
            if let Some(open) = cut.opens {
                // Counted here and not where the epoch began, which may have
                // been replaced before it had any media.
                if s.last_epoch.is_some_and(|last| last != epoch.id) {
                    s.discontinuities += 1;
                }
                s.last_epoch = Some(epoch.id);
                s.segments.push_back(LiveSegment {
                    msn: s.next_msn,
                    epoch,
                    discontinuities: s.discontinuities,
                    started_at: open.started_at,
                    independent: open.starts_on_keyframe,
                    parts: Vec::new(),
                    duration: None,
                });
                s.next_msn += 1;
            }
            let Some(segment) = s.segments.back_mut().filter(|s| s.duration.is_none()) else {
                return;
            };
            segment.parts.push(LivePart {
                bytes,
                duration: cut.duration,
                independent: cut.independent,
            });
            if cut.closes.is_some() {
                s.complete(cut.closes);
            }
            s.evict();
        });
    }

    /// Wait up to `limit` for `ready` to find what it wants.
    async fn wait<T>(&self, limit: Duration, ready: impl Fn(&State) -> Option<T>) -> Option<T> {
        self.demand.touch();
        let mut progress = self.progress.subscribe();
        tokio::time::timeout(limit, async {
            loop {
                progress.borrow_and_update();
                if let Some(found) = ready(&self.state.lock()) {
                    return Some(found);
                }
                progress.changed().await.ok()?;
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// The init segment new media decodes with, waiting for the stream to
    /// start.
    pub async fn current_init(&self) -> Option<Bytes> {
        self.wait(START, |s| s.epoch.as_ref().map(|e| e.init.clone()))
            .await
    }

    /// The init segment of epoch `id`, while anything still uses it.
    #[must_use]
    pub fn init(&self, id: u64) -> Option<Bytes> {
        self.demand.touch();
        let state = self.state.lock();
        state
            .epoch
            .iter()
            .chain(state.segments.iter().map(|s| &s.epoch))
            .find(|e| e.id == id)
            .map(|e| e.init.clone())
    }

    /// A complete segment's bytes: its parts, joined.
    #[must_use]
    pub fn segment(&self, msn: u64) -> Option<Bytes> {
        self.demand.touch();
        let parts: Vec<Bytes> = {
            let state = self.state.lock();
            let segment = state.segment(msn).filter(|s| s.duration.is_some())?;
            segment.parts.iter().map(|p| p.bytes.clone()).collect()
        };
        if let [only] = parts.as_slice() {
            return Some(only.clone());
        }
        let mut joined = BytesMut::with_capacity(parts.iter().map(Bytes::len).sum());
        for part in &parts {
            joined.extend_from_slice(part);
        }
        Some(joined.freeze())
    }

    /// One part's bytes. The part the playlist hints at is waited for; any
    /// other that is not held is `None`.
    pub async fn part(&self, msn: u64, index: usize) -> Option<Bytes> {
        if !self.low_latency() {
            return None;
        }
        self.wait(HOLD, |s| {
            if let Some(part) = s.segment(msn).and_then(|seg| seg.parts.get(index)) {
                return Some(Some(part.bytes.clone()));
            }
            // Anything but the hinted part never comes, or is gone.
            (s.next_part() != (msn, index)).then_some(None)
        })
        .await
        .flatten()
    }
}
