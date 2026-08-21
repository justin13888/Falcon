//! Camera ingest trait + implementations.
//!
//! The trait is the only contract the recorder / CV pipeline see; concrete
//! implementations are picked at startup by `falcon-server` based on the
//! camera's URL scheme. Test code uses [`SyntheticCameraIngest`].

use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use chrono::Utc;
use falcon_core::{CameraConfig, CameraId, IngestConfig, RtspTransport};
use futures::{Stream, StreamExt as _};
use h264_reader::nal::{NalHeader, UnitType};
use metrics::counter;
use retina::client::{Credentials, PlayOptions, Session, SessionOptions, SetupOptions, Transport};
use retina::codec::{CodecItem, ParametersRef, VideoParameters};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, instrument, warn};
use url::Url;

use crate::error::StreamError;
use crate::frame::{FrameKind, MediaFrame, StreamParameters, VideoCodec};

/// Stream of media frames from a single camera. Returned by
/// [`CameraIngest::start`].
pub type FrameStream =
    std::pin::Pin<Box<dyn Stream<Item = Result<MediaFrame, StreamError>> + Send>>;

/// Source of media for one camera.
///
/// Implementations are typically constructed lazily: the constructor records
/// the URL + credentials and `start` opens the actual connection. This lets
/// the supervisor restart a misbehaving camera without re-resolving config.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait CameraIngest: Send + Sync + 'static {
    /// The camera this ingest is bound to. Returned for tracing context.
    fn camera_id(&self) -> CameraId;

    /// Open the source and return its parameters (codecs, resolution) plus
    /// a stream of frames. The stream ends when the upstream disconnects.
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError>;
}

// ---------------------------------------------------------------------------
// Synthetic camera ingest (used for tests + dev-noauth runs).
// ---------------------------------------------------------------------------

/// In-memory ingest that emits a configurable cadence of synthetic NALs.
///
/// Each emitted "frame" is 11 bytes: the 4-byte Annex-B start code
/// `0x00000001`, the ASCII bytes `NAL`, then the 4-byte big-endian sequence
/// number (see `synthetic_nal`); every Nth frame is marked as a keyframe
/// (the recorder cuts segments on those).
#[derive(Debug, Clone)]
pub struct SyntheticCameraIngest {
    camera_id: CameraId,
    keyframe_every: u32,
    frame_interval: Duration,
    total_frames: u32,
    width: u32,
    height: u32,
}

impl SyntheticCameraIngest {
    #[must_use]
    pub fn new(camera_id: CameraId) -> Self {
        Self {
            camera_id,
            keyframe_every: 30,
            frame_interval: Duration::from_millis(33),
            total_frames: u32::MAX,
            width: 640,
            height: 480,
        }
    }

    /// One keyframe every `n` frames.
    #[must_use]
    pub fn with_keyframe_every(mut self, n: u32) -> Self {
        self.keyframe_every = n.max(1);
        self
    }

    /// Time between emitted frames.
    #[must_use]
    pub fn with_frame_interval(mut self, dur: Duration) -> Self {
        self.frame_interval = dur;
        self
    }

    /// Stop after `n` frames. Useful in tests so the stream is finite.
    #[must_use]
    pub fn with_total_frames(mut self, n: u32) -> Self {
        self.total_frames = n;
        self
    }
}

#[async_trait]
impl CameraIngest for SyntheticCameraIngest {
    fn camera_id(&self) -> CameraId {
        self.camera_id
    }

    #[instrument(skip(self), fields(camera_id = %self.camera_id))]
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError> {
        debug!("starting synthetic camera ingest");
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1f,
            ])],
            pps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
            ])],
            vps: Vec::new(),
            width: Some(self.width),
            height: Some(self.height),
            // Full-precision seconds, guarded: `as_millis()` truncates sub-ms
            // intervals to 0 and a zero interval would still divide to `inf`.
            framerate: (self.frame_interval > Duration::ZERO)
                .then(|| 1.0 / self.frame_interval.as_secs_f32()),
        };

        let (tx, rx) = mpsc::channel::<Result<MediaFrame, StreamError>>(64);
        let keyframe_every = self.keyframe_every;
        let interval = self.frame_interval;
        let total = self.total_frames;
        tokio::spawn(async move {
            let mut sequence: u32 = 0;
            let start = std::time::Instant::now();
            while sequence < total {
                let now = std::time::Instant::now();
                let pts = now.saturating_duration_since(start);
                let payload = synthetic_nal(sequence);
                let frame = MediaFrame {
                    payload,
                    kind: FrameKind::Video(VideoCodec::H264),
                    pts,
                    dts: pts,
                    is_keyframe: sequence % keyframe_every == 0,
                    received_at: Utc::now(),
                };
                if tx.send(Ok(frame)).await.is_err() {
                    break;
                }
                sequence = sequence.saturating_add(1);
                tokio::time::sleep(interval).await;
            }
        });

        let stream = ReceiverStream::new(rx);
        Ok((params, Box::pin(stream)))
    }
}

