#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_media::LiveFrameSink as _;
use proptest::prelude::*;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::testing::{params, tag, video};
use super::*;

const LOW_LATENCY: LiveConfig = LiveConfig {
    part: Some(Duration::from_millis(500)),
    on_demand: false,
};
const PLAIN: LiveConfig = LiveConfig {
    part: None,
    on_demand: false,
};
const ON_DEMAND: LiveConfig = LiveConfig {
    on_demand: true,
    ..LOW_LATENCY
};

/// A stream with its muxer running, fed at ten frames a second with a
/// keyframe every two seconds.
struct Rig {
    stream: Arc<LiveStream>,
    feed: LiveFeed,
    /// The next frame's time in its session.
    ms: u64,
    _muxer: JoinHandle<()>,
}

impl Rig {
    fn new(config: LiveConfig) -> Self {
        let (stream, feed, mut muxer) = live_stream(CameraId::new(), StreamKind::Sub, config);
        let task = tokio::spawn(async move { muxer.run(CancellationToken::new()).await });
        let mut rig = Self {
            stream,
            feed,
            ms: 0,
            _muxer: task,
        };
        rig.connect();
        rig
    }

    /// Open a camera session, whose clock starts again.
    fn connect(&mut self) {
        self.ms = 0;
        self.feed.session_started(&params());
    }

    /// Feed `ms` of video, letting the muxer take each frame.
    async fn feed(&mut self, ms: u64) {
        for _ in 0..ms / 100 {
            self.feed
                .frame(&video(self.ms, self.ms.is_multiple_of(2000)));
            self.ms += 100;
            settle().await;
        }
    }

    async fn playlist(&self) -> String {
        playlist(self.stream.media_playlist(None, None).await)
    }
}

/// Let the muxer take what was fed.
async fn settle() {
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
}

fn playlist(reload: Reload) -> String {
    match reload {
        Reload::Playlist(body) => body,
        other => panic!("no playlist: {other:?}"),
    }
}

/// The low-latency playlist, in full: parts of the segments near the live
/// edge, each segment after its parts, and a hint at the next part.
#[tokio::test(start_paused = true)]
async fn the_low_latency_playlist_is_pinned() {
    let mut rig = Rig::new(LOW_LATENCY);
    rig.feed(3200).await;
    let got = rig.playlist().await;
    let m = tag(&got, "#EXT-X-MEDIA-SEQUENCE:");
    let n = m + 1;
    let expected = format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:6\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-TARGETDURATION:2\n\
         #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.500\n\
         #EXT-X-PART-INF:PART-TARGET=0.500\n\
         #EXT-X-MEDIA-SEQUENCE:{m}\n\
         #EXT-X-DISCONTINUITY-SEQUENCE:0\n\
         #EXT-X-MAP:URI=\"init/{m}.mp4\"\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00.000Z\n\
         #EXT-X-PART:DURATION=0.500,URI=\"parts/{m}.0.m4s\",INDEPENDENT=YES\n\
         #EXT-X-PART:DURATION=0.500,URI=\"parts/{m}.1.m4s\"\n\
         #EXT-X-PART:DURATION=0.500,URI=\"parts/{m}.2.m4s\"\n\
         #EXT-X-PART:DURATION=0.500,URI=\"parts/{m}.3.m4s\"\n\
         #EXTINF:2.000,\nsegments/{m}.m4s\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:02.000Z\n\
         #EXT-X-PART:DURATION=0.500,URI=\"parts/{n}.0.m4s\",INDEPENDENT=YES\n\
         #EXT-X-PART:DURATION=0.500,URI=\"parts/{n}.1.m4s\"\n\
         #EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/{n}.2.m4s\"\n"
    );
    assert_eq!(got, expected);
}

