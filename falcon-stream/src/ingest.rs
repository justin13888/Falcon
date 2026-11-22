//! Camera ingest trait + implementations.
//!
//! The trait is the only contract the recorder / CV pipeline see; concrete
//! implementations are picked at startup by `falcon-server` based on the
//! camera's URL scheme. Test code uses [`SyntheticCameraIngest`].

use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use falcon_core::{CameraConfig, CameraId, IngestConfig, RtspTransport};
use futures::{Stream, StreamExt as _};
use h264_reader::nal::{NalHeader, UnitType};
use jiff::Timestamp;
use metrics::counter;
use retina::client::{Credentials, PlayOptions, Session, SessionOptions, SetupOptions, Transport};
use retina::codec::{CodecItem, ParametersRef, VideoParameters};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, instrument, warn};
use url::Url;

use crate::error::StreamError;
use crate::frame::{
    AudioCodec, AudioParameters, FrameKind, MediaFrame, ParameterSets, PcmLaw, StreamParameters,
    VideoCodec,
};

pub(crate) mod h265;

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
            audio: None,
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
                    received_at: Timestamp::now(),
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
/// reconnection is the [supervisor](crate::CameraSupervisor)'s job (D4).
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
    /// Password provided directly instead of via `password_env`. Only set by
    /// [`with_inline_credentials`](Self::with_inline_credentials) — the
    /// `falcon camera-test` path, whose documented `--url` form carries
    /// inline credentials the operator already typed on the command line
    /// (server/runtime.md). Config-driven ingest never uses this: the
    /// config's env-indirect scheme stands (configuration.md D5).
    inline_password: Option<String>,
    transport: RtspTransport,
    /// Timeouts + invalid-frame budget ([configuration] `[ingest]`).
    ingest_cfg: IngestConfig,
    /// Whether to SETUP a supported SDP audio stream alongside video
    /// (stream/ingest.md "Audio demux"). **Off by default**: audio capture is
    /// legally restricted in many jurisdictions (cv/audio.md D7), so the
    /// composition root opts in explicitly via [`with_audio`] when
    /// `audio.enabled` is set.
    ///
    /// [`with_audio`]: Self::with_audio
    audio_enabled: bool,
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
            inline_password: None,
            transport: config.transport,
            ingest_cfg: IngestConfig::default(),
            audio_enabled: false,
        }
    }

    /// Opt in to demuxing the camera's audio stream (AAC per RFC 3640 or
    /// G.711 PCM) alongside video. A camera without a supported audio stream
    /// is unaffected; audio setup failure is never fatal to video
    /// (stream/ingest.md "Audio demux").
    #[must_use]
    pub fn with_audio(mut self, enabled: bool) -> Self {
        self.audio_enabled = enabled;
        self
    }

    /// Whether audio demux is opted in — the composition root's wiring of
    /// `audio.enabled` is asserted through this ([server/wiring] matrix).
    #[must_use]
    pub fn audio_enabled(&self) -> bool {
        self.audio_enabled
    }

    /// Override the global `[ingest]` tuning (timeouts, invalid-frame
    /// budget). The constructor defaults match the config defaults.
    #[must_use]
    pub fn with_ingest_config(mut self, cfg: IngestConfig) -> Self {
        self.ingest_cfg = cfg;
        self
    }

    /// Authenticate with a directly supplied password instead of the
    /// env-indirect `password_env` scheme. This exists for `falcon
    /// camera-test`, whose `--url rtsp://user:pass@…` form carries
    /// credentials inline (server/runtime.md) — retina rejects userinfo in
    /// the URL itself, so the CLI strips and passes them here. Overrides any
    /// `username`/`password_env` captured from config.
    #[must_use]
    pub fn with_inline_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.inline_password = Some(password.into());
        self.password_env = None;
        self
    }

    /// Resolve credentials, reading the password from the env var named by
    /// `password_env` (or taking an inline password verbatim). `Ok(None)`
    /// means anonymous. A missing/unreadable env var is a
    /// `StreamError::Ingest` (stream/ingest.md: credentials at `start`).
    fn resolve_credentials(&self) -> Result<Option<Credentials>, StreamError> {
        if let (Some(username), Some(password)) = (&self.username, &self.inline_password) {
            return Ok(Some(Credentials {
                username: username.clone(),
                password: password.clone(),
            }));
        }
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

        // Select the first video stream in a supported codec. H.264 (RFC
        // 6184) and H.265 (RFC 7798) are equally preferred — the first video
        // stream in SDP order wins, codec-symmetric by construction. A
        // supported audio stream is SETUP alongside it below.
        let (video_i, codec) = session
            .streams()
            .iter()
            .enumerate()
            .find_map(|(i, s)| supported_video_codec(s.media(), s.encoding_name()).map(|c| (i, c)))
            .ok_or_else(|| {
                StreamError::Ingest("no H.264/H.265 video stream in RTSP session".to_string())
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

        // Audio: when opted in and the SDP offers a supported audio stream
        // (AAC per RFC 3640, G.711 PCM), SETUP it alongside video on the same
        // session. Failure is never fatal to video: an unsupported or
        // malformed audio stream is dropped here with a warn naming the
        // codec, and the session continues video-only (stream/ingest.md
        // "Audio demux").
        let mut audio: Option<(usize, AudioParameters)> = if self.audio_enabled {
            select_audio_stream(self.camera_id, session.streams())
        } else {
            None
        };
        if let Some((audio_i, ref audio_params)) = audio {
            let setup = tokio::time::timeout(
                connect_timeout,
                session.setup(
                    audio_i,
                    SetupOptions::default().transport(self.retina_transport()),
                ),
            )
            .await;
            match setup {
                Ok(Ok(())) => {
                    debug!(codec = ?audio_params.codec, "audio stream set up");
                }
                Ok(Err(e)) => {
                    warn!(camera_id = %self.camera_id, error = %e,
                        codec = ?audio_params.codec,
                        "audio SETUP failed; continuing video-only");
                    audio = None;
                }
                Err(_) => {
                    warn!(camera_id = %self.camera_id, codec = ?audio_params.codec,
                        "audio SETUP timed out; continuing video-only");
                    audio = None;
                }
            }
        }

        // Parameters come from the SDP (sprop-parameter-sets), available after
        // DESCRIBE. If a camera only sends them in-band they are filled from the
        // first keyframe by later stages; here we surface what the session knows.
        let mut params = match session.streams()[video_i].parameters() {
            Some(ParametersRef::Video(vp)) => stream_parameters_from_video(codec, vp),
            _ => {
                warn!("RTSP session exposed no video parameters at setup");
                StreamParameters {
                    video_codec: Some(codec),
                    ..StreamParameters::default()
                }
            }
        };
        let audio_stream: Option<(usize, AudioCodec)> =
            audio.as_ref().map(|(i, ap)| (*i, ap.codec));
        params.audio = audio.map(|(_, ap)| ap);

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
            // pts/dts are normalized to the first frame's timestamp. The
            // origin is shared between the video and audio streams (retina
            // aligns their elapsed clocks via the PLAY response's RTP-Info
            // rtptime under its default timestamp policy), so an audio
            // frame's pts shares the video stream's origin
            // (stream/recording.md A5).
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
                        let is_keyframe = access_unit_is_keyframe(codec, &payload);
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
                            kind: FrameKind::Video(codec),
                            pts,
                            // No B-frames from these cameras: dts == pts (A2).
                            dts: pts,
                            is_keyframe,
                            received_at: Timestamp::now(),
                        });
                    }
                    Ok(CodecItem::AudioFrame(af))
                        if audio_stream.is_some_and(|(i, _)| af.stream_id() == i) =>
                    {
                        let Some((_, audio_codec)) = audio_stream else {
                            continue;
                        };
                        let secs = af.timestamp().elapsed_secs();
                        let rel = match first_secs {
                            Some(f) => (secs - f).max(0.0),
                            None => {
                                first_secs = Some(secs);
                                0.0
                            }
                        };
                        let pts = Duration::from_secs_f64(rel);
                        yield Ok(MediaFrame {
                            payload: Bytes::copy_from_slice(af.data()),
                            kind: FrameKind::Audio(audio_codec),
                            pts,
                            dts: pts,
                            // Keyframes have no meaning for audio; the
                            // recorder's cut policy never keys on an audio
                            // frame (stream/ingest.md "Audio demux").
                            is_keyframe: false,
                            received_at: Timestamp::now(),
                        });
                    }
                    // Frames from streams that were not SETUP are ignored.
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