fn synthetic_nal(sequence: u32) -> Bytes {
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]); // Annex-B start code
    buf.extend_from_slice(b"NAL");
    buf.extend_from_slice(&sequence.to_be_bytes());
    Bytes::from(buf)
}

// ---------------------------------------------------------------------------
// Retina RTSP camera ingest (production ingest for `rtsp://` cameras).
// ---------------------------------------------------------------------------

/// User-Agent sent on every RTSP request.
const USER_AGENT: &str = "falcon";

/// Production ingest for `rtsp://` cameras, built on the pure-Rust `retina`
/// RTSP/RTP client (stream/ingest.md D2). Constructed lazily: `new` captures
/// URL, credentials, and transport; no I/O happens until [`start`], which runs
/// exactly one DESCRIBE/SETUP/PLAY attempt and never retries internally —
/// reconnection is the [supervisor](crate::supervisor)'s job (D4).
///
/// [`start`]: RetinaCameraIngest::start
#[derive(Debug, Clone)]
pub struct RetinaCameraIngest {
    camera_id: CameraId,
    url: Url,
    username: Option<String>,
    /// Name of the env var holding the password (the password never sits in
    /// config); resolved at `start` time.
    password_env: Option<String>,
    transport: RtspTransport,
    /// Timeouts + invalid-frame budget ([configuration] `[ingest]`).
    ingest_cfg: IngestConfig,
}

impl RetinaCameraIngest {
    /// Capture the camera's URL, credentials, and transport. No connection is
    /// opened until [`RetinaCameraIngest::start`].
    #[must_use]
    pub fn new(camera_id: CameraId, config: &CameraConfig) -> Self {
        Self {
            camera_id,
            url: config.url.clone(),
            username: config.username.clone(),
            password_env: config.password_env.clone(),
            transport: config.transport,
            ingest_cfg: IngestConfig::default(),
        }
    }

    /// Override the global `[ingest]` tuning (timeouts, invalid-frame
    /// budget). The constructor defaults match the config defaults.
    #[must_use]
    pub fn with_ingest_config(mut self, cfg: IngestConfig) -> Self {
        self.ingest_cfg = cfg;
        self
    }

    /// Resolve credentials, reading the password from the env var named by
    /// `password_env`. `Ok(None)` means anonymous. A missing/unreadable env var
    /// is a `StreamError::Ingest` (stream/ingest.md: credentials at `start`).
    fn resolve_credentials(&self) -> Result<Option<Credentials>, StreamError> {
        build_credentials(
            self.username.as_deref(),
            self.password_env.as_deref(),
            |key| std::env::var(key).ok(),
        )
    }

    /// Map `cameras.*.transport` to the retina RTP transport (D: default TCP
    /// interleaved; UDP is LAN-only).
    fn retina_transport(&self) -> Transport {
        match self.transport {
            RtspTransport::Tcp => Transport::Tcp(Default::default()),
            RtspTransport::Udp => Transport::Udp(Default::default()),
        }
    }
}

#[async_trait]
impl CameraIngest for RetinaCameraIngest {
    fn camera_id(&self) -> CameraId {
        self.camera_id
    }

