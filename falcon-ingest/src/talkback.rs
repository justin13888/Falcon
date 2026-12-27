//! Talk-back: audio sent to a camera's speaker over the ONVIF backchannel
//! (ONVIF Streaming Specification, section 5.3; adr/0082).
//!
//! Each utterance has an RTSP session of its own, apart from the one that
//! records the camera, so talking can never cost footage. The audio goes out
//! as G.711 over the RTSP connection.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{CameraConfig, IngestConfig};
use falcon_media::{PcmLaw, StreamError};
use futures::{Sink, SinkExt as _, StreamExt as _};
use retina::client::{
    PlayOptions, Playing, Session, SessionGroup, SessionOptions, SetupOptions, Stream,
    StreamDirection, Transport,
};
use retina::rtp::SendingPacket;
use tokio::time::Instant;
use tracing::debug;

use crate::ingest::{RetinaCameraIngest, USER_AGENT, map_stream_error};

/// Samples per second of the audio a speaker is sent: G.711's rate.
pub const TALK_SAMPLE_RATE: u32 = 8_000;

/// Samples in a packet: 20 ms, the packet time RFC 3551 recommends.
const PACKET_SAMPLES: usize = 160;
const PACKET_TIME: Duration = Duration::from_millis(20);

/// Packets of silence after the audio, a quarter of a second, so that a
/// camera which buffers has played the last word when the session ends.
const TAIL_PACKETS: usize = 12;

/// How long to wait for the camera to end the session. Most have room for
/// one talker, and the next would be refused until then.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Why a camera cannot be talked to.
#[derive(Debug, thiserror::Error)]
pub enum TalkbackError {
    /// The camera has no speaker Falcon can send to.
    #[error("{0}")]
    Unsupported(&'static str),
    #[error(transparent)]
    Stream(#[from] StreamError),
}

/// The end of a talk-back session: keeps `hold` until the camera has ended
/// the session or [`TEARDOWN_TIMEOUT`] has passed. It has to be dropped after
/// the session, whose own drop starts the teardown.
struct Ending {
    /// Tracks the session's teardown.
    group: Arc<SessionGroup>,
    /// When to stop waiting, fixed once the session is dropped.
    deadline: Option<Instant>,
    hold: Option<Box<dyn Send>>,
}

impl Ending {
    /// Wait for the end, with the session dropped.
    async fn wait(mut self) {
        let deadline = self.deadline();
        await_teardown(&self.group, deadline).await;
        self.hold = None;
    }

    /// The one deadline of this session, counted from the first call.
    fn deadline(&mut self) -> Instant {
        *self
            .deadline
            .get_or_insert_with(|| Instant::now() + TEARDOWN_TIMEOUT)
    }
}

impl Drop for Ending {
    /// Whoever goes away does not wait, so a task does, for what is left of
    /// the time.
    fn drop(&mut self) {
        let deadline = self.deadline();
        if let Some(hold) = self.hold.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let group = self.group.clone();
            runtime.spawn(async move {
                await_teardown(&group, deadline).await;
                drop(hold);
            });
        }
    }
}

async fn await_teardown(group: &SessionGroup, deadline: Instant) {
    // A camera that will not say goodbye ends the session by itself.
    let _ = tokio::time::timeout_at(deadline, group.await_teardown()).await;
}

/// A camera's speaker, ready to play. Dropping it ends its session.
pub struct Speaker {
    // Dropped before `ending`, which waits for its teardown.
    session: Session<Playing>,
    /// The backchannel's place among the session's streams.
    stream: usize,
    law: PcmLaw,
    ending: Ending,
    /// How long the camera may leave a packet unread.
    stall: Duration,
}

impl std::fmt::Debug for Speaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Speaker")
            .field("law", &self.law)
            .finish_non_exhaustive()
    }
}