/// Map an SDP stream's `(media, encoding_name)` to the codec Falcon ingests,
/// or `None` for anything unsupported. H.264 and H.265 are equally preferred
/// (ingest.md: the first video stream in SDP order wins); everything else —
/// audio, MJPEG, proprietary — is not a video candidate.
fn supported_video_codec(media: &str, encoding_name: &str) -> Option<VideoCodec> {
    if media != "video" {
        return None;
    }
    match encoding_name {
        "h264" => Some(VideoCodec::H264),
        "h265" => Some(VideoCodec::H265),
        _ => None,
    }
}

/// Select the first supported SDP audio stream (stream/ingest.md "Audio
/// demux"): AAC per RFC 3640 (`mpeg4-generic`, AAC-hbr — the only mode
/// retina's depacketizer accepts) or G.711 PCM (RFC 3551 `pcmu`/`pcma`).
/// Returns the stream index plus the session-lifetime [`AudioParameters`]
/// the muxer needs for the audio sample entry. Unsupported or malformed
/// audio streams are skipped with a warn naming the codec — never fatal to
/// video. Opus (RFC 7587) is recognized but skipped: the pinned retina 0.4
/// series ships no Opus depacketizer, and SETting UP a stream retina cannot
/// depacketize would fail the whole session at `demuxed()`.
fn select_audio_stream(
    camera_id: CameraId,
    streams: &[retina::client::Stream],
) -> Option<(usize, AudioParameters)> {
    for (i, s) in streams.iter().enumerate() {
        if s.media() != "audio" {
            continue;
        }
        match s.encoding_name() {
            "mpeg4-generic" => {
                // The depacketizer only builds for AAC-hbr with the standard
                // sizeLength=13/indexLength=3/indexDeltaLength=3 fmtp; any
                // other mode leaves the stream without parameters and it is
                // ignored (stream/ingest.md "Audio demux": AAC).
                let Some(ParametersRef::Audio(ap)) = s.parameters() else {
                    warn!(camera_id = %camera_id,
                        "AAC audio stream has unsupported fmtp (non-hbr mode?); \
                         ignoring audio, continuing video-only");
                    continue;
                };
                let asc = Bytes::copy_from_slice(ap.extra_data());
                let channels = parse_asc_channels(&asc)
                    .or_else(|| s.channels().map(std::num::NonZeroU16::get))
                    .unwrap_or(1);
                return Some((
                    i,
                    AudioParameters {
                        codec: AudioCodec::Aac,
                        sample_rate: ap.clock_rate(),
                        channels,
                        audio_specific_config: asc,
                        frame_length: ap.frame_length().map(std::num::NonZeroU32::get),
                        law: None,
                    },
                ));
            }
            law @ ("pcmu" | "pcma") => {
                let law = if law == "pcmu" {
                    PcmLaw::Ulaw
                } else {
                    PcmLaw::Alaw
                };
                return Some((
                    i,
                    AudioParameters {
                        codec: AudioCodec::Pcm,
                        // G.711 is 8000 Hz mono (RFC 3551 §4.5.14).
                        sample_rate: s.clock_rate_hz(),
                        channels: 1,
                        audio_specific_config: Bytes::new(),
                        frame_length: None,
                        law: Some(law),
                    },
                ));
            }
            "opus" => {
                warn!(camera_id = %camera_id,
                    "camera offers an Opus audio stream, which the pinned \
                     retina 0.4 series cannot depacketize (no RFC 7587 \
                     support); ignoring audio, continuing video-only");
            }
            other => {
                warn!(camera_id = %camera_id, codec = other,
                    "unsupported audio codec; ignoring audio, continuing video-only");
            }
        }
    }
    None
}

