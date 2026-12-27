//! [`SpeakerCamera`]: an RTSP server with an ONVIF backchannel, which keeps
//! what is said to it (ONVIF Streaming Specification, section 5.3).

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use super::{Request, read_request};

const FEATURE: &str = "www.onvif.org/ver20/backchannel";

/// What a camera has to be talked to with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backchannel {
    /// G.711 µ-law at 8 kHz, which ONVIF requires.
    Pcmu,
    /// G.711 A-law at 8 kHz.
    Pcma,
    /// Only a codec Falcon does not send.
    G726,
    /// Nothing: the camera refuses the feature, as ONVIF asks.
    Refused,
    /// Nothing: the camera ignores the feature it was asked for.
    Ignored,
}

/// What a camera was sent.
#[derive(Debug, Clone, Default)]
pub struct Heard {
    /// The RTP packets of the audio, whole.
    pub packets: Vec<Vec<u8>>,
    /// The methods of the requests, in order.
    pub requests: Vec<String>,
}

impl Heard {
    /// The audio, its packets joined.
    #[must_use]
    pub fn audio(&self) -> Vec<u8> {
        // No packet has contributing sources or an extension.
        self.packets.iter().flat_map(|p| p[12..].to_vec()).collect()
    }
}

#[derive(Debug, Default)]
struct Ear {
    heard: Mutex<Heard>,
    changed: Notify,
}

impl Ear {
    fn hear(&self, change: impl FnOnce(&mut Heard)) {
        change(&mut self.heard.lock());
        self.changed.notify_waiters();
    }
}

/// A camera with a speaker, on a loopback port. It stops when dropped.
#[derive(Debug)]
pub struct SpeakerCamera {
    port: u16,
    ear: Arc<Ear>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SpeakerCamera {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SpeakerCamera {
    /// # Panics
    /// Panics when no loopback port can be bound.
    pub async fn start(backchannel: Backchannel) -> Self {
        Self::serve(backchannel, Manners::default()).await
    }

    /// One that answers only this user name and password.
    ///
    /// # Panics
    /// Panics when no loopback port can be bound.
    pub async fn with_password(user: &str, password: &str) -> Self {
        use base64::Engine as _;
        let credentials =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        let manners = Manners {
            password: Some(format!("Basic {credentials}")),
            ..Manners::default()
        };
        Self::serve(Backchannel::Pcmu, manners).await
    }

    /// One that hangs up on its talker after `packets` packets.
    ///
    /// # Panics
    /// Panics when no loopback port can be bound.
    pub async fn hanging_up_after(packets: usize) -> Self {
        let manners = Manners {
            hangs_up_after: Some(packets),
            ..Manners::default()
        };
        Self::serve(Backchannel::Pcmu, manners).await
    }

    /// One that never answers a `TEARDOWN`.
    ///
    /// # Panics
    /// Panics when no loopback port can be bound.
    pub async fn ignoring_teardown() -> Self {
        let manners = Manners {
            ignores_teardown: true,
            ..Manners::default()
        };
        Self::serve(Backchannel::Pcmu, manners).await
    }

    async fn serve(backchannel: Backchannel, manners: Manners) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ear = Arc::new(Ear::default());
        let camera = Arc::new(Camera {
            port,
            backchannel,
            manners,
            ear: ear.clone(),
        });
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let camera = camera.clone();
                tokio::spawn(async move { camera.converse(socket).await });
            }
        });
        Self { port, ear, task }
    }

    /// The camera's URL.
    #[must_use]
    pub fn url(&self) -> String {
        format!("rtsp://127.0.0.1:{}/stream", self.port)
    }

    /// What it was sent, once `enough` says so.
    pub async fn heard(&self, enough: impl Fn(&Heard) -> bool) -> Heard {
        loop {
            let mut changed = std::pin::pin!(self.ear.changed.notified());
            changed.as_mut().enable();
            {
                let heard = self.ear.heard.lock();
                if enough(&heard) {
                    return heard.clone();
                }
            }
            changed.await;
        }
    }
}