    #[instrument(skip(self), fields(camera_id = %self.camera_id, url = %self.url))]
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError> {
        debug!("starting retina RTSP ingest");
        let creds = self.resolve_credentials()?;
        // Each RTSP setup phase gets its own `ingest.connect_timeout` budget:
        // a camera that accepts TCP but never answers a request would
        // otherwise hang this attempt until the OS gave up. On expiry the
        // supervisor sees an ordinary error and retries with backoff.
        let connect_timeout = self.ingest_cfg.connect_timeout;

        let session_opts = SessionOptions::default()
            .creds(creds)
            .user_agent(USER_AGENT.to_string());
        let mut session = tokio::time::timeout(
            connect_timeout,
            Session::describe(self.url.clone(), session_opts),
        )
        .await
        .map_err(|_| timeout_error(self.camera_id, "describe", connect_timeout))?
        .map_err(|e| map_stream_error(&e))?;

        // Select the first H.264 video stream; audio/H.265 are out of scope (D3).
        let video_i = session
            .streams()
            .iter()
            .position(|s| s.media() == "video" && s.encoding_name() == "h264")
            .ok_or_else(|| {
                StreamError::Ingest("no H.264 video stream in RTSP session".to_string())
            })?;

        tokio::time::timeout(
            connect_timeout,
            session.setup(
                video_i,
                SetupOptions::default().transport(self.retina_transport()),
            ),
        )
        .await
        .map_err(|_| timeout_error(self.camera_id, "setup", connect_timeout))?
        .map_err(|e| map_stream_error(&e))?;

        // Parameters come from the SDP (sprop-parameter-sets), available after
        // DESCRIBE. If a camera only sends them in-band they are filled from the
        // first keyframe by later stages; here we surface what the session knows.
        let params = match session.streams()[video_i].parameters() {
            Some(ParametersRef::Video(vp)) => stream_parameters_from_video(vp),
            _ => {
                warn!("RTSP session exposed no video parameters at setup");
                StreamParameters {
                    video_codec: Some(VideoCodec::H264),
                    ..StreamParameters::default()
                }
            }
        };

        let playing = tokio::time::timeout(connect_timeout, session.play(PlayOptions::default()))
            .await
            .map_err(|_| timeout_error(self.camera_id, "play", connect_timeout))?
            .map_err(|e| map_stream_error(&e))?;
        let demuxed = playing.demuxed().map_err(|e| map_stream_error(&e))?;

        let camera_id = self.camera_id;
        let read_timeout = self.ingest_cfg.read_timeout;
        let max_invalid = self.ingest_cfg.max_consecutive_invalid_frames;
        let frames = async_stream::stream! {
            futures::pin_mut!(demuxed);
            // pts/dts are normalized to the first frame's timestamp.
            let mut first_secs: Option<f64> = None;
            let mut invalid_gate = InvalidFrameGate::new(max_invalid);
            loop {
                // Bound the silence between frames: a camera that keeps the
                // TCP session open but stops sending (half-open connection,
                // firewall state loss) is otherwise indistinguishable from a
                // quiet stream. Dropping the `next()` future on expiry is
                // safe — retina's stream is poll-based and re-pollable.
                let item = match tokio::time::timeout(read_timeout, demuxed.next()).await {
                    Ok(Some(item)) => item,
                    // `None`: clean teardown by the camera. Ending the stream
                    // lets the supervisor reconnect with backoff (D4).
                    Ok(None) => return,
                    Err(_) => {
                        yield Err(timeout_error(camera_id, "read", read_timeout));
                        return;
                    }
                };
                match item {
                    Ok(CodecItem::VideoFrame(vf)) if vf.stream_id() == video_i => {
                        // A malformed access unit is skipped, not fatal: one
                        // corrupt frame costs one frame, while a session
                        // teardown costs a reconnect and a recording
                        // rollover. Only `max_consecutive_invalid_frames` in
                        // a row (a dead stream, not a glitch) tears down.
                        let payload = match avc_to_annex_b(vf.data()) {
                            Ok(p) => p,
                            Err(e) => {
                                counter!("falcon_ingest_invalid_frames_total",
                                    "camera" => camera_id.to_string())
                                .increment(1);
                                match invalid_gate.on_invalid() {
                                    InvalidFrameVerdict::Skip => {
                                        warn!(camera_id = %camera_id, error = %e,
                                            consecutive = invalid_gate.consecutive,
                                            "skipping malformed access unit");
                                        continue;
                                    }
                                    InvalidFrameVerdict::Teardown => {
                                        warn!(camera_id = %camera_id, error = %e,
                                            consecutive = invalid_gate.consecutive,
                                            "too many consecutive malformed access units; \
                                             tearing down session \
                                             (ingest.max_consecutive_invalid_frames)");
                                        yield Err(e);
                                        return;
                                    }
                                }
                            }
                        };
                        invalid_gate.on_valid();
                        let is_keyframe = access_unit_is_keyframe(&payload);
                        let secs = vf.timestamp().elapsed_secs();
                        let rel = match first_secs {
                            Some(f) => (secs - f).max(0.0),
                            None => {
                                first_secs = Some(secs);
                                0.0
                            }
                        };
                        let pts = Duration::from_secs_f64(rel);
                        yield Ok(MediaFrame {
                            payload,
                            kind: FrameKind::Video(VideoCodec::H264),
                            pts,
                            // No B-frames from these cameras: dts == pts (A2).
                            dts: pts,
                            is_keyframe,
                            received_at: Utc::now(),
                        });
                    }
                    // Audio and other codecs are ignored (D3).
                    Ok(_) => continue,
                    Err(e) => {
                        yield Err(map_stream_error(&e));
                        return;
                    }
                }
            }
        };

        Ok((params, Box::pin(frames)))
    }
}

/// Build [`StreamParameters`] from retina's H.264 [`VideoParameters`]. SPS/PPS
/// are extracted from the AVCDecoderConfigurationRecord (`extra_data`) and
/// re-framed as Annex-B; width/height/framerate come from the SPS as parsed by
/// retina via `h264-reader`.
fn stream_parameters_from_video(vp: &VideoParameters) -> StreamParameters {
    let (sps, pps) = parse_avcc_parameter_sets(vp.extra_data());
    let (width, height) = vp.pixel_dimensions();
    // retina reports the frame *period* as `(numerator, denominator)` seconds,
    // so fps = denominator / numerator.
    let framerate = vp.frame_rate().and_then(|(num, den)| {
        if num == 0 {
            None
        } else {
            Some(den as f32 / num as f32)
        }
    });
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps,
        pps,
        vps: Vec::new(),
        width: Some(width),
        height: Some(height),
        framerate,
    }
}