/// With low latency off the same stream is plain HLS: complete segments
/// only, no low-latency tag, and no part to fetch.
#[tokio::test(start_paused = true)]
async fn a_plain_stream_serves_complete_segments_only() {
    let mut rig = Rig::new(PLAIN);
    rig.feed(3200).await;
    let got = rig.playlist().await;
    let m = tag(&got, "#EXT-X-MEDIA-SEQUENCE:");
    for absent in ["PART", "PRELOAD", "SERVER-CONTROL"] {
        assert!(!got.contains(absent), "{got}");
    }
    assert!(got.ends_with(&format!("#EXTINF:2.000,\nsegments/{m}.m4s\n")));
    assert_eq!(rig.stream.part(m, 0).await, None);
    assert!(matches!(
        rig.stream.media_playlist(Some(m), None).await,
        Reload::Invalid(_)
    ));
}

/// A segment is byte for byte its parts, so a player may take either.
#[tokio::test(start_paused = true)]
async fn a_segment_is_its_parts_joined() {
    let mut rig = Rig::new(LOW_LATENCY);
    rig.feed(2200).await;
    let msn = tag(&rig.playlist().await, "#EXT-X-MEDIA-SEQUENCE:");
    let mut joined = Vec::new();
    for index in 0..4 {
        joined.extend_from_slice(&rig.stream.part(msn, index).await.unwrap());
    }
    assert_eq!(rig.stream.segment(msn).unwrap(), joined);
    // The open segment has no complete form yet.
    assert_eq!(rig.stream.segment(msn + 1), None);
}

/// The window slides over a bounded store, and a segment stays fetchable
/// for a while after it left the playlist.
#[tokio::test(start_paused = true)]
async fn the_window_slides_and_old_segments_go() {
    let mut rig = Rig::new(LOW_LATENCY);
    rig.feed(2200).await;
    let first = tag(&rig.playlist().await, "#EXT-X-MEDIA-SEQUENCE:");
    rig.feed(40_000).await;
    let got = rig.playlist().await;
    let oldest = tag(&got, "#EXT-X-MEDIA-SEQUENCE:");
    assert_eq!(got.matches("#EXTINF").count(), WINDOW_SEGMENTS);
    // Parts are listed for the newest segments alone.
    assert!(!got.contains(&format!("parts/{oldest}.")));
    assert!(rig.stream.segment(oldest - 1).is_some());
    assert_eq!(rig.stream.segment(first), None);
    let state = rig.stream.state.lock();
    assert_eq!(state.segments.len(), RETAINED_SEGMENTS);
}

/// Bytes bound the store too, but never below what a player needs.
#[test]
fn a_heavy_stream_keeps_fewer_segments() {
    let stream = LiveStream::new(CameraId::new(), StreamKind::Main, PLAIN, Timestamp::now());
    stream.begin_epoch(Bytes::new());
    let push = |bytes: usize| {
        let mut cutter = falcon_media::SegmentCutter::new(CutConfig::default());
        let cut = (0..=20).find_map(|i| cutter.push(video(i * 100, i % 20 == 0), false));
        stream.push_part(&cut.unwrap(), Bytes::from(vec![0; bytes]));
    };
    for _ in 0..8 {
        push(MAX_STREAM_BYTES / 4);
    }
    assert_eq!(stream.state.lock().segments.len(), 4);
    for _ in 0..4 {
        push(MAX_STREAM_BYTES);
    }
    assert_eq!(stream.state.lock().segments.len(), MIN_SEGMENTS);
}

