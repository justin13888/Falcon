//! [`RtspCamera`]: an RTSP server playing one H.264 stream, so a test can
//! drive the real ingest over a socket with no media server installed.
//!
//! It speaks as much of RTSP 1.0 as one client pulling one video track over
//! TCP needs (RFC 2326, interleaved), and packs RTP per RFC 6184.

mod speaker;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
pub use speaker::{Backchannel, Heard, SpeakerCamera};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, broadcast};

/// The largest RTP payload sent, well inside the interleaved frame's 16-bit
/// length.
const MAX_PAYLOAD: usize = 1_400;

/// One coded picture.
#[derive(Debug, Clone)]
pub struct AccessUnit {
    /// Its NAL units, without start codes.
    pub nals: Vec<Vec<u8>>,
    pub is_keyframe: bool,
    /// Its presentation time on the 90 kHz RTP clock.
    pub rtp_time: u32,
}

/// Split an Annex-B access unit into its NAL units.
#[must_use]
pub fn split_annex_b(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if bytes[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends = starts.iter().skip(1).map(|s| s - 3).chain([bytes.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(start, end)| {
            let mut nal = &bytes[*start..end];
            // The zero byte of the next four-byte start code.
            while let [rest @ .., 0] = nal {
                nal = rest;
            }
            nal.to_vec()
        })
        .collect()
}

/// A camera on a loopback port. Every session it is asked to play gets the
/// access units sent from its next keyframe on. It stops when dropped.
#[derive(Debug)]
pub struct RtspCamera {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RtspCamera {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// How often sender reports are sent, and how far ahead their clock is.
type Reports = (Duration, SignedDuration);

impl RtspCamera {
    /// Serve what is sent on `frames`, a stream with these parameter sets
    /// (bare NAL units).
    ///
    /// # Panics
    /// Panics when no loopback port can be bound.
    pub async fn start(sps: &[u8], pps: &[u8], frames: broadcast::Sender<Arc<AccessUnit>>) -> Self {
        Self::start_with(sps, pps, frames, None).await
    }

    /// As [`start`](Self::start), and once a session's video has begun, send
    /// an RTCP sender report every `every`, whether or not video follows: a
    /// camera whose encoder hung while its RTSP server lives on. The reports
    /// say that its clock is `ahead` of ours.
    ///
    /// # Panics
    /// Panics when no loopback port can be bound.
    pub async fn start_reporting(
        sps: &[u8],
        pps: &[u8],
        frames: broadcast::Sender<Arc<AccessUnit>>,
        every: Duration,
        ahead: SignedDuration,
    ) -> Self {
        Self::start_with(sps, pps, frames, Some((every, ahead))).await
    }

    async fn start_with(
        sps: &[u8],
        pps: &[u8],
        frames: broadcast::Sender<Arc<AccessUnit>>,
        reports: Option<Reports>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sdp = sdp(sps, pps);
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                // A client that goes away ends its session, nothing else.
                tokio::spawn(serve(
                    socket,
                    port,
                    sdp.clone(),
                    frames.subscribe(),
                    reports,
                ));
            }
        });
        Self { port, task }
    }

    /// The stream's URL.
    #[must_use]
    pub fn url(&self) -> String {
        format!("rtsp://127.0.0.1:{}/stream", self.port)
    }
}

fn sdp(sps: &[u8], pps: &[u8]) -> String {
    use base64::Engine as _;
    let b64 = |nal: &[u8]| base64::engine::general_purpose::STANDARD.encode(nal);
    format!(
        "v=0\r\n\
         o=- 0 0 IN IP4 127.0.0.1\r\n\
         s=testkit\r\n\
         c=IN IP4 0.0.0.0\r\n\
         t=0 0\r\n\
         m=video 0 RTP/AVP 96\r\n\
         a=rtpmap:96 H264/90000\r\n\
         a=fmtp:96 packetization-mode=1;profile-level-id={};sprop-parameter-sets={},{}\r\n\
         a=control:track1\r\n",
        sps[1..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        b64(sps),
        b64(pps),
    )
}

async fn serve(
    socket: TcpStream,
    port: u16,
    sdp: String,
    frames: broadcast::Receiver<Arc<AccessUnit>>,
    reports: Option<Reports>,
) -> std::io::Result<()> {
    socket.set_nodelay(true)?;
    let (read, write) = socket.into_split();
    let mut read = BufReader::new(read);
    let write = Arc::new(Mutex::new(write));
    let mut frames = Some(frames);
    let mut playing = None;
    let result = loop {
        let request = match read_request(&mut read, |_, _| {}).await {
            Ok(Some(request)) => request,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        let extra = match request.method.as_str() {
            "OPTIONS" => "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n".to_owned(),
            "DESCRIBE" => format!(
                "Content-Base: rtsp://127.0.0.1:{port}/stream/\r\n\
                 Content-Type: application/sdp\r\n\
                 Content-Length: {}\r\n\r\n{sdp}",
                sdp.len()
            ),
            "SETUP" => "Session: 1\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                .to_owned(),
            _ => "Session: 1\r\n\r\n".to_owned(),
        };
        let reply = format!(
            "RTSP/1.0 200 OK\r\nCSeq: {}\r\n{extra}",
            request.header("cseq")
        );
        write.lock().await.write_all(reply.as_bytes()).await?;
        if request.method == "PLAY"
            && let Some(frames) = frames.take()
        {
            playing = Some(tokio::spawn(play(
                write.clone(),
                frames.resubscribe(),
                reports,
            )));
        }
        if request.method == "TEARDOWN" {
            break Ok(());
        }
    };
    if let Some(playing) = playing {
        playing.abort();
    }
    result
}

struct Request {
    method: String,
    /// By lowercase name.
    headers: HashMap<String, String>,
}

impl Request {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }
}

/// The next request, giving `interleaved` the channel and packet of what the
/// client sends before it.
async fn read_request(
    read: &mut (impl tokio::io::AsyncBufRead + Unpin),
    mut interleaved: impl FnMut(u8, &[u8]),
) -> std::io::Result<Option<Request>> {
    loop {
        match read.fill_buf().await?.first() {
            None => return Ok(None),
            Some(b'$') => {
                let mut header = [0u8; 4];
                read.read_exact(&mut header).await?;
                let mut body = vec![0; usize::from(u16::from_be_bytes([header[2], header[3]]))];
                read.read_exact(&mut body).await?;
                interleaved(header[1], &body);
            }
            Some(_) => break,
        }
    }
    let mut line = String::new();
    read.read_line(&mut line).await?;
    let mut request = Request {
        method: line.split(' ').next().unwrap_or_default().to_owned(),
        headers: HashMap::new(),
    };
    loop {
        line.clear();
        if read.read_line(&mut line).await? == 0 || line.trim().is_empty() {
            return Ok(Some(request));
        }
        if let Some((name, value)) = line.split_once(':') {
            let (name, value) = (name.to_ascii_lowercase(), value.trim().to_owned());
            request.headers.insert(name, value);
        }
    }
}

async fn play(
    write: Arc<Mutex<OwnedWriteHalf>>,
    mut frames: broadcast::Receiver<Arc<AccessUnit>>,
    reports: Option<Reports>,
) -> std::io::Result<()> {
    let mut sequence = 0u16;
    let mut started = false;
    let mut rtp_time = 0;
    loop {
        let next = tokio::select! {
            next = frames.recv() => next,
            ahead = report_due(reports), if started => {
                let report = sender_report(rtp_time, ahead);
                write.lock().await.write_all(&report).await?;
                continue;
            }
        };
        let unit = match next {
            Ok(unit) => unit,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                started = false;
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        };
        started |= unit.is_keyframe;
        if !started {
            continue;
        }
        rtp_time = unit.rtp_time;
        let mut wire = Vec::new();
        for (payload, last) in packetize(&unit.nals) {
            let len = u16::try_from(12 + payload.len()).unwrap();
            wire.extend_from_slice(&[b'$', 0]);
            wire.extend_from_slice(&len.to_be_bytes());
            wire.extend_from_slice(&[0x80, 96 | (u8::from(last) << 7)]);
            wire.extend_from_slice(&sequence.to_be_bytes());
            wire.extend_from_slice(&unit.rtp_time.to_be_bytes());
            wire.extend_from_slice(&[0, 0, 0, 1]);
            wire.extend_from_slice(&payload);
            sequence = sequence.wrapping_add(1);
        }
        write.lock().await.write_all(&wire).await?;
    }
}

/// Waits until a sender report is due: never, without an interval. Returns
/// how far ahead the camera's clock is.
async fn report_due(reports: Option<Reports>) -> SignedDuration {
    match reports {
        Some((every, ahead)) => {
            tokio::time::sleep(every).await;
            ahead
        }
        None => std::future::pending().await,
    }
}

/// An RTCP sender report (RFC 3550 section 6.4.1) without report blocks, on
/// the interleaved channel after the video's.
fn sender_report(rtp_time: u32, ahead: SignedDuration) -> Vec<u8> {
    let at = Timestamp::now() + ahead;
    let seconds = u32::try_from(at.as_second() + 2_208_988_800).unwrap();
    let fraction = (i64::from(at.subsec_nanosecond()) << 32) / 1_000_000_000;
    let mut wire = vec![b'$', 1, 0, 28, 0x80, 200, 0, 6];
    wire.extend_from_slice(&[0, 0, 0, 1]);
    wire.extend_from_slice(&seconds.to_be_bytes());
    wire.extend_from_slice(&u32::try_from(fraction).unwrap().to_be_bytes());
    wire.extend_from_slice(&rtp_time.to_be_bytes());
    wire.extend_from_slice(&[0; 8]);
    wire
}

/// The RTP payloads of one access unit, the last one marked: a NAL unit
/// each, or FU-A fragments of one that does not fit.
fn packetize(nals: &[Vec<u8>]) -> Vec<(Vec<u8>, bool)> {
    let mut payloads = Vec::new();
    for nal in nals {
        if nal.len() <= MAX_PAYLOAD {
            payloads.push(nal.clone());
            continue;
        }
        let (indicator, kind) = ((nal[0] & 0xe0) | 28, nal[0] & 0x1f);
        let chunks = nal[1..].chunks(MAX_PAYLOAD - 2);
        let last = chunks.len() - 1;
        for (i, chunk) in chunks.enumerate() {
            let header = kind | (u8::from(i == 0) << 7) | (u8::from(i == last) << 6);
            payloads.push([&[indicator, header], chunk].concat());
        }
    }
    let last = payloads.len().saturating_sub(1);
    payloads
        .into_iter()
        .enumerate()
        .map(|(i, payload)| (payload, i == last))
        .collect()
}

#[cfg(test)]
mod tests {
    use falcon_core::IngestConfig;
    use futures::StreamExt as _;

    use super::*;

    /// The production ingest pulls the stream back access unit by access
    /// unit, fragmented NAL units included.
    #[tokio::test]
    async fn the_real_ingest_reads_it_back() {
        // Real parameter sets: 1280x720 at 30 fps.
        let sps = [
            0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0xa0, 0x3d, 0xb0, 0x11, 0x00, 0x00, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x18, 0x32, 0x48,
        ];
        let pps = [0x68, 0xcb, 0x83, 0xcb, 0x20];
        let mut idr = vec![0x65];
        idr.extend((0..5_000u32).map(|i| (i % 251) as u8 + 1));
        let (tx, _) = broadcast::channel(64);
        let camera = RtspCamera::start(&sps, &pps, tx.clone()).await;
        let sender = tokio::spawn({
            let idr = idr.clone();
            async move {
                for i in 0u32.. {
                    let _ = tx.send(Arc::new(AccessUnit {
                        nals: vec![if i % 5 == 0 {
                            idr.clone()
                        } else {
                            vec![0x41, 1, 2]
                        }],
                        is_keyframe: i % 5 == 0,
                        rtp_time: i * 3_000,
                    }));
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
        let mut cfg = crate::synthetic_camera_config(falcon_core::CameraId::new());
        cfg.url = camera.url().parse().unwrap();
        let ingest =
            falcon_ingest::build_camera_ingest(&cfg, &IngestConfig::default(), false).unwrap();
        let (params, frames) = ingest.start().await.unwrap();
        assert!(params.sps[0].ends_with(&sps));
        let got: Vec<_> = frames.take(6).map(Result::unwrap).collect().await;
        assert!(got[0].is_keyframe && got[5].is_keyframe);
        assert!(got[0].payload.ends_with(&idr));
        assert_eq!(got[1].pts - got[0].pts, Duration::from_nanos(33_333_333));
        sender.abort();
    }

    /// A camera whose video stops while it goes on sending RTCP is as silent
    /// as one that sends nothing: only video holds off `read_timeout`.
    #[tokio::test]
    async fn sender_reports_do_not_stand_in_for_video() {
        let sps = [
            0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0xa0, 0x3d, 0xb0, 0x11, 0x00, 0x00, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x18, 0x32, 0x48,
        ];
        let pps = [0x68, 0xcb, 0x83, 0xcb, 0x20];
        let (tx, _) = broadcast::channel(64);
        let every = Duration::from_millis(50);
        let camera =
            RtspCamera::start_reporting(&sps, &pps, tx.clone(), every, SignedDuration::ZERO).await;
        let mut cfg = crate::synthetic_camera_config(falcon_core::CameraId::new());
        cfg.url = camera.url().parse().unwrap();
        let ingest_cfg = IngestConfig {
            read_timeout: Duration::from_millis(500),
            ..IngestConfig::default()
        };
        let ingest = falcon_ingest::build_camera_ingest(&cfg, &ingest_cfg, false).unwrap();
        // One picture, sent until the session has begun and taken it.
        let sender = tokio::spawn({
            let tx = tx.clone();
            async move {
                for i in 0u32.. {
                    let _ = tx.send(Arc::new(AccessUnit {
                        nals: vec![vec![0x65, 1, 2]],
                        is_keyframe: true,
                        rtp_time: i * 3_000,
                    }));
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
        let (_, mut frames) = ingest.start().await.unwrap();
        frames.next().await.unwrap().unwrap();
        sender.abort();

        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match frames.next().await {
                    Some(Ok(_)) => {}
                    ended => return ended,
                }
            }
        })
        .await
        .expect("sender reports kept a session without video open");
        assert!(
            matches!(
                ended,
                Some(Err(falcon_media::StreamError::Timeout {
                    phase: "read",
                    ..
                }))
            ),
            "{ended:?}"
        );
        drop(tx);
    }

    /// A camera's meter learns how far off its clock is.
    #[tokio::test]
    async fn sender_reports_tell_the_cameras_clock() {
        let sps = [
            0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0xa0, 0x3d, 0xb0, 0x11, 0x00, 0x00, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x18, 0x32, 0x48,
        ];
        let pps = [0x68, 0xcb, 0x83, 0xcb, 0x20];
        let (tx, _) = broadcast::channel(64);
        let (every, behind) = (Duration::from_millis(20), SignedDuration::from_secs(-90));
        let camera = RtspCamera::start_reporting(&sps, &pps, tx.clone(), every, behind).await;
        let mut cfg = crate::synthetic_camera_config(falcon_core::CameraId::new());
        cfg.url = camera.url().parse().unwrap();
        let meter = falcon_core::CameraStats::new().track(cfg.id);
        let ingest = falcon_ingest::construct_camera_ingest(&cfg, &IngestConfig::default(), false)
            .unwrap()
            .metered(meter.clone());
        let sender = tokio::spawn(async move {
            for i in 0u32.. {
                let _ = tx.send(Arc::new(AccessUnit {
                    nals: vec![vec![0x65, 1, 2]],
                    is_keyframe: true,
                    rtp_time: i * 3_000,
                }));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let (_, mut frames) = ingest.start().await.unwrap();
        let ahead = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                frames.next().await.unwrap().unwrap();
                if let Some(ahead) = meter.snapshot().clock_ahead {
                    break ahead;
                }
            }
        });
        // To within how late a loaded machine reads the report.
        let late = behind - ahead.await.expect("no report reached the meter");
        assert!(late.abs() < SignedDuration::from_secs(5), "{late:?}");
        sender.abort();
    }

    #[test]
    fn annex_b_splits_on_either_start_code() {
        let bytes = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        assert_eq!(
            split_annex_b(&bytes),
            [vec![0x67, 1], vec![0x68, 2], vec![0x65, 3]]
        );
    }
}