impl Speaker {
    /// Open the backchannel of the camera at `camera.url`, within
    /// `ingest.connect_timeout`.
    ///
    /// `hold` is dropped once the camera has ended the session, or did not
    /// within two seconds, however the session came to its end: played,
    /// failed, or dropped part-way. Dropping the wait for that end does not
    /// extend it.
    ///
    /// # Errors
    ///
    /// [`TalkbackError::Unsupported`] when the camera offers no G.711
    /// backchannel, and [`TalkbackError::Stream`] when it does not answer or
    /// refuses the session.
    pub async fn open(
        camera: &CameraConfig,
        ingest: &IngestConfig,
        hold: impl Send + 'static,
    ) -> Result<Self, TalkbackError> {
        if camera.url.scheme() != "rtsp" {
            return Err(TalkbackError::Unsupported("only RTSP cameras have one"));
        }
        let after = ingest.connect_timeout;
        let ending = Ending {
            group: Arc::default(),
            deadline: None,
            hold: Some(Box::new(hold)),
        };
        let connected = tokio::time::timeout(after, connect(camera, ending.group.clone()))
            .await
            .unwrap_or_else(|_| {
                Err(TalkbackError::Stream(StreamError::Timeout {
                    phase: "talk-back",
                    after,
                }))
            });
        match connected {
            Ok((session, stream, law)) => Ok(Self {
                session,
                stream,
                law,
                ending,
                stall: after,
            }),
            Err(e) => {
                ending.wait().await;
                Err(e)
            }
        }
    }

    /// Play `samples`, 16-bit mono at [`TALK_SAMPLE_RATE`], at the speed
    /// they were spoken, then end the session. Dropping the future stops the
    /// audio.
    ///
    /// # Errors
    ///
    /// The camera ended the session, or stopped reading, before the end.
    pub async fn play(self, samples: &[i16]) -> Result<(), StreamError> {
        let Self {
            session,
            stream,
            law,
            ending,
            stall,
        } = self;
        let (mut speaker, mut incoming) = session.split();
        let send = send(&mut speaker, stream, packets(samples, law), stall);
        // What the camera sends has to be read for the session to go on.
        let ended = async {
            loop {
                match incoming.next().await {
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(map_stream_error(&e)),
                    None => {
                        return Err(StreamError::Disconnected(
                            "the camera ended the talk-back session".to_owned(),
                        ));
                    }
                }
            }
        };
        let played = tokio::select! {
            sent = send => sent,
            ended = ended => ended,
        };
        drop((speaker, incoming));
        ending.wait().await;
        played
    }
}

/// A session in which `camera` listens, the stream it listens on, and the law
/// it wants. `group` tracks the session's teardown.
async fn connect(
    camera: &CameraConfig,
    group: Arc<SessionGroup>,
) -> Result<(Session<Playing>, usize, PcmLaw), TalkbackError> {
    let creds = RetinaCameraIngest::new(camera.id, camera).resolve_credentials()?;
    let options = SessionOptions::default()
        .creds(creds)
        .user_agent(USER_AGENT.to_owned())
        .session_group(group)
        .backchannel(true);
    let mut session = Session::describe(camera.url.clone(), options)
        .await
        .map_err(|e| match e.status_code() {
            // "Option not supported": the answer the specification asks
            // of a camera without a backchannel.
            Some(551) => TalkbackError::Unsupported("the camera offers no ONVIF backchannel"),
            _ => map_stream_error(&e).into(),
        })?;
    let backchannels: Vec<_> = session
        .streams()
        .iter()
        .enumerate()
        .filter(|(_, s)| s.media() == "audio" && s.direction() == StreamDirection::Sending)
        .collect();
    let (stream, law) = backchannels
        .iter()
        .find_map(|(i, s)| Some((*i, g711(s)?)))
        .ok_or(TalkbackError::Unsupported(if backchannels.is_empty() {
            "the camera offers no ONVIF backchannel"
        } else {
            "the camera's backchannel does not take G.711 at 8 kHz"
        }))?;
    session
        .setup(
            stream,
            // The one transport a backchannel can be sent over.
            SetupOptions::default().transport(Transport::Tcp(Default::default())),
        )
        .await
        .map_err(|e| map_stream_error(&e))?;
    let session = session
        .play(PlayOptions::default())
        .await
        .map_err(|e| map_stream_error(&e))?;
    debug!(camera_id = %camera.id, ?law, "talk-back session opened");
    Ok((session, stream, law))
}