/// How a camera treats its talker.
#[derive(Default)]
struct Manners {
    /// The `Authorization` it wants.
    password: Option<String>,
    /// How many packets it takes before it hangs up.
    hangs_up_after: Option<usize>,
    ignores_teardown: bool,
}

struct Camera {
    port: u16,
    backchannel: Backchannel,
    manners: Manners,
    ear: Arc<Ear>,
}

impl Camera {
    async fn converse(&self, socket: TcpStream) -> std::io::Result<()> {
        let (read, mut write) = socket.into_split();
        let mut read = BufReader::new(read);
        let listen = |channel: u8, packet: &[u8]| {
            // The odd channel is the talker's RTCP.
            if channel == 0 {
                self.ear.hear(|heard| heard.packets.push(packet.to_vec()));
            }
        };
        loop {
            let request = tokio::select! {
                request = read_request(&mut read, listen) => request?,
                () = self.had_enough() => return Ok(()),
            };
            let Some(request) = request else {
                return Ok(());
            };
            if self.manners.ignores_teardown && request.method == "TEARDOWN" {
                self.ear.hear(|heard| heard.requests.push(request.method));
                continue;
            }
            let (status, rest) = self.answer(&request);
            let answer = format!(
                "RTSP/1.0 {status}\r\nCSeq: {}\r\n{rest}",
                request.header("cseq")
            );
            write.write_all(answer.as_bytes()).await?;
            let method = request.method;
            let done = method == "TEARDOWN";
            self.ear.hear(|heard| heard.requests.push(method));
            if done {
                return Ok(());
            }
        }
    }

    async fn had_enough(&self) {
        let Some(packets) = self.manners.hangs_up_after else {
            return std::future::pending().await;
        };
        loop {
            let mut changed = std::pin::pin!(self.ear.changed.notified());
            changed.as_mut().enable();
            if self.ear.heard.lock().packets.len() >= packets {
                return;
            }
            changed.await;
        }
    }

    /// The status and what follows the sequence number.
    fn answer(&self, request: &Request) -> (&'static str, String) {
        if let Some(password) = &self.manners.password
            && request.header("authorization") != password
        {
            let challenge = "WWW-Authenticate: Basic realm=\"camera\"\r\n\r\n";
            return ("401 Unauthorized", challenge.to_owned());
        }
        let asked = request.header("require") == FEATURE;
        if asked && self.backchannel == Backchannel::Refused {
            return (
                "551 Option not supported",
                format!("Unsupported: {FEATURE}\r\n\r\n"),
            );
        }
        let rest = match request.method.as_str() {
            "DESCRIBE" => {
                let sdp = self.sdp(asked);
                format!(
                    "Content-Base: rtsp://127.0.0.1:{}/stream/\r\n\
                     Content-Type: application/sdp\r\n\
                     Content-Length: {}\r\n\r\n{sdp}",
                    self.port,
                    sdp.len()
                )
            }
            "SETUP" => "Session: 1\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                .to_owned(),
            _ => "Session: 1\r\n\r\n".to_owned(),
        };
        ("200 OK", rest)
    }