/// A reconnected camera's clock starts again, so its media follows a
/// discontinuity with an init segment of its own, and the count of those
/// that left the playlist is kept.
#[tokio::test(start_paused = true)]
async fn a_reconnect_is_a_discontinuity() {
    let mut rig = Rig::new(LOW_LATENCY);
    rig.feed(3200).await;
    rig.connect();
    rig.feed(2200).await;
    let got = rig.playlist().await;
    let m = tag(&got, "#EXT-X-MEDIA-SEQUENCE:");
    assert_eq!(got.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
    assert_eq!(got.matches("#EXT-X-MAP:").count(), 2);
    assert_eq!(tag(&got, "#EXT-X-DISCONTINUITY-SEQUENCE:"), 0);
    // The segment the old session left open ends with every frame it had.
    assert!(
        got.contains(&format!("#EXTINF:1.200,\nsegments/{}.m4s\n", m + 1)),
        "{got}"
    );
    for epoch in [m, m + 1] {
        assert!(rig.stream.init(epoch).is_some());
    }
    rig.feed(20_000).await;
    let got = rig.playlist().await;
    assert_eq!(got.matches("#EXT-X-DISCONTINUITY\n").count(), 0);
    assert_eq!(tag(&got, "#EXT-X-DISCONTINUITY-SEQUENCE:"), 1);
}

/// A camera with long keyframe intervals that reconnects inside a segment
/// leaves one longer than the cut target, and the playlist's target covers it
/// (RFC 8216 section 4.4.3.1).
#[tokio::test(start_paused = true)]
async fn a_reconnect_inside_a_long_segment_raises_the_target() {
    let mut rig = Rig::new(LOW_LATENCY);
    for i in 0..60 {
        rig.feed.frame(&video(i * 100, i == 0));
        settle().await;
    }
    rig.connect();
    rig.feed(700).await;
    let got = rig.playlist().await;
    assert_eq!(got.matches("#EXTINF:").count(), 1, "{got}");
    assert_eq!(tag(&got, "#EXT-X-TARGETDURATION:"), 6, "{got}");
}

/// A keyframe `ms` into the session that brings parameter sets of its own.
fn changed_keyframe(ms: u64) -> falcon_media::MediaFrame {
    use falcon_media::fixtures::h265;
    let mut frame = video(ms, true);
    let mut sps = h265::SPS;
    sps[41] ^= 0x10;
    frame.payload = [
        &[0, 0, 0, 1][..],
        &h265::VPS,
        &[0, 0, 0, 1],
        &sps,
        &[0, 0, 0, 1],
        &h265::PPS,
        &frame.payload,
    ]
    .concat()
    .into();
    frame
}

/// New parameter sets inside the stream are a new decoder configuration.
/// What was buffered under the old ones is served, up to the changed frame.
#[tokio::test(start_paused = true)]
async fn a_codec_change_in_the_stream_is_a_discontinuity() {
    for config in [LOW_LATENCY, PLAIN] {
        let mut rig = Rig::new(config);
        rig.feed(1300).await;
        rig.feed.frame(&changed_keyframe(1300));
        rig.ms += 100;
        // The next keyframe is at 2 s, too soon to end a segment.
        rig.feed(2700).await;
        let got = rig.playlist().await;
        assert_eq!(got.matches("#EXT-X-DISCONTINUITY\n").count(), 1, "{got}");
        let m = tag(&got, "#EXT-X-MEDIA-SEQUENCE:");
        assert!(
            got.contains(&format!("#EXTINF:1.300,\nsegments/{m}.m4s\n")),
            "{got}"
        );
    }
}

/// Audio that arrived ahead of the changed keyframe but plays after it goes
/// with the new configuration.
#[tokio::test(start_paused = true)]
async fn audio_past_a_codec_change_is_kept_for_the_new_epoch() {
    use falcon_media::{AudioCodec, AudioParameters, FrameKind, PcmLaw};
    let mut rig = Rig::new(PLAIN);
    rig.feed.session_started(&falcon_media::StreamParameters {
        audio: Some(AudioParameters {
            codec: AudioCodec::Pcm,
            sample_rate: 8000,
            channels: 1,
            audio_specific_config: Bytes::new(),
            frame_length: None,
            law: Some(PcmLaw::Ulaw),
        }),
        ..params()
    });
    rig.feed(1300).await;
    for (ms, marker) in [
        (1250, &b"before-the-change"[..]),
        (1310, b"after-the-change"),
    ] {
        rig.feed.frame(&falcon_media::MediaFrame {
            payload: Bytes::from_static(marker),
            kind: FrameKind::Audio(AudioCodec::Pcm),
            is_keyframe: false,
            ..video(ms, false)
        });
    }
    rig.feed.frame(&changed_keyframe(1300));
    rig.ms += 100;
    rig.feed(2700).await;
    let msn = tag(&rig.playlist().await, "#EXT-X-MEDIA-SEQUENCE:");
    let holds = |msn, marker: &[u8]| {
        let segment = rig.stream.segment(msn).unwrap();
        segment.windows(marker.len()).any(|w| w == marker)
    };
    assert!(holds(msn, b"before-the-change") && !holds(msn, b"after-the-change"));
    assert!(holds(msn + 1, b"after-the-change"));
}

/// One frame has no known length, so a session of only one leaves nothing.
#[tokio::test(start_paused = true)]
async fn a_session_of_one_frame_leaves_no_empty_segment() {
    let mut rig = Rig::new(LOW_LATENCY);
    rig.feed(100).await;
    rig.connect();
    rig.feed(700).await;
    let got = rig.playlist().await;
    assert_eq!(got.matches("#EXTINF:").count(), 0, "{got}");
    assert_eq!(tag(&got, "#EXT-X-DISCONTINUITY-SEQUENCE:"), 0);
}

/// A reload is held until its part exists, and one for a part that already
/// does is answered at once.
#[tokio::test(start_paused = true)]
async fn a_blocking_reload_waits_for_its_part() {
    let mut rig = Rig::new(LOW_LATENCY);
    rig.feed(700).await;
    let msn = tag(&rig.playlist().await, "#EXT-X-MEDIA-SEQUENCE:");
    let ask = |msn, part| {
        let stream = rig.stream.clone();
        tokio::spawn(async move { stream.media_playlist(Some(msn), part).await })
    };
    let held = ask(msn, Some(1));
    let whole = ask(msn, None);
    let next = ask(msn, Some(4));
    let hinted = {
        let stream = rig.stream.clone();
        tokio::spawn(async move { stream.part(msn, 1).await })
    };
    rig.feed(300).await;
    assert!(!held.is_finished() && !hinted.is_finished());
    rig.feed(200).await;
    assert!(playlist(held.await.unwrap()).contains(&format!("parts/{msn}.1.m4s")));
    assert_eq!(hinted.await.unwrap(), rig.stream.part(msn, 1).await);
    assert!(
        !whole.is_finished(),
        "a bare _HLS_msn means the whole segment"
    );
    rig.feed(1000).await;
    assert!(playlist(whole.await.unwrap()).contains(&format!("segments/{msn}.m4s")));
    // A part past the segment's last is the next segment's first.
    playlist(next.await.unwrap());
    playlist(rig.stream.media_playlist(Some(msn), Some(0)).await);
}

/// Media that does not come ends the hold, and directives beyond the next
/// segment, or beyond any segment's parts, are refused instead of held.
#[tokio::test(start_paused = true)]
async fn a_hold_is_bounded() {
    let mut rig = Rig::new(LOW_LATENCY);
    rig.feed(700).await;
    let msn = tag(&rig.playlist().await, "#EXT-X-MEDIA-SEQUENCE:");
    let asked = tokio::time::Instant::now();
    assert_eq!(
        rig.stream.media_playlist(Some(msn), Some(1)).await,
        Reload::TimedOut
    );
    assert_eq!(rig.stream.part(msn, 1).await, None);
    assert_eq!(asked.elapsed(), 2 * HOLD);
    for (msn, part) in [
        (Some(msn + 3), None),
        (Some(msn), Some(1000)),
        (None, Some(0)),
    ] {
        let reload = rig.stream.media_playlist(msn, part).await;
        assert!(matches!(reload, Reload::Invalid(_)), "{msn:?} {part:?}");
    }
}

/// Nothing of an on-demand stream is muxed until somebody asks, the first
/// request waits for it, and it stops once nobody has asked for a while.
#[tokio::test(start_paused = true)]
async fn an_on_demand_stream_runs_while_watched() {
    let mut rig = Rig::new(ON_DEMAND);
    rig.feed(3000).await;
    assert!(!rig.stream.wanted());
    assert!(rig.stream.state.lock().epoch.is_none());

    let first = {
        let stream = rig.stream.clone();
        tokio::spawn(async move { stream.media_playlist(None, None).await })
    };
    tokio::task::yield_now().await;
    rig.stream.until_wanted().await;
    // Media starts at the next keyframe, a second away.
    rig.feed(1000).await;
    assert!(!first.is_finished());
    rig.feed(700).await;
    let before = tag(&playlist(first.await.unwrap()), "#EXT-X-MEDIA-SEQUENCE:");

    rig.stream.until_idle().await;
    assert!(!rig.stream.wanted());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(rig.stream.state.lock().segments.is_empty());

    // A viewer who comes back mid-session gets a later stream.
    let again = {
        let stream = rig.stream.clone();
        tokio::spawn(async move { stream.media_playlist(None, None).await })
    };
    tokio::task::yield_now().await;
    rig.feed(3000).await;
    let got = playlist(again.await.unwrap());
    assert!(tag(&got, "#EXT-X-MEDIA-SEQUENCE:") > before);
}

/// A stream nobody can start answers after a bounded wait.
#[tokio::test(start_paused = true)]
async fn a_camera_that_is_away_is_not_waited_for_forever() {
    let rig = Rig::new(ON_DEMAND);
    assert_eq!(rig.stream.current_init().await, None);
    assert_eq!(
        rig.stream.media_playlist(None, None).await,
        Reload::TimedOut
    );
}

/// When the muxer cannot keep up, frames are dropped rather than waited
/// for, and the stream starts again at a keyframe.
#[tokio::test(start_paused = true)]
async fn a_stalled_muxer_drops_frames_and_recovers() {
    let mut rig = Rig::new(LOW_LATENCY);
    // Not yielding is what stalls it.
    for i in 0..600u64 {
        rig.feed.frame(&video(i * 100, i.is_multiple_of(20)));
    }
    rig.ms = 60_000;
    rig.feed(4000).await;
    let got = rig.playlist().await;
    assert_eq!(got.matches("#EXT-X-DISCONTINUITY\n").count(), 1, "{got}");
}

proptest! {
    /// Whatever the camera's cadence and keyframe interval, and wherever it
    /// reconnects, a playlist keeps the promises its own tags make (RFC
    /// 8216bis sections 4.4.3 and 4.4.4).
    #[test]
    fn a_playlist_keeps_its_promises(
        frame_ms in 20u64..900,
        gop in 1u64..120,
        frames in 40u64..400,
        reconnect in prop::option::of(1u64..60),
        jitter in prop::collection::vec(0u64..15, 400),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let got = runtime.block_on(async {
            let mut rig = Rig::new(LOW_LATENCY);
            // The frame's number in its session, which a reconnect restarts.
            let mut n = 0;
            for i in 0..frames {
                if reconnect == Some(i) {
                    rig.connect();
                    n = 0;
                }
                let ms = n * frame_ms + jitter[usize::try_from(i).unwrap()];
                rig.feed.frame(&video(ms, n % gop == 0));
                settle().await;
                n += 1;
            }
            rig.ms = 0;
            rig.stream.media_playlist(None, None).await
        });
        let Reload::Playlist(got) = got else {
            // Too short a stream at too long a frame interval: no part yet.
            return Ok(());
        };
        let number = |line: &str, key: &str| -> Option<f64> {
            let (_, rest) = line.split_once(key)?;
            rest.split([',', '\n']).next()?.parse().ok()
        };
        let target = tag(&got, "#EXT-X-TARGETDURATION:");
        let part_target = got.lines().find_map(|l| number(l, "PART-TARGET=")).unwrap();
        let hold_back = got.lines().find_map(|l| number(l, "PART-HOLD-BACK=")).unwrap();
        prop_assert!(hold_back >= 3.0 * part_target - 0.002);
        let (mut in_parts, mut parts) = (0.0, 0);
        for line in got.lines() {
            if let Some(part) = number(line, "#EXT-X-PART:DURATION=") {
                prop_assert!(part <= part_target, "{line}\n{got}");
                in_parts += part;
                parts += 1;
            } else if let Some(segment) = number(line, "#EXTINF:") {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let rounded = segment.round() as u64;
                prop_assert!(rounded <= target, "{line}\n{got}");
                // The parts listed for a segment make up all of it.
                prop_assert!(parts == 0 || (in_parts - segment).abs() < 0.001 * f64::from(parts + 1));
                (in_parts, parts) = (0.0, 0);
            }
        }
    }
}
