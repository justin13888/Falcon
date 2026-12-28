//! RTSP ingest over the `retina` client.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    CameraConfig, CameraId, CameraMeter, CameraPassword, IngestConfig, RtspTransport,
};
use falcon_media::nal::{access_unit_is_keyframe, avc_to_annex_b};
use falcon_media::{
    AudioCodec, AudioParameters, FrameKind, MediaFrame, StreamError, StreamParameters,
};
use futures::StreamExt as _;
use jiff::Timestamp;
use metrics::counter;
use retina::client::{Credentials, PlayOptions, Session, SessionOptions, SetupOptions, Transport};
use retina::codec::{CodecItem, ParametersRef};
use tracing::{debug, instrument, warn};
use url::Url;

use super::failure::{InvalidFrameGate, InvalidFrameVerdict, map_stream_error, timeout_error};
use super::tracks::{select_audio_stream, stream_parameters_from_video, supported_video_codec};
use super::{CameraIngest, FrameStream, USER_AGENT, build_credentials, camera_clock};

/// Production ingest for `rtsp://` cameras, built on the pure-Rust `retina`
/// RTSP/RTP client. Constructed lazily: `new` captures URL, credentials, and
/// transport; no I/O happens until [`start`], which runs exactly one
/// DESCRIBE/SETUP/PLAY attempt and never retries internally — reconnection is
/// the supervisor's job (`falcon_record::CameraSupervisor`).
///
/// [`start`]: RetinaCameraIngest::start
#[derive(Debug, Clone)]
pub struct RetinaCameraIngest {
    camera_id: CameraId,
    pub(super) url: Url,
    username: Option<String>,
    /// Name of the env var holding the password (the password never sits in
    /// config); resolved at `start` time.
    password_env: Option<String>,
    /// Password provided directly instead of via `password_env`: the
    /// camera's password unsealed from the database (adr/0046), or the one
    /// [`with_inline_credentials`](Self::with_inline_credentials) takes from
    /// a `falcon camera doctor --url` the operator typed
    /// (reference/camera-report-v2.md). Held as [`CameraPassword`], so it is
    /// redacted in `Debug` and zeroized on drop.
    inline_password: Option<CameraPassword>,
    transport: RtspTransport,
    /// Timeouts + invalid-frame budget.
    ingest_cfg: IngestConfig,
    /// Whether to SETUP a supported SDP audio stream alongside video. **Off by
    /// default**: audio capture is legally restricted in many jurisdictions,
    /// so the composition root opts in explicitly via [`with_audio`] when
    /// `audio.enabled` is set.
    ///
    /// [`with_audio`]: Self::with_audio
    audio_enabled: bool,
    /// Told of the camera's clock.
    meter: Option<Arc<CameraMeter>>,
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
            // A password unsealed from the database (adr/0046) is used as
            // is; `password_env` remains for the file-declared camera.
            inline_password: config.password.clone(),
            transport: config.transport,
            ingest_cfg: IngestConfig::default(),
            audio_enabled: false,
            meter: None,
        }
    }

    /// Opt in to demuxing the camera's audio stream (AAC per RFC 3640 or G.711
    /// PCM) alongside video. A camera without a supported audio stream is
    /// unaffected; audio setup failure is never fatal to video.
    #[must_use]
    pub fn with_audio(mut self, enabled: bool) -> Self {
        self.audio_enabled = enabled;
        self
    }

    #[must_use]
    pub fn with_meter(mut self, meter: Arc<CameraMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// Whether audio demux is opted in — the composition root's wiring of
    /// `audio.enabled` is asserted through this.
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
    /// env-indirect `password_env` scheme. This exists for `falcon camera
    /// doctor`, whose `--url rtsp://user:pass@…` form carries credentials
    /// inline (reference/camera-report-v2.md) — retina rejects userinfo in
    /// the URL itself, so the CLI strips and passes them here. Overrides any
    /// `username`/`password_env` captured from config.
    #[must_use]
    pub fn with_inline_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.inline_password = Some(CameraPassword::new(password));
        self.password_env = None;
        self
    }

    /// Resolve credentials, reading the password from the env var named by
    /// `password_env` (or taking an inline password verbatim). `Ok(None)`
    /// means anonymous. A missing/unreadable env var is a
    /// `StreamError::Ingest` (credentials at `start`).
    pub(crate) fn resolve_credentials(&self) -> Result<Option<Credentials>, StreamError> {
        if let (Some(username), Some(password)) = (&self.username, &self.inline_password) {
            return Ok(Some(Credentials {
                username: username.clone(),
                password: password.expose().to_owned(),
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
    pub(super) fn retina_transport(&self) -> Transport {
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
        // malformed audio stream is dropped here with a warn naming the codec,
        // and the session continues video-only.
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
        let meter = self.meter.clone();
        let read_timeout = self.ingest_cfg.read_timeout;
        let max_invalid = self.ingest_cfg.max_consecutive_invalid_frames;
        let frames = async_stream::stream! {
            futures::pin_mut!(demuxed);
            // pts/dts are normalized to the first frame's timestamp. The
            // origin is shared between the video and audio streams (retina
            // aligns their elapsed clocks via the PLAY response's RTP-Info
            // rtptime under its default timestamp policy), so an audio frame's
            // pts shares the video stream's origin.
            let mut first_secs: Option<f64> = None;
            let mut invalid_gate = InvalidFrameGate::new(max_invalid);
            // Bound the time without video: a camera that keeps the TCP session
            // open but stops sending (half-open connection, firewall state
            // loss) is otherwise indistinguishable from a quiet stream. Only
            // video moves the deadline: RTCP and audio go on where a camera's
            // encoder has hung.
            let mut deadline = tokio::time::Instant::now() + read_timeout;
            loop {
                // Dropping the `next()` future on expiry is
                // safe — retina's stream is poll-based and re-pollable.
                let item = match tokio::time::timeout_at(deadline, demuxed.next()).await {
                    Ok(Some(item)) => item,
                    // `None`: clean teardown by the camera. Ending the stream
                    // lets the supervisor reconnect with backoff.
                    Ok(None) => return,
                    Err(_) => {
                        yield Err(timeout_error(camera_id, "read", read_timeout));
                        return;
                    }
                };
                // An item that is ready wins over a deadline that has passed,
                // so a flood of anything else must not outrun it.
                if matches!(item, Ok(CodecItem::AudioFrame(_) | CodecItem::Rtcp(_)))
                    && tokio::time::Instant::now() >= deadline
                {
                    yield Err(timeout_error(camera_id, "read", read_timeout));
                    return;
                }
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
                            // No B-frames from these cameras: dts == pts.
                            dts: pts,
                            is_keyframe,
                            received_at: Timestamp::now(),
                        });
                        // From when the next is asked for: a slow reader is
                        // not a silent camera.
                        deadline = tokio::time::Instant::now() + read_timeout;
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
                            // frame.
                            is_keyframe: false,
                            received_at: Timestamp::now(),
                        });
                    }
                    Ok(CodecItem::Rtcp(packet)) if packet.stream_id() == video_i => {
                        camera_clock::report(meter.as_deref(), &packet);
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