/// Verdict of [`InvalidFrameGate::on_invalid`].
#[derive(Debug, PartialEq, Eq)]
enum InvalidFrameVerdict {
    /// Drop the frame and keep the session alive.
    Skip,
    /// Consecutive-failure budget exhausted: tear the session down so the
    /// supervisor reconnects with backoff.
    Teardown,
}

/// Bounded tolerance for malformed access units ([stream/ingest] Design).
///
/// A single corrupt frame (RTP loss, camera glitch) is not worth a full
/// session teardown + reconnect; a stream that is *only* corrupt frames is
/// dead and must restart. The gate skips invalid frames until `max`
/// consecutive failures, and any valid frame resets the run.
struct InvalidFrameGate {
    max: u32,
    consecutive: u32,
}

impl InvalidFrameGate {
    fn new(max: u32) -> Self {
        Self {
            max,
            consecutive: 0,
        }
    }

    fn on_invalid(&mut self) -> InvalidFrameVerdict {
        self.consecutive = self.consecutive.saturating_add(1);
        if self.consecutive >= self.max {
            InvalidFrameVerdict::Teardown
        } else {
            InvalidFrameVerdict::Skip
        }
    }

    fn on_valid(&mut self) {
        self.consecutive = 0;
    }
}

/// Construct a `StreamError::Timeout` and count it under
/// `falcon_ingest_timeouts_total{camera, phase}` — every ingest timeout is
/// observable, whichever phase it hit.
fn timeout_error(camera_id: CameraId, phase: &'static str, after: Duration) -> StreamError {
    counter!("falcon_ingest_timeouts_total",
        "camera" => camera_id.to_string(), "phase" => phase)
    .increment(1);
    warn!(camera_id = %camera_id, phase, ?after,
        "rtsp ingest timed out (tune ingest.connect_timeout / ingest.read_timeout)");
    StreamError::Timeout { phase, after }
}

/// Map a retina error to the crate error taxonomy. Connection-loss shapes
/// become `Disconnected`; everything else `Rtsp`. The supervisor treats both
/// as "reconnect with backoff", so this split is diagnostic only.
///
/// Classification prefers structure over prose: the error's `source()` chain
/// is walked for an `std::io::Error` first (transport-level loss), and only
/// when no io source exists does it fall back to substring-matching the
/// rendered message (retina hides its error internals).
fn map_stream_error(err: &retina::Error) -> StreamError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            return StreamError::Disconnected(format!("io error ({:?}): {err}", io.kind()));
        }
        source = s.source();
    }
    let msg = err.to_string();
    if message_indicates_disconnect(&msg) {
        StreamError::Disconnected(msg)
    } else {
        StreamError::Rtsp(msg)
    }
}

/// Substring fallback for [`map_stream_error`] when no io source is exposed.
fn message_indicates_disconnect(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("timeout")
        || lower.contains("reset")
        || lower.contains("closed")
        || lower.contains("broken pipe")
        || lower.contains("eof")
        || lower.contains("end of file")
        || lower.contains("connection")
}

/// Resolve camera credentials from a username and the env var named by
/// `password_env`, using `lookup` to read the environment (injectable so the
/// logic is testable without mutating process env). `Ok(None)` is anonymous; a
/// missing password env var is a `StreamError::Ingest` (stream/ingest.md:
/// credentials resolved at `start`, password never in config).
fn build_credentials(
    username: Option<&str>,
    password_env: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<Credentials>, StreamError> {
    match (username, password_env) {
        (Some(username), Some(env_key)) => {
            let password = lookup(env_key).ok_or_else(|| {
                StreamError::Ingest(format!(
                    "camera password env var `{env_key}` is unset or unreadable"
                ))
            })?;
            Ok(Some(Credentials {
                username: username.to_string(),
                password,
            }))
        }
        // Rejected by config validation, but handled defensively.
        (Some(_), None) => Err(StreamError::Ingest(
            "camera username set without password_env".to_string(),
        )),
        _ => Ok(None),
    }
}

/// Prefix a bare NAL with the 4-byte Annex-B start code.
fn annex_b_framed(nal: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(nal.len() + 4);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    out.extend_from_slice(nal);
    out.freeze()
}

/// Convert one AVC-format access unit (each NAL a 4-byte big-endian length
/// followed by its bytes — retina's `VideoFrame::data()` form) into a single
/// Annex-B buffer with `0x00000001` start codes (frame contract D1).
fn avc_to_annex_b(avc: &[u8]) -> Result<Bytes, StreamError> {
    let mut out = BytesMut::with_capacity(avc.len() + 16);
    let mut i = 0usize;
    while i + 4 <= avc.len() {
        let len = u32::from_be_bytes([avc[i], avc[i + 1], avc[i + 2], avc[i + 3]]) as usize;
        i += 4;
        let end =
            i.checked_add(len)
                .filter(|&e| e <= avc.len())
                .ok_or(StreamError::InvalidFrame(
                    "AVC NAL length exceeds access unit",
                ))?;
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&avc[i..end]);
        i = end;
    }
    if i != avc.len() {
        return Err(StreamError::InvalidFrame(
            "trailing bytes in AVC access unit",
        ));
    }
    Ok(out.freeze())
}