/// Send `payloads` to `stream`, one every [`PACKET_TIME`]. `speaker` may leave
/// each unread for `stall`.
async fn send(
    speaker: &mut (impl Sink<SendingPacket, Error = retina::Error> + Unpin),
    stream: usize,
    payloads: impl Iterator<Item = Bytes>,
    stall: Duration,
) -> Result<(), StreamError> {
    let mut pace = tokio::time::interval(PACKET_TIME);
    let mut timestamp = 0u32;
    for payload in payloads {
        pace.tick().await;
        let packet = SendingPacket::new(stream, timestamp, payload).mark(timestamp == 0);
        tokio::time::timeout(stall, speaker.send(packet))
            .await
            .map_err(|_| StreamError::Timeout {
                phase: "talk-back",
                after: stall,
            })?
            .map_err(|e| map_stream_error(&e))?;
        timestamp = timestamp.wrapping_add(PACKET_SAMPLES as u32);
    }
    Ok(())
}

/// The G.711 law of a backchannel, or `None` when it takes something else.
fn g711(stream: &Stream) -> Option<PcmLaw> {
    if stream.clock_rate_hz() != TALK_SAMPLE_RATE {
        return None;
    }
    match stream.encoding_name() {
        "pcmu" => Some(PcmLaw::Ulaw),
        "pcma" => Some(PcmLaw::Alaw),
        _ => None,
    }
}

/// The payloads of `samples` and the silence after them, all full.
fn packets(samples: &[i16], law: PcmLaw) -> impl Iterator<Item = Bytes> {
    let count = samples.len().div_ceil(PACKET_SAMPLES) + TAIL_PACKETS;
    let mut samples = samples.iter().copied().chain(std::iter::repeat(0));
    (0..count).map(move |_| {
        samples
            .by_ref()
            .take(PACKET_SAMPLES)
            .map(|sample| compand(sample, law))
            .collect()
    })
}