    /// Its own microphone, and, to who asks, its speaker.
    fn sdp(&self, asked: bool) -> String {
        let mut sdp = "v=0\r\n\
             o=- 0 0 IN IP4 127.0.0.1\r\n\
             s=testkit\r\n\
             c=IN IP4 0.0.0.0\r\n\
             t=0 0\r\n\
             m=audio 0 RTP/AVP 0\r\n\
             a=rtpmap:0 PCMU/8000\r\n\
             a=control:microphone\r\n\
             a=recvonly\r\n"
            .to_owned();
        let format = match self.backchannel {
            Backchannel::Pcmu => "0\r\na=rtpmap:0 PCMU/8000",
            Backchannel::Pcma => "8\r\na=rtpmap:8 PCMA/8000",
            Backchannel::G726 => "97\r\na=rtpmap:97 G726-32/8000",
            Backchannel::Refused | Backchannel::Ignored => return sdp,
        };
        if asked {
            sdp.push_str(&format!(
                "m=audio 0 RTP/AVP {format}\r\na=control:speaker\r\na=sendonly\r\n"
            ));
        }
        sdp
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use falcon_core::{CameraConfig, CameraId, CameraPassword, IngestConfig};
    use falcon_ingest::{Speaker, TalkbackError};

    use super::*;

    fn camera(url: &str) -> CameraConfig {
        let mut camera = crate::synthetic_camera_config(CameraId::new());
        camera.url = url.parse().unwrap();
        camera
    }

    async fn open(url: &str) -> Result<Speaker, TalkbackError> {
        Speaker::open(&camera(url), &IngestConfig::default(), ()).await
    }

    fn u16_at(packet: &[u8], at: usize) -> u16 {
        u16::from_be_bytes([packet[at], packet[at + 1]])
    }

    fn u32_at(packet: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(packet[at..at + 4].try_into().unwrap())
    }

    /// The production talk-back is heard whole, in either law, as RTP a
    /// camera can play, at the speed it was spoken.
    #[tokio::test]
    async fn the_real_talkback_is_heard() {
        // Loud, then as loud the other way, then half a packet of silence.
        let samples = [vec![i16::MAX; 160], vec![i16::MIN; 160], vec![0; 80]].concat();
        for (backchannel, payload_type, codes) in [
            (Backchannel::Pcmu, 0, [0x80, 0x00, 0xff]),
            (Backchannel::Pcma, 8, [0xaa, 0x2a, 0xd5]),
        ] {
            let camera = SpeakerCamera::start(backchannel).await;
            let started = tokio::time::Instant::now();
            open(&camera.url())
                .await
                .unwrap()
                .play(&samples)
                .await
                .unwrap();
            // Three packets of 20 ms, and the tail.
            assert!(started.elapsed() >= Duration::from_millis(280));

            let heard = camera
                .heard(|h| h.requests.iter().any(|r| r == "TEARDOWN"))
                .await;
            assert_eq!(heard.requests, ["DESCRIBE", "SETUP", "PLAY", "TEARDOWN"]);
            let audio = heard.audio();
            assert!(audio[..160].iter().all(|code| *code == codes[0]));
            assert!(audio[160..320].iter().all(|code| *code == codes[1]));
            assert!(audio[320..].iter().all(|code| *code == codes[2]));
            assert_eq!(audio.len(), 15 * 160);

            let first = &heard.packets[0];
            for (i, packet) in heard.packets.iter().enumerate() {
                assert_eq!(packet[0], 0x80);
                assert_eq!(packet[1], payload_type | (u8::from(i == 0) << 7));
                let i = u16::try_from(i).unwrap();
                assert_eq!(u16_at(packet, 2), u16_at(first, 2).wrapping_add(i));
                let timestamp = u32_at(first, 4).wrapping_add(u32::from(i) * 160);
                assert_eq!(u32_at(packet, 4), timestamp);
            }
        }
    }

    #[tokio::test]
    async fn a_camera_without_a_g711_speaker_is_unsupported() {
        for (backchannel, why) in [
            (Backchannel::Refused, "offers no ONVIF backchannel"),
            (Backchannel::Ignored, "offers no ONVIF backchannel"),
            (Backchannel::G726, "does not take G.711"),
        ] {
            let camera = SpeakerCamera::start(backchannel).await;
            match open(&camera.url()).await {
                Err(TalkbackError::Unsupported(e)) => assert!(e.contains(why), "{e}"),
                other => panic!("{backchannel:?}: {other:?}"),
            }
        }
        let synthetic = open("synthetic://test-pattern/stream").await;
        assert!(matches!(synthetic, Err(TalkbackError::Unsupported(_))));
    }

    #[tokio::test]
    async fn the_cameras_credentials_are_sent() {
        let speaker = SpeakerCamera::with_password("admin", "s3cret").await;
        let mut config = camera(&speaker.url());
        config.username = Some("admin".to_owned());
        for (password, works) in [("s3cret", true), ("wrong", false)] {
            config.password = Some(CameraPassword::new(password));
            let opened = Speaker::open(&config, &IngestConfig::default(), ()).await;
            assert_eq!(opened.is_ok(), works, "{opened:?}");
        }
    }

    #[tokio::test]
    async fn a_camera_that_does_not_answer_or_hangs_up_is_an_error() {
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("rtsp://{}/stream", silent.local_addr().unwrap());
        let ingest = IngestConfig {
            connect_timeout: Duration::from_millis(100),
            ..IngestConfig::default()
        };
        let opened = Speaker::open(&camera(&url), &ingest, ()).await;
        assert!(matches!(opened, Err(TalkbackError::Stream(_))));

        let rude = SpeakerCamera::hanging_up_after(2).await;
        let speaker = open(&rude.url()).await.unwrap();
        assert!(speaker.play(&[0; 80_000]).await.is_err());
        assert!(rude.heard(|_| true).await.packets.len() < 100);
    }

    /// The audio was played, so a camera that never answers `TEARDOWN` only
    /// costs its talker the two seconds they wait for it.
    #[tokio::test]
    async fn a_camera_that_ignores_teardown_is_waited_for_briefly() {
        let camera = SpeakerCamera::ignoring_teardown().await;
        let speaker = open(&camera.url()).await.unwrap();
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        speaker.play(&[0; 160]).await.unwrap();
        // 13 packets, the first at once, and the wait.
        let expected = Duration::from_millis(12 * 20 + 2_000);
        let took = started.elapsed();
        assert!(
            took >= expected && took < expected + Duration::from_millis(100),
            "{took:?}"
        );
        camera
            .heard(|h| h.requests.iter().any(|r| r == "TEARDOWN"))
            .await;
    }

    /// A talker who goes away while a camera that ignores `TEARDOWN` is waited
    /// for does not start the two seconds again, and is not waited for at all
    /// once they are over.
    ///
    /// In real time: a paused clock runs ahead of the sockets. A second wait
    /// would end two seconds after the talker left, twice what is allowed.
    #[tokio::test]
    async fn leaving_during_the_teardown_does_not_wait_again() {
        const WAIT: Duration = Duration::from_secs(2);
        const SLACK: Duration = Duration::from_secs(1);
        for leaves_after in [Duration::from_millis(1_500), Duration::from_millis(2_500)] {
            let speaker = SpeakerCamera::ignoring_teardown().await;
            let (hold, released) = tokio::sync::oneshot::channel::<()>();
            let opened = Speaker::open(&camera(&speaker.url()), &IngestConfig::default(), hold)
                .await
                .unwrap();
            let mut playing = Box::pin(opened.play(&[]));
            let started = tokio::time::Instant::now();
            tokio::select! {
                played = &mut playing => panic!("not waited for: {played:?}"),
                _ = speaker.heard(|h| h.requests.iter().any(|r| r == "TEARDOWN")) => {}
            }
            let ended = tokio::time::Instant::now();

            tokio::time::sleep(leaves_after).await;
            drop(playing);
            let left = ended.elapsed();
            // Nothing is sent: the hold is dropped.
            assert!(released.await.is_err());

            let held = ended.elapsed();
            assert!(
                held < left.max(WAIT) + SLACK,
                "left after {left:?}, held for {held:?}"
            );
            // The session ended after `started`, so this never fails early.
            assert!(started.elapsed() >= WAIT, "{:?}", started.elapsed());
        }
    }

    /// A talker who goes away stops the audio and frees the camera.
    #[tokio::test]
    async fn dropping_the_playback_ends_the_session() {
        let camera = SpeakerCamera::start(Backchannel::Pcmu).await;
        let speaker = open(&camera.url()).await.unwrap();
        let talking = tokio::spawn(async move { speaker.play(&[0; 80_000]).await });
        camera.heard(|h| !h.packets.is_empty()).await;
        talking.abort();
        let heard = camera
            .heard(|h| h.requests.iter().any(|r| r == "TEARDOWN"))
            .await;
        assert!(heard.packets.len() < 500);
    }
}