/// Collect in-band SPS (NAL 7) and PPS (NAL 8) units from an Annex-B access
/// unit, each re-framed with a 4-byte start code (the `StreamParameters`
/// form, so they compare byte-exact against SDP-derived sets). Returns
/// `None` unless at least one of *each* is present — only a complete codec
/// configuration can be compared meaningfully
/// ([recording](../../docs/stream/recording.md) parameter rollover).
pub(crate) fn extract_inband_parameter_sets(annex_b: &[u8]) -> Option<(Vec<Bytes>, Vec<Bytes>)> {
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    for nal in AnnexBNals::new(annex_b) {
        // `AnnexBNals` leaves the leading zero of a following 4-byte start
        // code attached to the previous NAL. A valid SPS/PPS never ends in
        // 0x00 (the RBSP stop bit makes the final byte non-zero), so trailing
        // zeros are framing residue — trim them or byte-comparison against
        // SDP-derived sets would spuriously differ.
        let nal = trim_trailing_zeros(nal);
        let Some(&hdr) = nal.first() else { continue };
        match NalHeader::new(hdr).ok().map(|h| h.nal_unit_type()) {
            Some(UnitType::SeqParameterSet) => sps.push(annex_b_framed(nal)),
            Some(UnitType::PicParameterSet) => pps.push(annex_b_framed(nal)),
            _ => {}
        }
    }
    (!sps.is_empty() && !pps.is_empty()).then_some((sps, pps))
}

/// Strip trailing `0x00` bytes (4-byte start-code residue; see
/// [`extract_inband_parameter_sets`]).
fn trim_trailing_zeros(nal: &[u8]) -> &[u8] {
    let end = nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    nal.get(..end).unwrap_or(nal)
}

/// True if an Annex-B access unit contains an IDR slice (H.264 NAL type 5),
/// i.e. is a keyframe. The NAL type is read from each NAL header via
/// `h264-reader` rather than guessed from RTP markers (D3).
fn access_unit_is_keyframe(annex_b: &[u8]) -> bool {
    AnnexBNals::new(annex_b).any(|nal| {
        nal.first().is_some_and(|&hdr| {
            NalHeader::new(hdr)
                .is_ok_and(|h| h.nal_unit_type() == UnitType::SliceLayerWithoutPartitioningIdr)
        })
    })
}

/// Iterator over the NAL units of an Annex-B byte stream. Each yielded slice is
/// one NAL (header byte first), start code stripped. Handles both 3- and
/// 4-byte start codes; trailing zero bytes of a NAL are harmless for the
/// header-only reads we do.
struct AnnexBNals<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> AnnexBNals<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Index just past the next `00 00 01` sequence at or after `from`, i.e. the
    /// first byte of the following NAL.
    fn next_nal_start(data: &[u8], from: usize) -> Option<usize> {
        let mut i = from;
        while i + 3 <= data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                return Some(i + 3);
            }
            i += 1;
        }
        None
    }
}

impl<'a> Iterator for AnnexBNals<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let start = Self::next_nal_start(self.data, self.pos)?;
        let end = Self::next_nal_start(self.data, start)
            // Back up over the following start code (`00 00 01`).
            .map_or(self.data.len(), |next| next - 3);
        self.pos = end;
        Some(&self.data[start..end])
    }
}

/// Extract SPS and PPS NAL units from an AVCDecoderConfigurationRecord
/// (ISO/IEC 14496-15 §5.2.4.1) and return each Annex-B framed. Malformed input
/// yields whatever was parsed before the defect rather than erroring — the
/// muxer degrades gracefully on missing parameter sets.
fn parse_avcc_parameter_sets(extra: &[u8]) -> (Vec<Bytes>, Vec<Bytes>) {
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    // configurationVersion(1) profile(1) compat(1) level(1) lengthSizeMinusOne(1)
    // numSPS(1) => at least 6 bytes, version must be 1.
    if extra.len() < 6 || extra[0] != 1 {
        return (sps, pps);
    }
    let mut i = 5;
    let num_sps = (extra[i] & 0x1f) as usize;
    i += 1;
    for _ in 0..num_sps {
        match read_length_prefixed(extra, i) {
            Some((nal, next)) => {
                sps.push(annex_b_framed(nal));
                i = next;
            }
            None => return (sps, pps),
        }
    }
    if i >= extra.len() {
        return (sps, pps);
    }
    let num_pps = extra[i] as usize;
    i += 1;
    for _ in 0..num_pps {
        match read_length_prefixed(extra, i) {
            Some((nal, next)) => {
                pps.push(annex_b_framed(nal));
                i = next;
            }
            None => break,
        }
    }
    (sps, pps)
}