/// One sample in G.711 (ITU-T G.711, as every decoder expects it: µ-law with
/// all bits inverted, A-law with the even ones).
fn compand(sample: i16, law: PcmLaw) -> u8 {
    let sample = i32::from(sample);
    match law {
        PcmLaw::Ulaw => {
            const BIAS: i32 = 0x84;
            let sign = if sample < 0 { 0x80 } else { 0 };
            // Biased, the magnitude has its highest bit in 7..=14.
            let magnitude = sample.abs().min(0x7fff - BIAS) + BIAS;
            let segment = magnitude.ilog2() - 7;
            let step = (magnitude >> (segment + 3)) & 0x0f;
            !(sign | (segment as u8) << 4 | step as u8)
        }
        PcmLaw::Alaw => {
            // 13 bits, the negative ones one closer to zero.
            let sample = sample >> 3;
            let (magnitude, mask) = if sample < 0 {
                (!sample, 0x55)
            } else {
                (sample, 0xd5)
            };
            // The first two segments have the same step.
            let segment = if magnitude < 32 {
                0
            } else {
                magnitude.ilog2() - 4
            };
            let step = (magnitude >> segment.max(1)) & 0x0f;
            ((segment as u8) << 4 | step as u8) ^ mask
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A G.711 decoder, from the tables' construction in ITU-T G.711.
    fn expand(code: u8, law: PcmLaw) -> i32 {
        match law {
            PcmLaw::Ulaw => {
                let code = !code;
                let step = i32::from(code & 0x0f);
                let magnitude = (((step << 3) + 0x84) << ((code & 0x70) >> 4)) - 0x84;
                if code & 0x80 == 0 {
                    magnitude
                } else {
                    -magnitude
                }
            }
            PcmLaw::Alaw => {
                let code = code ^ 0x55;
                let step = i32::from(code & 0x0f) << 4;
                let magnitude = match (code & 0x70) >> 4 {
                    0 => step + 8,
                    segment => (step + 0x108) << (segment - 1),
                };
                if code & 0x80 == 0 {
                    -magnitude
                } else {
                    magnitude
                }
            }
        }
    }

    #[test]
    fn companding_matches_the_standard_at_its_ends() {
        for (sample, ulaw, alaw) in [
            (0, 0xff, 0xd5),
            (i16::MAX, 0x80, 0xaa),
            (i16::MIN, 0x00, 0x2a),
            (-1, 0x7f, 0x55),
        ] {
            assert_eq!(compand(sample, PcmLaw::Ulaw), ulaw, "{sample}");
            assert_eq!(compand(sample, PcmLaw::Alaw), alaw, "{sample}");
        }
    }

    /// Every code is reached, by the value it stands for, and louder is
    /// never quieter.
    #[test]
    fn companding_inverts_the_decoder() {
        for law in [PcmLaw::Ulaw, PcmLaw::Alaw] {
            for code in 0..=u8::MAX {
                // µ-law has a negative zero, which nothing needs to send.
                if law == PcmLaw::Ulaw && code == 0x7f {
                    continue;
                }
                let value = i16::try_from(expand(code, law)).unwrap_or(i16::MAX);
                assert_eq!(compand(value, law), code, "{law:?} {code:#x}");
            }
            let mut last = i32::MIN;
            for sample in i16::MIN..=i16::MAX {
                let heard = expand(compand(sample, law), law);
                assert!(heard >= last, "{law:?} {sample}");
                last = heard;
            }
        }
    }

    #[test]
    fn packets_are_full_and_end_in_silence() {
        let spoken = [1_000i16; PACKET_SAMPLES + 1];
        let packets: Vec<Bytes> = packets(&spoken, PcmLaw::Ulaw).collect();
        assert_eq!(packets.len(), 2 + TAIL_PACKETS);
        assert!(packets.iter().all(|p| p.len() == PACKET_SAMPLES));
        let sent = packets.concat();
        let (audio, silence) = sent.split_at(spoken.len());
        assert!(
            audio
                .iter()
                .all(|code| *code == compand(1_000, PcmLaw::Ulaw))
        );
        assert!(silence.iter().all(|code| *code == 0xff));
    }

    /// A camera that stops reading is given up on after `stall`, however
    /// much there is left to say.
    ///
    /// A sink stands in for the connection: the buffers of a real one hold
    /// more than the longest talk.
    #[tokio::test(start_paused = true)]
    async fn a_camera_that_stops_reading_is_given_up_on() {
        const READ: usize = 5;
        const STALL: Duration = Duration::from_secs(10);
        let mut read = 0;
        let connection = futures::sink::unfold((), |(), _packet: SendingPacket| {
            read += 1;
            async move {
                if read > READ {
                    std::future::pending::<()>().await;
                }
                Ok::<_, retina::Error>(())
            }
        });
        let started = tokio::time::Instant::now();
        let sent = send(
            &mut std::pin::pin!(connection),
            0,
            packets(&[0; 80_000], PcmLaw::Ulaw),
            STALL,
        )
        .await;
        assert!(
            matches!(&sent, Err(StreamError::Timeout { after, .. }) if *after == STALL),
            "{sent:?}"
        );
        // One packet at once, one every 20 ms, and the wait for the last.
        let took = started.elapsed();
        let expected = PACKET_TIME * u32::try_from(READ).unwrap() + STALL;
        assert!(
            took >= expected && took < expected + PACKET_TIME,
            "{took:?}"
        );
    }
}