/// Read the channel count from an AudioSpecificConfig (ISO/IEC 14496-3
/// §1.6.2.1): 5-bit audioObjectType (with the 6-bit extension escape), 4-bit
/// samplingFrequencyIndex (with the 24-bit escape), then the 4-bit
/// channelConfiguration. Returns `None` on truncation or a
/// program-config-element (channelConfiguration 0) — callers fall back to
/// the SDP rtpmap channel count.
fn parse_asc_channels(asc: &[u8]) -> Option<u16> {
    let mut pos = 0usize; // bit cursor
    let mut read = |n: u32| -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = asc.get(pos / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - (pos % 8))) & 1);
            pos += 1;
        }
        Some(v)
    };
    let mut object_type = read(5)?;
    if object_type == 31 {
        object_type = 32 + read(6)?;
    }
    let _ = object_type;
    let freq_index = read(4)?;
    if freq_index == 15 {
        read(24)?; // explicit samplingFrequency
    }
    let channel_config = read(4)?;
    match channel_config {
        1..=6 => Some(channel_config as u16),
        7 => Some(8),
        // 0 (program_config_element) and reserved values: unknown here.
        _ => None,
    }
}

/// Build [`StreamParameters`] from retina's [`VideoParameters`]. Parameter-set
/// NALs are extracted from the codec's decoder-configuration record
/// (`extra_data`: avcC for H.264, hvcC for H.265 — retina builds both from
/// the SDP `sprop-*` fmtp parameters) and re-framed as Annex-B;
/// width/height/framerate come from the SPS as parsed by retina.
fn stream_parameters_from_video(codec: VideoCodec, vp: &VideoParameters) -> StreamParameters {
    let (vps, sps, pps) = match codec {
        VideoCodec::H264 => {
            let (sps, pps) = parse_avcc_parameter_sets(vp.extra_data());
            (Vec::new(), sps, pps)
        }
        VideoCodec::H265 => h265::parse_hvcc_parameter_sets(vp.extra_data()),
    };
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
        video_codec: Some(codec),
        sps,
        pps,
        vps,
        width: Some(width),
        height: Some(height),
        framerate,
        audio: None,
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

/// Collect in-band parameter-set NALs from an Annex-B access unit by the
/// stream codec's NAL types — SPS (7) / PPS (8) for H.264, VPS (32) / SPS
/// (33) / PPS (34) for H.265 — each re-framed with a 4-byte start code (the
/// `StreamParameters` form, so they compare byte-exact against SDP-derived
/// sets). Returns `None` unless the full set for the codec is present (for
/// H.265 that means all of VPS, SPS, and PPS) — only a complete codec
/// configuration can be compared meaningfully
/// ([recording](../../docs/stream/recording.md) parameter rollover).
pub(crate) fn extract_inband_parameter_sets(
    codec: VideoCodec,
    annex_b: &[u8],
) -> Option<ParameterSets> {
    let mut sets = ParameterSets::default();
    for nal in AnnexBNals::new(annex_b) {
        // `AnnexBNals` leaves the leading zero of a following 4-byte start
        // code attached to the previous NAL. A valid parameter set never ends
        // in 0x00 (the RBSP stop bit makes the final byte non-zero), so
        // trailing zeros are framing residue — trim them or byte-comparison
        // against SDP-derived sets would spuriously differ.
        let nal = trim_trailing_zeros(nal);
        let Some(&hdr) = nal.first() else { continue };
        match codec {
            VideoCodec::H264 => match NalHeader::new(hdr).ok().map(|h| h.nal_unit_type()) {
                Some(UnitType::SeqParameterSet) => sets.sps.push(annex_b_framed(nal)),
                Some(UnitType::PicParameterSet) => sets.pps.push(annex_b_framed(nal)),
                _ => {}
            },
            VideoCodec::H265 => match h265::nal_unit_type(hdr) {
                Some(h265::NAL_VPS) => sets.vps.push(annex_b_framed(nal)),
                Some(h265::NAL_SPS) => sets.sps.push(annex_b_framed(nal)),
                Some(h265::NAL_PPS) => sets.pps.push(annex_b_framed(nal)),
                _ => {}
            },
        }
    }
    let complete = !sets.sps.is_empty()
        && !sets.pps.is_empty()
        && (codec == VideoCodec::H264 || !sets.vps.is_empty());
    complete.then_some(sets)
}

/// Strip trailing `0x00` bytes (4-byte start-code residue; see
/// [`extract_inband_parameter_sets`]).
fn trim_trailing_zeros(nal: &[u8]) -> &[u8] {
    let end = nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    nal.get(..end).unwrap_or(nal)
}

/// True if an Annex-B access unit is a keyframe, decided from its NAL unit
/// types rather than guessed from RTP markers (D3). The rule is
/// codec-symmetric: an IDR slice (NAL type 5, via `h264-reader`) for H.264,
/// an IRAP NAL (type 16..=23, read from the 2-byte NAL header's 6-bit
/// `nal_unit_type`) for H.265.
fn access_unit_is_keyframe(codec: VideoCodec, annex_b: &[u8]) -> bool {
    AnnexBNals::new(annex_b).any(|nal| {
        nal.first().is_some_and(|&hdr| match codec {
            VideoCodec::H264 => NalHeader::new(hdr)
                .is_ok_and(|h| h.nal_unit_type() == UnitType::SliceLayerWithoutPartitioningIdr),
            VideoCodec::H265 => h265::nal_unit_type(hdr).is_some_and(h265::is_irap),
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
mod tests;