/// Read a 2-byte big-endian length-prefixed slice at `i`, returning the slice
/// and the index past it. `None` if the buffer is too short.
fn read_length_prefixed(buf: &[u8], i: usize) -> Option<(&[u8], usize)> {
    let len = u16::from_be_bytes([*buf.get(i)?, *buf.get(i + 1)?]) as usize;
    let start = i + 2;
    let end = start.checked_add(len).filter(|&e| e <= buf.len())?;
    Some((&buf[start..end], end))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn synthetic_emits_finite_frames() {
        let ingest = SyntheticCameraIngest::new(CameraId::new())
            .with_frame_interval(Duration::from_millis(1))
            .with_total_frames(10);
        let (params, mut stream) = ingest.start().await.unwrap();
        assert_eq!(params.video_codec, Some(VideoCodec::H264));
        let mut seen = 0;
        while let Some(Ok(f)) = stream.next().await {
            assert!(matches!(f.kind, FrameKind::Video(VideoCodec::H264)));
            seen += 1;
        }
        assert_eq!(seen, 10);
    }

    /// A sub-millisecond frame interval must not produce a degenerate
    /// synthetic framerate: `1000.0 / as_millis()` divided by zero to `inf`.
    #[tokio::test]
    async fn synthetic_framerate_is_finite_for_sub_ms_interval() {
        let ingest = SyntheticCameraIngest::new(CameraId::new())
            .with_frame_interval(Duration::from_micros(500))
            .with_total_frames(1);
        let (params, _stream) = ingest.start().await.unwrap();
        // Framerate must be advertised for a positive interval.
        let framerate = params.framerate.unwrap();
        assert!(
            framerate.is_finite() && framerate > 0.0,
            "sub-ms interval must yield a finite positive framerate, got {framerate}"
        );
        assert!((framerate - 2000.0).abs() < 1.0, "500µs ≈ 2000 fps");
    }

    #[tokio::test]
    async fn keyframes_at_expected_cadence() {
        let ingest = SyntheticCameraIngest::new(CameraId::new())
            .with_frame_interval(Duration::from_millis(1))
            .with_keyframe_every(5)
            .with_total_frames(20);
        let (_, mut stream) = ingest.start().await.unwrap();
        let mut keyframes = 0u32;
        while let Some(Ok(f)) = stream.next().await {
            if f.is_keyframe {
                keyframes += 1;
            }
        }
        // Frames 0, 5, 10, 15 => 4 keyframes.
        assert_eq!(keyframes, 4);
    }

    // --- Retina ingest helpers ------------------------------------------------

    /// Build a NAL header byte for a given NAL unit type (nal_ref_idc = 3).
    fn nal_header(unit_type: u8) -> u8 {
        0x60 | (unit_type & 0x1f)
    }

    /// Annex-B: `00 00 00 01` start code + payload.
    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(nal);
        }
        out
    }

    fn camera_config(url: &str) -> CameraConfig {
        CameraConfig {
            id: CameraId::new(),
            name: "test".to_string(),
            url: Url::parse(url).expect("valid url"),
            username: None,
            password_env: None,
            transport: RtspTransport::Tcp,
            segment_duration_seconds: 4.0,
            retention_days: 7,
            motion_gating: false,
            detection_enabled: false,
            face_enabled: false,
        }
    }

    #[test]
    fn keyframe_detected_from_idr_nal() {
        // Access unit with SPS(7), PPS(8), and an IDR slice(5) => keyframe.
        let au = annexb(&[
            &[nal_header(7), 0x42, 0x00, 0x1f],
            &[nal_header(8), 0xce, 0x3c, 0x80],
            &[nal_header(5), 0x88, 0x84, 0x00],
        ]);
        assert!(access_unit_is_keyframe(&au));
    }

    #[test]
    fn non_keyframe_has_no_idr_nal() {
        // A non-IDR slice(1) only => not a keyframe.
        let au = annexb(&[&[nal_header(1), 0x9a, 0x00]]);
        assert!(!access_unit_is_keyframe(&au));
    }

    #[test]
    fn keyframe_detection_handles_three_byte_start_codes() {
        // Mixed 3-byte (`00 00 01`) and 4-byte start codes.
        let mut au = vec![0x00, 0x00, 0x01, nal_header(6), 0xaa]; // SEI, 3-byte
        au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, nal_header(5), 0xbb]); // IDR, 4-byte
        assert!(access_unit_is_keyframe(&au));
    }

    #[test]
    fn avc_access_unit_converts_to_annex_b() {
        // Two length-prefixed NALs: a 2-byte and a 3-byte NAL.
        let avc = [
            0x00, 0x00, 0x00, 0x02, 0xaa, 0xbb, // len=2
            0x00, 0x00, 0x00, 0x03, 0x05, 0x06, 0x07, // len=3
        ];
        let out = avc_to_annex_b(&avc).expect("well-formed AVC");
        assert_eq!(
            &out[..],
            &[
                0x00, 0x00, 0x00, 0x01, 0xaa, 0xbb, // NAL 1
                0x00, 0x00, 0x00, 0x01, 0x05, 0x06, 0x07, // NAL 2
            ]
        );
    }

    #[test]
    fn avc_conversion_flags_keyframe_end_to_end() {
        // An IDR NAL (type 5) in AVC form must round-trip to a detected keyframe.
        let idr = [nal_header(5), 0x88, 0x84];
        let mut avc = (idr.len() as u32).to_be_bytes().to_vec();
        avc.extend_from_slice(&idr);
        let annex_b = avc_to_annex_b(&avc).expect("well-formed AVC");
        assert!(access_unit_is_keyframe(&annex_b));
    }

    #[test]
    fn avc_conversion_rejects_overlong_length() {
        // Declared length (100) exceeds the buffer.
        let avc = [0x00, 0x00, 0x00, 0x64, 0xaa, 0xbb];
        assert!(matches!(
            avc_to_annex_b(&avc),
            Err(StreamError::InvalidFrame(_))
        ));
    }

    #[test]
    fn parses_sps_pps_from_avcc() {
        let sps = [0x67, 0x42, 0x00, 0x1f];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        // AVCDecoderConfigurationRecord.
        let mut avcc = vec![
            0x01, // configurationVersion
            sps[1], sps[2], sps[3], // profile/compat/level (arbitrary here)
            0xff,   // lengthSizeMinusOne
            0xe1,   // reserved(3) + numSPS(1)
        ];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.push(0x01); // numPPS
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&pps);

        let (out_sps, out_pps) = parse_avcc_parameter_sets(&avcc);
        assert_eq!(out_sps.len(), 1);
        assert_eq!(out_pps.len(), 1);
        assert_eq!(&out_sps[0][..], &annexb(&[&sps])[..]);
        assert_eq!(&out_pps[0][..], &annexb(&[&pps])[..]);
    }

    #[test]
    fn avcc_parsing_tolerates_truncated_record() {
        // Version byte only: no parameter sets, no panic.
        let (sps, pps) = parse_avcc_parameter_sets(&[0x01]);
        assert!(sps.is_empty() && pps.is_empty());
    }

    #[test]
    fn transport_maps_to_retina_variant() {
        let tcp = RetinaCameraIngest::new(CameraId::new(), &camera_config("rtsp://cam/tcp"));
        assert!(matches!(tcp.retina_transport(), Transport::Tcp(_)));

        let mut cfg = camera_config("rtsp://cam/udp");
        cfg.transport = RtspTransport::Udp;
        let udp = RetinaCameraIngest::new(CameraId::new(), &cfg);
        assert!(matches!(udp.retina_transport(), Transport::Udp(_)));
    }

    #[test]
    fn credentials_resolve_from_named_env_var() {
        // The password is read from the env var named by `password_env`; the
        // lookup is injected so the test needs no process-env mutation.
        let creds = build_credentials(Some("admin"), Some("CAM_PW"), |key| {
            (key == "CAM_PW").then(|| "s3cret".to_string())
        })
        .expect("creds resolve")
        .expect("some credentials");
        assert_eq!(creds.username, "admin");
        assert_eq!(creds.password, "s3cret");
    }

    #[test]
    fn missing_password_env_is_ingest_error() {
        let err = build_credentials(Some("admin"), Some("CAM_PW"), |_| None)
            .expect_err("missing env must error");
        assert!(matches!(err, StreamError::Ingest(_)));
        assert!(err.to_string().contains("CAM_PW"), "{err}");
    }

    #[test]
    fn username_without_password_env_is_ingest_error() {
        let err = build_credentials(Some("admin"), None, |_| Some("x".to_string()))
            .expect_err("username without password_env must error");
        assert!(matches!(err, StreamError::Ingest(_)));
    }

    #[test]
    fn no_credentials_when_anonymous() {
        // No username -> anonymous, and the lookup is never consulted.
        let creds = build_credentials(None, None, |_| Some("x".to_string())).expect("ok");
        assert!(creds.is_none());
        // End-to-end through the real ingest (reads process env, which is unset).
        let ingest = RetinaCameraIngest::new(CameraId::new(), &camera_config("rtsp://cam/anon"));
        assert!(ingest.resolve_credentials().expect("ok").is_none());
    }

    /// S47: in-band SPS+PPS extract in `StreamParameters` (Annex-B framed)
    /// form; partial sets (missing either kind) return `None`.
    #[test]
    fn extracts_complete_inband_parameter_sets() {
        let sps_nal = [nal_header(7), 0x42, 0x00, 0x1f];
        let pps_nal = [nal_header(8), 0xce, 0x3c, 0x80];
        let idr_nal = [nal_header(5), 0x88, 0x84];
        let au = annexb(&[&sps_nal, &pps_nal, &idr_nal]);

        let (sps, pps) = extract_inband_parameter_sets(&au).expect("complete config");
        assert_eq!(sps.len(), 1);
        assert_eq!(pps.len(), 1);
        assert_eq!(&sps[0][..], &annexb(&[&sps_nal])[..]);
        assert_eq!(&pps[0][..], &annexb(&[&pps_nal])[..]);

        // IDR-only access unit: no parameter sets to compare.
        let plain = annexb(&[&idr_nal]);
        assert!(extract_inband_parameter_sets(&plain).is_none());
        // SPS without PPS is incomplete.
        let partial = annexb(&[&sps_nal, &idr_nal]);
        assert!(extract_inband_parameter_sets(&partial).is_none());
    }

    /// S47: identical re-sends compare equal (no rollover); a byte-level
    /// change differs.
    #[test]
    fn codec_config_eq_is_byte_exact() {
        let sps_nal = [nal_header(7), 0x42, 0x00, 0x1f];
        let pps_nal = [nal_header(8), 0xce, 0x3c, 0x80];
        let au = annexb(&[&sps_nal, &pps_nal, &[nal_header(5), 0x88]]);
        let (sps, pps) = extract_inband_parameter_sets(&au).unwrap();

        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: sps.clone(),
            pps: pps.clone(),
            ..StreamParameters::default()
        };
        assert!(params.codec_config_eq(&sps, &pps), "identical resend");

        let changed_sps_nal = [nal_header(7), 0x64, 0x00, 0x28]; // different profile
        let au2 = annexb(&[&changed_sps_nal, &pps_nal, &[nal_header(5), 0x88]]);
        let (sps2, pps2) = extract_inband_parameter_sets(&au2).unwrap();
        assert!(!params.codec_config_eq(&sps2, &pps2), "changed SPS differs");
    }

    /// S46: the gate skips below the budget, tears down at it, and any valid
    /// frame resets the consecutive run.
    #[test]
    fn invalid_frame_gate_skips_then_tears_down() {
        let mut gate = InvalidFrameGate::new(3);
        assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
        assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
        assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Teardown);
    }

    #[test]
    fn invalid_frame_gate_resets_on_valid_frame() {
        let mut gate = InvalidFrameGate::new(2);
        assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
        gate.on_valid();
        // The run restarts: another single failure is still a skip.
        assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
        assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Teardown);
    }

    #[test]
    fn invalid_frame_gate_budget_one_tears_down_immediately() {
        // The config floor (max_consecutive_invalid_frames >= 1) means the
        // strictest setting restores pre-gate behavior: first corrupt frame
        // tears down.
        let mut gate = InvalidFrameGate::new(1);
        assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Teardown);
    }

    #[test]
    fn error_classification_splits_disconnect_from_rtsp() {
        // The substring fallback is the real production function now.
        assert!(message_indicates_disconnect("Timeout"));
        assert!(message_indicates_disconnect("connection reset by peer"));
        assert!(message_indicates_disconnect("unexpected EOF"));
        assert!(!message_indicates_disconnect("401 Unauthorized"));
    }

    /// S45: an `io::Error` anywhere in a source chain classifies as
    /// `Disconnected` regardless of the rendered message — structure beats
    /// prose. (Exercised through the same walk `map_stream_error` performs;
    /// retina's `Error` cannot be constructed directly.)
    #[test]
    fn io_source_chain_classifies_as_disconnect() {
        #[derive(Debug)]
        struct Wrapper(std::io::Error);
        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                // Deliberately no disconnect keyword in the message.
                write!(f, "RTSP transaction failed")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let err = Wrapper(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        // Same walk as `map_stream_error`.
        let mut source: Option<&(dyn std::error::Error + 'static)> =
            std::error::Error::source(&err);
        let mut found_io = false;
        while let Some(s) = source {
            if s.downcast_ref::<std::io::Error>().is_some() {
                found_io = true;
                break;
            }
            source = s.source();
        }
        assert!(found_io, "io source must be reachable through the chain");
        // And the fallback would have misclassified this message:
        assert!(!message_indicates_disconnect(&err.to_string()));
    }

    /// S45: a listener that accepts TCP but never answers RTSP must fail the
    /// `describe` phase within `ingest.connect_timeout`, not hang.
    #[tokio::test]
    async fn connect_timeout_bounds_unresponsive_camera() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Keep accepting connections and holding them open, never replying.
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept() {
                held.push(sock);
            }
        });

        let cfg = camera_config(&format!("rtsp://{addr}/stream"));
        let ingest = RetinaCameraIngest::new(cfg.id, &cfg).with_ingest_config(IngestConfig {
            connect_timeout: Duration::from_millis(200),
            ..IngestConfig::default()
        });
        let started = std::time::Instant::now();
        let err = match ingest.start().await {
            Ok(_) => panic!("must time out, not connect"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                StreamError::Timeout {
                    phase: "describe",
                    ..
                }
            ),
            "got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout must bound the attempt; took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn constructor_captures_config_without_io() {
        let cfg = camera_config("rtsp://cam:554/stream");
        let ingest = RetinaCameraIngest::new(cfg.id, &cfg);
        assert_eq!(ingest.camera_id(), cfg.id);
        assert_eq!(ingest.url, Url::parse("rtsp://cam:554/stream").unwrap());
    }
}
